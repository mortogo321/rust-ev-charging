//! What operators ask stations to do. Reading needs the same role as asking, because a command can
//! hold the value of a card.

use std::{ops::RangeInclusive, sync::Arc};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgConnection;
use utoipa::ToSchema;
use utoipa_axum::routes;
use uuid::Uuid;

use super::{
    Problem,
    access::{Operator, Role, Routes},
    input::Input,
    page::{Page, Paging},
};
use crate::{
    App,
    commands::{self, Command, State as CommandState, Transaction, Trigger},
    live::Change,
};

/// The numbers that EVSEs and connectors can have.
const IDS: RangeInclusive<i32> = 1..=100;
const MAX_KEYS: usize = 50;
const MAX_KEY_CHARS: usize = 100;
const MAX_VALUE_CHARS: usize = 1000;
/// The settings that hold the password of a station, in OCPP 1.6 and 2.0.1. A value written through
/// a command would be stored and shown, and the server would not know the new key.
const PASSWORD_SETTINGS: [&str; 2] = ["AuthorizationKey", "BasicAuthPassword"];

pub fn routes() -> Routes {
    Routes::new("commands")
        .allow(Role::Operator, routes!(list, send))
        .allow(Role::Operator, routes!(show))
}

#[derive(Debug, Serialize, ToSchema)]
struct QueuedCommand {
    id: Uuid,
    station_id: Uuid,
    /// `null` for the commands of the server itself, such as current limits.
    #[schema(required = true)]
    requested_by: Option<Uuid>,
    /// As stored, because a newer release may have written a kind that this one does not know.
    #[schema(value_type = Command)]
    request: Value,
    state: CommandState,
    /// What the station answered, or why there is no answer.
    #[schema(required = true)]
    response: Option<Value>,
    created_at: DateTime<Utc>,
    /// A command that has not been sent by then is given up.
    expires_at: DateTime<Utc>,
    #[schema(required = true)]
    sent_at: Option<DateTime<Utc>>,
    #[schema(required = true)]
    finished_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum NewCommand {
    StartSession {
        #[schema(minimum = 1, maximum = 100)]
        evse_id: i32,
        token_id: Uuid,
    },
    StopSession {
        session_id: Uuid,
    },
    Reset {
        /// Interrupts running sessions instead of waiting for them.
        force: bool,
    },
    UnlockConnector {
        #[schema(minimum = 1, maximum = 100)]
        evse_id: i32,
        #[schema(minimum = 1, maximum = 100)]
        connector_id: i32,
    },
    SetAvailability {
        /// The whole station if absent.
        #[schema(minimum = 1, maximum = 100)]
        evse_id: Option<i32>,
        available: bool,
    },
    Trigger {
        message: Trigger,
        #[schema(minimum = 1, maximum = 100)]
        evse_id: Option<i32>,
    },
    ReadSettings {
        /// Empty asks for all of them, which only OCPP 1.6 can answer.
        #[schema(max_items = 50)]
        keys: Vec<String>,
    },
    WriteSetting {
        #[schema(min_length = 1, max_length = 100)]
        key: String,
        #[schema(max_length = 1000)]
        value: String,
    },
}

fn number(field: &'static str, id: i32) -> Result<i32, Problem> {
    if IDS.contains(&id) {
        Ok(id)
    } else {
        Err(Problem::invalid(field, "an id is 1 to 100"))
    }
}

fn check_key(field: &'static str, key: &str) -> Result<(), Problem> {
    if !(1..=MAX_KEY_CHARS).contains(&key.chars().count()) || key.contains(char::is_control) {
        let detail = "a key has 1 to 100 characters, none of them control characters";
        return Err(Problem::invalid(field, detail));
    }
    Ok(())
}

/// Turns what an operator asks for into what the station is told.
async fn command(
    db: &mut PgConnection,
    station: Uuid,
    new: NewCommand,
) -> Result<Command, Problem> {
    Ok(match new {
        NewCommand::StartSession { evse_id, token_id } => {
            let evse_id = number("evse_id", evse_id)?;
            let token = sqlx::query_scalar!(
                "SELECT value FROM tokens
                WHERE id = $1 AND enabled AND (expires_at IS NULL OR expires_at > now())",
                token_id,
            )
            .fetch_optional(db)
            .await?
            .ok_or_else(|| Problem::invalid("token_id", "not a token that can be used"))?;
            Command::StartSession { evse_id, token }
        }
        NewCommand::StopSession { session_id } => {
            let session = sqlx::query!(
                r#"SELECT number, reference, ended_at IS NOT NULL AS "ended!" FROM sessions
                WHERE id = $1 AND station_id = $2"#,
                session_id,
                station,
            )
            .fetch_optional(db)
            .await?
            .ok_or_else(|| Problem::invalid("session_id", "not a session of this station"))?;
            if session.ended {
                return Err(Problem::new(StatusCode::CONFLICT).detail("the session has ended"));
            }
            Command::StopSession {
                transaction: Transaction {
                    session: session_id,
                    number: session.number,
                    reference: session.reference,
                },
            }
        }
        NewCommand::Reset { force } => Command::Reset { force },
        NewCommand::UnlockConnector {
            evse_id,
            connector_id,
        } => Command::UnlockConnector {
            evse_id: number("evse_id", evse_id)?,
            connector_id: number("connector_id", connector_id)?,
        },
        NewCommand::SetAvailability { evse_id, available } => Command::SetAvailability {
            evse_id: evse_id.map(|id| number("evse_id", id)).transpose()?,
            available,
        },
        NewCommand::Trigger { message, evse_id } => Command::Trigger {
            message,
            evse_id: evse_id.map(|id| number("evse_id", id)).transpose()?,
        },
        NewCommand::ReadSettings { keys } => {
            if keys.len() > MAX_KEYS {
                return Err(Problem::invalid("keys", "at most 50 keys"));
            }
            for key in &keys {
                check_key("keys", key)?;
            }
            Command::ReadSettings { keys }
        }
        NewCommand::WriteSetting { key, value } => {
            check_key("key", &key)?;
            // OCPP 2.0.1 puts the component before the name.
            let name = key.rsplit('.').next().unwrap_or(&key);
            if PASSWORD_SETTINGS
                .iter()
                .any(|setting| name.eq_ignore_ascii_case(setting))
            {
                let detail = "a new key is made with POST /stations/{id}/key";
                return Err(Problem::invalid("key", detail));
            }
            if value.chars().count() > MAX_VALUE_CHARS || value.contains(char::is_control) {
                let detail = "a value has up to 1000 characters, none of them control characters";
                return Err(Problem::invalid("value", detail));
            }
            Command::WriteSetting { key, value }
        }
    })
}

/// Lists the commands of a station, the newest first.
///
/// The commands of the server itself are among them.
#[utoipa::path(
    get,
    path = "/stations/{id}/commands",
    params(("id" = Uuid, Path), Paging),
    responses((status = OK, body = Page<QueuedCommand>)),
)]
async fn list(
    State(app): State<Arc<App>>,
    Path(station): Path<Uuid>,
    Query(paging): Query<Paging>,
) -> Result<Json<Page<QueuedCommand>>, Problem> {
    sqlx::query_scalar!("SELECT id FROM stations WHERE id = $1", station)
        .fetch_one(&app.db)
        .await?;
    let commands = sqlx::query_as!(
        QueuedCommand,
        r#"SELECT id, station_id, requested_by, request, state AS "state: CommandState", response,
            created_at, expires_at, sent_at, finished_at
        FROM commands WHERE station_id = $1 AND id < $2 ORDER BY id DESC LIMIT $3"#,
        station,
        paging.before,
        paging.rows(),
    )
    .fetch_all(&app.db)
    .await?;
    Ok(Json(Page::new(commands, &paging, |command| command.id)))
}

