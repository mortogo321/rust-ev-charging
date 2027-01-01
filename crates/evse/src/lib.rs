//! Safety core of an AC charging station with a fixed cable (IEC 61851-1, mode 3).
//!
//! [`Controller::step`] takes one set of measurements and decides what the
//! control pilot drives and whether the contactor may be closed. The crate has
//! no clock: the caller passes the time of each step.

#![no_std]

mod controller;
mod duty;
mod fault;
mod pilot;

pub use controller::{Config, Controller, Inputs, Outputs, PilotDrive, Request, State};
pub use duty::Duty;
pub use fault::Fault;
pub use pilot::{Pilot, PilotReading};

/// Milliseconds from a monotonic clock.
pub type Millis = u64;
