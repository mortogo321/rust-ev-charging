//! OCPP 2.0.1: how its stations report, and how it words commands.

use std::{fmt::Display, time::Duration};

use chrono::{DateTime, Utc};
use domain::tariff::Bill;
use ocpp::{
    Action, Call, CallError, Empty, Open, Text, Timestamp, encode_call,
    v201::{
        AuthorizationStatus, Authorize, AuthorizeRequest, AuthorizeResponse, BootNotification,
        BootNotificationRequest, BootNotificationResponse, ChangeAvailability,
        ChangeAvailabilityRequest, ChangeAvailabilityStatus, ChargingProfile, ChargingProfileKind,
        ChargingProfilePurpose, ChargingProfileStatus, ChargingRateUnit, ChargingSchedule,
        ChargingSchedulePeriod, ChargingState, Component, ConnectorStatus as Connector,
        DataTransfer, DataTransferResponse, DataTransferStatus, EventTrigger, Evse,
        GetVariableData, GetVariableStatus, GetVariables, GetVariablesRequest, Heartbeat,
        HeartbeatResponse, IdToken, IdTokenInfo, IdTokenKind, Location, Measurand, MessageTrigger,
        MeterValue, MeterValues, NotifyEvent, NotifyEventRequest, OperationalStatus, Phase, Reason,
        RegistrationStatus, RequestStartStopStatus, RequestStartTransaction,
        RequestStartTransactionRequest, RequestStopTransaction, RequestStopTransactionRequest,
        Reset, ResetKind, ResetRequest, ResetStatus, SampledValue, SecurityEventNotification,
        SecurityEventNotificationRequest, SetChargingProfile, SetChargingProfileRequest,
        SetVariableData, SetVariableStatus, SetVariables, SetVariablesRequest, StatusNotification,
        StatusNotificationRequest, TransactionEvent, TransactionEventKind, TransactionEventRequest,
        TransactionEventResponse, TriggerMessage, TriggerMessageRequest, TriggerMessageStatus,
        UnlockConnector, UnlockConnectorRequest, UnlockStatus, Variable,
    },
};
use rust_decimal::{Decimal, prelude::ToPrimitive};
use serde_json::{json, value::RawValue};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{
    Error,
    presence::Presence,
    readings::{Quantity, Sample, combine},
    station::{self, Hardware, Status, Token, TokenStatus, evse_id, label, plausible, reply},
};
use crate::{
    commands::{Command, Limit, Outcome, Trigger},
    events::Kind,
    sessions::{self, ConnectorStatus, End, Reading, Start},
};

/// One message can carry any number of alerts, and a handful tells what is wrong.
const MAX_ALERTS: usize = 10;
const CONNECTOR_ID: u32 = 1;

pub(super) async fn handle(presence: &Presence, call: &Call) -> Result<String, Error> {
    match call.action.as_str() {
        Authorize::NAME => {
            reply::<Authorize, _>(call, |request| authorize(presence, request)).await
        }
        BootNotification::NAME => {
            reply::<BootNotification, _>(call, |request| boot_notification(presence, request)).await
        }
        DataTransfer::NAME => {
            reply::<DataTransfer, _>(call, |_| async {
                Ok(DataTransferResponse {
                    status: DataTransferStatus::UnknownVendorId,
                    status_info: None,
                    data: None,
                })
            })
            .await
        }
        Heartbeat::NAME => {
            reply::<Heartbeat, _>(call, |_| async {
                Ok(HeartbeatResponse {
                    current_time: Timestamp::now(),
                })
            })
            .await
        }
        // Sessions are metered by transaction events. These are the values outside of them.
        MeterValues::NAME => reply::<MeterValues, _>(call, |_| async { Ok(Empty {}) }).await,
        NotifyEvent::NAME => {
            reply::<NotifyEvent, _>(call, |request| notify_event(presence, request)).await
        }
        SecurityEventNotification::NAME => {
            reply::<SecurityEventNotification, _>(call, |request| security_event(presence, request))
                .await
        }
        StatusNotification::NAME => {
            reply::<StatusNotification, _>(call, |request| status_notification(presence, request))
                .await
        }
        TransactionEvent::NAME => {
            reply::<TransactionEvent, _>(call, |request| transaction_event(presence, request)).await
        }
        action => Err(CallError::not_implemented(action).into()),
    }
}

