//! OCPP 1.6: how its stations report, and how it words commands.
//!
//! This version only knows connectors. Each of them counts as an EVSE with one connector, because
//! that is what it is electrically: two connectors can charge at the same time.

use std::{fmt::Display, time::Duration};

use chrono::Utc;
use ocpp::{
    Action, Call, CallError, Empty, Open, Text, Timestamp, encode_call,
    v16::{
        AuthorizationStatus, Authorize, AuthorizeRequest, AuthorizeResponse, AvailabilityStatus,
        AvailabilityType, BootNotification, BootNotificationRequest, BootNotificationResponse,
        ChangeAvailability, ChangeAvailabilityRequest, ChangeConfiguration,
        ChangeConfigurationRequest, ChargePointErrorCode, ChargePointStatus, ChargingProfile,
        ChargingProfileKind, ChargingProfilePurpose, ChargingProfileStatus, ChargingRateUnit,
        ChargingSchedule, ChargingSchedulePeriod, ConfigurationStatus, DataTransfer,
        DataTransferResponse, DataTransferStatus, GetConfiguration, GetConfigurationRequest,
        Heartbeat, HeartbeatResponse, IdTagInfo, Location, Measurand, MessageTrigger, MeterValue,
        MeterValues, MeterValuesRequest, Phase, Reason, RegistrationStatus, RemoteStartStopStatus,
        RemoteStartTransaction, RemoteStartTransactionRequest, RemoteStopTransaction,
        RemoteStopTransactionRequest, Reset, ResetKind, ResetRequest, ResetStatus, SampledValue,
        SecurityEventNotification, SecurityEventNotificationRequest, SetChargingProfile,
        SetChargingProfileRequest, StartTransaction, StartTransactionRequest,
        StartTransactionResponse, StatusNotification, StatusNotificationRequest, StopTransaction,
        StopTransactionRequest, StopTransactionResponse, TriggerMessage, TriggerMessageRequest,
        TriggerMessageStatus, UnitOfMeasure, UnlockConnector, UnlockConnectorRequest, UnlockStatus,
        ValueFormat,
    },
};
use serde_json::{json, value::RawValue};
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

const CONNECTOR_ID: i32 = 1;
/// The id that stands for the station as a whole.
const STATION: u32 = 0;
/// Stations must not reveal it, but some do.
const SECRET_KEY: &str = "AuthorizationKey";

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
        MeterValues::NAME => {
            reply::<MeterValues, _>(call, |request| meter_values(presence, request)).await
        }
        SecurityEventNotification::NAME => {
            reply::<SecurityEventNotification, _>(call, |request| security_event(presence, request))
                .await
        }
        StartTransaction::NAME => {
            reply::<StartTransaction, _>(call, |request| start_transaction(presence, request)).await
        }
        StatusNotification::NAME => {
            reply::<StatusNotification, _>(call, |request| status_notification(presence, request))
                .await
        }
        StopTransaction::NAME => {
            reply::<StopTransaction, _>(call, |request| stop_transaction(presence, request)).await
        }
        action => Err(CallError::not_implemented(action).into()),
    }
}

async fn authorize(
    presence: &Presence,
    request: AuthorizeRequest,
) -> Result<AuthorizeResponse, Error> {
    let token = station::token(&presence.app.db, &request.id_tag).await?;
    Ok(AuthorizeResponse {
        id_tag_info: id_tag_info(&token),
    })
}

fn id_tag_info(token: &Token) -> IdTagInfo {
    IdTagInfo {
        expiry_date: token.expires_at.map(Timestamp::from),
        parent_id_tag: None,
        status: match token.status {
            TokenStatus::Accepted => AuthorizationStatus::Accepted,
            TokenStatus::Blocked => AuthorizationStatus::Blocked,
            TokenStatus::Expired => AuthorizationStatus::Expired,
            TokenStatus::Unknown => AuthorizationStatus::Invalid,
        },
    }
}

async fn boot_notification(
    presence: &Presence,
    request: BootNotificationRequest,
) -> Result<BootNotificationResponse, Error> {
    let serial_number = request
        .charge_point_serial_number
        .or(request.charge_box_serial_number);
    let hardware = Hardware {
        vendor: &request.charge_point_vendor,
        model: &request.charge_point_model,
        serial_number: serial_number.as_deref(),
        firmware_version: request.firmware_version.as_deref(),
    };
    station::boot(presence, &hardware).await?;
    Ok(BootNotificationResponse {
        status: RegistrationStatus::Accepted,
        current_time: Timestamp::now(),
        interval: seconds(presence.app.timing.heartbeat),
    })
}

