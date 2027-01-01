//! What an OCPP 1.6 station reports, and what is kept of it.

use chrono::{DateTime, TimeDelta, Utc};
use ocpp::Version;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::support::{Node, Station, TIMING, World, minutes_ago};

async fn connected(db: PgPool) -> (World, Node, Station) {
    let world = World::new(db).await;
    world.station("CP-1").await;
    let node = Node::start(&world.db, TIMING).await;
    let station = Station::connect(&node, "CP-1", Version::V16).await;
    (world, node, station)
}

fn start(card: &str, at: DateTime<Utc>) -> Value {
    json!({ "connectorId": 1, "idTag": card, "meterStart": 1_000, "timestamp": at })
}

fn stop(transaction: &Value, meter_stop: i64, at: DateTime<Utc>) -> Value {
    json!({ "transactionId": transaction, "meterStop": meter_stop, "timestamp": at })
}

fn meter_values(transaction: &Value, at: DateTime<Utc>, sampled: &Value) -> Value {
    let mut values = json!({
        "connectorId": 1,
        "meterValue": [{ "timestamp": at, "sampledValue": sampled }],
    });
    if !transaction.is_null() {
        values["transactionId"] = transaction.clone();
    }
    values
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_session_runs_from_the_first_report_to_the_bill(db: PgPool) {
    let (world, _node, mut station) = connected(db).await;
    let card = world.card("CARD").await;
    let started_at = minutes_ago(60);
    let minute = |minute| started_at + TimeDelta::minutes(minute);

    let hardware = json!({ "chargePointVendor": "Vendor", "chargePointModel": "Model" });
    let boot = station.call("BootNotification", hardware).await;
    assert_eq!(boot["status"], "Accepted");
    assert_eq!(boot["interval"], 300);

    let session = station
        .call("StartTransaction", start("CARD", started_at))
        .await;
    assert_eq!(session["idTagInfo"]["status"], "Accepted");
    let transaction = &session["transactionId"];
    let sampled = json!([
        { "value": "6000" },
        { "value": "7.4", "measurand": "Power.Active.Import", "unit": "kW" },
        { "value": "55", "measurand": "SoC", "unit": "Percent" },
    ]);
    let values = meter_values(transaction, minute(20), &sampled);
    station.call("MeterValues", values).await;
    let running = &world.sessions().await[0];
    assert_eq!(running.started_at, started_at);
    assert_eq!(running.token_id, Some(card));
    assert_eq!(running.meter_wh, Some(6_000));
    assert_eq!(running.power_w, Some(7_400));
    assert_eq!(running.soc_percent, Some(55));

    let full = json!({
        "connectorId": 1,
        "errorCode": "NoError",
        "status": "SuspendedEV",
        "timestamp": minute(30),
    });
    station.call("StatusNotification", full).await;
    let mut end = stop(transaction, 11_000, minute(50));
    end["reason"] = "EVDisconnected".into();
    assert_eq!(station.call("StopTransaction", end).await, json!({}));
    let ended = &world.sessions().await[0];
    assert_eq!(ended.ended_at, Some(minute(50)));
    assert_eq!(ended.stop_reason.as_deref(), Some("EVDisconnected"));
    assert_eq!(ended.meter_wh, Some(11_000));
    // 10 kWh at 0.50 and 20 minutes of parking at 0.10, plus 20 %.
    assert_eq!(ended.total(), Some(840));
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn messages_repeated_after_a_lost_connection_change_nothing(db: PgPool) {
    let (world, node, mut station) = connected(db).await;
    let start = start("CARD", minutes_ago(60));
    let first = station.call("StartTransaction", start.clone()).await;

    let mut station = Station::connect(&node, "CP-1", Version::V16).await;
    assert_eq!(station.call("StartTransaction", start).await, first);
    assert_eq!(world.sessions().await.len(), 1);

    let stop = stop(&first["transactionId"], 11_000, minutes_ago(10));
    station.call("StopTransaction", stop.clone()).await;
    let bill = world.sessions().await[0].total();
    let mut station = Station::connect(&node, "CP-1", Version::V16).await;
    station.call("StopTransaction", stop).await;
    assert_eq!(world.sessions().await[0].total(), bill);
    assert_eq!(world.events("session.ended").await.len(), 1);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_station_learns_what_is_wrong_with_a_card(db: PgPool) {
    let (world, _node, mut station) = connected(db).await;
    for card in ["CARD", "BLOCKED", "EXPIRED"] {
        world.card(card).await;
    }
    sqlx::query(
        "UPDATE tokens SET enabled = value <> 'BLOCKED',
            expires_at = CASE value WHEN 'EXPIRED' THEN now() END",
    )
    .execute(&world.db)
    .await
    .unwrap();

    for (card, status) in [
        ("CARD", "Accepted"),
        ("card", "Accepted"),
        ("OTHER", "Invalid"),
        ("BLOCKED", "Blocked"),
        ("EXPIRED", "Expired"),
    ] {
        let answer = station.call("Authorize", json!({ "idTag": card })).await;
        assert_eq!(answer["idTagInfo"]["status"], status, "{card}");
    }

    // The energy has to be accounted for even if nobody pays for it.
    let answer = station
        .call("StartTransaction", start("OTHER", minutes_ago(5)))
        .await;
    assert_eq!(answer["idTagInfo"]["status"], "Invalid");
    assert_eq!(world.sessions().await[0].token_id, None);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn energy_is_read_in_every_form_that_stations_use(db: PgPool) {
    let (world, _node, mut station) = connected(db).await;
    let started_at = minutes_ago(60);
    let session = station
        .call("StartTransaction", start("CARD", started_at))
        .await;
    let transaction = &session["transactionId"];

    for (minute, transaction, sampled, meter_wh) in [
        (1, transaction, json!([{ "value": "2000" }]), 2_000),
        (
            2,
            transaction,
            json!([{ "value": "3.5", "unit": "kWh" }]),
            3_500,
        ),
        (
            3,
            transaction,
            json!([
                { "value": "1500", "phase": "L1" },
                { "value": "1500", "phase": "L2" },
                { "value": "1000", "phase": "L3" },
            ]),
            4_000,
        ),
        // The inlet also measures what the station itself uses.
        (
            4,
            transaction,
            json!([
                { "value": "9000", "location": "Inlet" },
                { "value": "4500", "location": "Outlet" },
            ]),
            4_500,
        ),
        // The transaction is optional.
        (5, &Value::Null, json!([{ "value": "5000" }]), 5_000),
        (6, &json!(4711), json!([{ "value": "6000" }]), 5_000),
    ] {
        let at = started_at + TimeDelta::minutes(minute);
        let values = meter_values(transaction, at, &sampled);
        assert_eq!(station.call("MeterValues", values).await, json!({}));
        let stored = world.sessions().await[0].meter_wh;
        assert_eq!(stored, Some(meter_wh), "{sampled}");
    }
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_station_cannot_end_the_session_of_another(db: PgPool) {
    let (world, node, mut station) = connected(db).await;
    world.station("CP-2").await;
    let session = station
        .call("StartTransaction", start("CARD", minutes_ago(60)))
        .await;
    let transaction = &session["transactionId"];

    let mut other = Station::connect(&node, "CP-2", Version::V16).await;
    let ended_at = minutes_ago(10);
    let answer = other
        .call("StopTransaction", stop(transaction, 5_000, ended_at))
        .await;
    // It would only repeat what is refused.
    assert_eq!(answer, json!({}));
    assert_eq!(world.sessions().await[0].ended_at, None);
    let unmatched = json!({
        "transaction": transaction,
        "ended_at": ended_at,
        "meter_wh": 5_000,
        "stop_reason": "Local",
    });
    assert_eq!(world.events("session.unmatched").await, [unmatched]);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_fault_is_recorded_once(db: PgPool) {
    let (world, _node, mut station) = connected(db).await;
    let fault = json!({
        "connectorId": 1,
        "errorCode": "GroundFailure",
        "info": "residual current",
        "status": "Faulted",
    });
    for _ in 0..2 {
        station.call("StatusNotification", fault.clone()).await;
    }
    let of_connector = json!({
        "evse_id": 1,
        "connector_id": 1,
        "error": "GroundFailure, residual current",
    });
    assert_eq!(world.events("station.faulted").await, [of_connector]);

    // Connector 0 is the station itself.
    let fault = json!({ "connectorId": 0, "errorCode": "InternalError", "status": "Faulted" });
    station.call("StatusNotification", fault).await;
    let faults = world.events("station.faulted").await;
    assert_eq!(faults[1], json!({ "error": "InternalError" }));
    let evses: Vec<i32> = sqlx::query_scalar("SELECT evse_id FROM evses")
        .fetch_all(&world.db)
        .await
        .unwrap();
    assert_eq!(evses, [1]);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_refusal_says_what_is_wrong(db: PgPool) {
    let (_world, _node, mut station) = connected(db).await;
    for (action, payload, code) in [
        ("Reboot", json!({}), "NotImplemented"),
        // The specification spells it like this.
        ("Authorize", json!({}), "OccurenceConstraintViolation"),
        (
            "Authorize",
            json!({ "idTag": 5 }),
            "TypeConstraintViolation",
        ),
        (
            "StatusNotification",
            json!({ "connectorId": 101, "errorCode": "NoError", "status": "Available" }),
            "PropertyConstraintViolation",
        ),
    ] {
        assert_eq!(station.refused(action, payload).await, code, "{action}");
    }
    // It was a bad message, not a bad connection.
    station.call("Heartbeat", json!({})).await;
}
