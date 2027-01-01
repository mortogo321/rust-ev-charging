//! Logs, traces and metrics.

use std::{
    io::{self, IsTerminal},
    time::Duration,
};

use anyhow::Context;
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle};
use opentelemetry::trace::TracerProvider;
use opentelemetry_otlp::{SpanExporter, WithExportConfig};
use opentelemetry_sdk::{Resource, trace::SdkTracerProvider};
use tracing::level_filters::LevelFilter;
use tracing_subscriber::{EnvFilter, Layer, layer::SubscriberExt, util::SubscriberInitExt};

use crate::config::{LogFormat, Telemetry};

const SERVICE_NAME: &str = "csms";

/// Upper bounds for every histogram of durations, from 1 ms to 30 s.
const SECONDS_BUCKETS: [f64; 14] = [
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
];

/// Without a scrape, samples would pile up until the next one.
const UPKEEP_INTERVAL: Duration = Duration::from_secs(5);

pub(crate) const STATIONS_CONNECTED: &str = "csms_stations_connected";
pub(crate) const API_REQUEST_SECONDS: &str = "csms_api_request_seconds";
pub(crate) const DATABASE_CONNECTIONS: &str = "csms_database_connections";
pub(crate) const DATABASE_CONNECTIONS_IDLE: &str = "csms_database_connections_idle";

/// Sends the remaining traces when dropped, which has to happen while the runtime still runs.
#[must_use]
pub struct Traces(Option<SdkTracerProvider>);

impl Drop for Traces {
    fn drop(&mut self) {
        if let Some(provider) = &self.0
            && let Err(error) = provider.shutdown()
        {
            tracing::warn!(%error, "traces not flushed");
        }
    }
}

/// Starts logging to stderr and, if there is an endpoint, exporting traces. Needs a Tokio runtime.
pub fn init(config: &Telemetry) -> anyhow::Result<Traces> {
    let filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env_lossy();
    let log = tracing_subscriber::fmt::layer().with_writer(io::stderr);
    let log = match config.log_format {
        LogFormat::Text => log.with_ansi(io::stderr().is_terminal()).boxed(),
        LogFormat::Json => log.json().boxed(),
    };
    let provider = config
        .otel_exporter_otlp_endpoint
        .as_deref()
        .filter(|endpoint| !endpoint.is_empty())
        .map(tracer_provider)
        .transpose()?;
    let traces = provider
        .as_ref()
        .map(|provider| tracing_opentelemetry::layer().with_tracer(provider.tracer(SERVICE_NAME)));
    tracing_subscriber::registry()
        .with(log)
        .with(traces)
        .with(filter)
        .try_init()?;
    Ok(Traces(provider))
}

fn tracer_provider(endpoint: &str) -> anyhow::Result<SdkTracerProvider> {
    let exporter = SpanExporter::builder()
        .with_tonic()
        .with_endpoint(endpoint)
        .build()
        .context("cannot export traces")?;
    let resource = Resource::builder().with_service_name(SERVICE_NAME).build();
    Ok(SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(resource)
        .build())
}

/// Installs the recorder behind every `metrics` macro. Needs a Tokio runtime.
pub fn metrics() -> anyhow::Result<PrometheusHandle> {
    let handle = PrometheusBuilder::new()
        .set_buckets_for_metric(Matcher::Suffix("_seconds".into()), &SECONDS_BUCKETS)?
        .install_recorder()?;
    describe();
    let upkeep = handle.clone();
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(UPKEEP_INTERVAL);
        loop {
            ticks.tick().await;
            upkeep.run_upkeep();
        }
    });
    Ok(handle)
}

fn describe() {
    metrics::describe_gauge!(STATIONS_CONNECTED, "Stations connected to this node.");
    // A gauge appears once it is used, and an idle node is not a missing one.
    metrics::gauge!(STATIONS_CONNECTED).increment(0.0);
    metrics::describe_histogram!(
        "csms_station_request_seconds",
        metrics::Unit::Seconds,
        "Time taken to process a request of a station."
    );
    metrics::describe_histogram!(
        API_REQUEST_SECONDS,
        metrics::Unit::Seconds,
        "Time taken to answer a request to the API."
    );
    metrics::describe_histogram!(
        "csms_meter_batch_messages",
        "Meter value messages stored in one transaction."
    );
    metrics::describe_gauge!(
        DATABASE_CONNECTIONS,
        "Open connections of the database pool."
    );
    metrics::describe_gauge!(
        DATABASE_CONNECTIONS_IDLE,
        "Idle connections of the database pool."
    );
}
