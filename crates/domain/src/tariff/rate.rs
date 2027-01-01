//! Rating cuts a session into segments over which no applicable price changes, and prices each one.

use chrono::{
    DateTime, Datelike, Days, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, TimeZone, Utc,
    Weekday,
};
use chrono_tz::Tz;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};

use super::{DayOfWeek, Dimension, PriceComponent, Restrictions, Tariff, TariffError};
use crate::money::Currency;

/// Longest session that is rated. Bounds the number of daily price boundaries.
const MAX_SESSION_DAYS: i64 = 366;
/// Most energy one session may register, 1 TWh.
const MAX_SESSION_WH: i128 = 1_000_000_000_000;
/// Session timestamps must fall in these years so that date arithmetic cannot overflow.
const YEARS: std::ops::RangeInclusive<i32> = 1970..=9999;
/// Decimal places kept when energy is split between two readings.
const WH_SCALE: u32 = 9;
/// Decimal places that decide whether a volume has started another step. Coarser than
/// [`WH_SCALE`] so that splitting dust never costs a whole step.
const STEP_SCALE: u32 = 6;
/// Further than any UTC offset change, for searching the instant that ends a skipped local time.
const GAP_SEARCH: TimeDelta = TimeDelta::days(2);
const NANOS_SCALE: u32 = 9;
const WH_PER_KWH: u32 = 1_000;
const SECONDS_PER_HOUR: u32 = 3_600;

/// A meter value taken during the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    pub at: DateTime<Utc>,
    /// Cumulative energy register in Wh.
    pub energy_wh: i64,
}

/// A span of time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
}

/// What happened during a charging session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Usage {
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub meter_start_wh: i64,
    /// In any order. Those outside the session are ignored.
    pub readings: Vec<Reading>,
    /// Spans in which the car was plugged in but not charging.
    pub idle: Vec<Range>,
}

/// One priced position of a bill.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Line {
    pub dimension: Dimension,
    /// kWh, hours, or 1 for the flat fee.
    #[serde(with = "rust_decimal::serde::str")]
    #[cfg_attr(feature = "openapi", schema(value_type = String))]
    pub quantity: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    #[cfg_attr(feature = "openapi", schema(value_type = String))]
    pub unit_price: Decimal,
    /// Before VAT, in minor units.
    pub amount: i64,
}

/// The price of a session. Amounts are in minor units.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Bill {
    pub currency: Currency,
    pub lines: Vec<Line>,
    pub subtotal: i64,
    pub vat: i64,
    pub total: i64,
}

/// Why a session cannot be priced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RatingError {
    #[error(transparent)]
    InvalidTariff(#[from] TariffError),
    #[error("the session ends before it starts")]
    EndsBeforeStart,
    #[error("the session is too long or its timestamps are out of range")]
    Duration,
    #[error("the session registers too much energy")]
    Energy,
    #[error("an amount does not fit the bill")]
    Amount,
}

/// Cumulative session energy at an offset from the start of the session.
#[derive(Debug, Clone, Copy)]
struct Knot {
    nanos: i64,
    wh: Decimal,
}

/// Volume collected for one dimension and unit price, in Wh, seconds or sessions.
struct Volume {
    dimension: Dimension,
    price: Decimal,
    amount: Decimal,
}

#[derive(Default)]
struct Volumes {
    lines: Vec<Volume>,
    /// The components used last, which decide the step rounding. As in OCPI, charging and
    /// parking time are rounded once, not each.
    last_energy: Option<PriceComponent>,
    last_time: Option<PriceComponent>,
}

impl Volumes {
    fn add(&mut self, component: PriceComponent, volume: Decimal) -> Result<(), RatingError> {
        let PriceComponent {
            dimension, price, ..
        } = component;
        match dimension {
            Dimension::Flat => {}
            Dimension::Energy => self.last_energy = Some(component),
            Dimension::Time | Dimension::ParkingTime => self.last_time = Some(component),
        }
        match self
            .lines
            .iter_mut()
            .find(|l| l.dimension == dimension && l.price == price)
        {
            Some(line) => {
                line.amount = line.amount.checked_add(volume).ok_or(RatingError::Amount)?;
            }
            None => self.lines.push(Volume {
                dimension,
                price,
                amount: volume,
            }),
        }
        Ok(())
    }

