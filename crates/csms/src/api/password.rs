//! Passwords, hashed with Argon2id.

use std::sync::LazyLock;

use argon2::{Argon2, PasswordHasher, PasswordVerifier};
use serde::Deserialize;
use tokio::{sync::Semaphore, task::spawn_blocking};
use utoipa::ToSchema;

/// Each hash takes 19 MiB and keeps a core busy for some 20 ms, which the stations need as well.
static HASHING: Semaphore = Semaphore::const_new(2);

/// Stands in for the hash of an operator who does not exist, so that the answer takes as long.
static DUMMY: LazyLock<String> = LazyLock::new(|| compute(""));

/// A password that somebody chooses. Its length is the only rule, as NIST SP 800-63B recommends.
#[derive(Clone, Deserialize, ToSchema)]
#[serde(try_from = "String")]
#[schema(format = Password, min_length = 15, max_length = 128)]
pub struct NewPassword(String);

impl TryFrom<String> for NewPassword {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        if (15..=128).contains(&text.chars().count()) {
            Ok(Self(text))
        } else {
            Err("a password has 15 to 128 characters")
        }
    }
}

pub(super) async fn hash(password: NewPassword) -> String {
    blocking(move || compute(&password.0)).await
}

/// Returns the hash if the password matches it. Takes as long without one.
pub(super) async fn verify(password: String, hash: Option<String>) -> Option<String> {
    blocking(move || {
        let expected = hash.as_deref().unwrap_or(&DUMMY);
        let matches = Argon2::default()
            .verify_password(password.as_bytes(), expected)
            .is_ok();
        hash.filter(|_| matches)
    })
    .await
}

fn compute(password: &str) -> String {
    Argon2::default()
        .hash_password(password.as_bytes())
        .expect("the default parameters are valid")
        .to_string()
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let permit = HASHING.acquire().await.expect("it is never closed");
    spawn_blocking(move || {
        // Returned by the thread, which goes on when the client hangs up.
        let _permit = permit;
        work()
    })
    .await
    .expect("hashing does not panic")
}
