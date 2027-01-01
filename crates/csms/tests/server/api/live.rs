//! The stream of changes that a browser listens to.

use std::time::Duration;

use axum::{
    body::BodyDataStream,
    http::{
        Method,
        header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_TYPE},
    },
};
use csms::{
    api,
    live::{Change, Update},
};
use futures::StreamExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::{sync::broadcast::Receiver, time::timeout};
use tower::ServiceExt;
use uuid::Uuid;

use super::Client;
use crate::support::{Node, TIMING, eventually};

/// `None` once the stream has ended.
async fn frame(body: &mut BodyDataStream) -> Option<String> {
    let frame = timeout(Duration::from_secs(5), body.next())
        .await
        .expect("the stream says nothing");
    frame.map(|frame| String::from_utf8(frame.unwrap().into()).unwrap())
}

/// Whether the node has received a hint about this station.
fn heard(updates: &mut Receiver<Update>, station: Uuid) -> bool {
    std::iter::from_fn(|| updates.try_recv().ok())
        .any(|update| matches!(update, Update::Hint(hint) if hint.stations.contains(&station)))
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_browser_is_told_to_load_everything_and_then_what_changes(db: PgPool) {
    let node = Node::start(&db, TIMING).await;
    let (client, _) = Client::with_role(&node, "viewer").await;
    let mut updates = node.app.live.subscribe();
    // Hints are lost until the node listens to the database.
    let probe = Uuid::new_v4();
    eventually("the node to listen", async || {
        node.app.live.changed(Change::Station(probe));
        heard(&mut updates, probe)
    })
    .await;

    let mut request = client.request(Method::GET, "/live", None);
    request
        .headers_mut()
        .insert(ACCEPT_ENCODING, "gzip".parse().unwrap());
    let response = client.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()[CONTENT_TYPE], "text/event-stream");
    assert!(!response.headers().contains_key(CONTENT_ENCODING));

    // It changes before the browser has read anything, and must not get lost.
    let station = Uuid::new_v4();
    node.app.live.changed(Change::Station(station));
    eventually("the hint to reach the node", async || {
        heard(&mut updates, station)
    })
    .await;

    let mut body = response.into_body().into_data_stream();
    let first = frame(&mut body).await.unwrap();
    assert!(first.starts_with("event: resync\ndata: "), "{first}");
    loop {
        let next = frame(&mut body).await.unwrap();
        let data = next.strip_prefix("event: hint\ndata: ").expect(&next);
        let hint: Value = serde_json::from_str(data).unwrap();
        // Hints about the probe may still arrive.
        let stations = hint["stations"].as_array().unwrap();
        if stations.contains(&json!(station)) {
            break;
        }
    }

    node.app.stop().await;
    while frame(&mut body).await.is_some() {}
}

#[test]
fn the_document_describes_a_stream_of_events() {
    let document = serde_json::to_value(api::document()).unwrap();
    let content = &document["paths"]["/live"]["get"]["responses"]["200"]["content"];
    assert!(content["text/event-stream"].is_object(), "{content}");
}
