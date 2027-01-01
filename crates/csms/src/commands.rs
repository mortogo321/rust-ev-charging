//! Commands to stations. They wait in the database, so that any node can queue one for any station.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgConnection;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    App, balancer,
    events::{self, Event, Kind},
    live::{COMMANDS_CHANNEL, Change},
};

/// How long a command waits for its station. Nobody wants a charge to start minutes late.
const LIFETIME_SECONDS: f64 = 60.0;
const EXPIRY_BATCH: i64 = 100;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    StartSession {
        evse_id: i32,
        token: String,
    },
    StopSession {
        transaction: Transaction,
    },
    Reset {
        /// Interrupts running sessions instead of waiting for them.
        force: bool,
    },
    UnlockConnector {
        evse_id: i32,
        connector_id: i32,
    },
    SetAvailability {
        /// The whole station if absent.
        evse_id: Option<i32>,
        available: bool,
    },
    Trigger {
        message: Trigger,
        evse_id: Option<i32>,
    },
    ReadSettings {
        /// Empty asks for all of them, which only OCPP 1.6 can answer.
        keys: Vec<String>,
    },
    WriteSetting {
        key: String,
        value: String,
    },
    SetLimit(Limit),
}

/// A session as its station knows it: by our number in OCPP 1.6, by its own id in 2.0.1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Transaction {
    pub session: Uuid,
    pub number: i32,
    pub reference: String,
}

/// A current limit, chosen by the load balancer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[schema(as = CurrentLimit)]
pub struct Limit {
    pub evse_id: i32,
    pub limit_ma: i32,
    /// What applies if the station refuses.
    pub previous_ma: i32,
    /// Absent for the default limit, which applies while no session has its own.
    pub transaction: Option<Transaction>,
}

/// A message that a station can be asked to send.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    BootNotification,
    Heartbeat,
    MeterValues,
    StatusNotification,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type, ToSchema)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "command_state", rename_all = "snake_case")]
#[schema(as = CommandState)]
pub enum State {
    Queued,
    Sent,
    Accepted,
    Rejected,
    /// Nobody knows whether the station acted on it, or it was never sent.
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The station agreed. The value is what it said.
    Accepted(Value),
    Rejected(Value),
    /// The command was sent, but the answer never came.
    Lost(&'static str),
    /// The command never reached the station.
    Unsent(String),
}

impl Outcome {
    pub(crate) const UNREADABLE: Self = Self::Lost("the answer was not readable");

    fn stored(&self) -> (State, Value) {
        match self {
            Self::Accepted(said) => (State::Accepted, said.clone()),
            Self::Rejected(said) => (State::Rejected, said.clone()),
            Self::Lost(why) => (State::Failed, json!({ "error": why })),
            Self::Unsent(why) => (State::Failed, json!({ "error": why })),
        }
    }
}

/// Queues a command and wakes the node that holds the station, both once the caller commits.
pub async fn queue(
    db: &mut PgConnection,
    station: Uuid,
    requested_by: Option<Uuid>,
    command: &Command,
) -> sqlx::Result<Uuid> {
    sqlx::query_scalar!(
        "WITH queued AS (
            INSERT INTO commands (station_id, requested_by, request, expires_at)
            VALUES ($1, $2, $3, now() + make_interval(secs => $4))
            RETURNING id, station_id
        )
        SELECT queued.id FROM queued CROSS JOIN LATERAL pg_notify($5, queued.station_id::text)",
        station,
        requested_by,
        json!(command),
        LIFETIME_SECONDS,
        COMMANDS_CHANNEL,
    )
    .fetch_one(db)
    .await
}

pub(crate) struct Claimed {
    pub id: Uuid,
    pub command: Command,
}

/// Takes the oldest command that waits for the station.
pub(crate) async fn claim(db: &mut PgConnection, station: Uuid) -> sqlx::Result<Option<Claimed>> {
    loop {
        let Some(row) = sqlx::query!(
            "UPDATE commands SET state = 'sent', sent_at = now()
            WHERE id = (
                SELECT id FROM commands
                WHERE station_id = $1 AND state = 'queued' AND expires_at > now()
                ORDER BY id LIMIT 1
                FOR UPDATE SKIP LOCKED
            )
            RETURNING id, request",
            station,
        )
        .fetch_optional(&mut *db)
        .await?
        else {
            return Ok(None);
        };
        match serde_json::from_value(row.request) {
            Ok(command) => {
                return Ok(Some(Claimed {
                    id: row.id,
                    command,
                }));
            }
            // Written by a newer release. It must not block the commands behind it.
            Err(error) => {
                tracing::error!(command = %row.id, %error, "command cannot be read");
                let outcome = Outcome::Unsent("unknown to the node that holds the station".into());
                finish(&mut *db, row.id, State::Sent, &outcome).await?;
            }
        }
    }
}