fn seconds(duration: Duration) -> u32 {
    u32::try_from(duration.as_secs()).unwrap_or(u32::MAX)
}

async fn meter_values(presence: &Presence, request: MeterValuesRequest) -> Result<Empty, Error> {
    let readings = readings(&request.meter_value);
    if !readings.is_empty()
        && let Some(session) = metered_session(presence, &request).await?
    {
        let meters = &presence.app.meters;
        meters.store(presence, session, readings).await?;
    }
    Ok(Empty {})
}

/// The session that meter values belong to. Values outside of a session are not kept.
async fn metered_session(
    presence: &Presence,
    request: &MeterValuesRequest,
) -> Result<Option<Uuid>, Error> {
    let mut db = presence.app.db.acquire().await?;
    let station = presence.station;
    if let Some(number) = request.transaction_id {
        let session = sessions::find_number(&mut db, station, number).await?;
        return Ok(session.map(|session| session.id));
    }
    // The transaction is optional, and some stations leave it out while one is running.
    match evse_id(request.connector_id) {
        Ok(evse) => Ok(sessions::running(&mut db, station, evse).await?),
        Err(_) => Ok(None),
    }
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
    let error = match &request.error_code {
        Open::Known(ChargePointErrorCode::NoError) => None,
        code => {
            let mut error = label(code);
            let details = [
                request.info.as_deref(),
                request.vendor_error_code.as_deref(),
            ];
            for detail in details.into_iter().flatten() {
                error.push_str(", ");
                error.push_str(detail);
            }
            Some(error)
        }
    };
    if request.connector_id == STATION {
        if error.is_some() {
            let data = json!({ "error": error });
            station::record(presence, Kind::StationFaulted, data).await?;
        }
        return Ok(Empty {});
    }
    let status = Status {
        evse_id: evse_id(request.connector_id)?,
        connector_id: CONNECTOR_ID,
        status: match request.status {
            ChargePointStatus::Available => ConnectorStatus::Available,
            ChargePointStatus::Preparing => ConnectorStatus::Preparing,
            ChargePointStatus::Charging => ConnectorStatus::Charging,
            ChargePointStatus::SuspendedEvse => ConnectorStatus::SuspendedEvse,
            ChargePointStatus::SuspendedEv => ConnectorStatus::SuspendedEv,
            ChargePointStatus::Finishing => ConnectorStatus::Finishing,
            ChargePointStatus::Reserved => ConnectorStatus::Reserved,
            ChargePointStatus::Unavailable => ConnectorStatus::Unavailable,
            ChargePointStatus::Faulted => ConnectorStatus::Faulted,
        },
        error,
        at: request.timestamp.map_or_else(Utc::now, plausible),
    };
    station::status(presence, &status).await?;
    Ok(Empty {})
}

async fn start_transaction(
    presence: &Presence,
    request: StartTransactionRequest,
) -> Result<StartTransactionResponse, Error> {
    let evse_id = evse_id(request.connector_id)?;
    // The station repeats the message until it is answered, and it has no id of its own yet.
    let reference = format!(
        "{}:{}:{}",
        request.connector_id, request.meter_start, request.timestamp
    );
    let mut tx = presence.begin().await?;
    let token = station::token(&mut *tx, &request.id_tag).await?;
    // The vehicle may be charging already, so the session exists even if the card is refused.
    let session = sessions::start(
        &mut tx,
        &Start {
            station: presence.station,
            evse_id,
            connector_id: Some(CONNECTOR_ID),
            reference: &reference,
            token: token.id,
            at: plausible(request.timestamp),
            meter_wh: Some(request.meter_start),
        },
    )
    .await?;
    tx.commit().await?;
    station::session_changed(presence, session.id);
    Ok(StartTransactionResponse {
        id_tag_info: id_tag_info(&token),
        transaction_id: session.number,
    })
}

