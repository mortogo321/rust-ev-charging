/// Why the station refuses to supply energy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    ResidualCurrent,
    ContactorWelded,
    /// The contactor did not close, or opened without being told to.
    ContactorOpen,
    EarthMissing,
    Overtemperature,
    Overcurrent,
    PilotShort,
    DiodeMissing,
    VentilationRequired,
}

impl Fault {
    /// A latched fault stays until [`crate::Controller::clear_fault`] succeeds.
    pub const fn is_latched(self) -> bool {
        matches!(
            self,
            Fault::ResidualCurrent
                | Fault::ContactorWelded
                | Fault::ContactorOpen
                | Fault::EarthMissing
        )
    }

    /// A fault replaces an active one only if it ranks higher: latched faults
    /// first, then those that need an unplug, then the one that ends by itself.
    pub(crate) const fn rank(self) -> u8 {
        match self {
            Fault::Overtemperature => 0,
            _ if self.is_latched() => 2,
            _ => 1,
        }
    }
}
