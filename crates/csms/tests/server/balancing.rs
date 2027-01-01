//! How vehicles share the 32 A of a site, and what counts while a station has not confirmed it.

use std::{collections::HashMap, time::Duration};

use chrono::Utc;
use csms::{
    Timing, balancer,
    commands::{Command, Trigger},
};
use ocpp::Version;
use rand::{RngExt, SeedableRng, rngs::StdRng};
use serde_json::json;
use sqlx::PgPool;
use tokio::time::sleep;
use uuid::Uuid;

use crate::support::{Evse, Node, Request, Station, TIMING, World, eventually, minutes_ago};

/// What a station is told: the connector, the transaction if the limit is only for that one, and
/// the current in A.
type Limit = (i32, Option<i64>, f64);

async fn connected(db: PgPool, timing: Timing) -> (World, Node, Station, Uuid) {
    let world = World::new(db).await;
    let id = world.station("CP-1").await;
    let node = Node::start(&world.db, timing).await;
    let station = Station::connect(&node, "CP-1", Version::V16).await;
    (world, node, station, id)
}

async fn announce(station: &mut Station, connector: i32) {
    let free = json!({ "connectorId": connector, "errorCode": "NoError", "status": "Available" });
    station.call("StatusNotification", free).await;
}

async fn start(station: &mut Station, connector: i32) -> i64 {
    let start = json!({
        "connectorId": connector,
        "idTag": "CARD",
        "meterStart": 0,
        "timestamp": minutes_ago(5),
    });
    let started = station.call("StartTransaction", start).await;
    started["transactionId"].as_i64().unwrap()
}

async fn stop(station: &mut Station, transaction: i64) {
    let stop = json!({
        "transactionId": transaction,
        "meterStop": 1_000,
        "timestamp": minutes_ago(1),
    });
    station.call("StopTransaction", stop).await;
}

fn read(request: &Request) -> Limit {
    assert_eq!(request.action, "SetChargingProfile");
    let connector = request.payload["connectorId"].as_i64().unwrap();
    let profile = &request.payload["csChargingProfiles"];
    let period = &profile["chargingSchedule"]["chargingSchedulePeriod"][0];
    (
        connector.try_into().unwrap(),
        profile["transactionId"].as_i64(),
        period["limit"].as_f64().unwrap(),
    )
}

async fn limit(station: &mut Station) -> (Request, Limit) {
    let request = station.request().await;
    let limit = read(&request);
    (request, limit)
}

/// Answers, and returns once the server has dealt with it.
async fn answer(station: &mut Station, request: &Request, status: &str) {
    station.answer(request, json!({ "status": status })).await;
    station.call("Heartbeat", json!({})).await;
}

/// Balances the site as if enough time had passed since the last failure. Returns whether there was
/// something to do.
async fn try_again_now(world: &World) -> bool {
    sqlx::query("UPDATE evses SET limit_retry_at = now() WHERE limit_retry_at IS NOT NULL")
        .execute(&world.db)
        .await
        .unwrap();
    balancer::balance(&world.db, world.site).await.unwrap()
}

