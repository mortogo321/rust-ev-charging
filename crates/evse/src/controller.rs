use crate::pilot::PilotFilter;
use crate::{Duty, Fault, Millis, Pilot, PilotReading};

/// Shortest time the contactor stays open before it may close again.
const REOPEN_DELAY_MS: Millis = 5_000;
/// How long a vehicle has to stop by itself once the offer is withdrawn.
const STOP_TIMEOUT_MS: Millis = 6_000;
/// How long the mirror contact may disagree with the command.
const FEEDBACK_TIMEOUT_MS: Millis = 200;
/// A missing diode is debounced like a change of the pilot level.
const DIODE_TIMEOUT_MS: Millis = 30;
/// How long a vehicle has to follow a lower limit.
const FOLLOW_TIMEOUT_MS: Millis = 5_000;
/// How long the current may exceed the tolerance.
const OVERCURRENT_TIMEOUT_MS: Millis = 5_000;
/// Tolerated excess over the enforced limit: 10 % plus a fixed margin.
const OVERCURRENT_PERCENT: u32 = 10;
const OVERCURRENT_MARGIN_MA: u32 = 1_000;
/// How long the vehicle must be unplugged to end a fault.
const UNPLUGGED_MS: Millis = 1_000;
/// How far the temperature must fall below the maximum.
const TEMPERATURE_HYSTERESIS_C: i16 = 10;

/// Ratings of the station.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub max_current_ma: u32,
    pub max_temperature_c: i16,
}

/// Measurements of one step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Inputs {
    pub pilot: PilotReading,
    /// State of the contactor's mirror contact.
    pub contactor_closed: bool,
    pub residual_current: bool,
    pub earth_ok: bool,
    pub temperature_c: i16,
    /// Current of the most loaded phase.
    pub current_ma: u32,
}

/// What the network side asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request {
    pub authorized: bool,
    pub limit_ma: u32,
}

/// What the control pilot is to drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PilotDrive {
    /// Constant +12 V.
    Steady,
    Pwm(Duty),
    /// Constant -12 V.
    Fault,
}

/// Commands to apply until the next step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outputs {
    pub pilot: PilotDrive,
    pub close_contactor: bool,
}

/// State of the charging station.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// No vehicle.
    Idle,
    /// Vehicle plugged in, contactor open.
    Connected,
    /// Contactor closed and current offered.
    Charging,
    /// Offer withdrawn, contactor still closed while the vehicle ramps down.
    Stopping,
    Faulted(Fault),
}

impl State {
    const fn closes_contactor(self) -> bool {
        matches!(self, State::Charging | State::Stopping)
    }
}

/// The interlock of one connector. Call [`Controller::step`] every few
/// milliseconds and apply its outputs.
#[derive(Debug, Clone)]
pub struct Controller {
    config: Config,
    /// Latest time seen, so that time never runs backwards.
    now: Millis,
    state: State,
    vehicle: PilotFilter,
    /// Drive of the last step: the pilot readings of this step were taken under it.
    drive: PilotDrive,
    /// The limit the vehicle is held to. It trails an offer that was lowered.
    enforced: Option<Duty>,
    /// Since when every offer has been below `enforced`.
    lowered_since: Option<Millis>,
    opened_at: Option<Millis>,
    stopping_since: Millis,
    mismatch_since: Option<Millis>,
    no_diode_since: Option<Millis>,
    overcurrent_since: Option<Millis>,
    /// Whether the last step saw something that forbids clearing a latched fault.
    hazard: bool,
}

impl Controller {
    pub const fn new(config: Config) -> Self {
        Self {
            config,
            now: 0,
            state: State::Idle,
            vehicle: PilotFilter::new(),
            drive: PilotDrive::Steady,
            enforced: None,
            lowered_since: None,
            opened_at: None,
            stopping_since: 0,
            mismatch_since: None,
            no_diode_since: None,
            overcurrent_since: None,
            hazard: false,
        }
    }

