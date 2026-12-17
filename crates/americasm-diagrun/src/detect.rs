//! Online desync detectors. They run on the same data [`crate::sync::body`] and
//! [`crate::sync::vehicle`] already record, so no extra engine reads are needed.
//!
//! Each detector tracks one episode per entity: `incident.<name>` with `phase:"start"` when a
//! condition has held for its hold time, and `phase:"end"` with `duration_ms` and the worst value
//! when it clears. The offline analyser adds the ±5 s context window from the other streams.
//!
//! Thresholds (Codex's spec, 2026-12-17):
//! - `ped_position_error`: remote ped body > 0.5 m from target for 300 ms
//! - `heading_error`: > 35° for 300 ms
//! - `frozen`: network speed > 1 m/s while body speed < 0.15 m/s for 500 ms
//! - `backstep`: body velocity points against target velocity (both > 1 m/s) for 200 ms
//! - `vehicle_position_error`: > 1.5 m for 300 ms
//! - `correction_storm`: 3 hard corrections within 2 s (instant, 2 s cooldown)

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crate::sync::{Body, Ent, VehBody, angle_diff_rad, streams};

#[derive(Clone, Copy)]
struct Spec {
    name: &'static str,
    threshold: f32,
    hold_ms: u64,
}

const PED_POS: Spec = Spec {
    name: "ped_position_error",
    threshold: 0.5,
    hold_ms: 300,
};
const HEADING: Spec = Spec {
    name: "heading_error",
    threshold: 35.0,
    hold_ms: 300,
};
const FROZEN: Spec = Spec {
    name: "frozen",
    threshold: 1.0,
    hold_ms: 500,
};
const BACKSTEP: Spec = Spec {
    name: "backstep",
    threshold: 1.0,
    hold_ms: 200,
};
const VEH_POS: Spec = Spec {
    name: "vehicle_position_error",
    threshold: 1.5,
    hold_ms: 300,
};
const STORM_COUNT: usize = 3;
const STORM_WINDOW_MS: u64 = 2000;

#[derive(Default)]
struct Episode {
    since: Option<Instant>,
    open: bool,
    worst: f32,
}

#[derive(Default)]
struct EntState {
    entity: Ent,
    episodes: HashMap<&'static str, Episode>,
    hard_corrections: Vec<Instant>,
    storm_until: Option<Instant>,
    last_seen: Option<Instant>,
}

static STARTED: AtomicU64 = AtomicU64::new(0);

/// Incidents started in this run (for the HUD).
pub fn started() -> u64 {
    STARTED.load(Ordering::Relaxed)
}

static STATES: Mutex<Option<HashMap<String, EntState>>> = Mutex::new(None);

fn with_state<R>(e: &Ent, now: Instant, f: impl FnOnce(&mut EntState) -> R) -> R {
    let mut g = STATES.lock().unwrap_or_else(|p| p.into_inner());
    let map = g.get_or_insert_with(HashMap::new);
    if map.len() > 4096 {
        // Entities that stopped reporting for a minute are gone.
        map.retain(|_, s| {
            s.last_seen
                .is_some_and(|t| now.duration_since(t).as_secs() < 60)
        });
    }
    let s = map.entry(e.key()).or_default();
    // A network ID can outlive its body or a visit to this scope. Preserve
    // known IDs across partial samples, but never carry timers across reuse.
    let changed =
        |old: Option<u32>, new: Option<u32>| matches!((old, new), (Some(a), Some(b)) if a != b);
    if changed(s.entity.instance, e.instance) || changed(s.entity.generation, e.generation) {
        close_episodes(s, now, "entity_replaced");
        *s = EntState::default();
    }
    s.entity = Ent {
        instance: e.instance.or(s.entity.instance),
        generation: e.generation.or(s.entity.generation),
        ..*e
    };
    s.last_seen = Some(now);
    f(s)
}

/// Feeds one condition sample. `value` is the measured quantity, `bad` whether it is over the
/// threshold this tick.
fn step(s: &mut EntState, e: &Ent, spec: Spec, now: Instant, bad: bool, value: f32) {
    let ep = s.episodes.entry(spec.name).or_default();
    if bad {
        let since = *ep.since.get_or_insert(now);
        ep.worst = ep.worst.max(value);
        let held = now.duration_since(since).as_millis() as u64;
        if !ep.open && held >= spec.hold_ms {
            ep.open = true;
            STARTED.fetch_add(1, Ordering::Relaxed);
            crate::sync::incident(spec.name, Some(e), |r| {
                r.str("phase", "start")
                    .num("value", f64::from(value))
                    .num("threshold", f64::from(spec.threshold))
                    .uint("held_ms", held);
            });
        }
    } else if let Some(since) = ep.since.take() {
        if ep.open {
            let worst = ep.worst;
            crate::emit(streams::INCIDENTS, spec.name, |r| {
                e.put(r);
                r.str("phase", "end")
                    .uint("duration_ms", now.duration_since(since).as_millis() as u64)
                    .num("worst", f64::from(worst));
            });
        }
        ep.open = false;
        ep.worst = 0.0;
    }
}

