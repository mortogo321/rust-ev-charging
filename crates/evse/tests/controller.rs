mod common;

use common::*;
use evse::{Duty, Fault, Millis, Pilot, PilotDrive, PilotReading, State};
use proptest::prelude::*;

fn pwm(ma: u32) -> PilotDrive {
    PilotDrive::Pwm(Duty::from_current_ma(ma).expect("at least 6 A"))
}

fn faulted(station: &Station, fault: Fault) {
    assert_eq!(station.controller.state(), State::Faulted(fault));
    assert!(!station.outputs.close_contactor);
    let drive = if fault.is_latched() {
        PilotDrive::Fault
    } else {
        PilotDrive::Steady
    };
    assert_eq!(station.outputs.pilot, drive);
}

#[test]
fn a_pilot_level_counts_after_30_ms() {
    let mut station = Station::new();
    station.inputs.pilot = B;
    station.step_at(100);
    station.step_at(129);
    assert_eq!(station.controller.vehicle(), Pilot::A);
    assert_eq!(station.outputs.pilot, PilotDrive::Steady);
    station.step_at(130);
    assert_eq!(station.controller.vehicle(), Pilot::B);
    assert_eq!(station.controller.state(), State::Connected);
    assert_eq!(station.outputs.pilot, pwm(16_000));
}

#[test]
fn levels_split_halfway_and_boundaries_supply_less() {
    for (high_mv, level) in [
        (10_500, Pilot::A),
        (10_499, Pilot::B),
        (7_500, Pilot::B),
        (7_499, Pilot::C),
        (4_501, Pilot::C),
        (4_500, Pilot::D),
        (1_500, Pilot::E),
        (-6_000, Pilot::E),
        (-6_001, Pilot::F),
    ] {
        let mut station = Station::new();
        station.request.authorized = false;
        station.plug(reading(high_mv), 100);
        assert_eq!(station.controller.vehicle(), level, "{high_mv} mV");
    }
}

#[test]
fn no_pwm_without_a_vehicle_authorization_and_six_amperes() {
    for (pilot, authorized, limit_ma) in [(A, true, 16_000), (B, false, 16_000), (B, true, 5_999)] {
        let mut station = Station::new();
        station.request.authorized = authorized;
        station.request.limit_ma = limit_ma;
        assert_eq!(station.plug(pilot, 100).pilot, PilotDrive::Steady);
    }
}

#[test]
fn the_offer_is_capped_by_the_station_rating() {
    let mut station = Station::new();
    station.request.limit_ma = 63_000;
    assert_eq!(station.plug(B, 100).pilot, pwm(32_000));
}

#[test]
fn the_contactor_closes_in_state_c_and_the_limit_only_changes_the_duty() {
    let mut station = Station::charging();
    assert_eq!(station.controller.state(), State::Charging);
    station.request.limit_ma = 8_000;
    let outputs = station.tick();
    assert_eq!(outputs.pilot, pwm(8_000));
    assert!(outputs.close_contactor);
}

#[test]
fn a_vehicle_already_in_state_c_gets_pwm_before_power() {
    let mut station = Station::new();
    station.inputs.pilot = C;
    station.step_at(100);
    let outputs = station.step_at(130);
    assert_eq!(outputs.pilot, pwm(16_000));
    assert!(!outputs.close_contactor);
    assert!(station.tick().close_contactor);
}

#[test]
fn unplugging_under_load_opens_with_the_debounced_change() {
    let mut station = Station::charging();
    station.inputs.pilot = A;
    station.run(30);
    assert!(station.outputs.close_contactor);
    station.tick();
    assert_eq!(station.controller.vehicle(), Pilot::A);
    assert!(!station.outputs.close_contactor);
    assert_eq!(station.controller.state(), State::Idle);
}

#[test]
fn a_noisy_unplug_still_opens() {
    let mut station = Station::charging();
    for pilot in [A, B, A, B] {
        station.inputs.pilot = pilot;
        station.tick();
    }
    assert!(!station.outputs.close_contactor);
}

#[test]
fn the_contactor_stays_open_for_5_s_after_opening() {
    let mut station = Station::charging();
    station.inputs.pilot = B;
    while station.tick().close_contactor {}
    let opened_at = station.now;
    station.plug(C, 100);
    station.step_at(opened_at + 4_999);
    assert!(!station.outputs.close_contactor);
    station.step_at(opened_at + 5_000);
    assert!(station.outputs.close_contactor);
}

#[test]
fn withdrawing_the_offer_waits_for_the_vehicle_to_stop() {
    let mut station = Station::charging();
    station.request.authorized = false;
    let outputs = station.tick();
    assert_eq!(station.controller.state(), State::Stopping);
    assert_eq!(outputs.pilot, PilotDrive::Steady);
    assert!(outputs.close_contactor);
    station.plug(B, 40);
    assert!(!station.outputs.close_contactor);
    assert_eq!(station.controller.state(), State::Connected);
}

