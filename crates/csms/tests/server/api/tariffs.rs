//! Price lists as operators manage them. How sessions are billed is up to the module `sessions`.

use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::Client;
use crate::support::{Node, TIMING, World};

/// Energy costs 0.60 EUR per kWh from 18:00 to 22:00 and 0.30 otherwise, parking 6 EUR per hour,
/// plus 20 % VAT.
fn definition() -> Value {
    json!({
        "currency": "EUR",
        "vat_percent": "20",
        "elements": [
            {
                "components": [{ "dimension": "ENERGY", "price": "0.60", "step_size": 1 }],
                "restrictions": { "start_time": "18:00", "end_time": "22:00" },
            },
            { "components": [
                { "dimension": "ENERGY", "price": "0.30", "step_size": 1 },
                { "dimension": "PARKING_TIME", "price": "6", "step_size": 60 },
            ]},
        ],
    })
}

/// Bangkok is seven hours ahead of UTC, so this charge starts at 17:00 there.
fn preview() -> Value {
    json!({
        "definition": definition(),
        "time_zone": "Asia/Bangkok",
        "started_at": "2027-03-01T10:00:00Z",
        "charging_minutes": 120,
        "energy_wh": 40_000,
        "parking_minutes": 30,
    })
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_tariff_is_added_read_and_listed(db: PgPool) {
    let node = Node::start(&db, TIMING).await;
    let (operator, operator_id) = Client::with_role(&node, "operator").await;
    let (viewer, _) = Client::with_role(&node, "viewer").await;

    let new = json!({ "name": " Daytime ", "definition": definition() });
    let added = operator.post("/tariffs", new.clone()).await;
    assert_eq!(added.status, 201, "{}", added.body);
    assert_eq!(added.body["name"], "Daytime");
    assert_eq!(added.body["definition"], definition());
    let again = operator.post("/tariffs", new).await;
    assert_eq!(
        (again.status.as_u16(), &again.body["field"]),
        (409, &json!("name"))
    );

    let path = format!("/tariffs/{}", added.body["id"].as_str().unwrap());
    assert_eq!(viewer.get(&path).await.body, added.body);
    let unknown = format!("/tariffs/{}", Uuid::nil());
    assert_eq!(viewer.get(&unknown).await.status, 404);

    let night = json!({ "name": "Night", "definition": definition() });
    let night = operator.post("/tariffs", night).await.body;
    let first = viewer.get("/tariffs?limit=1").await.body;
    assert_eq!(first, json!({ "items": [night], "next": night["id"] }));
    let before = night["id"].as_str().unwrap();
    let second = viewer.get(&format!("/tariffs?before={before}")).await.body;
    assert_eq!(second, json!({ "items": [added.body], "next": null }));

    let world_events: Vec<(Value, Option<Uuid>)> =
        sqlx::query_as("SELECT data, operator_id FROM events ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    let expected = [&added.body, &night].map(|record| {
        let data = json!({ "action": "tariff.created", "record": record });
        (data, Some(operator_id))
    });
    assert_eq!(world_events, expected);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn an_unusable_tariff_is_refused_and_names_its_field(db: PgPool) {
    let world = World::new(db.clone()).await;
    let node = Node::start(&db, TIMING).await;
    let (client, _) = Client::with_role(&node, "operator").await;

    // Where to put which value, and the field that the answer has to name.
    for (parent, key, value, field) in [
        ("", "elements", json!([]), "definition"),
        ("", "vat_percent", json!("101"), "definition"),
        ("", "vat", json!("20"), "definition.vat"),
        (
            "/elements/0",
            "restriction",
            json!({}),
            "definition.elements[0].restriction",
        ),
        (
            "/elements/0/components/0",
            "stepsize",
            json!(1),
            "definition.elements[0].components[0].stepsize",
        ),
        (
            "/elements/0/restrictions",
            "start_tim",
            json!("18:00"),
            "definition.elements[0].restrictions.start_tim",
        ),
    ] {
        let mut wrong = definition();
        wrong.pointer_mut(parent).unwrap()[key] = value;
        let new = json!({ "name": "Wrong", "definition": wrong });
        let refused = client.post("/tariffs", new).await;
        assert_eq!(refused.status, 422, "{}", refused.body);
        assert_eq!(refused.body["field"], field, "{}", refused.body);

        let mut request = preview();
        request["definition"] = wrong;
        let refused = client.post("/tariffs/preview", request).await;
        assert_eq!(refused.status, 422, "{}", refused.body);
        assert_eq!(refused.body["field"], field, "{}", refused.body);
    }
    let mut empty = definition();
    empty["elements"] = json!([]);
    let new = json!({ "name": "Wrong", "definition": empty });
    let refused = client.post("/tariffs", new).await;
    assert_eq!(
        refused.body["detail"],
        "a tariff has between 1 and 32 elements"
    );

    // Only the one of the world is there.
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM tariffs")
        .fetch_one(&world.db)
        .await
        .unwrap();
    assert_eq!(stored, 1);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_preview_prices_energy_by_the_local_time_and_then_parking(db: PgPool) {
    let node = Node::start(&db, TIMING).await;
    let (client, _) = Client::with_role(&node, "operator").await;

    let bill = client.post("/tariffs/preview", preview()).await;

    assert_eq!(bill.status, 200, "{}", bill.body);
    // 20 kWh before 18:00, 20 kWh after it, then half an hour of parking.
    assert_eq!(
        bill.body,
        json!({
            "currency": "EUR",
            "lines": [
                { "dimension": "ENERGY", "quantity": "20", "unit_price": "0.30", "amount": 600 },
                { "dimension": "ENERGY", "quantity": "20", "unit_price": "0.60", "amount": 1200 },
                { "dimension": "PARKING_TIME", "quantity": "0.5", "unit_price": "6", "amount": 300 },
            ],
            "subtotal": 2100,
            "vat": 420,
            "total": 2520,
        })
    );
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_preview_has_limits(db: PgPool) {
    let node = Node::start(&db, TIMING).await;
    let (client, _) = Client::with_role(&node, "operator").await;

    for (field, max) in [
        ("charging_minutes", 2_880),
        ("energy_wh", 1_000_000),
        ("parking_minutes", 2_880),
    ] {
        for (value, status) in [(0, 200), (max, 200), (max + 1, 422), (-1, 422)] {
            let mut request = preview();
            request[field] = value.into();
            let answer = client.post("/tariffs/preview", request).await;
            assert_eq!(answer.status, status, "{field} {value}: {}", answer.body);
            if status == 422 {
                assert_eq!(answer.body["field"], field, "{}", answer.body);
            }
        }
    }

    for (key, value, field) in [
        ("time_zone", "Bangkok", json!("time_zone")),
        // Nothing in the request is wrong by itself, so no field is to blame.
        ("started_at", "+200000-01-01T00:00:00Z", Value::Null),
        ("started_at", "+262142-12-31T23:00:00Z", Value::Null),
    ] {
        let mut request = preview();
        request[key] = value.into();
        let answer = client.post("/tariffs/preview", request).await;
        assert_eq!(answer.status, 422, "{value}: {}", answer.body);
        assert_eq!(answer.body["field"], field, "{value}: {}", answer.body);
    }
}