/// Queues a command for a connected station.
///
/// The answer of the station comes later; read the command again to see it.
#[utoipa::path(
    post,
    path = "/stations/{id}/commands",
    params(("id" = Uuid, Path)),
    request_body = NewCommand,
    responses((status = ACCEPTED, body = QueuedCommand)),
)]
async fn send(
    State(app): State<Arc<App>>,
    operator: Operator,
    Path(station): Path<Uuid>,
    Input(new): Input<NewCommand>,
) -> Result<(StatusCode, Json<QueuedCommand>), Problem> {
    let mut tx = app.db.begin().await?;
    let online = sqlx::query_scalar!(
        r#"SELECT node_id IS NOT NULL AS "online!" FROM stations WHERE id = $1"#,
        station,
    )
    .fetch_one(&mut *tx)
    .await?;
    if !online {
        return Err(Problem::new(StatusCode::CONFLICT).detail("the station is not connected"));
    }
    let command = command(&mut tx, station, new).await?;
    let id = commands::queue(&mut tx, station, Some(operator.id), &command).await?;
    let queued = read(&mut tx, id).await?;
    tx.commit().await?;
    app.live.changed(Change::Station(station));
    Ok((StatusCode::ACCEPTED, Json(queued)))
}

async fn read(db: &mut PgConnection, id: Uuid) -> sqlx::Result<QueuedCommand> {
    sqlx::query_as!(
        QueuedCommand,
        r#"SELECT id, station_id, requested_by, request, state AS "state: CommandState", response,
            created_at, expires_at, sent_at, finished_at
        FROM commands WHERE id = $1"#,
        id,
    )
    .fetch_one(db)
    .await
}

/// Shows a command and what became of it.
#[utoipa::path(
    get,
    path = "/commands/{id}",
    params(("id" = Uuid, Path)),
    responses((status = OK, body = QueuedCommand)),
)]
async fn show(
    State(app): State<Arc<App>>,
    Path(id): Path<Uuid>,
) -> Result<Json<QueuedCommand>, Problem> {
    let mut db = app.db.acquire().await?;
    Ok(Json(read(&mut db, id).await?))
}
