//! The HTTP API, for operators and for their programs.
//!
//! Everything is below `/api`, and the routes describe themselves in `/api/openapi.json`. Nothing
//! is public unless it says so, see [`access`], and whatever fails answers with a [`Problem`].

mod access;
mod attempts;
mod commands;
mod events;
mod input;
mod live;
mod login;
mod operators;
mod overview;
mod page;
mod password;
mod problem;
mod sessions;
mod sites;
mod stations;
mod tariffs;
mod tokens;
mod webhooks;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Router,
    extract::{DefaultBodyLimit, FromRef, MatchedPath, Request},
    http::{
        HeaderValue, Method, StatusCode,
        header::{CACHE_CONTROL, X_CONTENT_TYPE_OPTIONS},
    },
    middleware::{Next, from_fn, from_fn_with_state, map_response},
    response::Response,
};
use tower::limit::GlobalConcurrencyLimitLayer;
use tower_http::{
    catch_panic::CatchPanicLayer, compression::CompressionLayer, csrf::CsrfLayer,
    set_header::SetResponseHeaderLayer, timeout::TimeoutLayer,
};
use tracing::{Instrument, field::Empty};
use utoipa::openapi::{
    ComponentsBuilder, Info, OpenApi, OpenApiBuilder, Server,
    security::{ApiKey, ApiKeyValue, SecurityScheme},
};
use utoipa_axum::router::OpenApiRouter;
use utoipa_swagger_ui::SwaggerUi;

pub use self::{access::Role, input::Email, operators::create_operator, password::NewPassword};
use self::{attempts::Attempts, problem::Problem};
use crate::{App, telemetry::API_REQUEST_SECONDS};

const PREFIX: &str = "/api";
/// Longer than the database may take for any statement.
const TIMEOUT: Duration = Duration::from_secs(15);
/// Far more than any request here needs.
const MAX_BODY_BYTES: usize = 64 * 1024;

/// What the handlers share.
#[derive(Clone, FromRef)]
struct Api {
    app: Arc<App>,
    attempts: Arc<Attempts>,
}

/// Where operators connect, behind this many proxies. Needs the address of the peer as connection
/// info.
pub fn router(app: Arc<App>, proxies: usize) -> Router {
    // The stations keep the other half of the connections, whatever the operators are up to.
    let concurrency = app.db.options().get_max_connections().div_ceil(2);
    let state = Api {
        app: app.clone(),
        attempts: Arc::new(Attempts::new(proxies)),
    };
    let (routes, document) = routes().split_for_parts();
    // Every layer wraps the ones above it. They are added one by one because a request only then
    // waits for its slot inside the timeout.
    let api = routes
        .route_layer(from_fn_with_state(app, access::authenticate))
        .fallback(async || StatusCode::NOT_FOUND)
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(CatchPanicLayer::new())
        .layer(GlobalConcurrencyLimitLayer::new(concurrency as usize))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::SERVICE_UNAVAILABLE,
            TIMEOUT,
        ))
        .layer(CsrfLayer::new())
        .layer(map_response(problem::explain))
        .layer(CompressionLayer::new())
        .layer(SetResponseHeaderLayer::overriding(
            CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(from_fn(observe))
        .with_state(state);
    Router::new()
        .nest(PREFIX, api)
        .merge(SwaggerUi::new("/docs").url("/api/openapi.json", document))
}

/// Describes the API in the form of OpenAPI 3.1.
pub fn document() -> OpenApi {
    routes().into_openapi()
}

fn routes() -> OpenApiRouter<Api> {
    let cookie = ApiKey::Cookie(ApiKeyValue::new(access::COOKIE));
    let components = ComponentsBuilder::new()
        .schema_from::<Problem>()
        .security_scheme(access::SECURITY_SCHEME, SecurityScheme::ApiKey(cookie))
        .build();
    let base = OpenApiBuilder::new()
        .info(Info::new("csms", env!("CARGO_PKG_VERSION")))
        .servers(Some([Server::new(PREFIX)]))
        .components(Some(components))
        .build();
    [
        login::routes(),
        overview::routes(),
        live::routes(),
        sites::routes(),
        stations::routes(),
        commands::routes(),
        sessions::routes(),
        tariffs::routes(),
        tokens::routes(),
        events::routes(),
        webhooks::routes(),
        operators::routes(),
    ]
    .into_iter()
    .fold(OpenApiRouter::with_openapi(base), |router, part| {
        router.merge(part.finish())
    })
}

/// Measures a request, and puts what is logged meanwhile into context.
async fn observe(route: Option<MatchedPath>, request: Request, next: Next) -> Response {
    let route = route.as_ref().map_or("unknown", MatchedPath::as_str);
    // Clients can invent methods, and each one would become a metric of its own.
    let method = match *request.method() {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        _ => "other",
    };
    let span = tracing::info_span!("api.request", method, route, status = Empty);
    let started = Instant::now();
    let response = next.run(request).instrument(span.clone()).await;
    let status = response.status();
    span.record("status", status.as_u16());
    metrics::histogram!(
        API_REQUEST_SECONDS,
        "method" => method,
        "route" => route.to_owned(),
        "status" => status.as_str().to_owned(),
    )
    .record(started.elapsed());
    response
}
