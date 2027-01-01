/// Lowest current the control pilot can advertise.
const MIN_CURRENT_MA: u32 = 6_000;
/// Highest current the control pilot can advertise (96 % duty).
const MAX_CURRENT_MA: u32 = 80_000;
/// Last duty of the lower range, in 1/1000.
const LOW_RANGE_END: u32 = 850;
/// Lower range: current = duty(%) x 0.6 A.
const LOW_RANGE_MA_PER_MILLE: u32 = 60;
/// Upper range: current = (duty(%) - 64) x 2.5 A.
const HIGH_RANGE_MA_PER_MILLE: u32 = 250;
const HIGH_RANGE_OFFSET: u32 = 640;
/// Smallest current the upper range can express. Between the end of the lower
/// range (51 A) and this, the last duty of the lower range is the only safe one.
const HIGH_RANGE_START_MA: u32 = (LOW_RANGE_END + 1 - HIGH_RANGE_OFFSET) * HIGH_RANGE_MA_PER_MILLE;

/// Control pilot PWM duty in 1/1000, as defined by IEC 61851-1 Annex A.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Duty(u16);

impl Duty {
    /// The largest duty that advertises at most `ma`, or `None` below 6 A.
    pub const fn from_current_ma(ma: u32) -> Option<Duty> {
        if ma < MIN_CURRENT_MA {
            return None;
        }
        let ma = if ma > MAX_CURRENT_MA {
            MAX_CURRENT_MA
        } else {
            ma
        };
        let per_mille = if ma >= HIGH_RANGE_START_MA {
            ma / HIGH_RANGE_MA_PER_MILLE + HIGH_RANGE_OFFSET
        } else if ma / LOW_RANGE_MA_PER_MILLE < LOW_RANGE_END {
            ma / LOW_RANGE_MA_PER_MILLE
        } else {
            LOW_RANGE_END
        };
        // At most 960 after the clamp above.
        Some(Duty(per_mille as u16))
    }

    /// The current this duty advertises to the vehicle.
    pub const fn current_ma(self) -> u32 {
        let per_mille = self.0 as u32;
        if per_mille <= LOW_RANGE_END {
            per_mille * LOW_RANGE_MA_PER_MILLE
        } else {
            (per_mille - HIGH_RANGE_OFFSET) * HIGH_RANGE_MA_PER_MILLE
        }
    }

    /// The duty in 1/1000.
    pub const fn per_mille(self) -> u16 {
        self.0
    }
}
