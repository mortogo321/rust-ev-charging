//! Management system for EV charging stations.
//!
//! Stations hold a WebSocket to one of any number of identical nodes, see [`gateway`]. PostgreSQL is
//! the only state they share.

pub mod admin;
pub mod api;
pub mod balancer;
pub mod billing;
pub mod commands;
pub mod config;
pub mod db;
pub mod events;
pub mod gateway;
pub mod live;
pub mod node;
pub mod sessions;
pub mod telemetry;
pub mod webhooks;

use std::{sync::Arc, time::Duration};

use sqlx::PgPool;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use uuid::Uuid;

use crate::{
    balancer::Balancer,
    gateway::{Meters, Registry},
    live::Live,
    webhooks::Webhooks,
};

/// The rhythm of a node. All nodes should have the same.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// How often stations are asked to send a heartbeat.
    pub heartbeat: Duration,
    /// How often stations are pinged. One that stays silent for two and a half times as long is
    /// gone.
    pub ping: Duration,
    /// How long commands wait for a station that has connected, but not said anything yet.
    pub greeting: Duration,
    /// How long a station may take to answer a command.
    pub answer: Duration,
    /// How often a node reports that it is alive.
    pub node: Duration,
    /// How long it takes to close all connections when the server stops.
    pub drain: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            heartbeat: Duration::from_mins(5),
            ping: Duration::from_secs(30),
            greeting: Duration::from_secs(5),
            answer: Duration::from_secs(30),
            node: Duration::from_secs(5),
            drain: Duration::from_secs(5),
        }
    }
}

/// What every part of the server shares.
pub struct App {
    /// This process, as other nodes see it.
    pub node: Uuid,
    pub db: PgPool,
    pub live: Live,
    pub balancer: Balancer,
    pub meters: Meters,
    pub stations: Registry,
    pub webhooks: Webhooks,
    pub timing: Timing,
    /// Set once the server is going away.
    pub shutdown: CancellationToken,
    /// Holds a token for every station connection.
    links: TaskTracker,
    tasks: TaskTracker,
}

impl App {
    /// Registers this node and starts its background work.
    pub async fn start(db: PgPool, timing: Timing, webhooks: Webhooks) -> sqlx::Result<Arc<Self>> {
        let (live, changes) = Live::new();
        let (meters, jobs) = Meters::new();
        let app = Arc::new(Self {
            node: Uuid::now_v7(),
            db,
            live,
            balancer: Balancer::default(),
            meters,
            stations: Registry::default(),
            webhooks,
            timing,
            shutdown: CancellationToken::new(),
            links: TaskTracker::new(),
            tasks: TaskTracker::new(),
        });
        node::register(&app).await?;

        app.tasks.spawn(gateway::write_meters(app.clone(), jobs));
        app.tasks.spawn(live::publish(app.clone(), changes));
        app.tasks.spawn(live::listen(app.clone()));
        app.tasks.spawn(balancer::run(app.clone()));
        app.tasks.spawn(node::run(app.clone()));
        app.tasks.spawn(webhooks::run(app.clone()));
        Ok(app)
    }

    /// Closes the station connections, finishes the background work and signs this node off.
    pub async fn stop(&self) {
        self.shutdown.cancel();
        self.links.close();
        self.links.wait().await;
        self.tasks.close();
        self.tasks.wait().await;
    }
}
