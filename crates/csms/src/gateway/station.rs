//! What both OCPP versions have in common: how reports are stored and how answers are read.

use chrono::{DateTime, TimeDelta, Utc};
use ocpp::{Action, Call, CallError, ErrorCode, Timestamp, decode_result, encode_result};
use serde::Serialize;
use serde_json::{Value, json, value::RawValue};
use sqlx::PgExecutor;
use uuid::Uuid;

use super::{Error, presence::Presence};
use crate::{
    commands::{Limit, Outcome},
    events::{self, Event, Kind},
    live::Change,
    sessions::{self, ConnectorStatus},
};

/// Every EVSE a station mentions is stored, so a confused station could fill the database.
const MAX_EVSE_ID: i32 = 100;
/// Stations without a battery-backed clock start in the past, often in 1970.
const MAX_AGE: TimeDelta = TimeDelta::days(30);
/// OCPP sets no limit for values that it does not know.
const MAX_LABEL_CHARS: usize = 50;

/// Decodes a request, has it handled and encodes the answer.
pub(super) async fn reply<A, F>(
    call: &Call,
    handler: impl FnOnce(A::Request) -> F,
) -> Result<String, Error>
where
    A: Action,
    F: Future<Output = Result<A::Response, Error>>,
{
    let response = handler(call.decode::<A>()?).await?;
    Ok(encode_result::<A>(&call.id, &response))
}

/// Reads the answer to a command.
pub(super) fn outcome<A: Action>(
    payload: &RawValue,
    agreed: impl FnOnce(&A::Response) -> bool,
) -> Outcome {
    match decode_result::<A>(payload) {
        Ok(response) if agreed(&response) => Outcome::Accepted(json!(response)),
        Ok(response) => Outcome::Rejected(json!(response)),
        Err(_) => Outcome::UNREADABLE,
    }
}

pub(super) fn evse_id(id: u32) -> Result<i32, CallError> {
    i32::try_from(id)
        .ok()
        .filter(|id| (1..=MAX_EVSE_ID).contains(id))
        .ok_or_else(|| {
            CallError::new(
                ErrorCode::PropertyConstraintViolation,
                format_args!("EVSE ids go from 1 to {MAX_EVSE_ID}"),
            )
        })
}

/// When something happened, according to a clock that may be wrong.
pub(super) fn plausible(at: Timestamp) -> DateTime<Utc> {
    let (at, now) = (at.to_utc(), Utc::now());
    if at < now - MAX_AGE { now } else { at.min(now) }
}

/// The text of a value from a list, as the station spelled it.
pub(super) fn label(value: &impl Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(text)) => text.chars().take(MAX_LABEL_CHARS).collect(),
        _ => String::new(),
    }
}

/// A limit has one decimal at most, which [`domain::load::STEP_MA`] ensures.
pub(super) fn amperes(limit: &Limit) -> f64 {
    f64::from(limit.limit_ma) / 1_000.0
}

/// The id of the charging profile that holds a limit. A new profile replaces the one with the same
/// id, so an EVSE has one for its default and one for the running session.
pub(super) fn profile_id(limit: &Limit) -> i32 {
    limit.evse_id * 2 + i32::from(limit.transaction.is_some())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TokenStatus {
    Accepted,
    Blocked,
    Expired,
    Unknown,
}

/// What is known about a card or an app token.
#[derive(Debug, Clone, Copy)]
pub(super) struct Token {
    pub id: Option<Uuid>,
    pub status: TokenStatus,
    pub expires_at: Option<DateTime<Utc>>,
}

pub(super) async fn token(db: impl PgExecutor<'_>, value: &str) -> sqlx::Result<Token> {
    let row = sqlx::query!(
        "SELECT id, enabled, expires_at FROM tokens WHERE value = upper($1)",
        value,
    )
    .fetch_optional(db)
    .await?;
    Ok(match row {
        None => Token {
            id: None,
            status: TokenStatus::Unknown,
            expires_at: None,
        },
        Some(row) => Token {
            id: Some(row.id),
            status: if !row.enabled {
                TokenStatus::Blocked
            } else if row.expires_at.is_some_and(|at| at <= Utc::now()) {
                TokenStatus::Expired
            } else {
                TokenStatus::Accepted
            },
            expires_at: row.expires_at,
        },
    })
}

pub(super) struct Hardware<'a> {
    pub vendor: &'a str,
    pub model: &'a str,
    pub serial_number: Option<&'a str>,
    pub firmware_version: Option<&'a str>,
}