async fn authorize(
    presence: &Presence,
    request: AuthorizeRequest,
) -> Result<AuthorizeResponse, Error> {
    let token = station::token(&presence.app.db, &request.id_token.id_token).await?;
    Ok(AuthorizeResponse {
        id_token_info: id_token_info(&token),
        certificate_status: None,
    })
}

fn id_token_info(token: &Token) -> IdTokenInfo {
    IdTokenInfo {
        status: match token.status {
            TokenStatus::Accepted => AuthorizationStatus::Accepted,
            TokenStatus::Blocked => AuthorizationStatus::Blocked,
            TokenStatus::Expired => AuthorizationStatus::Expired,
            TokenStatus::Unknown => AuthorizationStatus::Unknown,
        },
        cache_expiry_date_time: token.expires_at.map(Timestamp::from),
        charging_priority: None,
        language1: None,
        evse_id: None,
        group_id_token: None,
        language2: None,
        personal_message: None,
    }
}

async fn boot_notification(
    presence: &Presence,
    request: BootNotificationRequest,
) -> Result<BootNotificationResponse, Error> {
    let station = &request.charging_station;
    let hardware = Hardware {
        vendor: &station.vendor_name,
        model: &station.model,
        serial_number: station.serial_number.as_deref(),
        firmware_version: station.firmware_version.as_deref(),
    };
    station::boot(presence, &hardware).await?;
    Ok(BootNotificationResponse {
        current_time: Timestamp::now(),
        interval: seconds(presence.app.timing.heartbeat),
        status: RegistrationStatus::Accepted,
        status_info: None,
    })
}

fn seconds(duration: Duration) -> u32 {
    u32::try_from(duration.as_secs()).unwrap_or(u32::MAX)
}

async fn notify_event(presence: &Presence, request: NotifyEventRequest) -> Result<Empty, Error> {
    let alerts: Vec<_> = request
        .event_data
        .iter()
        .filter(|event| event.trigger == EventTrigger::Alerting && event.cleared != Some(true))
        .take(MAX_ALERTS)
        .map(|event| {
            json!({
                "component": event.component.name,
                "evse_id": event.component.evse.as_ref().map(|evse| evse.id),
                "variable": event.variable.name,
                "value": event.actual_value,
                "code": event.tech_code,
                "info": event.tech_info,
            })
        })
        .collect();
    if !alerts.is_empty() {
        let data = json!({ "alerts": alerts });
        station::record(presence, Kind::StationFaulted, data).await?;
    }
    Ok(Empty {})
}

async fn security_event(
    presence: &Presence,
    request: SecurityEventNotificationRequest,
) -> Result<Empty, Error> {
    let data = json!({
        "type": request.kind,
        "at": plausible(request.timestamp),
        "info": request.tech_info,
    });
    station::record(presence, Kind::StationSecurity, data).await?;
    Ok(Empty {})
}

async fn status_notification(
    presence: &Presence,
    request: StatusNotificationRequest,
) -> Result<Empty, Error> {
    let status = Status {
        evse_id: evse_id(request.evse_id)?,
        // An EVSE has even fewer connectors than a station has EVSEs.
        connector_id: evse_id(request.connector_id)?,
        status: match request.connector_status {
            Connector::Available => ConnectorStatus::Available,
            Connector::Occupied => ConnectorStatus::Occupied,
            Connector::Reserved => ConnectorStatus::Reserved,
            Connector::Unavailable => ConnectorStatus::Unavailable,
            Connector::Faulted => ConnectorStatus::Faulted,
        },
        error: None,
        at: plausible(request.timestamp),
    };
    station::status(presence, &status).await?;
    Ok(Empty {})
}

