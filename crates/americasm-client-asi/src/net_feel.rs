//! "Net feel" telemetry: frame pacing percentiles and a one-line summary of how smoothly remote
//! players and cars are being rendered, written to the diag log every 30 s (`net_feel`).
//!
//! Pure and allocation-bounded so it can run every frame on the main script thread.

use std::time::{Duration, Instant};

use americasm_proto::InterpStats;

use crate::world_sync::WorldSyncFeelStats;

/// Frames kept for percentile estimates (~68 s at 60 FPS, ~110 s at 37 FPS).
pub const FRAME_TIME_RING: usize = 4096;

/// A frame longer than this, and longer than twice the period's median frame, is counted as a
/// hitch (ms). Relative to the median, so a steady low frame rate is not reported as all hitches.
pub const HITCH_MS: f32 = 50.0;

/// Main-thread frame times since the last report.
#[derive(Clone, Debug)]
pub struct FrameTimeStats {
    ring: Box<[f32; FRAME_TIME_RING]>,
    len: usize,
    head: usize,
    last_tick: Option<Instant>,
}

impl Default for FrameTimeStats {
    fn default() -> Self {
        Self {
            ring: Box::new([0.0; FRAME_TIME_RING]),
            len: 0,
            head: 0,
            last_tick: None,
        }
    }
}

/// Frame time percentiles in milliseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FramePercentiles {
    pub frames: usize,
    pub p50_ms: f32,
    pub p95_ms: f32,
    pub p99_ms: f32,
    pub max_ms: f32,
    pub hitches: u32,
}

impl FrameTimeStats {
    /// Records the main-thread tick at `now`. Gaps over 2 s (pause, alt-tab, loading) are not
    /// frames and are ignored.
    pub fn tick(&mut self, now: Instant) {
        if let Some(prev) = self.last_tick.replace(now) {
            let dt = now.saturating_duration_since(prev);
            if dt <= Duration::from_secs(2) {
                self.record_ms(dt.as_secs_f32() * 1000.0);
            }
        }
    }

    /// Forgets the previous tick so the next one starts a new interval (e.g. after a pause).
    pub fn break_interval(&mut self) {
        self.last_tick = None;
    }

    pub fn record_ms(&mut self, ms: f32) {
        if !ms.is_finite() || ms < 0.0 {
            return;
        }
        if self.len < FRAME_TIME_RING {
            self.ring[(self.head + self.len) % FRAME_TIME_RING] = ms;
            self.len += 1;
        } else {
            self.ring[self.head] = ms;
            self.head = (self.head + 1) % FRAME_TIME_RING;
        }
    }

    /// Percentiles over the recorded frames, then clears them (the last tick is kept).
    pub fn take_percentiles(&mut self) -> FramePercentiles {
        let mut v: Vec<f32> = (0..self.len)
            .map(|i| self.ring[(self.head + i) % FRAME_TIME_RING])
            .collect();
        self.len = 0;
        self.head = 0;
        if v.is_empty() {
            return FramePercentiles::default();
        }
        v.sort_by(f32::total_cmp);
        let at = |q: f32| v[((v.len() - 1) as f32 * q).round() as usize];
        let hitch_ms = HITCH_MS.max(2.0 * at(0.50));
        let hitches = v.len() - v.partition_point(|&ms| ms <= hitch_ms);
        FramePercentiles {
            frames: v.len(),
            p50_ms: at(0.50),
            p95_ms: at(0.95),
            p99_ms: at(0.99),
            max_ms: v[v.len() - 1],
            hitches: u32::try_from(hitches).unwrap_or(u32::MAX),
        }
    }
}

/// Inputs for one `net_feel` diag line.
#[derive(Clone, Copy, Debug, Default)]
pub struct NetFeelReport {
    pub frames: FramePercentiles,
    pub interp: InterpStats,
    pub world: WorldSyncFeelStats,
    pub render_delay_ms: f32,
    pub jitter_ms: f32,
    pub render_clock_snaps: u32,
    pub rtt_ms: u32,
    pub loss_pct: f32,
}

