//! Keeps every site within its grid connection.
//!
//! [`domain::load`] decides; this module feeds it the state of a site and turns its changes into
//! commands. Nothing is remembered between runs, so any node can balance any site, and a run that
//! was not needed changes nothing.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use domain::load::{Evse, MIN_CURRENT_MA, plan};
use futures::{StreamExt, stream};
use sqlx::{PgConnection, PgPool};
use tokio::{
    sync::Notify,
    time::{MissedTickBehavior, interval, sleep},
};
use uuid::Uuid;

use crate::{
    App,
    commands::{self, Command, Limit, Outcome, Transaction},
    live::Change,
};

/// The default limit of an EVSE. It is what a vehicle may draw before the session gets its share.
#[expect(clippy::cast_possible_wrap, reason = "6000 fits")]
pub const IDLE_LIMIT_MA: i32 = MIN_CURRENT_MA as i32;

/// Retries changes that were refused or lost, and covers requests that died with another node.
const INTERVAL: Duration = Duration::from_secs(30);
const RETRY_DELAY: Duration = Duration::from_secs(1);
const CONCURRENCY: usize = 8;
const REFUSED_RETRY_SECONDS: f64 = 300.0;
const LOST_RETRY_SECONDS: f64 = 30.0;

/// The sites that wait to be balanced.
#[derive(Default)]
pub struct Balancer {
    sites: Mutex<HashSet<Uuid>>,
    wake: Notify,
}

impl Balancer {
    /// Balances a site soon. Call it after the commit, or the run sees the old state.
    pub fn request(&self, site: Uuid) {
        self.sites().insert(site);
        self.wake.notify_one();
    }

    fn take(&self) -> HashSet<Uuid> {
        std::mem::take(&mut self.sites())
    }

    fn sites(&self) -> MutexGuard<'_, HashSet<Uuid>> {
        self.sites.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub(crate) async fn run(app: Arc<App>) {
    let mut ticks = interval(INTERVAL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = app.shutdown.cancelled() => return,
            () = app.balancer.wake.notified() => {}
            _ = ticks.tick() => match own_sites(&app).await {
                Ok(sites) => app.balancer.sites().extend(sites),
                Err(error) => tracing::warn!(%error, "sites could not be listed for balancing"),
            },
        }
        let failed: Vec<_> = stream::iter(app.balancer.take())
            .map(|site| {
                let app = &app;
                async move {
                    match balance(&app.db, site).await {
                        Ok(changed) => {
                            if changed {
                                app.live.changed(Change::Site(site));
                            }
                            None
                        }
                        Err(error) => {
                            tracing::warn!(%site, %error, "site not balanced, trying again");
                            Some(site)
                        }
                    }
                }
            })
            .buffer_unordered(CONCURRENCY)
            .filter_map(std::future::ready)
            .collect()
            .await;
        if !failed.is_empty() {
            sleep(RETRY_DELAY).await;
            for site in failed {
                app.balancer.request(site);
            }
        }
    }
}

async fn own_sites(app: &App) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar!(
        "SELECT DISTINCT site_id FROM stations WHERE node_id = $1",
        app.node,
    )
    .fetch_all(&app.db)
    .await
}

