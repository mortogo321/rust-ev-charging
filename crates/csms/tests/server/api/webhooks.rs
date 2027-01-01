//! Webhooks as admins manage them. How deliveries are retried is up to the module `webhooks`.

use axum::http::Method;
use base64::{Engine, prelude::BASE64_STANDARD};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use sqlx::PgPool;
use uuid::Uuid;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

use super::Client;
use crate::support::{Node, TIMING, eventually};

/// A receiver that takes everything.
async fn receiver() -> MockServer {
    let server = MockServer::start().await;
    respond(&server, 200).await;
    server
}

async fn respond(server: &MockServer, status: u16) {
    Mock::given(any())
        .respond_with(ResponseTemplate::new(status))
        .mount(server)
        .await;
}

/// Adds a webhook for the actions of operators. Returns its path and the whole answer.
async fn add(admin: &Client, url: String) -> (String, Value) {
    let new = json!({ "url": url, "event_kinds": ["operator.action"] });
    let added = admin.post("/webhooks", new).await;
    assert_eq!(added.status, 201, "{}", added.body);
    let id = added.body["webhook"]["id"].as_str().unwrap();
    (format!("/webhooks/{id}"), added.body)
}

/// Makes the API cause an event.
async fn cause(admin: &Client, card: &str) {
    let token = json!({ "value": card, "label": "Card" });
    assert_eq!(admin.post("/tokens", token).await.status, 201);
}

async fn delete(client: &Client, path: &str) -> super::Answer {
    client
        .send(client.request(Method::DELETE, path, None))
        .await
}

async fn deliveries(admin: &Client, webhook: &str) -> Vec<Value> {
    let page = admin.get(&format!("{webhook}/deliveries")).await;
    assert_eq!(page.status, 200, "{}", page.body);
    page.body["items"].as_array().unwrap().clone()
}

/// Waits until nothing is left to send.
async fn sent(db: &PgPool) {
    eventually("the deliveries to be sent", async || {
        sqlx::query_scalar(
            "SELECT NOT EXISTS (
                SELECT FROM webhook_deliveries WHERE next_attempt_at IS NOT NULL
            )",
        )
        .fetch_one(db)
        .await
        .unwrap()
    })
    .await;
}

/// The paths at which something arrived, with the action that it told of.
async fn arrived(server: &MockServer) -> Vec<(String, String)> {
    let requests = server.received_requests().await.unwrap();
    let mut arrived: Vec<_> = requests
        .iter()
        .map(|request| (request.url.path().to_owned(), action(request)))
        .collect();
    arrived.sort();
    arrived
}

