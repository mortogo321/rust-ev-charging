//! Validation against the official OCPP JSON schemas, for tests.
//!
//! The schemas are not redistributed. `scripts/fetch-ocpp-schemas.sh` downloads them, and they are
//! read at run time.

use std::{
    collections::HashMap,
    fs,
    path::Path,
    sync::{Arc, LazyLock, Mutex, PoisonError},
};

use jsonschema::Validator;
use serde_json::Value;

use crate::{ErrorCode, Frame, Version};

const SCHEMAS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/schemas");

const ERROR_CODES: [ErrorCode; 12] = [
    ErrorCode::FormatViolation,
    ErrorCode::GenericError,
    ErrorCode::InternalError,
    ErrorCode::MessageTypeNotSupported,
    ErrorCode::NotImplemented,
    ErrorCode::NotSupported,
    ErrorCode::OccurrenceConstraintViolation,
    ErrorCode::PropertyConstraintViolation,
    ErrorCode::ProtocolError,
    ErrorCode::RpcFrameworkError,
    ErrorCode::SecurityError,
    ErrorCode::TypeConstraintViolation,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Direction {
    Request,
    Response,
}

impl Direction {
    const fn name(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Response => "response",
        }
    }

    /// The file name suffix, which differs between the two schema sets.
    const fn suffix(self, version: Version) -> &'static str {
        match (self, version) {
            (Self::Request, Version::V16) => "",
            (Self::Request, Version::V201) => "Request",
            (Self::Response, _) => "Response",
        }
    }
}

type Cache = Mutex<HashMap<(Version, String, Direction), Arc<Validator>>>;

static CACHE: LazyLock<Cache> = LazyLock::new(Mutex::default);

pub fn validate_request(version: Version, action: &str, payload: &Value) -> Result<(), String> {
    validate(version, action, Direction::Request, payload)
}

pub fn validate_response(version: Version, action: &str, payload: &Value) -> Result<(), String> {
    validate(version, action, Direction::Response, payload)
}

fn validate(
    version: Version,
    action: &str,
    direction: Direction,
    payload: &Value,
) -> Result<(), String> {
    let context = format!("{action} {}", direction.name());
    validator(version, action, direction)
        .map_err(|error| format!("{context}: {error}"))?
        .validate(payload)
        .map_err(|error| format!("{context} at \"{}\": {error}", error.instance_path()))
}

fn validator(
    version: Version,
    action: &str,
    direction: Direction,
) -> Result<Arc<Validator>, String> {
    // A panic while the lock is held cannot leave the map half written.
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    let key = (version, action.to_owned(), direction);
    if let Some(validator) = cache.get(&key) {
        return Ok(Arc::clone(validator));
    }
    let validator = Arc::new(load(version, action, direction)?);
    cache.insert(key, Arc::clone(&validator));
    Ok(validator)
}

fn load(version: Version, action: &str, direction: Direction) -> Result<Validator, String> {
    let folder = Path::new(SCHEMAS).join(match version {
        Version::V16 => "v16",
        Version::V201 => "v201",
    });
    assert!(
        folder.is_dir(),
        "no OCPP schemas in {}, run scripts/fetch-ocpp-schemas.sh",
        folder.display()
    );
    // The action comes off the wire and becomes part of a path.
    if !action.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return Err("unknown action".to_owned());
    }
    let file = folder.join(format!("{action}{}.json", direction.suffix(version)));
    let text = fs::read_to_string(file).map_err(|error| format!("no schema: {error}"))?;
    let schema: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|error| format!("unreadable schema: {error}"))?;
    jsonschema::options()
        .should_validate_formats(true)
        .build(&schema)
        .map_err(|error| format!("invalid schema: {error}"))
}

/// Which end of the connection sent a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Side {
    Station,
    Csms,
}

impl Side {
    const fn peer(self) -> Self {
        match self {
            Self::Station => Self::Csms,
            Self::Csms => Self::Station,
        }
    }
}

/// Checks a conversation frame by frame.
#[derive(Debug)]
pub struct Transcript {
    version: Version,
    /// Unanswered calls, keyed by the caller because each side numbers its own.
    pending: HashMap<(Side, String), String>,
}

impl Transcript {
    pub fn new(version: Version) -> Self {
        Self {
            version,
            pending: HashMap::new(),
        }
    }

