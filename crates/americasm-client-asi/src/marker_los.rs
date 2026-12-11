//! World markers behind walls. The overlay draws markers over the finished picture, so a ring
//! behind a house showed through it. Each marker near the camera is checked with the engine's own
//! line probe (map ground and buildings only, so the player's own ped never blocks it) from the
//! camera to the marker's base and top; a marker whose base and top are both hidden fades out
//! over [`FADE`], and fades back in when the line clears.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How long one probe result is used before the marker is checked again.
pub const RECHECK_AFTER: Duration = Duration::from_millis(150);
/// How long a marker takes to fade out or back in.
pub const FADE: Duration = Duration::from_millis(100);
/// Most line probes one game tick runs.
pub const PROBES_PER_TICK: u32 = 2;
/// The base point is lifted off the ground so the ground itself does not hide it.
pub const BASE_LIFT_M: f32 = 0.3;
/// Markers this close to the camera are never hidden (the camera may sit inside a wall).
pub const NEVER_HIDE_WITHIN_M: f32 = 3.0;

#[derive(Clone, Copy, Debug)]
struct MarkerLos {
    hidden: bool,
    visible: f32,
    checked_at: Option<Instant>,
    updated_at: Instant,
}

/// Per-marker probe results and fade state.
#[derive(Default)]
pub struct LosCache {
    markers: HashMap<u32, MarkerLos>,
    /// Probes run since the last [`LosCache::take_probe_count`].
    probes: u64,
    last_log: Option<Instant>,
}

impl LosCache {
    /// Forgets markers that no longer exist.
    pub fn retain(&mut self, mut keep: impl FnMut(u32) -> bool) {
        self.markers.retain(|&h, _| keep(h));
    }

    /// How visible marker `handle` is now (0 hidden .. 1 shown). `blocked(from, to)` is the
    /// engine's line probe (`None` when it cannot run). Markers beyond `max_dist` of the camera
    /// are not probed.
    #[allow(clippy::too_many_arguments)]
    pub fn visibility(
        &mut self,
        handle: u32,
        base: [f32; 3],
        top: [f32; 3],
        cam: [f32; 3],
        max_dist: f32,
        now: Instant,
        budget: &mut u32,
        mut blocked: impl FnMut([f32; 3], [f32; 3]) -> Option<bool>,
    ) -> f32 {
        let st = self.markers.entry(handle).or_insert(MarkerLos {
            hidden: false,
            visible: 1.0,
            checked_at: None,
            updated_at: now,
        });
        let dist = dist(cam, base).min(dist(cam, top));
        let due = st
            .checked_at
            .is_none_or(|at| now.saturating_duration_since(at) >= RECHECK_AFTER);
        if dist <= NEVER_HIDE_WITHIN_M || dist > max_dist {
            st.hidden = false;
            st.checked_at = Some(now);
        } else if due && *budget > 0 {
            *budget -= 1;
            self.probes += 1;
            match blocked(cam, base) {
                Some(true) if *budget > 0 => {
                    *budget -= 1;
                    self.probes += 1;
                    st.hidden = blocked(cam, top).unwrap_or(false);
                    st.checked_at = Some(now);
                }
                // Base hidden but no probe left for the top: check both next tick.
                Some(true) => {}
                Some(false) | None => {
                    st.hidden = false;
                    st.checked_at = Some(now);
                }
            }
        }
        let dt = now.saturating_duration_since(st.updated_at).as_secs_f32();
        st.updated_at = now;
        let step = dt / FADE.as_secs_f32();
        let target = if st.hidden { 0.0 } else { 1.0 };
        st.visible = if st.visible < target {
            (st.visible + step).min(target)
        } else {
            (st.visible - step).max(target)
        };
        st.visible
    }

    /// Probes run since the last call.
    pub fn take_probe_count(&mut self) -> u64 {
        std::mem::take(&mut self.probes)
    }

    /// Markers hidden behind something now.
    pub fn hidden_count(&self) -> usize {
        self.markers.values().filter(|m| m.hidden).count()
    }

    /// `true` once every `every` (for a periodic log line).
    pub fn log_due(&mut self, now: Instant, every: Duration) -> bool {
        let due = self
            .last_log
            .is_none_or(|at| now.saturating_duration_since(at) >= every);
        if due {
            self.last_log = Some(now);
        }
        due
    }
}

fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

/// One cache for the process: the game's script tick can run on more than one OS thread, and a
/// per-thread cache split the probe budget and the log timer between them.
static CACHE: std::sync::Mutex<Option<LosCache>> = std::sync::Mutex::new(None);

/// Runs `f` with the marker line-of-sight cache.
pub fn with_cache<R>(f: impl FnOnce(&mut LosCache) -> R) -> R {
    let mut guard = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    f(guard.get_or_insert_with(LosCache::default))
}

/// The engine's line probe state block (0x870 bytes, 32-byte aligned), as its own checks use it.
#[repr(C, align(32))]
struct ProbeBlock([u8; 0x870]);

const PROBE_STORE_COUNT_OFF: usize = 0x610;
const PROBE_STORE_CAP_OFF: usize = 0x620;
const PROBE_STORE_USED_OFF: usize = 0x624;
const PROBE_STORE_PTR_OFF: usize = 0x628;
const PROBE_STORE_INLINE_OFF: usize = 0x630;
const PROBE_STORE_FLAGS_OFF: usize = 0x660;
const PROBE_TAIL_OFF: usize = 0x868;
const PROBE_START_OFF: usize = 0x4D0;
const PROBE_END_OFF: usize = 0x4E0;
const PROBE_INCLUDE_OFF: usize = 0x470;
/// What the probe hits: map ground and buildings (not peds, props or cars).
const PROBE_INCLUDE_MAP: u64 = 4;
const PROBE_STORE_CAP: u32 = 6;
const PROBE_STORE_FLAGS: u64 = 128;

/// The engine's line probe entry points (RVAs from the signature scan).
#[derive(Clone, Copy, Debug)]
pub struct LineProbe {
    pub init_line: usize,
    pub run: usize,
    pub release: usize,
}

impl LineProbe {
    /// The probe when all three signatures resolved.
    pub fn from_rvas(
        init: Option<usize>,
        run: Option<usize>,
        release: Option<usize>,
    ) -> Option<Self> {
        Some(Self {
            init_line: init?,
            run: run?,
            release: release?,
        })
    }

