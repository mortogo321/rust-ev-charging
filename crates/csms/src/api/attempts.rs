//! Limits how often one client may try to sign in.
//!
//! The lock on an account stops guesses at its password. This stops a client that tries a common
//! password on one account after the other.

use std::{
    net::{IpAddr, Ipv6Addr, SocketAddr},
    num::NonZeroU32,
    str,
};

use axum::{
    extract::{ConnectInfo, FromRequestParts},
    http::{HeaderMap, StatusCode, request::Parts},
};
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter, clock::Clock};

use super::{Api, Problem};

const PER_MINUTE: NonZeroU32 = NonZeroU32::new(10).unwrap();
/// With more clients than this, those that have all their attempts back are forgotten.
const REMEMBERED_CLIENTS: usize = 10_000;
/// Whoever has one IPv6 address usually has all that start with the same 64 bits.
const IPV6_NETWORK: u128 = !0 << 64;

const FORWARDED_FOR: &str = "x-forwarded-for";

pub struct Attempts {
    /// How many proxies stand between clients and this server.
    proxies: usize,
    limiter: DefaultKeyedRateLimiter<IpAddr>,
}

impl Attempts {
    pub fn new(proxies: usize) -> Self {
        Self {
            proxies,
            limiter: RateLimiter::keyed(Quota::per_minute(PER_MINUTE)),
        }
    }

    fn count(&self, client: IpAddr) -> Result<(), Problem> {
        if self.limiter.len() > REMEMBERED_CLIENTS {
            self.limiter.retain_recent();
        }
        self.limiter.check_key(&network(client)).map_err(|refusal| {
            tracing::warn!(%client, "too many attempts to sign in");
            let wait = refusal.wait_time_from(self.limiter.clock().now());
            Problem::new(StatusCode::TOO_MANY_REQUESTS).retry_after(wait)
        })
    }
}

/// An attempt to sign in that was counted, with the address it comes from.
pub struct Attempt(pub IpAddr);

impl FromRequestParts<Api> for Attempt {
    type Rejection = Problem;

    async fn from_request_parts(parts: &mut Parts, api: &Api) -> Result<Self, Problem> {
        let ConnectInfo(peer) = ConnectInfo::<SocketAddr>::from_request_parts(parts, api)
            .await
            .map_err(|error| {
                tracing::error!(%error, "the router was started without connection info");
                Problem::new(StatusCode::INTERNAL_SERVER_ERROR)
            })?;
        let client = client(&parts.headers, peer.ip(), api.attempts.proxies);
        api.attempts.count(client)?;
        Ok(Self(client))
    }
}

/// The address of the client. Each proxy adds the address it was called from to the end of the
/// header, and whatever stands before those is what the client claims.
fn client(headers: &HeaderMap, peer: IpAddr, proxies: usize) -> IpAddr {
    let forwarded = proxies.checked_sub(1).and_then(|added_later| {
        let address = headers
            .get_all(FORWARDED_FOR)
            .iter()
            .flat_map(|value| value.as_bytes().split(|&byte| byte == b','))
            .rev()
            .nth(added_later)?;
        str::from_utf8(address.trim_ascii()).ok()?.parse().ok()
    });
    forwarded.unwrap_or(peer).to_canonical()
}

/// What counts as one client.
fn network(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V4(_) => address,
        IpAddr::V6(address) => Ipv6Addr::from_bits(address.to_bits() & IPV6_NETWORK).into(),
    }
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    #[test]
    fn a_client_cannot_choose_its_address() {
        let peer = "10.0.0.1";
        for (proxies, forwarded, expected) in [
            (0, &["1.1.1.1"][..], peer),
            (1, &["1.1.1.1, 2.2.2.2"], "2.2.2.2"),
            (2, &["1.1.1.1, 2.2.2.2, 3.3.3.3"], "2.2.2.2"),
            (2, &["1.1.1.1", "2.2.2.2", "3.3.3.3"], "2.2.2.2"),
            (1, &["::ffff:2.2.2.2"], "2.2.2.2"),
            (1, &["2001:db8::1"], "2001:db8::1"),
            (1, &["1.1.1.1, unknown"], peer),
            (2, &["1.1.1.1"], peer),
            (1, &[], peer),
        ] {
            let headers: HeaderMap = forwarded
                .iter()
                .map(|value| {
                    let name = FORWARDED_FOR.parse().unwrap();
                    (name, HeaderValue::from_static(value))
                })
                .collect();
            let client = client(&headers, peer.parse().unwrap(), proxies);
            let expected: IpAddr = expected.parse().unwrap();
            assert_eq!(client, expected, "{proxies} proxies, {forwarded:?}");
        }
    }

    #[test]
    fn an_ipv6_network_is_one_client() {
        let attempts = Attempts::new(0);
        for host in 1..=10 {
            let client = format!("2001:db8:0:1::{host}").parse().unwrap();
            assert!(attempts.count(client).is_ok());
        }
        assert!(attempts.count("2001:db8:0:1:f::".parse().unwrap()).is_err());
        assert!(attempts.count("2001:db8:0:2::1".parse().unwrap()).is_ok());
    }
}
