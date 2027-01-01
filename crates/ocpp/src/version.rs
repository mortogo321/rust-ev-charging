use core::fmt;

/// A protocol version, identified on the wire by its WebSocket subprotocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Version {
    V16,
    V201,
}

impl Version {
    /// The newest version is preferred when a station offers several.
    pub const PREFERENCE: [Self; 2] = [Self::V201, Self::V16];

    pub const fn subprotocol(self) -> &'static str {
        match self {
            Self::V16 => "ocpp1.6",
            Self::V201 => "ocpp2.0.1",
        }
    }

    pub fn from_subprotocol(value: &str) -> Option<Self> {
        Self::PREFERENCE
            .into_iter()
            .find(|version| version.subprotocol() == value)
    }

    /// Picks the newest version found in the `Sec-WebSocket-Protocol` values a station offers.
    pub fn negotiate<'a>(offered: impl IntoIterator<Item = &'a str>) -> Option<Self> {
        offered.into_iter().filter_map(Self::from_subprotocol).max()
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::V16 => "1.6",
            Self::V201 => "2.0.1",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiation_prefers_the_newest_common_version() {
        assert_eq!(
            Version::negotiate(["ocpp1.6", "ocpp2.0.1"]),
            Some(Version::V201)
        );
        assert_eq!(
            Version::negotiate(["ocpp2.1", "ocpp1.6"]),
            Some(Version::V16)
        );
        assert_eq!(Version::negotiate(["ocpp1.5", "mqtt"]), None);
    }
}
