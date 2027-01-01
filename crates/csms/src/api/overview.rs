//! The state of the whole installation in a few numbers.

use std::sync::Arc;

use axum::{Json, extract::State};
use serde::Serialize;
use utoipa::ToSchema;
use utoipa_axum::routes;

use super::{
    Problem,
    access::{Role, Routes},
};
use crate::App;

pub fn routes() -> Routes {
    Routes::new("overview").allow(Role::Viewer, routes!(read))
}

#[derive(Debug, Serialize, ToSchema)]
struct Overview {
    /// All sites.
    sites: i64,
    /// All stations.
    stations: i64,
    /// Stations that have a connection to a node.
    stations_connected: i64,
    /// Connectors that report a fault.
    connectors_faulted: i64,
    /// Sessions that have not ended.
    sessions_running: i64,
    /// Sum of the power that the running sessions last reported, in W.
    power_w: i64,
    /// Energy of the sessions that ended in the last 24 hours, in Wh.
    energy_wh: i64,
}

/// Sums up the state of all sites.
#[utoipa::path(get, path = "/overview", responses((status = OK, body = Overview)))]
async fn read(State(app): State<Arc<App>>) -> Result<Json<Overview>, Problem> {
    let overview = sqlx::query_as!(
        Overview,
        r#"SELECT
            (SELECT count(*) FROM sites) AS "sites!",
            (SELECT count(*) FROM stations) AS "stations!",
            (SELECT count(*) FROM stations WHERE node_id IS NOT NULL) AS "stations_connected!",
            (SELECT count(*) FROM connectors WHERE status = 'faulted') AS "connectors_faulted!",
            running.sessions AS "sessions_running!",
            running.power_w AS "power_w!",
            (SELECT COALESCE(sum(meter_wh - meter_start_wh), 0)::bigint FROM sessions
                WHERE ended_at > now() - interval '24 hours') AS "energy_wh!"
        FROM (
            SELECT count(*) AS sessions, COALESCE(sum(power_w), 0)::bigint AS power_w
            FROM sessions WHERE ended_at IS NULL
        ) running"#,
    )
    .fetch_one(&app.db)
    .await?;
    Ok(Json(overview))
}
