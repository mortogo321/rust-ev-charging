//! The charging stations: who may connect, and what they last reported.

use std::{collections::HashMap, sync::Arc};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use utoipa::ToSchema;
use utoipa_axum::routes;
use uuid::Uuid;

use super::{
    Problem,
    access::{Operator, Role, Routes},
    input::Input,
    page::{Page, Paging},
    sites::feeds_its_stations,
};
use crate::{
    App, balancer,
    events::{self, Event},
    gateway::{self, Key, hash_key, is_identity},
    live::Change,
    sessions::ConnectorStatus,
};

/// From the least that charges a vehicle to the most that an AC station delivers.
const MAX_CURRENT_RANGE_MA: std::ops::RangeInclusive<i32> = 6_000..=80_000;

pub fn routes() -> Routes {
    Routes::new("stations")
        .allow(Role::Viewer, routes!(list))
        .allow(Role::Operator, routes!(create))
        .allow(Role::Viewer, routes!(show))
        .allow(Role::Operator, routes!(edit))
        .allow(Role::Operator, routes!(new_key))
}

/// The name under which a station connects.
#[derive(Debug, Deserialize, sqlx::Type, ToSchema)]
#[serde(try_from = "String")]
#[sqlx(transparent)]
#[schema(min_length = 1, max_length = 48, pattern = "^[A-Za-z0-9*_=:+|@.-]+$")]
struct Identity(String);

