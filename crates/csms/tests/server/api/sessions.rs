//! Sessions, their bills and what was measured during them.

use chrono::{DateTime, TimeDelta, Utc};
use csms::sessions::{self, End, Reading, Start};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::Client;
use crate::support::{Node, TIMING, World, minutes_ago};

/// Starts a session with a register of 1 kWh.
async fn start(db: &PgPool, station: Uuid, evse_id: i32, at: DateTime<Utc>) -> Uuid {
    let mut tx = db.begin().await.unwrap();
    let reference = Uuid::new_v4().to_string();
    let start = Start {
        station,
        evse_id,
        connector_id: Some(1),
        reference: &reference,
        token: None,
        at,
        meter_wh: Some(1_000),
    };
    let session = sessions::start(&mut tx, &start).await.unwrap();
    tx.commit().await.unwrap();
    session.id
}

async fn end(db: &PgPool, session: Uuid, at: DateTime<Utc>, meter_wh: i64) {
    let mut tx = db.begin().await.unwrap();
    let end = End {
        session,
        at,
        meter_wh: Some(meter_wh),
        reason: Some("Local"),
        readings: &[],
    };
    sessions::end(&mut tx, &end).await.unwrap();
    tx.commit().await.unwrap();
}

fn reading(at: DateTime<Utc>, energy_wh: i64) -> Reading {
    Reading {
        at,
        energy_wh: Some(energy_wh),
        power_w: Some(7_400),
        current_ma: Some(16_000),
        soc_percent: Some(55),
    }
}

