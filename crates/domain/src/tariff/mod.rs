//! Tariffs modelled on OCPI 2.2.1, and the rating of a charging session against them.
//!
//! Prices are before VAT: per kWh, per hour of charging, per hour of parking and per session.

use chrono::{NaiveDate, NaiveTime, Timelike};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::money::Currency;

mod rate;

pub use rate::{Bill, Line, Range, RatingError, Reading, Usage, rate};

/// Most elements a tariff may have.
const MAX_ELEMENTS: usize = 32;
/// Most decimal places a price may have.
const MAX_PRICE_DECIMALS: u32 = 4;

/// A price list. For each dimension the first matching element wins.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct Tariff {
    pub currency: Currency,
    #[serde(with = "rust_decimal::serde::str")]
    #[cfg_attr(feature = "openapi", schema(value_type = String))]
    pub vat_percent: Decimal,
    pub elements: Vec<Element>,
}

/// Prices that apply together while the restrictions match.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct Element {
    pub components: Vec<PriceComponent>,
    #[serde(default, skip_serializing_if = "Restrictions::is_empty")]
    pub restrictions: Restrictions,
}

/// The price of one dimension.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PriceComponent {
    pub dimension: Dimension,
    #[serde(with = "rust_decimal::serde::str")]
    #[cfg_attr(feature = "openapi", schema(value_type = String))]
    pub price: Decimal,
    /// Billing granularity: Wh for energy, seconds for time, 1 for flat.
    pub step_size: u32,
}

/// What a price is charged for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum Dimension {
    Flat,
    Energy,
    Time,
    ParkingTime,
}

/// A day of the week in the station's time zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum DayOfWeek {
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
    Sunday,
}

/// Conditions that all have to hold for an element to apply. Times and dates are local.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct Restrictions {
    /// Start of a daily window, `HH:MM`.
    #[serde(default, with = "hour_minute", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>))]
    pub start_time: Option<NaiveTime>,
    /// End of the daily window. At or before the start it wraps over midnight.
    #[serde(default, with = "hour_minute", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>))]
    pub end_time: Option<NaiveTime>,
    /// First date, inclusive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_date: Option<NaiveDate>,
    /// Last date, exclusive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_date: Option<NaiveDate>,
    /// Empty means every day.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub days_of_week: Vec<DayOfWeek>,
    /// Session energy from which the element applies, inclusive.
    #[serde(
        default,
        with = "rust_decimal::serde::str_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>))]
    pub min_kwh: Option<Decimal>,
    /// Session energy up to which the element applies, exclusive.
    #[serde(
        default,
        with = "rust_decimal::serde::str_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>))]
    pub max_kwh: Option<Decimal>,
    /// Seconds since the session started, inclusive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_duration: Option<u32>,
    /// Seconds since the session started, exclusive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_duration: Option<u32>,
}

impl Restrictions {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Why a tariff cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TariffError {
    #[error("a tariff has between 1 and {MAX_ELEMENTS} elements")]
    ElementCount,
    #[error("an element has no price component")]
    NoComponents,
    #[error("an element prices the same dimension twice")]
    RepeatedDimension,
    #[error("a price is negative or has more than {MAX_PRICE_DECIMALS} decimals")]
    Price,
    #[error("a step size is zero")]
    StepSize,
    #[error("VAT is not between 0 and 100 percent")]
    Vat,
    #[error("a time of day is not a whole minute")]
    TimeOfDay,
    #[error("a restriction range is empty or negative")]
    EmptyRange,
}

impl Tariff {
    /// Checks the limits every tariff has to respect.
    pub fn validate(&self) -> Result<(), TariffError> {
        if !(1..=MAX_ELEMENTS).contains(&self.elements.len()) {
            return Err(TariffError::ElementCount);
        }
        if self.vat_percent < Decimal::ZERO || self.vat_percent > Decimal::ONE_HUNDRED {
            return Err(TariffError::Vat);
        }
        self.elements.iter().try_for_each(Element::validate)
    }
}

impl Element {
    fn validate(&self) -> Result<(), TariffError> {
        if self.components.is_empty() {
            return Err(TariffError::NoComponents);
        }
        for (index, component) in self.components.iter().enumerate() {
            let earlier = &self.components[..index];
            if earlier.iter().any(|c| c.dimension == component.dimension) {
                return Err(TariffError::RepeatedDimension);
            }
            if component.price < Decimal::ZERO
                || component.price.normalize().scale() > MAX_PRICE_DECIMALS
            {
                return Err(TariffError::Price);
            }
            if component.step_size == 0 {
                return Err(TariffError::StepSize);
            }
        }
        self.restrictions.validate()
    }
}

impl Restrictions {
    fn validate(&self) -> Result<(), TariffError> {
        let times = [self.start_time, self.end_time];
        if times
            .iter()
            .flatten()
            .any(|t| t.second() != 0 || t.nanosecond() != 0)
        {
            return Err(TariffError::TimeOfDay);
        }
        let min_kwh = self.min_kwh.unwrap_or_default();
        let empty = min_kwh < Decimal::ZERO
            || self.max_kwh.is_some_and(|max| max <= min_kwh)
            || self
                .max_duration
                .is_some_and(|max| max <= self.min_duration.unwrap_or_default())
            || matches!((self.start_date, self.end_date), (Some(a), Some(b)) if b <= a);
        if empty {
            Err(TariffError::EmptyRange)
        } else {
            Ok(())
        }
    }
}

mod hour_minute {
    use chrono::NaiveTime;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    const FORMAT: &str = "%H:%M";
    const LENGTH: usize = "HH:MM".len();

    pub fn serialize<S: Serializer>(
        time: &Option<NaiveTime>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match time {
            Some(time) => serializer.collect_str(&time.format(FORMAT)),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<NaiveTime>, D::Error> {
        let Some(text) = Option::<String>::deserialize(deserializer)? else {
            return Ok(None);
        };
        match NaiveTime::parse_from_str(&text, FORMAT) {
            Ok(time) if text.len() == LENGTH => Ok(Some(time)),
            _ => Err(D::Error::custom("expected a time of day as HH:MM")),
        }
    }
}
