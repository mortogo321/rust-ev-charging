//! Signing in and out. A session is a random cookie, of which the database keeps a hash.

use std::{sync::Arc, time::Duration};

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, HeaderName, StatusCode, header::SET_COOKIE},
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use serde::Deserialize;
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use utoipa::ToSchema;
use utoipa_axum::routes;
use uuid::Uuid;

use super::{
    Email, NewPassword, Problem,
    access::{COOKIE, Operator, Role, Routes, hash_session, session},
    attempts::Attempt,
    input::Input,
    password,
};
use crate::{App, events};

/// A working day. Nobody is asked to sign in again in the middle of one.
const SESSION_LIFETIME: Duration = Duration::from_hours(12);
/// From this many wrong passwords in a row on, each one locks the account for a while.
const TOLERATED_FAILURES: i32 = 5;
const LOCK: Duration = Duration::from_mins(1);

type Cookie = [(HeaderName, String); 1];

pub fn routes() -> Routes {
    Routes::new("account")
        .public(routes!(login))
        .allow(Role::Viewer, routes!(logout))
        .allow(Role::Viewer, routes!(me))
        .allow(Role::Viewer, routes!(change_password))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct Credentials {
    email: Email,
    #[schema(format = Password)]
    password: String,
}

/// Signs in. The answer sets the cookie that every other request needs.
#[utoipa::path(
    post,
    path = "/login",
    request_body = Credentials,
    responses((status = OK, body = Operator)),
)]
async fn login(
    State(app): State<Arc<App>>,
    Attempt(client): Attempt,
    Input(Credentials { email, password }): Input<Credentials>,
) -> Result<(Cookie, Json<Operator>), Problem> {
    // The same for every reason, or it would tell which accounts exist.
    let refuse = || {
        tracing::warn!(%client, "sign-in refused");
        Problem::new(StatusCode::UNAUTHORIZED).detail("wrong email address or password")
    };
    let hash = check(&app.db, &email, password).await?.ok_or_else(refuse)?;
    let mut tx = app.db.begin().await?;
    let operator = sqlx::query_as!(
        Operator,
        r#"UPDATE operators SET failed_logins = 0, locked_until = NULL
        WHERE email = $1 AND password_hash = $2 AND enabled
        RETURNING id, email AS "email: Email", role AS "role: Role""#,
        &email as &Email,
        hash,
    )
    .fetch_optional(&mut *tx)
    .await?
    // The account was changed while the password was checked.
    .ok_or_else(refuse)?;
    let cookie = open_session(&mut tx, operator.id).await?;
    tx.commit().await?;
    tracing::info!(operator = %operator.id, %client, "signed in");
    Ok((cookie, Json(operator)))
}

/// Ends the session.
#[utoipa::path(post, path = "/logout", responses((status = NO_CONTENT)))]
async fn logout(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> Result<(StatusCode, Cookie), Problem> {
    if let Some(session) = session(&headers) {
        sqlx::query!(
            "DELETE FROM operator_sessions WHERE token_hash = $1",
            &session[..],
        )
        .execute(&app.db)
        .await?;
    }
    Ok((StatusCode::NO_CONTENT, cookie("", Duration::ZERO)))
}

/// Tells who is signed in.
#[utoipa::path(get, path = "/me", responses((status = OK, body = Operator)))]
async fn me(operator: Operator) -> Json<Operator> {
    Json(operator)
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct PasswordChange {
    #[schema(format = Password)]
    current: String,
    new: NewPassword,
}

/// Changes the password of whoever is signed in, and ends all their other sessions.
#[utoipa::path(
    put,
    path = "/me/password",
    request_body = PasswordChange,
    responses((status = NO_CONTENT)),
)]
async fn change_password(
    State(app): State<Arc<App>>,
    operator: Operator,
    Input(PasswordChange { current, new }): Input<PasswordChange>,
) -> Result<(StatusCode, Cookie), Problem> {
    let refuse = || Problem::invalid("current", "is wrong, or was wrong too often");
    let hash = check(&app.db, &operator.email, current)
        .await?
        .ok_or_else(refuse)?;
    let new_hash = password::hash(new).await;
    let mut tx = app.db.begin().await?;
    sqlx::query_scalar!(
        "UPDATE operators SET password_hash = $3, failed_logins = 0, locked_until = NULL
        WHERE id = $1 AND password_hash = $2
        RETURNING id",
        operator.id,
        hash,
        new_hash,
    )
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(refuse)?;
    close_sessions(&mut tx, operator.id).await?;
    let cookie = open_session(&mut tx, operator.id).await?;
    let action = operator.action("operator.password_changed", json!({ "id": operator.id }));
    events::record(&mut tx, action).await?;
    tx.commit().await?;
    Ok((StatusCode::NO_CONTENT, cookie))
}

/// Returns the hash of the password if it is the right one. It is never the right one for an
/// account that does not exist, is disabled or is locked, and finding out always takes as long.
///
/// Every attempt counts as a failure until the caller resets the count. Counting failures
/// afterwards would leave those out that are made at the same time.
async fn check(db: &PgPool, email: &Email, password: String) -> Result<Option<String>, Problem> {
    let hash = sqlx::query_scalar!(
        "UPDATE operators SET
            failed_logins = failed_logins + 1,
            locked_until = CASE
                WHEN failed_logins + 1 >= $2 THEN now() + make_interval(secs => $3)
            END
        WHERE email = $1 AND enabled AND (locked_until IS NULL OR locked_until <= now())
        RETURNING password_hash",
        email as &Email,
        TOLERATED_FAILURES,
        LOCK.as_secs_f64(),
    )
    .fetch_optional(db)
    .await?;
    Ok(password::verify(password, hash).await)
}

async fn open_session(db: &mut PgConnection, operator: Uuid) -> sqlx::Result<Cookie> {
    let secret = BASE64_URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
    sqlx::query!(
        "INSERT INTO operator_sessions (token_hash, operator_id, expires_at)
        VALUES ($1, $2, now() + make_interval(secs => $3))",
        &hash_session(secret.as_bytes())[..],
        operator,
        SESSION_LIFETIME.as_secs_f64(),
    )
    .execute(db)
    .await?;
    Ok(cookie(&secret, SESSION_LIFETIME))
}

pub async fn close_sessions(db: &mut PgConnection, operator: Uuid) -> sqlx::Result<()> {
    sqlx::query!(
        "DELETE FROM operator_sessions WHERE operator_id = $1",
        operator,
    )
    .execute(db)
    .await?;
    Ok(())
}

fn cookie(value: &str, lifetime: Duration) -> Cookie {
    let lifetime = lifetime.as_secs();
    let cookie =
        format!("{COOKIE}={value}; Path=/; Max-Age={lifetime}; Secure; HttpOnly; SameSite=Strict");
    [(SET_COOKIE, cookie)]
}
