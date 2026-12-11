//! Puts script world markers on the ground.
//!
//! A marker arrives at the height a script gave it, which is often a player position (about
//! 1 m above the pavement) or a guess, so its ring floated. Here the ground under a marker is
//! probed once with the engine's ground-height probe, a plane is fitted through the hits, and
//! the result is cached, so a ring lies on the pavement and follows a slope.
//!
//! The probe returns the topmost surface at `(x, y)`, which indoors or under an awning is the
//! roof. Hits far above or below the marker are therefore rejected, and so are single hits
//! that disagree with the rest (a step, a kerb, a bollard).
//!
//! Where the probe finds nothing usable (a shop entrance under an awning) or finds a bench
//! seat, the local player's feet decide: a player walking upright in or next to a ring walks
//! on its ground. Only walking counts (moving sideways at a steady height), so sitting, emotes
//! and jumps do not; and the lowest place walked wins, so walking over a bench does not lift
//! the ring.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Ground accepted at most this far above the marker's own height.
pub const ACCEPT_ABOVE_M: f32 = 1.2;
/// Ground accepted at most this far below the marker's own height.
pub const ACCEPT_BELOW_M: f32 = 2.0;
/// Steepest ground slope a ring follows (rise over run, about 27 degrees).
pub const MAX_SLOPE: f32 = 0.5;
/// Points probed around the centre.
pub const RING_SAMPLES: usize = 8;
/// Markers farther than this from the player are not probed (their ground may not be loaded).
pub const PROBE_RANGE_M: f32 = 60.0;
/// Wait before probing a marker again when no hit was accepted.
pub const RETRY_AFTER: Duration = Duration::from_secs(2);
/// Markers probed per game tick at most.
pub const PROBES_PER_TICK: u32 = 2;
/// A ped's origin stands this high above the ground it stands on.
pub const PED_ORIGIN_ABOVE_GROUND_M: f32 = 1.0;
/// Feet count for a ring when within this distance outside it.
pub const FEET_REACH_M: f32 = 1.0;
/// Feet count while walking: height held this closely from one tick to the next...
pub const FEET_STEADY_M: f32 = 0.03;
/// ...while moving sideways at least this far (and at most [`FEET_MAX_STEP_M`]).
pub const FEET_MIN_STEP_M: f32 = 0.004;
/// A bigger jump between ticks is a teleport or a respawn, not a step.
pub const FEET_MAX_STEP_M: f32 = 0.6;
/// Ground and feet agree within this.
pub const FEET_TOLERANCE_M: f32 = 0.2;

/// Where a marker's ground came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GroundSource {
    #[default]
    None,
    Probe,
    Feet,
}

impl GroundSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Probe => "probe",
            Self::Feet => "feet",
        }
    }
}

/// The ground under a marker: `z(dx, dy) = z + slope_x * dx + slope_y * dy`, relative to the
/// marker's `(x, y)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GroundPlane {
    pub z: f32,
    pub slope_x: f32,
    pub slope_y: f32,
}

impl GroundPlane {
    /// A level plane at height `z`.
    pub const fn level(z: f32) -> Self {
        Self {
            z,
            slope_x: 0.0,
            slope_y: 0.0,
        }
    }

    /// Ground height `(dx, dy)` metres from the marker's centre.
    pub fn z_at(&self, dx: f32, dy: f32) -> f32 {
        self.z + self.slope_x * dx + self.slope_y * dy
    }
}