async fn transaction_event(
    presence: &Presence,
    request: TransactionEventRequest,
) -> Result<TransactionEventResponse, Error> {
    let transaction = &request.transaction_info;
    let reference = &*transaction.transaction_id;
    let readings = readings(request.meter_value.as_deref().unwrap_or_default());
    let mut response = TransactionEventResponse {
        total_cost: None,
        charging_priority: None,
        id_token_info: None,
        updated_personal_message: None,
    };

    // Most events only carry meter values, which are stored in bulk.
    if request.event_type == TransactionEventKind::Updated
        && request.id_token.is_none()
        && transaction.charging_state.is_none()
        && let Some(session) = metered_session(presence, reference).await?
    {
        if !readings.is_empty() {
            let meters = &presence.app.meters;
            meters.store(presence, session, readings).await?;
        }
        return Ok(response);
    }

    let at = plausible(request.timestamp);
    let ended = request.event_type == TransactionEventKind::Ended;
    let stop_reason = match &transaction.stopped_reason {
        Some(reason) => label(reason),
        None => label(&Reason::Local),
    };
    let mut tx = presence.begin().await?;
    let token = match &request.id_token {
        Some(token) => {
            let token = station::token(&mut *tx, &token.id_token).await?;
            response.id_token_info = Some(id_token_info(&token));
            token.id
        }
        None => None,
    };
    let session = match &request.evse {
        // Whichever event comes first, if the one that started the transaction got lost. The last
        // one is too late for that: by now another vehicle may charge there.
        Some(evse) if !ended => {
            let start = Start {
                station: presence.station,
                evse_id: evse_id(evse.id)?,
                connector_id: evse.connector_id.and_then(|id| id.try_into().ok()),
                reference,
                token,
                at,
                meter_wh: None,
            };
            Some(sessions::start(&mut tx, &start).await?)
        }
        _ => sessions::find(&mut tx, presence.station, reference).await?,
    };
    let Some(session) = session else {
        // Nothing is plugged in yet.
        if !ended {
            sessions::expect(&mut tx, presence.station, reference, token).await?;
            tx.commit().await?;
        } else if sessions::abandon(&mut tx, presence.station, reference).await? {
            tx.commit().await?;
        } else {
            drop(tx);
            let data = json!({
                "transaction": reference,
                "ended_at": at,
                "meter_wh": readings.iter().filter_map(|reading| reading.energy_wh).max(),
                "stop_reason": stop_reason,
            });
            station::record(presence, Kind::SessionUnmatched, data).await?;
        }
        return Ok(response);
    };
    if let Some(token) = token {
        sessions::identify(&mut tx, session.id, token).await?;
    }
    if ended {
        let end = End {
            session: session.id,
            at,
            meter_wh: None,
            reason: Some(&stop_reason),
            readings: &readings,
        };
        let bill = sessions::end(&mut tx, &end).await?;
        response.total_cost = bill.as_ref().and_then(total_cost);
    } else {
        sessions::store_readings(&mut tx, &vec![session.id; readings.len()], &readings).await?;
        if let Some(Open::Known(state)) = transaction.charging_state {
            charging_state_changed(&mut tx, session.id, state, at).await?;
        }
    }
    tx.commit().await?;
    station::session_changed(presence, session.id);
    Ok(response)
}

async fn metered_session(presence: &Presence, reference: &str) -> Result<Option<Uuid>, Error> {
    let mut db = presence.app.db.acquire().await?;
    let session = sessions::find(&mut db, presence.station, reference).await?;
    Ok(session.map(|session| session.id))
}

async fn charging_state_changed(
    db: &mut PgConnection,
    session: Uuid,
    state: ChargingState,
    at: DateTime<Utc>,
) -> sqlx::Result<()> {
    let idle = match state {
        ChargingState::SuspendedEv => true,
        // Both before and after charging.
        ChargingState::EvConnected => sessions::has_charged(&mut *db, session).await?,
        // `Idle` means that the vehicle has left.
        ChargingState::Charging | ChargingState::SuspendedEvse | ChargingState::Idle => false,
    };
    sessions::set_idle(db, session, idle, at).await
}

/// In the currency's major unit, as OCPP wants it.
fn total_cost(bill: &Bill) -> Option<f64> {
    Decimal::new(bill.total, bill.currency.minor_units()).to_f64()
}

fn readings(values: &[MeterValue]) -> Vec<Reading> {
    combine(values.iter().flat_map(|value| {
        let at = plausible(value.timestamp);
        let samples = value.sampled_value.iter().filter_map(sample);
        samples.map(move |sample| (at, sample))
    }))
}

