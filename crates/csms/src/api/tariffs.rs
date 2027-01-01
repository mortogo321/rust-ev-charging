//! The price lists by which sessions are billed, and what one of them would charge.
//!
//! A tariff never changes, so that a bill can always be traced to the prices that made it. A site
//! gets other prices by getting another tariff.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, TimeDelta, Utc};
use chrono_tz::Tz;
use domain::tariff::{Bill, Range, RatingError, Reading, Tariff, Usage, rate};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::routes;
use uuid::Uuid;

use super::{
    Problem,
    access::{Operator, Role, Routes},
    input::{Input, Name},
    page::{Page, Paging},
};
use crate::{App, events};

/// Longest that a preview charges, and longest that it parks: two days each.
const MAX_PREVIEW_MINUTES: u32 = 2_880;
/// Most energy of a preview, 1 MWh.
const MAX_PREVIEW_WH: u32 = 1_000_000;

pub fn routes() -> Routes {
    Routes::new("tariffs")
        .allow(Role::Viewer, routes!(list))
        .allow(Role::Operator, routes!(create))
        .allow(Role::Viewer, routes!(read))
        .allow(Role::Operator, routes!(preview))
}

#[derive(Debug, Serialize, ToSchema)]
struct PriceList {
    id: Uuid,
    name: String,
    #[schema(value_type = Tariff)]
    definition: sqlx::types::Json<Tariff>,
    created_at: DateTime<Utc>,
}

/// Lists tariffs, the newest first.
#[utoipa::path(
    get,
    path = "/tariffs",
    params(Paging),
    responses((status = OK, body = Page<PriceList>)),
)]
async fn list(
    State(app): State<Arc<App>>,
    Query(paging): Query<Paging>,
) -> Result<Json<Page<PriceList>>, Problem> {
    let tariffs = sqlx::query_as!(
        PriceList,
        r#"SELECT id, name, definition AS "definition: sqlx::types::Json<Tariff>", created_at
        FROM tariffs WHERE id < $1
        ORDER BY id DESC LIMIT $2"#,
        paging.before,
        paging.rows(),
    )
    .fetch_all(&app.db)
    .await?;
    Ok(Json(Page::new(tariffs, &paging, |tariff| tariff.id)))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct NewTariff {
    name: Name,
    definition: Tariff,
}

/// Adds a tariff.
#[utoipa::path(
    post,
    path = "/tariffs",
    request_body = NewTariff,
    responses((status = CREATED, body = PriceList)),
)]
async fn create(
    State(app): State<Arc<App>>,
    operator: Operator,
    Input(new): Input<NewTariff>,
) -> Result<(StatusCode, Json<PriceList>), Problem> {
    new.definition
        .validate()
        .map_err(|error| Problem::invalid("definition", error.to_string()))?;
    let mut tx = app.db.begin().await?;
    let tariff = sqlx::query_as!(
        PriceList,
        r#"INSERT INTO tariffs (name, definition) VALUES ($1, $2)
        RETURNING id, name, definition AS "definition: sqlx::types::Json<Tariff>", created_at"#,
        new.name as Name,
        sqlx::types::Json(new.definition) as sqlx::types::Json<Tariff>,
    )
    .fetch_one(&mut *tx)
    .await?;
    events::record(&mut tx, operator.action("tariff.created", &tariff)).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(tariff)))
}

/// Reads a tariff.
#[utoipa::path(
    get,
    path = "/tariffs/{id}",
    responses((status = OK, body = PriceList)),
)]
async fn read(
    State(app): State<Arc<App>>,
    Path(id): Path<Uuid>,
) -> Result<Json<PriceList>, Problem> {
    let tariff = sqlx::query_as!(
        PriceList,
        r#"SELECT id, name, definition AS "definition: sqlx::types::Json<Tariff>", created_at
        FROM tariffs WHERE id = $1"#,
        id,
    )
    .fetch_one(&app.db)
    .await?;
    Ok(Json(tariff))
}

/// A session that did not happen: the energy flows evenly while charging, then the vehicle stays
/// plugged in without charging.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct TariffPreview {
    definition: Tariff,
    /// The IANA name of the zone in which the restrictions are read, such as `Europe/Paris`.
    time_zone: String,
    started_at: DateTime<Utc>,
    #[schema(maximum = 2880)]
    charging_minutes: u32,
    #[schema(maximum = 1_000_000)]
    energy_wh: u32,
    #[schema(maximum = 2880)]
    parking_minutes: u32,
}

/// Prices an imagined session against a tariff that need not be stored.
#[utoipa::path(
    post,
    path = "/tariffs/preview",
    request_body = TariffPreview,
    responses((status = OK, body = Bill)),
)]
async fn preview(Input(preview): Input<TariffPreview>) -> Result<Json<Bill>, Problem> {
    for (field, value, max) in [
        (
            "charging_minutes",
            preview.charging_minutes,
            MAX_PREVIEW_MINUTES,
        ),
        ("energy_wh", preview.energy_wh, MAX_PREVIEW_WH),
        (
            "parking_minutes",
            preview.parking_minutes,
            MAX_PREVIEW_MINUTES,
        ),
    ] {
        if value > max {
            return Err(Problem::invalid(field, format!("at most {max}")));
        }
    }
    let zone: Tz = preview
        .time_zone
        .parse()
        .map_err(|_| Problem::invalid("time_zone", "unknown time zone"))?;
    let after = |at: DateTime<Utc>, minutes: u32| {
        at.checked_add_signed(TimeDelta::minutes(minutes.into()))
            .ok_or_else(|| unrated(RatingError::Duration))
    };
    let charged_at = after(preview.started_at, preview.charging_minutes)?;
    let ended_at = after(charged_at, preview.parking_minutes)?;
    // Rating interpolates between readings, so one at the end of the charge says it all.
    let usage = Usage {
        started_at: preview.started_at,
        ended_at,
        meter_start_wh: 0,
        readings: vec![Reading {
            at: charged_at,
            energy_wh: preview.energy_wh.into(),
        }],
        idle: vec![Range {
            from: charged_at,
            to: ended_at,
        }],
    };
    rate(&preview.definition, zone, &usage)
        .map(Json)
        .map_err(unrated)
}

fn unrated(error: RatingError) -> Problem {
    let problem = Problem::new(StatusCode::UNPROCESSABLE_ENTITY).detail(error.to_string());
    match error {
        RatingError::InvalidTariff(_) => problem.field("definition"),
        _ => problem,
    }
}
