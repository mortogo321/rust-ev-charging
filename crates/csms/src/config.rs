//! What the program is told on its command line and in its environment.

use std::{ffi::OsStr, fmt, net::SocketAddr, path::PathBuf};

use clap::{
    Arg, Args, Parser, Subcommand, ValueEnum, builder::TypedValueParser, error::ErrorKind,
    value_parser,
};
use sqlx::postgres::PgConnectOptions;

use crate::{
    api::{Email, NewPassword, Role},
    webhooks::Targets,
};

const DEFAULT_DATABASE_CONNECTIONS: u32 = 20;
/// One connection belongs to the notification listener.
const MIN_DATABASE_CONNECTIONS: i64 = 2;

/// Management system for EV charging stations.
#[derive(Debug, Parser)]
#[command(version)]
pub struct Cli {
    #[command(flatten)]
    pub telemetry: Telemetry,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run a node of the server.
    Serve(Serve),
    /// Bring the database schema up to date.
    Migrate(Database),
    /// Add an operator, unless there is one with the same email address.
    CreateOperator(CreateOperator),
    /// Print the OpenAPI description of the HTTP API.
    Openapi,
}

#[derive(Debug, Args)]
pub struct Serve {
    #[command(flatten)]
    pub database: Database,
    /// Size of the connection pool.
    #[arg(
        long,
        env,
        default_value_t = DEFAULT_DATABASE_CONNECTIONS,
        value_parser = value_parser!(u32).range(MIN_DATABASE_CONNECTIONS..)
    )]
    pub database_connections: u32,
    /// Where stations connect.
    #[arg(long, env, default_value = "0.0.0.0:9000")]
    pub station_address: SocketAddr,
    /// PEM file with the certificate chain shown to stations. Without it they connect unencrypted.
    #[arg(long, env, requires = "station_tls_key")]
    pub station_tls_certificate: Option<PathBuf>,
    /// PEM file with the private key of that certificate.
    #[arg(long, env, requires = "station_tls_certificate")]
    pub station_tls_key: Option<PathBuf>,
    /// PEM file with the authorities that may issue station certificates.
    #[arg(long, env, requires = "station_tls_certificate")]
    pub station_tls_authorities: Option<PathBuf>,
    /// Where operators connect. Not encrypted, so a proxy has to do that: browsers only accept the
    /// session cookie over TLS or from localhost.
    #[arg(long, env, default_value = "127.0.0.1:8080")]
    pub api_address: SocketAddr,
    /// How many proxies are in front of it. It has to be the exact number, because each one adds an
    /// address to X-Forwarded-For and clients can make up the ones before.
    #[arg(long, env, default_value_t = 0)]
    pub api_proxies: usize,
    /// Where metrics and health checks are served.
    #[arg(long, env, default_value = "127.0.0.1:9090")]
    pub admin_address: SocketAddr,
    /// 32 random bytes in hexadecimal, from which the secrets of webhooks are derived. Every node
    /// needs the same, and a new key gives every webhook a new secret.
    #[arg(long, env, hide_env_values = true, value_parser = WEBHOOK_KEY)]
    pub webhook_key: Secret<[u8; 32]>,
    /// Where webhooks may point to.
    #[arg(long, env, value_enum, default_value_t = Targets::Public)]
    pub webhook_targets: Targets,
}

#[derive(Debug, Args)]
pub struct CreateOperator {
    #[command(flatten)]
    pub database: Database,
    /// The address with which the operator signs in.
    #[arg(long, env, value_parser = |text: &str| Email::try_from(text.to_owned()))]
    pub operator_email: Email,
    /// 15 to 128 characters. Other users of this computer can read command lines, so better put it
    /// into the environment.
    #[arg(long, env, hide_env_values = true, value_parser = OPERATOR_PASSWORD)]
    pub operator_password: Secret<NewPassword>,
    /// What the operator may do.
    #[arg(long, env, value_enum, default_value_t = Role::Admin)]
    pub operator_role: Role,
}

#[derive(Debug, Args)]
pub struct Database {
    /// PostgreSQL connection URL.
    #[arg(long, env, hide_env_values = true, value_parser = DATABASE_URL)]
    pub database_url: Secret<PgConnectOptions>,
}

/// How the program reports what it does.
#[derive(Debug, Args)]
pub struct Telemetry {
    /// Format of the log on stderr. `RUST_LOG` filters it.
    #[arg(long, env, global = true, value_enum, default_value_t = LogFormat::Text)]
    pub log_format: LogFormat,
    /// OTLP gRPC endpoint for traces. Without it none are exported.
    #[arg(long, env, global = true)]
    pub otel_exporter_otlp_endpoint: Option<String>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum LogFormat {
    Text,
    Json,
}

/// A value that stays out of `Debug` output.
#[derive(Clone)]
pub struct Secret<T>(pub T);

impl<T> fmt::Debug for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// Parses a [`Secret`]. The parsers of clap quote a refused value in their error.
#[derive(Clone)]
struct SecretParser<T> {
    parse: fn(&str) -> Option<T>,
    refusal: &'static str,
}

const DATABASE_URL: SecretParser<PgConnectOptions> = SecretParser {
    parse: |url| url.parse().ok(),
    refusal: "DATABASE_URL is not a PostgreSQL connection URL\n",
};

const WEBHOOK_KEY: SecretParser<[u8; 32]> = SecretParser {
    parse: |digits| hex::decode(digits).ok()?.try_into().ok(),
    refusal: "WEBHOOK_KEY is not 64 hexadecimal digits\n",
};

const OPERATOR_PASSWORD: SecretParser<NewPassword> = SecretParser {
    parse: |text| text.to_owned().try_into().ok(),
    refusal: "OPERATOR_PASSWORD does not have 15 to 128 characters\n",
};

impl<T: Clone + Send + Sync + 'static> TypedValueParser for SecretParser<T> {
    type Value = Secret<T>;

    fn parse_ref(
        &self,
        command: &clap::Command,
        _argument: Option<&Arg>,
        value: &OsStr,
    ) -> Result<Secret<T>, clap::Error> {
        value
            .to_str()
            .and_then(self.parse)
            .map(Secret)
            .ok_or_else(|| {
                clap::Error::raw(ErrorKind::ValueValidation, self.refusal).with_cmd(command)
            })
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn the_command_line_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn a_certificate_without_its_key_is_refused() {
        let error = Cli::try_parse_from([
            "csms",
            "serve",
            "--database-url=postgres://localhost/csms",
            &format!("--webhook-key={}", "0".repeat(64)),
            "--station-tls-certificate=certificate.pem",
        ])
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
        assert!(error.to_string().contains("--station-tls-key"));
    }
}