async fn store(db: &PgPool, session: Uuid, readings: &[Reading]) {
    let mut tx = db.begin().await.unwrap();
    let sessions = vec![session; readings.len()];
    sessions::store_readings(&mut tx, &sessions, readings)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_running_session_is_priced_now_and_an_ended_one_keeps_its_bill(db: PgPool) {
    let world = World::new(db.clone()).await;
    let station = world.station("CP-1").await;
    let node = Node::start(&db, TIMING).await;
    let (client, _) = Client::with_role(&node, "viewer").await;
    let started_at = minutes_ago(60);
    let session = start(&db, station, 1, started_at).await;
    let path = format!("/sessions/{session}");

    let metered_at = started_at + TimeDelta::minutes(10);
    store(&db, session, &[reading(metered_at, 3_000)]).await;
    let running = client.get(&path).await;
    assert_eq!(running.status, 200, "{}", running.body);
    let body = &running.body;
    assert_eq!(body["station_id"], json!(station));
    assert_eq!(body["evse_id"], 1);
    assert_eq!(body["connector_id"], 1);
    assert_eq!(body["started_at"], json!(started_at));
    assert_eq!(body["ended_at"], Value::Null);
    assert_eq!(body["energy_wh"], 2_000);
    assert_eq!(body["power_w"], 7_400);
    assert_eq!(body["soc_percent"], 55);
    assert_eq!(body["metered_at"], json!(metered_at));
    assert!(body["tariff_id"].is_string());
    // 2 kWh at 0.50, plus 20 %.
    assert_eq!(body["bill"]["total"], 120);
    let listed = client.get("/sessions").await.body;
    assert_eq!(listed["items"][0]["energy_wh"], 2_000);
    assert_eq!(listed["items"][0]["bill"], Value::Null);

    let later = started_at + TimeDelta::minutes(20);
    store(&db, session, &[reading(later, 6_000)]).await;
    assert_eq!(client.get(&path).await.body["bill"]["total"], 300);

    end(&db, session, started_at + TimeDelta::minutes(30), 11_000).await;
    // Not what pricing it again would give.
    sqlx::query("UPDATE sessions SET bill = jsonb_set(bill, '{total}', '1')")
        .execute(&db)
        .await
        .unwrap();
    let ended = client.get(&path).await.body;
    assert_eq!(ended["stop_reason"], "Local");
    assert_eq!(ended["energy_wh"], 10_000);
    assert_eq!(ended["power_w"], Value::Null);
    assert_eq!(ended["bill"]["total"], 1);
    let listed = client.get("/sessions").await.body;
    assert_eq!(listed["items"], json!([ended]));

    let unknown = format!("/sessions/{}", Uuid::nil());
    assert_eq!(client.get(&unknown).await.status, 404);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn sessions_are_found_by_site_station_and_state(db: PgPool) {
    let world = World::new(db.clone()).await;
    let first = world.station("CP-1").await;
    let second = world.station("CP-2").await;
    let elsewhere = world.station("CP-3").await;
    let other_site: Uuid = sqlx::query_scalar(
        "INSERT INTO sites (name, time_zone, grid_limit_ma) VALUES ('Depot', 'UTC', 32000)
        RETURNING id",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query("UPDATE stations SET site_id = $2 WHERE id = $1")
        .bind(elsewhere)
        .bind(other_site)
        .execute(&db)
        .await
        .unwrap();
    let at = minutes_ago(60);
    let ended = start(&db, first, 1, at).await;
    end(&db, ended, at, 1_000).await;
    let running = start(&db, first, 1, at).await;
    let neighbour = start(&db, second, 1, at).await;
    let away = start(&db, elsewhere, 1, at).await;
    let node = Node::start(&db, TIMING).await;
    let (client, _) = Client::with_role(&node, "viewer").await;

    let site = world.site;
    for (query, expected) in [
        (String::new(), vec![away, neighbour, running, ended]),
        (format!("site_id={site}"), vec![neighbour, running, ended]),
        (format!("station_id={first}"), vec![running, ended]),
        ("running=true".into(), vec![away, neighbour, running]),
        ("running=false".into(), vec![ended]),
        (
            format!("site_id={site}&running=true"),
            vec![neighbour, running],
        ),
        (format!("station_id={first}&running=true"), vec![running]),
        (format!("station_id={first}&running=false"), vec![ended]),
        (format!("station_id={first}&site_id={other_site}"), vec![]),
    ] {
        let answer = client.get(&format!("/sessions?{query}")).await;
        assert_eq!(answer.status, 200, "{query}: {}", answer.body);
        let found: Vec<_> = answer.body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|session| session["id"].clone())
            .collect();
        assert_eq!(json!(found), json!(expected), "{query}");
    }

    let page = client.get("/sessions?limit=2").await.body;
    assert_eq!(page["next"], json!(neighbour));
    let rest = client.get(&format!("/sessions?before={neighbour}")).await;
    assert_eq!(rest.body["items"][0]["id"], json!(running));
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn of_each_second_the_last_reading_is_shown(db: PgPool) {
    let world = World::new(db.clone()).await;
    let station = world.station("CP-1").await;
    let node = Node::start(&db, TIMING).await;
    let (client, _) = Client::with_role(&node, "viewer").await;
    let started_at = minutes_ago(60);
    let session = start(&db, station, 1, started_at).await;
    let after = |millis| started_at + TimeDelta::milliseconds(millis);
    let readings = [
        reading(after(1_500), 1_300),
        reading(after(200), 1_100),
        reading(after(700), 1_200),
    ];
    store(&db, session, &readings).await;

    let path = format!("/sessions/{session}/meter-values");
    let answer = client.get(&path).await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    let point = |millis, energy_wh| {
        json!({
            "at": after(millis),
            "energy_wh": energy_wh,
            "power_w": 7_400,
            "current_ma": 16_000,
            "soc_percent": 55,
        })
    };
    assert_eq!(answer.body, json!([point(700, 200), point(1_500, 300)]));

    let unknown = format!("/sessions/{}/meter-values", Uuid::nil());
    assert_eq!(client.get(&unknown).await.status, 404);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn many_meter_values_are_thinned_out(db: PgPool) {
    let world = World::new(db.clone()).await;
    let station = world.station("CP-1").await;
    let node = Node::start(&db, TIMING).await;
    let (client, _) = Client::with_role(&node, "viewer").await;
    let started_at = minutes_ago(60);
    let session = start(&db, station, 1, started_at).await;
    // The clock of the station was behind at first: a quarter of them are from before the start.
    sqlx::query(
        "INSERT INTO meter_values (session_id, sampled_at, energy_wh)
        SELECT $1, $2 + make_interval(secs => n - 500), 1000 + n FROM generate_series(1, 2000) n",
    )
    .bind(session)
    .bind(started_at)
    .execute(&db)
    .await
    .unwrap();

    let path = format!("/sessions/{session}/meter-values");
    let body = client.get(&path).await.body;
    let points = body.as_array().unwrap();
    assert!((450..=501).contains(&points.len()), "{}", points.len());
    let last = points.last().unwrap();
    assert_eq!(last["at"], json!(started_at + TimeDelta::seconds(1_500)));
    assert_eq!(last["energy_wh"], 2_000);
    let times: Vec<DateTime<Utc>> = points
        .iter()
        .map(|point| serde_json::from_value(point["at"].clone()).unwrap())
        .collect();
    assert!(times.is_sorted());
}
