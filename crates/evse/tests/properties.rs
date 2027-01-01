use evse::{
    Config, Controller, Fault, Inputs, Millis, Pilot, PilotDrive, PilotReading, Request, State,
};
use proptest::prelude::*;

const CONFIG: Config = Config {
    max_current_ma: 32_000,
    max_temperature_c: 70,
};

const fn reading(high_mv: i32) -> PilotReading {
    PilotReading {
        high_mv,
        low_mv: -12_000,
    }
}

#[derive(Debug, Clone)]
struct Op {
    pilot: PilotReading,
    /// `None`: the mirror contact follows the command.
    feedback: Option<bool>,
    residual_current: bool,
    earth_ok: bool,
    temperature_c: i16,
    current_ma: u32,
    request: Request,
    elapsed: Millis,
    rewind: Millis,
    repeat: u8,
    clear: bool,
}

fn pilot() -> impl Strategy<Value = PilotReading> {
    let nominal = prop_oneof![
        2 => Just(12_000),
        3 => Just(9_000),
        8 => Just(6_000),
        1 => Just(3_000),
        1 => Just(0),
        1 => Just(-12_000),
    ];
    prop_oneof![
        20 => nominal.prop_map(reading),
        1 => (any::<i32>(), any::<i32>()).prop_map(|(high_mv, low_mv)| PilotReading { high_mv, low_mv }),
    ]
}

fn request() -> impl Strategy<Value = Request> {
    let limit = prop_oneof![8 => 6_000u32..90_000, 1 => 0u32..6_000, 1 => any::<u32>()];
    (prop::bool::weighted(0.9), limit).prop_map(|(authorized, limit_ma)| Request {
        authorized,
        limit_ma,
    })
}

fn op() -> impl Strategy<Value = Op> {
    let sensors = (
        prop::option::weighted(0.05, any::<bool>()),
        prop::bool::weighted(0.02),
        prop::bool::weighted(0.98),
        prop_oneof![30 => -40i16..60, 1 => any::<i16>()],
        prop_oneof![10 => 0u32..8_000, 2 => 0u32..100_000, 1 => any::<u32>()],
    );
    let time = (
        prop_oneof![20 => 0u64..60, 4 => 900u64..7_000, 1 => any::<u64>()],
        prop_oneof![20 => Just(0u64), 1 => any::<u64>()],
        1u8..12,
        prop::bool::weighted(0.1),
    );
    (pilot(), sensors, request(), time).prop_map(
        |(
            pilot,
            (feedback, residual_current, earth_ok, temperature_c, current_ma),
            request,
            (elapsed, rewind, repeat, clear),
        )| Op {
            pilot,
            feedback,
            residual_current,
            earth_ok,
            temperature_c,
            current_ma,
            request,
            elapsed,
            rewind,
            repeat,
            clear,
        },
    )
}

fn config() -> impl Strategy<Value = Config> {
    prop_oneof![
        4 => Just(CONFIG),
        1 => (any::<u32>(), any::<i16>()).prop_map(|(max_current_ma, max_temperature_c)| Config {
            max_current_ma,
            max_temperature_c,
        }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2_048))]

    #[test]
    fn the_interlock_holds_for_any_sequence(
        config in config(),
        ops in prop::collection::vec(op(), 1..80),
    ) {
        let mut controller = Controller::new(config);
        let mut clock: Millis = 0;
        let mut latest: Millis = 0;
        let mut closed = false;
        let mut opened_at: Option<Millis> = None;
        let mut stopping_since: Option<Millis> = None;
        let mut latched = false;

        for op in ops {
            if op.clear && controller.clear_fault() {
                latched = false;
            }
            for _ in 0..op.repeat {
                clock = clock.saturating_add(op.elapsed);
                let now = clock.saturating_sub(op.rewind);
                latest = latest.max(now);
                let inputs = Inputs {
                    pilot: op.pilot,
                    contactor_closed: op.feedback.unwrap_or(closed),
                    residual_current: op.residual_current,
                    earth_ok: op.earth_ok,
                    temperature_c: op.temperature_c,
                    current_ma: op.current_ma,
                };
                let outputs = controller.step(now, &inputs, op.request);
                let state = controller.state();

                stopping_since = (state == State::Stopping)
                    .then(|| stopping_since.unwrap_or(latest));
                if outputs.close_contactor {
                    prop_assert!(
                        op.request.authorized && state == State::Charging
                            || stopping_since.is_some_and(|since| latest - since < 6_000)
                    );
                    prop_assert_eq!(controller.vehicle(), Pilot::C);
                    prop_assert!(!matches!(state, State::Faulted(_)));
                    prop_assert!(!inputs.residual_current && inputs.earth_ok);
                    prop_assert!(!latched);
                    if !closed {
                        prop_assert!(opened_at.is_none_or(|at| latest - at >= 5_000));
                    }
                } else if closed {
                    opened_at = Some(latest);
                }
                closed = outputs.close_contactor;

                if let PilotDrive::Pwm(duty) = outputs.pilot {
                    prop_assert!(op.request.authorized);
                    prop_assert!(
                        duty.current_ma() <= op.request.limit_ma.min(config.max_current_ma)
                    );
                }
                latched |= matches!(state, State::Faulted(fault) if Fault::is_latched(fault));
            }
        }
    }
}