#[test]
fn a_vehicle_that_does_not_stop_is_cut_off_after_6_s() {
    let mut station = Station::charging();
    station.request.limit_ma = 0;
    station.tick();
    let stopping_at = station.now;
    station.step_at(stopping_at + 5_999);
    assert!(station.outputs.close_contactor);
    station.step_at(stopping_at + 6_000);
    assert!(!station.outputs.close_contactor);
    assert_eq!(station.controller.state(), State::Connected);
}

#[test]
fn a_restored_offer_resumes_charging() {
    let mut station = Station::charging();
    station.request.authorized = false;
    station.run(1_000);
    station.request.authorized = true;
    station.tick();
    assert_eq!(station.controller.state(), State::Charging);
}

/// Applies or removes the cause of a fault.
type SetCause = fn(&mut Station, bool);

#[test]
fn residual_current_and_lost_earth_latch_in_the_same_step() {
    let cases: [(SetCause, Fault); 2] = [
        (
            |s, on| s.inputs.residual_current = on,
            Fault::ResidualCurrent,
        ),
        (|s, on| s.inputs.earth_ok = !on, Fault::EarthMissing),
    ];
    for (set, fault) in cases {
        let mut station = Station::charging();
        set(&mut station, true);
        station.tick();
        faulted(&station, fault);
        station.run(100);
        assert!(!station.controller.clear_fault(), "cause still present");
        set(&mut station, false);
        station.run(2_000);
        faulted(&station, fault);
        station.plug(A, 2_000);
        faulted(&station, fault);
        assert!(station.controller.clear_fault());
        assert!(!station.controller.clear_fault());
    }
}

#[test]
fn a_cleared_fault_does_not_trust_the_vehicle_state_from_before() {
    let mut station = Station::charging();
    station.inputs.residual_current = true;
    station.tick();
    station.inputs.residual_current = false;
    station.plug(A, 6_000);
    assert_eq!(station.controller.vehicle(), Pilot::C);
    assert!(station.controller.clear_fault());
    for _ in 0..10 {
        assert!(!station.tick().close_contactor);
    }
    assert_eq!(station.controller.vehicle(), Pilot::A);
}

#[test]
fn a_contactor_that_stays_closed_is_welded_after_200_ms() {
    let mut station = Station::charging();
    station.stuck = Some(true);
    station.plug(B, 40);
    assert!(!station.outputs.close_contactor);
    let opened_at = station.now;
    station.step_at(opened_at + 199);
    assert_eq!(station.controller.state(), State::Connected);
    station.step_at(opened_at + 200);
    faulted(&station, Fault::ContactorWelded);
    assert!(!station.controller.clear_fault());
    station.stuck = None;
    station.tick();
    assert!(station.controller.clear_fault());
}

#[test]
fn a_contactor_that_does_not_close_faults_after_200_ms() {
    let mut station = Station::new();
    station.stuck = Some(false);
    station.plug(B, 100);
    station.inputs.pilot = C;
    while !station.tick().close_contactor {}
    let closed_at = station.now;
    station.step_at(closed_at + 199);
    assert!(station.outputs.close_contactor);
    station.step_at(closed_at + 200);
    faulted(&station, Fault::ContactorOpen);
    assert!(station.controller.clear_fault());
}

#[test]
fn overcurrent_needs_5_s_above_the_tolerance() {
    let mut station = Station::charging();
    // 266 per mille is 15.96 A: tolerated up to 18.556 A.
    station.inputs.current_ma = 18_556;
    station.run(10_000);
    assert!(station.outputs.close_contactor);
    station.inputs.current_ma = 18_557;
    station.tick();
    let since = station.now;
    station.step_at(since + 4_999);
    assert!(station.outputs.close_contactor);
    station.step_at(since + 5_000);
    faulted(&station, Fault::Overcurrent);
}

#[test]
fn lowering_the_limit_does_not_restart_the_overcurrent_timer() {
    let mut station = Station::charging();
    station.inputs.current_ma = 20_000;
    station.tick();
    let since = station.now;
    station.run(4_000);
    station.request.limit_ma = 10_000;
    station.step_at(since + 4_999);
    assert!(station.outputs.close_contactor);
    station.step_at(since + 5_000);
    faulted(&station, Fault::Overcurrent);
}

#[test]
fn a_lower_limit_binds_after_5_s() {
    let mut station = Station::charging();
    station.inputs.current_ma = 16_000;
    station.request.limit_ma = 10_000;
    station.tick();
    station.run(5_000);
    station.tick();
    let since = station.now;
    station.step_at(since + 4_999);
    assert!(station.outputs.close_contactor);
    station.step_at(since + 5_000);
    faulted(&station, Fault::Overcurrent);
}

