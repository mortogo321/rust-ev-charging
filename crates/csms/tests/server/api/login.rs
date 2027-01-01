//! Sessions of operators, and how hard they are to get without a password.

use axum::http::{StatusCode, header::SET_COOKIE};
use csms::api::Role;
use futures::future::join_all;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Client, PASSWORD, operator};
use crate::support::{Node, TIMING};

const EMAIL: &str = "somebody@example.com";
const WRONG: &str = "incorrect horse battery staple";

async fn failures(db: &PgPool) -> i32 {
    sqlx::query_scalar("SELECT failed_logins FROM operators")
        .fetch_one(db)
        .await
        .unwrap()
}

/// Lets the lock on an account run out.
async fn a_minute_later(db: &PgPool) {
    sqlx::query("UPDATE operators SET locked_until = locked_until - interval '1 minute'")
        .execute(db)
        .await
        .unwrap();
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_session_ends_when_the_operator_signs_out(db: PgPool) {
    operator(&db, EMAIL, Role::Viewer).await;
    let node = Node::start(&db, TIMING).await;
    let mut client = Client::new(&node);

    let answer = client.sign_in("Somebody@Example.com", PASSWORD).await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert_eq!(answer.body["email"], EMAIL);
    assert_eq!(answer.body["role"], "viewer");
    let cookie = answer.headers[SET_COOKIE].to_str().unwrap();
    let (_, attributes) = cookie.split_once("; ").unwrap();
    let expected = "Path=/; Max-Age=43200; Secure; HttpOnly; SameSite=Strict";
    assert_eq!(attributes, expected);
    assert_eq!(client.get("/me").await.body, answer.body);

    let answer = client.post("/logout", Value::Null).await;
    assert_eq!(answer.status, 204);
    let cookie = answer.headers[SET_COOKIE].to_str().unwrap();
    assert!(cookie.starts_with("__Host-session=; Path=/; Max-Age=0;"));
    // Even if the browser keeps the cookie.
    assert_eq!(client.get("/me").await.status, 401);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_session_ends_after_half_a_day(db: PgPool) {
    operator(&db, EMAIL, Role::Viewer).await;
    let node = Node::start(&db, TIMING).await;
    let mut client = Client::new(&node);
    client.sign_in(EMAIL, PASSWORD).await;
    for (hours, status) in [(11, 200), (1, 401)] {
        sqlx::query(
            "UPDATE operator_sessions SET expires_at = expires_at - make_interval(hours => $1)",
        )
        .bind(hours)
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(client.get("/me").await.status, status);
    }
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_refusal_does_not_tell_which_accounts_exist(db: PgPool) {
    for name in ["enabled", "disabled", "locked"] {
        operator(&db, &format!("{name}@example.com"), Role::Viewer).await;
    }
    sqlx::query(
        "UPDATE operators SET
            enabled = email <> 'disabled@example.com',
            locked_until = CASE
                WHEN email = 'locked@example.com' THEN now() + interval '1 minute'
            END",
    )
    .execute(&db)
    .await
    .unwrap();
    let node = Node::start(&db, TIMING).await;
    let mut client = Client::new(&node);
    let mut refusals = Vec::new();
    for (name, password) in [
        ("enabled", WRONG),
        ("disabled", PASSWORD),
        ("locked", PASSWORD),
        ("unknown", PASSWORD),
    ] {
        let email = format!("{name}@example.com");
        let answer = client.sign_in(&email, password).await;
        assert_eq!(answer.status, 401, "{name}");
        refusals.push(answer.body);
    }
    refusals.dedup();
    assert_eq!(refusals.len(), 1, "{refusals:?}");
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn five_wrong_passwords_lock_an_account_for_a_minute(db: PgPool) {
    operator(&db, EMAIL, Role::Viewer).await;
    let node = Node::start(&db, TIMING).await;
    let mut client = Client::new(&node);
    for _ in 0..5 {
        assert_eq!(client.sign_in(EMAIL, WRONG).await.status, 401);
    }
    assert_eq!(client.sign_in(EMAIL, PASSWORD).await.status, 401);

    a_minute_later(&db).await;
    assert_eq!(client.sign_in(EMAIL, WRONG).await.status, 401);
    assert_eq!(client.sign_in(EMAIL, PASSWORD).await.status, 401);

    a_minute_later(&db).await;
    assert_eq!(client.sign_in(EMAIL, PASSWORD).await.status, 200);
    assert_eq!(failures(&db).await, 0);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn guesses_at_the_same_time_all_count(db: PgPool) {
    operator(&db, EMAIL, Role::Viewer).await;
    let node = Node::start(&db, TIMING).await;
    let guesses = (1..=8).map(|host| {
        let mut client = Client::from(&node, &format!("192.0.2.{host}"));
        async move { client.sign_in(EMAIL, WRONG).await.status }
    });
    assert_eq!(join_all(guesses).await, [StatusCode::UNAUTHORIZED; 8]);
    // The others found the account locked, so their passwords were not even looked at.
    assert_eq!(failures(&db).await, 5);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_client_has_ten_attempts_a_minute(db: PgPool) {
    let node = Node::start(&db, TIMING).await;
    let mut client = Client::from(&node, "192.0.2.1");
    for account in 0..10 {
        let email = format!("{account}@example.com");
        assert_eq!(client.sign_in(&email, WRONG).await.status, 401);
    }
    let answer = client.sign_in(EMAIL, WRONG).await;
    assert_eq!(answer.status, 429);
    let wait: u64 = answer.headers["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    // One attempt comes back every six seconds.
    assert!((1..=7).contains(&wait), "{wait}");
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_new_password_ends_all_other_sessions(db: PgPool) {
    operator(&db, EMAIL, Role::Viewer).await;
    let node = Node::start(&db, TIMING).await;
    let mut here = Client::new(&node);
    let mut elsewhere = here.clone();
    here.sign_in(EMAIL, PASSWORD).await;
    elsewhere.sign_in(EMAIL, PASSWORD).await;

    let change = |current: &str| json!({ "current": current, "new": "a completely new one" });
    let answer = here.put("/me/password", change(WRONG)).await;
    assert_eq!(answer.status, 422);
    assert_eq!(answer.body["field"], "current");
    assert_eq!(elsewhere.get("/me").await.status, 200);

    let before = here.clone();
    let answer = here.put("/me/password", change(PASSWORD)).await;
    assert_eq!(answer.status, 204, "{}", answer.body);
    here.keep_cookie(&answer);
    assert_eq!(here.get("/me").await.status, 200);
    assert_eq!(before.get("/me").await.status, 401);
    assert_eq!(elsewhere.get("/me").await.status, 401);
    assert_eq!(elsewhere.sign_in(EMAIL, PASSWORD).await.status, 401);
    let answer = elsewhere.sign_in(EMAIL, "a completely new one").await;
    assert_eq!(answer.status, 200);
}