fn sample(sampled: &SampledValue) -> Option<Sample> {
    // The inlet measures the losses of the station too.
    if matches!(sampled.location, Some(Open::Known(Location::Inlet))) {
        return None;
    }
    let quantity = match &sampled.measurand {
        None | Some(Open::Known(Measurand::EnergyActiveImportRegister)) => Quantity::Energy,
        Some(Open::Known(Measurand::PowerActiveImport)) => Quantity::Power,
        Some(Open::Known(Measurand::CurrentImport)) => Quantity::Current,
        Some(Open::Known(Measurand::Soc)) => Quantity::Soc,
        Some(_) => return None,
    };
    let of_phase = match &sampled.phase {
        None => false,
        Some(Open::Known(
            Phase::L1 | Phase::L2 | Phase::L3 | Phase::L1N | Phase::L2N | Phase::L3N,
        )) => true,
        Some(_) => return None,
    };
    let unit = sampled.unit_of_measure.as_ref();
    let scale = match unit.and_then(|unit| unit.unit.as_deref()) {
        None | Some("Wh" | "W" | "A" | "Percent") => 1.0,
        Some("kWh" | "kW") => 1_000.0,
        Some(_) => return None,
    };
    let exponent = unit.and_then(|unit| unit.multiplier).unwrap_or_default();
    Some(Sample {
        quantity,
        value: sampled.value * scale * 10_f64.powi(exponent),
        of_phase,
    })
}

/// Words a command as a request. The error says why this version cannot express it.
pub(super) fn request(id: &str, command: &Command) -> Result<String, String> {
    Ok(match command {
        Command::StartSession { evse_id, token } => encode_call::<RequestStartTransaction>(
            id,
            &RequestStartTransactionRequest {
                evse_id: Some(evse_id.unsigned_abs()),
                group_id_token: None,
                id_token: IdToken {
                    additional_info: None,
                    id_token: text("token", token)?,
                    kind: IdTokenKind::Central,
                },
                remote_start_id: rand::random_range(0..=i32::MAX),
                charging_profile: None,
            },
        ),
        Command::StopSession { transaction } => encode_call::<RequestStopTransaction>(
            id,
            &RequestStopTransactionRequest {
                transaction_id: text("transaction id", &transaction.reference)?,
            },
        ),
        Command::Reset { force } => {
            let kind = if *force {
                ResetKind::Immediate
            } else {
                ResetKind::OnIdle
            };
            let evse_id = None;
            encode_call::<Reset>(id, &ResetRequest { kind, evse_id })
        }
        Command::UnlockConnector {
            evse_id,
            connector_id,
        } => encode_call::<UnlockConnector>(
            id,
            &UnlockConnectorRequest {
                evse_id: evse_id.unsigned_abs(),
                connector_id: connector_id.unsigned_abs(),
            },
        ),
        Command::SetAvailability { evse_id, available } => encode_call::<ChangeAvailability>(
            id,
            &ChangeAvailabilityRequest {
                evse: evse_id.map(|id| Evse {
                    id: id.unsigned_abs(),
                    connector_id: None,
                }),
                operational_status: if *available {
                    OperationalStatus::Operative
                } else {
                    OperationalStatus::Inoperative
                },
            },
        ),
        Command::Trigger { message, evse_id } => encode_call::<TriggerMessage>(
            id,
            &TriggerMessageRequest {
                evse: evse_id.map(|id| Evse {
                    id: id.unsigned_abs(),
                    // A status is always that of a connector, and stations insist on one.
                    connector_id: (*message == Trigger::StatusNotification).then_some(CONNECTOR_ID),
                }),
                requested_message: match message {
                    Trigger::BootNotification => MessageTrigger::BootNotification,
                    Trigger::Heartbeat => MessageTrigger::Heartbeat,
                    Trigger::MeterValues => MessageTrigger::MeterValues,
                    Trigger::StatusNotification => MessageTrigger::StatusNotification,
                },
            },
        ),
        Command::ReadSettings { keys } => {
            if keys.is_empty() {
                return Err("OCPP 2.0.1 needs the names of the settings to read".to_owned());
            }
            let get_variable_data: Vec<_> = keys
                .iter()
                .map(|key| {
                    let (component, variable) = setting(key)?;
                    Ok(GetVariableData {
                        attribute_type: None,
                        component,
                        variable,
                    })
                })
                .collect::<Result<_, String>>()?;
            encode_call::<GetVariables>(id, &GetVariablesRequest { get_variable_data })
        }
        Command::WriteSetting { key, value } => {
            let (component, variable) = setting(key)?;
            let data = SetVariableData {
                attribute_type: None,
                attribute_value: text("value of a setting", value)?,
                component,
                variable,
            };
            let request = SetVariablesRequest {
                set_variable_data: vec![data],
            };
            encode_call::<SetVariables>(id, &request)
        }
        Command::SetLimit(limit) => encode_call::<SetChargingProfile>(
            id,
            &SetChargingProfileRequest {
                evse_id: limit.evse_id.unsigned_abs(),
                charging_profile: charging_profile(limit)?,
            },
        ),
    })
}