#[test]
fn reductions_every_4_s_do_not_postpone_the_cutoff() {
    let mut station = Station::charging();
    station.inputs.current_ma = 16_000;
    for limit_ma in [14_000, 12_000, 10_000] {
        station.request.limit_ma = limit_ma;
        station.run(4_000);
    }
    faulted(&station, Fault::Overcurrent);
}

/// Limits requested at consecutive steps: jumps and ramps, starting at 16 A.
fn limit_profile() -> impl Strategy<Value = Vec<u32>> {
    let segment = (6_000u32..=32_000, 1u32..200, any::<bool>());
    prop::collection::vec(segment, 1..12).prop_map(|segments| {
        let mut limits = vec![16_000];
        let mut from = 16_000;
        for (to, steps, ramp) in segments {
            limits.extend((1..=steps).map(|step| {
                if ramp {
                    (from * (steps - step) + to * step) / steps
                } else {
                    to
                }
            }));
            from = to;
        }
        limits
    })
}

proptest! {
    #[test]
    fn a_vehicle_that_follows_every_limit_within_5_s_keeps_charging(limits in limit_profile()) {
        const STEP: Millis = 100;
        const FOLLOW_STEPS: usize = 50;
        let mut station = Station::charging();
        for (index, &limit_ma) in limits.iter().enumerate().skip(1) {
            // The slowest vehicle allowed draws the highest limit of the last 5 s.
            let recent = &limits[index.saturating_sub(FOLLOW_STEPS)..index];
            station.inputs.current_ma = recent.iter().copied().max().unwrap_or_default();
            station.request.limit_ma = limit_ma;
            station.step_at(station.now + STEP);
            prop_assert_eq!(station.controller.state(), State::Charging);
        }
    }
}

#[test]
fn overtemperature_ends_10_degrees_below_the_maximum() {
    let mut station = Station::charging();
    station.inputs.temperature_c = 70;
    station.tick();
    faulted(&station, Fault::Overtemperature);
    station.inputs.temperature_c = 61;
    station.run(10_000);
    faulted(&station, Fault::Overtemperature);
    assert!(!station.controller.clear_fault());
    station.inputs.temperature_c = 60;
    station.run(20);
    assert_eq!(station.controller.state(), State::Charging);
}

fn no_diode(pilot: PilotReading) -> PilotReading {
    PilotReading {
        low_mv: -9_999,
        ..pilot
    }
}

#[test]
fn a_missing_diode_is_detected_under_pwm_only() {
    let mut station = Station::new();
    station.request.authorized = false;
    station.plug(no_diode(B), 1_000);
    assert_eq!(station.controller.state(), State::Connected);
    station.request.authorized = true;
    station.run(50);
    faulted(&station, Fault::DiodeMissing);
}

#[test]
fn the_contactor_does_not_close_before_the_diode_is_seen() {
    let mut station = Station::new();
    station.plug(no_diode(B), 20);
    station.inputs.pilot = no_diode(C);
    for _ in 0..20 {
        assert!(!station.tick().close_contactor);
    }
}

#[test]
fn faults_of_the_vehicle_end_after_1_s_unplugged() {
    let cases = [
        (D, Fault::VentilationRequired),
        (no_diode(B), Fault::DiodeMissing),
    ];
    for (pilot, fault) in cases {
        let mut station = Station::new();
        station.plug(B, 100);
        station.plug(pilot, 100);
        faulted(&station, fault);
        station.plug(B, 2_000);
        faulted(&station, fault);
        station.inputs.pilot = A;
        while station.controller.vehicle() != Pilot::A {
            station.tick();
        }
        let unplugged_at = station.now;
        station.step_at(unplugged_at + 999);
        faulted(&station, fault);
        station.step_at(unplugged_at + 1_000);
        assert_eq!(station.controller.state(), State::Idle);
    }
}

#[test]
fn a_pilot_short_ends_as_soon_as_the_pilot_reads_a() {
    let mut station = Station::charging();
    station.plug(E, 40);
    faulted(&station, Fault::PilotShort);
    station.plug(A, 40);
    assert_eq!(station.controller.state(), State::Idle);
}

#[test]
fn only_a_latched_fault_replaces_an_unlatched_one() {
    let mut station = Station::charging();
    station.plug(D, 40);
    station.inputs.temperature_c = 90;
    station.tick();
    faulted(&station, Fault::VentilationRequired);
    station.inputs.earth_ok = false;
    station.tick();
    faulted(&station, Fault::EarthMissing);
    station.inputs.earth_ok = true;
    station.run(100);
    faulted(&station, Fault::EarthMissing);
}

#[test]
fn time_running_backwards_does_not_pass() {
    let mut station = Station::new();
    station.inputs.pilot = B;
    station.step_at(1_000);
    station.step_at(0);
    station.step_at(1_029);
    assert_eq!(station.controller.vehicle(), Pilot::A);
    station.step_at(u64::MAX);
    assert_eq!(station.controller.vehicle(), Pilot::B);
    station.step_at(0);
}
