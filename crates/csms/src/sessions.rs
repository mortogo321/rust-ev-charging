//! Charging sessions, from the first message about them to the bill.
//!
//! Everything here runs in the caller's transaction, which has to hold the station (see
//! [`crate::gateway`]). Stations repeat messages they got no answer to, so every step can be
//! repeated.

use chrono::{DateTime, Utc};
use domain::tariff::Bill;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{PgConnection, types::Json};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    billing,
    events::{self, Event, Kind},
};

/// The stop reason of a session whose end was never reported.
const SUPERSEDED: &str = "Superseded";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type, ToSchema)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "connector_status", rename_all = "snake_case")]
pub enum ConnectorStatus {
    Available,
    Preparing,
    Charging,
    SuspendedEv,
    SuspendedEvse,
    Finishing,
    /// OCPP 2.0.1 has one status for everything between plugging in and unplugging.
    Occupied,
    Reserved,
    Unavailable,
    Faulted,
}

/// What a meter said at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    pub at: DateTime<Utc>,
    pub energy_wh: Option<i64>,
    pub power_w: Option<i32>,
    /// Of the phase with the highest current.
    pub current_ma: Option<i32>,
    pub soc_percent: Option<i16>,
}

impl Reading {
    /// Whether the meter said nothing that a session needs.
    pub const fn is_empty(&self) -> bool {
        self.energy_wh.is_none()
            && self.power_w.is_none()
            && self.current_ma.is_none()
            && self.soc_percent.is_none()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Session {
    pub id: Uuid,
    /// The transaction id in OCPP 1.6.
    pub number: i32,
    pub running: bool,
}

/// Finds a session by what identifies its start at the station.
pub async fn find(
    db: &mut PgConnection,
    station: Uuid,
    reference: &str,
) -> sqlx::Result<Option<Session>> {
    sqlx::query_as!(
        Session,
        r#"SELECT id, number, ended_at IS NULL AS "running!" FROM sessions
        WHERE station_id = $1 AND reference = $2"#,
        station,
        reference,
    )
    .fetch_optional(db)
    .await
}

/// Finds a session by its OCPP 1.6 transaction id.
pub async fn find_number(
    db: &mut PgConnection,
    station: Uuid,
    number: i32,
) -> sqlx::Result<Option<Session>> {
    sqlx::query_as!(
        Session,
        r#"SELECT id, number, ended_at IS NULL AS "running!" FROM sessions
        WHERE station_id = $1 AND number = $2"#,
        station,
        number,
    )
    .fetch_optional(db)
    .await
}

/// The session that runs on an EVSE.
pub async fn running(
    db: &mut PgConnection,
    station: Uuid,
    evse_id: i32,
) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar!(
        "SELECT id FROM sessions WHERE station_id = $1 AND evse_id = $2 AND ended_at IS NULL",
        station,
        evse_id,
    )
    .fetch_optional(db)
    .await
}

/// Stations do not announce their EVSEs, so each one is added when it is first mentioned. Until the
/// station confirms a limit it counts as drawing all it can. Returns whether it is new.
pub async fn add_evse(db: &mut PgConnection, station: Uuid, evse_id: i32) -> sqlx::Result<bool> {
    let added = sqlx::query!(
        "INSERT INTO evses (station_id, evse_id, granted_ma)
        SELECT id, $2, max_current_ma FROM stations WHERE id = $1
        ON CONFLICT DO NOTHING",
        station,
        evse_id,
    )
    .execute(db)
    .await?;
    Ok(added.rows_affected() > 0)
}

/// Remembers the driver of a transaction that has no EVSE yet, until [`start`] asks for it.
pub async fn expect(
    db: &mut PgConnection,
    station: Uuid,
    reference: &str,
    token: Option<Uuid>,
) -> sqlx::Result<()> {
    sqlx::query!(
        "INSERT INTO pending_transactions AS p (station_id, reference, token_id)
        VALUES ($1, $2, $3)
        ON CONFLICT (station_id, reference) DO UPDATE
        SET token_id = COALESCE(p.token_id, excluded.token_id)",
        station,
        reference,
        token,
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Forgets a transaction that ended before it had an EVSE. Returns whether there was one.
pub async fn abandon(db: &mut PgConnection, station: Uuid, reference: &str) -> sqlx::Result<bool> {
    let abandoned = sqlx::query!(
        "DELETE FROM pending_transactions WHERE station_id = $1 AND reference = $2",
        station,
        reference,
    )
    .execute(db)
    .await?;
    Ok(abandoned.rows_affected() > 0)
}

#[derive(Debug, Clone, Copy)]
pub struct Start<'a> {
    pub station: Uuid,
    pub evse_id: i32,
    pub connector_id: Option<i32>,
    /// What identifies this start at the station, see the `sessions` table.
    pub reference: &'a str,
    pub token: Option<Uuid>,
    pub at: DateTime<Utc>,
    pub meter_wh: Option<i64>,
}

pub async fn start(db: &mut PgConnection, start: &Start<'_>) -> sqlx::Result<Session> {
    if let Some(known) = find(&mut *db, start.station, start.reference).await? {
        return Ok(known);
    }
    add_evse(&mut *db, start.station, start.evse_id).await?;

    // An EVSE charges one vehicle at a time. If a session still runs, its end got lost.
    let stale = sqlx::query!(
        r#"SELECT id, COALESCE(metered_at, started_at) AS "at!" FROM sessions
        WHERE station_id = $1 AND evse_id = $2 AND ended_at IS NULL"#,
        start.station,
        start.evse_id,
    )
    .fetch_optional(&mut *db)
    .await?;
    if let Some(stale) = stale {
        let lost = End {
            session: stale.id,
            at: stale.at,
            meter_wh: None,
            reason: Some(SUPERSEDED),
            readings: &[],
        };
        end(&mut *db, &lost).await?;
    }

    let expected = sqlx::query_scalar!(
        "DELETE FROM pending_transactions WHERE station_id = $1 AND reference = $2
        RETURNING token_id",
        start.station,
        start.reference,
    )
    .fetch_optional(&mut *db)
    .await?
    .flatten();
    let session = sqlx::query!(
        "INSERT INTO sessions (station_id, evse_id, connector_id, reference, token_id, tariff_id,
            started_at, meter_start_wh, meter_wh)
        SELECT s.id, $2, $3, $4, $5, sites.tariff_id, $6, $7, $7
        FROM stations s JOIN sites ON sites.id = s.site_id
        WHERE s.id = $1
        RETURNING id, number",
        start.station,
        start.evse_id,
        start.connector_id,
        start.reference,
        start.token.or(expected),
        start.at,
        start.meter_wh,
    )
    .fetch_one(&mut *db)
    .await?;
    // Also takes the lock that keeps the balancer from planning with half of this change. A limit
    // refused while the EVSE was idle says nothing about the limits of this session.
    sqlx::query!(
        "UPDATE evses SET limit_retry_at = NULL WHERE station_id = $1 AND evse_id = $2",
        start.station,
        start.evse_id,
    )
    .execute(&mut *db)
    .await?;
    let event = Event {
        kind: Kind::SessionStarted,
        station: Some(start.station),
        session: Some(session.id),
        operator: None,
        data: json!({ "evse_id": start.evse_id, "started_at": start.at }),
    };
    events::record(db, event).await?;
    Ok(Session {
        id: session.id,
        number: session.number,
        running: true,
    })
}

/// Names the driver of a session that started without one.
pub async fn identify(db: &mut PgConnection, session: Uuid, token: Uuid) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE sessions SET token_id = $2 WHERE id = $1 AND token_id IS NULL",
        session,
        token,
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Whether the vehicle, rather than the station, is the reason that no energy flows. Parking fees
/// apply to that time only.
pub async fn set_idle(
    db: &mut PgConnection,
    session: Uuid,
    idle: bool,
    at: DateTime<Utc>,
) -> sqlx::Result<()> {
    if idle {
        sqlx::query!(
            "INSERT INTO session_idle (session_id, from_at)
            SELECT id, GREATEST(started_at, $2) FROM sessions
            WHERE id = $1 AND ended_at IS NULL AND NOT EXISTS (
                SELECT FROM session_idle WHERE session_id = $1 AND to_at IS NULL
            )
            ON CONFLICT DO NOTHING",
            session,
            at,
        )
        .execute(db)
        .await?;
    } else {
        sqlx::query!(
            "UPDATE session_idle SET to_at = GREATEST(from_at, $2)
            WHERE session_id = $1 AND to_at IS NULL",
            session,
            at,
        )
        .execute(db)
        .await?;
    }
    Ok(())
}

/// Whether the meter has moved since the session started.
pub async fn has_charged(db: &mut PgConnection, session: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar!(
        r#"SELECT COALESCE(meter_wh > meter_start_wh, false) AS "charged!" FROM sessions
        WHERE id = $1"#,
        session,
    )
    .fetch_one(db)
    .await
}

/// Stores meter values. `sessions` names the session of each reading.
///
/// An energy register only goes up, so of several values the highest one counts, as in the bill.
pub async fn store_readings(
    db: &mut PgConnection,
    sessions: &[Uuid],
    readings: &[Reading],
) -> sqlx::Result<()> {
    debug_assert_eq!(sessions.len(), readings.len());
    if readings.is_empty() {
        return Ok(());
    }
    let at: Vec<_> = readings.iter().map(|reading| reading.at).collect();
    let energy: Vec<_> = readings.iter().map(|reading| reading.energy_wh).collect();
    let power: Vec<_> = readings.iter().map(|reading| reading.power_w).collect();
    let current: Vec<_> = readings.iter().map(|reading| reading.current_ma).collect();
    let soc: Vec<_> = readings.iter().map(|reading| reading.soc_percent).collect();
    sqlx::query!(
        "WITH readings AS (
            SELECT * FROM unnest($1::uuid[], $2::timestamptz[], $3::bigint[], $4::integer[],
                $5::integer[], $6::smallint[])
            AS r (session_id, sampled_at, energy_wh, power_w, current_ma, soc_percent)
        ), stored AS (
            INSERT INTO meter_values AS m
                (session_id, sampled_at, energy_wh, power_w, current_ma, soc_percent)
            SELECT session_id, sampled_at, max(energy_wh), max(power_w), max(current_ma),
                max(soc_percent)
            FROM readings GROUP BY session_id, sampled_at
            ON CONFLICT (session_id, sampled_at) DO UPDATE SET
                energy_wh = GREATEST(m.energy_wh, excluded.energy_wh),
                power_w = GREATEST(m.power_w, excluded.power_w),
                current_ma = GREATEST(m.current_ma, excluded.current_ma),
                soc_percent = GREATEST(m.soc_percent, excluded.soc_percent)
        ), news AS (
            SELECT session_id, max(sampled_at) AS at, max(energy_wh) AS energy_wh,
                (array_agg(energy_wh ORDER BY sampled_at)
                    FILTER (WHERE energy_wh IS NOT NULL))[1] AS first_wh,
                (array_agg(power_w ORDER BY sampled_at DESC)
                    FILTER (WHERE power_w IS NOT NULL))[1] AS power_w,
                (array_agg(soc_percent ORDER BY sampled_at DESC)
                    FILTER (WHERE soc_percent IS NOT NULL))[1] AS soc_percent
            FROM readings GROUP BY session_id
        )
        UPDATE sessions s SET
            meter_start_wh = COALESCE(s.meter_start_wh, news.first_wh),
            meter_wh = GREATEST(s.meter_wh, news.energy_wh),
            power_w = CASE WHEN s.ended_at IS NULL THEN COALESCE(news.power_w, s.power_w) END,
            soc_percent = COALESCE(news.soc_percent, s.soc_percent),
            metered_at = GREATEST(s.metered_at, news.at)
        FROM news WHERE s.id = news.session_id",
        sessions,
        &at,
        &energy as &[Option<i64>],
        &power as &[Option<i32>],
        &current as &[Option<i32>],
        &soc as &[Option<i16>],
    )
    .execute(db)
    .await?;
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub struct End<'a> {
    pub session: Uuid,
    pub at: DateTime<Utc>,
    /// The energy register at the end, if the station reports it apart from the readings.
    pub meter_wh: Option<i64>,
    pub reason: Option<&'a str>,
    /// Readings that came with the end.
    pub readings: &'a [Reading],
}

