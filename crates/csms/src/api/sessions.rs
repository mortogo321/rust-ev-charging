//! Charging sessions and what was measured during them.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
};
use chrono::{DateTime, Utc};
use domain::tariff::Bill;
use serde::{Deserialize, Serialize};
use sqlx::QueryBuilder;
use utoipa::ToSchema;
use utoipa_axum::routes;
use uuid::Uuid;

use super::{
    Problem,
    access::{Role, Routes},
    page::{Page, Paging},
};
use crate::{App, billing};

/// The parts into which a session is divided for its meter values, which bounds how many there are
/// to draw however often the station reports.
const METER_INTERVALS: f64 = 500.0;

pub fn routes() -> Routes {
    Routes::new("sessions")
        .allow(Role::Viewer, routes!(list))
        .allow(Role::Viewer, routes!(show))
        .allow(Role::Viewer, routes!(meter_values))
}

#[derive(Debug, Serialize, sqlx::FromRow, ToSchema)]
struct ChargingSession {
    id: Uuid,
    station_id: Uuid,
    evse_id: i32,
    #[schema(required = true)]
    connector_id: Option<i32>,
    #[schema(required = true)]
    token_id: Option<Uuid>,
    #[schema(required = true)]
    tariff_id: Option<Uuid>,
    started_at: DateTime<Utc>,
    #[schema(required = true)]
    ended_at: Option<DateTime<Utc>>,
    #[schema(required = true)]
    stop_reason: Option<String>,
    /// Since the start.
    #[schema(required = true)]
    energy_wh: Option<i64>,
    /// Only while the session runs.
    #[schema(required = true)]
    power_w: Option<i32>,
    #[schema(required = true)]
    soc_percent: Option<i16>,
    #[schema(required = true)]
    metered_at: Option<DateTime<Utc>>,
    #[schema(value_type = Option<Bill>, required = true)]
    bill: Option<sqlx::types::Json<Bill>>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct SessionFilter {
    /// Only the sessions at the stations of this site.
    site_id: Option<Uuid>,
    /// Only the sessions at this station.
    station_id: Option<Uuid>,
    /// Only the sessions that still run, or only those that have ended.
    running: Option<bool>,
}

/// Lists sessions, the newest first.
///
/// A running session has no bill here: read it on its own to see what it costs so far. An ended one
/// shows the stored bill, which is never priced again.
#[utoipa::path(
    get,
    path = "/sessions",
    params(SessionFilter, Paging),
    responses((status = OK, body = Page<ChargingSession>)),
)]
async fn list(
    State(app): State<Arc<App>>,
    Query(filter): Query<SessionFilter>,
    Query(paging): Query<Paging>,
) -> Result<Json<Page<ChargingSession>>, Problem> {
    // Only the conditions that apply, so that each combination uses the index that fits.
    let mut query = QueryBuilder::new(
        "SELECT id, station_id, evse_id, connector_id, token_id, tariff_id, started_at, ended_at,
            stop_reason, meter_wh - meter_start_wh AS energy_wh, power_w, soc_percent, metered_at,
            bill
        FROM sessions WHERE id < ",
    );
    query.push_bind(paging.before);
    if let Some(site) = filter.site_id {
        query
            .push(" AND station_id IN (SELECT id FROM stations WHERE site_id = ")
            .push_bind(site)
            .push(")");
    }
    if let Some(station) = filter.station_id {
        query.push(" AND station_id = ").push_bind(station);
    }
    match filter.running {
        Some(true) => query.push(" AND ended_at IS NULL"),
        Some(false) => query.push(" AND ended_at IS NOT NULL"),
        None => &mut query,
    };
    query
        .push(" ORDER BY id DESC LIMIT ")
        .push_bind(paging.rows());
    let sessions: Vec<ChargingSession> = query.build_query_as().fetch_all(&app.db).await?;
    Ok(Json(Page::new(sessions, &paging, |session| session.id)))
}

/// Shows a session and its bill.
///
/// A running session is priced as of now, so its bill grows. An ended one shows the stored bill,
/// which is never priced again.
#[utoipa::path(
    get,
    path = "/sessions/{id}",
    params(("id" = Uuid, Path)),
    responses((status = OK, body = ChargingSession)),
)]
async fn show(
    State(app): State<Arc<App>>,
    Path(id): Path<Uuid>,
) -> Result<Json<ChargingSession>, Problem> {
    let mut db = app.db.acquire().await?;
    let mut session = sqlx::query_as!(
        ChargingSession,
        r#"SELECT id, station_id, evse_id, connector_id, token_id, tariff_id, started_at, ended_at,
            stop_reason, meter_wh - meter_start_wh AS energy_wh, power_w, soc_percent, metered_at,
            bill AS "bill: sqlx::types::Json<Bill>"
        FROM sessions WHERE id = $1"#,
        id,
    )
    .fetch_one(&mut *db)
    .await?;
    if session.ended_at.is_none() {
        let bill = billing::price(&mut db, id, Utc::now()).await?;
        session.bill = bill.map(sqlx::types::Json);
    }
    Ok(Json(session))
}

#[derive(Debug, Serialize, ToSchema)]
struct MeterPoint {
    at: DateTime<Utc>,
    /// Since the start of the session.
    #[schema(required = true)]
    energy_wh: Option<i64>,
    #[schema(required = true)]
    power_w: Option<i32>,
    /// Of the phase with the highest current.
    #[schema(required = true)]
    current_ma: Option<i32>,
    #[schema(required = true)]
    soc_percent: Option<i16>,
}

/// Shows what was measured during a session, the oldest first.
///
/// The session is divided into 500 equal parts of at least one second, and of each part the last
/// reading is shown.
#[utoipa::path(
    get,
    path = "/sessions/{id}/meter-values",
    params(("id" = Uuid, Path)),
    responses((status = OK, body = Vec<MeterPoint>)),
)]
async fn meter_values(
    State(app): State<Arc<App>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Vec<MeterPoint>>, Problem> {
    // The readings count as well: the clock of a station can put some before the start.
    let session = sqlx::query!(
        r#"SELECT se.meter_start_wh,
            LEAST(se.started_at, min(m.sampled_at)) AS "from!",
            GREATEST(se.started_at, se.ended_at, max(m.sampled_at)) AS "to!"
        FROM sessions se LEFT JOIN meter_values m ON m.session_id = se.id
        WHERE se.id = $1
        GROUP BY se.id"#,
        id,
    )
    .fetch_one(&app.db)
    .await?;
    let points = sqlx::query_as!(
        MeterPoint,
        r#"SELECT DISTINCT ON (part) sampled_at AS "at!", energy_wh - $5::bigint AS energy_wh,
            power_w, current_ma, soc_percent
        FROM (
            SELECT *, date_bin(
                GREATEST(($3::timestamptz - $2::timestamptz) / $4::float8, interval '1 second'),
                sampled_at, $2) AS part
            FROM meter_values WHERE session_id = $1
        ) readings
        ORDER BY part, sampled_at DESC"#,
        id,
        session.from,
        session.to,
        METER_INTERVALS,
        session.meter_start_wh,
    )
    .fetch_all(&app.db)
    .await?;
    Ok(Json(points))
}
