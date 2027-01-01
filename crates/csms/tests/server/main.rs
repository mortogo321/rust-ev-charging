//! The server against a real PostgreSQL, with stations that say exactly what a test wants.
//!
//! Needs `DATABASE_URL`, and the schemas from `scripts/fetch-ocpp-schemas.sh`.

// Clippy only exempts `#[test]` functions, not the helpers around them.
#![allow(clippy::unwrap_used)]

mod api;
mod balancing;
mod commands;
mod connections;
mod db;
mod nodes;
mod process;
mod sessions;
mod support;
mod v16;
mod v201;
mod webhooks;
