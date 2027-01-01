//! Queued events on their way to receivers.

use std::{collections::BTreeMap, time::Duration};

use base64::{Engine, prelude::BASE64_STANDARD};
use chrono::{DateTime, Utc};
use csms::events::{self, Event, Kind};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use sqlx::PgPool;
use uuid::Uuid;
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{method, path},
};

use crate::support::{Node, TIMING, blocked, eventually};

#[derive(Debug, sqlx::FromRow)]
struct Delivery {
    id: Uuid,
    attempts: i32,
    delivered_at: Option<DateTime<Utc>>,
    error: Option<String>,
    /// Until the next attempt.
    wait_seconds: Option<f64>,
}

async fn webhook(db: &PgPool, url: String, kinds: &[Kind]) -> Uuid {
    sqlx::query_scalar("INSERT INTO webhooks (url, event_kinds) VALUES ($1, $2) RETURNING id")
        .bind(url)
        .bind(kinds.iter().map(|kind| kind.as_str()).collect::<Vec<_>>())
        .fetch_one(db)
        .await
        .unwrap()
}

async fn record(db: &PgPool, kind: Kind) {
    let event = Event {
        kind,
        station: None,
        session: None,
        operator: None,
        data: json!({ "evse_id": 1 }),
    };
    events::record(&mut db.acquire().await.unwrap(), event)
        .await
        .unwrap();
}

/// The deliveries to a webhook, oldest first.
async fn deliveries(db: &PgPool, webhook: Uuid) -> Vec<Delivery> {
    sqlx::query_as(
        "SELECT id, attempts, delivered_at, error,
            extract(epoch FROM next_attempt_at - now())::float8 AS wait_seconds
        FROM webhook_deliveries WHERE webhook_id = $1 ORDER BY event_id",
    )
    .bind(webhook)
    .fetch_all(db)
    .await
    .unwrap()
}

/// Waits until the result of this attempt at the oldest delivery is stored.
async fn attempted(db: &PgPool, webhook: Uuid, attempt: i32) -> Delivery {
    eventually("the attempt to be stored", async || {
        let delivery = &deliveries(db, webhook).await[0];
        // While it runs, it is leased for a minute and still has the error of the one before. None
        // of the waits between attempts is in that range.
        let leased = delivery
            .wait_seconds
            .is_some_and(|wait| (30.0..=60.0).contains(&wait));
        delivery.attempts == attempt
            && (delivery.delivered_at.is_some() || delivery.error.is_some() && !leased)
    })
    .await;
    deliveries(db, webhook).await.swap_remove(0)
}

/// Lets the time until the next attempt pass.
async fn make_due(db: &PgPool) {
    sqlx::query(
        "UPDATE webhook_deliveries SET next_attempt_at = now() WHERE next_attempt_at IS NOT NULL",
    )
    .execute(db)
    .await
    .unwrap();
}

async fn respond(server: &MockServer, at: &str, response: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path(at))
        .respond_with(response)
        .mount(server)
        .await;
}

async fn requests(server: &MockServer, at: &str) -> Vec<Request> {
    let mut requests = server.received_requests().await.unwrap();
    requests.retain(|request| request.url.path() == at);
    requests
}

fn header<'a>(request: &'a Request, name: &str) -> &'a str {
    request.headers[name].to_str().unwrap()
}

