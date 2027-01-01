//! This process as one of several nodes.
//!
//! A station belongs to the node that has its connection. Nodes report to the database that they
//! are alive, and the others give up the stations of one that no longer does. Nothing here decides
//! who may write for a station: that is the epoch of its connection, see [`crate::gateway`].

use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use futures::{StreamExt, TryStreamExt, stream};
use sqlx::PgPool;
use tokio::time::{MissedTickBehavior, interval};
use uuid::Uuid;

use crate::{App, commands, gateway};

/// How many reports a node may miss before it counts as dead.
const MISSED_REPORTS: u32 = 6;
const CONCURRENCY: usize = 8;

const CLEAN_UP_INTERVAL: Duration = Duration::from_hours(1);
/// Keeps the transactions of a clean-up short.
const CLEAN_UP_BATCH: i64 = 1_000;

pub(crate) async fn register(app: &App) -> sqlx::Result<()> {
    sqlx::query!("INSERT INTO nodes (id) VALUES ($1)", app.node)
        .execute(&app.db)
        .await?;
    Ok(())
}

/// Runs until the last station connection is closed, and then signs this node off.
pub(crate) async fn run(app: Arc<App>) {
    let app = &*app;
    let reports = &AtomicU32::new(0);
    let (often, rarely) = (app.timing.node, dead_after(app));
    tokio::join!(
        repeat(app, "report", often, || report(app, reports)),
        repeat(app, "expire commands", often, || commands::expire(app)),
        repeat(app, "give up dead nodes", often, || {
            give_up_dead(app, reports)
        }),
        repeat(app, "compare connections", rarely, || compare(app)),
        repeat(app, "clean up", CLEAN_UP_INTERVAL, || clean_up(&app.db)),
    );
    if let Err(error) = give_up(app, app.node).await {
        tracing::warn!(%error, "node not signed off, the others will notice");
    }
}

/// Each job runs by itself, so that none of them can keep this node from reporting.
async fn repeat<F>(app: &App, job: &str, period: Duration, mut run: impl FnMut() -> F)
where
    F: Future<Output = sqlx::Result<()>>,
{
    let mut ticks = interval(period);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = app.links.wait() => return,
            _ = ticks.tick() => {}
        }
        if let Err(error) = run().await {
            tracing::warn!(job, %error, "background job failed, trying again");
        }
    }
}

fn dead_after(app: &App) -> Duration {
    app.timing.node * MISSED_REPORTS
}

/// Counts the reports that arrived in a row.
async fn report(app: &App, reports: &AtomicU32) -> sqlx::Result<()> {
    let reported = sqlx::query!(
        "UPDATE nodes SET heartbeat_at = now() WHERE id = $1",
        app.node
    )
    .execute(&app.db)
    .await
    .inspect_err(|_| reports.store(0, Ordering::Relaxed))?;
    reports.fetch_add(1, Ordering::Relaxed);
    if reported.rows_affected() == 0 {
        tracing::warn!("given up by another node, starting over");
        app.stations.close_all();
        register(app).await?;
    }
    Ok(())
}

async fn give_up_dead(app: &App, reports: &AtomicU32) -> sqlx::Result<()> {
    // After an outage of the database all nodes look dead, until each of them has reported again.
    if reports.load(Ordering::Relaxed) <= MISSED_REPORTS {
        return Ok(());
    }
    let dead = sqlx::query_scalar!(
        "SELECT id FROM nodes WHERE heartbeat_at < now() - make_interval(secs => $1)",
        dead_after(app).as_secs_f64(),
    )
    .fetch_all(&app.db)
    .await?;
    for node in dead {
        tracing::warn!(%node, "node does not report any more, giving it up");
        give_up(app, node).await?;
    }
    Ok(())
}

/// Releases what a node still holds and forgets it.
async fn give_up(app: &App, node: Uuid) -> sqlx::Result<()> {
    let stations = sqlx::query!("SELECT id, epoch FROM stations WHERE node_id = $1", node)
        .fetch_all(&app.db)
        .await?;
    stream::iter(stations)
        .map(Ok)
        .try_for_each_concurrent(CONCURRENCY, |station| {
            gateway::release(app, station.id, station.epoch)
        })
        .await?;
    // One that has taken a station in the meantime is alive after all.
    sqlx::query!(
        "DELETE FROM nodes n WHERE id = $1 AND NOT EXISTS (
            SELECT FROM stations WHERE node_id = n.id
        )",
        node,
    )
    .execute(&app.db)
    .await?;
    Ok(())
}

/// Finds connections that do not know they lost their station, and stations that are still marked
/// as connected because their release failed.
async fn compare(app: &App) -> sqlx::Result<()> {
    // Read first: the database knows of a connection before it is registered here.
    let held = app.stations.held();
    let stored = sqlx::query!(
        r#"SELECT id, epoch, connected_at < now() - make_interval(secs => $2) AS "settled!"
        FROM stations WHERE node_id = $1"#,
        app.node,
        dead_after(app).as_secs_f64(),
    )
    .fetch_all(&app.db)
    .await?;

    let known: HashSet<_> = stored.iter().map(|row| (row.id, row.epoch)).collect();
    for (station, epoch) in held {
        if !known.contains(&(station, epoch)) {
            app.stations.close(station, epoch);
        }
    }
    for row in stored {
        // A new one may not have been registered yet.
        if row.settled && !app.stations.holds(row.id, row.epoch) {
            gateway::release(app, row.id, row.epoch).await?;
        }
    }
    Ok(())
}

/// Deletes what nobody needs any more. Several nodes may do it at the same time.
async fn clean_up(db: &PgPool) -> sqlx::Result<()> {
    sqlx::query!("DELETE FROM operator_sessions WHERE expires_at <= now()")
        .execute(db)
        .await?;
    // Normally these end or become sessions within minutes.
    sqlx::query!("DELETE FROM pending_transactions WHERE created_at < now() - interval '7 days'")
        .execute(db)
        .await?;
    loop {
        let deleted = sqlx::query!(
            "DELETE FROM events WHERE id IN (
                SELECT id FROM events WHERE at < now() - interval '90 days'
                ORDER BY at LIMIT $1 FOR UPDATE SKIP LOCKED
            )",
            CLEAN_UP_BATCH,
        )
        .execute(db)
        .await?;
        if deleted.rows_affected() < CLEAN_UP_BATCH.unsigned_abs() {
            break;
        }
    }
    // Load balancing sends a lot of commands. Those of operators stay, as a record of who did what.
    loop {
        let deleted = sqlx::query!(
            "DELETE FROM commands WHERE id IN (
                SELECT id FROM commands
                WHERE id < (SELECT uuidv7(interval '-7 days')) AND requested_by IS NULL
                    AND state NOT IN ('queued', 'sent')
                ORDER BY id LIMIT $1 FOR UPDATE SKIP LOCKED
            )",
            CLEAN_UP_BATCH,
        )
        .execute(db)
        .await?;
        if deleted.rows_affected() < CLEAN_UP_BATCH.unsigned_abs() {
            break;
        }
    }
    Ok(())
}
