//! Sites as operators manage them, and how their grid connection is shared.

use ocpp::Version;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::Client;
use crate::support::{
    Node, Request, Station, TIMING, World, blocked, eventually, hinted, listening, minutes_ago,
};

/// The current in A that the server asks for.
fn limit(request: &Request) -> f64 {
    assert_eq!(request.action, "SetChargingProfile");
    let schedule = &request.payload["csChargingProfiles"]["chargingSchedule"];
    schedule["chargingSchedulePeriod"][0]["limit"]
        .as_f64()
        .unwrap()
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_site_is_added_and_changed(db: PgPool) {
    let node = Node::start(&db, TIMING).await;
    let (client, operator) = Client::with_role(&node, "operator").await;
    let mut updates = listening(&node).await;

    let new = json!({ "name": "Depot", "time_zone": "Europe/Berlin", "grid_limit_ma": 6_000 });
    let added = client.post("/sites", new.clone()).await;
    assert_eq!(added.status, 201, "{}", added.body);
    assert_eq!(added.body["tariff_id"], Value::Null);
    let id: Uuid = added.body["id"].as_str().unwrap().parse().unwrap();
    hinted(&mut updates, |hint| hint.sites.contains(&id)).await;
    let path = format!("/sites/{id}");
    assert_eq!(client.get(&path).await.body, added.body);
    let list = client.get("/sites").await.body;
    assert_eq!(list, json!({ "items": [added.body], "next": null }));

    let tariff: Uuid = sqlx::query_scalar(
        "INSERT INTO tariffs (name, definition) VALUES ('Night', '{}') RETURNING id",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let edit = json!({
        "name": "Depot North",
        "time_zone": "Asia/Bangkok",
        "grid_limit_ma": 10_000_000,
        "tariff_id": tariff,
    });
    let changed = client.put(&path, edit.clone()).await;
    assert_eq!(changed.status, 200, "{}", changed.body);
    let mut expected = edit.clone();
    expected["id"] = added.body["id"].clone();
    expected["created_at"] = added.body["created_at"].clone();
    assert_eq!(changed.body, expected);
    assert_eq!(client.get(&path).await.body, expected);
    hinted(&mut updates, |hint| hint.sites.contains(&id)).await;

    for (field, value) in [
        ("time_zone", json!("Europe/Atlantis")),
        ("tariff_id", json!(Uuid::nil())),
        ("grid_limit_ma", json!(5_999)),
        ("grid_limit_ma", json!(10_000_001)),
    ] {
        let mut wrong = edit.clone();
        wrong[field] = value.clone();
        let changed = client.put(&path, wrong.clone()).await;
        wrong["name"] = "Another".into();
        for answer in [changed, client.post("/sites", wrong).await] {
            assert_eq!(answer.status, 422, "{value}: {}", answer.body);
            assert_eq!(answer.body["field"], field, "{value}");
        }
    }
    let mut incomplete = edit.clone();
    incomplete.as_object_mut().unwrap().remove("tariff_id");
    assert_eq!(client.put(&path, incomplete).await.status, 422);
    let unknown = format!("/sites/{}", Uuid::nil());
    assert_eq!(client.put(&unknown, edit).await.status, 404);
    assert_eq!(client.get(&unknown).await.status, 404);
    assert_eq!(client.get(&format!("{unknown}/load")).await.status, 404);

    let events: Vec<(String, Uuid)> =
        sqlx::query_as("SELECT data->>'action', operator_id FROM events ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    let expected = ["site.created", "site.changed"].map(|action| (action.to_owned(), operator));
    assert_eq!(events, expected);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn the_load_of_a_site_follows_its_grid_limit(db: PgPool) {
    let world = World::new(db).await;
    let charging = world.station("CP-2").await;
    let idle = world.station("CP-1").await;
    sqlx::query("INSERT INTO evses (station_id, evse_id, granted_ma) VALUES ($1, 1, 6000)")
        .bind(idle)
        .execute(&world.db)
        .await
        .unwrap();
    let node = Node::start(&world.db, TIMING).await;
    let (client, _) = Client::with_role(&node, "operator").await;
    let mut station = Station::connect(&node, "CP-2", Version::V16).await;
    let free = json!({ "connectorId": 1, "errorCode": "NoError", "status": "Available" });
    station.call("StatusNotification", free).await;
    let default = station.request().await;
    station
        .answer(&default, json!({ "status": "Accepted" }))
        .await;
    let start = json!({
        "connectorId": 1, "idTag": "CARD", "meterStart": 0, "timestamp": minutes_ago(5),
    });
    station.call("StartTransaction", start).await;
    let raise = station.request().await;
    // The idle EVSE of the offline station keeps its 6 A.
    assert!((limit(&raise) - 26.0).abs() < f64::EPSILON);
    let sample = json!({ "value": "11000", "measurand": "Power.Active.Import", "unit": "W" });
    let values = json!({
        "connectorId": 1,
        "meterValue": [{ "timestamp": minutes_ago(1), "sampledValue": [sample] }],
    });
    station.call("MeterValues", values).await;
    eventually("the reading to be stored", async || {
        world.sessions().await[0].power_w == Some(11_000)
    })
    .await;
    let session: Uuid = sqlx::query_scalar("SELECT id FROM sessions")
        .fetch_one(&world.db)
        .await
        .unwrap();

    let path = format!("/sites/{}", world.site);
    let load = client.get(&format!("{path}/load")).await;
    assert_eq!(load.status, 200, "{}", load.body);
    let expected = json!({
        "grid_limit_ma": 32_000,
        "granted_ma": 32_000,
        "evses": [
            {
                "station_id": idle, "identity": "CP-1", "evse_id": 1, "connected": false,
                "max_current_ma": 32_000, "granted_ma": 6_000, "changing": false,
                "session_id": null, "power_w": null,
            },
            {
                "station_id": charging, "identity": "CP-2", "evse_id": 1, "connected": true,
                "max_current_ma": 32_000, "granted_ma": 26_000, "changing": true,
                "session_id": session, "power_w": 11_000,
            },
        ],
    });
    assert_eq!(load.body, expected);

    station
        .answer(&raise, json!({ "status": "Accepted" }))
        .await;
    station.call("Heartbeat", json!({})).await;
    let edit = json!({
        "name": "Garage", "time_zone": "Asia/Bangkok", "grid_limit_ma": 16_000,
        "tariff_id": null,
    });
    assert_eq!(client.put(&path, edit).await.status, 200);
    // Much sooner than the balancer would come around by itself.
    let lowered = station.request().await;
    assert!((limit(&lowered) - 10.0).abs() < f64::EPSILON);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_limit_is_checked_against_a_station_that_is_being_added(db: PgPool) {
    let world = World::new(db).await;
    world.station("CP-1").await;
    let node = Node::start(&world.db, TIMING).await;
    let (client, _) = Client::with_role(&node, "operator").await;
    let mut adding = world.db.begin().await.unwrap();
    sqlx::query("SELECT FROM sites WHERE id = $1 FOR NO KEY UPDATE")
        .bind(world.site)
        .execute(&mut *adding)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO stations (site_id, identity, key_hash, max_current_ma)
        VALUES ($1, 'CP-2', '', 32000)",
    )
    .bind(world.site)
    .execute(&mut *adding)
    .await
    .unwrap();
    // Enough for one station, not for two.
    let edit = json!({
        "name": "Garage", "time_zone": "Asia/Bangkok", "grid_limit_ma": 6_000,
        "tariff_id": null,
    });

    let path = format!("/sites/{}", world.site);
    let (answer, ()) = tokio::join!(client.put(&path, edit), async {
        blocked(&world.db).await;
        adding.commit().await.unwrap();
    });

    assert_eq!(answer.status, 422, "{}", answer.body);
    assert_eq!(answer.body["field"], "grid_limit_ma");
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_site_that_has_outgrown_its_limit_can_still_be_changed(db: PgPool) {
    let world = World::new(db).await;
    let station = world.station("CP-1").await;
    // Six EVSEs need 36 A, and the site has 32 A.
    sqlx::query(
        "INSERT INTO evses (station_id, evse_id, granted_ma)
        SELECT $1, generate_series(1, 6), 6000",
    )
    .bind(station)
    .execute(&world.db)
    .await
    .unwrap();
    let node = Node::start(&world.db, TIMING).await;
    let (client, _) = Client::with_role(&node, "operator").await;
    let path = format!("/sites/{}", world.site);

    for (grid_limit_ma, status, field) in [
        (32_000, 200, None),
        (33_000, 200, None),
        (32_000, 422, Some("grid_limit_ma")),
    ] {
        let edit = json!({
            "name": "Garage North", "time_zone": "Asia/Bangkok", "grid_limit_ma": grid_limit_ma,
            "tariff_id": null,
        });
        let answer = client.put(&path, edit).await;
        assert_eq!(answer.status, status, "{grid_limit_ma}: {}", answer.body);
        assert_eq!(answer.body["field"].as_str(), field, "{grid_limit_ma}");
    }
}
