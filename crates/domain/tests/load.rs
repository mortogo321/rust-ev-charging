// Clippy only exempts `#[test]` functions, not the helpers around them.
#![allow(clippy::unwrap_used)]

use domain::load::{Change, Evse, MIN_CURRENT_MA, STEP_MA, fits, plan};
use proptest::prelude::*;

fn evse(key: u8, granted_ma: u32, active: bool) -> Evse<u8> {
    Evse {
        key,
        max_ma: 32_000,
        granted_ma,
        active,
        steerable: true,
    }
}

fn change(key: u8, limit_ma: u32) -> Change<u8> {
    Change { key, limit_ma }
}

#[test]
fn the_minimum_must_fit_every_evse() {
    assert!(fits(18_000, 3));
    assert!(!fits(17_999, 3));
    assert!(!fits(u32::MAX, usize::MAX));
}

#[test]
fn active_evses_share_what_idle_ones_leave() {
    let evses = [
        evse(1, 6_000, true),
        evse(2, 6_000, true),
        evse(3, 6_000, false),
    ];
    assert_eq!(plan(40_000, &evses), [change(1, 17_000), change(2, 17_000)]);
}

#[test]
fn a_capped_evse_leaves_its_share_to_the_others() {
    let mut small = evse(1, 6_000, true);
    small.max_ma = 10_000;
    let evses = [small, evse(2, 6_000, true), evse(3, 6_000, true)];
    assert_eq!(
        plan(50_000, &evses),
        [change(1, 10_000), change(2, 20_000), change(3, 20_000)]
    );
}

#[test]
fn leftover_steps_go_to_the_lowest_keys() {
    let evses = [
        evse(3, 6_000, true),
        evse(1, 6_000, true),
        evse(2, 6_000, true),
    ];
    let mut changes = plan(40_000, &evses);
    changes.sort_by_key(|c| c.key);
    assert_eq!(
        changes,
        [change(1, 13_400), change(2, 13_300), change(3, 13_300)]
    );
}

#[test]
fn raises_wait_until_the_reduction_is_confirmed() {
    let evses = [evse(1, 32_000, true), evse(2, 6_000, true)];
    assert_eq!(plan(38_000, &evses), [change(1, 19_000)]);
    let confirmed = [evse(1, 19_000, true), evse(2, 6_000, true)];
    assert_eq!(plan(38_000, &confirmed), [change(2, 19_000)]);
}

#[test]
fn a_tiny_raise_is_sent_only_if_it_completes_the_target() {
    // 500 mA are free while the other EVSE has yet to confirm its reduction.
    let evses = [evse(1, 20_000, true), evse(2, 10_000, true)];
    assert_eq!(plan(30_500, &evses), [change(1, 15_300)]);
    assert_eq!(plan(12_500, &[evse(1, 12_000, true)]), [change(1, 12_500)]);
}

#[test]
fn an_unsteerable_evse_keeps_its_share_and_an_idle_one_is_lowered() {
    let mut offline = evse(1, 20_000, true);
    offline.steerable = false;
    let evses = [offline, evse(2, 16_000, false), evse(3, 6_000, true)];
    // 48 A less 20 A held and 6 A idle leaves 22 A, but only 6 A are free right now.
    assert_eq!(plan(48_000, &evses), [change(2, 6_000), change(3, 12_000)]);
}

#[derive(Debug, Clone)]
struct Station {
    max_ma: u32,
    real_ma: u32,
    granted_ma: u32,
    active: bool,
    online: bool,
    pending: Option<u32>,
}

impl Station {
    fn new(max_ma: u32) -> Self {
        Self {
            max_ma,
            real_ma: MIN_CURRENT_MA,
            granted_ma: MIN_CURRENT_MA,
            active: false,
            online: true,
            pending: None,
        }
    }

    fn confirm(&mut self) {
        if self.online
            && let Some(limit) = self.pending.take()
        {
            self.real_ma = limit;
            self.granted_ma = limit;
        }
    }
}

#[derive(Debug, Clone)]
enum Event {
    Start,
    Stop,
    Offline,
    Online,
    Confirm,
    Reject,
    Lose { applied: bool },
    Plan,
}

fn event() -> impl Strategy<Value = Event> {
    prop_oneof![
        Just(Event::Start),
        Just(Event::Stop),
        Just(Event::Offline),
        Just(Event::Online),
        Just(Event::Confirm),
        Just(Event::Reject),
        any::<bool>().prop_map(|applied| Event::Lose { applied }),
        Just(Event::Plan),
    ]
}

fn apply(stations: &mut [Station], site: u32, index: usize, event: &Event) {
    let station = &mut stations[index];
    match *event {
        Event::Start => station.active = true,
        Event::Stop => {
            station.active = false;
            // A change in flight still decides what the station does.
            if station.pending.is_none() {
                station.real_ma = MIN_CURRENT_MA;
                if station.online {
                    station.granted_ma = MIN_CURRENT_MA;
                }
            }
        }
        Event::Offline => station.online = false,
        Event::Online => station.online = true,
        Event::Confirm => station.confirm(),
        Event::Reject => {
            if station.online {
                station.pending = None;
            }
        }
        Event::Lose { applied } => {
            if let Some(limit) = station.pending.take()
                && applied
            {
                station.real_ma = limit;
            }
        }
        Event::Plan => round(stations, site),
    }
}

