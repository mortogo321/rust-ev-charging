//! The `csms` program as it is run: what it prints, how it starts and how it stops.

use std::{
    io::{BufRead, BufReader, Read},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};

use axum::{body::Body, http::Request};
use csms::{admin, api};
use metrics_exporter_prometheus::PrometheusBuilder;
use serde_json::{Value, json};
use sqlx::{ConnectOptions, PgPool};
use tokio::time::{Instant, sleep};
use tokio_tungstenite::connect_async;
use tower::ServiceExt;

use crate::support::{Node, TIMING, handshake, status};

/// Starting and stopping a process takes longer than anything inside one.
const PROCESS_PATIENCE: Duration = Duration::from_secs(30);

const EMAIL: &str = "somebody@example.com";
const PASSWORD: &str = "hunter2hunter2hunter2";
const WEBHOOK_KEY: &str = "5eeded5eeded5eeded5eeded5eeded5eeded5eeded5eeded5eeded5eeded5eed";

/// A running `csms`, which is killed if the test does not see it end.
struct Program {
    child: Child,
    /// Everything it printed so far, on either stream.
    output: Arc<Mutex<String>>,
    readers: Vec<JoinHandle<()>>,
}

impl Program {
    fn run(arguments: &[&str], database_url: &str) -> Self {
        Self::with(arguments, &[("DATABASE_URL", database_url)])
    }

    /// Runs it with these settings on top of the usual ones.
    fn with(arguments: &[&str], settings: &[(&str, &str)]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_csms"))
            .args(arguments)
            .env_clear()
            .env("DATABASE_CONNECTIONS", "5")
            .env("WEBHOOK_KEY", WEBHOOK_KEY)
            .env("STATION_ADDRESS", "127.0.0.1:0")
            .env("API_ADDRESS", "127.0.0.1:0")
            .env("ADMIN_ADDRESS", "127.0.0.1:0")
            .env("OPERATOR_EMAIL", EMAIL)
            .env("OPERATOR_PASSWORD", PASSWORD)
            .env("LOG_FORMAT", "json")
            .envs(settings.iter().copied())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = Arc::new(Mutex::new(String::new()));
        let readers = vec![
            collect(child.stdout.take().unwrap(), output.clone()),
            collect(child.stderr.take().unwrap(), output.clone()),
        ];
        Self {
            child,
            output,
            readers,
        }
    }

    fn output(&self) -> String {
        self.output.lock().unwrap().clone()
    }

    /// Waits for the program to end and returns how it did and everything it printed.
    async fn end(mut self) -> (ExitStatus, String) {
        let deadline = Instant::now() + PROCESS_PATIENCE;
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "still runs: {}", self.output());
            sleep(Duration::from_millis(10)).await;
        };
        for reader in self.readers.drain(..) {
            reader.join().unwrap();
        }
        (status, self.output())
    }

    /// The address that a listener reports in the log.
    async fn address(&mut self, message: &str) -> String {
        let deadline = Instant::now() + PROCESS_PATIENCE;
        loop {
            let found = self
                .output()
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|line| line["fields"]["message"] == message)
                .map(|line| line["fields"]["address"].as_str().unwrap().to_owned());
            if let Some(address) = found {
                return address;
            }
            assert!(
                self.child.try_wait().unwrap().is_none() && Instant::now() < deadline,
                "no '{message}': {}",
                self.output()
            );
            sleep(Duration::from_millis(10)).await;
        }
    }

    fn terminate(&self) {
        let killed = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(killed.success());
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        // Both fail only if it has ended already.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn collect(stream: impl Read + Send + 'static, output: Arc<Mutex<String>>) -> JoinHandle<()> {
    thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            let mut output = output.lock().unwrap();
            output.push_str(&line);
            output.push('\n');
        }
    })
}

async fn get(url: String) -> (u16, String) {
    let response = reqwest::get(url).await.unwrap();
    (response.status().as_u16(), response.text().await.unwrap())
}

