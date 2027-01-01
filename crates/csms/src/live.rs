//! Change hints, between nodes and towards browsers.
//!
//! A hint only says which records changed; whoever cares reads them again. Losing one is harmless,
//! so hints travel outside the transactions that cause them. That is deliberate: PostgreSQL commits
//! transactions that call `NOTIFY` one at a time.

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};
use sqlx::postgres::PgListener;
use tokio::{
    sync::{broadcast, mpsc},
    time::sleep,
};
use uuid::Uuid;

use crate::App;

/// Wakes the node that holds a station. The payload is the station id.
pub const COMMANDS_CHANNEL: &str = "commands";
const LIVE_CHANNEL: &str = "live";

/// PostgreSQL limits a payload to 8000 bytes, and an id takes 39 of them.
const MAX_IDS: usize = 180;
const PENDING_CHANGES: usize = 4096;
const PENDING_HINTS: usize = 256;
/// Collects changes for this long, so that a burst becomes one notification.
const PUBLISH_INTERVAL: Duration = Duration::from_millis(250);
const RECONNECT_DELAY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Site(Uuid),
    Station(Uuid),
    Session(Uuid),
}

/// The records that changed since the last hint.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(default)]
pub struct Hint {
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub sites: BTreeSet<Uuid>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub stations: BTreeSet<Uuid>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub sessions: BTreeSet<Uuid>,
}

impl FromIterator<Change> for Hint {
    fn from_iter<I: IntoIterator<Item = Change>>(changes: I) -> Self {
        let mut hint = Self::default();
        for change in changes {
            match change {
                Change::Site(id) => hint.sites.insert(id),
                Change::Station(id) => hint.stations.insert(id),
                Change::Session(id) => hint.sessions.insert(id),
            };
        }
        hint
    }
}

#[derive(Debug, Clone)]
pub enum Update {
    Hint(Arc<Hint>),
    /// Hints were lost. Everything shown may be out of date.
    Resync,
}

pub struct Live {
    changes: mpsc::Sender<Change>,
    updates: broadcast::Sender<Update>,
}

impl Live {
    pub(crate) fn new() -> (Self, mpsc::Receiver<Change>) {
        let (changes, receiver) = mpsc::channel(PENDING_CHANGES);
        let (updates, _) = broadcast::channel(PENDING_HINTS);
        (Self { changes, updates }, receiver)
    }

    /// Announces a change. Call it after the commit, or readers fetch the old state.
    pub fn changed(&self, change: Change) {
        // A full queue drops the hint instead of slowing a station down.
        let _ = self.changes.try_send(change);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Update> {
        self.updates.subscribe()
    }
}

/// Sends the changes of this node to all nodes, including itself.
pub(crate) async fn publish(app: Arc<App>, mut changes: mpsc::Receiver<Change>) {
    let mut batch = Vec::with_capacity(MAX_IDS);
    loop {
        tokio::select! {
            // In this order, so that the last changes still go out when the server stops.
            biased;
            _ = changes.recv_many(&mut batch, MAX_IDS) => {}
            () = app.links.wait() => return,
        }
        let more = batch.len() == MAX_IDS;
        let hint: Hint = batch.drain(..).collect();
        let payload = serde_json::to_string(&hint).expect("ids always serialise");
        if let Err(error) = sqlx::query!("SELECT pg_notify($1, $2)", LIVE_CHANNEL, payload)
            .execute(&app.db)
            .await
        {
            tracing::warn!(%error, "change hint was not published");
        }
        if !more {
            sleep(PUBLISH_INTERVAL).await;
        }
    }
}

/// Receives the notifications of all nodes.
pub(crate) async fn listen(app: Arc<App>) {
    while !app.shutdown.is_cancelled() {
        tokio::select! {
            () = app.shutdown.cancelled() => return,
            result = receive(&app) => if let Err(error) = result {
                tracing::warn!(%error, "notification listener failed, reconnecting");
            },
        }
        // Whatever was sent in between is gone.
        app.stations.wake_all();
        let _ = app.live.updates.send(Update::Resync);
        sleep(RECONNECT_DELAY).await;
    }
}

/// Runs until the connection is lost.
async fn receive(app: &App) -> sqlx::Result<()> {
    let mut listener = PgListener::connect_with(&app.db).await?;
    listener
        .listen_all([COMMANDS_CHANNEL, LIVE_CHANNEL])
        .await?;
    // A command may have been queued before the channel was open.
    app.stations.wake_all();
    while let Some(notification) = listener.try_recv().await? {
        let payload = notification.payload();
        if notification.channel() == COMMANDS_CHANNEL {
            if let Ok(station) = payload.parse() {
                app.stations.wake(station);
            }
        } else if let Ok(hint) = serde_json::from_str(payload) {
            // An error only means that nobody is watching.
            let _ = app.live.updates.send(Update::Hint(Arc::new(hint)));
        }
    }
    Ok(())
}
