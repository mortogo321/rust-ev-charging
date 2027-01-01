//! Sessions and their bills, without a connection.

use chrono::{DateTime, TimeDelta, Utc};
use csms::{
    billing,
    sessions::{self, End, Reading, Start},
};
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::support::World;

/// Counted from 15:00 in Bangkok, where the site is.
fn minute(minute: i64) -> DateTime<Utc> {
    DateTime::UNIX_EPOCH + TimeDelta::seconds(1_800_000_000) + TimeDelta::minutes(minute)
}

fn start(station: Uuid, reference: &str, at: i64) -> Start<'_> {
    Start {
        station,
        evse_id: 1,
        connector_id: Some(1),
        reference,
        token: None,
        at: minute(at),
        meter_wh: Some(1_000),
    }
}

fn end(session: Uuid, at: i64, meter_wh: i64) -> End<'static> {
    End {
        session,
        at: minute(at),
        meter_wh: Some(meter_wh),
        reason: Some("Local"),
        readings: &[],
    }
}

fn reading(at: i64, energy_wh: impl Into<Option<i64>>) -> Reading {
    Reading {
        at: minute(at),
        energy_wh: energy_wh.into(),
        power_w: None,
        current_ma: None,
        soc_percent: None,
    }
}

async fn store(db: &mut PgConnection, session: Uuid, readings: &[Reading]) {
    let sessions = vec![session; readings.len()];
    sessions::store_readings(db, &sessions, readings)
        .await
        .unwrap();
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_repeated_start_finds_the_session(db: PgPool) {
    let world = World::new(db).await;
    let station = world.station("CP-1").await;
    let mut db = world.db.acquire().await.unwrap();

    let first = sessions::start(&mut db, &start(station, "a", 0)).await;
    let first = first.unwrap();
    let again = sessions::start(&mut db, &start(station, "a", 0)).await;
    assert_eq!(again.unwrap(), first);
    assert_eq!(world.sessions().await.len(), 1);
    assert_eq!(world.events("session.started").await.len(), 1);

    sessions::end(&mut db, &end(first.id, 10, 2_000))
        .await
        .unwrap();
    let again = sessions::start(&mut db, &start(station, "a", 0)).await;
    assert!(!again.unwrap().running, "a late repetition starts nothing");
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_repeated_end_changes_nothing(db: PgPool) {
    let world = World::new(db).await;
    let station = world.station("CP-1").await;
    let mut db = world.db.acquire().await.unwrap();

    let session = sessions::start(&mut db, &start(station, "a", 0)).await;
    let session = session.unwrap().id;
    let bill = sessions::end(&mut db, &end(session, 10, 11_000)).await;
    let bill = bill.unwrap().unwrap();
    assert_eq!((bill.subtotal, bill.vat, bill.total), (500, 100, 600));

    let again = sessions::end(&mut db, &end(session, 20, 99_000)).await;
    assert_eq!(again.unwrap(), Some(bill));
    let stored = &world.sessions().await[0];
    assert_eq!(stored.ended_at, Some(minute(10)));
    assert_eq!(stored.meter_wh, Some(11_000));
    assert_eq!(world.events("session.ended").await.len(), 1);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_session_whose_end_got_lost_ends_with_the_next_one(db: PgPool) {
    let world = World::new(db).await;
    let station = world.station("CP-1").await;
    let mut db = world.db.acquire().await.unwrap();

    let lost = sessions::start(&mut db, &start(station, "a", 0)).await;
    let lost = lost.unwrap().id;
    store(&mut db, lost, &[reading(10, 5_000)]).await;
    let next = sessions::start(&mut db, &start(station, "b", 30)).await;
    let next = next.unwrap().id;

    let running = sessions::running(&mut db, station, 1).await;
    assert_eq!(running.unwrap(), Some(next));
    let stored = &world.sessions().await[0];
    assert_eq!(stored.ended_at, Some(minute(10)), "its last sign of life");
    assert_eq!(stored.stop_reason.as_deref(), Some("Superseded"));
    assert_eq!(stored.total(), Some(240));

    // The station was only late. Its limits belong to the next session by now.
    sqlx::query("UPDATE evses SET granted_ma = 16000")
        .execute(&mut *db)
        .await
        .unwrap();
    for _ in 0..2 {
        let bill = sessions::end(&mut db, &end(lost, 20, 11_000)).await;
        assert_eq!(bill.unwrap().unwrap().total, 600);
    }
    let stored = &world.sessions().await[0];
    assert_eq!(stored.ended_at, Some(minute(20)));
    assert_eq!(stored.stop_reason.as_deref(), Some("Local"));
    assert_eq!(stored.total(), Some(600));
    assert_eq!(world.evse(station, 1).await.granted_ma, 16_000);
    let running = sessions::running(&mut db, station, 1).await;
    assert_eq!(running.unwrap(), Some(next));
    let corrected: Vec<_> = world
        .events("session.ended")
        .await
        .iter()
        .map(|event| event["corrected"].clone())
        .collect();
    assert_eq!(corrected, [json!(false), json!(true)]);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn the_card_is_remembered_until_the_vehicle_is_plugged_in(db: PgPool) {
    let world = World::new(db).await;
    let station = world.station("CP-1").await;
    let card = world.card("CARD").await;
    let mut db = world.db.acquire().await.unwrap();

    for token in [None, Some(card), None] {
        sessions::expect(&mut db, station, "a", token)
            .await
            .unwrap();
    }
    sessions::start(&mut db, &start(station, "a", 0))
        .await
        .unwrap();
    assert_eq!(world.sessions().await[0].token_id, Some(card));

    let abandoned = sessions::abandon(&mut db, station, "a").await;
    assert!(!abandoned.unwrap(), "the session has taken its place");
    sessions::expect(&mut db, station, "b", None).await.unwrap();
    assert!(sessions::abandon(&mut db, station, "b").await.unwrap());
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn readings_add_up_in_any_order(db: PgPool) {
    let world = World::new(db).await;
    let station = world.station("CP-1").await;
    let mut db = world.db.acquire().await.unwrap();
    let unmetered = Start {
        meter_wh: None,
        ..start(station, "a", 0)
    };
    let session = sessions::start(&mut db, &unmetered).await.unwrap().id;

    // The values of one moment may come in several messages, or in one message several times.
    let power = Reading {
        power_w: Some(7_000),
        soc_percent: Some(40),
        ..reading(10, None)
    };
    store(&mut db, session, &[reading(10, 5_000)]).await;
    store(&mut db, session, &[power, reading(10, 4_990)]).await;
    let (energy, watts): (i64, i32) =
        sqlx::query_as("SELECT energy_wh, power_w FROM meter_values WHERE session_id = $1")
            .bind(session)
            .fetch_one(&mut *db)
            .await
            .unwrap();
    assert_eq!((energy, watts), (5_000, 7_000));

    let slower = Reading {
        power_w: Some(3_000),
        ..reading(20, 9_000)
    };
    let faster = Reading {
        power_w: Some(6_000),
        ..reading(15, 7_000)
    };
    store(&mut db, session, &[slower, faster]).await;
    // A register never goes back, whatever a broken meter says.
    store(&mut db, session, &[reading(30, 10)]).await;
    let stored = &world.sessions().await[0];
    assert_eq!(stored.meter_start_wh, Some(5_000));
    assert_eq!(stored.meter_wh, Some(9_000));
    assert_eq!(stored.power_w, Some(3_000));
    assert_eq!(stored.soc_percent, Some(40));
    assert_eq!(stored.metered_at, Some(minute(30)));
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_bill_follows_the_clock_at_the_site_and_the_parked_time(db: PgPool) {
    let world = World::new(db).await;
    world
        .charge(json!([
            {
                "components": [{ "dimension": "ENERGY", "price": "0.25", "step_size": 1 }],
                "restrictions": { "start_time": "15:30", "end_time": "16:00" },
            },
            {
                "components": [
                    { "dimension": "ENERGY", "price": "0.50", "step_size": 1 },
                    { "dimension": "PARKING_TIME", "price": "6", "step_size": 60 },
                ],
            },
        ]))
        .await;
    let station = world.station("CP-1").await;
    let mut db = world.db.acquire().await.unwrap();

    let session = sessions::start(&mut db, &start(station, "a", 0)).await;
    let session = session.unwrap().id;
    let readings = [reading(30, 11_000), reading(50, 21_000)];
    store(&mut db, session, &readings).await;
    for (idle, at) in [(true, 50), (true, 52)] {
        sessions::set_idle(&mut db, session, idle, minute(at))
            .await
            .unwrap();
    }

    // 10 kWh at 0.50, 10 kWh at 0.25, and the minutes parked so far at 0.10.
    let running = billing::price(&mut db, session, minute(55)).await;
    assert_eq!(running.unwrap().unwrap().subtotal, 500 + 250 + 50);
    let bill = sessions::end(&mut db, &end(session, 60, 21_000)).await;
    assert_eq!(bill.unwrap().unwrap().subtotal, 500 + 250 + 100);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_session_without_a_tariff_is_free(db: PgPool) {
    let world = World::new(db).await;
    sqlx::query("UPDATE sites SET tariff_id = NULL")
        .execute(&world.db)
        .await
        .unwrap();
    let station = world.station("CP-1").await;
    let mut db = world.db.acquire().await.unwrap();

    let session = sessions::start(&mut db, &start(station, "a", 0)).await;
    let bill = sessions::end(&mut db, &end(session.unwrap().id, 10, 2_000)).await;
    assert_eq!(bill.unwrap(), None);
    assert!(world.sessions().await[0].bill.is_none());
}
