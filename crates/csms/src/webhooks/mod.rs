//! Delivery of queued events to webhooks, as <https://www.standardwebhooks.com> describes it.
//!
//! [`crate::events::record`] queues a delivery along with its event. Each node runs one task per
//! webhook that has something due, so that a slow receiver delays only its own deliveries. A task
//! leases a delivery by moving its next attempt ahead and holds no transaction while it sends: if
//! the node dies, the lease runs out and the delivery is sent again.

mod address;

use std::{collections::HashMap, error::Error, iter, sync::Arc, time::Duration};

use base64::{Engine, prelude::BASE64_STANDARD};
use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use reqwest::{Client, Url, header::CONTENT_TYPE, redirect::Policy};
use serde::Serialize;
use sha2::Sha256;
use tokio::{
    task::JoinSet,
    time::{MissedTickBehavior, interval},
};
use uuid::Uuid;

use crate::{App, events::Stored};

use self::address::PublicResolver;
pub use self::address::{NotPublic, Targets, UrlError};

/// How often a node looks for webhooks with something due.
const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// For everything from the lookup to the response headers.
const TIMEOUT: Duration = Duration::from_secs(10);
/// How long a delivery that was taken is left alone. Much longer than an attempt may take.
const LEASE: Duration = Duration::from_mins(1);
/// The waits between attempts. There is one more attempt than there are waits.
const BACKOFF: [Duration; 7] = [
    Duration::from_secs(5),
    Duration::from_mins(5),
    Duration::from_mins(30),
    Duration::from_hours(2),
    Duration::from_hours(5),
    Duration::from_hours(10),
    Duration::from_hours(14),
];
/// Up to this share is added to a wait, so that retries after an outage spread out.
const JITTER: f64 = 0.2;

/// Signs and sends deliveries.
pub struct Webhooks {
    master: [u8; 32],
    targets: Targets,
    client: Client,
}

impl Webhooks {
    /// Fails if TLS cannot be set up.
    pub fn new(master: [u8; 32], targets: Targets) -> reqwest::Result<Self> {
        // A proxy would do the lookup itself, and a redirect leads to an unchecked URL.
        let mut client = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .referer(false)
            .timeout(TIMEOUT);
        if targets == Targets::Public {
            client = client.dns_resolver(PublicResolver);
        }
        Ok(Self {
            master,
            targets,
            client: client.build()?,
        })
    }

    /// Checks a URL as far as that is possible without a lookup.
    pub fn check_url(&self, url: &str) -> Result<Url, UrlError> {
        address::check(self.targets, url)
    }

    /// The secret with which a receiver verifies signatures.
    pub fn secret(&self, webhook: Uuid) -> String {
        format!("whsec_{}", BASE64_STANDARD.encode(self.key(webhook)))
    }

    /// Derived when needed, so that the database holds nothing that lets someone forge a request.
    fn key(&self, webhook: Uuid) -> [u8; 32] {
        hmac_sha256(&self.master, webhook.as_bytes())
    }

    /// Makes one attempt. The error says in a few words why it failed, without anything that the
    /// receiver sent.
    async fn send(
        &self,
        webhook: Uuid,
        delivery: Uuid,
        url: &str,
        event: &Stored,
    ) -> Result<(), String> {
        let url = self.check_url(url).map_err(|error| error.to_string())?;
        let body = serde_json::to_vec(&Payload {
            kind: &event.kind,
            timestamp: event.at,
            data: event,
        })
        .map_err(|_| "event cannot be serialized")?;
        let timestamp = Utc::now().timestamp();
        let signed = [format!("{delivery}.{timestamp}.").as_bytes(), &body].concat();
        let signature = BASE64_STANDARD.encode(hmac_sha256(&self.key(webhook), &signed));

        let response = self
            .client
            .post(url)
            .header(CONTENT_TYPE, "application/json")
            .header("webhook-id", delivery.to_string())
            .header("webhook-timestamp", timestamp)
            .header("webhook-signature", format!("v1,{signature}"))
            .body(body)
            .send()
            .await
            .map_err(|error| reason(&error))?;
        let status = response.status();
        if status.is_success() {
            Ok(())
        } else {
            Err(format!("status {}", status.as_u16()))
        }
    }
}

#[derive(Serialize)]
struct Payload<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    timestamp: DateTime<Utc>,
    data: &'a Stored,
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes keys of any length");
    mac.update(message);
    mac.finalize().into_bytes().into()
}

fn reason(error: &reqwest::Error) -> &'static str {
    let first: &dyn Error = error;
    if iter::successors(Some(first), |error| (*error).source()).any(|cause| cause.is::<NotPublic>())
    {
        "address is not public"
    } else if error.is_timeout() {
        "timed out"
    } else if error.is_connect() {
        "connection failed"
    } else {
        "request failed"
    }
}

