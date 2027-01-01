//! Who may do what.
//!
//! [`Routes`] is the only way to add a route, and it asks for the role that the route needs. The
//! same argument ends up in the check and in the document, so neither can be forgotten.

use std::sync::Arc;

use axum::{
    extract::{FromRequestParts, Request, State},
    http::{HeaderMap, StatusCode, header, request::Parts},
    middleware::{Next, from_fn_with_state},
    response::Response,
};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use utoipa::{
    ToSchema,
    openapi::{
        path::{Operation, PathItem},
        security::SecurityRequirement,
    },
};
use utoipa_axum::router::{OpenApiRouter, UtoipaMethodRouter};
use uuid::Uuid;

use super::{Api, Email, Problem};
use crate::{
    App,
    events::{Event, Kind},
};

/// With this prefix a browser only accepts the cookie over TLS, and only from this very host.
pub const COOKIE: &str = "__Host-session";
/// What the document calls the cookie.
pub const SECURITY_SCHEME: &str = "session";

/// What an operator may do. Every role includes the ones before it.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    sqlx::Type,
    ToSchema,
    ValueEnum,
)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "operator_role", rename_all = "snake_case")]
pub enum Role {
    /// Watches.
    Viewer,
    /// Runs the stations.
    Operator,
    /// Decides who else has access.
    Admin,
}

impl Role {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Operator => "operator",
            Self::Admin => "admin",
        }
    }
}

/// Whoever makes the request.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct Operator {
    pub id: Uuid,
    pub email: Email,
    pub role: Role,
}

impl Operator {
    /// The audit record of a change. `record` is what was changed, as it is now.
    pub fn action(&self, name: &str, record: impl Serialize) -> Event {
        Event {
            kind: Kind::OperatorAction,
            station: None,
            session: None,
            operator: Some(self.id),
            data: json!({ "action": name, "record": record }),
        }
    }
}

impl<S: Sync> FromRequestParts<S> for Operator {
    type Rejection = Problem;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Problem> {
        parts
            .extensions
            .get()
            .cloned()
            .ok_or_else(|| Problem::new(StatusCode::UNAUTHORIZED))
    }
}

/// All that the database knows of a cookie. A fast hash protects it, because it is long and random.
pub fn hash_session(cookie: &[u8]) -> [u8; 32] {
    Sha256::digest(cookie).into()
}

/// Returns the hash of the session cookie.
pub fn session(headers: &HeaderMap) -> Option<[u8; 32]> {
    headers
        .get_all(header::COOKIE)
        .iter()
        // As bytes, because the cookies of others next to it may not be text.
        .flat_map(|cookies| cookies.as_bytes().split(|&byte| byte == b';'))
        .find_map(|cookie| {
            cookie
                .trim_ascii()
                .strip_prefix(COOKIE.as_bytes())?
                .strip_prefix(b"=")
        })
        .map(hash_session)
}

/// Finds out who makes a request. Whether that is enough is for [`require`] to say.
pub async fn authenticate(
    State(app): State<Arc<App>>,
    mut request: Request,
    next: Next,
) -> Result<Response, Problem> {
    if let Some(session) = session(request.headers()) {
        let operator = sqlx::query_as!(
            Operator,
            r#"SELECT o.id, o.email AS "email: Email", o.role AS "role: Role"
            FROM operator_sessions s JOIN operators o ON o.id = s.operator_id
            WHERE s.token_hash = $1 AND s.expires_at > now() AND o.enabled"#,
            &session[..],
        )
        .fetch_optional(&app.db)
        .await?;
        if let Some(operator) = operator {
            request.extensions_mut().insert(operator);
        }
    }
    Ok(next.run(request).await)
}

async fn require(
    State(needed): State<Role>,
    operator: Operator,
    request: Request,
    next: Next,
) -> Result<Response, Problem> {
    if operator.role < needed {
        let detail = format!("needs the role {}", needed.as_str());
        return Err(Problem::new(StatusCode::FORBIDDEN).detail(detail));
    }
    Ok(next.run(request).await)
}

/// The routes of one part of the API.
pub struct Routes {
    tag: &'static str,
    router: OpenApiRouter<Api>,
}

impl Routes {
    pub fn new(tag: &'static str) -> Self {
        Self {
            tag,
            router: OpenApiRouter::new(),
        }
    }

    /// Adds routes for operators with this role or a higher one.
    pub fn allow(self, role: Role, (schemas, paths, methods): UtoipaMethodRouter<Api>) -> Self {
        let methods = methods.route_layer(from_fn_with_state(role, require));
        let security = SecurityRequirement::new(SECURITY_SCHEME, [role.as_str()]);
        self.add((schemas, paths, methods), vec![security])
    }

    /// Adds routes for everybody.
    pub fn public(self, routes: UtoipaMethodRouter<Api>) -> Self {
        self.add(routes, Vec::new())
    }

    fn add(
        mut self,
        (schemas, mut paths, methods): UtoipaMethodRouter<Api>,
        security: Vec<SecurityRequirement>,
    ) -> Self {
        for operation in paths.paths.values_mut().flat_map(operations) {
            // The name of the handler, which is only unique within its module.
            let handler = operation.operation_id.take().unwrap_or_default();
            operation.operation_id = Some(format!("{}_{handler}", self.tag));
            operation.tags = Some(vec![self.tag.to_owned()]);
            operation.security = Some(security.clone());
            operation
                .responses
                .responses
                .insert("default".to_owned(), Problem::response().into());
        }
        self.router = self.router.routes((schemas, paths, methods));
        self
    }

    pub fn finish(self) -> OpenApiRouter<Api> {
        self.router
    }
}

fn operations(item: &mut PathItem) -> impl Iterator<Item = &mut Operation> {
    [
        &mut item.get,
        &mut item.put,
        &mut item.post,
        &mut item.delete,
        &mut item.options,
        &mut item.head,
        &mut item.patch,
        &mut item.trace,
        &mut item.query,
    ]
    .into_iter()
    .flatten()
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    #[test]
    fn the_session_is_found_among_other_cookies() {
        for (cookies, found) in [
            (&[b"__Host-session=abc".as_slice()][..], true),
            (&[b"a=1; __Host-session=abc; b=2"], true),
            (&[b"a=\xff\xfe;__Host-session=abc"], true),
            // HTTP/2 may split the header.
            (&[b"a=1", b"__Host-session=abc"], true),
            (&[b"session=abc"], false),
            (&[b"__Host-session2=abc"], false),
            (&[b"a=__Host-session=abc"], false),
            (&[], false),
        ] {
            let headers: HeaderMap = cookies
                .iter()
                .map(|value| (header::COOKIE, HeaderValue::from_bytes(value).unwrap()))
                .collect();
            let expected = found.then(|| hash_session(b"abc"));
            assert_eq!(session(&headers), expected, "{headers:?}");
        }
    }
}
