use alloc::{format, string::String};
use core::{fmt, ops::Deref};

use chrono::{DateTime, Datelike, SecondsFormat, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// A UTC timestamp, written as RFC 3339 with milliseconds.
///
/// Parsing also accepts a missing offset and reads it as UTC. OCPP requires the offset, but
/// stations that leave it out are common, and refusing their messages would lose billing data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(DateTime<Utc>);

impl Timestamp {
    #[cfg(feature = "std")]
    pub fn now() -> Self {
        Self(Utc::now())
    }

    pub const fn to_utc(self) -> DateTime<Utc> {
        self.0
    }

    fn parse(value: &str) -> Option<Self> {
        let parsed = DateTime::parse_from_rfc3339(value)
            .or_else(|_| DateTime::parse_from_rfc3339(&format!("{value}Z")))
            .ok()?
            .to_utc();
        // The offset can move a time out of the years that RFC 3339 is able to write.
        (0..=9999).contains(&parsed.year()).then_some(Self(parsed))
    }
}

impl From<DateTime<Utc>> for Timestamp {
    fn from(value: DateTime<Utc>) -> Self {
        Self(value)
    }
}

impl Deref for Timestamp {
    type Target = DateTime<Utc>;

    fn deref(&self) -> &DateTime<Utc> {
        &self.0
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.to_rfc3339_opts(SecondsFormat::Millis, true))
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value)
            .ok_or_else(|| de::Error::custom(format_args!("invalid timestamp {value:?}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_the_forms_seen_in_the_field() {
        let expected = Timestamp::parse("2027-01-01T10:00:00Z").unwrap();
        for value in [
            "2027-01-01T10:00:00.000Z",
            "2027-01-01T17:00:00+07:00",
            "2027-01-01T10:00:00",
            "2027-01-01T10:00:00.000",
            "2027-01-01 10:00:00",
        ] {
            assert_eq!(Timestamp::parse(value), Some(expected), "{value}");
        }
    }

    #[test]
    fn refuses_what_is_not_rfc_3339_apart_from_the_offset() {
        for value in [
            "yesterday",
            "7-1-1T1:2:3",
            " 2027-01-01T10:00:00",
            "2027-01-01T10:00:00+0700",
            "+12027-01-01T10:00:00",
            "-0005-01-01T00:00:00",
            "0000-01-01T00:00:00+01:00",
        ] {
            assert_eq!(Timestamp::parse(value), None, "{value}");
        }
    }

    #[test]
    fn writes_utc_with_milliseconds() {
        let value = Timestamp::parse("2027-01-01T17:00:00+07:00").unwrap();
        assert_eq!(value.to_string(), "2027-01-01T10:00:00.000Z");
    }
}
