//! One station's WebSocket.
//!
//! Each station has one task, which handles one message at a time and in order. OCPP allows both
//! sides one open request, so the station waits for our answer and we wait for its.

use std::{borrow::Cow, convert::Infallible, pin::pin, sync::Arc, time::Duration};

use axum::{
    body::Bytes,
    extract::ws::{CloseFrame, Message, WebSocket, close_code},
};
use ocpp::{Call, CallError, ErrorCode, Frame, Version, encode_error};
use serde_json::json;
use tokio::time::{
    Instant, MissedTickBehavior, interval_at, sleep, sleep_until, timeout, timeout_at,
};
use tracing::Instrument;
use uuid::Uuid;

use super::{
    Error,
    auth::Admission,
    presence::{self, Presence},
    registry::Signals,
    v16, v201,
};
use crate::{
    App,
    commands::{self, Command, Outcome, State},
    live::Change,
};

const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// Why a connection ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// The station closed it, or it broke.
    Gone,
    Silent,
    /// Another connection has the station, or the station was disabled.
    Fenced,
    /// This server stops.
    Restart,
    /// The database failed at a point where the connection cannot just go on.
    Failed,
}

impl Ending {
    const fn frame(self) -> Option<(u16, &'static str)> {
        match self {
            Self::Gone => None,
            Self::Silent => Some((close_code::AWAY, "no sign of life")),
            Self::Fenced => Some((close_code::POLICY, "replaced or disabled")),
            Self::Restart => Some((close_code::RESTART, "server restart")),
            Self::Failed => Some((close_code::ERROR, "internal error, retry later")),
        }
    }
}

struct Link {
    presence: Presence,
    identity: String,
    version: Version,
    socket: WebSocket,
    /// Whether the station takes commands yet.
    greeted: bool,
    pending: Option<Pending>,
}

/// A command that waits for the station's answer.
struct Pending {
    id: Uuid,
    message_id: String,
    command: Command,
    deadline: Instant,
}

/// Serves a station until its connection ends.
pub(super) async fn run(
    app: Arc<App>,
    socket: WebSocket,
    admission: Admission,
    identity: String,
    version: Version,
) {
    let presence = match Presence::claim(app.clone(), admission, version).await {
        Ok(Some(presence)) => presence,
        Ok(None) => return close(socket, Ending::Fenced).await,
        Err(error) => {
            tracing::error!(identity, %error, "station could not be taken over");
            return close(socket, Ending::Failed).await;
        }
    };
    tracing::info!(identity, %version, "station connected");

    let Presence { station, epoch, .. } = presence;
    let registration = app.stations.register(station, epoch);
    let mut link = Link {
        presence,
        identity,
        version,
        socket,
        greeted: false,
        pending: None,
    };
    let Err(ending) = link.serve(&registration.signals).await;
    tracing::info!(link.identity, ?ending, "station disconnected");
    if let Err(error) = presence::release(&app, station, epoch).await {
        tracing::warn!(link.identity, %error, "station not released yet, the node will try again");
    }
    drop(registration);
    close(link.socket, ending).await;
}

/// Ends a connection that has not become a station's.
pub(super) async fn refuse(mut socket: WebSocket, reason: &'static str) {
    send_close(&mut socket, close_code::NORMAL, reason).await;
}

async fn close(mut socket: WebSocket, ending: Ending) {
    if let Some((code, reason)) = ending.frame() {
        send_close(&mut socket, code, reason).await;
    }
}

async fn send_close(socket: &mut WebSocket, code: u16, reason: &'static str) {
    let reason = reason.into();
    let message = Message::Close(Some(CloseFrame { code, reason }));
    let _ = timeout(SEND_TIMEOUT, socket.send(message)).await;
}