/// Verifies a request as a receiver would.
fn assert_signed(request: &Request, secret: &str) {
    let key = BASE64_STANDARD
        .decode(secret.strip_prefix("whsec_").unwrap())
        .unwrap();
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).unwrap();
    let id = header(request, "webhook-id");
    let timestamp = header(request, "webhook-timestamp");
    mac.update(format!("{id}.{timestamp}.").as_bytes());
    mac.update(&request.body);
    let signature = header(request, "webhook-signature")
        .strip_prefix("v1,")
        .unwrap();
    mac.verify_slice(&BASE64_STANDARD.decode(signature).unwrap())
        .unwrap();

    let sent: i64 = timestamp.parse().unwrap();
    assert!((Utc::now().timestamp() - sent).abs() <= 5);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn an_event_reaches_every_webhook_that_wants_its_kind_and_no_other(db: PgPool) {
    let server = MockServer::start().await;
    respond(&server, "/a", ResponseTemplate::new(200)).await;
    respond(&server, "/b", ResponseTemplate::new(204)).await;
    respond(&server, "/other", ResponseTemplate::new(200)).await;
    let url = |at: &str| format!("{}{at}", server.uri());
    let a = webhook(&db, url("/a"), &[Kind::StationFaulted]).await;
    let b = webhook(&db, url("/b"), &[Kind::StationBooted, Kind::StationFaulted]).await;
    let other = webhook(&db, url("/other"), &[Kind::StationBooted]).await;
    record(&db, Kind::StationFaulted).await;

    let node = Node::start(&db, TIMING).await;
    for webhook in [a, b] {
        attempted(&db, webhook, 1).await;
    }

    let (event, at): (i64, DateTime<Utc>) = sqlx::query_as("SELECT id, at FROM events")
        .fetch_one(&db)
        .await
        .unwrap();
    let mut secrets = BTreeMap::new();
    for (webhook, at_path) in [(a, "/a"), (b, "/b")] {
        let requests = requests(&server, at_path).await;
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        let delivery = &deliveries(&db, webhook).await[0];
        assert!(delivery.delivered_at.is_some());
        assert_eq!(delivery.error, None);
        assert_eq!(delivery.wait_seconds, None);
        assert_eq!(header(request, "webhook-id"), delivery.id.to_string());
        assert_eq!(header(request, "content-type"), "application/json");
        let secret = node.app.webhooks.secret(webhook);
        assert_signed(request, &secret);
        secrets.insert(secret, webhook);

        let body: Value = request.body_json().unwrap();
        let sent_at: DateTime<Utc> = body["timestamp"].as_str().unwrap().parse().unwrap();
        assert_eq!(sent_at, at);
        assert_eq!(
            body,
            json!({
                "type": "station.faulted",
                "timestamp": body["timestamp"],
                "data": {
                    "id": event,
                    "kind": "station.faulted",
                    "at": body["timestamp"],
                    "station_id": null,
                    "session_id": null,
                    "operator_id": null,
                    "data": { "evse_id": 1 },
                },
            })
        );
    }
    assert_eq!(secrets.len(), 2, "every webhook has its own secret");
    assert!(deliveries(&db, other).await.is_empty());
    assert!(requests(&server, "/other").await.is_empty());
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_webhook_that_is_being_deleted_does_not_stop_an_event_from_being_recorded(db: PgPool) {
    let url = || "https://receiver.example".to_owned();
    let kept = webhook(&db, url(), &[Kind::StationFaulted]).await;
    let deleted = webhook(&db, url(), &[Kind::StationFaulted]).await;
    let mut deleting = db.begin().await.unwrap();
    sqlx::query("DELETE FROM webhooks WHERE id = $1")
        .bind(deleted)
        .execute(&mut *deleting)
        .await
        .unwrap();

    tokio::join!(record(&db, Kind::StationFaulted), async {
        blocked(&db).await;
        deleting.commit().await.unwrap();
    });

    let events: i64 = sqlx::query_scalar("SELECT count(*) FROM events")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(events, 1);
    assert_eq!(deliveries(&db, kept).await.len(), 1);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_failed_delivery_is_repeated_with_longer_waits_until_it_is_given_up(db: PgPool) {
    let server = MockServer::start().await;
    respond(&server, "/", ResponseTemplate::new(500)).await;
    let id = webhook(&db, server.uri(), &[Kind::StationFaulted]).await;
    record(&db, Kind::StationFaulted).await;
    let _node = Node::start(&db, TIMING).await;

    let waits = [5, 300, 1_800, 7_200, 18_000, 36_000, 50_400].map(Duration::from_secs);
    for (attempt, wait) in (1..).zip(waits) {
        let delivery = attempted(&db, id, attempt).await;
        assert_eq!(delivery.error.as_deref(), Some("status 500"));
        let wait = wait.as_secs_f64();
        let left = delivery.wait_seconds.unwrap();
        // Up to 20 % jitter, less the moments since it was stored.
        assert!(
            left > wait - 3.0 && left <= wait * 1.2,
            "attempt {attempt}: {left} s"
        );
        make_due(&db).await;
    }
    eventually("the delivery to be given up", async || {
        let delivery = &deliveries(&db, id).await[0];
        delivery.attempts == 8 && delivery.wait_seconds.is_none()
    })
    .await;

    // Once a later one was attempted, the node has had its chance to send the first one again.
    record(&db, Kind::StationFaulted).await;
    eventually("the next event to be attempted", async || {
        deliveries(&db, id).await[1].error.is_some()
    })
    .await;
    let [first, second] = &deliveries(&db, id).await[..] else {
        panic!("two deliveries");
    };
    assert_eq!(first.delivered_at, None);
    let sent: Vec<_> = requests(&server, "/")
        .await
        .iter()
        .map(|request| header(request, "webhook-id").to_owned())
        .collect();
    let mut expected = vec![first.id.to_string(); 8];
    expected.push(second.id.to_string());
    assert_eq!(sent, expected);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_repeated_delivery_is_signed_anew_and_ends_when_it_arrives(db: PgPool) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    respond(&server, "/", ResponseTemplate::new(200)).await;
    let id = webhook(&db, server.uri(), &[Kind::StationFaulted]).await;
    record(&db, Kind::StationFaulted).await;
    let node = Node::start(&db, TIMING).await;

    attempted(&db, id, 1).await;
    make_due(&db).await;
    let delivery = attempted(&db, id, 2).await;

    assert!(delivery.delivered_at.is_some());
    assert_eq!(delivery.error, None);
    assert_eq!(delivery.wait_seconds, None);
    let requests = requests(&server, "/").await;
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(header(request, "webhook-id"), delivery.id.to_string());
        assert_signed(request, &node.app.webhooks.secret(id));
    }
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_redirect_is_a_failure_and_is_not_followed(db: PgPool) {
    let server = MockServer::start().await;
    let target = format!("{}/target", server.uri());
    let redirect = ResponseTemplate::new(307).insert_header("location", target.as_str());
    respond(&server, "/", redirect).await;
    respond(&server, "/target", ResponseTemplate::new(200)).await;
    let id = webhook(&db, server.uri(), &[Kind::StationFaulted]).await;
    record(&db, Kind::StationFaulted).await;
    let _node = Node::start(&db, TIMING).await;

    let delivery = attempted(&db, id, 1).await;

    assert_eq!(delivery.error.as_deref(), Some("status 307"));
    assert_eq!(delivery.delivered_at, None);
    assert!(requests(&server, "/target").await.is_empty());
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_receiver_that_does_not_answer_does_not_delay_the_others(db: PgPool) {
    let server = MockServer::start().await;
    let never = ResponseTemplate::new(200).set_delay(Duration::from_mins(1));
    respond(&server, "/silent", never).await;
    respond(&server, "/quick", ResponseTemplate::new(200)).await;
    let url = |at: &str| format!("{}{at}", server.uri());
    let silent = webhook(&db, url("/silent"), &[Kind::StationBooted]).await;
    let quick = webhook(&db, url("/quick"), &[Kind::StationFaulted]).await;
    record(&db, Kind::StationBooted).await;
    let _node = Node::start(&db, TIMING).await;
    eventually("the silent receiver to be called", async || {
        !requests(&server, "/silent").await.is_empty()
    })
    .await;

    for _ in 0..3 {
        record(&db, Kind::StationFaulted).await;
    }

    eventually("the quick receiver to get everything", async || {
        let quick = deliveries(&db, quick).await;
        quick.iter().all(|delivery| delivery.delivered_at.is_some())
    })
    .await;
    let waiting = &deliveries(&db, silent).await[0];
    assert_eq!(waiting.delivered_at, None);
    assert_eq!(waiting.error, None, "its request is still running");
}
