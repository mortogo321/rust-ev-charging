//! How the nodes look after each other's stations, and how one of them stops.

use chrono::{DateTime, Utc};
use csms::commands::Command;
use ocpp::Version;
use serde_json::json;
use sqlx::PgPool;
use tokio_tungstenite::connect_async;
use uuid::Uuid;

use crate::support::{KEY, Node, Station, TIMING, World, eventually, handshake, status};

const RESET: Command = Command::Reset { force: false };

#[derive(sqlx::FromRow)]
struct Hold {
    node_id: Option<Uuid>,
    disconnected_at: Option<DateTime<Utc>>,
    epoch: i64,
}

async fn hold(db: &PgPool, station: Uuid) -> Hold {
    sqlx::query_as("SELECT node_id, disconnected_at, epoch FROM stations WHERE id = $1")
        .bind(station)
        .fetch_one(db)
        .await
        .unwrap()
}

/// Adds a node that no process stands behind, which last reported at `heartbeat_at`.
async fn node_row(db: &PgPool, heartbeat_at: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO nodes (id, heartbeat_at) VALUES (uuidv7(), now() + $1::interval) RETURNING id",
    )
    .bind(heartbeat_at)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn assign(db: &PgPool, station: Uuid, node: Uuid) {
    sqlx::query("UPDATE stations SET node_id = $2, connected_at = now() WHERE id = $1")
        .bind(station)
        .bind(node)
        .execute(db)
        .await
        .unwrap();
}

async fn has_row(db: &PgPool, node: Uuid) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT FROM nodes WHERE id = $1)")
        .bind(node)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn assert_lost(world: &World, command: Uuid) {
    let (state, response) = world.command(command).await;
    assert_eq!(state, "failed");
    assert_eq!(response.unwrap()["error"], "the connection was lost");
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_node_that_stops_reporting_loses_its_stations(db: PgPool) {
    let world = World::new(db).await;
    let orphan = world.station("CP-1").await;
    let served = world.station("CP-2").await;
    let dead = node_row(&world.db, "-1 hour").await;
    // Ahead of the clock, so that it stays fresh however long the test takes.
    let alive = node_row(&world.db, "1 hour").await;
    assign(&world.db, orphan, dead).await;
    assign(&world.db, served, alive).await;
    let command = world.queue(orphan, None, &RESET).await;
    sqlx::query("UPDATE commands SET state = 'sent', sent_at = now() WHERE id = $1")
        .bind(command)
        .execute(&world.db)
        .await
        .unwrap();
    let before = hold(&world.db, orphan).await;

    // Opening a connection takes longer than the wait measured below, so have some ready.
    let mut warm = Vec::new();
    for _ in 0..world.db.options().get_max_connections() {
        warm.push(world.db.acquire().await.unwrap());
    }
    drop(warm);
    let node = Node::start(&world.db, TIMING).await;
    eventually("the dead node to be forgotten", async || {
        !has_row(&world.db, dead).await
    })
    .await;

    // After an outage of the database everybody looks dead, so a node first reports for a while.
    let waited: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM e.at - n.started_at)::float8 FROM events e, nodes n
        WHERE e.kind = 'station.disconnected' AND n.id = $1",
    )
    .bind(node.app.node)
    .fetch_one(&world.db)
    .await
    .unwrap();
    assert!(waited >= (TIMING.node * 6).as_secs_f64());
    let after = hold(&world.db, orphan).await;
    assert_eq!(after.node_id, None);
    assert!(after.disconnected_at.is_some());
    assert!(after.epoch > before.epoch);
    assert_lost(&world, command).await;
    assert_eq!(world.events("station.disconnected").await.len(), 1);
    assert_eq!(hold(&world.db, served).await.node_id, Some(alive));
    assert!(has_row(&world.db, alive).await);
    assert!(has_row(&world.db, node.app.node).await);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_node_that_was_given_up_by_mistake_starts_over(db: PgPool) {
    let world = World::new(db).await;
    let id = world.station("CP-1").await;
    let node = Node::start(&world.db, TIMING).await;
    let mut station = Station::connect(&node, "CP-1", Version::V16).await;
    station.call("Heartbeat", json!({})).await;

    // What another node does to one that it takes for dead.
    let mut tx = world.db.begin().await.unwrap();
    sqlx::query(
        "UPDATE stations SET epoch = epoch + 1, node_id = NULL, disconnected_at = now()
        WHERE node_id = $1",
    )
    .bind(node.app.node)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("DELETE FROM nodes WHERE id = $1")
        .bind(node.app.node)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    assert_eq!(station.closed().await, 1008);
    eventually("the node to register again", async || {
        has_row(&world.db, node.app.node).await
    })
    .await;
    let mut station = Station::connect(&node, "CP-1", Version::V16).await;
    let hardware = json!({ "chargePointVendor": "Vendor", "chargePointModel": "Model" });
    let boot = station.call("BootNotification", hardware).await;
    assert_eq!(boot["status"], "Accepted");
    assert_eq!(hold(&world.db, id).await.node_id, Some(node.app.node));
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_node_that_stops_lets_its_stations_go(db: PgPool) {
    let world = World::new(db).await;
    let id = world.station("CP-1").await;
    // Queued before the station connects, so that it is sent at once.
    let command = world.queue(id, None, &RESET).await;
    let node = Node::start(&world.db, TIMING).await;
    let mut station = Station::connect(&node, "CP-1", Version::V16).await;
    assert_eq!(station.request().await.action, "Reset");

    node.app.stop().await;

    // Nothing is waited for: all of this is done when `stop` returns. Signing off comes last.
    assert!(!has_row(&world.db, node.app.node).await);
    let after = hold(&world.db, id).await;
    assert_eq!(after.node_id, None);
    assert!(after.disconnected_at.is_some());
    assert_lost(&world, command).await;
    assert_eq!(station.closed().await, 1012);
    let late = handshake(node.address, "CP-1", Some(&KEY), Some(Version::V16));
    assert_eq!(status(connect_async(late).await), 503);
}
