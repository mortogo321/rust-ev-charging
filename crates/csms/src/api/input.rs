//! What clients send: bodies, and texts that have to follow rules.

use axum::{
    Json,
    extract::{FromRequest, Request},
    http::StatusCode,
};
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use serde_json::Value;
use utoipa::ToSchema;

use super::Problem;

/// A JSON body. Unlike with [`Json`], the answer to a wrong one names the field.
pub struct Input<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Input<T> {
    type Rejection = Problem;

    async fn from_request(request: Request, state: &S) -> Result<Self, Problem> {
        let Json(body) = Json::<Value>::from_request(request, state)
            .await
            .map_err(|error| Problem::new(error.status()).detail(error.body_text()))?;
        serde_path_to_error::deserialize(body)
            .map(Self)
            .map_err(|error| {
                let path = error.path().clone();
                let detail = error.into_inner().to_string();
                if path.iter().next().is_some() {
                    Problem::invalid(path.to_string(), detail)
                } else {
                    Problem::new(StatusCode::UNPROCESSABLE_ENTITY).detail(detail)
                }
            })
    }
}

/// For a field that may be `null` but not missing: an edit replaces the whole record, so a field that
/// was forgotten must not clear anything.
pub fn nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer)
}

/// What an operator calls something.
#[derive(Debug, Clone, Deserialize, sqlx::Type, ToSchema)]
#[serde(try_from = "String")]
#[sqlx(transparent)]
#[schema(min_length = 1, max_length = 100)]
pub struct Name(String);

impl TryFrom<String> for Name {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let text = text.trim();
        if !(1..=100).contains(&text.chars().count()) {
            return Err("a name has 1 to 100 characters");
        }
        if text.contains(char::is_control) {
            return Err("a name has no control characters");
        }
        Ok(Self(text.to_owned()))
    }
}

/// The address with which an operator signs in. Its case does not matter.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::Type, ToSchema)]
#[serde(try_from = "String")]
#[sqlx(transparent)]
#[schema(format = Email, max_length = 254)]
pub struct Email(String);

impl TryFrom<String> for Email {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let complete = text.split_once('@').is_some_and(|(name, host)| {
            !name.is_empty() && !host.is_empty() && !host.contains('@')
        });
        // Visible ASCII, because lower case has to mean the same here and in the database.
        if !complete || text.len() > 254 || !text.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err("not an email address");
        }
        Ok(Self(text.to_ascii_lowercase()))
    }
}