async fn stop_transaction(
    presence: &Presence,
    request: StopTransactionRequest,
) -> Result<StopTransactionResponse, Error> {
    let mut tx = presence.begin().await?;
    let token = match &request.id_tag {
        Some(id_tag) => Some(station::token(&mut *tx, id_tag).await?),
        None => None,
    };
    let response = StopTransactionResponse {
        id_tag_info: token.as_ref().map(id_tag_info),
    };
    let at = plausible(request.timestamp);
    let reason = label(&request.reason.unwrap_or(Open::Known(Reason::Local)));
    let number = request.transaction_id;
    let Some(session) = sessions::find_number(&mut tx, presence.station, number).await? else {
        drop(tx);
        // Refusing it would only make the station repeat it.
        let data = json!({
            "transaction": number,
            "ended_at": at,
            "meter_wh": request.meter_stop,
            "stop_reason": reason,
        });
        station::record(presence, Kind::SessionUnmatched, data).await?;
        return Ok(response);
    };
    let readings = readings(request.transaction_data.as_deref().unwrap_or_default());
    sessions::end(
        &mut tx,
        &End {
            session: session.id,
            at,
            meter_wh: Some(request.meter_stop),
            reason: Some(&reason),
            readings: &readings,
        },
    )
    .await?;
    tx.commit().await?;
    station::session_changed(presence, session.id);
    Ok(response)
}

fn readings(values: &[MeterValue]) -> Vec<Reading> {
    combine(values.iter().flat_map(|value| {
        let at = plausible(value.timestamp);
        let samples = value.sampled_value.iter().filter_map(sample);
        samples.map(move |sample| (at, sample))
    }))
}