    /// Advances the station to `now` and returns the commands to apply.
    pub fn step(&mut self, now: Millis, inputs: &Inputs, request: Request) -> Outputs {
        self.now = self.now.max(now);
        let was_closed = self.state.closes_contactor();
        self.hazard = inputs.residual_current || !inputs.earth_ok || inputs.contactor_closed;
        self.read_pilot(inputs.pilot);

        self.end_fault(inputs);
        let detected = self.detect_fault(inputs, was_closed);
        self.raise(detected);

        let offer = self.offer(request);
        self.advance(inputs, offer);

        let outputs = self.outputs(offer);
        self.remember(inputs, was_closed, outputs);
        outputs
    }

    pub const fn state(&self) -> State {
        self.state
    }

    /// The debounced vehicle state.
    pub const fn vehicle(&self) -> Pilot {
        self.vehicle.level()
    }

    /// Clears a latched fault unless the last step saw residual current, a
    /// missing earth or a closed contactor. Returns whether it was cleared.
    pub fn clear_fault(&mut self) -> bool {
        let clearable = matches!(self.state, State::Faulted(fault) if fault.is_latched());
        if !clearable || self.hazard {
            return false;
        }
        self.state = self.resting_state();
        true
    }

    fn read_pilot(&mut self, reading: PilotReading) {
        // At -12 V the vehicle cannot be read.
        if self.drive == PilotDrive::Fault {
            self.vehicle.discard_pending();
        } else {
            self.vehicle.sample(self.now, reading.level());
        }
    }

    fn end_fault(&mut self, inputs: &Inputs) {
        let State::Faulted(fault) = self.state else {
            return;
        };
        let vehicle = self.vehicle.level();
        let unplugged =
            vehicle == Pilot::A && self.elapsed(self.vehicle.level_since()) >= UNPLUGGED_MS;
        let ended = match fault {
            Fault::ResidualCurrent
            | Fault::ContactorWelded
            | Fault::ContactorOpen
            | Fault::EarthMissing => false,
            Fault::Overtemperature => {
                let resume_at = self
                    .config
                    .max_temperature_c
                    .saturating_sub(TEMPERATURE_HYSTERESIS_C);
                inputs.temperature_c <= resume_at
            }
            Fault::PilotShort => vehicle == Pilot::A,
            Fault::Overcurrent | Fault::DiodeMissing | Fault::VentilationRequired => unplugged,
        };
        if ended {
            self.state = self.resting_state();
        }
    }

    /// The highest ranking fault present. Every timer runs on every step.
    fn detect_fault(&mut self, inputs: &Inputs, was_closed: bool) -> Option<Fault> {
        let feedback_failed = held(
            &mut self.mismatch_since,
            inputs.contactor_closed != was_closed,
            self.now,
            FEEDBACK_TIMEOUT_MS,
        );
        let no_diode = held(
            &mut self.no_diode_since,
            matches!(self.drive, PilotDrive::Pwm(_))
                && inputs.pilot.level().is_connected()
                && !inputs.pilot.has_diode(),
            self.now,
            DIODE_TIMEOUT_MS,
        );
        let overcurrent = held(
            &mut self.overcurrent_since,
            self.enforced
                .is_some_and(|limit| inputs.current_ma > tolerated_ma(limit)),
            self.now,
            OVERCURRENT_TIMEOUT_MS,
        );
        let vehicle = self.vehicle.level();

        // Ordered by rank.
        if inputs.residual_current {
            Some(Fault::ResidualCurrent)
        } else if !inputs.earth_ok {
            Some(Fault::EarthMissing)
        } else if feedback_failed && was_closed {
            Some(Fault::ContactorOpen)
        } else if feedback_failed {
            Some(Fault::ContactorWelded)
        } else if vehicle == Pilot::E {
            Some(Fault::PilotShort)
        } else if vehicle == Pilot::D {
            Some(Fault::VentilationRequired)
        } else if no_diode {
            Some(Fault::DiodeMissing)
        } else if overcurrent {
            Some(Fault::Overcurrent)
        } else if inputs.temperature_c >= self.config.max_temperature_c {
            Some(Fault::Overtemperature)
        } else {
            None
        }
    }

    fn raise(&mut self, detected: Option<Fault>) {
        let Some(fault) = detected else {
            return;
        };
        let replaces = match self.state {
            State::Faulted(active) => fault.rank() > active.rank(),
            _ => true,
        };
        if replaces {
            self.state = State::Faulted(fault);
        }
    }

