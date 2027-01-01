//! Commands on their way to a station, and what is kept of its answer.

use std::time::Duration;

use csms::{
    Timing,
    commands::{Command, Trigger},
};
use ocpp::Version;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::{Node, Station, TIMING, World, eventually};

const HEARTBEAT: Command = Command::Trigger {
    message: Trigger::Heartbeat,
    evse_id: None,
};

async fn operator(world: &World) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO operators (email, password_hash, role)
        VALUES ('operator@example.com', '', 'operator') RETURNING id",
    )
    .fetch_one(&world.db)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_command_waits_for_its_station_and_keeps_the_answer(db: PgPool) {
    let world = World::new(db).await;
    let id = world.station("CP-1").await;
    let operator = operator(&world).await;
    let node = Node::start(&world.db, TIMING).await;
    let read = Command::ReadSettings {
        keys: vec!["HeartbeatInterval".into()],
    };
    let command = world.queue(id, Some(operator), &read).await;

    let mut station = Station::connect(&node, "CP-1", Version::V16).await;
    let request = station.request().await;
    assert_eq!(request.action, "GetConfiguration");
    assert_eq!(request.payload, json!({ "key": ["HeartbeatInterval"] }));
    let settings = json!({ "configurationKey": [
        { "key": "HeartbeatInterval", "readonly": false, "value": "300" },
    ]});
    station.answer(&request, settings.clone()).await;
    station.call("Heartbeat", json!({})).await;
    let stored = world.command(command).await;
    assert_eq!(stored, ("accepted".into(), Some(settings)));

    let (by, event): (Uuid, Value) =
        sqlx::query_as("SELECT operator_id, data FROM events WHERE kind = 'command.finished'")
            .fetch_one(&world.db)
            .await
            .unwrap();
    assert_eq!(by, operator);
    let finished = json!({ "command": command, "type": "read_settings", "state": "accepted" });
    assert_eq!(event, finished);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_station_that_boots_gets_its_commands_afterwards(db: PgPool) {
    let world = World::new(db).await;
    let id = world.station("CP-1").await;
    let timing = Timing {
        greeting: Duration::from_mins(1),
        ..TIMING
    };
    let node = Node::start(&world.db, timing).await;
    world.queue(id, None, &HEARTBEAT).await;

    let mut station = Station::connect(&node, "CP-1", Version::V16).await;
    eventually("the node has the station", async || {
        !world.events("station.connected").await.is_empty()
    })
    .await;
    let hardware = json!({ "chargePointVendor": "Vendor", "chargePointModel": "Model" });
    station.call("BootNotification", hardware).await;
    // What was sent before the answer has also arrived before it.
    assert!(station.received().is_none());
    assert_eq!(station.request().await.action, "TriggerMessage");
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_station_gets_one_command_at_a_time(db: PgPool) {
    let world = World::new(db).await;
    let id = world.station("CP-1").await;
    let node = Node::start(&world.db, TIMING).await;
    let mut station = Station::connect(&node, "CP-1", Version::V16).await;
    let first = world.queue(id, None, &HEARTBEAT).await;
    let second = world
        .queue(id, None, &Command::Reset { force: false })
        .await;

    let request = station.request().await;
    assert_eq!(request.action, "TriggerMessage");
    station.call("Heartbeat", json!({})).await;
    assert_eq!(world.command(second).await.0, "queued");

    station.decline(&request, "NotSupported").await;
    assert_eq!(station.request().await.action, "Reset");
    let refusal = json!({ "error": "NotSupported", "description": "" });
    let stored = world.command(first).await;
    assert_eq!(stored, ("rejected".into(), Some(refusal)));
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_command_the_station_cannot_get_does_not_block_the_next(db: PgPool) {
    let world = World::new(db).await;
    let id = world.station("CP-1").await;
    let node = Node::start(&world.db, TIMING).await;
    // OCPP 2.0.1 cannot ask for everything.
    let read_all = Command::ReadSettings { keys: Vec::new() };
    let impossible = world.queue(id, None, &read_all).await;
    world.queue(id, None, &HEARTBEAT).await;

    let mut station = Station::connect(&node, "CP-1", Version::V201).await;
    assert_eq!(station.request().await.action, "TriggerMessage");
    let (state, response) = world.command(impossible).await;
    assert_eq!(state, "failed");
    assert!(response.unwrap()["error"].is_string());
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn an_answer_cannot_come_after_the_connection_is_gone(db: PgPool) {
    let world = World::new(db).await;
    let id = world.station("CP-1").await;
    let node = Node::start(&world.db, TIMING).await;
    let mut station = Station::connect(&node, "CP-1", Version::V16).await;
    let command = world.queue(id, None, &HEARTBEAT).await;
    station.request().await;
    assert_eq!(world.command(command).await.0, "sent");

    drop(station);
    eventually("the command to fail", async || {
        world.command(command).await.0 == "failed"
    })
    .await;
    let (_, response) = world.command(command).await;
    assert_eq!(response.unwrap()["error"], "the connection was lost");
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_command_sent_in_the_last_moment_has_not_expired(db: PgPool) {
    let world = World::new(db).await;
    let id = world.station("CP-1").await;
    let command = world.queue(id, None, &HEARTBEAT).await;
    sqlx::query("UPDATE commands SET expires_at = now()")
        .execute(&world.db)
        .await
        .unwrap();

    // A connection has just taken it, but the node that gives up old commands cannot see that yet.
    let mut claim = world.db.begin().await.unwrap();
    sqlx::query("UPDATE commands SET state = 'sent', sent_at = now()")
        .execute(&mut *claim)
        .await
        .unwrap();
    let _node = Node::start(&world.db, TIMING).await;
    eventually("the node to wait for the connection", async || {
        sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT FROM pg_stat_activity
                WHERE datname = current_database() AND wait_event_type = 'Lock'
            )",
        )
        .fetch_one(&world.db)
        .await
        .unwrap()
    })
    .await;
    claim.commit().await.unwrap();

    // Locks are granted in order, so the node is done with the command.
    let state: String =
        sqlx::query_scalar("SELECT state::text FROM commands WHERE id = $1 FOR UPDATE")
            .bind(command)
            .fetch_one(&world.db)
            .await
            .unwrap();
    assert_eq!(state, "sent");
}
