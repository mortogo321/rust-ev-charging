//! Where events are sent to, and how that went.
//!
//! Only admins get here, reading included: a webhook sends what happens to somebody else.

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
    input::Input,
    page::{Page, Paging},
};
use crate::{
    App,
    events::{self, Kind},
};

/// Longest URL of a webhook, as it is stored.
const MAX_URL_LENGTH: usize = 2_048;

pub fn routes() -> Routes {
    Routes::new("webhooks")
        .allow(Role::Admin, routes!(list, create))
        .allow(Role::Admin, routes!(edit, remove))
        .allow(Role::Admin, routes!(deliveries))
}

#[derive(Debug, Serialize, ToSchema)]
struct Webhook {
    id: Uuid,
    url: String,
    #[schema(value_type = Vec<Kind>)]
    event_kinds: Vec<String>,
    /// Nothing is sent to a disabled webhook.
    enabled: bool,
    created_at: DateTime<Utc>,
}

/// The kinds of event that a webhook wants, each one once.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(try_from = "Vec<Kind>")]
#[schema(value_type = Vec<Kind>, min_items = 1)]
struct EventKinds(Vec<String>);

impl TryFrom<Vec<Kind>> for EventKinds {
    type Error = &'static str;

    fn try_from(kinds: Vec<Kind>) -> Result<Self, Self::Error> {
        let mut names = Vec::new();
        for kind in kinds {
            let name = kind.as_str().to_owned();
            if !names.contains(&name) {
                names.push(name);
            }
        }
        if names.is_empty() {
            return Err("at least one kind of event");
        }
        Ok(Self(names))
    }
}

/// Returns the URL as the parser writes it.
fn checked_url(app: &App, url: &str) -> Result<String, Problem> {
    let url = app
        .webhooks
        .check_url(url)
        .map_err(|error| Problem::invalid("url", error.to_string()))?;
    if url.as_str().len() > MAX_URL_LENGTH {
        let detail = format!("a URL has at most {MAX_URL_LENGTH} characters");
        return Err(Problem::invalid("url", detail));
    }
    Ok(url.into())
}

/// Lists webhooks, the newest first.
#[utoipa::path(
    get,
    path = "/webhooks",
    params(Paging),
    responses((status = OK, body = Page<Webhook>)),
)]
async fn list(
    State(app): State<Arc<App>>,
    Query(paging): Query<Paging>,
) -> Result<Json<Page<Webhook>>, Problem> {
    let webhooks = sqlx::query_as!(
        Webhook,
        "SELECT id, url, event_kinds, enabled, created_at FROM webhooks
        WHERE id < $1
        ORDER BY id DESC LIMIT $2",
        paging.before,
        paging.rows(),
    )
    .fetch_all(&app.db)
    .await?;
    Ok(Json(Page::new(webhooks, &paging, |webhook| webhook.id)))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct NewWebhook {
    #[schema(max_length = 2048)]
    url: String,
    event_kinds: EventKinds,
}

// No `Debug`, which would show the secret.
#[derive(Serialize, ToSchema)]
struct CreatedWebhook {
    webhook: Webhook,
    /// Verifies the signatures of deliveries. It belongs to the webhook for good, so a new secret
    /// means a new webhook.
    secret: String,
}

/// Adds a webhook and tells its secret.
#[utoipa::path(
    post,
    path = "/webhooks",
    request_body = NewWebhook,
    responses((status = CREATED, body = CreatedWebhook)),
)]
async fn create(
    State(app): State<Arc<App>>,
    operator: Operator,
    Input(new): Input<NewWebhook>,
) -> Result<(StatusCode, Json<CreatedWebhook>), Problem> {
    let url = checked_url(&app, &new.url)?;
    let mut tx = app.db.begin().await?;
    let webhook = sqlx::query_as!(
        Webhook,
        "INSERT INTO webhooks (url, event_kinds) VALUES ($1, $2)
        RETURNING id, url, event_kinds, enabled, created_at",
        url,
        &new.event_kinds.0,
    )
    .fetch_one(&mut *tx)
    .await?;
    events::record(&mut tx, operator.action("webhook.created", &webhook)).await?;
    tx.commit().await?;
    let secret = app.webhooks.secret(webhook.id);
    Ok((
        StatusCode::CREATED,
        Json(CreatedWebhook { webhook, secret }),
    ))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct WebhookEdit {
    #[schema(max_length = 2048)]
    url: String,
    event_kinds: EventKinds,
    enabled: bool,
}

/// Changes everything about a webhook but its secret.
#[utoipa::path(
    put,
    path = "/webhooks/{id}",
    request_body = WebhookEdit,
    responses((status = OK, body = Webhook)),
)]
async fn edit(
    State(app): State<Arc<App>>,
    operator: Operator,
    Path(id): Path<Uuid>,
    Input(edit): Input<WebhookEdit>,
) -> Result<Json<Webhook>, Problem> {
    let url = checked_url(&app, &edit.url)?;
    let mut tx = app.db.begin().await?;
    let webhook = sqlx::query_as!(
        Webhook,
        "UPDATE webhooks SET url = $2, event_kinds = $3, enabled = $4 WHERE id = $1
        RETURNING id, url, event_kinds, enabled, created_at",
        id,
        url,
        &edit.event_kinds.0,
        edit.enabled,
    )
    .fetch_one(&mut *tx)
    .await?;
    events::record(&mut tx, operator.action("webhook.changed", &webhook)).await?;
    tx.commit().await?;
    Ok(Json(webhook))
}

