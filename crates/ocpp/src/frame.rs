use alloc::{
    borrow::ToOwned,
    boxed::Box,
    string::{String, ToString},
    vec::Vec,
};

use serde::{Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;

use crate::{Action, CallError, ErrorCode, Version};

const CALL: i64 = 2;
const CALL_RESULT: i64 = 3;
const CALL_ERROR: i64 = 4;

/// The longest message id the specification allows.
const MAX_MESSAGE_ID: usize = 36;

/// What to answer with when the message id of a broken frame cannot be read (OCPP 2.0.1, part 4). An
/// id that is only too long is readable, and the sender needs it back to match the answer.
const UNKNOWN_MESSAGE_ID: &str = "-1";

/// An OCPP-J message: a JSON array whose first element says what the rest means.
#[derive(Debug)]
pub enum Frame {
    Call(Call),
    Result {
        id: String,
        payload: Box<RawValue>,
    },
    Error {
        id: String,
        code: String,
        description: String,
    },
}

/// A request from the other side. The payload stays unparsed until the action is known.
#[derive(Debug)]
pub struct Call {
    pub id: String,
    pub action: String,
    pub payload: Box<RawValue>,
}

impl Call {
    pub fn decode<A: Action>(&self) -> Result<A::Request, CallError> {
        debug_assert_eq!(self.action, A::NAME);
        decode(&self.payload)
    }
}

/// A frame that could not be read, with enough context to answer it.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{error}")]
pub struct FrameError {
    pub id: String,
    pub error: CallError,
}

impl FrameError {
    fn new(id: Option<&str>, code: ErrorCode, description: &str) -> Self {
        Self {
            id: id.unwrap_or(UNKNOWN_MESSAGE_ID).to_owned(),
            error: CallError::new(code, description),
        }
    }
}

impl Frame {
    pub fn parse(text: &str) -> Result<Self, FrameError> {
        let parts: Vec<&RawValue> = serde_json::from_str(text).map_err(|_| {
            FrameError::new(
                None,
                ErrorCode::RpcFrameworkError,
                "message is not a JSON array",
            )
        })?;

        let id = parts
            .get(1)
            .and_then(|raw| string(raw))
            .filter(|id| !id.is_empty());
        let broken =
            |description| FrameError::new(id.as_deref(), ErrorCode::RpcFrameworkError, description);

        let kind = parts
            .first()
            .and_then(|raw| serde_json::from_str(raw.get()).ok())
            .ok_or_else(|| broken("message type must be an integer"))?;
        if !matches!(kind, CALL | CALL_RESULT | CALL_ERROR) {
            return Err(FrameError::new(
                id.as_deref(),
                ErrorCode::MessageTypeNotSupported,
                "unknown message type",
            ));
        }
        let id = id
            .clone()
            .filter(|id| id.chars().count() <= MAX_MESSAGE_ID)
            .ok_or_else(|| broken("message id must be a string of 1 to 36 characters"))?;

        match (kind, parts.as_slice()) {
            (CALL, [_, _, action, payload]) => Ok(Self::Call(Call {
                id,
                action: string(action).ok_or_else(|| broken("action must be a string"))?,
                payload: object(payload).ok_or_else(|| broken("payload must be an object"))?,
            })),
            (CALL_RESULT, [_, _, payload]) => Ok(Self::Result {
                id,
                payload: object(payload).ok_or_else(|| broken("payload must be an object"))?,
            }),
            // Details are optional in practice: some stations leave the last element out.
            (CALL_ERROR, [_, _, code, rest @ ..]) => Ok(Self::Error {
                id,
                code: string(code).ok_or_else(|| broken("error code must be a string"))?,
                description: rest.first().and_then(|raw| string(raw)).unwrap_or_default(),
            }),
            _ => Err(broken("wrong number of elements")),
        }
    }
}

pub fn decode_result<A: Action>(payload: &RawValue) -> Result<A::Response, CallError> {
    decode(payload)
}

/// Parses a payload, naming the offending field when it does not fit.
fn decode<T: DeserializeOwned>(payload: &RawValue) -> Result<T, CallError> {
    let mut deserializer = serde_json::Deserializer::from_str(payload.get());
    serde_path_to_error::deserialize(&mut deserializer).map_err(|error| {
        let message = error.inner().to_string();
        CallError::new(
            violation(&message),
            format_args!("{}: {message}", error.path()),
        )
    })
}

/// Which rule a payload breaks. `serde_json` tells the cases apart only in its message, so the
/// conformance tests check the code of every case for every field.
fn violation(message: &str) -> ErrorCode {
    if message.starts_with("missing field") {
        ErrorCode::OccurrenceConstraintViolation
    } else if message.starts_with("invalid type") || message.starts_with("expected value") {
        // The second is its wording for an enum that is not a string.
        ErrorCode::TypeConstraintViolation
    } else {
        ErrorCode::PropertyConstraintViolation
    }
}

pub fn encode_call<A: Action>(id: &str, request: &A::Request) -> String {
    encode(&(CALL, id, A::NAME, request))
}

pub fn encode_result<A: Action>(id: &str, response: &A::Response) -> String {
    encode(&(CALL_RESULT, id, response))
}

pub fn encode_error(version: Version, id: &str, error: &CallError) -> String {
    encode(&(
        CALL_ERROR,
        id,
        error.code.as_str(version),
        &error.description,
        &error.details,
    ))
}

fn encode(frame: &impl Serialize) -> String {
    serde_json::to_string(frame).expect("OCPP payloads only have string keys")
}

fn string(raw: &RawValue) -> Option<String> {
    serde_json::from_str(raw.get()).ok()
}

/// OCPP prefers `{}` for an empty payload but allows `null`.
fn object(raw: &RawValue) -> Option<Box<RawValue>> {
    match raw.get() {
        "null" => RawValue::from_string("{}".to_owned()).ok(),
        text => text.starts_with('{').then(|| raw.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;
    use crate::v16;

    #[test]
    fn round_trips_a_call() {
        let request = v16::HeartbeatRequest {};
        let text = encode_call::<v16::Heartbeat>("42", &request);
        assert_eq!(text, r#"[2,"42","Heartbeat",{}]"#);

        let Frame::Call(call) = Frame::parse(&text).unwrap() else {
            panic!("not a call");
        };
        assert_eq!(
            (call.id.as_str(), call.action.as_str()),
            ("42", "Heartbeat")
        );
        assert!(call.decode::<v16::Heartbeat>().is_ok());
    }

    #[test]
    fn errors_use_the_spelling_of_each_version() {
        let error = CallError::new(ErrorCode::FormatViolation, "bad");
        assert_eq!(
            encode_error(Version::V16, "1", &error),
            r#"[4,"1","FormationViolation","bad",{}]"#
        );
        assert_eq!(
            encode_error(Version::V201, "1", &error),
            r#"[4,"1","FormatViolation","bad",{}]"#
        );
    }

    #[test]
    fn broken_frames_keep_the_message_id_when_it_is_readable() {
        let cases = [
            ("not json", "-1"),
            (r#"{"a":1}"#, "-1"),
            ("[]", "-1"),
            (r#"[2]"#, "-1"),
            (r#"[2,7,"Heartbeat",{}]"#, "-1"),
            (r#"[2,"","Heartbeat",{}]"#, "-1"),
            (r#"[2,"a","Heartbeat"]"#, "a"),
            (r#"[2,"a","Heartbeat",[]]"#, "a"),
            (r#"[2,"a",5,{}]"#, "a"),
            (r#"[9,"a",{}]"#, "a"),
            (r#"[3,"a","text"]"#, "a"),
        ];
        for (text, id) in cases {
            assert_eq!(Frame::parse(text).unwrap_err().id, id, "{text}");
        }

        let long = "x".repeat(MAX_MESSAGE_ID + 1);
        let text = format!(r#"[2,"{long}","Heartbeat",{{}}]"#);
        assert_eq!(Frame::parse(&text).unwrap_err().id, long);
    }

    #[test]
    fn unknown_message_types_are_reported_as_such() {
        for (kind, code) in [
            ("5", ErrorCode::MessageTypeNotSupported),
            ("256", ErrorCode::MessageTypeNotSupported),
            ("-1", ErrorCode::MessageTypeNotSupported),
            (r#""2""#, ErrorCode::RpcFrameworkError),
        ] {
            let error = Frame::parse(&format!(r#"[{kind},"a",{{}}]"#)).unwrap_err();
            assert_eq!(error.error.code, code, "{kind}");
        }
    }

    #[test]
    fn null_counts_as_an_empty_payload() {
        let Ok(Frame::Call(call)) = Frame::parse(r#"[2,"1","Heartbeat",null]"#) else {
            panic!("not a call");
        };
        assert!(call.decode::<v16::Heartbeat>().is_ok());

        let Ok(Frame::Result { payload, .. }) = Frame::parse(r#"[3,"1",null]"#) else {
            panic!("not a result");
        };
        assert!(decode_result::<v16::MeterValues>(&payload).is_ok());
    }

    #[test]
    fn decoding_names_the_field_that_does_not_fit() {
        let payload = json!({"connectorId": 1, "idTag": "ABC", "meterStart": "zero"});
        let call = Call {
            id: "1".into(),
            action: "StartTransaction".into(),
            payload: serde_json::value::to_raw_value(&payload).unwrap(),
        };
        let error = call.decode::<v16::StartTransaction>().unwrap_err();
        assert_eq!(error.code, ErrorCode::TypeConstraintViolation);
        assert!(
            error.description.starts_with("meterStart:"),
            "{}",
            error.description
        );
    }

    proptest! {
        /// Whatever a station sends, parsing answers instead of panicking.
        #[test]
        fn parsing_never_panics(text in ".{0,200}") {
            let _ = Frame::parse(&text);
        }

        #[test]
        fn parsing_json_arrays_never_panics(
            kind in 0u8..10,
            id in "[a-z0-9-]{0,40}",
            action in "[A-Za-z]{0,30}",
            depth in 0usize..5,
        ) {
            let mut frame = vec![json!(kind), json!(id), json!(action), json!({}), json!({})];
            frame.truncate(depth);
            let _ = Frame::parse(&serde_json::to_string(&frame).unwrap());
        }
    }
}
