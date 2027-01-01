//! What the tests share: a site in an empty database, a node, and a station that talks to it.

use std::{collections::VecDeque, io, net::SocketAddr, sync::Arc, time::Duration};

use base64::{Engine, prelude::BASE64_STANDARD};
use chrono::{DateTime, SubsecRound, TimeDelta, Utc};
use csms::{
    App, Timing,
    commands::{self, Command},
    gateway::{self, Key, Listener, Peer},
    live::{Change, Hint, Update},
    webhooks::{Targets, Webhooks},
};
use domain::tariff::Bill;
use futures::{SinkExt, StreamExt};
use ocpp::{
    Frame, Version,
    schema::{Side, Transcript},
};
use serde_json::{Value, json};
use sqlx::{PgPool, types::Json};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::broadcast::Receiver,
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{self, ClientRequestBuilder, Message},
};
use uuid::Uuid;

/// Longer than anything here takes. A test that waits for so long has failed.
const PATIENCE: Duration = Duration::from_secs(5);

/// The key of every station.
pub const KEY: Key = *b"twenty bytes exactly";

/// From which every node derives the keys of webhooks.
const WEBHOOK_KEY: [u8; 32] = [7; 32];

/// Background work comes around soon, and stations still have time to answer.
pub const TIMING: Timing = Timing {
    heartbeat: Duration::from_mins(5),
    ping: Duration::from_secs(30),
    greeting: Duration::from_millis(50),
    answer: Duration::from_secs(10),
    node: Duration::from_millis(50),
    drain: Duration::from_millis(50),
};

/// Waits for work in the background to take effect.
pub async fn eventually(what: &str, mut holds: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !holds().await {
        assert!(Instant::now() < deadline, "waited in vain for {what}");
        sleep(Duration::from_millis(10)).await;
    }
}

/// The hints of a node, from a moment on at which none gets lost any more.
pub async fn listening(node: &Node) -> Receiver<Update> {
    let mut updates = node.app.live.subscribe();
    eventually("the node to listen", async || {
        node.app.live.changed(Change::Session(Uuid::nil()));
        matches!(updates.try_recv(), Ok(Update::Hint(_)))
    })
    .await;
    updates
}

pub async fn hinted(updates: &mut Receiver<Update>, wanted: impl Fn(&Hint) -> bool) {
    eventually("the change to be announced", async || {
        std::iter::from_fn(|| updates.try_recv().ok())
            .any(|update| matches!(update, Update::Hint(hint) if wanted(&hint)))
    })
    .await;
}

/// Waits until a transaction of the server waits for a lock that the test holds.
pub async fn blocked(db: &PgPool) {
    eventually("the server to wait for the lock", async || {
        sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT FROM pg_stat_activity
                WHERE datname = current_database() AND wait_event_type = 'Lock'
            )",
        )
        .fetch_one(db)
        .await
        .unwrap()
    })
    .await;
}

/// Makes a station count as connected to the node, without a socket that would take its commands.
/// The time lies ahead, or the node would soon find that it does not hold the station and release it.
pub async fn online(db: &PgPool, station: Uuid) {
    sqlx::query(
        "UPDATE stations SET node_id = (SELECT id FROM nodes), connected_at = now() + interval '1 hour'
        WHERE id = $1",
    )
    .bind(station)
    .execute(db)
    .await
    .unwrap();
}

/// A past moment in whole seconds, which survive every format on the way.
pub fn minutes_ago(minutes: i64) -> DateTime<Utc> {
    Utc::now().trunc_subsecs(0) - TimeDelta::minutes(minutes)
}

/// A site with a grid connection of 32 A, in an otherwise empty database.
pub struct World {
    pub db: PgPool,
    pub site: Uuid,
}

#[derive(Debug, sqlx::FromRow)]
pub struct Session {
    pub token_id: Option<Uuid>,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub stop_reason: Option<String>,
    pub meter_start_wh: Option<i64>,
    pub meter_wh: Option<i64>,
    pub power_w: Option<i32>,
    pub soc_percent: Option<i16>,
    pub metered_at: Option<DateTime<Utc>>,
    pub bill: Option<Json<Bill>>,
}

impl Session {
    pub fn total(&self) -> Option<i64> {
        self.bill.as_ref().map(|bill| bill.total)
    }
}

#[derive(Debug, sqlx::FromRow)]
pub struct Evse {
    pub granted_ma: i32,
    pub default_confirmed: bool,
    /// A limit was sent and not answered yet.
    pub waiting: bool,
    /// How long no other limit is sent.
    pub retry_seconds: Option<f64>,
}