/// Queues the limit changes a site needs now. Returns whether there were any.
pub async fn balance(db: &PgPool, site: Uuid) -> sqlx::Result<bool> {
    let mut tx = db.begin().await?;
    // One plan at a time, and none while the limit changes.
    let Some(grid_limit_ma) = sqlx::query_scalar!(
        "SELECT grid_limit_ma FROM sites WHERE id = $1 FOR NO KEY UPDATE",
        site,
    )
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(false);
    };
    // Starting and ending a session locks the EVSE too. Reading only after all locks are held
    // shows each of them either completely or not at all.
    sqlx::query!(
        "SELECT FROM evses e JOIN stations s ON s.id = e.station_id
        WHERE s.site_id = $1
        ORDER BY e.station_id, e.evse_id
        FOR UPDATE OF e",
        site,
    )
    .execute(&mut *tx)
    .await?;
    let rows = sqlx::query!(
        r#"SELECT e.station_id, e.evse_id, e.granted_ma, s.max_current_ma,
            (s.node_id IS NOT NULL AND e.limit_command_id IS NULL
                AND COALESCE(e.limit_retry_at <= now(), true)) AS "steerable!",
            se.id AS "session?", se.number AS "number?", se.reference AS "reference?"
        FROM evses e
        JOIN stations s ON s.id = e.station_id
        LEFT JOIN sessions se
            ON se.station_id = e.station_id AND se.evse_id = e.evse_id AND se.ended_at IS NULL
        WHERE s.site_id = $1
        ORDER BY e.station_id, e.evse_id"#,
        site,
    )
    .fetch_all(&mut *tx)
    .await?;

    let evses: Vec<_> = rows
        .iter()
        .enumerate()
        .map(|(key, row)| Evse {
            key,
            max_ma: row.max_current_ma.unsigned_abs(),
            granted_ma: row.granted_ma.unsigned_abs(),
            active: row.session.is_some(),
            steerable: row.steerable,
        })
        .collect();
    let changes = plan(grid_limit_ma.unsigned_abs(), &evses);
    for change in &changes {
        let row = &rows[change.key];
        let limit = Limit {
            evse_id: row.evse_id,
            limit_ma: i32::try_from(change.limit_ma).unwrap_or(row.max_current_ma),
            previous_ma: row.granted_ma,
            transaction: match (row.session, row.number, &row.reference) {
                (Some(session), Some(number), Some(reference)) => Some(Transaction {
                    session,
                    number,
                    reference: reference.clone(),
                }),
                _ => None,
            },
        };
        let raised = limit.limit_ma.max(limit.previous_ma);
        let command = Command::SetLimit(limit);
        let id = commands::queue(&mut tx, row.station_id, None, &command).await?;
        // A raise counts from now on, a reduction once it is confirmed.
        sqlx::query!(
            "UPDATE evses SET limit_command_id = $3, granted_ma = $4
            WHERE station_id = $1 AND evse_id = $2",
            row.station_id,
            row.evse_id,
            id,
            raised,
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(!changes.is_empty())
}

/// Locks the EVSEs of a station in the order in which [`balance`] does.
///
/// Needed before more than one of them changes, or the two could wait for each other.
pub(crate) async fn lock_evses(db: &mut PgConnection, station: Uuid) -> sqlx::Result<()> {
    sqlx::query!(
        "SELECT FROM evses WHERE station_id = $1 ORDER BY evse_id FOR UPDATE",
        station,
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Applies the answer to a limit change. Returns false if the EVSE no longer waits for it, because
/// the session it was for has ended.
pub(crate) async fn settle(
    db: &mut PgConnection,
    station: Uuid,
    command: Uuid,
    limit: &Limit,
    outcome: &Outcome,
) -> sqlx::Result<bool> {
    let accepted = matches!(outcome, Outcome::Accepted(_));
    let (granted_ma, retry_seconds) = match outcome {
        Outcome::Accepted(_) => (limit.limit_ma, None),
        Outcome::Rejected(_) => (limit.previous_ma, Some(REFUSED_RETRY_SECONDS)),
        Outcome::Unsent(_) => (limit.previous_ma, Some(LOST_RETRY_SECONDS)),
        // It may or may not have been applied, so the higher one counts.
        Outcome::Lost(_) => (
            limit.previous_ma.max(limit.limit_ma),
            Some(LOST_RETRY_SECONDS),
        ),
    };
    let settled = sqlx::query!(
        "UPDATE evses SET limit_command_id = NULL, granted_ma = $4,
            default_confirmed = default_confirmed OR $5,
            limit_retry_at = now() + make_interval(secs => $6)
        WHERE station_id = $1 AND evse_id = $2 AND limit_command_id = $3",
        station,
        limit.evse_id,
        command,
        granted_ma,
        accepted && limit.transaction.is_none(),
        retry_seconds,
    )
    .execute(db)
    .await?;
    Ok(settled.rows_affected() > 0)
}