    fn round_to_steps(&mut self) -> Result<(), RatingError> {
        for component in [self.last_energy, self.last_time].into_iter().flatten() {
            let total: Decimal = self
                .lines
                .iter()
                .filter(|l| l.dimension == component.dimension)
                .map(|l| l.amount)
                .sum();
            let step = Decimal::from(component.step_size);
            let rounded = (total.round_dp(STEP_SCALE) / step)
                .ceil()
                .checked_mul(step)
                .ok_or(RatingError::Amount)?;
            self.add(component, rounded - total)?;
        }
        Ok(())
    }

    fn into_bill(self, tariff: &Tariff) -> Result<Bill, RatingError> {
        let minor_per_major = Decimal::from(10_u32.pow(tariff.currency.minor_units()));
        let mut lines = Vec::new();
        let mut subtotal = 0_i64;
        for volume in self.lines {
            if volume.amount.is_zero() {
                continue;
            }
            let per_unit = Decimal::from(match volume.dimension {
                Dimension::Flat => 1,
                Dimension::Energy => WH_PER_KWH,
                Dimension::Time | Dimension::ParkingTime => SECONDS_PER_HOUR,
            });
            // Dividing last keeps hourly prices exact.
            let amount = volume
                .amount
                .checked_mul(volume.price)
                .and_then(|v| v.checked_mul(minor_per_major))
                .and_then(|v| v.checked_div(per_unit))
                .and_then(to_minor_units)
                .ok_or(RatingError::Amount)?;
            subtotal = subtotal.checked_add(amount).ok_or(RatingError::Amount)?;
            lines.push(Line {
                dimension: volume.dimension,
                quantity: (volume.amount / per_unit).normalize(),
                unit_price: volume.price,
                amount,
            });
        }
        let vat = Decimal::from(subtotal)
            .checked_mul(tariff.vat_percent)
            .and_then(|v| v.checked_div(Decimal::ONE_HUNDRED))
            .and_then(to_minor_units)
            .ok_or(RatingError::Amount)?;
        let total = subtotal.checked_add(vat).ok_or(RatingError::Amount)?;
        Ok(Bill {
            currency: tariff.currency,
            lines,
            subtotal,
            vat,
            total,
        })
    }
}

fn to_minor_units(value: Decimal) -> Option<i64> {
    value
        .round_dp_with_strategy(0, RoundingStrategy::MidpointAwayFromZero)
        .to_i64()
}

/// Prices a session against a tariff, reading local times in `zone`.
pub fn rate(tariff: &Tariff, zone: Tz, usage: &Usage) -> Result<Bill, RatingError> {
    tariff.validate()?;
    let session = Session::new(zone, usage)?;
    let knots = session.knots(tariff, usage)?;
    let idle = session.idle(&usage.idle);

    let mut volumes = Volumes::default();
    if let Some(flat) = session.price(tariff, Dimension::Flat, 0, Decimal::ZERO) {
        volumes.add(flat, Decimal::ONE)?;
    }
    for pair in knots.windows(2) {
        let (from, to) = (pair[0], pair[1]);
        let energy = to.wh - from.wh;
        let wh = from.wh + energy / Decimal::TWO;
        if !energy.is_zero()
            && let Some(component) = session.price(tariff, Dimension::Energy, from.nanos, wh)
        {
            volumes.add(component, energy)?;
        }
        let nanos = to.nanos - from.nanos;
        if nanos > 0 {
            let before = idle.partition_point(|&(start, _)| start <= from.nanos);
            let parked = before > 0 && from.nanos < idle[before - 1].1;
            let dimension = if parked {
                Dimension::ParkingTime
            } else {
                Dimension::Time
            };
            if let Some(component) = session.price(tariff, dimension, from.nanos, wh) {
                volumes.add(component, Decimal::new(nanos, NANOS_SCALE))?;
            }
        }
    }
    volumes.round_to_steps()?;
    volumes.into_bill(tariff)
}

