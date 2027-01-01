//! The HTTP API, called without a socket.

mod access;
mod commands;
mod events;
mod live;
mod login;
mod operators;
mod overview;
mod sessions;
mod sites;
mod stations;
mod tariffs;
mod tokens;
mod webhooks;

use std::net::SocketAddr;

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::connect_info::MockConnectInfo,
    http::{
        HeaderMap, Method, Request, StatusCode,
        header::{CONTENT_TYPE, COOKIE, SET_COOKIE},
    },
};
use csms::api::{self, Email, NewPassword, Role};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

use crate::support::Node;

const PASSWORD: &str = "correct horse battery staple";

/// Whoever calls the API, with the session of an operator or without one.
#[derive(Clone)]
pub struct Client {
    router: Router,
    cookie: Option<String>,
}

#[derive(Debug)]
pub struct Answer {
    pub status: StatusCode,
    pub headers: HeaderMap,
    /// `null` if there is none.
    pub body: Value,
}

impl Client {
    pub fn new(node: &Node) -> Self {
        Self::from(node, "192.0.2.1")
    }

    /// A client with this address.
    pub fn from(node: &Node, address: &str) -> Self {
        let address = SocketAddr::new(address.parse().unwrap(), 50_000);
        Self {
            router: api::router(node.app.clone(), 0).layer(MockConnectInfo(address)),
            cookie: None,
        }
    }

    /// The client of a new operator, who did not have to sign in. Returns the operator as well.
    pub async fn with_role(node: &Node, role: &str) -> (Self, Uuid) {
        let secret = Uuid::new_v4().to_string();
        let operator = sqlx::query_scalar(
            "WITH operator AS (
                INSERT INTO operators (email, password_hash, role)
                VALUES ($1 || '@example.com', '', $2::operator_role) RETURNING id
            )
            INSERT INTO operator_sessions (operator_id, token_hash, expires_at)
            SELECT id, $3, now() + interval '1 hour' FROM operator RETURNING operator_id",
        )
        .bind(&secret)
        .bind(role)
        .bind(&Sha256::digest(&secret)[..])
        .fetch_one(&node.app.db)
        .await
        .unwrap();
        let client = Self {
            cookie: Some(format!("__Host-session={secret}")),
            ..Self::new(node)
        };
        (client, operator)
    }

    /// Signs in and keeps the cookie of the answer.
    pub async fn sign_in(&mut self, email: &str, password: &str) -> Answer {
        let credentials = json!({ "email": email, "password": password });
        let answer = self.post("/login", credentials).await;
        self.keep_cookie(&answer);
        answer
    }

    pub fn keep_cookie(&mut self, answer: &Answer) {
        if let Some(cookie) = answer.headers.get(SET_COOKIE) {
            let (cookie, _) = cookie.to_str().unwrap().split_once(';').unwrap();
            self.cookie = Some(cookie.to_owned());
        }
    }

    pub async fn get(&self, path: &str) -> Answer {
        self.send(self.request(Method::GET, path, None)).await
    }

    pub async fn post(&self, path: &str, body: Value) -> Answer {
        self.send(self.request(Method::POST, path, Some(body)))
            .await
    }

    pub async fn put(&self, path: &str, body: Value) -> Answer {
        self.send(self.request(Method::PUT, path, Some(body))).await
    }

    /// A request in the name of this client, for a test to change.
    pub fn request(&self, method: Method, path: &str, body: Option<Value>) -> Request<Body> {
        let mut request = Request::builder().method(method).uri(format!("/api{path}"));
        if let Some(cookie) = &self.cookie {
            request = request.header(COOKIE, cookie);
        }
        let body = body.map_or_else(Body::empty, |body| {
            request
                .headers_mut()
                .unwrap()
                .insert(CONTENT_TYPE, "application/json".parse().unwrap());
            body.to_string().into()
        });
        request.body(body).unwrap()
    }

    pub async fn send(&self, request: Request<Body>) -> Answer {
        let response = self.router.clone().oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        let body = to_bytes(body, usize::MAX).await.unwrap();
        Answer {
            status: parts.status,
            headers: parts.headers,
            body: if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&body).unwrap()
            },
        }
    }
}

/// Adds an operator who can sign in with [`PASSWORD`].
async fn operator(db: &PgPool, email: &str, role: Role) {
    let email = Email::try_from(email.to_owned()).unwrap();
    let password = NewPassword::try_from(PASSWORD.to_owned()).unwrap();
    let added = api::create_operator(db, &email, password, role);
    assert!(added.await.unwrap());
}