/// Fits the ground under a marker at `pos` with radii `rx, ry` from `probe(x, y)`, the
/// engine's ground height at a point (`None` when it has none).
pub fn fit_ground(
    pos: [f32; 3],
    rx: f32,
    ry: f32,
    mut probe: impl FnMut(f32, f32) -> Option<f32>,
) -> Option<GroundPlane> {
    let mut hits: Vec<(f32, f32, f32)> = Vec::with_capacity(RING_SAMPLES + 1);
    let mut sample = |dx: f32, dy: f32| {
        if let Some(z) = probe(pos[0] + dx, pos[1] + dy)
            && z.is_finite()
            && z >= pos[2] - ACCEPT_BELOW_M
            && z <= pos[2] + ACCEPT_ABOVE_M
        {
            hits.push((dx, dy, z));
        }
    };
    sample(0.0, 0.0);
    for i in 0..RING_SAMPLES {
        let a = i as f32 * std::f32::consts::TAU / RING_SAMPLES as f32;
        sample(0.85 * rx * a.cos(), 0.85 * ry * a.sin());
    }
    if hits.is_empty() {
        return None;
    }

    // Drop hits that disagree with the middle of the rest by more than a slope allows.
    let mut zs: Vec<f32> = hits.iter().map(|h| h.2).collect();
    zs.sort_by(f32::total_cmp);
    let median = zs[zs.len() / 2];
    hits.retain(|&(dx, dy, z)| (z - median).abs() <= 0.25 + MAX_SLOPE * dx.hypot(dy));

    // Least squares `z = c + a dx + b dy`; a level plane when the hits do not span an area.
    let n = hits.len() as f64;
    let (mut sx, mut sy, mut sz, mut sxx, mut syy, mut sxy, mut sxz, mut syz) = (
        0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64,
    );
    for &(dx, dy, z) in &hits {
        let (x, y, z) = (f64::from(dx), f64::from(dy), f64::from(z));
        sx += x;
        sy += y;
        sz += z;
        sxx += x * x;
        syy += y * y;
        sxy += x * y;
        sxz += x * z;
        syz += y * z;
    }
    let mean_z = (sz / n) as f32;
    if hits.len() < 3 {
        return Some(GroundPlane::level(mean_z));
    }
    // Normal equations [[n, sx, sy], [sx, sxx, sxy], [sy, sxy, syy]] * [c, a, b] = [sz, sxz, syz].
    let det3 = |m: [[f64; 3]; 3]| {
        m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
            - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
            + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
    };
    let m = [[n, sx, sy], [sx, sxx, sxy], [sy, sxy, syy]];
    let d = det3(m);
    if d.abs() < 1e-6 {
        return Some(GroundPlane::level(mean_z));
    }
    let r = [sz, sxz, syz];
    let with_col = |col: usize| {
        let mut mm = m;
        for (row, v) in r.iter().enumerate() {
            mm[row][col] = *v;
        }
        det3(mm) / d
    };
    let (c, a, b) = (with_col(0), with_col(1), with_col(2));
    if !(c.is_finite() && a.is_finite() && b.is_finite()) {
        return Some(GroundPlane::level(mean_z));
    }
    let max = f64::from(MAX_SLOPE);
    Some(GroundPlane {
        z: c as f32,
        slope_x: a.clamp(-max, max) as f32,
        slope_y: b.clamp(-max, max) as f32,
    })
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    /// Position and radii the plane was fitted for (bit patterns).
    key: [u32; 5],
    plane: Option<GroundPlane>,
    source: GroundSource,
    next_try: Option<Instant>,
    /// Feet seen on the previous tick while near the ring.
    last_feet: Option<[f32; 3]>,
}

impl Entry {
    const fn new(key: [u32; 5]) -> Self {
        Self {
            key,
            plane: None,
            source: GroundSource::None,
            next_try: None,
            last_feet: None,
        }
    }
}

/// A marker's ground was set or changed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GroundEvent {
    pub handle: u32,
    pub pos: [f32; 3],
    pub source: GroundSource,
    pub plane: GroundPlane,
}

fn key_of(pos: [f32; 3], rx: f32, ry: f32) -> [u32; 5] {
    [
        pos[0].to_bits(),
        pos[1].to_bits(),
        pos[2].to_bits(),
        rx.to_bits(),
        ry.to_bits(),
    ]
}

/// Ground planes of the markers, probed once each (and again only while no hit was accepted).
#[derive(Debug, Default)]
pub struct GroundCache {
    entries: HashMap<u32, Entry>,
    events: Vec<GroundEvent>,
}