struct Session {
    zone: Tz,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    length: i64,
}

impl Session {
    fn new(zone: Tz, usage: &Usage) -> Result<Self, RatingError> {
        let (start, end) = (usage.started_at, usage.ended_at);
        if end < start {
            return Err(RatingError::EndsBeforeStart);
        }
        let duration = end.signed_duration_since(start);
        if !YEARS.contains(&start.year())
            || !YEARS.contains(&end.year())
            || duration > TimeDelta::days(MAX_SESSION_DAYS)
        {
            return Err(RatingError::Duration);
        }
        let length = duration.num_nanoseconds().ok_or(RatingError::Duration)?;
        Ok(Self {
            zone,
            start,
            end,
            length,
        })
    }

    /// Offset of an instant from the start, if it lies within the session.
    fn offset(&self, at: DateTime<Utc>) -> Option<i64> {
        if at < self.start || at > self.end {
            return None;
        }
        at.signed_duration_since(self.start).num_nanoseconds()
    }

    /// The register as a non-decreasing curve, cut at every instant where a price can change.
    fn knots(&self, tariff: &Tariff, usage: &Usage) -> Result<Vec<Knot>, RatingError> {
        let mut readings: Vec<(i64, i64)> = usage
            .readings
            .iter()
            .filter_map(|r| Some((self.offset(r.at)?, r.energy_wh)))
            .collect();
        readings.sort_unstable();

        let mut thresholds: Vec<Decimal> = tariff
            .elements
            .iter()
            .flat_map(|e| [e.restrictions.min_kwh, e.restrictions.max_kwh])
            .flatten()
            .filter_map(|kwh| kwh.checked_mul(Decimal::from(WH_PER_KWH)))
            .map(|wh| wh.round_dp(WH_SCALE))
            .collect();
        thresholds.sort_unstable();

        // The register at the start, then the highest value seen at each instant.
        let mut register: Vec<(i64, i64)> = vec![(0, usage.meter_start_wh)];
        let mut highest = usage.meter_start_wh;
        for (nanos, energy_wh) in readings {
            highest = highest.max(energy_wh);
            // The first entry stays, so that a jump at the very start is still counted.
            let merges = register.len() > 1;
            match register.last_mut() {
                Some(last) if merges && last.0 == nanos => last.1 = highest,
                _ => register.push((nanos, highest)),
            }
        }
        if i128::from(highest) - i128::from(usage.meter_start_wh) > MAX_SESSION_WH {
            return Err(RatingError::Energy);
        }

        let mut knots = vec![Knot {
            nanos: 0,
            wh: Decimal::ZERO,
        }];
        for &(nanos, energy_wh) in &register[1..] {
            let from = knots[knots.len() - 1];
            let to = Knot {
                nanos,
                wh: Decimal::from(energy_wh - usage.meter_start_wh),
            };
            let first = thresholds.partition_point(|&t| t <= from.wh);
            for &wh in thresholds[first..].iter().take_while(|&&t| t < to.wh) {
                let share = (wh - from.wh) / (to.wh - from.wh);
                let elapsed = (share * Decimal::from(to.nanos - from.nanos))
                    .round()
                    .to_i64()
                    .ok_or(RatingError::Energy)?;
                knots.push(Knot {
                    nanos: from.nanos + elapsed,
                    wh,
                });
            }
            knots.push(to);
        }
        let last = knots[knots.len() - 1];
        knots.push(Knot {
            nanos: self.length,
            wh: last.wh,
        });
        cut(&knots, &self.boundaries(tariff, &usage.idle))
    }

