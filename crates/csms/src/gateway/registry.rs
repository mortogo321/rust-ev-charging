//! The stations that are connected to this node.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Default)]
pub struct Registry {
    links: Mutex<HashMap<Uuid, Entry>>,
}

struct Entry {
    epoch: i64,
    signals: Arc<Signals>,
}

/// What the rest of the server tells a connection.
#[derive(Default)]
pub(super) struct Signals {
    /// A command may be waiting.
    pub wake: Notify,
    /// The connection has lost its station.
    pub close: CancellationToken,
}

impl Registry {
    /// Adds a connection until the result is dropped, and closes an older one of the same station.
    pub(super) fn register(&self, station: Uuid, epoch: i64) -> Registration<'_> {
        let signals = Arc::new(Signals::default());
        let mut links = self.links();
        match links.get(&station) {
            // Two connections were accepted at the same time, and this one came first.
            Some(newer) if newer.epoch > epoch => signals.close.cancel(),
            older => {
                if let Some(older) = older {
                    older.signals.close.cancel();
                }
                let signals = signals.clone();
                links.insert(station, Entry { epoch, signals });
            }
        }
        count(&links);
        Registration {
            registry: self,
            station,
            epoch,
            signals,
        }
    }

    /// Makes a station's connection look for commands, if this node has it.
    pub(crate) fn wake(&self, station: Uuid) {
        if let Some(link) = self.links().get(&station) {
            link.signals.wake.notify_one();
        }
    }

    pub(crate) fn wake_all(&self) {
        for link in self.links().values() {
            link.signals.wake.notify_one();
        }
    }

    /// Closes a connection that has lost its station without noticing.
    pub(crate) fn close(&self, station: Uuid, epoch: i64) {
        if let Some(link) = self.links().get(&station)
            && link.epoch == epoch
        {
            link.signals.close.cancel();
        }
    }

    pub(crate) fn close_all(&self) {
        for link in self.links().values() {
            link.signals.close.cancel();
        }
    }

    /// The station and the epoch of every connection.
    pub(crate) fn held(&self) -> Vec<(Uuid, i64)> {
        let links = self.links();
        links.iter().map(|(id, link)| (*id, link.epoch)).collect()
    }

    pub(crate) fn holds(&self, station: Uuid, epoch: i64) -> bool {
        self.links()
            .get(&station)
            .is_some_and(|link| link.epoch == epoch)
    }

    fn links(&self) -> MutexGuard<'_, HashMap<Uuid, Entry>> {
        self.links.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn count(links: &HashMap<Uuid, Entry>) {
    #[expect(clippy::cast_precision_loss, reason = "never that many")]
    metrics::gauge!("csms_stations_connected").set(links.len() as f64);
}

pub(super) struct Registration<'a> {
    registry: &'a Registry,
    station: Uuid,
    epoch: i64,
    pub signals: Arc<Signals>,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        let mut links = self.registry.links();
        if links
            .get(&self.station)
            .is_some_and(|link| link.epoch == self.epoch)
        {
            links.remove(&self.station);
        }
        count(&links);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_connection_of_a_station_wins_in_either_order() {
        let registry = Registry::default();
        let station = Uuid::now_v7();

        let first = registry.register(station, 1);
        let third = registry.register(station, 3);
        let second = registry.register(station, 2);
        assert!(first.signals.close.is_cancelled());
        assert!(second.signals.close.is_cancelled());
        assert!(!third.signals.close.is_cancelled());

        drop((first, second));
        assert!(registry.holds(station, 3));
        drop(third);
        assert!(!registry.holds(station, 3));
    }
}