/// Deletes a webhook, along with its deliveries.
#[utoipa::path(
    delete,
    path = "/webhooks/{id}",
    responses((status = NO_CONTENT)),
)]
async fn remove(
    State(app): State<Arc<App>>,
    operator: Operator,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Problem> {
    let mut tx = app.db.begin().await?;
    let webhook = sqlx::query_as!(
        Webhook,
        "DELETE FROM webhooks WHERE id = $1
        RETURNING id, url, event_kinds, enabled, created_at",
        id,
    )
    .fetch_one(&mut *tx)
    .await?;
    events::record(&mut tx, operator.action("webhook.deleted", &webhook)).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// An event on its way to a webhook.
#[derive(Debug, Serialize, ToSchema)]
struct Delivery {
    /// The `webhook-id` header of every attempt.
    id: Uuid,
    event_id: i64,
    #[schema(value_type = Kind)]
    event_kind: String,
    event_at: DateTime<Utc>,
    attempts: i32,
    /// `null` once it is delivered or given up.
    #[schema(required = true)]
    next_attempt_at: Option<DateTime<Utc>>,
    #[schema(required = true)]
    delivered_at: Option<DateTime<Utc>>,
    /// Why the last attempt failed.
    #[schema(required = true)]
    error: Option<String>,
}

/// Lists the deliveries to a webhook, the newest first.
#[utoipa::path(
    get,
    path = "/webhooks/{id}/deliveries",
    params(Paging),
    responses((status = OK, body = Page<Delivery>)),
)]
async fn deliveries(
    State(app): State<Arc<App>>,
    Path(id): Path<Uuid>,
    Query(paging): Query<Paging>,
) -> Result<Json<Page<Delivery>>, Problem> {
    // An unknown webhook is not the same as one without deliveries.
    sqlx::query!("SELECT id FROM webhooks WHERE id = $1", id)
        .fetch_one(&app.db)
        .await?;
    let deliveries = sqlx::query_as!(
        Delivery,
        "SELECT d.id, d.event_id, e.kind AS event_kind, e.at AS event_at, d.attempts,
            d.next_attempt_at, d.delivered_at, d.error
        FROM webhook_deliveries d JOIN events e ON e.id = d.event_id
        WHERE d.webhook_id = $1 AND d.id < $2
        ORDER BY d.id DESC LIMIT $3",
        id,
        paging.before,
        paging.rows(),
    )
    .fetch_all(&app.db)
    .await?;
    Ok(Json(Page::new(deliveries, &paging, |delivery| delivery.id)))
}
