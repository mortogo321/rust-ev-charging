use evse::Duty;
use proptest::prelude::*;

/// Currents between the two formulas of the standard, which no duty can express.
const GAP_MA: std::ops::Range<u32> = 51_250..52_750;

#[test]
fn duty_follows_the_formulas_of_the_standard() {
    for (ma, per_mille) in [
        (6_000, 100),
        (10_000, 166),
        (16_000, 266),
        (32_000, 533),
        (51_000, 850),
        (52_749, 850),
        (52_750, 851),
        (63_000, 892),
        (80_000, 960),
    ] {
        assert_eq!(
            Duty::from_current_ma(ma).map(Duty::per_mille),
            Some(per_mille),
            "{ma} mA"
        );
    }
}

#[test]
fn currents_below_six_amperes_have_no_duty() {
    assert_eq!(Duty::from_current_ma(0), None);
    assert_eq!(Duty::from_current_ma(5_999), None);
}

#[test]
fn currents_above_eighty_amperes_clamp_to_96_percent() {
    assert_eq!(
        Duty::from_current_ma(u32::MAX).map(Duty::per_mille),
        Some(960)
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4_096))]

    #[test]
    fn a_duty_never_advertises_more_than_asked(ma in 6_000u32..=80_000) {
        let advertised = Duty::from_current_ma(ma).map(Duty::current_ma);
        prop_assert!(advertised.is_some_and(|advertised| advertised <= ma));
        if !GAP_MA.contains(&ma) {
            prop_assert!(advertised.is_some_and(|advertised| ma - advertised < 250));
        }
    }
}