/// Ends a session and prices it.
///
/// Ending it again changes nothing, unless the first end was only assumed because the EVSE had
/// started another session. Then this is the real one.
pub async fn end(db: &mut PgConnection, end: &End<'_>) -> sqlx::Result<Option<Bill>> {
    let session = sqlx::query!(
        r#"SELECT station_id, evse_id, started_at, ended_at, stop_reason, bill AS "bill: Json<Bill>"
        FROM sessions WHERE id = $1 FOR UPDATE"#,
        end.session,
    )
    .fetch_one(&mut *db)
    .await?;
    let corrected = session.ended_at.is_some();
    if corrected && session.stop_reason.as_deref() != Some(SUPERSEDED) {
        return Ok(session.bill.map(|Json(bill)| bill));
    }

    let ended_at = end.at.max(session.started_at);
    let mut readings = end.readings.to_vec();
    readings.extend(end.meter_wh.map(|energy| Reading {
        at: ended_at,
        energy_wh: Some(energy),
        power_w: None,
        current_ma: None,
        soc_percent: None,
    }));
    store_readings(&mut *db, &vec![end.session; readings.len()], &readings).await?;
    let meter_wh = sqlx::query_scalar!(
        "UPDATE sessions SET ended_at = $2, stop_reason = $3, power_w = NULL WHERE id = $1
        RETURNING meter_wh",
        end.session,
        ended_at,
        end.reason,
    )
    .fetch_one(&mut *db)
    .await?;
    set_idle(&mut *db, end.session, false, ended_at).await?;
    if !corrected {
        // The limit of the session is gone with it. What is left is the default limit, if the
        // station ever confirmed one.
        sqlx::query!(
            "UPDATE evses e SET limit_command_id = NULL, limit_retry_at = NULL,
                granted_ma = CASE WHEN e.default_confirmed THEN $3 ELSE s.max_current_ma END
            FROM stations s
            WHERE s.id = e.station_id AND e.station_id = $1 AND e.evse_id = $2",
            session.station_id,
            session.evse_id,
            crate::balancer::IDLE_LIMIT_MA,
        )
        .execute(&mut *db)
        .await?;
    }

    let bill = billing::price(&mut *db, end.session, ended_at).await?;
    sqlx::query!(
        "UPDATE sessions SET bill = $2 WHERE id = $1",
        end.session,
        bill.as_ref().map(|bill| json!(bill)),
    )
    .execute(&mut *db)
    .await?;
    let event = Event {
        kind: Kind::SessionEnded,
        station: Some(session.station_id),
        session: Some(end.session),
        operator: None,
        data: json!({
            "evse_id": session.evse_id,
            "ended_at": ended_at,
            "stop_reason": end.reason,
            "meter_wh": meter_wh,
            "bill": bill,
            "corrected": corrected,
        }),
    };
    events::record(db, event).await?;
    Ok(bill)
}