fn round(stations: &mut [Station], site: u32) {
    let evses: Vec<Evse<usize>> = stations
        .iter()
        .enumerate()
        .map(|(key, s)| Evse {
            key,
            max_ma: s.max_ma,
            granted_ma: s.granted_ma,
            active: s.active,
            steerable: s.online && s.pending.is_none(),
        })
        .collect();
    for change in plan(site, &evses) {
        let station = &mut stations[change.key];
        assert!(station.online && station.pending.is_none());
        station.pending = Some(change.limit_ma);
        station.granted_ma = station.granted_ma.max(change.limit_ma);
    }
}

fn drawn(stations: &[Station]) -> u64 {
    stations.iter().map(|s| u64::from(s.real_ma)).sum()
}

/// Stations and a site limit that holds the minimum for all of them.
fn site() -> impl Strategy<Value = (Vec<Station>, u32)> {
    prop::collection::vec(MIN_CURRENT_MA..=63_000_u32, 1..8).prop_flat_map(|maxima| {
        let floor = MIN_CURRENT_MA * maxima.len() as u32;
        let stations: Vec<Station> = maxima.into_iter().map(Station::new).collect();
        (Just(stations), floor..=floor + 300_000)
    })
}

fn history() -> impl Strategy<Value = Vec<(prop::sample::Index, Event)>> {
    prop::collection::vec((any::<prop::sample::Index>(), event()), 0..200)
}

proptest! {
    #[test]
    fn stations_never_draw_more_than_the_site_limit(
        (mut stations, limit) in site(),
        events in history(),
    ) {
        for (index, event) in events {
            let index = index.index(stations.len());
            apply(&mut stations, limit, index, &event);
            prop_assert!(drawn(&stations) <= u64::from(limit), "{event:?}: {stations:?}");
        }
    }

    #[test]
    fn confirmed_planning_settles_on_a_fair_full_share(
        (mut stations, limit) in site(),
        active in prop::collection::vec(any::<bool>(), 8),
    ) {
        for (station, active) in stations.iter_mut().zip(active) {
            station.active = active;
        }
        let mut rounds = 0;
        loop {
            round(&mut stations, limit);
            if stations.iter().all(|s| s.pending.is_none()) {
                break;
            }
            stations.iter_mut().for_each(Station::confirm);
            rounds += 1;
            prop_assert!(rounds <= 3, "no fixed point: {stations:?}");
        }
        let cap = |s: &Station| s.max_ma - s.max_ma % STEP_MA;
        let running: Vec<&Station> = stations.iter().filter(|s| s.active).collect();
        let free = u64::from(limit) - drawn(&stations);
        prop_assert!(
            free < u64::from(STEP_MA) || running.iter().all(|s| s.granted_ma == cap(s))
        );
        let highest = running.iter().map(|s| s.granted_ma).max().unwrap_or(0);
        for station in running {
            prop_assert!(
                station.granted_ma == cap(station) || highest - station.granted_ma <= STEP_MA
            );
        }
    }

    #[test]
    fn a_lowered_limit_is_met_once_online_stations_confirm(
        (mut stations, limit) in site(),
        events in history(),
        cut in any::<prop::sample::Index>(),
    ) {
        for (index, event) in events {
            let index = index.index(stations.len());
            apply(&mut stations, limit, index, &event);
        }
        // Changes still in flight are answered first.
        stations.iter_mut().for_each(Station::confirm);
        let lowest: u64 = stations
            .iter()
            .map(|s| u64::from(if s.online { MIN_CURRENT_MA } else { s.granted_ma }))
            .sum();
        let lowest = u32::try_from(lowest).unwrap().min(limit);
        let lowered = lowest + cut.index((limit - lowest) as usize + 1) as u32;
        let offline: u64 = stations
            .iter()
            .filter(|s| !s.online)
            .map(|s| u64::from(s.granted_ma))
            .sum();
        let online = stations.iter().filter(|s| s.online).count() as u64;
        prop_assume!(offline + online * u64::from(MIN_CURRENT_MA) <= u64::from(lowered));

        round(&mut stations, lowered);
        stations.iter_mut().for_each(Station::confirm);
        let counted: u64 = stations.iter().map(|s| u64::from(s.granted_ma)).sum();
        prop_assert!(counted <= u64::from(lowered), "{stations:?}");
        prop_assert!(drawn(&stations) <= u64::from(lowered));
    }

    #[test]
    fn arbitrary_evses_never_panic(
        limit in any::<u32>(),
        raw in prop::collection::vec(any::<(u8, u32, u32, bool, bool)>(), 0..40),
    ) {
        let evses: Vec<Evse<u8>> = raw
            .into_iter()
            .map(|(key, max_ma, granted_ma, active, steerable)| Evse {
                key,
                max_ma,
                granted_ma,
                active,
                steerable,
            })
            .collect();
        plan(limit, &evses);
    }
}