    /// Sorted offsets, other than readings and energy limits, where a price can change.
    fn boundaries(&self, tariff: &Tariff, idle: &[Range]) -> Vec<i64> {
        let restrictions = || tariff.elements.iter().map(|e| &e.restrictions);

        let mut times: Vec<NaiveTime> = restrictions()
            .flat_map(|r| [r.start_time, r.end_time])
            .flatten()
            .chain([NaiveTime::MIN])
            .collect();
        times.sort_unstable();
        times.dedup();

        let mut offsets: Vec<i64> = idle
            .iter()
            .flat_map(|r| [r.from, r.to])
            .filter_map(|at| self.offset(at))
            .collect();
        offsets.extend(
            restrictions()
                .flat_map(|r| [r.min_duration, r.max_duration])
                .flatten()
                .filter_map(|seconds| {
                    self.offset(
                        self.start
                            .checked_add_signed(TimeDelta::seconds(seconds.into()))?,
                    )
                }),
        );

        let last = self.local_date(self.end).succ_opt();
        let mut date = self.local_date(self.start).pred_opt();
        while let Some(day) = date.filter(|&d| Some(d) <= last) {
            offsets.extend(
                times
                    .iter()
                    .filter_map(|&time| self.offset(self.instant(day, time)?)),
            );
            date = day.succ_opt();
        }
        offsets.sort_unstable();
        offsets.dedup();
        offsets
    }

    /// Idle spans as sorted, disjoint offsets.
    fn idle(&self, ranges: &[Range]) -> Vec<(i64, i64)> {
        let mut clipped: Vec<(i64, i64)> = ranges
            .iter()
            .filter_map(|r| {
                let from = self.offset(r.from.max(self.start))?;
                let to = self.offset(r.to.min(self.end))?;
                (from < to).then_some((from, to))
            })
            .collect();
        clipped.sort_unstable();
        clipped.dedup_by(|next, kept| {
            let overlaps = next.0 <= kept.1;
            if overlaps {
                kept.1 = kept.1.max(next.1);
            }
            overlaps
        });
        clipped
    }

    /// The instant of a local time. A skipped time moves to the end of the gap, and a repeated
    /// one means its first occurrence.
    fn instant(&self, date: NaiveDate, time: NaiveTime) -> Option<DateTime<Utc>> {
        let local = date.and_time(time);
        match self.zone.from_local_datetime(&local).earliest() {
            Some(found) => Some(found.with_timezone(&Utc)),
            None => self.end_of_gap(local),
        }
    }

    fn end_of_gap(&self, local: NaiveDateTime) -> Option<DateTime<Utc>> {
        let reached = |second: i64| {
            let utc = DateTime::from_timestamp(second, 0)?;
            Some(utc.with_timezone(&self.zone).naive_local() >= local)
        };
        let guess = local.and_utc();
        let mut before = guess.checked_sub_signed(GAP_SEARCH)?.timestamp();
        let mut after = guess.checked_add_signed(GAP_SEARCH)?.timestamp();
        while after - before > 1 {
            let middle = before + (after - before) / 2;
            if reached(middle)? {
                after = middle;
            } else {
                before = middle;
            }
        }
        DateTime::from_timestamp(after, 0)
    }

    /// The local date, counted from one resolved midnight to the next.
    fn local_date(&self, at: DateTime<Utc>) -> NaiveDate {
        let date = at.with_timezone(&self.zone).date_naive();
        let begun = |day: NaiveDate| {
            self.instant(day, NaiveTime::MIN)
                .is_some_and(|midnight| at >= midnight)
        };
        match (date.succ_opt(), date.pred_opt()) {
            (Some(next), _) if begun(next) => next,
            (_, Some(previous)) if !begun(date) => previous,
            _ => date,
        }
    }

