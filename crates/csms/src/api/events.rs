//! The activity feed and audit trail, as [`crate::events`] recorded them.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use sqlx::QueryBuilder;
use utoipa::ToSchema;
use utoipa_axum::routes;
use uuid::Uuid;

use super::{
    Problem,
    access::{Operator, Role, Routes},
    page::Limit,
};
use crate::{
    App,
    events::{Kind, Stored},
};

pub fn routes() -> Routes {
    Routes::new("events").allow(Role::Viewer, routes!(list))
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct Filter {
    /// Only events of this kind. `operator.action` is for admins.
    #[param(inline)]
    kind: Option<Kind>,
    /// Only events of this station.
    station_id: Option<Uuid>,
}

/// Like [`super::page::Paging`], but events are numbered.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct EventPaging {
    /// The `next` of the page before. Without it the list starts with the newest event.
    before: Option<i64>,
    /// How many events the page holds.
    #[serde(default)]
    #[param(value_type = Option<i64>, required = false, minimum = 1, maximum = 200, default = 50)]
    limit: Limit,
}

#[derive(Debug, Serialize, ToSchema)]
struct EventPage {
    items: Vec<Stored>,
    /// The `before` of the next page. `null` on the last one.
    #[schema(required = true)]
    next: Option<i64>,
}

/// Lists events, the newest first.
#[utoipa::path(
    get,
    path = "/events",
    params(Filter, EventPaging),
    responses((status = OK, body = EventPage)),
)]
async fn list(
    State(app): State<Arc<App>>,
    operator: Operator,
    Query(filter): Query<Filter>,
    Query(paging): Query<EventPaging>,
) -> Result<Json<EventPage>, Problem> {
    // The audit trail holds card values and URLs.
    let audit = operator.role >= Role::Admin;
    if !audit && filter.kind == Some(Kind::OperatorAction) {
        return Err(Problem::new(StatusCode::FORBIDDEN).detail("needs the role admin"));
    }
    let rows = paging.limit.rows();
    // Only the conditions that apply, so that each combination uses the index that fits.
    let mut query = QueryBuilder::new(
        "SELECT id, kind, at, station_id, session_id, operator_id, data FROM events WHERE id < ",
    );
    query.push_bind(paging.before.unwrap_or(i64::MAX));
    if let Some(kind) = filter.kind {
        query.push(" AND kind = ").push_bind(kind.as_str());
    }
    if let Some(station) = filter.station_id {
        query.push(" AND station_id = ").push_bind(station);
    }
    if !audit {
        let hidden = Kind::OperatorAction.as_str();
        query.push(" AND kind <> ").push_bind(hidden);
    }
    query.push(" ORDER BY id DESC LIMIT ").push_bind(rows);
    let mut items: Vec<Stored> = query.build_query_as().fetch_all(&app.db).await?;
    let more = items.len() as i64 == rows;
    if more {
        items.pop();
    }
    let next = items.last().filter(|_| more).map(|event| event.id);
    Ok(Json(EventPage { items, next }))
}