fn sample(sampled: &SampledValue) -> Option<Sample> {
    // Signed data is a document, not a number. The inlet measures the losses of the station too.
    if matches!(sampled.format, Some(Open::Known(ValueFormat::SignedData)))
        || matches!(sampled.location, Some(Open::Known(Location::Inlet)))
    {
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
    let scale = match &sampled.unit {
        None
        | Some(Open::Known(
            UnitOfMeasure::Wh | UnitOfMeasure::W | UnitOfMeasure::A | UnitOfMeasure::Percent,
        )) => 1.0,
        Some(Open::Known(UnitOfMeasure::KWh | UnitOfMeasure::KW)) => 1_000.0,
        Some(_) => return None,
    };
    let value: f64 = sampled.value.trim().parse().ok()?;
    Some(Sample {
        quantity,
        value: value * scale,
        of_phase,
    })
}

/// Words a command as a request. The error says why this version cannot express it.
pub(super) fn request(id: &str, command: &Command) -> Result<String, String> {
    Ok(match command {
        Command::StartSession { evse_id, token } => encode_call::<RemoteStartTransaction>(
            id,
            &RemoteStartTransactionRequest {
                connector_id: Some(evse_id.unsigned_abs()),
                id_tag: text("token", token)?,
                charging_profile: None,
            },
        ),
        Command::StopSession { transaction } => encode_call::<RemoteStopTransaction>(
            id,
            &RemoteStopTransactionRequest {
                transaction_id: transaction.number,
            },
        ),
        Command::Reset { force } => {
            let kind = if *force {
                ResetKind::Hard
            } else {
                ResetKind::Soft
            };
            encode_call::<Reset>(id, &ResetRequest { kind })
        }
        Command::UnlockConnector { evse_id, .. } => encode_call::<UnlockConnector>(
            id,
            &UnlockConnectorRequest {
                connector_id: evse_id.unsigned_abs(),
            },
        ),
        Command::SetAvailability { evse_id, available } => encode_call::<ChangeAvailability>(
            id,
            &ChangeAvailabilityRequest {
                connector_id: evse_id.map_or(STATION, i32::unsigned_abs),
                kind: if *available {
                    AvailabilityType::Operative
                } else {
                    AvailabilityType::Inoperative
                },
            },
        ),
        Command::Trigger { message, evse_id } => encode_call::<TriggerMessage>(
            id,
            &TriggerMessageRequest {
                requested_message: match message {
                    Trigger::BootNotification => MessageTrigger::BootNotification,
                    Trigger::Heartbeat => MessageTrigger::Heartbeat,
                    Trigger::MeterValues => MessageTrigger::MeterValues,
                    Trigger::StatusNotification => MessageTrigger::StatusNotification,
                },
                connector_id: evse_id.map(i32::unsigned_abs),
            },
        ),
        Command::ReadSettings { keys } => {
            let keys: Vec<_> = keys
                .iter()
                .map(|key| text("name of a setting", key))
                .collect::<Result<_, _>>()?;
            let key = (!keys.is_empty()).then_some(keys);
            encode_call::<GetConfiguration>(id, &GetConfigurationRequest { key })
        }
        Command::WriteSetting { key, value } => encode_call::<ChangeConfiguration>(
            id,
            &ChangeConfigurationRequest {
                key: text("name of a setting", key)?,
                value: text("value of a setting", value)?,
            },
        ),
        Command::SetLimit(limit) => encode_call::<SetChargingProfile>(
            id,
            &SetChargingProfileRequest {
                connector_id: limit.evse_id.unsigned_abs(),
                cs_charging_profiles: charging_profile(limit),
            },
        ),
    })
}

fn text<const MAX: usize>(what: impl Display, value: &str) -> Result<Text<MAX>, String> {
    Text::new(value).map_err(|error| format!("the {what} is {error}"))
}

fn charging_profile(limit: &Limit) -> ChargingProfile {
    let (stack_level, charging_profile_purpose) = match limit.transaction {
        Some(_) => (1, ChargingProfilePurpose::TxProfile),
        None => (0, ChargingProfilePurpose::TxDefaultProfile),
    };
    ChargingProfile {
        charging_profile_id: station::profile_id(limit),
        transaction_id: limit.transaction.as_ref().map(|known| known.number),
        stack_level,
        charging_profile_purpose,
        charging_profile_kind: ChargingProfileKind::Relative,
        recurrency_kind: None,
        valid_from: None,
        valid_to: None,
        charging_schedule: ChargingSchedule {
            duration: None,
            start_schedule: None,
            charging_rate_unit: ChargingRateUnit::A,
            charging_schedule_period: vec![ChargingSchedulePeriod {
                start_period: 0,
                limit: station::amperes(limit),
                number_phases: None,
            }],
            min_charging_rate: None,
        },
    }
}

/// Reads the answer to [`request`].
pub(super) fn outcome(command: &Command, payload: &RawValue) -> Outcome {
    match command {
        Command::StartSession { .. } => {
            station::outcome::<RemoteStartTransaction>(payload, |response| {
                response.status == RemoteStartStopStatus::Accepted
            })
        }
        Command::StopSession { .. } => {
            station::outcome::<RemoteStopTransaction>(payload, |response| {
                response.status == RemoteStartStopStatus::Accepted
            })
        }
        Command::Reset { .. } => {
            station::outcome::<Reset>(payload, |response| response.status == ResetStatus::Accepted)
        }
        Command::UnlockConnector { .. } => {
            station::outcome::<UnlockConnector>(payload, |response| {
                response.status == UnlockStatus::Unlocked
            })
        }
        Command::SetAvailability { .. } => {
            station::outcome::<ChangeAvailability>(payload, |response| {
                response.status != AvailabilityStatus::Rejected
            })
        }
        Command::Trigger { .. } => station::outcome::<TriggerMessage>(payload, |response| {
            response.status == TriggerMessageStatus::Accepted
        }),
        Command::ReadSettings { .. } => {
            let mut outcome = station::outcome::<GetConfiguration>(payload, |_| true);
            if let Outcome::Accepted(said) = &mut outcome {
                hide_secret(said);
            }
            outcome
        }
        Command::WriteSetting { .. } => {
            station::outcome::<ChangeConfiguration>(payload, |response| {
                matches!(
                    response.status,
                    ConfigurationStatus::Accepted | ConfigurationStatus::RebootRequired
                )
            })
        }
        Command::SetLimit(_) => station::outcome::<SetChargingProfile>(payload, |response| {
            response.status == ChargingProfileStatus::Accepted
        }),
    }
}

/// Answers are stored and shown to operators, which the key of a station must never be.
fn hide_secret(settings: &mut serde_json::Value) {
    let Some(settings) = settings["configurationKey"].as_array_mut() else {
        return;
    };
    settings.retain(|setting| {
        !setting["key"]
            .as_str()
            .is_some_and(|key| key.eq_ignore_ascii_case(SECRET_KEY))
    });
}