    /// The component of the first element that matches and prices the dimension.
    fn price(
        &self,
        tariff: &Tariff,
        dimension: Dimension,
        nanos: i64,
        wh: Decimal,
    ) -> Option<PriceComponent> {
        let at = self
            .start
            .checked_add_signed(TimeDelta::nanoseconds(nanos))?;
        let date = self.local_date(at);
        tariff.elements.iter().find_map(|element| {
            let component = element
                .components
                .iter()
                .find(|c| c.dimension == dimension)?;
            self.matches(&element.restrictions, at, date, nanos, wh)
                .then_some(*component)
        })
    }

    fn matches(
        &self,
        restrictions: &Restrictions,
        at: DateTime<Utc>,
        date: NaiveDate,
        nanos: i64,
        wh: Decimal,
    ) -> bool {
        let seconds = Decimal::new(nanos, NANOS_SCALE);
        let kwh = wh / Decimal::from(WH_PER_KWH);
        let day = day_of_week(date.weekday());
        restrictions.start_date.is_none_or(|first| date >= first)
            && restrictions.end_date.is_none_or(|end| date < end)
            && (restrictions.days_of_week.is_empty() || restrictions.days_of_week.contains(&day))
            && restrictions.min_kwh.is_none_or(|min| kwh >= min)
            && restrictions.max_kwh.is_none_or(|max| kwh < max)
            && restrictions
                .min_duration
                .is_none_or(|min| seconds >= Decimal::from(min))
            && restrictions
                .max_duration
                .is_none_or(|max| seconds < Decimal::from(max))
            && self.in_daily_window(restrictions, at, date)
    }

    fn in_daily_window(
        &self,
        restrictions: &Restrictions,
        at: DateTime<Utc>,
        date: NaiveDate,
    ) -> bool {
        if restrictions.start_time.is_none() && restrictions.end_time.is_none() {
            return true;
        }
        let start = restrictions.start_time.unwrap_or(NaiveTime::MIN);
        let end = restrictions.end_time.unwrap_or(NaiveTime::MIN);
        // A window that wraps may have opened the day before.
        [date.checked_sub_days(Days::new(1)), Some(date)]
            .into_iter()
            .flatten()
            .any(|opened| {
                let closes = if end <= start {
                    opened.succ_opt()
                } else {
                    Some(opened)
                };
                let from = self.instant(opened, start);
                let to = closes.and_then(|day| self.instant(day, end));
                matches!((from, to), (Some(from), Some(to)) if from <= at && at < to)
            })
    }
}

/// Adds a knot at every boundary that falls between two knots.
fn cut(knots: &[Knot], boundaries: &[i64]) -> Result<Vec<Knot>, RatingError> {
    let mut result = Vec::with_capacity(knots.len() + boundaries.len());
    let mut pending = boundaries.iter().copied().peekable();
    for pair in knots.windows(2) {
        let (from, to) = (pair[0], pair[1]);
        result.push(from);
        while pending.next_if(|&b| b <= from.nanos).is_some() {}
        while let Some(nanos) = pending.next_if(|&b| b < to.nanos) {
            // Multiplying first keeps shares that divide evenly exact.
            let wh = (to.wh - from.wh)
                .checked_mul(Decimal::from(nanos - from.nanos))
                .and_then(|v| v.checked_div(Decimal::from(to.nanos - from.nanos)))
                .ok_or(RatingError::Energy)?;
            result.push(Knot {
                nanos,
                wh: from.wh + wh.round_dp(WH_SCALE),
            });
        }
    }
    result.extend(knots.last());
    Ok(result)
}

fn day_of_week(day: Weekday) -> DayOfWeek {
    match day {
        Weekday::Mon => DayOfWeek::Monday,
        Weekday::Tue => DayOfWeek::Tuesday,
        Weekday::Wed => DayOfWeek::Wednesday,
        Weekday::Thu => DayOfWeek::Thursday,
        Weekday::Fri => DayOfWeek::Friday,
        Weekday::Sat => DayOfWeek::Saturday,
        Weekday::Sun => DayOfWeek::Sunday,
    }
}
