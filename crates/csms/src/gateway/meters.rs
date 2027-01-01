//! Stores meter values, which are most of what stations send.
//!
//! Every commit costs a disk flush, and committing each message by itself would spend most of the
//! time on those. One task per node writes them all instead. What arrives during a commit becomes
//! the next batch, so batches grow with the load and nobody waits for a timer.

use std::{collections::HashSet, sync::Arc};

use ocpp::CallError;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use super::{Error, presence::Presence};
use crate::{
    App,
    live::Change,
    sessions::{self, Reading},
};

/// Connections wait when this many messages are waiting already.
const MAX_PENDING: usize = 4096;
const MAX_BATCH: usize = 512;

pub struct Meters {
    jobs: mpsc::Sender<Job>,
}

pub(crate) struct Job {
    station: Uuid,
    epoch: i64,
    session: Uuid,
    readings: Vec<Reading>,
    done: oneshot::Sender<Result<(), Error>>,
}

impl Meters {
    pub(crate) fn new() -> (Self, mpsc::Receiver<Job>) {
        let (jobs, receiver) = mpsc::channel(MAX_PENDING);
        (Self { jobs }, receiver)
    }

    /// Returns once the readings are committed.
    pub(super) async fn store(
        &self,
        presence: &Presence,
        session: Uuid,
        readings: Vec<Reading>,
    ) -> Result<(), Error> {
        let (done, stored) = oneshot::channel();
        let job = Job {
            station: presence.station,
            epoch: presence.epoch,
            session,
            readings,
            done,
        };
        let stopped = || Error::from(CallError::internal());
        self.jobs.send(job).await.map_err(|_| stopped())?;
        stored.await.map_err(|_| stopped())?
    }
}

pub(crate) async fn write(app: Arc<App>, mut jobs: mpsc::Receiver<Job>) {
    let mut batch = Vec::with_capacity(MAX_BATCH);
    loop {
        tokio::select! {
            // Each connection waits for its values, so nothing is left when the last one is gone.
            () = app.links.wait() => return,
            _ = jobs.recv_many(&mut batch, MAX_BATCH) => {}
        }
        #[expect(clippy::cast_precision_loss, reason = "at most MAX_BATCH")]
        metrics::histogram!("csms_meter_batch_messages").record(batch.len() as f64);
        let stored = store(&app, &batch).await;
        if let Err(error) = &stored {
            tracing::error!(%error, messages = batch.len(), "meter values not stored");
        }
        for job in batch.drain(..) {
            let result = match &stored {
                Ok(held) if held.contains(&(job.station, job.epoch)) => {
                    app.live.changed(Change::Session(job.session));
                    Ok(())
                }
                Ok(_) => Err(Error::Fenced),
                Err(_) => Err(CallError::internal().into()),
            };
            // The connection may have ended while it waited.
            let _ = job.done.send(result);
        }
    }
}

/// Stores the readings of every connection that still speaks for its station, and returns those.
async fn store(app: &App, batch: &[Job]) -> sqlx::Result<HashSet<(Uuid, i64)>> {
    let (stations, epochs): (Vec<_>, Vec<_>) =
        batch.iter().map(|job| (job.station, job.epoch)).unzip();
    let mut tx = app.db.begin().await?;
    let held: HashSet<_> = sqlx::query!(
        "SELECT s.id, s.epoch FROM stations s
        JOIN unnest($1::uuid[], $2::bigint[]) AS job (id, epoch)
            ON s.id = job.id AND s.epoch = job.epoch
        FOR SHARE OF s",
        &stations,
        &epochs,
    )
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(|row| (row.id, row.epoch))
    .collect();

    let mut ids = Vec::new();
    let mut readings = Vec::new();
    for job in batch {
        if held.contains(&(job.station, job.epoch)) {
            ids.extend(job.readings.iter().map(|_| job.session));
            readings.extend_from_slice(&job.readings);
        }
    }
    sessions::store_readings(&mut tx, &ids, &readings).await?;
    tx.commit().await?;
    Ok(held)
}