    /// Whether map ground or a building lies on the line `from`..`to`.
    ///
    /// # Safety
    /// Game script thread; `base` is the running image the RVAs were resolved in.
    pub unsafe fn blocked(&self, base: usize, from: [f32; 3], to: [f32; 3]) -> bool {
        if !from.iter().chain(&to).all(|v| v.is_finite()) {
            return false;
        }
        type InitFn = unsafe extern "C" fn(*mut u8);
        type RunFn = unsafe extern "C" fn(*mut u8, usize) -> u64;
        type ReleaseFn = unsafe extern "C" fn(*mut u8);
        let init: InitFn = unsafe { std::mem::transmute(base + self.init_line) };
        let run: RunFn = unsafe { std::mem::transmute(base + self.run) };
        let release: ReleaseFn = unsafe { std::mem::transmute(base + self.release) };
        let mut block = ProbeBlock([0; 0x870]);
        let d = block.0.as_mut_ptr();
        // SAFETY: every offset is inside the 0x870-byte block; unaligned writes are used for
        // fields the engine reads as plain integers and floats.
        unsafe {
            let w32 = |off: usize, v: u32| d.add(off).cast::<u32>().write_unaligned(v);
            let w64 = |off: usize, v: u64| d.add(off).cast::<u64>().write_unaligned(v);
            let wvec = |off: usize, p: [f32; 3]| {
                d.add(off)
                    .cast::<[f32; 4]>()
                    .write_unaligned([p[0], p[1], p[2], 0.0]);
            };
            w32(PROBE_STORE_COUNT_OFF, 0);
            w32(PROBE_STORE_CAP_OFF, PROBE_STORE_CAP);
            w64(PROBE_STORE_PTR_OFF, d.add(PROBE_STORE_INLINE_OFF) as u64);
            w64(PROBE_STORE_FLAGS_OFF, PROBE_STORE_FLAGS);
            w32(PROBE_TAIL_OFF, 0);
            init(d);
            wvec(PROBE_START_OFF, from);
            wvec(PROBE_END_OFF, to);
            w64(PROBE_INCLUDE_OFF, PROBE_INCLUDE_MAP);
            let hit = run(d, 0) & 0xFF;
            w64(PROBE_STORE_FLAGS_OFF, PROBE_STORE_FLAGS);
            w32(PROBE_STORE_USED_OFF, 0);
            w32(PROBE_STORE_CAP_OFF, PROBE_STORE_CAP);
            w64(PROBE_STORE_PTR_OFF, 0);
            release(d);
            hit != 0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAM: [f32; 3] = [0.0, 0.0, 2.0];
    const BASE: [f32; 3] = [20.0, 0.0, 0.3];
    const TOP: [f32; 3] = [20.0, 0.0, 2.3];

    #[test]
    fn a_marker_behind_a_wall_fades_out_and_back_in() {
        let mut c = LosCache::default();
        let t0 = Instant::now();
        let mut b = PROBES_PER_TICK;
        // First look: both points hidden, fading starts from fully shown.
        let v = c.visibility(1, BASE, TOP, CAM, 100.0, t0, &mut b, |_, _| Some(true));
        assert!((v - 1.0).abs() < 1e-6);
        assert_eq!(b, 0);
        let mut b = PROBES_PER_TICK;
        let v = c.visibility(
            1,
            BASE,
            TOP,
            CAM,
            100.0,
            t0 + Duration::from_millis(50),
            &mut b,
            |_, _| panic!("cached result is used for 150 ms"),
        );
        assert!((v - 0.5).abs() < 1e-3, "half faded after 50 ms: {v}");
        let v = c.visibility(
            1,
            BASE,
            TOP,
            CAM,
            100.0,
            t0 + Duration::from_millis(120),
            &mut b,
            |_, _| panic!("still cached"),
        );
        assert_eq!(v, 0.0);
        // The line clears: it fades back in.
        let mut b = PROBES_PER_TICK;
        let t = t0 + Duration::from_millis(200);
        let v = c.visibility(1, BASE, TOP, CAM, 100.0, t, &mut b, |_, _| Some(false));
        assert!(v > 0.0);
        let v = c.visibility(
            1,
            BASE,
            TOP,
            CAM,
            100.0,
            t + Duration::from_millis(100),
            &mut b,
            |_, _| Some(false),
        );
        assert_eq!(v, 1.0);
    }

    #[test]
    fn a_visible_top_keeps_the_marker_shown() {
        let mut c = LosCache::default();
        let t0 = Instant::now();
        let mut b = PROBES_PER_TICK;
        c.visibility(1, BASE, TOP, CAM, 100.0, t0, &mut b, |_, to| {
            Some(to == BASE)
        });
        let v = c.visibility(
            1,
            BASE,
            TOP,
            CAM,
            100.0,
            t0 + Duration::from_millis(100),
            &mut b,
            |_, _| None,
        );
        assert_eq!(v, 1.0);
    }

    #[test]
    fn near_far_and_unprobed_markers_stay_shown() {
        let mut c = LosCache::default();
        let t0 = Instant::now();
        let mut b = PROBES_PER_TICK;
        let near = [1.0, 0.0, 2.0];
        c.visibility(1, near, near, CAM, 100.0, t0, &mut b, |_, _| {
            panic!("near: no probe")
        });
        c.visibility(2, BASE, TOP, CAM, 10.0, t0, &mut b, |_, _| {
            panic!("far: no probe")
        });
        assert_eq!(b, PROBES_PER_TICK);
        // Without a working probe the marker is shown.
        c.visibility(3, BASE, TOP, CAM, 100.0, t0, &mut b, |_, _| None);
        let v = c.visibility(
            3,
            BASE,
            TOP,
            CAM,
            100.0,
            t0 + Duration::from_millis(500),
            &mut b,
            |_, _| None,
        );
        assert_eq!(v, 1.0);
    }

    #[test]
    fn the_budget_caps_probes_per_tick() {
        let mut c = LosCache::default();
        let t0 = Instant::now();
        let mut b = PROBES_PER_TICK;
        let mut runs = 0;
        for h in 0..5 {
            c.visibility(h, BASE, TOP, CAM, 100.0, t0, &mut b, |_, _| {
                runs += 1;
                Some(false)
            });
        }
        assert_eq!(runs, PROBES_PER_TICK);
        assert_eq!(c.take_probe_count(), u64::from(PROBES_PER_TICK));
    }
}
