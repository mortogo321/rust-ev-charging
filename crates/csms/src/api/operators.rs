//! The people who use the API, managed by the admins among them.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use utoipa::ToSchema;
use utoipa_axum::routes;
use uuid::Uuid;

use super::{
    Email, NewPassword, Problem,
    access::{Operator, Role, Routes},
    input::Input,
    login::close_sessions,
    page::{Page, Paging},
    password,
};
use crate::{App, events};

pub fn routes() -> Routes {
    Routes::new("operators")
        .allow(Role::Admin, routes!(list, create))
        .allow(Role::Admin, routes!(edit))
        .allow(Role::Admin, routes!(reset_password))
}

/// An operator as admins see them.
#[derive(Debug, Serialize, ToSchema)]
struct Account {
    id: Uuid,
    email: Email,
    role: Role,
    /// A disabled operator cannot sign in.
    enabled: bool,
    created_at: DateTime<Utc>,
}

/// Lists operators, the newest first.
#[utoipa::path(
    get,
    path = "/operators",
    params(Paging),
    responses((status = OK, body = Page<Account>)),
)]
async fn list(
    State(app): State<Arc<App>>,
    Query(paging): Query<Paging>,
) -> Result<Json<Page<Account>>, Problem> {
    let accounts = sqlx::query_as!(
        Account,
        r#"SELECT id, email AS "email: Email", role AS "role: Role", enabled, created_at
        FROM operators WHERE id < $1 ORDER BY id DESC LIMIT $2"#,
        paging.before,
        paging.rows(),
    )
    .fetch_all(&app.db)
    .await?;
    Ok(Json(Page::new(accounts, &paging, |account| account.id)))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct NewAccount {
    email: Email,
    role: Role,
    password: NewPassword,
}

/// Adds an operator.
#[utoipa::path(
    post,
    path = "/operators",
    request_body = NewAccount,
    responses((status = CREATED, body = Account)),
)]
async fn create(
    State(app): State<Arc<App>>,
    operator: Operator,
    Input(new): Input<NewAccount>,
) -> Result<(StatusCode, Json<Account>), Problem> {
    let hash = password::hash(new.password).await;
    let mut tx = app.db.begin().await?;
    let account = sqlx::query_as!(
        Account,
        r#"INSERT INTO operators (email, role, password_hash) VALUES ($1, $2, $3)
        RETURNING id, email AS "email: Email", role AS "role: Role", enabled, created_at"#,
        new.email as Email,
        new.role as Role,
        hash,
    )
    .fetch_one(&mut *tx)
    .await?;
    events::record(&mut tx, operator.action("operator.created", &account)).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(account)))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct AccountEdit {
    role: Role,
    enabled: bool,
}

/// Changes what another operator may do. Disabling one also signs them out.
#[utoipa::path(
    put,
    path = "/operators/{id}",
    request_body = AccountEdit,
    responses((status = OK, body = Account)),
)]
async fn edit(
    State(app): State<Arc<App>>,
    operator: Operator,
    Path(id): Path<Uuid>,
    Input(edit): Input<AccountEdit>,
) -> Result<Json<Account>, Problem> {
    refuse_own(&operator, id)?;
    let mut tx = app.db.begin().await?;
    let account = sqlx::query_as!(
        Account,
        r#"UPDATE operators SET role = $2, enabled = $3 WHERE id = $1
        RETURNING id, email AS "email: Email", role AS "role: Role", enabled, created_at"#,
        id,
        edit.role as Role,
        edit.enabled,
    )
    .fetch_one(&mut *tx)
    .await?;
    if !account.enabled {
        close_sessions(&mut tx, id).await?;
    }
    events::record(&mut tx, operator.action("operator.changed", &account)).await?;
    tx.commit().await?;
    Ok(Json(account))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct PasswordReset {
    password: NewPassword,
}

/// Gives another operator a new password, and signs them out.
#[utoipa::path(
    put,
    path = "/operators/{id}/password",
    request_body = PasswordReset,
    responses((status = NO_CONTENT)),
)]
async fn reset_password(
    State(app): State<Arc<App>>,
    operator: Operator,
    Path(id): Path<Uuid>,
    Input(reset): Input<PasswordReset>,
) -> Result<StatusCode, Problem> {
    refuse_own(&operator, id)?;
    let hash = password::hash(reset.password).await;
    let mut tx = app.db.begin().await?;
    sqlx::query_scalar!(
        "UPDATE operators SET password_hash = $2, failed_logins = 0, locked_until = NULL
        WHERE id = $1
        RETURNING id",
        id,
        hash,
    )
    .fetch_one(&mut *tx)
    .await?;
    close_sessions(&mut tx, id).await?;
    let action = operator.action("operator.password_reset", json!({ "id": id }));
    events::record(&mut tx, action).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// An admin who gives up their own access by mistake could not take it back. And whoever finds a
/// signed-in browser must not be able to set a password without knowing the old one.
fn refuse_own(operator: &Operator, id: Uuid) -> Result<(), Problem> {
    if operator.id == id {
        return Err(Problem::new(StatusCode::FORBIDDEN).detail("this is your own account"));
    }
    Ok(())
}

/// Adds an operator from the command line, unless there is one with this email address. Returns
/// whether it did.
pub async fn create_operator(
    db: &PgPool,
    email: &Email,
    password: NewPassword,
    role: Role,
) -> sqlx::Result<bool> {
    let added = sqlx::query!(
        "INSERT INTO operators (email, role, password_hash) VALUES ($1, $2, $3)
        ON CONFLICT (email) DO NOTHING",
        email as &Email,
        role as Role,
        password::hash(password).await,
    )
    .execute(db)
    .await?;
    Ok(added.rows_affected() == 1)
}