impl Link {
    async fn serve(&mut self, signals: &Signals) -> Result<Infallible, Ending> {
        let app = self.presence.app.clone();
        let timing = app.timing;
        let mut leave = pin!(async {
            app.shutdown.cancelled().await;
            // Spread out, or every station would knock at the other nodes in the same moment.
            sleep(timing.drain.mul_f64(rand::random())).await;
        });
        let mut ping = interval_at(Instant::now() + timing.ping, timing.ping);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let max_silence = timing.ping * 5 / 2;
        let mut heard_at = Instant::now();
        // A station that has booted refuses commands until its BootNotification is answered. One that
        // has only reconnected may have nothing to say, so the wait ends by itself.
        let mut greeting = pin!(sleep(timing.greeting));

        loop {
            let deadline = self.pending.as_ref().map(|pending| pending.deadline);
            tokio::select! {
                () = signals.close.cancelled() => return Err(Ending::Fenced),
                () = &mut leave => return Err(Ending::Restart),
                received = timeout_at(heard_at + max_silence, self.socket.recv()) => {
                    let message = match received {
                        Ok(Some(Ok(message))) => message,
                        Ok(Some(Err(error))) => {
                            tracing::debug!(self.identity, %error, "connection broke");
                            return Err(Ending::Gone);
                        }
                        Ok(None) => return Err(Ending::Gone),
                        Err(_) => return Err(Ending::Silent),
                    };
                    heard_at = Instant::now();
                    if let Message::Text(text) = message {
                        self.receive(&text, signals).await?;
                        self.end_greeting(signals);
                    }
                }
                () = &mut greeting, if !self.greeted => self.end_greeting(signals),
                () = signals.wake.notified() => self.wake(signals).await?,
                () = sleep_until(deadline.unwrap_or(heard_at)), if deadline.is_some() => {
                    self.settle(Outcome::Lost("the station did not answer"), signals).await?;
                }
                _ = ping.tick() => self.send(Message::Ping(Bytes::new())).await?,
            }
        }
    }

    async fn receive(&mut self, text: &str, signals: &Signals) -> Result<(), Ending> {
        let waiting_for = self.pending.as_ref().map(|pending| &*pending.message_id);
        let outcome = match Frame::parse(&without_nul(text)) {
            Ok(Frame::Call(call)) => {
                let answer = self.answer(&call).await?;
                return self.send(Message::text(answer)).await;
            }
            Ok(Frame::Result { id, payload }) if waiting_for == Some(&*id) => {
                let pending = self.pending.as_ref().expect("its id was just compared");
                match self.version {
                    Version::V16 => v16::outcome(&pending.command, &payload),
                    Version::V201 => v201::outcome(&pending.command, &payload),
                }
            }
            Ok(Frame::Error {
                id,
                code,
                description,
            }) if waiting_for == Some(&*id) => {
                Outcome::Rejected(json!({ "error": code, "description": description }))
            }
            // Nobody waits for it any more, or nobody ever did.
            Ok(Frame::Result { id, .. } | Frame::Error { id, .. }) => {
                tracing::debug!(self.identity, id, "unexpected answer");
                return Ok(());
            }
            Err(broken) if waiting_for == Some(&*broken.id) => Outcome::UNREADABLE,
            Err(broken) => {
                tracing::warn!(self.identity, error = %broken, "unreadable message");
                let answer = encode_error(self.version, &broken.id, &broken.error);
                return self.send(Message::text(answer)).await;
            }
        };
        self.settle(outcome, signals).await
    }

    /// Handles a request of the station and returns what to send back.
    ///
    /// Borrows mutably, like [`Self::take_command`], because threads cannot share a WebSocket.
    async fn answer(&mut self, call: &Call) -> Result<String, Ending> {
        let span = tracing::info_span!(
            parent: None,
            "station.request",
            station = self.identity,
            action = call.action,
        );
        let started = Instant::now();
        let result = async {
            match self.version {
                Version::V16 => v16::handle(&self.presence, call).await,
                Version::V201 => v201::handle(&self.presence, call).await,
            }
            .inspect_err(|error| match error {
                Error::Database(_) => tracing::error!(%error, "message not stored"),
                Error::Refused(_) => tracing::warn!(%error, "message refused"),
                Error::Fenced => {}
            })
        }
        .instrument(span)
        .await;

        let (answer, result) = match result {
            Ok(answer) => (answer, "ok"),
            Err(Error::Fenced) => return Err(Ending::Fenced),
            Err(Error::Refused(error)) => {
                let result = if error.code == ErrorCode::NotImplemented {
                    "not_implemented"
                } else {
                    "refused"
                };
                (encode_error(self.version, &call.id, &error), result)
            }
            // The station keeps what matters and sends it again.
            Err(Error::Database(_)) => {
                let error = CallError::internal();
                (encode_error(self.version, &call.id, &error), "failed")
            }
        };
        // Stations choose the name of an action, and every new label value is a new time series.
        let action = match result {
            "not_implemented" => "other".to_owned(),
            _ => call.action.clone(),
        };
        let version = self.version.subprotocol();
        metrics::histogram!(
            "csms_station_request_seconds",
            "version" => version, "action" => action, "result" => result
        )
        .record(started.elapsed());
        Ok(answer)
    }

    /// Lets commands through, beginning with those that were queued in the meantime.
    fn end_greeting(&mut self, signals: &Signals) {
        if !self.greeted {
            self.greeted = true;
            signals.wake.notify_one();
        }
    }

