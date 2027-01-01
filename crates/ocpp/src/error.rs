use alloc::string::{String, ToString};
use core::fmt;

use serde_json::{Value, json};

use crate::Version;

/// RPC error codes, named after OCPP 2.0.1. [`ErrorCode::as_str`] gives the spelling each version
/// expects, including the misspelling that OCPP 1.6 standardised.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    FormatViolation,
    GenericError,
    InternalError,
    MessageTypeNotSupported,
    NotImplemented,
    NotSupported,
    OccurrenceConstraintViolation,
    PropertyConstraintViolation,
    ProtocolError,
    RpcFrameworkError,
    SecurityError,
    TypeConstraintViolation,
}

impl ErrorCode {
    pub const fn as_str(self, version: Version) -> &'static str {
        match (self, version) {
            (Self::FormatViolation, Version::V16) => "FormationViolation",
            (Self::FormatViolation, Version::V201) => "FormatViolation",
            (Self::OccurrenceConstraintViolation, Version::V16) => "OccurenceConstraintViolation",
            (Self::OccurrenceConstraintViolation, Version::V201) => "OccurrenceConstraintViolation",
            // OCPP 1.6 has no codes of its own for broken framing.
            (Self::MessageTypeNotSupported | Self::RpcFrameworkError, Version::V16) => {
                "ProtocolError"
            }
            (Self::MessageTypeNotSupported, Version::V201) => "MessageTypeNotSupported",
            (Self::RpcFrameworkError, Version::V201) => "RpcFrameworkError",
            (Self::GenericError, _) => "GenericError",
            (Self::InternalError, _) => "InternalError",
            (Self::NotImplemented, _) => "NotImplemented",
            (Self::NotSupported, _) => "NotSupported",
            (Self::PropertyConstraintViolation, _) => "PropertyConstraintViolation",
            (Self::ProtocolError, _) => "ProtocolError",
            (Self::SecurityError, _) => "SecurityError",
            (Self::TypeConstraintViolation, _) => "TypeConstraintViolation",
        }
    }
}

/// The payload of a CALLERROR.
#[derive(Debug, Clone, PartialEq)]
pub struct CallError {
    pub code: ErrorCode,
    pub description: String,
    pub details: Value,
}

impl CallError {
    /// The specification caps descriptions at 255 characters.
    const MAX_DESCRIPTION: usize = 255;

    pub fn new(code: ErrorCode, description: impl fmt::Display) -> Self {
        Self {
            code,
            description: description
                .to_string()
                .chars()
                .take(Self::MAX_DESCRIPTION)
                .collect(),
            details: json!({}),
        }
    }

    pub fn not_implemented(action: &str) -> Self {
        Self::new(
            ErrorCode::NotImplemented,
            format_args!("action {action} is not implemented"),
        )
    }

    pub fn internal() -> Self {
        Self::new(ErrorCode::InternalError, "internal error, retry later")
    }
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.code, self.description)
    }
}

impl core::error::Error for CallError {}
