use crate::Millis;

/// How long a new pilot level must be stable before it counts.
const DEBOUNCE_MS: Millis = 30;

// Halfway between the nominal levels +12, +9, +6, +3, 0 and -12 V. A reading
// exactly on a boundary takes the state that supplies less.
const A_FLOOR_MV: i32 = 10_500;
const B_FLOOR_MV: i32 = 7_500;
const C_ABOVE_MV: i32 = 4_500;
const D_ABOVE_MV: i32 = 1_500;
const E_FLOOR_MV: i32 = -6_000;
/// With PWM running, a vehicle's diode keeps the negative peak at or below this.
const DIODE_CEILING_MV: i32 = -10_000;

/// Vehicle states of IEC 61851-1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pilot {
    A,
    B,
    C,
    D,
    E,
    F,
}

impl Pilot {
    pub(crate) const fn is_connected(self) -> bool {
        matches!(self, Pilot::B | Pilot::C | Pilot::D)
    }
}

/// Positive and negative peak of the control pilot at the connector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PilotReading {
    pub high_mv: i32,
    pub low_mv: i32,
}

impl PilotReading {
    pub(crate) const fn level(self) -> Pilot {
        match self.high_mv {
            mv if mv >= A_FLOOR_MV => Pilot::A,
            mv if mv >= B_FLOOR_MV => Pilot::B,
            mv if mv > C_ABOVE_MV => Pilot::C,
            mv if mv > D_ABOVE_MV => Pilot::D,
            mv if mv >= E_FLOOR_MV => Pilot::E,
            _ => Pilot::F,
        }
    }

    /// Only meaningful while PWM runs.
    pub(crate) const fn has_diode(self) -> bool {
        self.low_mv <= DIODE_CEILING_MV
    }
}

/// Debounced vehicle state.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PilotFilter {
    level: Pilot,
    level_since: Millis,
    candidate: Pilot,
    candidate_since: Millis,
    /// Since when every reading has differed from `level`.
    left_since: Option<Millis>,
}

impl PilotFilter {
    pub(crate) const fn new() -> Self {
        Self {
            level: Pilot::A,
            level_since: 0,
            candidate: Pilot::A,
            candidate_since: 0,
            left_since: None,
        }
    }

    pub(crate) const fn level(&self) -> Pilot {
        self.level
    }

    pub(crate) const fn level_since(&self) -> Millis {
        self.level_since
    }

    pub(crate) fn sample(&mut self, now: Millis, raw: Pilot) {
        if raw == self.level {
            self.discard_pending();
            return;
        }
        let left_since = *self.left_since.get_or_insert(now);
        if raw != self.candidate {
            self.candidate = raw;
            self.candidate_since = now;
        }
        let stable = now.saturating_sub(self.candidate_since) >= DEBOUNCE_MS;
        // A noisy unplug under load must not keep the contactor closed.
        let left_c = self.level == Pilot::C && now.saturating_sub(left_since) >= DEBOUNCE_MS;
        if stable || left_c {
            self.level = raw;
            self.level_since = now;
            self.left_since = None;
        }
    }

    /// Forgets a change that has not counted yet.
    pub(crate) fn discard_pending(&mut self) {
        self.candidate = self.level;
        self.left_since = None;
    }
}
