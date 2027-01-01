//! Makes sure that a connection comes from the station it claims to be.

use axum::{
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, prelude::BASE64_STANDARD};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::Peer;
use crate::App;

const KEY_BYTES: usize = 20;
pub type Key = [u8; KEY_BYTES];
type KeyHash = [u8; 32];

/// Anyone can knock. This keeps them from using up the database connections that the connected
/// stations need, and still allows for thousands of handshakes a second.
static LOOKUPS: Semaphore = Semaphore::const_new(4);

pub(super) enum Refusal {
    /// Does not say what was wrong, only the log does.
    Unauthorized,
    Unavailable,
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        match self {
            Self::Unauthorized => {
                let challenge = [(header::WWW_AUTHENTICATE, r#"Basic realm="ocpp""#)];
                (StatusCode::UNAUTHORIZED, challenge).into_response()
            }
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }
}

/// Station keys are random and long, so unlike a password a fast hash protects them.
pub fn hash_key(key: &Key) -> KeyHash {
    Sha256::digest(key).into()
}

/// Whether OCPP allows a text as the name of a station.
pub fn is_identity(text: &str) -> bool {
    (1..=48).contains(&text.len())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"*_=:+|@.-".contains(&byte))
}

/// A station that has proved who it is, and with what. That may change before the station is
/// claimed, so the claim checks it again.
pub(super) struct Admission {
    pub station: Uuid,
    /// `None` for a client certificate.
    pub key_hash: Option<KeyHash>,
}

/// Admits the station that connects as `identity`, if it proves to be that station.
pub(super) async fn authenticate(
    app: &App,
    identity: &str,
    peer: &Peer,
    headers: &HeaderMap,
) -> Result<Admission, Refusal> {
    let refuse = |reason| {
        tracing::info!(identity, address = %peer.address, reason, "station refused");
        Refusal::Unauthorized
    };
    if !is_identity(identity) {
        return Err(refuse("not a valid identity"));
    }
    let station = {
        let _permit = LOOKUPS.acquire().await;
        sqlx::query!(
            "SELECT id, key_hash, requires_certificate, enabled FROM stations WHERE identity = $1",
            identity,
        )
        .fetch_optional(&app.db)
        .await
        .map_err(|error| {
            tracing::error!(identity, %error, "station not authenticated");
            Refusal::Unavailable
        })?
    };

    // Always compared, so that the time it takes does not tell which stations exist.
    let sent = key(headers, identity).as_ref().map(hash_key);
    let expected = station
        .as_ref()
        .map_or(&[0; 32][..], |station| &station.key_hash);
    let key_matches = bool::from(sent.unwrap_or_default().ct_eq(expected)) && sent.is_some();

    let station = station.ok_or_else(|| refuse("unknown station"))?;
    if !station.enabled {
        return Err(refuse("disabled"));
    }
    let admit = |key_hash| Admission {
        station: station.id,
        key_hash,
    };
    match &peer.certificate {
        Some(name) if **name == *identity => Ok(admit(None)),
        Some(_) => Err(refuse("certificate of another station")),
        None if station.requires_certificate => Err(refuse("no certificate")),
        None if key_matches => Ok(admit(sent)),
        None => Err(refuse("wrong key")),
    }
}

/// The key in a basic authorization header. Some stations send its bytes, others their hexadecimal
/// form.
fn key(headers: &HeaderMap, identity: &str) -> Option<Key> {
    let header = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, credentials) = header.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let credentials = BASE64_STANDARD.decode(credentials.trim()).ok()?;
    // An identity may contain colons, so the first one does not have to be the separator.
    let password = credentials
        .strip_prefix(identity.as_bytes())?
        .strip_prefix(b":")?;
    password.try_into().ok().or_else(|| {
        let mut key = Key::default();
        hex::decode_to_slice(password, &mut key).ok()?;
        Some(key)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: Key = *b"\x00\xff a 20 byte key :)\n";

    fn headers(credentials: &[u8]) -> HeaderMap {
        let value = format!("Basic {}", BASE64_STANDARD.encode(credentials));
        HeaderMap::from_iter([(header::AUTHORIZATION, value.parse().unwrap())])
    }

    #[test]
    fn keys_are_accepted_as_bytes_and_as_hexadecimal() {
        let raw = [b"CP:1:".as_slice(), &KEY].concat();
        assert_eq!(key(&headers(&raw), "CP:1"), Some(KEY));
        let text = format!("CP:1:{}", hex::encode_upper(KEY));
        assert_eq!(key(&headers(text.as_bytes()), "CP:1"), Some(KEY));
    }

    #[test]
    fn a_key_only_counts_for_the_station_in_the_address() {
        let raw = [b"CP:1:".as_slice(), &KEY].concat();
        assert_eq!(key(&headers(&raw), "CP"), None);
        assert_eq!(key(&headers(&raw), "CP:2"), None);
        assert_eq!(key(&HeaderMap::new(), "CP:1"), None);
    }

    #[test]
    fn identities_are_what_the_database_accepts() {
        for (text, valid) in [
            ("CP-001", true),
            ("TH*ABC*E1@x.y|z=+_:", true),
            ("", false),
            ("a b", false),
            ("a/b", false),
            ("ก", false),
        ] {
            assert_eq!(is_identity(text), valid, "{text}");
        }
        assert!(is_identity(&"x".repeat(48)));
        assert!(!is_identity(&"x".repeat(49)));
    }
}
