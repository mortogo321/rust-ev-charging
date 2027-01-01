//! The record of what happened: activity feed, audit trail and source of webhooks.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, utoipa::ToSchema)]
#[schema(as = EventKind)]
pub enum Kind {
    #[serde(rename = "station.connected")]
    StationConnected,
    #[serde(rename = "station.disconnected")]
    StationDisconnected,
    #[serde(rename = "station.booted")]
    StationBooted,
    #[serde(rename = "station.faulted")]
    StationFaulted,
    /// A monitored value crossed a threshold. Unlike a fault, it need not stop anybody from charging.
    #[serde(rename = "station.alert")]
    StationAlert,
    #[serde(rename = "station.security")]
    StationSecurity,
    #[serde(rename = "session.started")]
    SessionStarted,
    #[serde(rename = "session.ended")]
    SessionEnded,
    /// A station reported the end of a transaction that is not known here.
    #[serde(rename = "session.unmatched")]
    SessionUnmatched,
    #[serde(rename = "command.finished")]
    CommandFinished,
    /// An operator changed something; the data says what.
    #[serde(rename = "operator.action")]
    OperatorAction,
}

impl Kind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StationConnected => "station.connected",
            Self::StationDisconnected => "station.disconnected",
            Self::StationBooted => "station.booted",
            Self::StationFaulted => "station.faulted",
            Self::StationAlert => "station.alert",
            Self::StationSecurity => "station.security",
            Self::SessionStarted => "session.started",
            Self::SessionEnded => "session.ended",
            Self::SessionUnmatched => "session.unmatched",
            Self::CommandFinished => "command.finished",
            Self::OperatorAction => "operator.action",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Event {
    pub kind: Kind,
    pub station: Option<Uuid>,
    pub session: Option<Uuid>,
    pub operator: Option<Uuid>,
    pub data: Value,
}

/// An event as it is kept, and as the API and webhooks show it.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, utoipa::ToSchema)]
#[schema(as = Event)]
pub struct Stored {
    pub id: i64,
    #[schema(value_type = Kind)]
    pub kind: String,
    pub at: DateTime<Utc>,
    #[schema(required = true)]
    pub station_id: Option<Uuid>,
    #[schema(required = true)]
    pub session_id: Option<Uuid>,
    #[schema(required = true)]
    pub operator_id: Option<Uuid>,
    pub data: Value,
}

/// Records an event and queues it for every webhook that wants it, in the caller's transaction.
pub async fn record(db: &mut PgConnection, event: Event) -> sqlx::Result<()> {
    // The lock waits for a webhook that is being deleted, and then leaves it out.
    sqlx::query!(
        "WITH event AS (
            INSERT INTO events (kind, station_id, session_id, operator_id, data)
            VALUES ($1, $2, $3, $4, $5)
            RETURNING id
        )
        INSERT INTO webhook_deliveries (webhook_id, event_id)
        SELECT w.id, event.id FROM event CROSS JOIN webhooks w
        WHERE w.enabled AND $1 = ANY (w.event_kinds)
        FOR KEY SHARE OF w",
        event.kind.as_str(),
        event.station,
        event.session,
        event.operator,
        event.data,
    )
    .execute(db)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_are_stored_as_the_api_spells_them() {
        for kind in [
            Kind::StationConnected,
            Kind::StationDisconnected,
            Kind::StationBooted,
            Kind::StationFaulted,
            Kind::StationAlert,
            Kind::StationSecurity,
            Kind::SessionStarted,
            Kind::SessionEnded,
            Kind::SessionUnmatched,
            Kind::CommandFinished,
            Kind::OperatorAction,
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), kind.as_str());
        }
    }
}
