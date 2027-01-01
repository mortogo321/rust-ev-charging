use alloc::string::String;

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{DeserializeOwned, IntoDeserializer, value},
};

/// A value from a list that stations extend in practice.
///
/// It marks the fields where refusing the whole message would cost more than an unfamiliar value:
/// what a meter reading means, what a transaction is doing and why, and the error code of an OCPP
/// 1.6 status. Such a value is kept as it was sent. Every other enum is strict.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(untagged)]
pub enum Open<T> {
    Known(T),
    Unknown(String),
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for Open<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        let known: Result<T, value::Error> = T::deserialize(text.as_str().into_deserializer());
        Ok(match known {
            Ok(known) => Self::Known(known),
            Err(_) => Self::Unknown(text),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v16::Measurand;

    #[test]
    fn unfamiliar_values_are_kept_as_they_were_sent() {
        for (json, expected) in [
            (r#""SoC""#, Open::Known(Measurand::Soc)),
            (r#""Vendor.X""#, Open::Unknown("Vendor.X".into())),
        ] {
            let value: Open<Measurand> = serde_json::from_str(json).unwrap();
            assert_eq!(value, expected);
            assert_eq!(serde_json::to_string(&value).unwrap(), json);
        }
    }
}