fn len3(v: [f32; 3]) -> f32 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

/// Runs the ped detectors on one `sync.remote.body` sample.
pub fn ped(e: &Ent, b: &Body<'_>) {
    ped_at(e, b, Instant::now());
}

pub(crate) fn ped_at(e: &Ent, b: &Body<'_>, now: Instant) {
    with_state(e, now, |s| {
        if let Some(p) = b.body_after {
            let d = [
                p[0] - b.target.pos[0],
                p[1] - b.target.pos[1],
                p[2] - b.target.pos[2],
            ];
            let err = len3(d);
            step(s, e, PED_POS, now, err > PED_POS.threshold, err);
        }
        if let (Some(t), Some(y)) = (b.target.yaw_rad, b.body_yaw_rad) {
            let deg = angle_diff_rad(t, y).to_degrees().abs();
            step(s, e, HEADING, now, deg > HEADING.threshold, deg);
        }
        if let (Some(tv), Some(bv)) = (b.target.vel, b.body_vel) {
            let net = len3([tv[0], tv[1], 0.0]);
            let eng = len3([bv[0], bv[1], 0.0]);
            step(s, e, FROZEN, now, net > FROZEN.threshold && eng < 0.15, net);
            let dot = tv[0] * bv[0] + tv[1] * bv[1];
            let back = net > BACKSTEP.threshold && eng > BACKSTEP.threshold && dot < 0.0;
            step(s, e, BACKSTEP, now, back, eng);
        }
        if let Some(c) = b.correction
            && c.hard
        {
            s.hard_corrections.push(now);
            s.hard_corrections
                .retain(|t| now.duration_since(*t).as_millis() as u64 <= STORM_WINDOW_MS);
            let cooling = s.storm_until.is_some_and(|u| now < u);
            if s.hard_corrections.len() >= STORM_COUNT && !cooling {
                let n = s.hard_corrections.len();
                s.storm_until = Some(now + std::time::Duration::from_millis(STORM_WINDOW_MS));
                crate::sync::incident("correction_storm", Some(e), |r| {
                    r.str("phase", "start")
                        .uint("hard_corrections", n as u64)
                        .uint("window_ms", STORM_WINDOW_MS)
                        .str("last_reason", c.reason);
                });
            }
        }
    });
}

/// Runs the vehicle detectors on one `vehicle.body` sample.
pub fn vehicle(e: &Ent, v: &VehBody) {
    vehicle_at(e, v, Instant::now());
}

pub(crate) fn vehicle_at(e: &Ent, v: &VehBody, now: Instant) {
    with_state(e, now, |s| {
        // A replacement may be known before both poses are readable.
        let (Some(t), Some(b)) = (v.target, v.body) else {
            return;
        };
        let err = len3([
            b.pos[0] - t.pos[0],
            b.pos[1] - t.pos[1],
            b.pos[2] - t.pos[2],
        ]);
        step(s, e, VEH_POS, now, err > VEH_POS.threshold, err);
    });
}

fn close_episodes(s: &mut EntState, now: Instant, reason: &str) {
    for (&name, ep) in &mut s.episodes {
        if ep.open {
            let since = ep.since.unwrap_or(now);
            crate::emit(streams::INCIDENTS, name, |r| {
                s.entity.put(r);
                r.str("phase", "end")
                    .str("reason", reason)
                    .uint("duration_ms", now.duration_since(since).as_millis() as u64)
                    .num("worst", f64::from(ep.worst));
            });
            ep.open = false;
        }
    }
}

/// A destroyed body may never be sampled again. End its incidents now.
pub(crate) fn retire_instance(instance: u32) {
    let now = Instant::now();
    let mut g = STATES.lock().unwrap_or_else(|p| p.into_inner());
    let Some(map) = g.as_mut() else { return };
    map.retain(|_, s| {
        if s.entity.instance != Some(instance) {
            return true;
        }
        close_episodes(s, now, "instance_retired");
        false
    });
}

