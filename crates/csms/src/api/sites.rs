//! The places with stations. All stations of a site share one grid connection.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use domain::load::fits;
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use utoipa::ToSchema;
use utoipa_axum::routes;
use uuid::Uuid;

use super::{
    Problem,
    access::{Operator, Role, Routes},
    input::{Input, Name, nullable},
    page::{Page, Paging},
};
use crate::{App, balancer::IDLE_LIMIT_MA, events, live::Change};

/// 10 kA, more than any connection that stations hang on.
const MAX_GRID_LIMIT_MA: i32 = 10_000_000;

pub fn routes() -> Routes {
    Routes::new("sites")
        .allow(Role::Viewer, routes!(list))
        .allow(Role::Operator, routes!(create))
        .allow(Role::Viewer, routes!(show))
        .allow(Role::Operator, routes!(edit))
        .allow(Role::Viewer, routes!(load))
}

/// An IANA time zone name.
#[derive(Debug, Deserialize, sqlx::Type, ToSchema)]
#[serde(try_from = "String")]
#[sqlx(transparent)]
#[schema(examples("Europe/Berlin"))]
struct TimeZone(String);

impl TryFrom<String> for TimeZone {
    type Error = &'static str;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        match name.parse::<Tz>() {
            Ok(_) => Ok(Self(name)),
            Err(_) => Err("unknown time zone"),
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
struct Site {
    id: Uuid,
    name: String,
    time_zone: String,
    /// What the grid connection carries per phase.
    grid_limit_ma: i32,
    /// Without a tariff, sessions are free.
    #[schema(required = true)]
    tariff_id: Option<Uuid>,
    created_at: DateTime<Utc>,
}

fn check_grid_limit(grid_limit_ma: i32) -> Result<(), Problem> {
    if (IDLE_LIMIT_MA..=MAX_GRID_LIMIT_MA).contains(&grid_limit_ma) {
        Ok(())
    } else {
        Err(Problem::invalid(
            "grid_limit_ma",
            "must be between 6000 and 10000000",
        ))
    }
}

/// Whether every EVSE of the site's stations can hold the minimum current at the same time. A
/// station that has not reported its EVSEs has at least one.
///
/// The caller has to hold the site row, or another transaction may take the same room.
pub(super) async fn feeds_its_stations(
    db: &mut PgConnection,
    site: Uuid,
    grid_limit_ma: i32,
) -> sqlx::Result<bool> {
    let evses = sqlx::query_scalar!(
        r#"SELECT COALESCE(sum(GREATEST(e.reported, 1)), 0)::bigint AS "evses!"
        FROM stations s
        CROSS JOIN LATERAL (SELECT count(*) AS reported FROM evses WHERE station_id = s.id) e
        WHERE s.site_id = $1"#,
        site,
    )
    .fetch_one(db)
    .await?;
    let evses = usize::try_from(evses).unwrap_or(usize::MAX);
    Ok(fits(grid_limit_ma.unsigned_abs(), evses))
}

/// Lists sites, the newest first.
#[utoipa::path(
    get,
    path = "/sites",
    params(Paging),
    responses((status = OK, body = Page<Site>)),
)]
async fn list(
    State(app): State<Arc<App>>,
    Query(paging): Query<Paging>,
) -> Result<Json<Page<Site>>, Problem> {
    let sites = sqlx::query_as!(
        Site,
        "SELECT id, name, time_zone, grid_limit_ma, tariff_id, created_at FROM sites
        WHERE id < $1 ORDER BY id DESC LIMIT $2",
        paging.before,
        paging.rows(),
    )
    .fetch_all(&app.db)
    .await?;
    Ok(Json(Page::new(sites, &paging, |site| site.id)))
}