fn action(request: &Request) -> String {
    let body: Value = request.body_json().unwrap();
    body["data"]["data"]["action"].as_str().unwrap().to_owned()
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
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_webhook_gets_signed_events_and_its_deliveries_tell_how_it_went(db: PgPool) {
    let server = receiver().await;
    let node = Node::start(&db, TIMING).await;
    let (admin, _) = Client::with_role(&node, "admin").await;
    let (webhook, added) = add(&admin, format!("{}/hook", server.uri())).await;
    let secret = added["secret"].as_str().unwrap();

    cause(&admin, "04A1").await;
    sent(&db).await;

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let request = requests
        .iter()
        .find(|request| action(request) == "token.created")
        .unwrap();
    assert_signed(request, secret);
    let body: Value = request.body_json().unwrap();

    let delivered = deliveries(&admin, &webhook).await;
    assert_eq!(delivered.len(), 2);
    let newest = &delivered[0];
    assert!(newest["delivered_at"].is_string(), "{newest}");
    assert_eq!(
        *newest,
        json!({
            "id": header(request, "webhook-id"),
            "event_id": body["data"]["id"],
            "event_kind": "operator.action",
            "event_at": body["data"]["at"],
            "attempts": 1,
            "next_attempt_at": null,
            "delivered_at": newest["delivered_at"],
            "error": null,
        })
    );

    server.reset().await;
    respond(&server, 500).await;
    cause(&admin, "04A2").await;
    eventually("the failure to be stored", async || {
        deliveries(&admin, &webhook).await[0]["error"].is_string()
    })
    .await;
    let first = admin.get(&format!("{webhook}/deliveries?limit=1")).await;
    let failed = &first.body["items"][0];
    assert_eq!(failed["error"], "status 500");
    assert_eq!(failed["delivered_at"], Value::Null);
    assert!(failed["next_attempt_at"].is_string(), "{failed}");
    assert_eq!(first.body["next"], failed["id"]);
    let before = failed["id"].as_str().unwrap();
    let rest = admin
        .get(&format!("{webhook}/deliveries?before={before}"))
        .await;
    assert_eq!(rest.body, json!({ "items": delivered, "next": null }));

    let unknown = format!("/webhooks/{}/deliveries", Uuid::nil());
    assert_eq!(admin.get(&unknown).await.status, 404);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_changed_or_deleted_webhook_receives_what_it_is_now_meant_to(db: PgPool) {
    let server = receiver().await;
    let url = |at: &str| format!("{}{at}", server.uri());
    let node = Node::start(&db, TIMING).await;
    let (admin, _) = Client::with_role(&node, "admin").await;
    let (deleted, deleted_answer) = add(&admin, url("/deleted")).await;
    let (changed, changed_answer) = add(&admin, url("/old")).await;
    sent(&db).await;
    // Each has its own: the second was not there yet when the first was created.
    assert_eq!(deliveries(&admin, &deleted).await.len(), 2);
    assert_eq!(deliveries(&admin, &changed).await.len(), 1);
    server.reset().await;
    respond(&server, 200).await;

    let removed = delete(&admin, &deleted).await;
    assert_eq!((removed.status.as_u16(), removed.body), (204, Value::Null));
    assert_eq!(delete(&admin, &deleted).await.status, 404);
    let gone = admin.get(&format!("{deleted}/deliveries")).await;
    assert_eq!(gone.status, 404);
    sent(&db).await;
    server.reset().await;
    respond(&server, 200).await;

    let mut edit = json!({
        "url": url("/old"),
        "event_kinds": ["operator.action"],
        "enabled": false,
    });
    let disabled = admin.put(&changed, edit.clone()).await;
    assert_eq!(disabled.status, 200, "{}", disabled.body);
    assert_eq!(disabled.body["enabled"], false);
    let queued = deliveries(&admin, &changed).await.len();
    cause(&admin, "04A1").await;
    assert_eq!(deliveries(&admin, &changed).await.len(), queued);

    edit["enabled"] = true.into();
    edit["event_kinds"] = json!(["station.booted"]);
    let other_kinds = admin.put(&changed, edit.clone()).await;
    assert_eq!(other_kinds.body["event_kinds"], json!(["station.booted"]));
    cause(&admin, "04A2").await;
    assert_eq!(deliveries(&admin, &changed).await.len(), queued);

    edit["url"] = url("/new").into();
    edit["event_kinds"] = json!(["operator.action"]);
    let moved = admin.put(&changed, edit.clone()).await;
    assert_eq!(moved.body["url"], url("/new"));
    sent(&db).await;
    // The change that brought it back is the first thing it is told of.
    let expected = [("/new".to_owned(), "webhook.changed".to_owned())];
    assert_eq!(arrived(&server).await, expected);

    let unknown = format!("/webhooks/{}", Uuid::nil());
    assert_eq!(admin.put(&unknown, edit.clone()).await.status, 404);
    edit.as_object_mut().unwrap().remove("enabled");
    assert_eq!(admin.put(&changed, edit).await.status, 422);

    let events: Vec<Value> = sqlx::query_scalar("SELECT data FROM events ORDER BY id")
        .fetch_all(&db)
        .await
        .unwrap();
    for answer in [&deleted_answer, &changed_answer] {
        let secret = answer["secret"].as_str().unwrap();
        let key = secret.strip_prefix("whsec_").unwrap();
        assert!(events.iter().all(|data| !data.to_string().contains(key)));
    }
    let actions: Vec<_> = events
        .iter()
        .filter(|data| data["action"] != "token.created")
        .map(|data| (data["action"].as_str().unwrap(), &data["record"]))
        .collect();
    let expected = [
        ("webhook.created", &deleted_answer["webhook"]),
        ("webhook.created", &changed_answer["webhook"]),
        ("webhook.deleted", &deleted_answer["webhook"]),
        ("webhook.changed", &disabled.body),
        ("webhook.changed", &other_kinds.body),
        ("webhook.changed", &moved.body),
    ];
    assert_eq!(actions, expected);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_webhook_is_stored_tidily_or_not_at_all(db: PgPool) {
    let node = Node::start(&db, TIMING).await;
    let (admin, _) = Client::with_role(&node, "admin").await;
    let prefix = "https://example.com/";
    let longest = format!("{prefix}{}", "a".repeat(2_048 - prefix.len()));
    let kinds = json!(["station.faulted", "station.booted", "station.faulted"]);

    let new = json!({ "url": "HTTPS://Example.COM:443/a b", "event_kinds": kinds });
    let tidied = admin.post("/webhooks", new).await.body;
    assert_eq!(tidied["webhook"]["url"], "https://example.com/a%20b");
    assert_eq!(
        tidied["webhook"]["event_kinds"],
        json!(["station.faulted", "station.booted"])
    );
    let (path, long) = add(&admin, longest.clone()).await;

    let valid = json!({ "url": prefix, "event_kinds": ["station.booted"] });
    for (key, value, field) in [
        ("url", Value::Null, Some("url")),
        ("url", json!("example.com"), Some("url")),
        ("url", json!("ftp://example.com/"), Some("url")),
        ("url", json!(format!("{longest}a")), Some("url")),
        ("event_kinds", json!([]), Some("event_kinds")),
        (
            "event_kinds",
            json!(["station.exploded"]),
            Some("event_kinds[0]"),
        ),
        ("secret", json!("mine"), Some("secret")),
    ] {
        let mut new = valid.clone();
        new[key] = value;
        let mut edit = new.clone();
        edit["enabled"] = true.into();
        for answer in [
            admin.post("/webhooks", new).await,
            admin.put(&path, edit).await,
        ] {
            assert_eq!(answer.status, 422, "{key}: {}", answer.body);
            assert_eq!(answer.body["field"].as_str(), field, "{}", answer.body);
        }
    }
    let nowhere = json!({ "event_kinds": ["station.booted"] });
    let refused = admin.post("/webhooks", nowhere).await;
    assert_eq!(refused.status, 422);
    let detail = refused.body["detail"].as_str().unwrap();
    assert!(detail.contains("url"), "{detail}");

    let listed = admin.get("/webhooks").await.body;
    let expected = json!({ "items": [long["webhook"], tidied["webhook"]], "next": null });
    assert_eq!(listed, expected);
    let page = admin.get("/webhooks?limit=1").await.body;
    assert_eq!(page["next"], long["webhook"]["id"]);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn only_an_admin_gets_at_webhooks(db: PgPool) {
    let node = Node::start(&db, TIMING).await;
    let (operator, _) = Client::with_role(&node, "operator").await;
    let one = format!("/webhooks/{}", Uuid::nil());
    for (method, path) in [
        (Method::GET, "/webhooks".to_owned()),
        (Method::POST, "/webhooks".to_owned()),
        (Method::PUT, one.clone()),
        (Method::DELETE, one.clone()),
        (Method::GET, format!("{one}/deliveries")),
    ] {
        let request = operator.request(method.clone(), &path, None);
        let status = operator.send(request).await.status;
        assert_eq!(status, 403, "{method} {path}");
    }
}