impl World {
    /// Energy costs 0.50 EUR per kWh and parking 6 EUR per hour, plus 20 % VAT.
    pub async fn new(db: PgPool) -> Self {
        let site = sqlx::query_scalar(
            "INSERT INTO sites (name, time_zone, grid_limit_ma)
            VALUES ('Garage', 'Asia/Bangkok', 32000) RETURNING id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let world = Self { db, site };
        world
            .charge(json!([{ "components": [
                { "dimension": "ENERGY", "price": "0.50", "step_size": 1 },
                { "dimension": "PARKING_TIME", "price": "6", "step_size": 60 },
            ]}]))
            .await;
        world
    }

    /// Gives the site a tariff with these elements.
    pub async fn charge(&self, elements: Value) {
        sqlx::query(
            "WITH tariff AS (
                INSERT INTO tariffs (name, definition) VALUES (gen_random_uuid(), $2) RETURNING id
            )
            UPDATE sites SET tariff_id = tariff.id FROM tariff WHERE sites.id = $1",
        )
        .bind(self.site)
        .bind(json!({ "currency": "EUR", "vat_percent": "20", "elements": elements }))
        .execute(&self.db)
        .await
        .unwrap();
    }

    /// Adds a station whose EVSEs can draw 32 A each.
    pub async fn station(&self, identity: &str) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO stations (site_id, identity, key_hash, max_current_ma)
            VALUES ($1, $2, $3, 32000) RETURNING id",
        )
        .bind(self.site)
        .bind(identity)
        .bind(gateway::hash_key(&KEY))
        .fetch_one(&self.db)
        .await
        .unwrap()
    }

    pub async fn card(&self, value: &str) -> Uuid {
        sqlx::query_scalar("INSERT INTO tokens (value, label) VALUES ($1, 'Test') RETURNING id")
            .bind(value)
            .fetch_one(&self.db)
            .await
            .unwrap()
    }

    /// Queues a command as an operator or, without one, as the server itself.
    pub async fn queue(&self, station: Uuid, operator: Option<Uuid>, command: &Command) -> Uuid {
        let mut tx = self.db.begin().await.unwrap();
        let id = commands::queue(&mut tx, station, operator, command)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        id
    }

    /// The state of a command and what the station said to it.
    pub async fn command(&self, id: Uuid) -> (String, Option<Value>) {
        sqlx::query_as("SELECT state::text, response FROM commands WHERE id = $1")
            .bind(id)
            .fetch_one(&self.db)
            .await
            .unwrap()
    }

    /// The data of all events of a kind, oldest first.
    pub async fn events(&self, kind: &str) -> Vec<Value> {
        sqlx::query_scalar("SELECT data FROM events WHERE kind = $1 ORDER BY id")
            .bind(kind)
            .fetch_all(&self.db)
            .await
            .unwrap()
    }

    /// All sessions, oldest first.
    pub async fn sessions(&self) -> Vec<Session> {
        sqlx::query_as("SELECT * FROM sessions ORDER BY id")
            .fetch_all(&self.db)
            .await
            .unwrap()
    }

    pub async fn evse(&self, station: Uuid, evse_id: i32) -> Evse {
        sqlx::query_as(
            "SELECT granted_ma, default_confirmed, limit_command_id IS NOT NULL AS waiting,
                extract(epoch FROM limit_retry_at - now())::float8 AS retry_seconds
            FROM evses WHERE station_id = $1 AND evse_id = $2",
        )
        .bind(station)
        .bind(evse_id)
        .fetch_one(&self.db)
        .await
        .unwrap()
    }
}

/// A running server.
pub struct Node {
    pub app: Arc<App>,
    pub address: SocketAddr,
    server: JoinHandle<io::Result<()>>,
}

impl Node {
    pub async fn start(db: &PgPool, timing: Timing) -> Self {
        Self::with_tls(db, timing, None).await
    }

    pub async fn with_tls(db: &PgPool, timing: Timing, tls: Option<TlsAcceptor>) -> Self {
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = tcp.local_addr().unwrap();
        let webhooks = Webhooks::new(WEBHOOK_KEY, Targets::Any).unwrap();
        let app = App::start(db.clone(), timing, webhooks).await.unwrap();
        let service = gateway::router(app.clone()).into_make_service_with_connect_info::<Peer>();
        let server = tokio::spawn(axum::serve(Listener::new(tcp, tls), service).into_future());
        Self {
            app,
            address,
            server,
        }
    }
}

impl Drop for Node {
    /// Lets go of the database, which cannot be deleted before.
    fn drop(&mut self) {
        self.server.abort();
        let app = self.app.clone();
        tokio::spawn(async move { app.stop().await });
    }
}

/// How a station asks for its connection.
pub fn handshake(
    address: SocketAddr,
    identity: &str,
    key: Option<&Key>,
    version: Option<Version>,
) -> ClientRequestBuilder {
    let uri = format!("ws://{address}/ocpp/{identity}").parse().unwrap();
    let mut request = ClientRequestBuilder::new(uri);
    if let Some(key) = key {
        let credentials = BASE64_STANDARD.encode([identity.as_bytes(), b":", key].concat());
        request = request.with_header("Authorization", format!("Basic {credentials}"));
    }
    if let Some(version) = version {
        request = request.with_sub_protocol(version.subprotocol());
    }
    request
}

