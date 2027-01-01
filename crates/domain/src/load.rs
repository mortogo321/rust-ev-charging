//! Shares one grid connection between several EVSEs. Currents are per phase, in mA.

/// IEC 61851: below 6 A a car cannot charge.
pub const MIN_CURRENT_MA: u32 = 6_000;
/// OCPP limits have one decimal.
pub const STEP_MA: u32 = 100;
/// Smaller raises are not worth a message unless they reach the target.
const WORTHWHILE_RAISE_MA: u32 = 1_000;

/// What the planner knows about one EVSE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Evse<K> {
    pub key: K,
    /// Hardware limit.
    pub max_ma: u32,
    /// The most it may be drawing right now. A raise counts as soon as it is sent, a
    /// reduction only once the station has confirmed it.
    pub granted_ma: u32,
    /// A session is running.
    pub active: bool,
    /// Online, and no earlier change still waiting for its answer.
    pub steerable: bool,
}

/// A new current limit to send to an EVSE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Change<K> {
    pub key: K,
    pub limit_ma: u32,
}

/// Whether every EVSE can hold the minimum current at the same time.
pub fn fits(site_limit_ma: u32, evses: usize) -> bool {
    u64::try_from(evses)
        .ok()
        .and_then(|n| n.checked_mul(MIN_CURRENT_MA.into()))
        .is_some_and(|needed| needed <= u64::from(site_limit_ma))
}

/// The changes to send now: every reduction, then the raises that fit into free headroom.
pub fn plan<K: Copy + Ord>(site_limit_ma: u32, evses: &[Evse<K>]) -> Vec<Change<K>> {
    let mut reserved = 0_u64;
    let mut targets = Vec::new();
    let mut sharing = Vec::new();
    for evse in evses {
        if !evse.steerable {
            reserved = reserved.saturating_add(evse.granted_ma.into());
        } else if evse.active {
            sharing.push(evse);
        } else {
            reserved = reserved.saturating_add(MIN_CURRENT_MA.into());
            targets.push((evse, MIN_CURRENT_MA));
        }
    }
    let budget = u64::from(site_limit_ma).saturating_sub(reserved);
    targets.extend(share(budget, sharing));

    let mut changes = Vec::new();
    let mut raises = Vec::new();
    for (evse, target) in targets {
        if target < evse.granted_ma {
            changes.push(Change {
                key: evse.key,
                limit_ma: target,
            });
        } else if target > evse.granted_ma {
            raises.push((evse, target));
        }
    }

    let granted = evses
        .iter()
        .fold(0_u64, |sum, e| sum.saturating_add(e.granted_ma.into()));
    let mut headroom = u64::from(site_limit_ma).saturating_sub(granted);
    raises.sort_unstable_by_key(|(evse, _)| (evse.granted_ma, evse.key));
    for (evse, target) in raises {
        let reachable = u64::from(evse.granted_ma).saturating_add(headroom);
        let limit = u32::try_from(reachable).map_or(target, |r| floor_to_step(r).min(target));
        let worthwhile =
            limit == target || limit.saturating_sub(evse.granted_ma) >= WORTHWHILE_RAISE_MA;
        if limit > evse.granted_ma && limit >= MIN_CURRENT_MA && worthwhile {
            headroom = headroom.saturating_sub((limit - evse.granted_ma).into());
            changes.push(Change {
                key: evse.key,
                limit_ma: limit,
            });
        }
    }
    changes
}

fn floor_to_step(ma: u32) -> u32 {
    ma - ma % STEP_MA
}

/// The most a sharing EVSE is ever given. Never below the minimum.
fn cap<K>(evse: &Evse<K>) -> u32 {
    floor_to_step(evse.max_ma).max(MIN_CURRENT_MA)
}

/// Water filling: equal shares, with what capped EVSEs leave going to the others.
fn share<K: Copy + Ord>(budget: u64, mut evses: Vec<&Evse<K>>) -> Vec<(&Evse<K>, u32)> {
    evses.sort_unstable_by_key(|e| (cap(e), e.key));
    let mut remaining = budget / u64::from(STEP_MA);
    let mut targets = Vec::with_capacity(evses.len());
    let mut open = evses.as_mut_slice();
    while let Some(&first) = open.first() {
        let count = open.len() as u64;
        let level = remaining / count;
        let first_cap = u64::from(cap(first) / STEP_MA);
        if first_cap > level {
            break;
        }
        // `first_cap <= level` keeps the subtraction in range.
        remaining -= first_cap;
        targets.push((first, cap(first)));
        open = &mut open[1..];
    }

    let count = open.len() as u64;
    if count == 0 {
        return targets;
    }
    let level = remaining / count;
    let leftover = remaining % count;
    open.sort_unstable_by_key(|e| e.key);
    for (index, evse) in (0_u64..).zip(open.iter()) {
        let steps = level + u64::from(index < leftover);
        // Every open cap exceeds `level`, so the share fits in `u32`.
        let limit = u32::try_from(steps)
            .map_or(cap(evse), |s| s.saturating_mul(STEP_MA))
            .max(MIN_CURRENT_MA);
        targets.push((*evse, limit));
    }
    targets
}
