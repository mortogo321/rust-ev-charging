//! Reduces meter values to what a session needs.
//!
//! Stations choose from more than twenty measurands, in several units, in total or per phase.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};

use crate::sessions::Reading;

/// Up to here an `f64` holds every whole number.
const MAX_EXACT: f64 = 9_007_199_254_740_992.0;
const MAX_PERCENT: i16 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Quantity {
    /// The import register in Wh.
    Energy,
    /// In W.
    Power,
    /// In A.
    Current,
    /// State of charge in percent.
    Soc,
}

/// One measured value of a kind that sessions use.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Sample {
    pub quantity: Quantity,
    pub value: f64,
    /// Measured on one phase, not for the EVSE as a whole.
    pub of_phase: bool,
}

/// Combines the samples of each moment. Some stations send every measurand of a moment by itself.
pub(super) fn combine(samples: impl Iterator<Item = (DateTime<Utc>, Sample)>) -> Vec<Reading> {
    let mut moments = BTreeMap::<_, Vec<_>>::new();
    for (at, sample) in samples {
        moments.entry(at).or_default().push(sample);
    }
    moments
        .into_iter()
        .map(|(at, samples)| reading(at, &samples))
        .filter(|reading| !reading.is_empty())
        .collect()
}

fn reading(at: DateTime<Utc>, samples: &[Sample]) -> Reading {
    let whole = |quantity| {
        samples
            .iter()
            .find(|sample| sample.quantity == quantity && !sample.of_phase)
            .map(|sample| sample.value)
    };
    let phases = |quantity| {
        samples
            .iter()
            .filter(move |sample| sample.quantity == quantity && sample.of_phase)
            .map(|sample| sample.value)
    };
    let total = |quantity| whole(quantity).or_else(|| phases(quantity).reduce(|a, b| a + b));
    // A cable and a fuse carry the current of one phase, so the highest one matters.
    let current = phases(Quantity::Current)
        .reduce(f64::max)
        .or_else(|| whole(Quantity::Current));
    Reading {
        at,
        energy_wh: total(Quantity::Energy).and_then(round),
        power_w: total(Quantity::Power).and_then(round),
        current_ma: current.and_then(|amperes| round(amperes * 1_000.0)),
        soc_percent: whole(Quantity::Soc)
            .and_then(round)
            .filter(|percent| *percent <= MAX_PERCENT),
    }
}

/// `None` for what no meter can have measured.
fn round<T: TryFrom<i64>>(value: f64) -> Option<T> {
    let rounded = value.round();
    if !(0.0..=MAX_EXACT).contains(&rounded) {
        return None;
    }
    #[expect(clippy::cast_possible_truncation, reason = "a whole number in range")]
    let whole = rounded as i64;
    T::try_from(whole).ok()
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;

    use super::*;

    fn whole(quantity: Quantity, value: f64) -> Sample {
        Sample {
            quantity,
            value,
            of_phase: false,
        }
    }

    fn phase(quantity: Quantity, value: f64) -> Sample {
        Sample {
            of_phase: true,
            ..whole(quantity, value)
        }
    }

    fn one(samples: &[Sample]) -> Reading {
        let at = Utc::now();
        let readings = combine(samples.iter().map(|sample| (at, *sample)));
        assert_eq!(readings.len(), 1);
        readings[0]
    }

    #[test]
    fn energy_and_power_add_up_over_the_phases_and_current_does_not() {
        let reading = one(&[
            phase(Quantity::Energy, 100.4),
            phase(Quantity::Energy, 200.4),
            phase(Quantity::Power, 3_600.0),
            phase(Quantity::Power, 3_700.0),
            phase(Quantity::Current, 15.9),
            phase(Quantity::Current, 16.1),
        ]);
        assert_eq!(reading.energy_wh, Some(301));
        assert_eq!(reading.power_w, Some(7_300));
        assert_eq!(reading.current_ma, Some(16_100));
        assert_eq!(reading.soc_percent, None);
    }

    #[test]
    fn a_total_is_preferred_to_the_sum_of_its_phases() {
        let reading = one(&[
            phase(Quantity::Energy, 100.0),
            whole(Quantity::Energy, 305.0),
            phase(Quantity::Energy, 200.0),
        ]);
        assert_eq!(reading.energy_wh, Some(305));
    }

    #[test]
    fn samples_of_one_moment_become_one_reading() {
        let at = Utc::now();
        let later = at + TimeDelta::minutes(1);
        let readings = combine(
            [
                (later, whole(Quantity::Energy, 20.0)),
                (at, whole(Quantity::Energy, 10.0)),
                (at, whole(Quantity::Soc, 55.0)),
            ]
            .into_iter(),
        );
        let seen: Vec<_> = readings
            .iter()
            .map(|reading| (reading.at, reading.energy_wh, reading.soc_percent))
            .collect();
        assert_eq!(seen, [(at, Some(10), Some(55)), (later, Some(20), None)]);
    }

    #[test]
    fn impossible_values_are_left_out() {
        for value in [-1.0, f64::NAN, f64::INFINITY, 1e300] {
            let samples = [(Utc::now(), whole(Quantity::Energy, value))];
            assert_eq!(combine(samples.into_iter()), [], "{value}");
        }
        let samples = [(Utc::now(), whole(Quantity::Soc, 101.0))];
        assert_eq!(combine(samples.into_iter()), []);
    }
}