/// The status code with which the server answered a handshake.
pub fn status<T>(result: Result<T, tungstenite::Error>) -> u16 {
    match result {
        Ok(_) => 101,
        Err(tungstenite::Error::Http(response)) => response.status().as_u16(),
        Err(error) => panic!("no answer to the handshake: {error}"),
    }
}

/// A station that does what a test tells it. Everything said on the connection has to match the
/// official schemas.
pub struct Station {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    transcript: Transcript,
    calls: u32,
    requests: VecDeque<Request>,
}

/// What the server wants from the station.
#[derive(Debug)]
pub struct Request {
    id: String,
    pub action: String,
    pub payload: Value,
}

impl Station {
    pub async fn connect(node: &Node, identity: &str, version: Version) -> Self {
        let request = handshake(node.address, identity, Some(&KEY), Some(version));
        // Two messages in a row would otherwise wait for a delayed acknowledgement.
        let disable_nagle = true;
        let (socket, _) = connect_async_with_config(request, None, disable_nagle)
            .await
            .unwrap();
        Self {
            socket,
            transcript: Transcript::new(version),
            calls: 0,
            requests: VecDeque::new(),
        }
    }

    /// Reports something and returns the answer.
    pub async fn call(&mut self, action: &str, payload: Value) -> Value {
        self.calls += 1;
        let text = json!([2, self.calls.to_string(), action, payload]).to_string();
        self.transcript.record(Side::Station, &text).unwrap();
        self.exchange(text)
            .await
            .unwrap_or_else(|code| panic!("{action} was refused: {code}"))
    }

    /// Sends something that the server has to refuse and returns the error code.
    pub async fn refused(&mut self, action: &str, payload: Value) -> String {
        self.calls += 1;
        let text = json!([2, self.calls.to_string(), action, payload]).to_string();
        // Not valid, and only recorded to match the answer.
        let _ = self.transcript.record(Side::Station, &text);
        self.exchange(text).await.expect_err("it was accepted")
    }

    /// Reports something without waiting for an answer, which may never come.
    pub async fn report(&mut self, action: &str, payload: Value) {
        self.calls += 1;
        let text = json!([2, self.calls.to_string(), action, payload]).to_string();
        self.transcript.record(Side::Station, &text).unwrap();
        self.send(text).await;
    }

    /// Sends a call with the latest id and waits for its answer.
    async fn exchange(&mut self, text: String) -> Result<Value, String> {
        self.send(text).await;
        loop {
            match self.receive().await {
                Frame::Call(call) => self.requests.push_back(Request {
                    id: call.id,
                    action: call.action,
                    payload: serde_json::from_str(call.payload.get()).unwrap(),
                }),
                Frame::Result { id, payload } => {
                    assert_eq!(id, self.calls.to_string());
                    return Ok(serde_json::from_str(payload.get()).unwrap());
                }
                Frame::Error { id, code, .. } => {
                    assert_eq!(id, self.calls.to_string());
                    return Err(code);
                }
            }
        }
    }

    /// The next request of the server.
    pub async fn request(&mut self) -> Request {
        if let Some(request) = self.requests.pop_front() {
            return request;
        }
        match self.receive().await {
            Frame::Call(call) => Request {
                id: call.id,
                action: call.action,
                payload: serde_json::from_str(call.payload.get()).unwrap(),
            },
            answer => panic!("nobody asked for {answer:?}"),
        }
    }

    /// A request that arrived along with the answers so far.
    pub fn received(&mut self) -> Option<Request> {
        self.requests.pop_front()
    }

    pub async fn answer(&mut self, request: &Request, payload: Value) {
        let text = json!([3, request.id, payload]).to_string();
        self.transcript.record(Side::Station, &text).unwrap();
        self.send(text).await;
    }

    /// Answers with an error, as a station does that lacks a feature.
    pub async fn decline(&mut self, request: &Request, code: &str) {
        let text = json!([4, request.id, code, "", {}]).to_string();
        self.transcript.record(Side::Station, &text).unwrap();
        self.send(text).await;
    }

    async fn send(&mut self, text: String) {
        self.socket.send(Message::text(text)).await.unwrap();
    }

    async fn receive(&mut self) -> Frame {
        match self.next().await {
            Some(Message::Text(text)) => {
                self.transcript.record(Side::Csms, &text).unwrap();
                Frame::parse(&text).unwrap()
            }
            other => panic!("the connection ended: {other:?}"),
        }
    }

    /// Waits for the server to close the connection and returns the close code. Everything else is
    /// ignored.
    pub async fn closed(&mut self) -> u16 {
        loop {
            match self.next().await {
                Some(Message::Close(Some(frame))) => return frame.code.into(),
                Some(Message::Text(_)) => {}
                other => panic!("no reason given: {other:?}"),
            }
        }
    }

    async fn next(&mut self) -> Option<Message> {
        loop {
            let message = timeout(PATIENCE, self.socket.next())
                .await
                .expect("the server says nothing");
            match message.transpose().unwrap() {
                Some(Message::Ping(_) | Message::Pong(_)) => {}
                message => return message,
            }
        }
    }
}
