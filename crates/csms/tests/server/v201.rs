//! What an OCPP 2.0.1 station reports, and what is kept of it.

use chrono::{DateTime, TimeDelta, Utc};
use ocpp::Version;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::support::{Node, Station, TIMING, World, minutes_ago};

async fn connected(db: PgPool) -> (World, Node, Station) {
    let world = World::new(db).await;
    world.station("CP-1").await;
    let node = Node::start(&world.db, TIMING).await;
    let station = Station::connect(&node, "CP-1", Version::V201).await;
    (world, node, station)
}

/// A `TransactionEvent` that says nothing but what every one has to say.
fn event(transaction: &str, kind: &str, trigger: &str, seq_no: u32, at: DateTime<Utc>) -> Value {
    json!({
        "eventType": kind,
        "triggerReason": trigger,
        "seqNo": seq_no,
        "timestamp": at,
        "transactionInfo": { "transactionId": transaction },
    })
}

fn id_token(value: &str) -> Value {
    json!({ "idToken": value, "type": "ISO14443" })
}

/// A reading of the energy register in its default unit.
fn register(at: DateTime<Utc>, wh: u32) -> Value {
    json!({ "timestamp": at, "sampledValue": [{ "value": wh }] })
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_session_runs_from_the_first_report_to_the_bill(db: PgPool) {
    let (world, _node, mut station) = connected(db).await;
    let card = world.card("CARD").await;
    let started_at = minutes_ago(60);
    let minute = |minute| started_at + TimeDelta::minutes(minute);

    let hardware = json!({
        "reason": "PowerUp",
        "chargingStation": { "vendorName": "Vendor", "model": "Model" },
    });
    let boot = station.call("BootNotification", hardware).await;
    assert_eq!(boot["status"], "Accepted");
    assert_eq!(boot["interval"], 300);

    let mut start = event("TX-1", "Started", "Authorized", 0, started_at);
    start["evse"] = json!({ "id": 1, "connectorId": 1 });
    start["idToken"] = id_token("CARD");
    start["meterValue"] = json!([register(started_at, 1_000)]);
    let answer = station.call("TransactionEvent", start).await;
    assert_eq!(answer["idTokenInfo"]["status"], "Accepted");

    let mut periodic = event("TX-1", "Updated", "MeterValuePeriodic", 1, minute(20));
    periodic["meterValue"] = json!([
        {
            "timestamp": minute(10),
            "sampledValue": [
                { "value": 3.5, "unitOfMeasure": { "unit": "kWh" } },
            ],
        },
        {
            "timestamp": minute(20),
            "sampledValue": [
                { "value": 6000, "unitOfMeasure": { "unit": "Wh" } },
                {
                    "value": 7.4,
                    "measurand": "Power.Active.Import",
                    "unitOfMeasure": { "unit": "kW" },
                },
                { "value": 55, "measurand": "SoC", "unitOfMeasure": { "unit": "Percent" } },
            ],
        },
    ]);
    assert_eq!(station.call("TransactionEvent", periodic).await, json!({}));
    let running = &world.sessions().await[0];
    assert_eq!(running.started_at, started_at);
    assert_eq!(running.token_id, Some(card));
    assert_eq!(running.meter_start_wh, Some(1_000));
    assert_eq!(running.meter_wh, Some(6_000));
    assert_eq!(running.power_w, Some(7_400));
    assert_eq!(running.soc_percent, Some(55));

    for (seq_no, state, at) in [(2, "SuspendedEV", minute(30)), (3, "Charging", minute(40))] {
        let mut changed = event("TX-1", "Updated", "ChargingStateChanged", seq_no, at);
        changed["transactionInfo"]["chargingState"] = state.into();
        station.call("TransactionEvent", changed).await;
    }
    let mut end = event("TX-1", "Ended", "EVCommunicationLost", 4, minute(50));
    end["transactionInfo"]["stoppedReason"] = "EVDisconnected".into();
    end["meterValue"] = json!([register(minute(50), 11_000)]);
    let answer = station.call("TransactionEvent", end).await;

    let ended = &world.sessions().await[0];
    assert_eq!(ended.ended_at, Some(minute(50)));
    assert_eq!(ended.stop_reason.as_deref(), Some("EVDisconnected"));
    assert_eq!(ended.meter_wh, Some(11_000));
    assert_eq!(ended.power_w, None);
    // 10 kWh at 0.50 and 10 minutes of parking at 0.10, plus 20 %.
    assert_eq!(ended.total(), Some(720));
    assert_eq!(answer, json!({ "totalCost": 7.2 }));
    let register: Vec<i64> =
        sqlx::query_scalar("SELECT energy_wh FROM meter_values ORDER BY sampled_at")
            .fetch_all(&world.db)
            .await
            .unwrap();
    assert_eq!(register, [1_000, 3_500, 6_000, 11_000]);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn card_and_cable_may_come_in_either_order(db: PgPool) {
    let (world, _node, mut station) = connected(db).await;
    let card = world.card("CARD").await;
    let at = minutes_ago(5);
    let card_shown = ("idToken", id_token("CARD"), "Authorized");
    let plugged_in = |evse| ("evse", json!({ "id": evse }), "CablePluggedIn");

    for (transaction, steps, sessions_after_first) in [
        // Nothing can charge before something is plugged in.
        ("TX-1", [card_shown.clone(), plugged_in(1)], 0),
        ("TX-2", [plugged_in(2), card_shown.clone()], 2),
    ] {
        for (seq_no, (field, value, trigger)) in (0..).zip(steps) {
            let kind = if seq_no == 0 { "Started" } else { "Updated" };
            let mut report = event(transaction, kind, trigger, seq_no, at);
            report[field] = value;
            station.call("TransactionEvent", report).await;
            if seq_no == 0 {
                let sessions = world.sessions().await.len();
                assert_eq!(sessions, sessions_after_first, "{transaction}");
            }
        }
        let session = world.sessions().await.pop().unwrap();
        assert_eq!(session.token_id, Some(card), "{transaction}");
    }
    assert_eq!(world.sessions().await.len(), 2);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_card_without_a_vehicle_leaves_nothing_behind(db: PgPool) {
    let (world, _node, mut station) = connected(db).await;
    let mut start = event("TX-1", "Started", "Authorized", 0, minutes_ago(5));
    start["idToken"] = id_token("CARD");
    station.call("TransactionEvent", start).await;

    let mut end = event("TX-1", "Ended", "EVConnectTimeout", 1, minutes_ago(4));
    end["transactionInfo"]["stoppedReason"] = "Timeout".into();
    assert_eq!(station.call("TransactionEvent", end).await, json!({}));
    assert!(world.sessions().await.is_empty());
    assert!(world.events("session.unmatched").await.is_empty());
    let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM pending_transactions")
        .fetch_one(&world.db)
        .await
        .unwrap();
    assert_eq!(pending, 0);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn messages_repeated_after_a_lost_connection_change_nothing(db: PgPool) {
    let (world, node, mut station) = connected(db).await;
    world.card("CARD").await;
    let started_at = minutes_ago(60);
    let mut start = event("TX-1", "Started", "Authorized", 0, started_at);
    start["evse"] = json!({ "id": 1 });
    start["idToken"] = id_token("CARD");
    start["meterValue"] = json!([register(started_at, 1_000)]);
    let first = station.call("TransactionEvent", start.clone()).await;

    let mut station = Station::connect(&node, "CP-1", Version::V201).await;
    assert_eq!(station.call("TransactionEvent", start).await, first);
    assert_eq!(world.sessions().await.len(), 1);
    assert_eq!(world.events("session.started").await.len(), 1);

    let ended_at = minutes_ago(10);
    let mut end = event("TX-1", "Ended", "StopAuthorized", 1, ended_at);
    end["meterValue"] = json!([register(ended_at, 11_000)]);
    let first = station.call("TransactionEvent", end.clone()).await;
    assert_eq!(first, json!({ "totalCost": 6.0 }));

    let mut station = Station::connect(&node, "CP-1", Version::V201).await;
    assert_eq!(station.call("TransactionEvent", end).await, first);
    let sessions = world.sessions().await;
    assert_eq!(sessions.len(), 1);
    // A reason may only be left out if it is this one.
    assert_eq!(sessions[0].stop_reason.as_deref(), Some("Local"));
    assert_eq!(world.events("session.ended").await.len(), 1);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn the_end_of_an_unknown_transaction_does_not_end_another(db: PgPool) {
    let (world, _node, mut station) = connected(db).await;
    let mut start = event("TX-1", "Started", "CablePluggedIn", 0, minutes_ago(20));
    start["evse"] = json!({ "id": 1 });
    station.call("TransactionEvent", start).await;

    let ended_at = minutes_ago(10);
    let mut end = event("TX-9", "Ended", "StopAuthorized", 7, ended_at);
    end["evse"] = json!({ "id": 1 });
    end["meterValue"] = json!([register(ended_at, 5_000)]);
    // It would only repeat what is refused.
    assert_eq!(station.call("TransactionEvent", end).await, json!({}));
    let sessions = world.sessions().await;
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].ended_at, None);
    let unmatched = json!({
        "transaction": "TX-9",
        "ended_at": ended_at,
        "meter_wh": 5_000,
        "stop_reason": "Local",
    });
    assert_eq!(world.events("session.unmatched").await, [unmatched]);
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
        ("OTHER", "Unknown"),
        ("BLOCKED", "Blocked"),
        ("EXPIRED", "Expired"),
    ] {
        let request = json!({ "idToken": id_token(card) });
        let answer = station.call("Authorize", request).await;
        assert_eq!(answer["idTokenInfo"]["status"], status, "{card}");
    }

    // The energy has to be accounted for even if nobody pays for it.
    let mut start = event("TX-1", "Started", "Authorized", 0, minutes_ago(5));
    start["evse"] = json!({ "id": 1 });
    start["idToken"] = id_token("OTHER");
    let answer = station.call("TransactionEvent", start).await;
    assert_eq!(answer["idTokenInfo"]["status"], "Unknown");
    assert_eq!(world.sessions().await[0].token_id, None);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_refusal_says_what_is_wrong(db: PgPool) {
    let (world, _node, mut station) = connected(db).await;
    let mut far = event("TX-1", "Started", "CablePluggedIn", 0, minutes_ago(5));
    far["evse"] = json!({ "id": 101 });
    for (action, payload, code) in [
        ("Reboot", json!({}), "NotImplemented"),
        ("Authorize", json!({}), "OccurrenceConstraintViolation"),
        (
            "Authorize",
            json!({ "idToken": "CARD" }),
            "TypeConstraintViolation",
        ),
        ("TransactionEvent", far, "PropertyConstraintViolation"),
    ] {
        assert_eq!(station.refused(action, payload).await, code, "{action}");
    }
    // It was a bad message, not a bad connection.
    station.call("Heartbeat", json!({})).await;
    assert!(world.sessions().await.is_empty());
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_fault_and_the_alert_that_explains_it_are_told_apart(db: PgPool) {
    let (world, _node, mut station) = connected(db).await;
    let alert = json!({
        "generatedAt": Utc::now(),
        "seqNo": 0,
        "eventData": [{
            "eventId": 1,
            "timestamp": Utc::now(),
            "trigger": "Alerting",
            "actualValue": "true",
            "techCode": "E17",
            "eventNotificationType": "HardWiredNotification",
            "component": { "name": "GroundFaultProtection", "evse": { "id": 1 } },
            "variable": { "name": "Problem" },
        }],
    });
    station.call("NotifyEvent", alert).await;
    let fault = json!({
        "timestamp": Utc::now(),
        "connectorStatus": "Faulted",
        "evseId": 1,
        "connectorId": 1,
    });
    station.call("StatusNotification", fault).await;

    let faults = world.events("station.faulted").await;
    assert_eq!(
        faults,
        [json!({ "evse_id": 1, "connector_id": 1, "error": null })]
    );
    let alerts = world.events("station.alert").await;
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0]["alerts"][0]["code"], "E17");
}