/// A station that starts may have forgotten its limits, so the balancer has to set them again.
pub(super) async fn boot(presence: &Presence, hardware: &Hardware<'_>) -> Result<(), Error> {
    let mut tx = presence.app.db.begin().await?;
    // Checks the epoch like `Presence::begin`, but takes the lock for the update right away.
    let updated = sqlx::query!(
        "UPDATE stations SET vendor = $3, model = $4, serial_number = $5, firmware_version = $6,
            booted_at = now()
        WHERE id = $1 AND epoch = $2",
        presence.station,
        presence.epoch,
        hardware.vendor,
        hardware.model,
        hardware.serial_number,
        hardware.firmware_version,
    )
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        return Err(Error::Fenced);
    }
    // In the order in which the balancer locks them.
    sqlx::query!(
        "SELECT FROM evses WHERE station_id = $1 ORDER BY evse_id FOR UPDATE",
        presence.station,
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query!(
        "UPDATE evses e SET granted_ma = s.max_current_ma, default_confirmed = false,
            limit_command_id = NULL, limit_retry_at = NULL
        FROM stations s WHERE s.id = e.station_id AND e.station_id = $1",
        presence.station,
    )
    .execute(&mut *tx)
    .await?;
    let event = Event {
        kind: Kind::StationBooted,
        station: Some(presence.station),
        session: None,
        operator: None,
        data: json!({
            "vendor": hardware.vendor,
            "model": hardware.model,
            "firmware_version": hardware.firmware_version,
        }),
    };
    events::record(&mut tx, event).await?;
    tx.commit().await?;

    presence.app.live.changed(Change::Station(presence.station));
    presence.app.balancer.request(presence.site);
    Ok(())
}

pub(super) struct Status {
    pub evse_id: i32,
    pub connector_id: i32,
    pub status: ConnectorStatus,
    pub error: Option<String>,
    pub at: DateTime<Utc>,
}

pub(super) async fn status(presence: &Presence, report: &Status) -> Result<(), Error> {
    let mut tx = presence.begin().await?;
    let added = sessions::add_evse(&mut tx, presence.station, report.evse_id).await?;
    let before = sqlx::query_scalar!(
        r#"INSERT INTO connectors AS c
            (station_id, evse_id, connector_id, status, error, changed_at)
        VALUES ($1, $2, $3, $4, $5, $6)
        ON CONFLICT (station_id, evse_id, connector_id) DO UPDATE
        SET status = excluded.status, error = excluded.error,
            changed_at = CASE WHEN c.status = excluded.status
                THEN c.changed_at ELSE excluded.changed_at END
        RETURNING old.status AS "before?: ConnectorStatus""#,
        presence.station,
        report.evse_id,
        report.connector_id,
        report.status as ConnectorStatus,
        report.error,
        report.at,
    )
    .fetch_one(&mut *tx)
    .await?;
    if report.status == ConnectorStatus::Faulted && before != Some(ConnectorStatus::Faulted) {
        let event = Event {
            kind: Kind::StationFaulted,
            station: Some(presence.station),
            session: None,
            operator: None,
            data: json!({
                "evse_id": report.evse_id,
                "connector_id": report.connector_id,
                "error": report.error,
            }),
        };
        events::record(&mut tx, event).await?;
    }
    let idle = match report.status {
        ConnectorStatus::SuspendedEv | ConnectorStatus::Finishing => Some(true),
        // OCPP 2.0.1 tells it with the transaction.
        ConnectorStatus::Occupied => None,
        _ => Some(false),
    };
    if let Some(idle) = idle
        && let Some(session) = sessions::running(&mut tx, presence.station, report.evse_id).await?
    {
        sessions::set_idle(&mut tx, session, idle, report.at).await?;
    }
    tx.commit().await?;

    presence.app.live.changed(Change::Station(presence.station));
    if added {
        presence.app.balancer.request(presence.site);
    }
    Ok(())
}

/// Records something that leaves no other trace.
pub(super) async fn record(presence: &Presence, kind: Kind, data: Value) -> Result<(), Error> {
    let mut tx = presence.begin().await?;
    let event = Event {
        kind,
        station: Some(presence.station),
        session: None,
        operator: None,
        data,
    };
    events::record(&mut tx, event).await?;
    tx.commit().await?;
    presence.app.live.changed(Change::Station(presence.station));
    Ok(())
}

/// Call it once the start or the end of a session is committed.
pub(super) fn session_changed(presence: &Presence, session: Uuid) {
    let app = &presence.app;
    app.live.changed(Change::Station(presence.station));
    app.live.changed(Change::Session(session));
    app.balancer.request(presence.site);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timestamp(at: DateTime<Utc>) -> Timestamp {
        at.into()
    }

    #[test]
    fn a_clock_that_cannot_be_right_is_ignored() {
        let now = Utc::now();
        let yesterday = now - TimeDelta::days(1);
        assert_eq!(plausible(timestamp(yesterday)), yesterday);
        for wrong in [
            DateTime::UNIX_EPOCH,
            now + TimeDelta::hours(1),
            DateTime::<Utc>::MAX_UTC,
        ] {
            let corrected = plausible(timestamp(wrong));
            assert!(corrected >= now && corrected <= Utc::now(), "{wrong}");
        }
    }

    #[test]
    fn labels_keep_the_spelling_and_lose_the_excess() {
        use ocpp::{Open, v16::Reason};

        assert_eq!(
            label(&Open::Known(Reason::EvDisconnected)),
            "EVDisconnected"
        );
        let unknown = Open::<Reason>::Unknown("é".repeat(1_000));
        assert_eq!(label(&unknown), "é".repeat(MAX_LABEL_CHARS));
    }

    #[test]
    fn only_a_limited_number_of_evses_is_accepted() {
        assert_eq!(evse_id(1).unwrap(), 1);
        assert_eq!(evse_id(100).unwrap(), 100);
        for id in [0, 101, u32::MAX] {
            assert!(evse_id(id).is_err(), "{id}");
        }
    }
}
