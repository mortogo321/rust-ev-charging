//! The side of the server that talks to charging stations.
//!
//! Every station holds a WebSocket to one node, served by one task. Whatever it reports is stored
//! before it is acknowledged, and only while that connection still speaks for the station: see
//! [`presence`].

mod auth;
mod link;
mod listener;
mod meters;
mod presence;
mod readings;
mod registry;
mod station;
mod v16;
mod v201;

use std::sync::Arc;

use axum::{
    Router,
    extract::{ConnectInfo, Path, State, WebSocketUpgrade},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::any,
};
use ocpp::{CallError, Version};

pub use self::{
    auth::{Key, hash_key, is_identity},
    listener::{Listener, Peer, tls},
    meters::Meters,
    registry::Registry,
};
pub(crate) use self::{
    meters::write as write_meters,
    presence::{end_connection, release},
};
use crate::App;

/// An OCPP 1.6 station may send every sample of a session along with its end.
const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
/// Most messages are far smaller, and every connection keeps its buffers.
const BUFFER_BYTES: usize = 4 * 1024;

/// Why a message from a station was not processed.
#[derive(Debug, thiserror::Error)]
enum Error {
    /// The message is at fault, and the station is told how.
    #[error(transparent)]
    Refused(#[from] CallError),
    /// The station has connected again, was disabled, or its node was given up.
    #[error("the connection no longer speaks for its station")]
    Fenced,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// Where stations connect. Needs [`Peer`] as connection info.
pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/ocpp/{identity}", any(connect))
        .with_state(app)
}

async fn connect(
    State(app): State<Arc<App>>,
    Path(identity): Path<String>,
    ConnectInfo(peer): ConnectInfo<Peer>,
    headers: HeaderMap,
    mut socket: WebSocketUpgrade,
) -> Response {
    // Taken before the check, so that a shutdown never overlooks a connection.
    let tracked = app.links.token();
    if app.shutdown.is_cancelled() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let admission = match auth::authenticate(&app, &identity, &peer, &headers).await {
        Ok(admission) => admission,
        Err(refusal) => return refusal.into_response(),
    };

    let offered = socket
        .requested_protocols()
        .filter_map(|value| value.to_str().ok());
    let version = Version::negotiate(offered);
    if let Some(version) = version {
        socket.set_selected_protocol(HeaderValue::from_static(version.subprotocol()));
    }
    socket
        .read_buffer_size(BUFFER_BYTES)
        .write_buffer_size(0)
        .max_message_size(MAX_MESSAGE_BYTES)
        .max_frame_size(MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            match version {
                Some(version) => link::run(app, socket, admission, identity, version).await,
                // OCPP-J wants the handshake completed first.
                None => link::refuse(socket, "no common OCPP version").await,
            }
            drop(tracked);
        })
}
