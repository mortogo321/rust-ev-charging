//! What can go wrong with a request, told in the form of RFC 9457.

use std::{borrow::Cow, time::Duration};

use axum::{
    Json,
    body::to_bytes,
    http::{
        HeaderValue, StatusCode,
        header::{CONTENT_LENGTH, CONTENT_TYPE, RETRY_AFTER},
    },
    response::{IntoResponse, Response},
};
use serde::Serialize;
use sqlx::error::{DatabaseError, ErrorKind};
use utoipa::{
    ToSchema,
    openapi::{self, ContentBuilder, Ref, ResponseBuilder},
};

const MEDIA_TYPE: &str = "application/problem+json";
/// The rejections of the framework are a few words long.
const MAX_REJECTION_BYTES: usize = 4 * 1024;

/// The answer to every request that failed.
#[derive(Debug, Serialize, ToSchema)]
pub struct Problem {
    /// The name of the status.
    title: &'static str,
    #[schema(minimum = 400, maximum = 599)]
    status: u16,
    /// What was wrong with this request.
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<Cow<'static, str>>,
    /// The part of the request that has to change, such as `elements[0].price`.
    #[serde(skip_serializing_if = "Option::is_none")]
    field: Option<Cow<'static, str>>,
    #[serde(skip)]
    retry_after: Option<Duration>,
}

impl Problem {
    pub fn new(status: StatusCode) -> Self {
        Self {
            title: status.canonical_reason().unwrap_or("Error"),
            status: status.as_u16(),
            detail: None,
            field: None,
            retry_after: None,
        }
    }

    /// Something in the request is well formed, but not acceptable.
    pub fn invalid(
        field: impl Into<Cow<'static, str>>,
        detail: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY)
            .field(field)
            .detail(detail)
    }

    pub fn detail(mut self, detail: impl Into<Cow<'static, str>>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn field(mut self, field: impl Into<Cow<'static, str>>) -> Self {
        self.field = Some(field.into());
        self
    }

    pub fn retry_after(mut self, wait: Duration) -> Self {
        self.retry_after = Some(wait);
        self
    }

    /// How the document describes it.
    pub fn response() -> openapi::Response {
        let schema = Ref::from_schema_name(Self::name());
        ResponseBuilder::new()
            .description("The request failed.")
            .content(
                MEDIA_TYPE,
                ContentBuilder::new().schema(Some(schema)).build(),
            )
            .build()
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let retry_after = self
            .retry_after
            // Rounded up, because a client that comes back too early fails again.
            .map(|wait| [(RETRY_AFTER, (wait.as_secs() + 1).to_string())]);
        let media_type = [(CONTENT_TYPE, HeaderValue::from_static(MEDIA_TYPE))];
        (status, retry_after, media_type, Json(self)).into_response()
    }
}

impl From<sqlx::Error> for Problem {
    fn from(error: sqlx::Error) -> Self {
        let status = match &error {
            sqlx::Error::RowNotFound => return Self::new(StatusCode::NOT_FOUND),
            sqlx::Error::Database(error) => match error.kind() {
                ErrorKind::UniqueViolation => {
                    let taken = Self::new(StatusCode::CONFLICT).detail("is already taken");
                    return match column(&**error, "_key") {
                        Some(column) => taken.field(column),
                        None => taken,
                    };
                }
                ErrorKind::ForeignKeyViolation => {
                    let missing =
                        Self::new(StatusCode::UNPROCESSABLE_ENTITY).detail("does not exist");
                    return match column(&**error, "_fkey") {
                        Some(column) => missing.field(column),
                        None => missing,
                    };
                }
                _ => refusal(&**error),
            },
            sqlx::Error::Io(_)
            | sqlx::Error::Tls(_)
            | sqlx::Error::PoolTimedOut
            | sqlx::Error::PoolClosed
            | sqlx::Error::WorkerCrashed => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        tracing::error!(%error, "request failed");
        Self::new(status)
    }
}

/// The column of a constraint that has the name PostgreSQL gives it, `table_column_suffix`.
fn column(error: &dyn DatabaseError, suffix: &str) -> Option<String> {
    let column = error
        .constraint()?
        .strip_prefix(error.table()?)?
        .strip_prefix('_')?
        .strip_suffix(suffix)?;
    Some(column.to_owned())
}

/// Judges an error by its class, the first two characters of its code.
fn refusal(error: &dyn DatabaseError) -> StatusCode {
    match error.code().as_deref().and_then(|code| code.get(..2)) {
        // A value that no column can hold, such as a date in the year 200000.
        Some("22") => StatusCode::UNPROCESSABLE_ENTITY,
        // A deadlock, no resources, a lock not obtained in time, a statement cancelled. All of them
        // pass.
        Some("40" | "53" | "55" | "57") => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Turns the failures that handlers never see, such as an unknown path or a panic, into problems.
pub async fn explain(response: Response) -> Response {
    let status = response.status();
    let failed = status.is_client_error() || status.is_server_error();
    if !failed
        || response
            .headers()
            .get(CONTENT_TYPE)
            .is_some_and(|it| it == MEDIA_TYPE)
    {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let mut problem = Problem::new(status);
    // What a rejection says helps the client. What a failed server says is none of its business.
    if status.is_client_error()
        && let Ok(text) = to_bytes(body, MAX_REJECTION_BYTES).await
        && let Ok(text) = String::from_utf8(text.into())
        && !text.is_empty()
    {
        problem = problem.detail(text);
    }
    let mut answer = problem.into_response();
    parts.headers.remove(CONTENT_TYPE);
    parts.headers.remove(CONTENT_LENGTH);
    answer.headers_mut().extend(parts.headers);
    answer
}