async fn nodes(db: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM nodes")
        .fetch_one(db)
        .await
        .unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_server_goes_from_an_empty_database_to_a_clean_stop(db: PgPool) {
    let url = db.connect_options().to_url_lossy().to_string();

    let (exit, output) = Program::run(&["serve"], &url).end().await;
    assert_eq!(exit.code(), Some(1), "{output}");
    assert!(output.contains("csms migrate"), "{output}");
    for _ in 0..2 {
        let (exit, output) = Program::run(&["migrate"], &url).end().await;
        assert!(exit.success(), "{output}");
    }
    for message in ["operator added", "nothing was changed"] {
        let (exit, output) = Program::run(&["create-operator"], &url).end().await;
        assert!(exit.success() && output.contains(message), "{output}");
    }

    let mut server = Program::run(&["serve"], &url);
    let stations = server.address("listening for stations").await;
    let operators = server.address("listening for operators").await;
    let admin = server.address("listening for administration").await;
    let unknown = handshake(stations.parse().unwrap(), "unknown", None, None);
    assert_eq!(status(connect_async(unknown).await), 401);
    let login = reqwest::Client::new()
        .post(format!("http://{operators}/api/login"))
        .json(&json!({ "email": EMAIL, "password": PASSWORD }))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 200);
    assert_eq!(get(format!("http://{operators}/docs/")).await.0, 200);
    assert_eq!(get(format!("http://{admin}/healthz")).await.0, 200);
    assert_eq!(get(format!("http://{admin}/readyz")).await.0, 200);
    let (code, metrics) = get(format!("http://{admin}/metrics")).await;
    assert_eq!(code, 200);
    for name in ["csms_stations_connected", "csms_database_connections_idle"] {
        assert!(metrics.contains(name), "{metrics}");
    }
    assert_eq!(nodes(&db).await, 1);

    server.terminate();
    let (exit, output) = server.end().await;
    assert_eq!(exit.code(), Some(0), "{output}");
    assert_eq!(nodes(&db).await, 0);
}

#[tokio::test]
async fn secrets_are_never_printed() {
    // Nothing listens on port 1.
    let unreachable = format!("postgres://csms:{PASSWORD}@127.0.0.1:1/csms");
    let unparsable = format!("postgres://csms:{PASSWORD}@127.0.0.1:port/csms");
    let cases: [(&[&str], (&str, &str), i32); 8] = [
        (&["serve", "--help"], ("DATABASE_URL", &unreachable), 0),
        (
            &["create-operator", "--help"],
            ("DATABASE_URL", &unreachable),
            0,
        ),
        (&["serve"], ("DATABASE_URL", &unreachable), 1),
        (&["migrate"], ("DATABASE_URL", &unreachable), 1),
        (&["create-operator"], ("DATABASE_URL", &unreachable), 1),
        (&["serve"], ("DATABASE_URL", &unparsable), 2),
        (&["serve"], ("WEBHOOK_KEY", &WEBHOOK_KEY[1..]), 2),
        (
            &["create-operator"],
            ("OPERATOR_PASSWORD", &PASSWORD[..14]),
            2,
        ),
    ];
    for (arguments, setting, code) in cases {
        let usual = ("DATABASE_URL", &*unreachable);
        let (status, output) = Program::with(arguments, &[usual, setting]).end().await;
        assert_eq!(status.code(), Some(code), "{arguments:?}: {output}");
        for secret in ["hunter2", "5eeded"] {
            assert!(!output.contains(secret), "{arguments:?}: {output}");
        }
    }
}

#[tokio::test]
async fn the_document_is_printed_without_a_database() {
    let (exit, output) = Program::with(&["openapi"], &[]).end().await;
    assert!(exit.success(), "{output}");
    let printed: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(printed, serde_json::to_value(api::document()).unwrap());
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_node_is_not_ready_once_it_stops(db: PgPool) {
    let node = Node::start(&db, TIMING).await;
    let metrics = PrometheusBuilder::new().build_recorder().handle();
    let router = admin::router(node.app.clone(), metrics);
    let ready = async || {
        let request = Request::get("/readyz").body(Body::empty()).unwrap();
        router.clone().oneshot(request).await.unwrap().status()
    };
    assert_eq!(ready().await, 200);

    node.app.shutdown.cancel();
    assert_eq!(ready().await, 503);
}
