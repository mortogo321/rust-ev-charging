//! Who may connect as a station, and which connection speaks for it.

use std::{fs, path::PathBuf, sync::Arc, time::Duration};

use csms::{Timing, gateway};
use futures::StreamExt;
use ocpp::Version;
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair};
use rustls::{
    ClientConfig, RootCertStore,
    crypto::aws_lc_rs,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::{
    client_async, connect_async,
    tungstenite::{self, Message, protocol::frame::coding::CloseCode},
};

use crate::support::{KEY, Node, Station, TIMING, World, handshake, minutes_ago, status};

const SERVER_NAME: &str = "127.0.0.1";

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn only_a_station_that_proves_who_it_is_gets_in(db: PgPool) {
    let world = World::new(db).await;
    for identity in ["CP-1", "CP-OFF", "CP-CERT"] {
        world.station(identity).await;
    }
    sqlx::query(
        "UPDATE stations SET enabled = identity <> 'CP-OFF',
            requires_certificate = identity = 'CP-CERT'",
    )
    .execute(&world.db)
    .await
    .unwrap();
    let node = Node::start(&world.db, TIMING).await;
    let wrong_key = *b"another twenty bytes";

    let mut refusals = Vec::new();
    for (case, identity, key, expected) in [
        ("right key", "CP-1", Some(&KEY), 101),
        ("no key", "CP-1", None, 401),
        ("wrong key", "CP-1", Some(&wrong_key), 401),
        ("unknown station", "CP-9", Some(&KEY), 401),
        ("disabled station", "CP-OFF", Some(&KEY), 401),
        ("certificate required", "CP-CERT", Some(&KEY), 401),
    ] {
        let request = handshake(node.address, identity, key, Some(Version::V16));
        let result = connect_async(request).await;
        if let Err(tungstenite::Error::Http(response)) = &result {
            let mut headers = response.headers().clone();
            // The only one that depends on when the station asks.
            headers.remove("date");
            refusals.push((headers, response.body().clone()));
        }
        assert_eq!(status(result), expected, "{case}");
    }

    // Any difference would tell a stranger which stations exist.
    for refusal in &refusals {
        assert_eq!(refusal, &refusals[0]);
    }
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_station_without_a_common_version_is_connected_and_then_closed(db: PgPool) {
    let world = World::new(db).await;
    world.station("CP-1").await;
    let node = Node::start(&world.db, TIMING).await;

    let request = handshake(node.address, "CP-1", Some(&KEY), None);
    let (mut socket, _) = connect_async(request).await.unwrap();

    match socket.next().await {
        Some(Ok(Message::Close(Some(frame)))) => assert_eq!(frame.code, CloseCode::Normal),
        other => panic!("not closed with a reason: {other:?}"),
    }
}

fn start_transaction() -> Value {
    json!({
        "connectorId": 1,
        "idTag": "CARD",
        "meterStart": 1_000,
        "timestamp": minutes_ago(5),
    })
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_second_connection_replaces_the_first(db: PgPool) {
    let world = World::new(db).await;
    world.station("CP-1").await;
    let node = Node::start(&world.db, TIMING).await;
    let mut first = Station::connect(&node, "CP-1", Version::V16).await;
    // Answered only once the connection has the station, so the second one comes after it.
    first.call("Heartbeat", json!({})).await;

    let mut second = Station::connect(&node, "CP-1", Version::V16).await;

    assert_eq!(first.closed().await, 1008);
    second.call("StartTransaction", start_transaction()).await;
    assert_eq!(world.sessions().await.len(), 1);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_connection_that_lost_its_station_to_another_node_stores_nothing(db: PgPool) {
    let world = World::new(db).await;
    world.station("CP-1").await;
    // A node compares its connections with the database now and then, which would close the old one
    // before it says anything.
    let timing = Timing {
        node: Duration::from_hours(1),
        ..TIMING
    };
    let node_a = Node::start(&world.db, timing).await;
    let node_b = Node::start(&world.db, timing).await;
    let mut first = Station::connect(&node_a, "CP-1", Version::V16).await;
    first.call("Heartbeat", json!({})).await;
    let mut second = Station::connect(&node_b, "CP-1", Version::V16).await;
    second.call("Heartbeat", json!({})).await;
    // Still open: node A does not know yet.
    first.call("Heartbeat", json!({})).await;
    let start = start_transaction();

    first.report("StartTransaction", start.clone()).await;

    assert_eq!(first.closed().await, 1008);
    assert!(world.sessions().await.is_empty());
    second.call("StartTransaction", start).await;
    assert_eq!(world.sessions().await.len(), 1);
}

/// A certificate and its key.
struct Identity {
    certificate: CertificateDer<'static>,
    pem: String,
    key: KeyPair,
}

struct Authority(CertifiedIssuer<'static, KeyPair>);

impl Authority {
    fn new(name: &str) -> Self {
        let mut params = CertificateParams::default();
        params.distinguished_name.push(DnType::CommonName, name);
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let key = KeyPair::generate().unwrap();
        Self(CertifiedIssuer::self_signed(params, key).unwrap())
    }

    fn issue(&self, common_name: &str) -> Identity {
        let mut params = CertificateParams::new([SERVER_NAME.to_owned()]).unwrap();
        params
            .distinguished_name
            .push(DnType::CommonName, common_name);
        let key = KeyPair::generate().unwrap();
        let certificate = params.signed_by(&key, &self.0).unwrap();
        Identity {
            pem: certificate.pem(),
            certificate: certificate.into(),
            key,
        }
    }

    /// A node that serves TLS and trusts this authority to name stations.
    async fn node(&self, db: &PgPool) -> Node {
        let server = self.issue("server");
        let folder = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("station_certificates");
        fs::create_dir_all(&folder).unwrap();
        let write = |name: &str, pem: String| {
            let path = folder.join(name);
            fs::write(&path, pem).unwrap();
            path
        };
        let acceptor = gateway::tls(
            &write("server.pem", server.pem),
            &write("server.key", server.key.serialize_pem()),
            Some(&write("authority.pem", self.0.pem())),
        )
        .unwrap();
        Node::with_tls(db, TIMING, Some(acceptor)).await
    }

    /// Asks for a connection over TLS and returns the status code of the answer.
    async fn connect(
        &self,
        node: &Node,
        certificate: Option<&Identity>,
        key: Option<&gateway::Key>,
    ) -> Result<u16, tungstenite::Error> {
        let mut roots = RootCertStore::empty();
        roots.add(self.0.der().clone()).unwrap();
        let provider = Arc::new(aws_lc_rs::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots);
        let config = match certificate {
            Some(identity) => config
                .with_client_auth_cert(
                    vec![identity.certificate.clone()],
                    PrivateKeyDer::try_from(identity.key.serialize_der()).unwrap(),
                )
                .unwrap(),
            None => config.with_no_client_auth(),
        };
        let tcp = TcpStream::connect(node.address).await?;
        let server_name = ServerName::try_from(SERVER_NAME).unwrap();
        let stream = TlsConnector::from(Arc::new(config))
            .connect(server_name, tcp)
            .await?;
        let request = handshake(node.address, "CP-1", key, Some(Version::V16));
        match client_async(request, stream).await {
            Err(error @ tungstenite::Error::Io(_)) => Err(error),
            result => Ok(status(result)),
        }
    }
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_client_certificate_names_the_station(db: PgPool) {
    let world = World::new(db).await;
    world.station("CP-1").await;
    let authority = Authority::new("Station authority");
    let node = authority.node(&world.db).await;
    let own = authority.issue("CP-1");
    let other = authority.issue("CP-2");

    for required in [false, true] {
        sqlx::query("UPDATE stations SET requires_certificate = $1")
            .bind(required)
            .execute(&world.db)
            .await
            .unwrap();
        let key_alone = if required { 401 } else { 101 };
        for (case, certificate, key, expected) in [
            ("own certificate", Some(&own), None, 101),
            (
                "certificate of another station",
                Some(&other),
                Some(&KEY),
                401,
            ),
            ("key alone", None, Some(&KEY), key_alone),
        ] {
            let status = authority.connect(&node, certificate, key).await.unwrap();
            assert_eq!(status, expected, "{case}, required: {required}");
        }
    }

    // The right name, but nobody here vouches for it. In TLS 1.3 the client only learns that when
    // it reads the answer.
    let forged = Authority::new("Another authority").issue("CP-1");
    let refused = authority.connect(&node, Some(&forged), Some(&KEY)).await;
    assert!(
        matches!(refused, Err(tungstenite::Error::Io(_))),
        "{refused:?}"
    );
}
