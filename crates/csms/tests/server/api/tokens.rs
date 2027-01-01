//! Cards as operators manage them. What stations do with them is up to the modules `v16` and `v201`.

use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::Client;
use crate::support::{Node, TIMING, World};

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_card_is_added_found_and_changed(db: PgPool) {
    let world = World::new(db.clone()).await;
    let node = Node::start(&db, TIMING).await;
    let (client, operator) = Client::with_role(&node, "operator").await;

    let new = json!({ "value": "04a1b2c3", "label": " Somebody " });
    let added = client.post("/tokens", new.clone()).await;
    assert_eq!(added.status, 201, "{}", added.body);
    assert_eq!(added.body["value"], "04A1B2C3");
    assert_eq!(added.body["label"], "Somebody");
    assert_eq!(added.body["enabled"], true);
    assert_eq!(added.body["expires_at"], Value::Null);
    let again = client.post("/tokens", new).await;
    assert_eq!(
        (again.status.as_u16(), &again.body["field"]),
        (409, &json!("value"))
    );
    client
        .post("/tokens", json!({ "value": "other", "label": "Other" }))
        .await;

    let found = client.get("/tokens?value=04a1B2c3").await;
    assert_eq!(found.body, json!({ "items": [added.body], "next": null }));

    let path = format!("/tokens/{}", added.body["id"].as_str().unwrap());
    let mut edit = json!({ "label": "Somebody", "enabled": false });
    let incomplete = client.put(&path, edit.clone()).await;
    assert_eq!(incomplete.status, 422);
    let detail = incomplete.body["detail"].as_str().unwrap();
    assert!(detail.contains("expires_at"), "{detail}");
    edit["expires_at"] = "2027-06-30T22:00:00Z".into();
    let changed = client.put(&path, edit.clone()).await;
    assert_eq!(changed.status, 200, "{}", changed.body);
    assert_eq!(changed.body["enabled"], false);
    assert_eq!(changed.body["expires_at"], "2027-06-30T22:00:00Z");
    let unknown = format!("/tokens/{}", Uuid::nil());
    assert_eq!(client.put(&unknown, edit).await.status, 404);

    let actions = world.events("operator.action").await;
    let expected = [
        ("token.created", &added.body),
        ("token.changed", &changed.body),
    ]
    .map(|(action, record)| json!({ "action": action, "record": record }));
    assert_eq!([&actions[0], &actions[2]], [&expected[0], &expected[1]]);
    let operators: Vec<Option<Uuid>> = sqlx::query_scalar("SELECT operator_id FROM events")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(operators, [Some(operator); 3]);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_list_is_read_page_by_page(db: PgPool) {
    let world = World::new(db.clone()).await;
    let node = Node::start(&db, TIMING).await;
    let (client, _) = Client::with_role(&node, "operator").await;
    for card in 1..=5 {
        world.card(&format!("CARD-{card}")).await;
    }
    let mut pages = Vec::new();
    let mut path = "/tokens?limit=2".to_owned();
    loop {
        let page = client.get(&path).await.body;
        let values: Vec<_> = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|token| token["value"].as_str().unwrap().to_owned())
            .collect();
        pages.push(values);
        let Some(next) = page["next"].as_str() else {
            break;
        };
        path = format!("/tokens?limit=2&before={next}");
        // What is added meanwhile does not move the pages.
        world.card(&format!("LATER-{}", pages.len())).await;
    }
    let expected = [
        &["CARD-5", "CARD-4"][..],
        &["CARD-3", "CARD-2"],
        &["CARD-1"],
    ];
    assert_eq!(pages, expected);
}
