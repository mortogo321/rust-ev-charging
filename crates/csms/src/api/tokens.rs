//! The cards and apps with which drivers identify themselves at a station.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::routes;
use uuid::Uuid;

use super::{
    Problem,
    access::{Operator, Role, Routes},
    input::{Input, Name, nullable},
    page::{Page, Paging},
};
use crate::{App, events, gateway::is_identity};

/// Reading needs the same role as writing: whoever knows the value of a card can copy the card.
pub fn routes() -> Routes {
    Routes::new("tokens")
        .allow(Role::Operator, routes!(list, create))
        .allow(Role::Operator, routes!(edit))
}

/// What a card or an app says at a station. Its case does not matter.
#[derive(Debug, Deserialize, sqlx::Type, ToSchema)]
#[serde(try_from = "String")]
#[sqlx(transparent)]
#[schema(min_length = 1, max_length = 36, pattern = "^[A-Za-z0-9*_=:+|@.-]+$")]
struct TokenValue(String);

impl TryFrom<String> for TokenValue {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        // OCPP has the same type for both, only the lengths differ.
        if text.len() <= 36 && is_identity(&text) {
            Ok(Self(text.to_ascii_uppercase()))
        } else {
            Err("a token has 1 to 36 letters, digits or characters of *-_=:+|@.")
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
struct Token {
    id: Uuid,
    value: String,
    label: String,
    /// Stations refuse a disabled token.
    enabled: bool,
    #[schema(required = true)]
    expires_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct Filter {
    /// Only the token with this value.
    #[param(value_type = Option<String>)]
    value: Option<TokenValue>,
}

/// Lists tokens, the newest first.
#[utoipa::path(
    get,
    path = "/tokens",
    params(Filter, Paging),
    responses((status = OK, body = Page<Token>)),
)]
async fn list(
    State(app): State<Arc<App>>,
    Query(filter): Query<Filter>,
    Query(paging): Query<Paging>,
) -> Result<Json<Page<Token>>, Problem> {
    let tokens = sqlx::query_as!(
        Token,
        "SELECT id, value, label, enabled, expires_at, created_at FROM tokens
        WHERE id < $1 AND ($3::text IS NULL OR value = $3)
        ORDER BY id DESC LIMIT $2",
        paging.before,
        paging.rows(),
        filter.value as Option<TokenValue>,
    )
    .fetch_all(&app.db)
    .await?;
    Ok(Json(Page::new(tokens, &paging, |token| token.id)))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct NewToken {
    value: TokenValue,
    label: Name,
    expires_at: Option<DateTime<Utc>>,
}

/// Adds a token.
#[utoipa::path(
    post,
    path = "/tokens",
    request_body = NewToken,
    responses((status = CREATED, body = Token)),
)]
async fn create(
    State(app): State<Arc<App>>,
    operator: Operator,
    Input(new): Input<NewToken>,
) -> Result<(StatusCode, Json<Token>), Problem> {
    let mut tx = app.db.begin().await?;
    let token = sqlx::query_as!(
        Token,
        "INSERT INTO tokens (value, label, expires_at) VALUES ($1, $2, $3)
        RETURNING id, value, label, enabled, expires_at, created_at",
        new.value as TokenValue,
        new.label as Name,
        new.expires_at,
    )
    .fetch_one(&mut *tx)
    .await?;
    events::record(&mut tx, operator.action("token.created", &token)).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(token)))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct TokenEdit {
    label: Name,
    enabled: bool,
    #[serde(deserialize_with = "nullable")]
    #[schema(required = true)]
    expires_at: Option<DateTime<Utc>>,
}

/// Changes everything about a token but its value.
#[utoipa::path(
    put,
    path = "/tokens/{id}",
    request_body = TokenEdit,
    responses((status = OK, body = Token)),
)]
async fn edit(
    State(app): State<Arc<App>>,
    operator: Operator,
    Path(id): Path<Uuid>,
    Input(edit): Input<TokenEdit>,
) -> Result<Json<Token>, Problem> {
    let mut tx = app.db.begin().await?;
    let token = sqlx::query_as!(
        Token,
        "UPDATE tokens SET label = $2, enabled = $3, expires_at = $4 WHERE id = $1
        RETURNING id, value, label, enabled, expires_at, created_at",
        id,
        edit.label as Name,
        edit.enabled,
        edit.expires_at,
    )
    .fetch_one(&mut *tx)
    .await?;
    events::record(&mut tx, operator.action("token.changed", &token)).await?;
    tx.commit().await?;
    Ok(Json(token))
}