impl TryFrom<String> for Identity {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        if is_identity(&text) {
            Ok(Self(text))
        } else {
            Err("an identity has 1 to 48 letters, digits or characters of *-_=:+|@.")
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
struct Station {
    id: Uuid,
    site_id: Uuid,
    identity: String,
    /// The station may not use its key.
    requires_certificate: bool,
    enabled: bool,
    max_current_ma: i32,
    #[schema(required = true)]
    vendor: Option<String>,
    #[schema(required = true)]
    model: Option<String>,
    #[schema(required = true)]
    serial_number: Option<String>,
    #[schema(required = true)]
    firmware_version: Option<String>,
    #[schema(required = true)]
    ocpp_version: Option<String>,
    #[schema(required = true)]
    booted_at: Option<DateTime<Utc>>,
    #[schema(required = true)]
    connected_at: Option<DateTime<Utc>>,
    #[schema(required = true)]
    disconnected_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    connected: bool,
}

#[derive(Debug, Serialize, ToSchema)]
struct StationDetail {
    #[serde(flatten)]
    station: Station,
    evses: Vec<StationEvse>,
}

#[derive(Debug, Serialize, ToSchema)]
struct StationEvse {
    evse_id: i32,
    /// The most the EVSE may be drawing now.
    granted_ma: i32,
    /// The running session.
    #[schema(required = true)]
    session_id: Option<Uuid>,
    connectors: Vec<StationConnector>,
}

#[derive(Debug, Serialize, ToSchema)]
struct StationConnector {
    connector_id: i32,
    status: ConnectorStatus,
    #[schema(required = true)]
    error: Option<String>,
    changed_at: DateTime<Utc>,
}

/// A station with its new key, which cannot be read again.
#[derive(Serialize, ToSchema)]
struct StationKey {
    station: Station,
    /// The password of the station, as 40 hexadecimal characters.
    key: String,
}

async fn find(db: &mut PgConnection, id: Uuid) -> sqlx::Result<Station> {
    sqlx::query_as!(
        Station,
        r#"SELECT id, site_id, identity, requires_certificate, enabled, max_current_ma, vendor,
            model, serial_number, firmware_version, ocpp_version, booted_at, connected_at,
            disconnected_at, created_at, node_id IS NOT NULL AS "connected!"
        FROM stations WHERE id = $1"#,
        id,
    )
    .fetch_one(db)
    .await
}

/// Adds to each station its EVSEs and their connectors.
async fn with_evses(db: &PgPool, stations: Vec<Station>) -> sqlx::Result<Vec<StationDetail>> {
    let ids: Vec<Uuid> = stations.iter().map(|station| station.id).collect();
    let mut connectors: HashMap<_, Vec<_>> = HashMap::new();
    let rows = sqlx::query!(
        r#"SELECT station_id, evse_id, connector_id, status AS "status: ConnectorStatus", error,
            changed_at
        FROM connectors WHERE station_id = ANY($1)
        ORDER BY station_id, evse_id, connector_id"#,
        &ids,
    )
    .fetch_all(db)
    .await?;
    for row in rows {
        connectors
            .entry((row.station_id, row.evse_id))
            .or_default()
            .push(StationConnector {
                connector_id: row.connector_id,
                status: row.status,
                error: row.error,
                changed_at: row.changed_at,
            });
    }
    let mut evses: HashMap<_, Vec<_>> = HashMap::new();
    let rows = sqlx::query!(
        r#"SELECT e.station_id, e.evse_id, e.granted_ma, se.id AS "session_id?"
        FROM evses e
        LEFT JOIN sessions se
            ON se.station_id = e.station_id AND se.evse_id = e.evse_id AND se.ended_at IS NULL
        WHERE e.station_id = ANY($1)
        ORDER BY e.station_id, e.evse_id"#,
        &ids,
    )
    .fetch_all(db)
    .await?;
    for row in rows {
        evses.entry(row.station_id).or_default().push(StationEvse {
            evse_id: row.evse_id,
            granted_ma: row.granted_ma,
            session_id: row.session_id,
            connectors: connectors
                .remove(&(row.station_id, row.evse_id))
                .unwrap_or_default(),
        });
    }
    Ok(stations
        .into_iter()
        .map(|station| StationDetail {
            evses: evses.remove(&station.id).unwrap_or_default(),
            station,
        })
        .collect())
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct Filter {
    /// Only the stations of this site.
    site_id: Option<Uuid>,
    /// Only the station with this identity.
    identity: Option<String>,
}

/// Lists stations, the newest first.
#[utoipa::path(
    get,
    path = "/stations",
    params(Filter, Paging),
    responses((status = OK, body = Page<StationDetail>)),
)]
async fn list(
    State(app): State<Arc<App>>,
    Query(filter): Query<Filter>,
    Query(paging): Query<Paging>,
) -> Result<Json<Page<StationDetail>>, Problem> {
    let stations = sqlx::query_as!(
        Station,
        r#"SELECT id, site_id, identity, requires_certificate, enabled, max_current_ma, vendor,
            model, serial_number, firmware_version, ocpp_version, booted_at, connected_at,
            disconnected_at, created_at, node_id IS NOT NULL AS "connected!"
        FROM stations
        WHERE id < $1 AND ($3::uuid IS NULL OR site_id = $3)
            AND ($4::text IS NULL OR identity = $4)
        ORDER BY id DESC LIMIT $2"#,
        paging.before,
        paging.rows(),
        filter.site_id,
        filter.identity,
    )
    .fetch_all(&app.db)
    .await?;
    let stations = with_evses(&app.db, stations).await?;
    Ok(Json(Page::new(stations, &paging, |detail| {
        detail.station.id
    })))
}

/// Shows a station with its EVSEs.
#[utoipa::path(
    get,
    path = "/stations/{id}",
    responses((status = OK, body = StationDetail)),
)]
async fn show(
    State(app): State<Arc<App>>,
    Path(id): Path<Uuid>,
) -> Result<Json<StationDetail>, Problem> {
    let station = find(&mut *app.db.acquire().await?, id).await?;
    let mut stations = with_evses(&app.db, vec![station]).await?;
    let station = stations.pop().ok_or(sqlx::Error::RowNotFound)?;
    Ok(Json(station))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct NewStation {
    site_id: Uuid,
    identity: Identity,
    max_current_ma: i32,
    #[serde(default)]
    requires_certificate: bool,
}

fn check_max_current(max_current_ma: i32) -> Result<(), Problem> {
    if MAX_CURRENT_RANGE_MA.contains(&max_current_ma) {
        Ok(())
    } else {
        Err(Problem::invalid(
            "max_current_ma",
            "must be between 6000 and 80000",
        ))
    }
}

/// Adds a station and returns its key, this once.
#[utoipa::path(
    post,
    path = "/stations",
    request_body = NewStation,
    responses((status = CREATED, body = StationKey)),
)]
async fn create(
    State(app): State<Arc<App>>,
    operator: Operator,
    Input(new): Input<NewStation>,
) -> Result<(StatusCode, Json<StationKey>), Problem> {
    check_max_current(new.max_current_ma)?;
    let key: Key = rand::random();
    let mut tx = app.db.begin().await?;
    // Locked, so that two new stations cannot both take the last place.
    let grid_limit_ma = sqlx::query_scalar!(
        "SELECT grid_limit_ma FROM sites WHERE id = $1 FOR NO KEY UPDATE",
        new.site_id,
    )
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Problem::invalid("site_id", "does not exist"))?;
    let id = sqlx::query_scalar!(
        "INSERT INTO stations (site_id, identity, key_hash, max_current_ma, requires_certificate)
        VALUES ($1, $2, $3, $4, $5) RETURNING id",
        new.site_id,
        new.identity as Identity,
        &hash_key(&key),
        new.max_current_ma,
        new.requires_certificate,
    )
    .fetch_one(&mut *tx)
    .await?;
    if !feeds_its_stations(&mut tx, new.site_id, grid_limit_ma).await? {
        return Err(Problem::invalid(
            "site_id",
            "the grid limit of the site has no room for another station",
        ));
    }
    let station = find(&mut tx, id).await?;
    record(&mut tx, &operator, "station.created", &station).await?;
    tx.commit().await?;
    app.live.changed(Change::Station(id));
    let key = hex::encode(key);
    Ok((StatusCode::CREATED, Json(StationKey { station, key })))
}

