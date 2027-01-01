//! What whoever runs a node asks it: its metrics, whether it runs and whether it is ready. It has a
//! listener of its own, which is not for the public.

use std::{sync::Arc, time::Duration};

use axum::{Router, extract::State, http::StatusCode, routing::get};
use metrics_exporter_prometheus::PrometheusHandle;
use tokio::time::timeout;

use crate::{
    App,
    telemetry::{DATABASE_CONNECTIONS, DATABASE_CONNECTIONS_IDLE},
};

const DATABASE_PATIENCE: Duration = Duration::from_secs(2);

pub fn router(app: Arc<App>, metrics: PrometheusHandle) -> Router {
    let render = {
        let app = app.clone();
        move || async move {
            #[expect(clippy::cast_precision_loss, reason = "a pool is small")]
            {
                metrics::gauge!(DATABASE_CONNECTIONS).set(f64::from(app.db.size()));
                metrics::gauge!(DATABASE_CONNECTIONS_IDLE).set(app.db.num_idle() as f64);
            }
            metrics.render()
        }
    };
    Router::new()
        .route("/metrics", get(render))
        .route("/healthz", get(async || StatusCode::OK))
        .route("/readyz", get(ready))
        .with_state(app)
}

async fn ready(State(app): State<Arc<App>>) -> (StatusCode, &'static str) {
    if app.shutdown.is_cancelled() {
        return (StatusCode::SERVICE_UNAVAILABLE, "stopping");
    }
    let query = sqlx::query("SELECT 1").execute(&app.db);
    match timeout(DATABASE_PATIENCE, query).await {
        Ok(Ok(_)) => (StatusCode::OK, "ready"),
        _ => (StatusCode::SERVICE_UNAVAILABLE, "database"),
    }
}