/// Starts a task for every webhook with something due, until the server stops.
pub(crate) async fn run(app: Arc<App>) {
    let mut ticks = interval(POLL_INTERVAL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut tasks = JoinSet::new();
    // By task, so that one that panicked is forgotten as well.
    let mut busy = HashMap::new();
    loop {
        tokio::select! {
            () = app.shutdown.cancelled() => break,
            Some(ended) = tasks.join_next_with_id() => {
                let task = match ended {
                    Ok((task, ())) => task,
                    Err(error) => {
                        tracing::error!(%error, "webhook delivery task failed");
                        error.id()
                    }
                };
                busy.remove(&task);
            }
            _ = ticks.tick() => match due(&app).await {
                Ok(webhooks) => {
                    for webhook in webhooks {
                        if !busy.values().any(|&other| other == webhook) {
                            let task = tasks.spawn(deliver(app.clone(), webhook));
                            busy.insert(task.id(), webhook);
                        }
                    }
                }
                Err(error) => tracing::warn!(%error, "due webhook deliveries could not be listed"),
            },
        }
    }
    while tasks.join_next().await.is_some() {}
}

async fn due(app: &App) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar!(
        "SELECT w.id FROM webhooks w WHERE w.enabled AND EXISTS (
            SELECT FROM webhook_deliveries d
            WHERE d.webhook_id = w.id AND d.next_attempt_at <= now()
        )"
    )
    .fetch_all(&app.db)
    .await
}

/// Sends what is due for one webhook, until an attempt fails.
async fn deliver(app: Arc<App>, webhook: Uuid) {
    while !app.shutdown.is_cancelled() {
        match deliver_next(&app, webhook).await {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => {
                tracing::warn!(%webhook, %error, "webhook delivery interrupted");
                break;
            }
        }
    }
}

/// Takes the delivery that is due longest and makes an attempt. Says whether it arrived.
async fn deliver_next(app: &App, webhook: Uuid) -> sqlx::Result<bool> {
    // The subquery is not a join, so that it cannot run twice and take two.
    let Some(taken) = sqlx::query!(
        "UPDATE webhook_deliveries d
        SET attempts = d.attempts + 1, next_attempt_at = now() + make_interval(secs => $2)
        FROM webhooks w, events e
        WHERE d.id = (
                SELECT id FROM webhook_deliveries
                WHERE webhook_id = $1 AND next_attempt_at <= now()
                ORDER BY next_attempt_at LIMIT 1 FOR UPDATE SKIP LOCKED
            )
            AND w.id = d.webhook_id AND w.enabled AND e.id = d.event_id
        RETURNING d.id, d.attempts, w.url, e.id AS event_id, e.kind, e.at, e.station_id,
            e.session_id, e.operator_id, e.data",
        webhook,
        LEASE.as_secs_f64(),
    )
    .fetch_optional(&app.db)
    .await?
    else {
        return Ok(false);
    };
    let event = Stored {
        id: taken.event_id,
        kind: taken.kind,
        at: taken.at,
        station_id: taken.station_id,
        session_id: taken.session_id,
        operator_id: taken.operator_id,
        data: taken.data,
    };

    let error = app
        .webhooks
        .send(webhook, taken.id, &taken.url, &event)
        .await
        .err();

    let wait = error.as_ref().and_then(|_| {
        let made = usize::try_from(taken.attempts).ok()?;
        let wait = BACKOFF.get(made.checked_sub(1)?)?;
        Some(wait.mul_f64(1.0 + rand::random_range(0.0..=JITTER)))
    });
    // Not if the lease ran out and someone else has taken it since.
    sqlx::query!(
        "UPDATE webhook_deliveries
        SET delivered_at = CASE WHEN $3::text IS NULL THEN now() END, error = $3,
            next_attempt_at = now() + make_interval(secs => $4)
        WHERE id = $1 AND attempts = $2",
        taken.id,
        taken.attempts,
        error.as_deref(),
        wait.map(|wait| wait.as_secs_f64()),
    )
    .execute(&app.db)
    .await?;

    let result = match (&error, wait) {
        (None, _) => "delivered",
        (Some(_), Some(_)) => "failed",
        (Some(_), None) => "given_up",
    };
    metrics::counter!("csms_webhook_deliveries_total", "result" => result).increment(1);
    Ok(error.is_none())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_name_that_resolves_to_loopback_is_refused_before_connecting() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let webhooks = Webhooks::new([0; 32], Targets::Public).unwrap();
        let url = format!("https://localhost:{port}/");

        let error = webhooks.client.post(url).send().await.unwrap_err();

        assert_eq!(reason(&error), "address is not public");
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}