/// Stores what became of a command, unless it is no longer in the state that led to the outcome.
/// Returns whether a current limit was settled, in which case the site has to be balanced again.
pub(crate) async fn finish(
    db: &mut PgConnection,
    id: Uuid,
    from: State,
    outcome: &Outcome,
) -> sqlx::Result<bool> {
    let (state, response) = outcome.stored();
    let Some(row) = sqlx::query!(
        "UPDATE commands SET state = $3, response = $4, finished_at = now()
        WHERE id = $1 AND state = $2
        RETURNING station_id, requested_by, request",
        id,
        from as State,
        state as State,
        response,
    )
    .fetch_optional(&mut *db)
    .await?
    else {
        return Ok(false);
    };
    if row.requested_by.is_some() {
        let event = Event {
            kind: Kind::CommandFinished,
            station: Some(row.station_id),
            session: None,
            operator: row.requested_by,
            data: json!({ "command": id, "type": row.request["type"], "state": state }),
        };
        events::record(&mut *db, event).await?;
    }
    match serde_json::from_value(row.request) {
        Ok(Command::SetLimit(limit)) => {
            balancer::settle(db, row.station_id, id, &limit, outcome).await
        }
        _ => Ok(false),
    }
}

/// Gives up on the command a station was working on when its connection ended.
pub(crate) async fn fail_sent(db: &mut PgConnection, station: Uuid) -> sqlx::Result<()> {
    let sent = sqlx::query_scalar!(
        "SELECT id FROM commands WHERE station_id = $1 AND state = 'sent' ORDER BY id FOR UPDATE",
        station,
    )
    .fetch_all(&mut *db)
    .await?;
    if !sent.is_empty() {
        balancer::lock_evses(&mut *db, station).await?;
    }
    for id in sent {
        let outcome = Outcome::Lost("the connection was lost");
        finish(&mut *db, id, State::Sent, &outcome).await?;
    }
    Ok(())
}

/// Gives up on commands that no connection will finish any more.
///
/// Each one has its own transaction. Settling several limits in one could deadlock with the balancer.
pub(crate) async fn expire(app: &App) -> sqlx::Result<()> {
    // A connection waits for an answer that long and then settles the command by itself. What is
    // still open much later was claimed in a transaction whose commit was never confirmed.
    let forgotten = app.timing.answer * 2;
    let expired = sqlx::query!(
        r#"SELECT c.id, c.station_id, s.site_id, c.state AS "state: State"
        FROM commands c JOIN stations s ON s.id = c.station_id
        WHERE c.state = 'queued' AND c.expires_at <= now()
            OR c.state = 'sent' AND c.sent_at <= now() - make_interval(secs => $2)
        ORDER BY c.id LIMIT $1"#,
        EXPIRY_BATCH,
        forgotten.as_secs_f64(),
    )
    .fetch_all(&app.db)
    .await?;
    for row in expired {
        let outcome = if row.state == State::Sent {
            Outcome::Lost("the station did not answer")
        } else {
            Outcome::Unsent("the station was not reachable in time".into())
        };
        let mut tx = app.db.begin().await?;
        // A connection may have taken the command since then.
        let limit_settled = finish(&mut tx, row.id, row.state, &outcome).await?;
        tx.commit().await?;
        app.live.changed(Change::Station(row.station_id));
        if limit_settled {
            app.balancer.request(row.site_id);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_keeps_its_stored_form() {
        let command = Command::SetLimit(Limit {
            evse_id: 1,
            limit_ma: 16_000,
            previous_ma: 6_000,
            transaction: None,
        });
        let stored = json!({
            "type": "set_limit",
            "evse_id": 1,
            "limit_ma": 16_000,
            "previous_ma": 6_000,
            "transaction": null,
        });
        assert_eq!(json!(command), stored);
        assert_eq!(serde_json::from_value::<Command>(stored).unwrap(), command);
    }
}
