//! Who gets in, and what everybody else is told.

use axum::http::{
    Method, StatusCode,
    header::{ALLOW, CACHE_CONTROL, CONTENT_TYPE},
};
use csms::api;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

use super::Client;
use crate::support::{Node, TIMING};

const ROLES: [&str; 3] = ["viewer", "operator", "admin"];
const VIEWER: usize = 0;
const OPERATOR: usize = 1;
const ADMIN: usize = 2;

/// Something a client can do, according to the document.
struct Operation {
    id: String,
    method: Method,
    path: String,
    /// The position of the lowest role in [`ROLES`], unless it is for everybody.
    role: Option<usize>,
}

fn operations() -> Vec<Operation> {
    let document = serde_json::to_value(api::document()).unwrap();
    let mut operations = Vec::new();
    for (path, methods) in document["paths"].as_object().unwrap() {
        for (method, operation) in methods.as_object().unwrap() {
            let role = operation["security"]
                .as_array()
                .unwrap()
                .first()
                .map(|needed| {
                    let role = needed["session"][0].as_str().unwrap();
                    ROLES.iter().position(|it| *it == role).unwrap()
                });
            operations.push(Operation {
                id: operation["operationId"].as_str().unwrap().to_owned(),
                method: method.to_uppercase().parse().unwrap(),
                path: path.clone(),
                role,
            });
        }
    }
    operations
}

/// Puts an id that does not exist into a path.
fn example(path: &str) -> String {
    path.split('/')
        .map(|segment| {
            if segment.starts_with('{') {
                Uuid::nil().to_string()
            } else {
                segment.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_route_is_open_to_the_roles_in_the_document(db: PgPool) {
    let node = Node::start(&db, TIMING).await;
    for operation in operations() {
        let path = example(&operation.path);
        for caller in [None, Some(0), Some(1), Some(2)] {
            // A new one each time, because one of the operations signs out.
            let client = match caller {
                Some(role) => Client::with_role(&node, ROLES[role]).await.0,
                None => Client::new(&node),
            };
            let request = client.request(operation.method.clone(), &path, None);
            // The body of one answer never ends, so none is read.
            let status = client.router.oneshot(request).await.unwrap().status();
            let refusal = match (caller, operation.role) {
                (_, None) => None,
                (None, Some(_)) => Some(StatusCode::UNAUTHORIZED),
                (Some(role), Some(needed)) => (role < needed).then_some(StatusCode::FORBIDDEN),
            };
            let refused = [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN]
                .into_iter()
                .find(|it| *it == status);
            assert_eq!(refused, refusal, "{} by {caller:?}", operation.id);
        }
    }
}

#[test]
fn only_signing_in_is_public_and_each_part_keeps_to_its_roles() {
    for operation in operations() {
        // Operation ids start with the tag.
        let (tag, _) = operation.id.split_once('_').unwrap();
        let expected = match tag {
            _ if operation.id == "account_login" => None,
            "account" => Some(VIEWER),
            "operators" | "webhooks" => Some(ADMIN),
            "tokens" | "commands" if operation.method == Method::GET => Some(OPERATOR),
            _ if operation.method == Method::GET => Some(VIEWER),
            // Viewers change nothing, and a part may ask for more than an operator.
            _ => Some(operation.role.unwrap_or_default().max(OPERATOR)),
        };
        assert_eq!(operation.role, expected, "{}", operation.id);
    }
}

#[test]
fn every_parameter_in_a_path_is_declared() {
    let document = serde_json::to_value(api::document()).unwrap();
    let mut missing = Vec::new();
    for (path, methods) in document["paths"].as_object().unwrap() {
        let names = path
            .split('/')
            .filter_map(|segment| segment.strip_prefix('{')?.strip_suffix('}'));
        for name in names {
            for (method, operation) in methods.as_object().unwrap() {
                let declared = operation["parameters"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|it| it["name"] == name && it["in"] == "path" && it["required"] == true);
                if !declared {
                    missing.push(format!("{method} {path}: {name}"));
                }
            }
        }
    }
    assert_eq!(missing, Vec::<String>::new());
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn other_sites_cannot_use_the_session_of_a_browser(db: PgPool) {
    let node = Node::start(&db, TIMING).await;
    let (client, _) = Client::with_role(&node, "viewer").await;
    let mut request = client.request(Method::POST, "/logout", None);
    let header = "sec-fetch-site".parse::<axum::http::HeaderName>().unwrap();
    request
        .headers_mut()
        .insert(header, "cross-site".parse().unwrap());
    assert_eq!(client.send(request).await.status, 403);
    assert_eq!(client.get("/me").await.status, 200);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn every_failure_is_told_in_the_same_form(db: PgPool) {
    let node = Node::start(&db, TIMING).await;
    let (client, _) = Client::with_role(&node, "admin").await;
    let post = |body: Value| client.request(Method::POST, "/tokens", Some(body));
    let token = json!({ "value": "04A1", "label": "Card" });
    let mut not_json = post(token.clone());
    *not_json.body_mut() = "{".into();
    let mut no_media_type = post(token.clone());
    no_media_type.headers_mut().remove(CONTENT_TYPE);
    let mut too_large = token.clone();
    too_large["label"] = "x".repeat(65 * 1024).into();
    let mut wrong_field = token.clone();
    wrong_field["label"] = "".into();
    let mut unknown_field = token;
    unknown_field["expire_at"] = Value::Null;

    for (request, status, field) in [
        (client.request(Method::GET, "/nothing", None), 404, None),
        (client.request(Method::PUT, "/tokens", None), 405, None),
        (
            client.request(Method::GET, "/tokens?limit=0", None),
            400,
            None,
        ),
        (not_json, 400, None),
        (no_media_type, 415, None),
        (post(too_large), 413, None),
        (post(wrong_field), 422, Some("label")),
        (post(unknown_field), 422, Some("expire_at")),
    ] {
        let answer = client.send(request).await;
        assert_eq!(answer.status, status, "{}", answer.body);
        assert_eq!(answer.headers[CONTENT_TYPE], "application/problem+json");
        assert_eq!(answer.headers[CACHE_CONTROL], "no-store");
        assert_eq!(answer.body["status"], status);
        assert_eq!(answer.body["field"].as_str(), field, "{}", answer.body);
        assert_eq!(answer.headers.contains_key(ALLOW), status == 405);
    }
}