impl NetFeelReport {
    /// One greppable `key=value` line.
    pub fn line(&self) -> String {
        let f = &self.frames;
        let i = &self.interp;
        let w = &self.world;
        let pct = |n: u64, d: u64| {
            if d == 0 {
                0.0
            } else {
                n as f64 * 100.0 / d as f64
            }
        };
        let depth = if i.samples == 0 {
            0.0
        } else {
            i.depth_sum as f64 / i.samples as f64
        };
        let per_frame = |total: u64| total.checked_div(u64::from(w.frames)).unwrap_or(0);
        let rate = |n: u64| {
            if w.frames == 0 {
                0.0
            } else {
                n as f64 / f64::from(w.frames)
            }
        };
        let pose_writes_per_frame = rate(u64::from(w.veh_pose_writes));
        let q = &w.page_queries;
        format!(
            "frame_ms p50={:.1} p95={:.1} p99={:.1} max={:.1} hitches={} frames={} | \
             rtt={} loss={:.1}% delay={:.0}ms jitter={:.1}ms clock_snaps={} | \
             ped extrap={:.1}% max_extrap={}ms depth={:.1} snaps={} max_drift={:.2}m \
             engine_walk={:.0}% height_off={:.2}m places={} no_surface={} jumps={} | \
             veh dr={:.1}% max_corr={:.2}m warps={} resync={} body={} | \
             sync_us avg={} (veh {}: pose {:.1}/frame {}us, respawn {}us) max={} | \
             mem_checks ws={:.1}/frame vq={:.1}/frame {}us",
            f.p50_ms,
            f.p95_ms,
            f.p99_ms,
            f.max_ms,
            f.hitches,
            f.frames,
            self.rtt_ms,
            self.loss_pct,
            self.render_delay_ms,
            self.jitter_ms,
            self.render_clock_snaps,
            pct(i.extrapolated, i.samples),
            i.max_extrapolation_ms,
            depth,
            w.ped_snaps,
            w.ped_max_drift_m,
            if w.ped_net_walk_m > 0.0 {
                w.ped_engine_walk_m / w.ped_net_walk_m * 100.0
            } else {
                0.0
            },
            w.ped_max_height_off_m,
            w.ped_height_places,
            w.ped_height_no_surface,
            w.ped_jumps,
            pct(u64::from(w.veh_dead_reckoned), u64::from(w.veh_frames)),
            w.veh_max_correction_m,
            w.veh_warps,
            w.veh_resyncs,
            if w.veh_body_fed + w.veh_body_refused > 0 {
                format!(
                    "{:.0}%",
                    pct(
                        u64::from(w.veh_body_fed),
                        u64::from(w.veh_body_fed + w.veh_body_refused)
                    )
                )
            } else {
                "off".to_owned()
            },
            per_frame(w.sync_us_sum),
            per_frame(w.veh_sync_us_sum),
            pose_writes_per_frame,
            per_frame(w.veh_pose_write_us),
            per_frame(w.veh_respawn_us),
            w.sync_us_max,
            rate(q.working_set),
            rate(q.virtual_query),
            per_frame(q.virtual_query_ns / 1_000),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_and_hitches() {
        let mut s = FrameTimeStats::default();
        for i in 0..100 {
            s.record_ms(if i == 99 {
                120.0
            } else {
                16.0 + (i % 3) as f32
            });
        }
        let p = s.take_percentiles();
        assert_eq!(p.frames, 100);
        assert!((p.p50_ms - 17.0).abs() < 1.01);
        assert_eq!(p.max_ms, 120.0);
        assert_eq!(p.hitches, 1);
        assert_eq!(s.take_percentiles().frames, 0);
    }

    #[test]
    fn steady_low_frame_rate_is_not_all_hitches() {
        // 17 FPS with one 150 ms stall: only the stall is a hitch.
        let mut s = FrameTimeStats::default();
        for i in 0..500 {
            s.record_ms(if i == 250 {
                150.0
            } else {
                58.0 + (i % 5) as f32
            });
        }
        assert_eq!(s.take_percentiles().hitches, 1);
    }

    #[test]
    fn long_gaps_are_not_frames() {
        let mut s = FrameTimeStats::default();
        let t0 = Instant::now();
        s.tick(t0);
        s.tick(t0 + Duration::from_millis(16));
        s.tick(t0 + Duration::from_secs(10));
        s.tick(t0 + Duration::from_millis(10_027));
        let p = s.take_percentiles();
        assert_eq!(p.frames, 2);
        assert!(p.max_ms < 30.0);
    }

    #[test]
    fn report_line_is_greppable() {
        let r = NetFeelReport {
            rtt_ms: 42,
            ..NetFeelReport::default()
        };
        let line = r.line();
        assert!(line.contains("rtt=42"));
        assert!(line.contains("veh dr="));
        assert!(line.contains("sync_us avg="));
    }

    #[test]
    fn report_line_splits_vehicle_sync_cost() {
        let r = NetFeelReport {
            world: WorldSyncFeelStats {
                frames: 10,
                sync_us_sum: 9_000,
                veh_sync_us_sum: 8_000,
                veh_pose_writes: 25,
                veh_pose_write_us: 500,
                veh_respawn_us: 7_000,
                ped_engine_walk_m: 4.5,
                ped_net_walk_m: 10.0,
                ped_max_height_off_m: 0.5,
                ped_height_places: 2,
                ped_height_no_surface: 1,
                ped_jumps: 3,
                page_queries: crate::discovery::PageQueryCounters {
                    working_set: 120,
                    virtual_query: 5,
                    virtual_query_ns: 4_000_000,
                },
                ..WorldSyncFeelStats::default()
            },
            ..NetFeelReport::default()
        };
        let line = r.line();
        assert!(
            line.contains(
                "max_drift=0.00m engine_walk=45% height_off=0.50m places=2 no_surface=1 jumps=3 | veh"
            ),
            "{line}"
        );
        assert!(
            line.contains("sync_us avg=900 (veh 800: pose 2.5/frame 50us, respawn 700us)"),
            "{line}"
        );
        assert!(
            line.ends_with("| mem_checks ws=12.0/frame vq=0.5/frame 400us"),
            "{line}"
        );
    }
}