    /// Finds out what the wake-up was about: a command, or the end of this connection.
    async fn wake(&mut self, signals: &Signals) -> Result<(), Ending> {
        let next = if self.greeted && self.pending.is_none() {
            self.take_command().await
        } else {
            // A command has to wait, but a station that was disabled must not stay connected.
            self.presence.begin().await.map(|_| None)
        };
        match next {
            Ok(Some((pending, text))) => {
                self.pending = Some(pending);
                self.send(Message::text(text)).await
            }
            Ok(None) => Ok(()),
            Err(Error::Fenced) => Err(Ending::Fenced),
            Err(error) => {
                tracing::warn!(self.identity, %error, "could not look for commands");
                // Until then the station has to wait, but nothing it reports could be stored now.
                sleep(RETRY_DELAY).await;
                signals.wake.notify_one();
                Ok(())
            }
        }
    }

    /// Marks a command as sent before it is: if the connection breaks in between, the station may
    /// have received it.
    async fn take_command(&mut self) -> Result<Option<(Pending, String)>, Error> {
        loop {
            let mut tx = self.presence.begin().await?;
            let Some(claimed) = commands::claim(&mut tx, self.presence.station).await? else {
                return Ok(None);
            };
            let message_id = claimed.id.to_string();
            let request = match self.version {
                Version::V16 => v16::request(&message_id, &claimed.command),
                Version::V201 => v201::request(&message_id, &claimed.command),
            };
            let text = match request {
                Ok(text) => text,
                Err(reason) => {
                    let outcome = Outcome::Unsent(reason);
                    let limit =
                        commands::finish(&mut tx, claimed.id, State::Sent, &outcome).await?;
                    tx.commit().await?;
                    self.command_changed(limit);
                    continue;
                }
            };
            tx.commit().await?;
            self.command_changed(false);
            let pending = Pending {
                id: claimed.id,
                message_id,
                command: claimed.command,
                deadline: Instant::now() + self.presence.app.timing.answer,
            };
            return Ok(Some((pending, text)));
        }
    }

    /// Stores what became of the pending command and makes room for the next one.
    ///
    /// If that fails the connection ends, which settles the command as lost.
    async fn settle(&mut self, outcome: Outcome, signals: &Signals) -> Result<(), Ending> {
        let Some(pending) = self.pending.take() else {
            return Ok(());
        };
        let stored = async {
            let mut tx = self.presence.begin().await?;
            let limit = commands::finish(&mut tx, pending.id, State::Sent, &outcome).await?;
            tx.commit().await?;
            Ok(limit)
        };
        match stored.await {
            Ok(limit) => {
                self.command_changed(limit);
                signals.wake.notify_one();
                Ok(())
            }
            Err(Error::Fenced) => Err(Ending::Fenced),
            Err(error) => {
                tracing::error!(self.identity, command = %pending.id, %error, "answer not stored");
                Err(Ending::Failed)
            }
        }
    }

    fn command_changed(&self, limit_settled: bool) {
        let Presence {
            app, station, site, ..
        } = &self.presence;
        app.live.changed(Change::Station(*station));
        if limit_settled {
            app.balancer.request(*site);
        }
    }

    async fn send(&mut self, message: Message) -> Result<(), Ending> {
        match timeout(SEND_TIMEOUT, self.socket.send(message)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) | Err(_) => Err(Ending::Gone),
        }
    }
}

/// Drops NUL characters, which PostgreSQL has no way to store. The message would fail every time the
/// station repeats it. JSON can only contain them escaped.
fn without_nul(text: &str) -> Cow<'_, str> {
    const NUL: &str = r"\u0000";

    if !text.contains(NUL) {
        return text.into();
    }
    let mut clean = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('\\') {
        clean.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some(after) = rest.strip_prefix(NUL) {
            rest = after;
        } else {
            // With the escaped character, which may be another backslash.
            let end = rest
                .char_indices()
                .nth(2)
                .map_or(rest.len(), |(end, _)| end);
            clean.push_str(&rest[..end]);
            rest = &rest[end..];
        }
    }
    clean.push_str(rest);
    clean.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_escaped_nul_characters_are_dropped() {
        for (text, clean) in [
            (r#"["a\u0000b\u0000"]"#, r#"["ab"]"#),
            (r#"["\\u0000"]"#, r#"["\\u0000"]"#),
            (r#"["\\\u0000ก\n"]"#, r#"["\\ก\n"]"#),
            (r#"["\u00001"]"#, r#"["1"]"#),
            (r"\u0000\", r"\"),
        ] {
            assert_eq!(without_nul(text), clean, "{text}");
        }
    }
}