    pub fn record(&mut self, side: Side, text: &str) -> Result<(), String> {
        let frame = Frame::parse(text).map_err(|error| format!("broken frame: {error}"))?;
        match frame {
            Frame::Call(call) => {
                // Remembered even if invalid, so that the CALLERROR answering it is accepted.
                self.pending.insert((side, call.id), call.action.clone());
                validate_request(self.version, &call.action, &value(call.payload.get())?)
            }
            Frame::Result { id, payload } => {
                let action = self.answered(side, id)?;
                validate_response(self.version, &action, &value(payload.get())?)
            }
            Frame::Error { id, code, .. } => {
                let action = self.answered(side, id)?;
                let known = ERROR_CODES
                    .iter()
                    .any(|known| known.as_str(self.version) == code);
                if known {
                    Ok(())
                } else {
                    Err(format!(
                        "{action} error at \"/2\": {code:?} is not an OCPP {} error code",
                        self.version
                    ))
                }
            }
        }
    }

    fn answered(&mut self, side: Side, id: String) -> Result<String, String> {
        let key = (side.peer(), id);
        self.pending
            .remove(&key)
            .ok_or_else(|| format!("answer to unknown message id {:?}", key.1))
    }
}

fn value(json: &str) -> Result<Value, String> {
    serde_json::from_str(json).map_err(|error| format!("unreadable payload: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEARTBEAT: &str = r#"[2,"1","Heartbeat",{}]"#;
    const HEARTBEAT_RESULT: &str = r#"[3,"1",{"currentTime":"2027-01-01T10:00:00Z"}]"#;

    #[test]
    fn an_answer_is_checked_against_the_action_of_its_call() {
        let mut transcript = Transcript::new(Version::V16);
        transcript.record(Side::Station, HEARTBEAT).unwrap();
        let error = transcript
            .record(Side::Csms, r#"[3,"1",{"currentTime":5}]"#)
            .unwrap_err();
        assert!(
            error.starts_with("Heartbeat response at \"/currentTime\":"),
            "{error}"
        );
    }

    #[test]
    fn answers_to_unknown_ids_are_rejected() {
        let mut transcript = Transcript::new(Version::V201);
        assert!(transcript.record(Side::Csms, HEARTBEAT_RESULT).is_err());

        transcript.record(Side::Station, HEARTBEAT).unwrap();
        // The caller cannot answer its own call.
        assert!(transcript.record(Side::Station, HEARTBEAT_RESULT).is_err());
        transcript.record(Side::Csms, HEARTBEAT_RESULT).unwrap();
        assert!(transcript.record(Side::Csms, HEARTBEAT_RESULT).is_err());
    }

    #[test]
    fn both_sides_number_their_calls_independently() {
        let mut transcript = Transcript::new(Version::V16);
        let reset = r#"[2,"1","Reset",{"type":"Soft"}]"#;
        transcript.record(Side::Station, HEARTBEAT).unwrap();
        transcript.record(Side::Csms, reset).unwrap();
        transcript
            .record(Side::Station, r#"[3,"1",{"status":"Accepted"}]"#)
            .unwrap();
        transcript.record(Side::Csms, HEARTBEAT_RESULT).unwrap();
    }

    #[test]
    fn error_codes_must_belong_to_the_version() {
        for (version, valid, invalid) in [
            (Version::V16, "FormationViolation", "FormatViolation"),
            (Version::V201, "FormatViolation", "FormationViolation"),
        ] {
            let mut transcript = Transcript::new(version);
            for (code, accepted) in [(valid, true), (invalid, false)] {
                transcript.record(Side::Station, HEARTBEAT).unwrap();
                let answer = format!(r#"[4,"1","{code}","",{{}}]"#);
                let result = transcript.record(Side::Csms, &answer);
                assert_eq!(result.is_ok(), accepted, "{version} {code}");
            }
        }
    }

    #[test]
    fn a_rejected_call_can_still_be_answered_with_an_error() {
        let mut transcript = Transcript::new(Version::V201);
        let error = transcript
            .record(Side::Station, r#"[2,"7","Reboot",{}]"#)
            .unwrap_err();
        assert!(error.starts_with("Reboot request:"), "{error}");
        transcript
            .record(Side::Csms, r#"[4,"7","NotImplemented","",{}]"#)
            .unwrap();
    }
}