/// Closes all open episodes (end of run), so every `start` has an `end`.
pub fn flush() {
    let now = Instant::now();
    let mut g = STATES.lock().unwrap_or_else(|p| p.into_inner());
    let Some(map) = g.as_mut() else { return };
    for s in map.values_mut() {
        close_episodes(s, now, "run_finished");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::Pose;
    use std::time::Duration;

    #[test]
    fn episode_needs_hold_time() {
        let e = Ent::player(77);
        let mut s = EntState::default();
        let t0 = Instant::now();
        step(&mut s, &e, PED_POS, t0, true, 0.8);
        assert!(!s.episodes[PED_POS.name].open);
        step(
            &mut s,
            &e,
            PED_POS,
            t0 + Duration::from_millis(350),
            true,
            0.9,
        );
        assert!(s.episodes[PED_POS.name].open);
        step(
            &mut s,
            &e,
            PED_POS,
            t0 + Duration::from_millis(400),
            false,
            0.1,
        );
        assert!(!s.episodes[PED_POS.name].open);
        assert!(s.episodes[PED_POS.name].since.is_none());
    }

    #[test]
    fn short_blip_is_not_an_incident() {
        let e = Ent::player(78);
        let mut s = EntState::default();
        let t0 = Instant::now();
        step(&mut s, &e, HEADING, t0, true, 50.0);
        step(
            &mut s,
            &e,
            HEADING,
            t0 + Duration::from_millis(100),
            false,
            2.0,
        );
        step(
            &mut s,
            &e,
            HEADING,
            t0 + Duration::from_millis(200),
            true,
            50.0,
        );
        assert!(!s.episodes[HEADING.name].open);
    }

    #[test]
    fn replacement_ped_starts_a_new_correction_window() {
        let old = Ent {
            instance: Some(801),
            ..Ent::player(80)
        };
        let next = Ent {
            instance: Some(802),
            ..old
        };
        let snap = Body {
            correction: Some(crate::sync::Correction {
                vector: [17.0, 0.0, 0.0],
                reason: "teleport",
                hard: true,
            }),
            ..Body::default()
        };
        let now = Instant::now();
        let storm = || {
            let g = STATES.lock().unwrap();
            g.as_ref().unwrap()[&next.key()].storm_until.is_some()
        };
        ped_at(&old, &snap, now);
        ped_at(&old, &snap, now + Duration::from_millis(100));
        ped_at(&next, &snap, now + Duration::from_millis(200));
        assert!(!storm(), "corrections from the previous body counted");
        ped_at(&next, &snap, now + Duration::from_millis(300));
        ped_at(&next, &snap, now + Duration::from_millis(400));
        assert!(storm(), "three corrections on the same body must count");
    }

    #[test]
    fn vehicle_generation_must_hold_its_own_position_error() {
        let old = Ent {
            instance: Some(811),
            generation: Some(1),
            ..Ent::vehicle(81)
        };
        let next = Ent {
            generation: Some(2),
            ..old
        };
        let drift = VehBody {
            target: Some(Pose::at([0.0; 3])),
            body: Some(Pose::at([2.0, 0.0, 0.0])),
            ..VehBody::default()
        };
        let now = Instant::now();
        let open = || {
            let g = STATES.lock().unwrap();
            g.as_ref().unwrap()[&next.key()].episodes[VEH_POS.name].open
        };
        vehicle_at(&old, &drift, now);
        vehicle_at(&next, &drift, now + Duration::from_millis(350));
        assert!(!open(), "the previous visit started this timer");
        vehicle_at(&next, &drift, now + Duration::from_millis(650));
        assert!(open());
    }

    #[test]
    fn retirement_tracks_replacements_even_before_the_first_vehicle_pose() {
        let old = Ent {
            instance: Some(821),
            ..Ent::vehicle(82)
        };
        let next = Ent {
            instance: Some(822),
            ..old
        };
        let other = Ent {
            instance: Some(831),
            ..Ent::vehicle(83)
        };
        let now = Instant::now();
        let drift = VehBody {
            target: Some(Pose::at([0.0; 3])),
            body: Some(Pose::at([2.0, 0.0, 0.0])),
            ..VehBody::default()
        };
        vehicle_at(&old, &drift, now);
        vehicle_at(&other, &drift, now);
        vehicle_at(&next, &VehBody::default(), now);
        retire_instance(822);
        retire_instance(822);
        let g = STATES.lock().unwrap();
        let states = g.as_ref().unwrap();
        assert!(!states.contains_key(&next.key()), "the old timer survived");
        assert_eq!(states[&other.key()].episodes[VEH_POS.name].since, Some(now));
    }

    #[test]
    fn ped_feed_runs_without_recording() {
        let e = Ent::player(79);
        let b = Body {
            target: Pose {
                pos: [0.0; 3],
                yaw_rad: Some(0.0),
                vel: Some([3.0, 0.0, 0.0]),
                ..Pose::default()
            },
            body_after: Some([1.0, 0.0, 0.0]),
            body_yaw_rad: Some(1.0),
            body_vel: Some([0.0, 0.0, 0.0]),
            ..Body::default()
        };
        let t0 = Instant::now();
        ped_at(&e, &b, t0);
        ped_at(&e, &b, t0 + Duration::from_millis(600));
        let g = STATES.lock().unwrap();
        let s = &g.as_ref().unwrap()[&e.key()];
        assert!(s.episodes[PED_POS.name].open);
        assert!(s.episodes[HEADING.name].open);
        assert!(s.episodes[FROZEN.name].open);
    }
}
