//! Where a webhook may point to.
//!
//! Whoever may create a webhook chooses where this server sends requests, so without a check they
//! could reach what only the server can reach. Names are checked by the resolver of the HTTP client,
//! so that the checked address is the one that is used: a second lookup could answer differently.
//! Literal addresses are never resolved and are checked with the URL.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use reqwest::{
    Url,
    dns::{Addrs, Name, Resolve, Resolving},
};

/// Which destinations are allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Targets {
    /// HTTPS to addresses on the public internet.
    Public,
    /// Anything reachable over HTTP or HTTPS, for development and tests.
    Any,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum UrlError {
    #[error("not a valid URL")]
    Invalid,
    #[error("the URL must use https")]
    Scheme,
    #[error("the URL must not contain a user name or password")]
    UserInfo,
    #[error(transparent)]
    NotPublic(#[from] NotPublic),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("address is not public")]
pub struct NotPublic;

/// Checks everything that needs no lookup.
pub(super) fn check(targets: Targets, url: &str) -> Result<Url, UrlError> {
    let url = Url::parse(url).map_err(|_| UrlError::Invalid)?;
    match (url.scheme(), targets) {
        ("https", _) | ("http", Targets::Any) => {}
        _ => return Err(UrlError::Scheme),
    }
    if targets == Targets::Any {
        return Ok(url);
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(UrlError::UserInfo);
    }
    // The parser has brought every notation of a literal address to the usual one, and the
    // client takes the host for an address exactly if it parses as one here.
    let host = url.host_str().ok_or(UrlError::Invalid)?;
    let literal: Option<IpAddr> = host.trim_matches(['[', ']']).parse().ok();
    if literal.is_some_and(|address| !is_public(address)) {
        return Err(NotPublic.into());
    }
    Ok(url)
}

/// Refuses a name if any of its addresses is not public.
pub(super) struct PublicResolver;

impl Resolve for PublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            // The client replaces the port.
            let addresses: Vec<_> = tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            if !addresses.iter().all(|address| is_public(address.ip())) {
                return Err(NotPublic.into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_v4(address),
        IpAddr::V6(address) => is_public_v6(address),
    }
}

fn is_public_v4(address: Ipv4Addr) -> bool {
    let special = match address.octets() {
        // "This network" and shared address space.
        [0, ..] | [100, 64..=127, ..] => true,
        // Protocol assignments, 6to4 relays and benchmarking.
        [192, 0, 0, _] | [192, 88, 99, _] | [198, 18 | 19, ..] => true,
        // Multicast, reserved and broadcast.
        [224..=u8::MAX, ..] => true,
        _ => false,
    };
    !(special
        || address.is_private()
        || address.is_loopback()
        || address.is_link_local()
        || address.is_documentation())
}

/// Only global unicast counts, which leaves out every form that embeds an IPv4 address except 6to4.
fn is_public_v6(address: Ipv6Addr) -> bool {
    let [first, second, ..] = address.segments();
    let global_unicast = first & 0xe000 == 0x2000;
    let special = match first {
        // Protocol assignments (2001::/23) and documentation (2001:db8::/32).
        0x2001 => second < 0x0200 || second == 0x0db8,
        // 6to4.
        0x2002 => true,
        // Documentation (3fff::/20).
        0x3fff => second < 0x1000,
        _ => false,
    };
    global_unicast && !special
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_addresses_on_the_public_internet_are_public() {
        let public = [
            "1.1.1.1",
            "93.184.216.34",
            "100.63.255.255",
            "100.128.0.0",
            "172.15.255.255",
            "172.32.0.0",
            "192.0.1.1",
            "198.17.255.255",
            "198.20.0.0",
            "223.255.255.255",
            "2001:200::1",
            "2001:4860:4860::8888",
            "2606:4700::1111",
            "3fff:1000::1",
        ];
        let private = [
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "100.64.0.1",
            "100.127.255.255",
            "127.0.0.1",
            "127.255.255.254",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.8",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.19.255.255",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::127.0.0.1",
            "::ffff:127.0.0.1",
            "::ffff:1.1.1.1",
            "::ffff:0:10.0.0.1",
            "64:ff9b::7f00:1",
            "64:ff9b:1::a00:1",
            "100::1",
            "2001::1",
            "2001:1ff::1",
            "2001:db8::1",
            "2002:7f00:1::1",
            "3fff::1",
            "3fff:fff::1",
            "4000::1",
            "fc00::1",
            "fd00:ec2::254",
            "fe80::1",
            "fec0::1",
            "ff02::1",
        ];
        for (addresses, expected) in [(&public[..], true), (&private[..], false)] {
            for address in addresses {
                assert_eq!(is_public(address.parse().unwrap()), expected, "{address}");
            }
        }
    }

    #[test]
    fn a_public_webhook_url_is_https_without_user_info_or_a_private_address() {
        let refused = UrlError::NotPublic(NotPublic);
        let cases = [
            ("https://example.com/hook", Ok(())),
            ("https://example.com:8443/hook?key=1", Ok(())),
            ("https://93.184.216.34/", Ok(())),
            ("https://[2606:4700::1111]:8443/", Ok(())),
            ("example.com/hook", Err(UrlError::Invalid)),
            ("https://", Err(UrlError::Invalid)),
            ("https://[fe80::1%25en0]/", Err(UrlError::Invalid)),
            ("http://example.com/", Err(UrlError::Scheme)),
            ("ftp://example.com/", Err(UrlError::Scheme)),
            ("https://user@example.com/", Err(UrlError::UserInfo)),
            ("https://:secret@example.com/", Err(UrlError::UserInfo)),
            ("https://127.0.0.1/", Err(refused)),
            ("https://127.1/", Err(refused)),
            ("https://127.0.0.1./", Err(refused)),
            ("https://2130706433/", Err(refused)),
            ("https://0x7f000001/", Err(refused)),
            ("https://0x7f.0.0.1/", Err(refused)),
            ("https://0177.0.0.1/", Err(refused)),
            ("https://%31%32%37.0.0.1/", Err(refused)),
            ("https://１２７.０.０.１/", Err(refused)),
            ("https://127。0。0。1/", Err(refused)),
            (r"https:\\127.0.0.1\", Err(refused)),
            ("https://0/", Err(refused)),
            ("https://10.0.0.1:443/", Err(refused)),
            ("https://169.254.169.254/latest", Err(refused)),
            ("https://[::1]/", Err(refused)),
            ("https://[0:0:0:0:0:0:0:1]/", Err(refused)),
            ("https://[::ffff:127.0.0.1]/", Err(refused)),
            ("https://[64:ff9b::169.254.169.254]/", Err(refused)),
        ];
        for (url, expected) in cases {
            assert_eq!(check(Targets::Public, url).map(drop), expected, "{url}");
        }
    }
}
