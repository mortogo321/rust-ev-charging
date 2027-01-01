//! The `csms` program: it puts the parts of the library together, starts them and stops them.

use std::{net::SocketAddr, process::ExitCode, sync::Arc, time::Duration};

use anyhow::{Context, anyhow};
use clap::Parser;
use csms::{
    App, Timing, admin, api,
    config::{Cli, Command, CreateOperator, Serve},
    db,
    gateway::{self, Listener, Peer},
    telemetry,
    webhooks::Webhooks,
};
use tokio::{
    net::TcpListener,
    runtime::Runtime,
    signal::unix::{SignalKind, signal},
    task::{JoinError, JoinHandle},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

/// How long the station connections and the background work have to finish.
const STOP_TIMEOUT: Duration = Duration::from_secs(25);
/// How long the other listeners and then the pool have to close.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

type Server = JoinHandle<std::io::Result<()>>;

fn main() -> anyhow::Result<ExitCode> {
    let cli = Cli::parse();
    let runtime = Runtime::new()?;
    let _context = runtime.enter();
    let _traces = telemetry::init(&cli.telemetry)?;
    Ok(match runtime.block_on(run(cli.command)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(error = format!("{error:#}"), "csms failed");
            ExitCode::FAILURE
        }
    })
}

async fn run(command: Command) -> anyhow::Result<()> {
    match command {
        Command::Serve(options) => serve(options).await,
        Command::Migrate(database) => db::migrate(&database.database_url.0)
            .await
            .context("cannot migrate the database"),
        Command::CreateOperator(options) => create_operator(options).await,
        Command::Openapi => {
            println!("{}", api::document().to_pretty_json()?);
            Ok(())
        }
    }
}

async fn create_operator(options: CreateOperator) -> anyhow::Result<()> {
    let pool = db::connect(options.database.database_url.0, 1)
        .await
        .context("cannot connect to the database")?;
    let added = api::create_operator(
        &pool,
        &options.operator_email,
        options.operator_password.0,
        options.operator_role,
    )
    .await
    .context("cannot add the operator (has `csms migrate` been run?)")?;
    if added {
        tracing::info!("operator added");
    } else {
        tracing::info!("there is an operator with this email address already, nothing was changed");
    }
    Ok(())
}

async fn serve(options: Serve) -> anyhow::Result<()> {
    let tls = match (&options.station_tls_certificate, &options.station_tls_key) {
        (Some(certificate), Some(key)) => Some(gateway::tls(
            certificate,
            key,
            options.station_tls_authorities.as_deref(),
        )?),
        _ => None,
    };
    let webhooks = Webhooks::new(options.webhook_key.0, options.webhook_targets)
        .context("cannot set up TLS for webhooks")?;
    // Before the node registers, so that a port in use leaves no trace of it.
    let stations = bind(options.station_address).await?;
    let operators = bind(options.api_address).await?;
    let admin = bind(options.admin_address).await?;
    let station_address = stations.local_addr()?;
    let api_address = operators.local_addr()?;
    let admin_address = admin.local_addr()?;
    // From here on a signal waits until it can be followed by a clean stop.
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;

    let metrics = telemetry::metrics()?;
    let pool = db::connect(
        options.database.database_url.0,
        options.database_connections,
    )
    .await
    .context("cannot connect to the database")?;
    let app = App::start(pool.clone(), Timing::default(), webhooks)
        .await
        .context("cannot start the node (has `csms migrate` been run?)")?;

    let admin_stop = CancellationToken::new();
    let mut admin_server: Server = tokio::spawn(
        axum::serve(admin, admin::router(Arc::clone(&app), metrics))
            .with_graceful_shutdown(admin_stop.clone().cancelled_owned())
            .into_future(),
    );
    let api_stop = CancellationToken::new();
    let service = api::router(Arc::clone(&app), options.api_proxies)
        .into_make_service_with_connect_info::<SocketAddr>();
    let mut api_server: Server = tokio::spawn(
        axum::serve(operators, service)
            .with_graceful_shutdown(api_stop.clone().cancelled_owned())
            .into_future(),
    );
    let station_stop = CancellationToken::new();
    let service = gateway::router(Arc::clone(&app)).into_make_service_with_connect_info::<Peer>();
    let mut station_server: Server = tokio::spawn(
        axum::serve(Listener::new(stations, tls), service)
            .with_graceful_shutdown(station_stop.clone().cancelled_owned())
            .into_future(),
    );
    tracing::info!(address = %station_address, "listening for stations");
    tracing::info!(address = %api_address, "listening for operators");
    tracing::info!(address = %admin_address, "listening for administration");

    let failure = tokio::select! {
        _ = terminate.recv() => None,
        _ = interrupt.recv() => None,
        end = &mut station_server => Some(ended("station", end)),
        end = &mut api_server => Some(ended("API", end)),
        end = &mut admin_server => Some(ended("admin", end)),
    };

    tracing::info!("stopping");
    station_stop.cancel();
    api_stop.cancel();
    let stopped = timeout(STOP_TIMEOUT, async {
        tokio::join!(app.stop(), finish(&mut station_server));
    })
    .await;
    admin_stop.cancel();
    // A client that never finishes its request must not keep the process alive.
    let _ = timeout(CLOSE_TIMEOUT, async {
        tokio::join!(finish(&mut api_server), finish(&mut admin_server));
    })
    .await;
    let _ = timeout(CLOSE_TIMEOUT, pool.close()).await;

    if let Some(failure) = failure {
        return Err(failure);
    }
    stopped.context("the node did not stop in time")
}

async fn bind(address: SocketAddr) -> anyhow::Result<TcpListener> {
    TcpListener::bind(address)
        .await
        .with_context(|| format!("cannot listen on {address}"))
}

/// Waits for a server that was told to stop, unless its end was already seen.
async fn finish(server: &mut Server) {
    if !server.is_finished() {
        // It was asked to end, so how it does is of no further interest.
        let _ = server.await;
    }
}

fn ended(listener: &str, end: Result<std::io::Result<()>, JoinError>) -> anyhow::Error {
    let cause = match end {
        Ok(Ok(())) => anyhow!("it returned"),
        Ok(Err(error)) => error.into(),
        Err(error) => error.into(),
    };
    cause.context(format!("the {listener} listener ended by itself"))
}