/// Shows a site.
#[utoipa::path(
    get,
    path = "/sites/{id}",
    responses((status = OK, body = Site)),
)]
async fn show(State(app): State<Arc<App>>, Path(id): Path<Uuid>) -> Result<Json<Site>, Problem> {
    let site = sqlx::query_as!(
        Site,
        "SELECT id, name, time_zone, grid_limit_ma, tariff_id, created_at FROM sites
        WHERE id = $1",
        id,
    )
    .fetch_one(&app.db)
    .await?;
    Ok(Json(site))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct NewSite {
    name: Name,
    time_zone: TimeZone,
    grid_limit_ma: i32,
    tariff_id: Option<Uuid>,
}

/// Adds a site.
#[utoipa::path(
    post,
    path = "/sites",
    request_body = NewSite,
    responses((status = CREATED, body = Site)),
)]
async fn create(
    State(app): State<Arc<App>>,
    operator: Operator,
    Input(new): Input<NewSite>,
) -> Result<(StatusCode, Json<Site>), Problem> {
    check_grid_limit(new.grid_limit_ma)?;
    let mut tx = app.db.begin().await?;
    let site = sqlx::query_as!(
        Site,
        "INSERT INTO sites (name, time_zone, grid_limit_ma, tariff_id) VALUES ($1, $2, $3, $4)
        RETURNING id, name, time_zone, grid_limit_ma, tariff_id, created_at",
        new.name as Name,
        new.time_zone as TimeZone,
        new.grid_limit_ma,
        new.tariff_id,
    )
    .fetch_one(&mut *tx)
    .await?;
    events::record(&mut tx, operator.action("site.created", &site)).await?;
    tx.commit().await?;
    app.live.changed(Change::Site(site.id));
    Ok((StatusCode::CREATED, Json(site)))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct SiteEdit {
    name: Name,
    time_zone: TimeZone,
    grid_limit_ma: i32,
    #[serde(deserialize_with = "nullable")]
    #[schema(required = true)]
    tariff_id: Option<Uuid>,
}

/// Changes a site.
///
/// Another tariff applies to sessions that start later.
#[utoipa::path(
    put,
    path = "/sites/{id}",
    request_body = SiteEdit,
    responses((status = OK, body = Site)),
)]
async fn edit(
    State(app): State<Arc<App>>,
    operator: Operator,
    Path(id): Path<Uuid>,
    Input(edit): Input<SiteEdit>,
) -> Result<Json<Site>, Problem> {
    check_grid_limit(edit.grid_limit_ma)?;
    let mut tx = app.db.begin().await?;
    // Locked first, so that no station is added meanwhile.
    let grid_limit_ma = sqlx::query_scalar!(
        "SELECT grid_limit_ma FROM sites WHERE id = $1 FOR NO KEY UPDATE",
        id,
    )
    .fetch_one(&mut *tx)
    .await?;
    // Stations report their EVSEs by themselves, so a site can already have more than its limit
    // feeds. Everything else about it may still change.
    if edit.grid_limit_ma < grid_limit_ma
        && !feeds_its_stations(&mut tx, id, edit.grid_limit_ma).await?
    {
        return Err(Problem::invalid(
            "grid_limit_ma",
            "too small for the stations of the site",
        ));
    }
    let site = sqlx::query_as!(
        Site,
        "UPDATE sites SET name = $2, time_zone = $3, grid_limit_ma = $4, tariff_id = $5
        WHERE id = $1
        RETURNING id, name, time_zone, grid_limit_ma, tariff_id, created_at",
        id,
        edit.name as Name,
        edit.time_zone as TimeZone,
        edit.grid_limit_ma,
        edit.tariff_id,
    )
    .fetch_one(&mut *tx)
    .await?;
    events::record(&mut tx, operator.action("site.changed", &site)).await?;
    tx.commit().await?;
    app.live.changed(Change::Site(id));
    app.balancer.request(id);
    Ok(Json(site))
}

#[derive(Debug, Serialize, ToSchema)]
struct SiteLoad {
    grid_limit_ma: i32,
    /// The sum over all EVSEs.
    granted_ma: i64,
    evses: Vec<EvseLoad>,
}

#[derive(Debug, Serialize, ToSchema)]
struct EvseLoad {
    station_id: Uuid,
    identity: String,
    evse_id: i32,
    connected: bool,
    max_current_ma: i32,
    /// The most the EVSE may be drawing now.
    granted_ma: i32,
    /// A new limit was sent and not answered yet.
    changing: bool,
    #[schema(required = true)]
    session_id: Option<Uuid>,
    #[schema(required = true)]
    power_w: Option<i32>,
}

/// Shows how the grid connection of a site is shared.
#[utoipa::path(
    get,
    path = "/sites/{id}/load",
    responses((status = OK, body = SiteLoad)),
)]
async fn load(
    State(app): State<Arc<App>>,
    Path(id): Path<Uuid>,
) -> Result<Json<SiteLoad>, Problem> {
    let grid_limit_ma = sqlx::query_scalar!("SELECT grid_limit_ma FROM sites WHERE id = $1", id)
        .fetch_one(&app.db)
        .await?;
    let evses = sqlx::query_as!(
        EvseLoad,
        r#"SELECT e.station_id, s.identity, e.evse_id, s.node_id IS NOT NULL AS "connected!",
            s.max_current_ma, e.granted_ma, e.limit_command_id IS NOT NULL AS "changing!",
            se.id AS "session_id?", se.power_w AS "power_w?"
        FROM evses e
        JOIN stations s ON s.id = e.station_id
        LEFT JOIN sessions se
            ON se.station_id = e.station_id AND se.evse_id = e.evse_id AND se.ended_at IS NULL
        WHERE s.site_id = $1
        ORDER BY s.identity, e.evse_id"#,
        id,
    )
    .fetch_all(&app.db)
    .await?;
    Ok(Json(SiteLoad {
        grid_limit_ma,
        granted_ma: evses.iter().map(|evse| i64::from(evse.granted_ma)).sum(),
        evses,
    }))
}