fn assert_retry_in(evse: &Evse, seconds: f64) {
    let left = evse.retry_seconds.unwrap();
    assert!((seconds - 10.0..=seconds).contains(&left), "{left} s left");
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_vehicle_gets_more_only_after_the_other_got_less(db: PgPool) {
    let (world, _node, mut station, id) = connected(db, TIMING).await;
    for connector in [1, 2] {
        announce(&mut station, connector).await;
        let (request, default) = limit(&mut station).await;
        assert_eq!(default, (connector, None, 6.0));
        // Until then the connector may supply all it can.
        assert_eq!(world.evse(id, connector).await.granted_ma, 32_000);
        answer(&mut station, &request, "Accepted").await;
        assert_eq!(world.evse(id, connector).await.granted_ma, 6_000);
    }

    let first = start(&mut station, 1).await;
    let (request, raised) = limit(&mut station).await;
    assert_eq!(raised, (1, Some(first), 26.0));
    assert_eq!(world.evse(id, 1).await.granted_ma, 26_000);
    answer(&mut station, &request, "Accepted").await;

    let second = start(&mut station, 2).await;
    let (request, lowered) = limit(&mut station).await;
    assert_eq!(lowered, (1, Some(first), 16.0));
    let other = world.evse(id, 2).await;
    assert!(!other.waiting, "there is no room yet");
    assert_eq!(other.granted_ma, 6_000);
    answer(&mut station, &request, "Accepted").await;
    let (request, raised) = limit(&mut station).await;
    assert_eq!(raised, (2, Some(second), 16.0));
    answer(&mut station, &request, "Accepted").await;

    stop(&mut station, first).await;
    let (request, raised) = limit(&mut station).await;
    assert_eq!(raised, (2, Some(second), 26.0));
    answer(&mut station, &request, "Accepted").await;

    // Without a session the default applies again, so nobody has to say it.
    stop(&mut station, second).await;
    assert!(!balancer::balance(&world.db, world.site).await.unwrap());
    for connector in [1, 2] {
        let evse = world.evse(id, connector).await;
        assert!(!evse.waiting);
        assert_eq!(evse.granted_ma, 6_000);
    }
}

/// Lowers the limit of a connector from 32 A to 6 A and raises it again, both with the same answer
/// of the station. Returns what counts after each of them.
async fn unconfirmed(db: PgPool, timing: Timing, status: Option<&str>) -> [Evse; 2] {
    let (world, _node, mut station, id) = connected(db, timing).await;
    let settled = async |station: &mut Station, request: &Request| {
        if let Some(status) = status {
            answer(station, request, status).await;
        }
        eventually("the limit to be settled", async || {
            !world.evse(id, 1).await.waiting
        })
        .await;
        let balanced = balancer::balance(&world.db, world.site).await.unwrap();
        assert!(!balanced, "it is too early to try again");
        world.evse(id, 1).await
    };

    announce(&mut station, 1).await;
    let (request, default) = limit(&mut station).await;
    assert_eq!(default, (1, None, 6.0));
    let lowered = settled(&mut station, &request).await;
    assert!(!lowered.default_confirmed);

    assert!(try_again_now(&world).await);
    let (request, again) = limit(&mut station).await;
    assert_eq!(again, default);
    answer(&mut station, &request, "Accepted").await;
    let confirmed = world.evse(id, 1).await;
    assert!(confirmed.default_confirmed);
    assert_eq!(confirmed.granted_ma, 6_000);
    assert_eq!(confirmed.retry_seconds, None);

    let session = start(&mut station, 1).await;
    let (request, share) = limit(&mut station).await;
    assert_eq!(share, (1, Some(session), 32.0));
    let raised = settled(&mut station, &request).await;
    [lowered, raised]
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_refused_limit_leaves_the_one_before(db: PgPool) {
    let [lowered, raised] = unconfirmed(db, TIMING, Some("Rejected")).await;
    assert_eq!(lowered.granted_ma, 32_000);
    assert_eq!(raised.granted_ma, 6_000);
    assert_retry_in(&lowered, 300.0);
    assert_retry_in(&raised, 300.0);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn without_an_answer_the_higher_limit_counts(db: PgPool) {
    let timing = Timing {
        answer: Duration::from_millis(500),
        ..TIMING
    };
    let [lowered, raised] = unconfirmed(db, timing, None).await;
    assert_eq!(lowered.granted_ma, 32_000);
    assert_eq!(raised.granted_ma, 32_000);
    assert_retry_in(&lowered, 30.0);
    assert_retry_in(&raised, 30.0);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_limit_that_was_never_sent_does_not_count(db: PgPool) {
    let (world, _node, mut station, id) = connected(db, TIMING).await;
    announce(&mut station, 1).await;
    let (request, _) = limit(&mut station).await;
    answer(&mut station, &request, "Accepted").await;

    // While a question is open the station gets no other.
    let question = Command::Trigger {
        message: Trigger::Heartbeat,
        evse_id: None,
    };
    world.queue(id, None, &question).await;
    assert_eq!(station.request().await.action, "TriggerMessage");
    start(&mut station, 1).await;
    eventually("the raise to be planned", async || {
        world.evse(id, 1).await.waiting
    })
    .await;
    assert_eq!(world.evse(id, 1).await.granted_ma, 32_000);

    sqlx::query("UPDATE commands SET expires_at = now() WHERE state = 'queued'")
        .execute(&world.db)
        .await
        .unwrap();
    eventually("the raise to expire", async || {
        !world.evse(id, 1).await.waiting
    })
    .await;
    let evse = world.evse(id, 1).await;
    assert_eq!(evse.granted_ma, 6_000);
    assert_retry_in(&evse, 30.0);
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn a_station_that_restarts_is_limited_again(db: PgPool) {
    let (world, _node, mut station, id) = connected(db, TIMING).await;
    let hardware = json!({ "chargePointVendor": "Vendor", "chargePointModel": "Model" });
    announce(&mut station, 1).await;
    let (request, default) = limit(&mut station).await;
    answer(&mut station, &request, "Accepted").await;

    station.call("BootNotification", hardware.clone()).await;
    let (request, again) = limit(&mut station).await;
    assert_eq!(again, default);
    let forgotten = world.evse(id, 1).await;
    assert!(!forgotten.default_confirmed);
    assert_eq!(forgotten.granted_ma, 32_000);

    // What it agreed to before it restarted is worth nothing.
    station.call("BootNotification", hardware).await;
    answer(&mut station, &request, "Accepted").await;
    let (request, again) = limit(&mut station).await;
    assert_eq!(again, default);
    assert_eq!(world.evse(id, 1).await.granted_ma, 32_000);
    answer(&mut station, &request, "Accepted").await;
    assert_eq!(world.evse(id, 1).await.granted_ma, 6_000);
}

/// A station with one connector, and what really applies there.
struct Simulated {
    id: Uuid,
    identity: &'static str,
    station: Station,
    /// Applies to every vehicle that has no limit of its own.
    default: Option<f64>,
    session: Option<i64>,
    /// Ends with the session.
    own: Option<f64>,
    task: Option<Task>,
}

/// What the server wants from a station.
enum Task {
    Asked(Request),
    /// The station has decided, but the server does not know yet.
    Unanswered(Request, &'static str),
}

impl Simulated {
    async fn new(world: &World, node: &Node, identity: &'static str) -> Self {
        let id = world.station(identity).await;
        let mut station = Station::connect(node, identity, Version::V16).await;
        announce(&mut station, 1).await;
        Self {
            id,
            identity,
            station,
            default: None,
            session: None,
            own: None,
            task: None,
        }
    }

    /// What a vehicle can draw.
    fn limit(&self) -> f64 {
        self.own.or(self.default).unwrap_or(32.0)
    }

    /// Returns once the server has dealt with everything it was told, and notes what it wants.
    async fn sync(&mut self) {
        self.station.call("Heartbeat", json!({})).await;
        if let Some(request) = self.station.received() {
            self.task = Some(Task::Asked(request));
        }
    }

    async fn start_or_stop(&mut self) {
        if let Some(session) = self.session {
            stop(&mut self.station, session).await;
            (self.session, self.own) = (None, None);
        } else {
            // The time is part of what identifies a start.
            sleep(Duration::from_millis(1)).await;
            let now = json!({
                "connectorId": 1, "idTag": "CARD", "meterStart": 0, "timestamp": Utc::now(),
            });
            let started = self.station.call("StartTransaction", now).await;
            self.session = started["transactionId"].as_i64();
        }
    }

    /// Does what the server wants or, if that is done, says so.
    async fn obey(&mut self) {
        match self.task.take() {
            Some(Task::Asked(request)) => {
                let status = if self.apply(&request) {
                    "Accepted"
                } else {
                    "Rejected"
                };
                self.task = Some(Task::Unanswered(request, status));
            }
            Some(Task::Unanswered(request, status)) => {
                let answer = json!({ "status": status });
                self.station.answer(&request, answer).await;
            }
            None => {}
        }
    }

    /// Changes the limit, unless the request is about a session that is over.
    fn apply(&mut self, request: &Request) -> bool {
        match read(request) {
            (_, None, limit) => self.default = Some(limit),
            (_, session, limit) if session == self.session => self.own = Some(limit),
            _ => return false,
        }
        true
    }

    async fn refuse(&mut self) {
        if let Some(Task::Asked(request)) = &self.task {
            self.station.decline(request, "InternalError").await;
            self.task = None;
        }
    }

    /// The connection breaks, and the server never learns what became of its request.
    async fn reconnect(&mut self, node: &Node) {
        self.station = Station::connect(node, self.identity, Version::V16).await;
        self.task = None;
    }

    async fn restart(&mut self, node: &Node) {
        self.reconnect(node).await;
        let hardware = json!({ "chargePointVendor": "Vendor", "chargePointModel": "Model" });
        self.station.call("BootNotification", hardware).await;
        (self.default, self.own) = (None, None);
    }
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn no_vehicle_can_draw_more_than_what_counts(db: PgPool) {
    const STEPS: usize = 250;
    let world = World::new(db).await;
    let node = Node::start(&world.db, TIMING).await;
    let mut stations = Vec::new();
    for identity in ["CP-1", "CP-2", "CP-3"] {
        stations.push(Simulated::new(&world, &node, identity).await);
    }

    let mut random = StdRng::seed_from_u64(0);
    for step in 0..STEPS {
        let at = random.random_range(0..stations.len());
        let simulated = &mut stations[at];
        simulated.sync().await;
        let idle = simulated.task.is_none();
        let action = random.random_range(0..10);
        match action {
            0 => simulated.restart(&node).await,
            1 => simulated.reconnect(&node).await,
            2 => simulated.refuse().await,
            3 => simulated.start_or_stop().await,
            _ if idle => simulated.start_or_stop().await,
            _ => simulated.obey().await,
        }
        simulated.sync().await;
        try_again_now(&world).await;

        let counting: HashMap<Uuid, i32> =
            sqlx::query_as("SELECT station_id, granted_ma FROM evses")
                .fetch_all(&world.db)
                .await
                .unwrap()
                .into_iter()
                .collect();
        for simulated in &stations {
            let counts = f64::from(counting[&simulated.id]) / 1_000.0;
            let limit = simulated.limit();
            assert!(
                limit <= counts,
                "step {step}, action {action}: {} can draw {limit} A instead of {counts} A",
                simulated.identity,
            );
        }
    }

    // Once everybody does what they are told, the site keeps to its limit.
    eventually("the site to be balanced", async || {
        try_again_now(&world).await;
        for simulated in &mut stations {
            simulated.sync().await;
            simulated.obey().await;
        }
        stations.iter().map(Simulated::limit).sum::<f64>() <= 32.0
    })
    .await;
}