impl GroundCache {
    /// The ground under marker `handle`. Probes it when it is new or moved, within
    /// [`PROBE_RANGE_M`] of `player`, and `budget` allows (one unit per marker probed).
    /// `feet` is where the local player's feet are while upright on foot (`None` in a vehicle,
    /// dead or crouching).
    #[allow(clippy::too_many_arguments)]
    pub fn plane_for(
        &mut self,
        handle: u32,
        pos: [f32; 3],
        rx: f32,
        ry: f32,
        player: [f32; 3],
        feet: Option<[f32; 3]>,
        now: Instant,
        budget: &mut u32,
        probe: impl FnMut(f32, f32) -> Option<f32>,
    ) -> Option<GroundPlane> {
        let key = key_of(pos, rx, ry);
        let entry = self.entries.entry(handle).or_insert(Entry::new(key));
        if entry.key != key {
            *entry = Entry::new(key);
        }
        let mut changed = false;
        let near = (pos[0] - player[0]).hypot(pos[1] - player[1]) <= PROBE_RANGE_M;
        if entry.source == GroundSource::None
            && near
            && *budget > 0
            && !entry.next_try.is_some_and(|t| now < t)
        {
            *budget -= 1;
            entry.next_try = Some(now + RETRY_AFTER);
            if let Some(plane) = fit_ground(pos, rx, ry, probe) {
                entry.plane = Some(plane);
                entry.source = GroundSource::Probe;
                changed = true;
            }
        }
        match feet {
            Some(f)
                if ((f[0] - pos[0]) / (rx + FEET_REACH_M)).powi(2)
                    + ((f[1] - pos[1]) / (ry + FEET_REACH_M)).powi(2)
                    <= 1.0
                    && f[2] >= pos[2] - ACCEPT_BELOW_M
                    && f[2] <= pos[2] + ACCEPT_ABOVE_M =>
            {
                let walking = entry.last_feet.is_some_and(|l| {
                    let step = (f[0] - l[0]).hypot(f[1] - l[1]);
                    (l[2] - f[2]).abs() <= FEET_STEADY_M
                        && (FEET_MIN_STEP_M..=FEET_MAX_STEP_M).contains(&step)
                });
                entry.last_feet = Some(f);
                // Feet lower than the ground we have: that ground is a seat, a ledge or a guess.
                let below = entry
                    .plane
                    .is_none_or(|p| f[2] < p.z_at(f[0] - pos[0], f[1] - pos[1]) - FEET_TOLERANCE_M);
                if walking && below {
                    entry.plane = Some(GroundPlane::level(f[2]));
                    entry.source = GroundSource::Feet;
                    changed = true;
                }
            }
            _ => entry.last_feet = None,
        }
        if changed && let Some(plane) = entry.plane {
            self.events.push(GroundEvent {
                handle,
                pos,
                source: entry.source,
                plane,
            });
        }
        entry.plane
    }

    /// Grounds set or changed since the last call (for the log).
    pub fn take_events(&mut self) -> Vec<GroundEvent> {
        std::mem::take(&mut self.events)
    }

