//! The state of the whole installation in a few numbers.

use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::Client;
use crate::support::{Node, TIMING, World};

/// A session that started two days ago. Without an age it is still running.
async fn session(db: &PgPool, station: Uuid, ended_hours_ago: Option<i32>, power_w: i32, wh: i64) {
    sqlx::query(
        "INSERT INTO sessions (station_id, evse_id, reference, started_at, ended_at, power_w,
            meter_start_wh, meter_wh)
        VALUES ($1, 1, gen_random_uuid(), now() - interval '2 days',
            now() - make_interval(hours => $2), $3, 1000, 1000 + $4)",
    )
    .bind(station)
    .bind(ended_hours_ago)
    .bind(power_w)
    .bind(wh)
    .execute(db)
    .await
    .unwrap();
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn the_overview_sums_up_what_is_going_on(db: PgPool) {
    let node = Node::start(&db, TIMING).await;
    let (client, _) = Client::with_role(&node, "viewer").await;
    let nothing = client.get("/overview").await;
    assert_eq!(nothing.status, 200, "{}", nothing.body);
    let zeros = json!({
        "sites": 0, "stations": 0, "stations_connected": 0, "connectors_faulted": 0,
        "sessions_running": 0, "power_w": 0, "energy_wh": 0,
    });
    assert_eq!(nothing.body, zeros);

    let world = World::new(db.clone()).await;
    sqlx::query(
        "INSERT INTO sites (name, time_zone, grid_limit_ma)
        VALUES ('Depot', 'UTC', 32000), ('Yard', 'UTC', 32000)",
    )
    .execute(&db)
    .await
    .unwrap();
    let connected = world.station("CP-1").await;
    let offline = world.station("CP-2").await;
    sqlx::query("UPDATE stations SET node_id = $2, connected_at = now() WHERE id = $1")
        .bind(connected)
        .bind(node.app.node)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "WITH evse AS (
            INSERT INTO evses (station_id, evse_id, granted_ma) VALUES ($1, 1, 32000)
        )
        INSERT INTO connectors (station_id, evse_id, connector_id, status, changed_at)
        SELECT $1, 1, id, status::connector_status, now() FROM unnest(
            ARRAY['faulted', 'faulted', 'faulted', 'faulted', 'available']
        ) WITH ORDINALITY AS c (status, id)",
    )
    .bind(offline)
    .execute(&db)
    .await
    .unwrap();
    session(&db, connected, None, 7000, 300).await;
    session(&db, offline, None, 4000, 500).await;
    session(&db, connected, Some(1), 9000, 2500).await;
    session(&db, connected, Some(23), 0, 40).await;
    session(&db, connected, Some(25), 0, 8000).await;

    let overview = client.get("/overview").await;
    let expected = json!({
        "sites": 3, "stations": 2, "stations_connected": 1, "connectors_faulted": 4,
        "sessions_running": 2, "power_w": 11000, "energy_wh": 2540,
    });
    assert_eq!(overview.body, expected);
}