async fn record(
    db: &mut PgConnection,
    operator: &Operator,
    action: &str,
    station: &Station,
) -> sqlx::Result<()> {
    let event = Event {
        station: Some(station.id),
        ..operator.action(action, station)
    };
    events::record(db, event).await
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct StationEdit {
    enabled: bool,
    requires_certificate: bool,
    max_current_ma: i32,
}

/// Changes a station.
///
/// Disabling it, or requiring a certificate from now on, ends its connection.
#[utoipa::path(
    put,
    path = "/stations/{id}",
    request_body = StationEdit,
    responses((status = OK, body = Station)),
)]
async fn edit(
    State(app): State<Arc<App>>,
    operator: Operator,
    Path(id): Path<Uuid>,
    Input(edit): Input<StationEdit>,
) -> Result<Json<Station>, Problem> {
    check_max_current(edit.max_current_ma)?;
    let mut tx = app.db.begin().await?;
    let before = sqlx::query!(
        "SELECT requires_certificate, max_current_ma FROM stations WHERE id = $1
        FOR NO KEY UPDATE",
        id,
    )
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query!(
        "UPDATE stations SET enabled = $2, requires_certificate = $3, max_current_ma = $4
        WHERE id = $1",
        id,
        edit.enabled,
        edit.requires_certificate,
        edit.max_current_ma,
    )
    .execute(&mut *tx)
    .await?;
    // Before the EVSEs: it locks commands, which come first in the lock order.
    if !edit.enabled || edit.requires_certificate && !before.requires_certificate {
        gateway::end_connection(&mut tx, id).await?;
    }
    if edit.max_current_ma != before.max_current_ma {
        balancer::lock_evses(&mut tx, id).await?;
        // Without a confirmed default limit an EVSE may already draw the new maximum.
        sqlx::query!(
            "UPDATE evses SET granted_ma = GREATEST(granted_ma, $2)
            WHERE station_id = $1 AND NOT default_confirmed",
            id,
            edit.max_current_ma,
        )
        .execute(&mut *tx)
        .await?;
    }
    let station = find(&mut tx, id).await?;
    record(&mut tx, &operator, "station.changed", &station).await?;
    tx.commit().await?;
    app.live.changed(Change::Station(id));
    app.balancer.request(station.site_id);
    Ok(Json(station))
}

/// Gives a station a new key, returned this once. The old one stops working and the connection ends.
#[utoipa::path(
    post,
    path = "/stations/{id}/key",
    responses((status = OK, body = StationKey)),
)]
async fn new_key(
    State(app): State<Arc<App>>,
    operator: Operator,
    Path(id): Path<Uuid>,
) -> Result<Json<StationKey>, Problem> {
    let key: Key = rand::random();
    let mut tx = app.db.begin().await?;
    // An unknown station fails below, where it is read.
    sqlx::query!(
        "UPDATE stations SET key_hash = $2 WHERE id = $1",
        id,
        &hash_key(&key),
    )
    .execute(&mut *tx)
    .await?;
    gateway::end_connection(&mut tx, id).await?;
    let station = find(&mut tx, id).await?;
    record(&mut tx, &operator, "station.key_changed", &station).await?;
    tx.commit().await?;
    app.live.changed(Change::Station(id));
    app.balancer.request(station.site_id);
    let key = hex::encode(key);
    Ok(Json(StationKey { station, key }))
}