    /// Forgets markers that no longer exist.
    pub fn retain(&mut self, mut live: impl FnMut(u32) -> bool) {
        self.entries.retain(|h, _| live(*h));
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

thread_local! {
    static CACHE: std::cell::RefCell<GroundCache> = std::cell::RefCell::new(GroundCache::default());
}

/// Runs `f` with the calling thread's cache (the game's script thread uses it).
pub fn with_cache<R>(f: impl FnOnce(&mut GroundCache) -> R) -> R {
    CACHE.with(|c| f(&mut c.borrow_mut()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plane_probe(
        z0: f32,
        a: f32,
        b: f32,
        cx: f32,
        cy: f32,
    ) -> impl FnMut(f32, f32) -> Option<f32> {
        move |x, y| Some(z0 + a * (x - cx) + b * (y - cy))
    }

    #[test]
    fn level_ground_one_metre_below_the_given_height() {
        let p = fit_ground(
            [10.0, 20.0, 31.0],
            1.5,
            1.5,
            plane_probe(30.0, 0.0, 0.0, 10.0, 20.0),
        )
        .unwrap();
        assert!((p.z - 30.0).abs() < 1e-3 && p.slope_x.abs() < 1e-4 && p.slope_y.abs() < 1e-4);
    }

    #[test]
    fn slope_is_followed_and_capped() {
        let p = fit_ground(
            [0.0, 0.0, 5.0],
            1.5,
            1.5,
            plane_probe(5.0, 0.2, -0.1, 0.0, 0.0),
        )
        .unwrap();
        assert!((p.z - 5.0).abs() < 1e-3, "{p:?}");
        assert!(
            (p.slope_x - 0.2).abs() < 1e-3 && (p.slope_y + 0.1).abs() < 1e-3,
            "{p:?}"
        );
        assert!((p.z_at(1.0, 1.0) - 5.1).abs() < 1e-3);

        let steep = fit_ground(
            [0.0, 0.0, 5.0],
            1.0,
            1.0,
            plane_probe(5.0, 1.0, 0.0, 0.0, 0.0),
        );
        assert!((steep.unwrap().slope_x - MAX_SLOPE).abs() < 1e-6);
    }

    #[test]
    fn roof_and_odd_hits_are_ignored() {
        // An awning 3.5 m up over the centre, a bollard at one sample, ground everywhere else.
        let mut calls = 0;
        let p = fit_ground([0.0, 0.0, 1.0], 1.5, 1.5, |x, y| {
            calls += 1;
            if x.abs() < 0.01 && y.abs() < 0.01 {
                Some(4.5)
            } else if x > 1.2 {
                Some(1.5)
            } else {
                Some(0.0)
            }
        })
        .unwrap();
        assert_eq!(calls, 1 + RING_SAMPLES);
        assert!(p.z.abs() < 1e-3 && p.slope_x.abs() < 1e-3, "{p:?}");
    }

    #[test]
    fn no_ground_or_only_far_ground_gives_none() {
        assert_eq!(fit_ground([0.0, 0.0, 1.0], 1.0, 1.0, |_, _| None), None);
        assert_eq!(
            fit_ground([0.0, 0.0, 1.0], 1.0, 1.0, |_, _| Some(-50.0)),
            None
        );
        assert_eq!(
            fit_ground([0.0, 0.0, 1.0], 1.0, 1.0, |_, _| Some(f32::NAN)),
            None
        );
    }

    #[test]
    fn cache_probes_once_retries_misses_and_refits_moved_markers() {
        use std::cell::Cell;
        let t0 = Instant::now();
        let mut cache = GroundCache::default();
        let calls = Cell::new(0u32);
        let ground = |_: f32, _: f32| {
            calls.set(calls.get() + 1);
            Some(0.0)
        };
        let player = [0.0, 0.0, 1.0];
        let mut budget = PROBES_PER_TICK;
        let p = cache.plane_for(
            1,
            [1.0, 1.0, 1.0],
            1.0,
            1.0,
            player,
            None,
            t0,
            &mut budget,
            ground,
        );
        assert_eq!(p, Some(GroundPlane::level(0.0)));
        assert_eq!(budget, PROBES_PER_TICK - 1);
        let probes = calls.get();
        let again = cache.plane_for(
            1,
            [1.0, 1.0, 1.0],
            1.0,
            1.0,
            player,
            None,
            t0,
            &mut budget,
            ground,
        );
        assert_eq!(again, p);
        assert_eq!(calls.get(), probes, "a fitted marker is not probed again");

        // Out of range: not probed. No budget: not probed.
        let far = cache.plane_for(
            2,
            [500.0, 0.0, 1.0],
            1.0,
            1.0,
            player,
            None,
            t0,
            &mut budget,
            ground,
        );
        assert_eq!((far, calls.get()), (None, probes));
        let mut none_left = 0;
        let _ = cache.plane_for(
            3,
            [2.0, 0.0, 1.0],
            1.0,
            1.0,
            player,
            None,
            t0,
            &mut none_left,
            ground,
        );
        assert_eq!(calls.get(), probes, "probed without budget");

        // No ground yet: tried again only after RETRY_AFTER.
        let misses = Cell::new(0u32);
        let nothing = |_: f32, _: f32| {
            misses.set(misses.get() + 1);
            None
        };
        let mut b = 10;
        let pos = [3.0, 0.0, 1.0];
        assert_eq!(
            cache.plane_for(4, pos, 1.0, 1.0, player, None, t0, &mut b, nothing),
            None
        );
        let first = misses.get();
        let _ = cache.plane_for(4, pos, 1.0, 1.0, player, None, t0, &mut b, nothing);
        assert_eq!(misses.get(), first);
        let later = t0 + RETRY_AFTER + Duration::from_millis(1);
        let _ = cache.plane_for(4, pos, 1.0, 1.0, player, None, later, &mut b, nothing);
        assert_eq!(misses.get(), first * 2);

        // A moved marker is fitted again.
        let moved = cache.plane_for(
            1,
            [1.0, 1.0, 3.0],
            1.0,
            1.0,
            player,
            None,
            t0,
            &mut b,
            |_, _| Some(2.5),
        );
        let moved = moved.unwrap();
        assert!(
            (moved.z - 2.5).abs() < 1e-4 && moved.slope_x.abs() < 1e-4,
            "{moved:?}"
        );

        cache.retain(|h| h == 1);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn feet_put_a_ring_under_an_awning_on_the_pavement_and_beat_a_bench() {
        let t0 = Instant::now();
        let mut cache = GroundCache::default();
        let mut b = 10;
        // Script height 1.8 m above the pavement; the probe only finds the awning at 4 m.
        let pos = [10.0, 10.0, 1.8];
        let awning = |_: f32, _: f32| Some(4.0);
        let mut at = |cache: &mut GroundCache, feet: Option<[f32; 3]>| {
            cache.plane_for(1, pos, 1.5, 1.5, pos, feet, t0, &mut b, awning)
        };
        assert_eq!(at(&mut cache, None), None, "roof hits rejected");

        // Standing still, sitting or landing from a jump does not count.
        assert_eq!(at(&mut cache, Some([11.2, 10.4, 0.3])), None);
        assert_eq!(at(&mut cache, Some([11.2, 10.4, 0.3])), None, "not walking");
        assert_eq!(
            at(&mut cache, Some([11.22, 10.4, 0.0])),
            None,
            "dropping, not walking"
        );
        assert_eq!(at(&mut cache, Some([10.0, 11.9, 0.0])), None, "teleported");

        // Walking beside the ring: two steps at one height.
        let p = at(&mut cache, Some([10.02, 11.9, 0.0])).unwrap();
        assert!(p.z.abs() < 1e-6, "{p:?}");
        let ev = cache.take_events();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].source, GroundSource::Feet);
        assert_eq!(ev[0].source.as_str(), "feet");

        // Walking over the bench (0.45 m up) does not lift it; walking away keeps it.
        for i in 0..4 {
            let on_bench = at(&mut cache, Some([10.0 + 0.02 * i as f32, 10.0, 0.45]));
            assert_eq!(on_bench, Some(p));
        }
        assert_eq!(at(&mut cache, Some([40.0, 40.0, 0.0])), Some(p));
        assert_eq!(at(&mut cache, None), Some(p));
        assert!(cache.take_events().is_empty());

        // A probe that found a bench seat (0.45 m) is corrected by walking on the pavement.
        let seat = |_: f32, _: f32| Some(0.45);
        let pos2 = [50.0, 50.0, 1.0];
        let probed = cache
            .plane_for(2, pos2, 1.5, 1.5, pos2, None, t0, &mut b, seat)
            .unwrap();
        assert!((probed.z - 0.45).abs() < 1e-4);
        let _ = cache.plane_for(
            2,
            pos2,
            1.5,
            1.5,
            pos2,
            Some([50.5, 50.0, 0.0]),
            t0,
            &mut b,
            seat,
        );
        let fixed = cache
            .plane_for(
                2,
                pos2,
                1.5,
                1.5,
                pos2,
                Some([50.52, 50.0, 0.0]),
                t0,
                &mut b,
                seat,
            )
            .unwrap();
        assert!(fixed.z.abs() < 1e-6, "{fixed:?}");

        // Feet that agree with the probe change nothing.
        let pos3 = [80.0, 80.0, 1.0];
        let ground = |_: f32, _: f32| Some(0.0);
        let good = cache.plane_for(3, pos3, 1.5, 1.5, pos3, None, t0, &mut b, ground);
        let _ = cache.plane_for(
            3,
            pos3,
            1.5,
            1.5,
            pos3,
            Some([80.0, 80.0, 0.05]),
            t0,
            &mut b,
            ground,
        );
        let kept = cache.plane_for(
            3,
            pos3,
            1.5,
            1.5,
            pos3,
            Some([80.02, 80.0, 0.05]),
            t0,
            &mut b,
            ground,
        );
        assert_eq!(kept, good);
    }
}
