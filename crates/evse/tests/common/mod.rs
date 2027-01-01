use evse::{Config, Controller, Inputs, Millis, Outputs, PilotReading, Request};

pub const CONFIG: Config = Config {
    max_current_ma: 32_000,
    max_temperature_c: 70,
};
pub const TICK: Millis = 10;

pub const fn reading(high_mv: i32) -> PilotReading {
    PilotReading {
        high_mv,
        low_mv: -12_000,
    }
}

pub const A: PilotReading = reading(12_000);
pub const B: PilotReading = reading(9_000);
pub const C: PilotReading = reading(6_000);
pub const D: PilotReading = reading(3_000);
pub const E: PilotReading = reading(0);

/// A controller with a contactor that follows its command.
pub struct Station {
    pub controller: Controller,
    pub now: Millis,
    pub inputs: Inputs,
    pub request: Request,
    pub outputs: Outputs,
    /// `Some` overrides the mirror contact.
    pub stuck: Option<bool>,
}

impl Station {
    pub fn new() -> Self {
        Self {
            controller: Controller::new(CONFIG),
            now: 0,
            inputs: Inputs {
                pilot: A,
                contactor_closed: false,
                residual_current: false,
                earth_ok: true,
                temperature_c: 20,
                current_ma: 0,
            },
            request: Request {
                authorized: true,
                limit_ma: 16_000,
            },
            outputs: Outputs {
                pilot: evse::PilotDrive::Steady,
                close_contactor: false,
            },
            stuck: None,
        }
    }

    pub fn charging() -> Self {
        let mut station = Self::new();
        station.plug(B, 100);
        station.plug(C, 100);
        assert!(station.outputs.close_contactor);
        station
    }

    pub fn step_at(&mut self, now: Millis) -> Outputs {
        self.now = now;
        self.inputs.contactor_closed = self.stuck.unwrap_or(self.outputs.close_contactor);
        self.outputs = self.controller.step(now, &self.inputs, self.request);
        self.outputs
    }

    pub fn tick(&mut self) -> Outputs {
        self.step_at(self.now + TICK)
    }

    pub fn run(&mut self, duration: Millis) -> Outputs {
        let end = self.now + duration;
        while self.now < end {
            self.tick();
        }
        self.outputs
    }

    pub fn plug(&mut self, pilot: PilotReading, duration: Millis) -> Outputs {
        self.inputs.pilot = pilot;
        self.run(duration)
    }
}
