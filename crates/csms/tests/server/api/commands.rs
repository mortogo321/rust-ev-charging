//! What operators ask of stations, up to the message that reaches them.

use csms::commands::{Command, Limit, Trigger};
use ocpp::Version;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::Client;
use crate::support::{Node, Station, TIMING, World, hinted, listening, minutes_ago, online};

/// Starts a session on EVSE 1 as its station would report it.
async fn session(db: &PgPool, station: Uuid) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO sessions (station_id, evse_id, reference, started_at)
        VALUES ($1, 1, gen_random_uuid(), $2) RETURNING id",
    )
    .bind(station)
    .bind(minutes_ago(5))
    .fetch_one(db)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn an_operator_stops_and_starts_a_session(db: PgPool) {
    let world = World::new(db.clone()).await;
    let station_id = world.station("CP-1").await;
    let card = world.card("CARD").await;
    let node = Node::start(&db, TIMING).await;
    let mut station = Station::connect(&node, "CP-1", Version::V16).await;
    let (client, operator) = Client::with_role(&node, "operator").await;
    let path = format!("/stations/{station_id}/commands");
    let started = json!({
        "connectorId": 1,
        "idTag": "CARD",
        "meterStart": 0,
        "timestamp": minutes_ago(5),
    });
    let transaction = station.call("StartTransaction", started).await["transactionId"].clone();
    let session: Uuid = sqlx::query_scalar("SELECT id FROM sessions")
        .fetch_one(&db)
        .await
        .unwrap();

    let stop = json!({ "type": "stop_session", "session_id": session });
    let queued = client.post(&path, stop).await;
    assert_eq!(queued.status, 202, "{}", queued.body);
    assert_eq!(queued.body["station_id"], json!(station_id));
    assert_eq!(queued.body["state"], "queued");
    let request = station.request().await;
    assert_eq!(request.action, "RemoteStopTransaction");
    assert_eq!(request.payload, json!({ "transactionId": transaction }));
    let accepted = json!({ "status": "Accepted" });
    station.answer(&request, accepted.clone()).await;
    station.call("Heartbeat", json!({})).await;

    let command = format!("/commands/{}", queued.body["id"].as_str().unwrap());
    let finished = client.get(&command).await.body;
    assert_eq!(finished["state"], "accepted");
    assert_eq!(finished["requested_by"], json!(operator));
    assert_eq!(finished["response"], accepted);
    assert!(finished["sent_at"].is_string() && finished["finished_at"].is_string());

    let start = json!({ "type": "start_session", "evse_id": 1, "token_id": card });
    assert_eq!(client.post(&path, start).await.status, 202);
    let request = station.request().await;
    assert_eq!(request.action, "RemoteStartTransaction");
    assert_eq!(
        request.payload,
        json!({ "connectorId": 1, "idTag": "CARD" })
    );
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_request_is_stored_as_the_command_and_announced(db: PgPool) {
    let world = World::new(db.clone()).await;
    let station = world.station("CP-1").await;
    let node = Node::start(&db, TIMING).await;
    online(&db, station).await;
    let (client, _) = Client::with_role(&node, "operator").await;
    let path = format!("/stations/{station}/commands");
    let mut updates = listening(&node).await;

    let long_key = "k".repeat(100);
    let mut keys = vec![long_key.clone(); 50];
    keys[0] = "HeartbeatInterval".into();
    for command in [
        json!({ "type": "reset", "force": true }),
        json!({ "type": "unlock_connector", "evse_id": 100, "connector_id": 100 }),
        json!({ "type": "set_availability", "evse_id": null, "available": false }),
        json!({ "type": "set_availability", "evse_id": 2, "available": true }),
        json!({ "type": "trigger", "message": "meter_values", "evse_id": 1 }),
        json!({ "type": "read_settings", "keys": keys }),
        json!({ "type": "write_setting", "key": long_key, "value": "v".repeat(1000) }),
    ] {
        let queued = client.post(&path, command.clone()).await;
        assert_eq!(queued.status, 202, "{}", queued.body);
        assert_eq!(queued.body["request"], command);
        let lifetime: bool = sqlx::query_scalar(
            "SELECT expires_at > now() AND expires_at <= now() + interval '1 minute'
            FROM commands WHERE id = $1::uuid",
        )
        .bind(queued.body["id"].as_str().unwrap())
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(lifetime);
    }

    hinted(&mut updates, |hint| hint.stations.contains(&station)).await;
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_command_that_cannot_be_carried_out_is_refused(db: PgPool) {
    let world = World::new(db.clone()).await;
    let station = world.station("CP-1").await;
    let other = world.station("CP-2").await;
    let offline = world.station("CP-3").await;
    let running = session(&db, other).await;
    let ended = session(&db, station).await;
    sqlx::query("UPDATE sessions SET ended_at = now() WHERE id = $1")
        .bind(ended)
        .execute(&db)
        .await
        .unwrap();
    let disabled = world.card("DISABLED").await;
    let expired = world.card("EXPIRED").await;
    sqlx::query(
        "UPDATE tokens SET enabled = value <> 'DISABLED',
            expires_at = CASE value WHEN 'EXPIRED' THEN now() END",
    )
    .execute(&db)
    .await
    .unwrap();
    let node = Node::start(&db, TIMING).await;
    online(&db, station).await;
    let (client, _) = Client::with_role(&node, "operator").await;

    let reset = json!({ "type": "reset", "force": false });
    let start = |token: Uuid| json!({ "type": "start_session", "evse_id": 1, "token_id": token });
    let stop = |session: Uuid| json!({ "type": "stop_session", "session_id": session });
    let write =
        |key: &str, value: &str| json!({ "type": "write_setting", "key": key, "value": value });
    let read = |keys: Vec<String>| json!({ "type": "read_settings", "keys": keys });
    let unlock = |evse: i32, connector: i32| json!({ "type": "unlock_connector", "evse_id": evse, "connector_id": connector });
    let cases: Vec<(Uuid, Value, u16, Option<&str>)> = vec![
        (offline, reset.clone(), 409, None),
        (Uuid::nil(), reset, 404, None),
        (station, stop(running), 422, Some("session_id")),
        (station, stop(ended), 409, None),
        (station, start(disabled), 422, Some("token_id")),
        (station, start(expired), 422, Some("token_id")),
        (station, start(Uuid::nil()), 422, Some("token_id")),
        (station, write("authorizationkey", "00"), 422, Some("key")),
        (
            station,
            write("securityctrlr.basicauthpassword", "00"),
            422,
            Some("key"),
        ),
        (station, write("", "1"), 422, Some("key")),
        (station, write("a\nb", "1"), 422, Some("key")),
        (station, write(&"k".repeat(101), "1"), 422, Some("key")),
        (station, write("Key", &"v".repeat(1001)), 422, Some("value")),
        (station, write("Key", "a\0b"), 422, Some("value")),
        (station, read(vec!["k".into(); 51]), 422, Some("keys")),
        (station, read(vec![String::new()]), 422, Some("keys")),
        (station, unlock(0, 1), 422, Some("evse_id")),
        (station, unlock(1, 101), 422, Some("connector_id")),
        (
            station,
            json!({ "type": "set_availability", "evse_id": 101, "available": true }),
            422,
            Some("evse_id"),
        ),
        (
            station,
            json!({ "type": "trigger", "message": "heartbeat", "evse_id": 0 }),
            422,
            Some("evse_id"),
        ),
        (
            station,
            json!({ "type": "start_session", "evse_id": 0, "token_id": disabled }),
            422,
            Some("evse_id"),
        ),
        (
            station,
            json!({ "type": "reset", "force": false, "evse_id": 1 }),
            422,
            None,
        ),
    ];
    for (station, command, status, field) in cases {
        let path = format!("/stations/{station}/commands");
        let answer = client.post(&path, command.clone()).await;
        assert_eq!(answer.status, status, "{command}: {}", answer.body);
        assert_eq!(answer.body["field"].as_str(), field, "{command}");
    }
    let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM commands")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(queued, 0);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn the_commands_of_a_station_include_those_of_the_server(db: PgPool) {
    let world = World::new(db.clone()).await;
    let station = world.station("CP-1").await;
    let other = world.station("CP-2").await;
    let node = Node::start(&db, TIMING).await;
    let (client, operator) = Client::with_role(&node, "operator").await;
    let limit = Command::SetLimit(Limit {
        evse_id: 1,
        limit_ma: 16_000,
        previous_ma: 6_000,
        transaction: None,
    });
    let heartbeat = Command::Trigger {
        message: Trigger::Heartbeat,
        evse_id: None,
    };
    let newer = world.queue(station, Some(operator), &heartbeat).await;
    sqlx::query(r#"UPDATE commands SET request = '{"type": "from_a_newer_release"}'"#)
        .execute(&db)
        .await
        .unwrap();
    let balancing = world.queue(station, None, &limit).await;
    world.queue(other, None, &heartbeat).await;

    let path = format!("/stations/{station}/commands");
    let first = client.get(&format!("{path}?limit=1")).await;
    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(first.body["items"][0]["id"], json!(balancing));
    assert_eq!(first.body["items"][0]["requested_by"], Value::Null);
    assert_eq!(first.body["items"][0]["request"], json!(limit));
    let next = first.body["next"].as_str().unwrap();
    let rest = client.get(&format!("{path}?before={next}")).await.body;
    assert_eq!(rest["items"].as_array().unwrap().len(), 1);
    assert_eq!(rest["items"][0]["id"], json!(newer));
    assert_eq!(rest["items"][0]["request"]["type"], "from_a_newer_release");
    assert_eq!(rest["next"], Value::Null);

    for unknown in [
        format!("/stations/{}/commands", Uuid::nil()),
        format!("/commands/{}", Uuid::nil()),
    ] {
        assert_eq!(client.get(&unknown).await.status, 404, "{unknown}");
    }
}
