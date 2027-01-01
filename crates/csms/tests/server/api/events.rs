//! The activity feed and audit trail as operators read them.

use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::Client;
use crate::support::{Node, TIMING, World};

/// Records an event and returns its id.
async fn event(db: &PgPool, kind: &str, station: Option<Uuid>) -> i64 {
    sqlx::query_scalar("INSERT INTO events (kind, station_id) VALUES ($1, $2) RETURNING id")
        .bind(kind)
        .bind(station)
        .fetch_one(db)
        .await
        .unwrap()
}

/// The ids of a page and its `next`.
async fn page(client: &Client, query: &str) -> (Vec<i64>, Value) {
    let answer = client.get(&format!("/events{query}")).await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    let items = answer.body["items"].as_array().unwrap();
    let ids = items.iter().map(|it| it["id"].as_i64().unwrap()).collect();
    (ids, answer.body["next"].clone())
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn events_are_filtered_and_read_page_by_page(db: PgPool) {
    let world = World::new(db.clone()).await;
    let node = Node::start(&db, TIMING).await;
    let (client, _) = Client::with_role(&node, "viewer").await;
    let first = world.station("CP-1").await;
    let second = world.station("CP-2").await;
    let booted = event(&db, "station.booted", Some(first)).await;
    let other = event(&db, "station.booted", Some(second)).await;
    let faulted = event(&db, "station.faulted", Some(first)).await;
    let connected = event(&db, "station.connected", Some(first)).await;
    let last = event(&db, "station.booted", Some(first)).await;

    let newest = page(&client, "?limit=2").await;
    assert_eq!(newest, (vec![last, connected], json!(connected)));
    let middle = page(&client, &format!("?limit=2&before={connected}")).await;
    assert_eq!(middle, (vec![faulted, other], json!(other)));
    let oldest = page(&client, &format!("?limit=2&before={other}")).await;
    assert_eq!(oldest, (vec![booted], Value::Null));

    let kind = page(&client, "?kind=station.booted").await;
    assert_eq!(kind, (vec![last, other, booted], Value::Null));
    let station = page(&client, &format!("?station_id={second}")).await;
    assert_eq!(station, (vec![other], Value::Null));
    let both = format!("?kind=station.booted&station_id={first}&limit=1");
    assert_eq!(page(&client, &both).await, (vec![last], json!(last)));
    assert_eq!(client.get("/events?limit=201").await.status, 400);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn only_admins_see_what_operators_did(db: PgPool) {
    let node = Node::start(&db, TIMING).await;
    let older = event(&db, "session.unmatched", None).await;
    let action = event(&db, "operator.action", None).await;
    let newer = event(&db, "session.unmatched", None).await;

    for role in ["viewer", "operator"] {
        let (client, _) = Client::with_role(&node, role).await;
        // A full page, so the audit record is left out before the page is cut.
        let seen = page(&client, "?limit=2").await;
        assert_eq!(seen, (vec![newer, older], Value::Null), "{role}");
        let asked = client.get("/events?kind=operator.action").await;
        assert_eq!(asked.status, 403, "{role}: {}", asked.body);
    }

    let (client, _) = Client::with_role(&node, "admin").await;
    let seen = page(&client, "").await;
    assert_eq!(seen, (vec![newer, action, older], Value::Null));
    let asked = page(&client, "?kind=operator.action").await;
    assert_eq!(asked, (vec![action], Value::Null));
}