fn text<const MAX: usize>(what: impl Display, value: &str) -> Result<Text<MAX>, String> {
    Text::new(value).map_err(|error| format!("the {what} is {error}"))
}

/// Settings belong to a component here, so they are written as `Component.Variable`.
fn setting(key: &str) -> Result<(Component, Variable), String> {
    let (component, variable) = key
        .split_once('.')
        .ok_or_else(|| format!("{key:?} is not of the form Component.Variable"))?;
    let component = Component {
        evse: None,
        name: text("name of a component", component)?,
        instance: None,
    };
    let variable = Variable {
        name: text("name of a variable", variable)?,
        instance: None,
    };
    Ok((component, variable))
}

fn charging_profile(limit: &Limit) -> Result<ChargingProfile, String> {
    let (stack_level, charging_profile_purpose, transaction_id) = match &limit.transaction {
        Some(transaction) => (
            1,
            ChargingProfilePurpose::TxProfile,
            Some(text("transaction id", &transaction.reference)?),
        ),
        None => (0, ChargingProfilePurpose::TxDefaultProfile, None),
    };
    let id = station::profile_id(limit);
    Ok(ChargingProfile {
        id,
        stack_level,
        charging_profile_purpose,
        charging_profile_kind: ChargingProfileKind::Relative,
        recurrency_kind: None,
        valid_from: None,
        valid_to: None,
        charging_schedule: vec![ChargingSchedule {
            id,
            start_schedule: None,
            duration: None,
            charging_rate_unit: ChargingRateUnit::A,
            charging_schedule_period: vec![ChargingSchedulePeriod {
                start_period: 0,
                limit: station::amperes(limit),
                number_phases: None,
                phase_to_use: None,
            }],
            min_charging_rate: None,
            sales_tariff: None,
        }],
        transaction_id,
    })
}

/// Reads the answer to [`request`].
pub(super) fn outcome(command: &Command, payload: &RawValue) -> Outcome {
    match command {
        Command::StartSession { .. } => {
            station::outcome::<RequestStartTransaction>(payload, |response| {
                response.status == RequestStartStopStatus::Accepted
            })
        }
        Command::StopSession { .. } => {
            station::outcome::<RequestStopTransaction>(payload, |response| {
                response.status == RequestStartStopStatus::Accepted
            })
        }
        Command::Reset { .. } => {
            station::outcome::<Reset>(payload, |response| response.status != ResetStatus::Rejected)
        }
        Command::UnlockConnector { .. } => {
            station::outcome::<UnlockConnector>(payload, |response| {
                response.status == UnlockStatus::Unlocked
            })
        }
        Command::SetAvailability { .. } => {
            station::outcome::<ChangeAvailability>(payload, |response| {
                response.status != ChangeAvailabilityStatus::Rejected
            })
        }
        Command::Trigger { .. } => station::outcome::<TriggerMessage>(payload, |response| {
            response.status == TriggerMessageStatus::Accepted
        }),
        // Each setting has its own result. It is worth showing as long as one could be read.
        Command::ReadSettings { .. } => station::outcome::<GetVariables>(payload, |response| {
            let mut results = response.get_variable_result.iter();
            results.any(|result| result.attribute_status == GetVariableStatus::Accepted)
        }),
        Command::WriteSetting { .. } => station::outcome::<SetVariables>(payload, |response| {
            let mut results = response.set_variable_result.iter();
            results.any(|result| {
                matches!(
                    result.attribute_status,
                    SetVariableStatus::Accepted | SetVariableStatus::RebootRequired
                )
            })
        }),
        Command::SetLimit(_) => station::outcome::<SetChargingProfile>(payload, |response| {
            response.status == ChargingProfileStatus::Accepted
        }),
    }
}
