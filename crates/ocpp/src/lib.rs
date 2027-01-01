//! OCPP-J, the JSON-over-WebSocket protocol between charging stations and their management system.
//!
//! This crate is pure data: RPC framing ([`Frame`]), the typed message subset the platform speaks
//! ([`v16`], [`v201`]) and version negotiation ([`Version`]). It does no I/O, so the server and the
//! station simulator share it and cannot drift apart.
//!
//! # Differences from the official schemas
//!
//! Reading is more lenient: unknown properties are ignored, `null` counts as absent, [`Open`] fields
//! take unfamiliar values, item counts and numeric ranges are not checked, and an array passes for an
//! object when its items fit the fields in order. It is stricter about integers: `1.0` is refused,
//! which the 2.0.1 schemas allow, and so are negative counters and EVSE or connector ids.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

mod action;
mod error;
mod frame;
mod open;
mod text;
mod timestamp;
pub mod v16;
pub mod v201;
mod version;

#[cfg(feature = "schema")]
pub mod schema;

pub use action::{Action, Empty};
pub use error::{CallError, ErrorCode};
pub use frame::{Call, Frame, FrameError, decode_result, encode_call, encode_error, encode_result};
pub use open::Open;
pub use text::{Text, TooLong};
pub use timestamp::Timestamp;
pub use version::Version;

/// Runs the example in the README as a test.
#[cfg(doctest)]
#[doc = include_str!("../../../README.md")]
struct Readme;
