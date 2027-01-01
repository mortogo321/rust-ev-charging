// Clippy only exempts `#[test]` functions, not the helpers around them.
#![allow(clippy::unwrap_used)]

use chrono::{DateTime, NaiveDate, NaiveTime, TimeDelta, Utc};
use chrono_tz::Europe::Berlin;
use chrono_tz::Tz;
use domain::money::Currency;
use domain::tariff::{
    Bill, DayOfWeek, Dimension, Element, PriceComponent, Range, RatingError, Reading, Restrictions,
    Tariff, TariffError, Usage, rate,
};
use proptest::prelude::*;
use rust_decimal::Decimal;

fn dec(text: &str) -> Decimal {
    text.parse().unwrap()
}

/// A winter instant in Berlin is one hour ahead of UTC.
fn at(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

fn clock(text: &str) -> Option<NaiveTime> {
    Some(NaiveTime::parse_from_str(text, "%H:%M").unwrap())
}

fn price(dimension: Dimension, price: &str, step_size: u32) -> PriceComponent {
    PriceComponent {
        dimension,
        price: dec(price),
        step_size,
    }
}

fn element(components: &[PriceComponent], restrictions: Restrictions) -> Element {
    Element {
        components: components.to_vec(),
        restrictions,
    }
}

fn always(components: &[PriceComponent]) -> Element {
    element(components, Restrictions::default())
}

fn tariff(currency: &str, vat: &str, elements: Vec<Element>) -> Tariff {
    Tariff {
        currency: currency.parse().unwrap(),
        vat_percent: dec(vat),
        elements,
    }
}

/// A session from a zeroed meter with one reading per `(instant, Wh)`.
fn usage(from: &str, to: &str, readings: &[(&str, i64)]) -> Usage {
    Usage {
        started_at: at(from),
        ended_at: at(to),
        meter_start_wh: 0,
        readings: readings
            .iter()
            .map(|&(instant, energy_wh)| Reading {
                at: at(instant),
                energy_wh,
            })
            .collect(),
        idle: Vec::new(),
    }
}

fn lines(bill: &Bill) -> Vec<(Dimension, Decimal, Decimal, i64)> {
    bill.lines
        .iter()
        .map(|l| (l.dimension, l.quantity, l.unit_price, l.amount))
        .collect()
}

fn line(
    dimension: Dimension,
    quantity: &str,
    unit_price: &str,
    amount: i64,
) -> (Dimension, Decimal, Decimal, i64) {
    (dimension, dec(quantity), dec(unit_price), amount)
}

fn hourly_energy(from: &str, to: &str) -> Usage {
    usage(from, to, &[(to, 10_000)])
}

#[test]
fn flat_fee_and_energy_with_vat() {
    let tariff = tariff(
        "EUR",
        "19",
        vec![always(&[
            price(Dimension::Flat, "0.50", 1),
            price(Dimension::Energy, "0.30", 1),
        ])],
    );
    let usage = hourly_energy("2027-01-04T10:00:00Z", "2027-01-04T11:00:00Z");
    let bill = rate(&tariff, Berlin, &usage).unwrap();
    assert_eq!(
        lines(&bill),
        [
            line(Dimension::Flat, "1", "0.50", 50),
            line(Dimension::Energy, "10", "0.30", 300),
        ]
    );
    // 19 % of 3.50 is 0.665, rounded away from zero.
    assert_eq!((bill.subtotal, bill.vat, bill.total), (350, 67, 417));
}

fn night_and_day() -> Tariff {
    tariff(
        "EUR",
        "0",
        vec![
            element(
                &[price(Dimension::Energy, "0.20", 1)],
                Restrictions {
                    start_time: clock("22:00"),
                    end_time: clock("06:00"),
                    ..Restrictions::default()
                },
            ),
            always(&[price(Dimension::Energy, "0.40", 1)]),
        ],
    )
}

#[test]
fn night_rate_holds_across_midnight() {
    // 21:00 to 01:00 in Berlin at 2.5 kW: one hour by day, three by night.
    let usage = hourly_energy("2027-01-04T20:00:00Z", "2027-01-05T00:00:00Z");
    let bill = rate(&night_and_day(), Berlin, &usage).unwrap();
    assert_eq!(
        lines(&bill),
        [
            line(Dimension::Energy, "2.5", "0.40", 100),
            line(Dimension::Energy, "7.5", "0.20", 150),
        ]
    );
}

#[test]
fn second_price_applies_from_the_energy_limit() {
    let tariff = tariff(
        "EUR",
        "0",
        vec![
            element(
                &[price(Dimension::Energy, "0.25", 1)],
                Restrictions {
                    max_kwh: Some(dec("4")),
                    ..Restrictions::default()
                },
            ),
            element(
                &[price(Dimension::Energy, "0.50", 1)],
                Restrictions {
                    min_kwh: Some(dec("4")),
                    ..Restrictions::default()
                },
            ),
        ],
    );
    let usage = hourly_energy("2027-01-04T10:00:00Z", "2027-01-04T11:00:00Z");
    let bill = rate(&tariff, Berlin, &usage).unwrap();
    assert_eq!(
        lines(&bill),
        [
            line(Dimension::Energy, "4", "0.25", 100),
            line(Dimension::Energy, "6", "0.50", 300),
        ]
    );
}

#[test]
fn parking_is_charged_after_charging() {
    let tariff = tariff(
        "EUR",
        "0",
        vec![always(&[
            price(Dimension::Time, "1.20", 1),
            price(Dimension::ParkingTime, "6", 1),
        ])],
    );
    let mut usage = usage("2027-01-04T10:00:00Z", "2027-01-04T11:30:00Z", &[]);
    let parked = Range {
        from: at("2027-01-04T11:00:00Z"),
        to: at("2027-01-04T12:00:00Z"),
    };
    usage.idle = vec![parked, parked];
    let bill = rate(&tariff, Berlin, &usage).unwrap();
    assert_eq!(
        lines(&bill),
        [
            line(Dimension::Time, "1", "1.20", 120),
            line(Dimension::ParkingTime, "0.5", "6", 300),
        ]
    );
}

#[test]
fn session_volume_is_rounded_up_to_the_step_of_the_last_price() {
    let tariff = tariff(
        "EUR",
        "0",
        vec![always(&[
            price(Dimension::Energy, "1", 500),
            price(Dimension::Time, "3.60", 900),
        ])],
    );
    let usage = usage(
        "2027-01-04T10:00:00Z",
        "2027-01-04T10:20:00Z",
        &[("2027-01-04T10:20:00Z", 1_201)],
    );
    let bill = rate(&tariff, Berlin, &usage).unwrap();
    assert_eq!(
        lines(&bill),
        [
            line(Dimension::Energy, "1.5", "1", 150),
            line(Dimension::Time, "0.5", "3.60", 180),
        ]
    );
}

/// The example OCPI 2.2.1 gives for a session with charging and parking time.
#[test]
fn only_the_last_time_based_period_is_rounded_to_its_step() {
    let tariff = tariff(
        "EUR",
        "0",
        vec![always(&[
            price(Dimension::Time, "1", 600),
            price(Dimension::ParkingTime, "2", 600),
        ])],
    );
    let mut usage = usage("2027-01-04T10:00:00Z", "2027-01-04T10:37:00Z", &[]);
    usage.idle = vec![Range {
        from: at("2027-01-04T10:21:00Z"),
        to: at("2027-01-04T10:37:00Z"),
    }];
    let bill = rate(&tariff, Berlin, &usage).unwrap();
    let amounts: Vec<_> = bill.lines.iter().map(|l| (l.dimension, l.amount)).collect();
    // 21 minutes at 1.00 per hour, then 16 minutes billed as 20 at 2.00 per hour.
    assert_eq!(
        amounts,
        [(Dimension::Time, 35), (Dimension::ParkingTime, 67)]
    );
}

#[test]
fn duration_limit_and_weekday_select_the_element() {
    let tariff = tariff(
        "EUR",
        "0",
        vec![element(
            &[price(Dimension::Time, "2", 1)],
            Restrictions {
                min_duration: Some(3_600),
                days_of_week: vec![DayOfWeek::Monday],
                start_date: NaiveDate::from_ymd_opt(2027, 1, 4),
                end_date: NaiveDate::from_ymd_opt(2027, 1, 5),
                ..Restrictions::default()
            },
        )],
    );
    // Monday 22:00 to Tuesday 01:00 in Berlin: only 23:00 to midnight qualifies.
    let usage = usage("2027-01-04T21:00:00Z", "2027-01-05T00:00:00Z", &[]);
    let bill = rate(&tariff, Berlin, &usage).unwrap();
    assert_eq!(lines(&bill), [line(Dimension::Time, "1", "2", 200)]);
}

#[test]
fn minor_units_follow_the_currency() {
    let usage = usage(
        "2027-01-04T10:00:00Z",
        "2027-01-04T11:00:00Z",
        &[("2027-01-04T11:00:00Z", 1_500)],
    );
    for (currency, unit_price, amount) in
        [("JPY", "33", 50), ("UGX", "33", 50), ("KWD", "0.1235", 185)]
    {
        let energy = always(&[price(Dimension::Energy, unit_price, 1)]);
        let bill = rate(&tariff(currency, "0", vec![energy]), Berlin, &usage).unwrap();
        assert_eq!(bill.total, amount, "{currency}");
    }
}

fn window(from: &str, to: &str) -> Tariff {
    tariff(
        "EUR",
        "0",
        vec![element(
            &[price(Dimension::Time, "1", 1)],
            Restrictions {
                start_time: clock(from),
                end_time: clock(to),
                ..Restrictions::default()
            },
        )],
    )
}

fn billed_hours(tariff: &Tariff, zone: Tz, from: &str, to: &str) -> Decimal {
    let bill = rate(tariff, zone, &usage(from, to, &[])).unwrap();
    bill.lines.iter().map(|l| l.quantity).sum()
}

#[test]
fn skipped_local_time_moves_to_the_end_of_the_gap() {
    // Berlin jumps from 02:00 to 03:00 on 28 March 2027 (01:00 UTC).
    let day = ("2027-03-27T23:00:00Z", "2027-03-28T04:00:00Z");
    let hours = |from, to| billed_hours(&window(from, to), Berlin, day.0, day.1);
    assert_eq!(hours("02:30", "04:00"), dec("1"));
    assert_eq!(hours("01:00", "04:00"), dec("2"));
    assert_eq!(hours("02:15", "02:45"), dec("0"));
}

#[test]
fn repeated_local_time_means_its_first_occurrence() {
    // Berlin repeats 02:00 to 03:00 on 31 October 2027.
    let night = ("2027-10-30T22:00:00Z", "2027-10-31T04:00:00Z");
    let hours = |from, to| billed_hours(&window(from, to), Berlin, night.0, night.1);
    assert_eq!(hours("02:00", "03:00"), dec("2"));
    assert_eq!(hours("01:00", "02:30"), dec("1.5"));
    assert_eq!(hours("02:30", "04:00"), dec("2.5"));
}

#[test]
fn dirty_registers_never_lose_or_invent_energy() {
    let energy = tariff(
        "EUR",
        "0",
        vec![always(&[price(Dimension::Energy, "1", 1)])],
    );
    let mut usage = usage(
        "2027-01-04T10:00:00Z",
        "2027-01-04T11:00:00Z",
        &[
            ("2027-01-04T10:40:00Z", 3_000),
            ("2027-01-04T09:00:00Z", 9_000),
            ("2027-01-04T10:00:00Z", 1_500),
            ("2027-01-04T10:20:00Z", 2_000),
            ("2027-01-04T10:30:00Z", 1_000),
            ("2027-01-04T10:20:00Z", 2_000),
            ("2027-01-04T12:00:00Z", 9_000),
        ],
    );
    usage.meter_start_wh = 1_000;
    let bill = rate(&energy, Berlin, &usage).unwrap();
    assert_eq!(lines(&bill), [line(Dimension::Energy, "2", "1", 200)]);
}

#[test]
fn unusable_sessions_are_errors() {
    let tariff = night_and_day();
    let backwards = usage("2027-01-04T11:00:00Z", "2027-01-04T10:00:00Z", &[]);
    assert_eq!(
        rate(&tariff, Berlin, &backwards),
        Err(RatingError::EndsBeforeStart)
    );
    let endless = usage("2027-01-04T11:00:00Z", "2029-01-04T10:00:00Z", &[]);
    assert_eq!(rate(&tariff, Berlin, &endless), Err(RatingError::Duration));
    let mut huge = hourly_energy("2027-01-04T10:00:00Z", "2027-01-04T11:00:00Z");
    huge.meter_start_wh = i64::MIN;
    assert_eq!(rate(&tariff, Berlin, &huge), Err(RatingError::Energy));
}

#[test]
fn invalid_tariffs_are_rejected() {
    let energy = price(Dimension::Energy, "0.1", 1);
    let cases = [
        (vec![], TariffError::ElementCount),
        (vec![always(&[energy]); 33], TariffError::ElementCount),
        (vec![always(&[])], TariffError::NoComponents),
        (
            vec![always(&[energy, energy])],
            TariffError::RepeatedDimension,
        ),
        (
            vec![always(&[price(Dimension::Energy, "0.00001", 1)])],
            TariffError::Price,
        ),
        (
            vec![always(&[price(Dimension::Energy, "-1", 1)])],
            TariffError::Price,
        ),
        (
            vec![always(&[price(Dimension::Energy, "1", 0)])],
            TariffError::StepSize,
        ),
        (
            vec![element(
                &[energy],
                Restrictions {
                    min_duration: Some(60),
                    max_duration: Some(60),
                    ..Restrictions::default()
                },
            )],
            TariffError::EmptyRange,
        ),
    ];
    for (elements, error) in cases {
        assert_eq!(tariff("EUR", "0", elements).validate(), Err(error));
    }
    assert_eq!(
        tariff("EUR", "101", vec![always(&[energy])]).validate(),
        Err(TariffError::Vat)
    );
}

#[test]
fn tariffs_and_bills_round_trip_through_json() {
    let json = serde_json::json!({
        "currency": "EUR",
        "vat_percent": "19",
        "elements": [
            {
                "components": [{"dimension": "PARKING_TIME", "price": "2.50", "step_size": 60}],
                "restrictions": {"start_time": "08:00", "days_of_week": ["SUNDAY"], "max_kwh": "5"}
            },
            {"components": [{"dimension": "FLAT", "price": "1", "step_size": 1}]}
        ]
    });
    let parsed: Tariff = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(serde_json::to_value(&parsed).unwrap(), json);

    let usage = usage("2027-01-04T10:00:00Z", "2027-01-04T11:00:00Z", &[]);
    let bill = rate(&parsed, Berlin, &usage).unwrap();
    let text = serde_json::to_string(&bill).unwrap();
    assert_eq!(serde_json::from_str::<Bill>(&text).unwrap(), bill);

    assert!("eur".parse::<Currency>().is_err());
    assert!(serde_json::from_str::<Currency>("\"EURO\"").is_err());
}

/// A tariff that uses every kind of restriction.
fn layered(step_wh: u32) -> Tariff {
    let components = |energy: &str, time: &str| {
        [
            price(Dimension::Energy, energy, step_wh),
            price(Dimension::Time, time, 60),
            price(Dimension::ParkingTime, time, 300),
        ]
    };
    tariff(
        "EUR",
        "7",
        vec![
            element(
                &components("0.21", "0.5"),
                Restrictions {
                    start_time: clock("22:00"),
                    end_time: clock("06:00"),
                    ..Restrictions::default()
                },
            ),
            element(
                &components("0.33", "1.5"),
                Restrictions {
                    min_kwh: Some(dec("7.5")),
                    ..Restrictions::default()
                },
            ),
            element(
                &components("0.44", "2"),
                Restrictions {
                    max_duration: Some(5_000),
                    ..Restrictions::default()
                },
            ),
            always(&components("0.55", "3")),
        ],
    )
}

const SPLIT_PARTS: i64 = 4;

/// Sessions whose intervals last and register a multiple of `SPLIT_PARTS`.
fn session() -> impl Strategy<Value = Usage> {
    let step = (1..6_000_i64, 0..3_000_i64);
    (
        0..30_000_000_i64,
        prop::collection::vec(step, 1..12),
        prop::collection::vec((0..40_000_i64, 0..4_000_i64), 0..3),
    )
        .prop_map(|(offset, steps, idle)| {
            let start = at("2027-03-01T00:00:00Z") + TimeDelta::seconds(offset);
            let mut time = start;
            let mut energy_wh = 0;
            let readings = steps
                .into_iter()
                .map(|(seconds, wh)| {
                    time += TimeDelta::seconds(seconds * SPLIT_PARTS);
                    energy_wh += wh * SPLIT_PARTS;
                    Reading {
                        at: time,
                        energy_wh,
                    }
                })
                .collect();
            let idle = idle
                .into_iter()
                .map(|(from, length)| {
                    let from = start + TimeDelta::seconds(from);
                    Range {
                        from,
                        to: from + TimeDelta::seconds(length),
                    }
                })
                .collect();
            Usage {
                started_at: start,
                ended_at: time,
                meter_start_wh: 0,
                readings,
                idle,
            }
        })
}

/// Mostly plausible register values, so that rating gets past its range checks.
fn register() -> impl Strategy<Value = i64> {
    prop_oneof![9 => 0..100_000_i64, 1 => any::<i64>()]
}

proptest! {
    #[test]
    fn billed_energy_is_the_register_energy_rounded_to_the_step(
        usage in session(),
        step in 1..2_000_u32,
    ) {
        let bill = rate(&layered(step), Berlin, &usage).unwrap();
        let billed: Decimal = bill
            .lines
            .iter()
            .filter(|l| l.dimension == Dimension::Energy)
            .map(|l| l.quantity * dec("1000"))
            .sum();
        let registered = usage.readings.last().unwrap().energy_wh;
        let step = i64::from(step);
        let rounded = (registered + step - 1) / step * step;
        prop_assert_eq!(billed, Decimal::from(rounded));
    }

    #[test]
    fn splitting_a_reading_interval_keeps_the_total(
        usage in session(),
        which in any::<prop::sample::Index>(),
        part in 1..SPLIT_PARTS,
    ) {
        let index = which.index(usage.readings.len());
        let to = usage.readings[index];
        let from = index.checked_sub(1).map_or(
            Reading { at: usage.started_at, energy_wh: 0 },
            |i| usage.readings[i],
        );
        let mut split = usage.clone();
        split.readings.push(Reading {
            at: from.at + (to.at - from.at) / SPLIT_PARTS as i32 * part as i32,
            energy_wh: from.energy_wh + (to.energy_wh - from.energy_wh) / SPLIT_PARTS * part,
        });
        let whole = rate(&layered(1), Berlin, &usage).unwrap();
        let parts = rate(&layered(1), Berlin, &split).unwrap();
        prop_assert!(whole.total.abs_diff(parts.total) <= whole.lines.len() as u64);
    }

    #[test]
    fn reading_order_does_not_matter(
        (usage, shuffled) in session().prop_flat_map(|usage| {
            let readings = Just(usage.readings.clone()).prop_shuffle();
            (Just(usage), readings)
        }),
    ) {
        let expected = rate(&layered(100), Berlin, &usage);
        let mut permuted = usage;
        permuted.readings = shuffled;
        prop_assert_eq!(rate(&layered(100), Berlin, &permuted), expected);
    }

    #[test]
    fn arbitrary_input_never_panics(
        start in any::<i64>(),
        length in prop_oneof![9 => -100..40_000_000_i64, 1 => any::<i64>()],
        meter_start_wh in register(),
        readings in prop::collection::vec((-100..40_000_000_i64, register()), 0..8),
        idle in prop::collection::vec((any::<i32>(), any::<i32>()), 0..4),
        limit in any::<i64>(),
        unit_price in any::<u32>(),
        zone in prop::sample::select(chrono_tz::TZ_VARIANTS.to_vec()),
    ) {
        let instant = |seconds: i64| {
            DateTime::from_timestamp(seconds % 300_000_000_000, 0).unwrap_or_default()
        };
        let start = if start % 2 == 0 { start % 4_000_000_000 } else { start };
        let after = |seconds: i64| instant(start.saturating_add(seconds));
        let usage = Usage {
            started_at: instant(start),
            ended_at: after(length),
            meter_start_wh,
            readings: readings
                .into_iter()
                .map(|(seconds, energy_wh)| Reading { at: after(seconds), energy_wh })
                .collect(),
            idle: idle
                .into_iter()
                .map(|(from, to)| Range { from: after(from.into()), to: after(to.into()) })
                .collect(),
        };
        let mut tariff = layered(u32::MAX);
        tariff.elements[1].restrictions.min_kwh = Some(Decimal::new(limit.saturating_abs(), 3));
        tariff.elements[3].components[0].price = Decimal::from(unit_price);
        let _ = rate(&tariff, zone, &usage);
    }
}