    /// The duty to advertise, if the request and the vehicle allow one.
    fn offer(&self, request: Request) -> Option<Duty> {
        if !request.authorized || !self.vehicle.level().is_connected() {
            return None;
        }
        Duty::from_current_ma(request.limit_ma.min(self.config.max_current_ma))
    }

    /// The transitions of a station without a fault.
    fn advance(&mut self, inputs: &Inputs, offer: Option<Duty>) {
        let in_c = self.vehicle.level() == Pilot::C;
        self.state = match self.state {
            State::Faulted(fault) => State::Faulted(fault),
            State::Charging | State::Stopping if in_c && offer.is_some() => State::Charging,
            State::Charging if in_c => {
                self.stopping_since = self.now;
                State::Stopping
            }
            State::Stopping if in_c && self.elapsed(self.stopping_since) < STOP_TIMEOUT_MS => {
                State::Stopping
            }
            State::Idle | State::Connected if offer.is_some() && self.may_close(inputs) => {
                State::Charging
            }
            _ => self.resting_state(),
        };
    }

    /// The conditions for closing, beyond an offer and the absence of faults.
    fn may_close(&self, inputs: &Inputs) -> bool {
        let cooled_down = self
            .opened_at
            .is_none_or(|opened_at| self.elapsed(opened_at) >= REOPEN_DELAY_MS);
        // The reading must agree with the debounced state, which may be stale
        // after a latched fault, and the diode must have been seen under PWM.
        self.vehicle.level() == Pilot::C
            && inputs.pilot.level() == Pilot::C
            && matches!(self.drive, PilotDrive::Pwm(_))
            && inputs.pilot.has_diode()
            && !inputs.contactor_closed
            && cooled_down
    }

    fn outputs(&self, offer: Option<Duty>) -> Outputs {
        let pilot = match (self.state, offer) {
            (State::Faulted(fault), _) if fault.is_latched() => PilotDrive::Fault,
            (State::Faulted(_), _) | (_, None) => PilotDrive::Steady,
            (_, Some(duty)) => PilotDrive::Pwm(duty),
        };
        Outputs {
            pilot,
            close_contactor: self.state.closes_contactor(),
        }
    }

    fn remember(&mut self, inputs: &Inputs, was_closed: bool, outputs: Outputs) {
        let closed = outputs.close_contactor;
        if closed != was_closed {
            // The time to follow a new command starts now.
            self.mismatch_since = (inputs.contactor_closed != closed).then_some(self.now);
        }
        // Open time counts from the command and from the mirror contact.
        if !closed && (was_closed || inputs.contactor_closed) {
            self.opened_at = Some(self.now);
        }
        match outputs.pilot {
            PilotDrive::Pwm(duty) => self.enforce(duty),
            _ if !closed => self.enforced = None,
            _ => {}
        }
        self.drive = outputs.pilot;
    }

    /// Updates the limit the vehicle is held to. A raise counts at once, a
    /// reduction 5 s after the first offer below the limit. Further reductions
    /// do not postpone that; the overcurrent timer leaves 5 s to follow them.
    fn enforce(&mut self, offered: Duty) {
        let lower = self.enforced.is_some_and(|limit| offered < limit);
        let due = held(&mut self.lowered_since, lower, self.now, FOLLOW_TIMEOUT_MS);
        if due || !lower {
            self.enforced = Some(offered);
            self.lowered_since = None;
        }
    }

    const fn resting_state(&self) -> State {
        if self.vehicle.level().is_connected() {
            State::Connected
        } else {
            State::Idle
        }
    }

    const fn elapsed(&self, since: Millis) -> Millis {
        self.now.saturating_sub(since)
    }
}

/// Whether `condition` has now held without a break for `duration`.
fn held(since: &mut Option<Millis>, condition: bool, now: Millis, duration: Millis) -> bool {
    if !condition {
        *since = None;
        return false;
    }
    now.saturating_sub(*since.get_or_insert(now)) >= duration
}

const fn tolerated_ma(limit: Duty) -> u32 {
    let limit_ma = limit.current_ma();
    limit_ma + limit_ma * OVERCURRENT_PERCENT / 100 + OVERCURRENT_MARGIN_MA
}
