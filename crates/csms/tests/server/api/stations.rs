//! Stations as operators manage them, and what that does to their connections.

use std::{fs, path::PathBuf, sync::Arc, time::Duration};

use csms::{
    Timing,
    commands::{Command, Limit, Trigger},
    gateway,
};
use futures::{SinkExt, StreamExt};
use ocpp::Version;
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair};
use rustls::{
    ClientConfig, RootCertStore,
    crypto::aws_lc_rs,
    pki_types::{PrivateKeyDer, ServerName},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::{client_async, connect_async, tungstenite::Message};
use uuid::Uuid;

use super::Client;
use crate::support::{
    KEY, Node, Station, TIMING, World, blocked, eventually, handshake, hinted, listening, online,
    status,
};

async fn handshake_status(node: &Node, identity: &str, key: &gateway::Key) -> u16 {
    let request = handshake(node.address, identity, Some(key), Some(Version::V16));
    status(connect_async(request).await)
}

fn key(answer: &Value) -> gateway::Key {
    let text = answer["key"].as_str().unwrap();
    assert_eq!(text.len(), 40);
    let mut key = gateway::Key::default();
    hex::decode_to_slice(text, &mut key).unwrap();
    key
}

async fn epoch(db: &PgPool, station: Uuid) -> i64 {
    sqlx::query_scalar("SELECT epoch FROM stations WHERE id = $1")
        .bind(station)
        .fetch_one(db)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_new_station_connects_with_the_key_it_was_given(db: PgPool) {
    let world = World::new(db).await;
    let node = Node::start(&world.db, TIMING).await;
    let (client, _) = Client::with_role(&node, "operator").await;
    let mut updates = listening(&node).await;

    let new = json!({ "site_id": world.site, "identity": "CP-1", "max_current_ma": 80_000 });
    let added = client.post("/stations", new.clone()).await;
    assert_eq!(added.status, 201, "{}", added.body);
    let station = &added.body["station"];
    assert_eq!(station["requires_certificate"], false);
    assert_eq!(station["enabled"], true);
    assert_eq!(station["connected"], false);
    assert_eq!(station.get("evses"), None);
    let id: Uuid = station["id"].as_str().unwrap().parse().unwrap();
    hinted(&mut updates, |hint| hint.stations.contains(&id)).await;

    let request = handshake(
        node.address,
        "CP-1",
        Some(&key(&added.body)),
        Some(Version::V16),
    );
    let _connection = connect_async(request).await.unwrap();
    let path = format!("/stations/{id}");
    eventually_connected(&client, &path).await;

    let shown = client.get(&path).await.body;
    assert_eq!(shown["ocpp_version"], "1.6");
    for secret in ["key", "key_hash", "epoch", "node_id"] {
        assert_eq!(shown.get(secret), None, "{secret}");
    }
    let leaks: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE strpos(data::text, $1) > 0 OR data::text ~ 'key_hash'",
    )
    .bind(added.body["key"].as_str().unwrap())
    .fetch_one(&world.db)
    .await
    .unwrap();
    assert_eq!(leaks, 0);
    let events: Vec<Value> = sqlx::query_scalar(
        "SELECT data->'action' FROM events WHERE station_id = $1 AND kind = 'operator.action'",
    )
    .bind(id)
    .fetch_all(&world.db)
    .await
    .unwrap();
    assert_eq!(events, ["station.created"]);

    for (field, value, expected) in [
        ("identity", json!("CP-1"), 409),
        ("identity", json!("CP 2"), 422),
        ("identity", json!("x".repeat(49)), 422),
        ("site_id", json!(Uuid::nil()), 422),
        ("max_current_ma", json!(5_999), 422),
        ("max_current_ma", json!(80_001), 422),
    ] {
        let mut wrong = new.clone();
        wrong["identity"] = "CP-2".into();
        wrong[field] = value.clone();
        let refused = client.post("/stations", wrong).await;
        assert_eq!(refused.status, expected, "{value}: {}", refused.body);
        assert_eq!(refused.body["field"], field, "{value}");
    }
    let edit = json!({ "enabled": true, "requires_certificate": false, "max_current_ma": 5_999 });
    let refused = client.put(&path, edit).await;
    assert_eq!(refused.body["field"], "max_current_ma", "{}", refused.body);
    let unknown = format!("/stations/{}", Uuid::nil());
    let edit = json!({ "enabled": true, "requires_certificate": false, "max_current_ma": 6_000 });
    assert_eq!(client.put(&unknown, edit).await.status, 404);
    assert_eq!(client.get(&unknown).await.status, 404);
    let no_key = client.post(&format!("{unknown}/key"), json!({})).await;
    assert_eq!(no_key.status, 404);
}

async fn eventually_connected(client: &Client, path: &str) {
    eventually("the station to be connected", async || {
        client.get(path).await.body["connected"] == true
    })
    .await;
}

/// A command that the station has received and leaves unanswered, which must not delay its end.
async fn unanswered_command(world: &World, id: Uuid, station: &mut Station) -> Uuid {
    station.call("Heartbeat", json!({})).await;
    let heartbeat = Command::Trigger {
        message: Trigger::Heartbeat,
        evse_id: None,
    };
    let command = world.queue(id, None, &heartbeat).await;
    station.request().await;
    command
}

/// Waits until the node has taken over a station that has not said anything.
async fn claimed(db: &PgPool, station: Uuid) {
    eventually("the station to be claimed", async || {
        sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT FROM events WHERE station_id = $1 AND kind = 'station.connected'
            )",
        )
        .bind(station)
        .fetch_one(db)
        .await
        .unwrap()
    })
    .await;
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_change_of_access_ends_the_connection_on_any_node(db: PgPool) {
    let world = World::new(db).await;
    // Only the notification may tell the node of the station: neither the end of the greeting nor
    // the node's own check comes around.
    let timing = Timing {
        greeting: Duration::from_hours(1),
        node: Duration::from_hours(1),
        ..TIMING
    };
    let node = Node::start(&world.db, timing).await;
    let other = Node::start(&world.db, timing).await;
    let (client, _) = Client::with_role(&other, "operator").await;
    let disable =
        json!({ "enabled": false, "requires_certificate": false, "max_current_ma": 32_000 });
    let certificate =
        json!({ "enabled": true, "requires_certificate": true, "max_current_ma": 32_000 });

    for (identity, edit, speaks) in [
        // It is not greeted yet, so no command can be on its way to it.
        ("CP-NEW", Some(disable.clone()), false),
        ("CP-KEY", None, true),
        ("CP-OFF", Some(disable), true),
        ("CP-CERT", Some(certificate), true),
    ] {
        let id = world.station(identity).await;
        let mut station = Station::connect(&node, identity, Version::V16).await;
        let command = if speaks {
            Some(unanswered_command(&world, id, &mut station).await)
        } else {
            claimed(&world.db, id).await;
            None
        };

        let path = format!("/stations/{id}");
        let answer = match &edit {
            Some(edit) => client.put(&path, edit.clone()).await,
            None => client.post(&format!("{path}/key"), json!({})).await,
        };
        assert_eq!(answer.status, 200, "{identity}: {}", answer.body);
        let changed = match &edit {
            Some(_) => &answer.body,
            None => &answer.body["station"],
        };
        assert_eq!(changed["connected"], false, "{identity}");

        assert_eq!(station.closed().await, 1008, "{identity}");
        let disconnected: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events
            WHERE station_id = $1 AND kind = 'station.disconnected'",
        )
        .bind(id)
        .fetch_one(&world.db)
        .await
        .unwrap();
        assert_eq!(disconnected, 1, "{identity}");
        if let Some(command) = command {
            assert_eq!(world.command(command).await.0, "failed", "{identity}");
        }
        assert_eq!(handshake_status(&node, identity, &KEY).await, 401);
        if edit.is_none() {
            let new = key(&answer.body);
            assert_eq!(handshake_status(&node, identity, &new).await, 101);
        }
    }
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn ending_a_connection_locks_the_evses_in_the_order_of_the_balancer(db: PgPool) {
    let world = World::new(db).await;
    let id = world.station("CP-1").await;
    // Nothing for the balancer to change, so that only the request can wait for a lock.
    sqlx::query(
        "INSERT INTO evses (station_id, evse_id, granted_ma) VALUES ($1, 1, 6000), ($1, 2, 6000)",
    )
    .bind(id)
    .execute(&world.db)
    .await
    .unwrap();
    let node = Node::start(&world.db, TIMING).await;
    let (client, _) = Client::with_role(&node, "operator").await;
    let limit = Command::SetLimit(Limit {
        evse_id: 2,
        limit_ma: 16_000,
        previous_ma: 6_000,
        transaction: None,
    });
    let command = world.queue(id, None, &limit).await;
    sqlx::query(
        "WITH sent AS (
            UPDATE commands SET state = 'sent', sent_at = now() WHERE id = $1 RETURNING id
        )
        UPDATE evses SET limit_command_id = sent.id FROM sent
        WHERE station_id = $2 AND evse_id = 2",
    )
    .bind(command)
    .bind(id)
    .execute(&world.db)
    .await
    .unwrap();
    online(&world.db, id).await;
    let mut balancing = world.db.begin().await.unwrap();
    sqlx::query("SELECT FROM evses WHERE station_id = $1 AND evse_id = 1 FOR UPDATE")
        .bind(id)
        .execute(&mut *balancing)
        .await
        .unwrap();

    let path = format!("/stations/{id}");
    let edit = json!({ "enabled": false, "requires_certificate": false, "max_current_ma": 32_000 });
    let (answer, ()) = tokio::join!(client.put(&path, edit), async {
        blocked(&world.db).await;
        // Once it has answered, the balancer that it calls waits for EVSE 1 as well.
        let (state, _) = world.command(command).await;
        assert_eq!(state, "sent", "the request did not wait for EVSE 1");
        sqlx::query("SELECT FROM evses WHERE station_id = $1 AND evse_id = 2 FOR UPDATE NOWAIT")
            .bind(id)
            .execute(&mut *balancing)
            .await
            .expect("the request holds EVSE 2 while it waits for EVSE 1");
        balancing.commit().await.unwrap();
    });

    assert_eq!(answer.status, 200, "{}", answer.body);
    assert_eq!(world.command(command).await.0, "failed");
    assert!(!world.evse(id, 2).await.waiting);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn an_offline_station_is_changed_without_a_disconnection(db: PgPool) {
    let world = World::new(db).await;
    let id = world.station("CP-1").await;
    let node = Node::start(&world.db, TIMING).await;
    let (client, _) = Client::with_role(&node, "operator").await;
    let path = format!("/stations/{id}");

    let edit = json!({ "enabled": false, "requires_certificate": true, "max_current_ma": 32_000 });
    assert_eq!(client.put(&path, edit).await.status, 200);
    let renewed = client.post(&format!("{path}/key"), json!({})).await;
    assert_eq!(renewed.status, 200);

    assert!(world.events("station.disconnected").await.is_empty());
    assert_eq!(epoch(&world.db, id).await, 0);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn access_that_changes_before_the_claim_keeps_the_station_out(db: PgPool) {
    let world = World::new(db).await;
    let node = Node::start(&world.db, TIMING).await;

    for (identity, change) in [
        ("CP-KEY", "UPDATE stations SET key_hash = '' WHERE id = $1"),
        (
            "CP-CERT",
            "UPDATE stations SET requires_certificate = true WHERE id = $1",
        ),
        (
            "CP-OFF",
            "UPDATE stations SET enabled = false WHERE id = $1",
        ),
    ] {
        let id = world.station(identity).await;
        let mut changing = world.db.begin().await.unwrap();
        sqlx::query("SELECT FROM stations WHERE id = $1 FOR UPDATE")
            .bind(id)
            .execute(&mut *changing)
            .await
            .unwrap();
        // Authenticated by now, as reading does not wait for the lock.
        let mut station = Station::connect(&node, identity, Version::V16).await;
        blocked(&world.db).await;
        sqlx::query(change)
            .bind(id)
            .execute(&mut *changing)
            .await
            .unwrap();
        changing.commit().await.unwrap();

        assert_eq!(station.closed().await, 1008, "{identity}");
        assert_eq!(epoch(&world.db, id).await, 0, "{identity}");
    }
    assert!(world.events("station.connected").await.is_empty());
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_station_with_a_certificate_needs_no_key_to_be_claimed(db: PgPool) {
    let world = World::new(db).await;
    let id = world.station("CP-1").await;
    sqlx::query("UPDATE stations SET requires_certificate = true")
        .execute(&world.db)
        .await
        .unwrap();

    let mut authority = CertificateParams::default();
    authority.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let authority = CertifiedIssuer::self_signed(authority, KeyPair::generate().unwrap()).unwrap();
    let issue = |common_name: &str| {
        let mut params = CertificateParams::new(["127.0.0.1".to_owned()]).unwrap();
        params
            .distinguished_name
            .push(DnType::CommonName, common_name);
        let key = KeyPair::generate().unwrap();
        (params.signed_by(&key, &authority).unwrap(), key)
    };
    let folder = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("api_station_certificates");
    fs::create_dir_all(&folder).unwrap();
    let write = |name: &str, pem: String| {
        let path = folder.join(name);
        fs::write(&path, pem).unwrap();
        path
    };
    let (server, server_key) = issue("server");
    let acceptor = gateway::tls(
        &write("server.pem", server.pem()),
        &write("server.key", server_key.serialize_pem()),
        Some(&write("authority.pem", authority.pem())),
    )
    .unwrap();
    let node = Node::with_tls(&world.db, TIMING, Some(acceptor)).await;

    let (certificate, certificate_key) = issue("CP-1");
    let mut roots = RootCertStore::empty();
    roots.add(authority.der().clone()).unwrap();
    let config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_client_auth_cert(
            vec![certificate.der().clone()],
            PrivateKeyDer::try_from(certificate_key.serialize_der()).unwrap(),
        )
        .unwrap();
    let tcp = TcpStream::connect(node.address).await.unwrap();
    let stream = TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from("127.0.0.1").unwrap(), tcp)
        .await
        .unwrap();
    let request = handshake(node.address, "CP-1", None, Some(Version::V16));
    let (mut socket, _) = client_async(request, stream).await.unwrap();

    let heartbeat = json!([2, "1", "Heartbeat", {}]).to_string();
    socket.send(Message::text(heartbeat)).await.unwrap();
    let answer = socket.next().await.unwrap().unwrap();
    assert!(
        matches!(&answer, Message::Text(text) if text.starts_with("[3,")),
        "{answer:?}"
    );

    // Requiring what is required already leaves the connection alone.
    let (client, _) = Client::with_role(&node, "operator").await;
    let before = epoch(&world.db, id).await;
    let edit = json!({ "enabled": true, "requires_certificate": true, "max_current_ma": 16_000 });
    assert_eq!(
        client.put(&format!("/stations/{id}"), edit).await.status,
        200
    );
    assert_eq!(epoch(&world.db, id).await, before);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_site_takes_as_many_stations_as_it_can_feed(db: PgPool) {
    // 32 A hold five EVSEs at 6 A.
    let world = World::new(db).await;
    let first = world.station("CP-1").await;
    sqlx::query(
        "INSERT INTO evses (station_id, evse_id, granted_ma) VALUES ($1, 1, 6000), ($1, 2, 6000)",
    )
    .bind(first)
    .execute(&world.db)
    .await
    .unwrap();
    let node = Node::start(&world.db, TIMING).await;
    let (client, _) = Client::with_role(&node, "operator").await;
    let add = async |identity: &str| {
        let new = json!({ "site_id": world.site, "identity": identity, "max_current_ma": 32_000 });
        client.post("/stations", new).await
    };

    for identity in ["CP-2", "CP-3", "CP-4"] {
        assert_eq!(add(identity).await.status, 201, "{identity}");
    }
    let refused = add("CP-5").await;
    assert_eq!(refused.status, 422, "{}", refused.body);
    assert_eq!(refused.body["field"], "site_id");
    let listed = client.get("/stations").await.body;
    assert_eq!(listed["items"].as_array().unwrap().len(), 4);

    let path = format!("/sites/{}", world.site);
    for (grid_limit_ma, expected) in [(29_999, 422), (30_000, 200)] {
        let edit = json!({
            "name": "Garage", "time_zone": "Asia/Bangkok", "grid_limit_ma": grid_limit_ma,
            "tariff_id": null,
        });
        let answer = client.put(&path, edit).await;
        assert_eq!(answer.status, expected, "{}", answer.body);
    }
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn two_new_stations_cannot_both_take_the_last_place(db: PgPool) {
    let world = World::new(db).await;
    for identity in ["CP-1", "CP-2", "CP-3", "CP-4"] {
        world.station(identity).await;
    }
    let node = Node::start(&world.db, TIMING).await;
    let (client, _) = Client::with_role(&node, "operator").await;
    let mut first = world.db.begin().await.unwrap();
    sqlx::query("SELECT FROM sites WHERE id = $1 FOR NO KEY UPDATE")
        .bind(world.site)
        .execute(&mut *first)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO stations (site_id, identity, key_hash, max_current_ma)
        VALUES ($1, 'CP-5', '', 32000)",
    )
    .bind(world.site)
    .execute(&mut *first)
    .await
    .unwrap();

    let new = json!({ "site_id": world.site, "identity": "CP-6", "max_current_ma": 32_000 });
    let (second, ()) = tokio::join!(client.post("/stations", new), async {
        blocked(&world.db).await;
        first.commit().await.unwrap();
    });

    assert_eq!(second.status, 422, "{}", second.body);
    assert_eq!(second.body["field"], "site_id");
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_new_maximum_counts_until_a_default_limit_is_confirmed(db: PgPool) {
    let world = World::new(db).await;
    let id = world.station("CP-1").await;
    sqlx::query(
        "INSERT INTO evses (station_id, evse_id, granted_ma, default_confirmed)
        VALUES ($1, 1, 32000, false), ($1, 2, 6000, true)",
    )
    .bind(id)
    .execute(&world.db)
    .await
    .unwrap();
    let node = Node::start(&world.db, TIMING).await;
    let (client, _) = Client::with_role(&node, "operator").await;
    let mut updates = listening(&node).await;
    let path = format!("/stations/{id}");

    for (max_current_ma, unconfirmed) in [(63_000, 63_000), (16_000, 63_000)] {
        let edit = json!({
            "enabled": true, "requires_certificate": false, "max_current_ma": max_current_ma,
        });
        let changed = client.put(&path, edit).await;
        assert_eq!(changed.status, 200, "{}", changed.body);
        assert_eq!(changed.body["max_current_ma"], max_current_ma);
        assert_eq!(world.evse(id, 1).await.granted_ma, unconfirmed);
        assert_eq!(world.evse(id, 2).await.granted_ma, 6_000);
    }
    hinted(&mut updates, |hint| hint.stations.contains(&id)).await;
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_lower_maximum_reaches_a_charging_station_at_once(db: PgPool) {
    let world = World::new(db).await;
    let id = world.station("CP-1").await;
    let node = Node::start(&world.db, TIMING).await;
    let (client, _) = Client::with_role(&node, "operator").await;
    let mut station = Station::connect(&node, "CP-1", Version::V16).await;
    let free = json!({ "connectorId": 1, "errorCode": "NoError", "status": "Available" });
    station.call("StatusNotification", free).await;
    let default = station.request().await;
    station
        .answer(&default, json!({ "status": "Accepted" }))
        .await;
    let start = json!({
        "connectorId": 1, "idTag": "CARD", "meterStart": 0,
        "timestamp": crate::support::minutes_ago(5),
    });
    station.call("StartTransaction", start).await;
    let raise = station.request().await;
    station
        .answer(&raise, json!({ "status": "Accepted" }))
        .await;
    station.call("Heartbeat", json!({})).await;

    let edit = json!({ "enabled": true, "requires_certificate": false, "max_current_ma": 16_000 });
    assert_eq!(
        client.put(&format!("/stations/{id}"), edit).await.status,
        200
    );

    let lowered = station.request().await;
    let schedule = &lowered.payload["csChargingProfiles"]["chargingSchedule"];
    assert_eq!(
        schedule["chargingSchedulePeriod"][0]["limit"].as_f64(),
        Some(16.0)
    );
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn stations_are_listed_with_their_own_evses_and_connectors(db: PgPool) {
    let world = World::new(db).await;
    let first = world.station("CP-1").await;
    let second = world.station("CP-2").await;
    let elsewhere: Uuid = sqlx::query_scalar(
        "INSERT INTO sites (name, time_zone, grid_limit_ma) VALUES ('Depot', 'UTC', 32000)
        RETURNING id",
    )
    .fetch_one(&world.db)
    .await
    .unwrap();
    let third = world.station("CP-3").await;
    sqlx::query("UPDATE stations SET site_id = $1 WHERE id = $2")
        .bind(elsewhere)
        .bind(third)
        .execute(&world.db)
        .await
        .unwrap();
    for (station, evse_id, connector_id, status) in [
        (first, 2, 1, "faulted"),
        (first, 1, 2, "available"),
        (first, 1, 1, "charging"),
        (third, 1, 1, "reserved"),
    ] {
        sqlx::query(
            "WITH evse AS (
                INSERT INTO evses (station_id, evse_id, granted_ma) VALUES ($1, $2, 6000)
                ON CONFLICT DO NOTHING
            )
            INSERT INTO connectors (station_id, evse_id, connector_id, status, error, changed_at)
            VALUES ($1, $2, $3, $4::connector_status, NULLIF($4, 'available'),
                '2027-01-01T00:00:00Z')",
        )
        .bind(station)
        .bind(evse_id)
        .bind(connector_id)
        .bind(status)
        .execute(&world.db)
        .await
        .unwrap();
    }
    let session: Uuid = sqlx::query_scalar(
        "INSERT INTO sessions (station_id, evse_id, reference, started_at)
        VALUES ($1, 1, 'running', now()) RETURNING id",
    )
    .bind(first)
    .fetch_one(&world.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO sessions (station_id, evse_id, reference, started_at, ended_at)
        VALUES ($1, 2, 'over', now(), now())",
    )
    .bind(first)
    .execute(&world.db)
    .await
    .unwrap();
    let node = Node::start(&world.db, TIMING).await;
    let (client, _) = Client::with_role(&node, "viewer").await;

    let connector = |connector_id: i32, status: &str, error: Option<&str>| {
        json!({
            "connector_id": connector_id, "status": status, "error": error,
            "changed_at": "2027-01-01T00:00:00Z",
        })
    };
    let evses = json!([
        {
            "evse_id": 1, "granted_ma": 6_000, "session_id": session,
            "connectors": [
                connector(1, "charging", Some("charging")),
                connector(2, "available", None),
            ],
        },
        {
            "evse_id": 2, "granted_ma": 6_000, "session_id": null,
            "connectors": [connector(1, "faulted", Some("faulted"))],
        },
    ]);

    let all = client.get("/stations").await.body;
    let items = all["items"].as_array().unwrap();
    let identities: Vec<_> = items.iter().map(|station| &station["identity"]).collect();
    assert_eq!(identities, ["CP-3", "CP-2", "CP-1"]);
    assert_eq!(items[0]["evses"][0]["connectors"][0]["status"], "reserved");
    assert_eq!(items[1]["evses"], json!([]));
    assert_eq!(items[2]["evses"], evses);
    let shown = client.get(&format!("/stations/{first}")).await.body;
    assert_eq!(shown, items[2]);

    for (filter, expected) in [
        (format!("site_id={}", world.site), vec![second, first]),
        (format!("site_id={elsewhere}"), vec![third]),
        ("identity=CP-2".to_owned(), vec![second]),
        (format!("identity=CP-2&site_id={elsewhere}"), vec![]),
    ] {
        let page = client.get(&format!("/stations?{filter}")).await.body;
        let ids: Vec<Uuid> = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|station| station["id"].as_str().unwrap().parse().unwrap())
            .collect();
        assert_eq!(ids, expected, "{filter}");
    }
}
