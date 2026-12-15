//! T-024 (Sync #11): Per-player adaptive smoothing delay tests and mixed-ping BEFORE vs AFTER
//! replay benchmarks.
//!
//! Run with `--nocapture` to print the full mixed-ping (20 ms + 180 ms peers) and equal-ping
//! comparison tables:
//! `cargo test --locked -p americasm-client-asi --test per_player_render_delay_tests -- --nocapture`

use std::collections::BTreeMap;

use americasm::world_sync::{
    PEER_DELAY_FALL_RATE, PEER_DELAY_MARGIN_MS, PEER_DELAY_MAX_MS, PEER_DELAY_MIN_MS,
    PEER_DELAY_RISE_RATE, PEER_LOCAL_HITCH_IGNORE_MS, PeerRenderClock, PerPlayerRenderClocks,
    StandaloneWorldSync, VehicleInterpBuffer, plan_local_shot,
    sample_shot_targets_with_peer_clocks, shot_view_time_for_target_ms,
};
use americasm_proto::{
    NetEntityId, PlayerId, PlayerState, RemotePlayer, RenderClock, VehicleState,
    client::{VehicleMotion, VehicleStamp},
    player_flags,
};

// ---------------------------------------------------------------------------------------------
// Deterministic PRNG & network pipe (matching netfeel_sim.rs)
// ---------------------------------------------------------------------------------------------

struct Rng(u64);
impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

#[derive(Clone, Copy, Debug)]
struct PeerLink {
    name: &'static str,
    one_way_ms: f64,
    jitter_ms: f64,
    loss: f64,
}

const PEER_20MS: PeerLink = PeerLink {
    name: "peer_20ms",
    one_way_ms: 10.0,
    jitter_ms: 4.0,
    loss: 0.0,
};

const PEER_180MS: PeerLink = PeerLink {
    name: "peer_180ms",
    one_way_ms: 90.0,
    jitter_ms: 60.0,
    loss: 0.03,
};

const LAN_LINK: PeerLink = PeerLink {
    name: "LAN",
    one_way_ms: 1.0,
    jitter_ms: 1.0,
    loss: 0.0,
};

const WAN_LINK: PeerLink = PeerLink {
    name: "WAN 60ms",
    one_way_ms: 30.0,
    jitter_ms: 8.0,
    loss: 0.005,
};

const ROUGH_LINK: PeerLink = PeerLink {
    name: "WAN rough",
    one_way_ms: 60.0,
    jitter_ms: 35.0,
    loss: 0.03,
};

struct Pipe<T> {
    q: Vec<(f64, T)>,
}

impl<T> Pipe<T> {
    fn new() -> Self {
        Self { q: Vec::new() }
    }
    fn send(&mut self, rng: &mut Rng, link: PeerLink, now: f64, item: T) {
        if rng.unit() < link.loss {
            return;
        }
        let arrive = now + link.one_way_ms + rng.unit() * link.jitter_ms;
        self.q.push((arrive, item));
    }
    fn recv_until(&mut self, now: f64) -> Vec<(f64, T)> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.q.len() {
            if self.q[i].0 <= now {
                out.push(self.q.swap_remove(i));
            } else {
                i += 1;
            }
        }
        out.sort_by(|a, b| a.0.total_cmp(&b.0));
        out
    }
}

fn dist3(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

// ---------------------------------------------------------------------------------------------
// 1. Algorithm unit tests: target = p90(lateness) + interval + 10 ms, clamps, slew, hitch ignore
// ---------------------------------------------------------------------------------------------

#[test]
fn t024_target_delay_is_p90_lateness_plus_interval_plus_10ms_clamped() {
    // 10 samples with exact arrival lateness 0, 10, 20, ..., 90 ms (poll_gap = 0).
    // Nearest-rank p90 of 10 samples = 9th sorted element = 80 ms.
    let mut clock = PeerRenderClock::new(40.0);
    for (i, late) in [0u64, 10, 20, 30, 40, 50, 60, 70, 80, 90]
        .into_iter()
        .enumerate()
    {
        let srv = 1_000 + i as u64 * 40;
        let recv = srv + 20 + late;
        clock.observe(recv, srv, 0, true);
    }
    assert!(
        (clock.p90_lateness_ms() - 80.0).abs() < 0.01,
        "expected p90=80.0 ms, got {}",
        clock.p90_lateness_ms()
    );
    let expected_target = 80.0 + 40.0 + PEER_DELAY_MARGIN_MS;
    assert!(
        (clock.target_delay_ms() - expected_target).abs() < 0.01,
        "expected target={expected_target} ms, got {}",
        clock.target_delay_ms()
    );

    // Changing send interval shifts target accordingly (e.g. 20 ms -> 80 + 20 + 10 = 110 ms).
    clock.set_send_interval_ms(20.0);
    assert!(
        (clock.target_delay_ms() - 110.0).abs() < 0.01,
        "expected target=110.0 ms for 20 ms interval, got {}",
        clock.target_delay_ms()
    );

    // Extreme lateness clamps to PEER_DELAY_MAX_MS.
    let mut choppy = PeerRenderClock::new(40.0);
    for i in 0..20u64 {
        let srv = 2_000 + i * 40;
        let late = if i == 0 { 0 } else { 400 };
        choppy.observe(srv + 10 + late, srv, 0, true);
    }
    assert!(
        (choppy.target_delay_ms() - PEER_DELAY_MAX_MS).abs() < 0.01,
        "expected upper clamp {PEER_DELAY_MAX_MS}, got {}",
        choppy.target_delay_ms()
    );

    // Clean link with tiny send interval respects PEER_DELAY_MIN_MS floor.
    let mut ultra = PeerRenderClock::new(5.0);
    for i in 0..10u64 {
        let srv = 3_000 + i * 5;
        ultra.observe(srv + 10, srv, 0, true);
    }
    assert!(
        ultra.target_delay_ms() >= PEER_DELAY_MIN_MS,
        "expected >= PEER_DELAY_MIN_MS ({PEER_DELAY_MIN_MS}), got {}",
        ultra.target_delay_ms()
    );
}

#[test]
fn t024_delay_slews_at_0_15_rise_and_0_03_fall_with_monotonic_render_clock() {
    let mut clock = PeerRenderClock::new(40.0);
    // Warm up cleanly at 0 ms lateness -> delay starts at 50 ms (40 + 10).
    for i in 0..10u64 {
        let srv = 1_000 + i * 40;
        let recv = srv + 10;
        clock.observe(recv, srv, 0, true);
        let _ = clock.advance(recv, 40);
    }
    let base_delay = clock.delay_ms();
    assert!(
        (base_delay - 50.0).abs() < 0.5,
        "expected clean initial delay ~50 ms, got {base_delay}"
    );

    // Inject +90 ms lateness so target jumps to 140 ms (+90 ms delta).
    // Include an occasional on-time anchor packet (1 in 15, well below p90) so the 64-sample
    // sliding window keeps the fastest-path baseline at 10 ms rather than shifting to a constant
    // higher base ping.
    let mut local_ms = 1_370u64;
    let mut prev_render = clock.last_render_ms().expect("render initialized");
    // Prime two +90 ms late samples so p90 immediately becomes 90 ms before measuring the slope.
    for _ in 0..2u64 {
        local_ms += 10;
        let srv = local_ms - 10;
        clock.observe(srv + 10 + 90, srv, 0, true);
        let r = clock.advance(local_ms, 10).expect("render_ms");
        assert!(r >= prev_render, "monotonicity violated on prime");
        prev_render = r;
    }
    let delay_at_slope_start = clock.delay_ms();
    assert!(
        (clock.target_delay_ms() - 140.0).abs() < 0.5,
        "expected target=140 ms once p90=90 ms, got {}",
        clock.target_delay_ms()
    );
    // Advance 200 ms (20 steps of 10 ms) -> delay must rise by exactly 200 * 0.15 = 30.0 ms!
    for step in 1..=20u64 {
        local_ms += 10;
        let srv = local_ms - 10;
        let late = if step % 15 == 0 { 0 } else { 90 };
        clock.observe(srv + 10 + late, srv, 0, true);
        let r = clock.advance(local_ms, 10).expect("render_ms");
        assert!(
            r >= prev_render,
            "render_ms stepped backward during rise: {prev_render} -> {r}"
        );
        prev_render = r;
    }
    let after_rise = clock.delay_ms();
    let rose_by = after_rise - delay_at_slope_start;
    let expected_rise = 200.0 * PEER_DELAY_RISE_RATE;
    assert!(
        (rose_by - expected_rise).abs() < 0.75,
        "rise rate mismatch: expected +{expected_rise:.2} ms in 200 ms at 0.15 ms/ms, rose by +{rose_by:.2} ms"
    );

    // Continue rising for 500 ms until settled at 140 ms.
    for step in 1..=50u64 {
        local_ms += 10;
        let srv = local_ms - 10;
        let late = if step % 15 == 0 { 0 } else { 90 };
        clock.observe(srv + 10 + late, srv, 0, true);
        let r = clock.advance(local_ms, 10).expect("render_ms");
        assert!(r >= prev_render, "monotonicity violated on rise settle");
        prev_render = r;
    }
    assert!(
        (clock.delay_ms() - 140.0).abs() < 0.5,
        "expected delay settled at 140 ms, got {}",
        clock.delay_ms()
    );

    // Now return to 0 ms lateness so target drops back to 50 ms (-90 ms delta).
    // Feed enough clean samples to flush the 64-sample window first, then measure fall rate.
    for _ in 0..64u64 {
        let srv = local_ms - 10;
        clock.observe(srv + 10, srv, 0, true);
        local_ms += 10;
        let r = clock.advance(local_ms, 10).expect("render_ms");
        assert!(r >= prev_render, "monotonicity violated during window flush");
        prev_render = r;
    }
    assert!(
        (clock.target_delay_ms() - 50.0).abs() < 0.5,
        "target should drop back to 50 ms once clean window flushed, got {}",
        clock.target_delay_ms()
    );
    let delay_before_fall = clock.delay_ms();
    // Advance 500 ms in 10 ms frames -> should fall by exactly 500 * 0.03 = 15.0 ms!
    for _ in 0..50u64 {
        local_ms += 10;
        let r = clock.advance(local_ms, 10).expect("render_ms");
        assert!(
            r >= prev_render,
            "render_ms stepped backward during fall: {prev_render} -> {r}"
        );
        prev_render = r;
    }
    let delay_after_fall = clock.delay_ms();
    let fell_by = delay_before_fall - delay_after_fall;
    let expected_fall = 500.0 * PEER_DELAY_FALL_RATE;
    assert!(
        (fell_by - expected_fall).abs() < 0.75,
        "fall rate mismatch: expected fall of {expected_fall:.2} ms in 500 ms at 0.03 ms/ms, fell by {fell_by:.2} ms"
    );
}

#[test]
fn t024_local_frame_hitches_over_150ms_do_not_inflate_any_peer_delay() {
    let mut clocks = PerPlayerRenderClocks::new(40.0);
    let peer_a = PlayerId(1);
    let peer_b = PlayerId(2);

    // Warm up cleanly for 2 s at 60 FPS (16 ms frames).
    let mut local_ms = 1_000u64;
    for k in 0..120u64 {
        local_ms += 16;
        if k % 2 == 0 {
            let srv = local_ms - 10;
            clocks.observe_peer(peer_a, local_ms, srv, 16, true);
            clocks.observe_peer(peer_b, local_ms, srv.saturating_sub(80), 16, true);
        }
        let _ = clocks.advance_peer(peer_a, local_ms, 16);
        let _ = clocks.advance_peer(peer_b, local_ms, 16);
    }
    let delay_a_before = clocks.delay_ms(peer_a).expect("peer A delay");
    let delay_b_before = clocks.delay_ms(peer_b).expect("peer B delay");
    let p90_a_before = clocks.peer_clock(peer_a).unwrap().p90_lateness_ms();
    let p90_b_before = clocks.peer_clock(peer_b).unwrap().p90_lateness_ms();

    // Inject three local client frame hitches (> 150 ms): 180 ms, 250 ms, 400 ms!
    // On each wake-up frame, queued packets arrive stamped with the wake-up local_ms.
    for hitch_ms in [180u64, 250, 400] {
        assert!(hitch_ms > PEER_LOCAL_HITCH_IGNORE_MS);
        let stale_srv = local_ms - 10;
        local_ms += hitch_ms;
        // Multiple queued snapshots drained at wake-up with poll_gap = hitch_ms!
        for queued in 0..4u64 {
            let srv = stale_srv + queued * 40;
            clocks.observe_peer(peer_a, local_ms, srv, hitch_ms, true);
            clocks.observe_peer(peer_b, local_ms, srv.saturating_sub(80), hitch_ms, true);
        }
        let _ = clocks.advance_peer(peer_a, local_ms, hitch_ms);
        let _ = clocks.advance_peer(peer_b, local_ms, hitch_ms);

        // Resume with normal 16 ms frames right after the hitch.
        for _ in 0..5 {
            local_ms += 16;
            let srv = local_ms - 10;
            clocks.observe_peer(peer_a, local_ms, srv, 16, true);
            clocks.observe_peer(peer_b, local_ms, srv.saturating_sub(80), 16, true);
            let _ = clocks.advance_peer(peer_a, local_ms, 16);
            let _ = clocks.advance_peer(peer_b, local_ms, 16);
        }
    }

    let delay_a_after = clocks.delay_ms(peer_a).unwrap();
    let delay_b_after = clocks.delay_ms(peer_b).unwrap();
    let p90_a_after = clocks.peer_clock(peer_a).unwrap().p90_lateness_ms();
    let p90_b_after = clocks.peer_clock(peer_b).unwrap().p90_lateness_ms();

    assert!(
        (delay_a_after - delay_a_before).abs() < 0.5 && (p90_a_after - p90_a_before).abs() < 0.5,
        "local frame hitches > 150 ms inflated Peer A: delay {delay_a_before:.2} -> {delay_a_after:.2}, p90 {p90_a_before:.2} -> {p90_a_after:.2}"
    );
    assert!(
        (delay_b_after - delay_b_before).abs() < 0.5 && (p90_b_after - p90_b_before).abs() < 0.5,
        "local frame hitches > 150 ms inflated Peer B: delay {delay_b_before:.2} -> {delay_b_after:.2}, p90 {p90_b_before:.2} -> {p90_b_after:.2}"
    );

    // Exact boundary test: 151 ms is ignored, 150 ms is NOT ignored.
    let mut edge = PeerRenderClock::new(40.0);
    edge.observe(1_010, 1_000, 16, true);
    edge.observe(1_251, 1_040, 151, true); // > 150 ms -> ignored!
    assert_eq!(
        edge.p90_lateness_ms(),
        0.0,
        "poll_gap=151 ms must be ignored"
    );
    // A 150 ms frame with 210 ms offset excess (60 ms true lateness after 150 ms poll gap) counts.
    edge.observe(1_460, 1_240, 150, true);
    assert!(
        edge.p90_lateness_ms() >= 59.0,
        "poll_gap=150 ms must NOT be ignored; got p90={}",
        edge.p90_lateness_ms()
    );
}

// ---------------------------------------------------------------------------------------------
// 2. T-007 shot planning per-peer view time test (mixed-ping targets)
// ---------------------------------------------------------------------------------------------

#[test]
fn t024_shot_planning_uses_per_peer_render_time_for_mixed_ping_targets() {
    let pistol = 0x1b06_d571;
    let peer_a = PlayerId(1); // 20 ms peer
    let peer_b = PlayerId(2); // 180 ms peer

    for speed_mps in [5.5_f32, 20.0_f32] {
        let mut peers = BTreeMap::new();
        let mut rp_a = RemotePlayer::new(peer_a, "FastPeer20ms", 1);
        let mut rp_b = RemotePlayer::new(peer_b, "SlowPeer180ms", 1);
        let mut clocks = PerPlayerRenderClocks::new(40.0);

        // Feed 25 Hz snapshots over 3 seconds so both peers converge to their distinct delays:
        // Peer A: 10 ms base + 2 ms jitter -> delay ~52 ms
        // Peer B: 90 ms base + 80 ms periodic jitter -> delay ~130 ms
        let mut local_ms = 1_000u64;
        for step in 0..75u64 {
            let srv = 1_000 + step * 40;
            let x_a = speed_mps * (srv as f32 / 1000.0);
            let x_b = speed_mps * (srv as f32 / 1000.0);

            let jitter_a = if step % 5 == 0 { 2 } else { 0 };
            let recv_a = srv + 10 + jitter_a;
            rp_a.push_snapshot_with_server_time(
                PlayerState {
                    player_id: peer_a,
                    seq: (step + 1) as u32,
                    pos: [x_a, 15.0, 1.0],
                    vel: [speed_mps, 0.0, 0.0],
                    ..PlayerState::default()
                },
                recv_a,
                srv,
            );
            clocks.observe_peer(peer_a, recv_a, srv, 0, true);

            let jitter_b = if step % 10 == 0 { 0 } else { 80 };
            let recv_b = srv + 90 + jitter_b;
            rp_b.push_snapshot_with_server_time(
                PlayerState {
                    player_id: peer_b,
                    seq: (step + 1) as u32,
                    pos: [x_b, 30.0, 1.0],
                    vel: [speed_mps, 0.0, 0.0],
                    ..PlayerState::default()
                },
                recv_b,
                srv,
            );
            clocks.observe_peer(peer_b, recv_b, srv, 0, true);

            local_ms = recv_b;
            let _ = clocks.advance_peer(peer_a, local_ms, 40);
            let _ = clocks.advance_peer(peer_b, local_ms, 40);
        }

        let render_a = clocks.last_render_ms(peer_a).expect("peer A render_ms");
        let render_b = clocks.last_render_ms(peer_b).expect("peer B render_ms");
        assert!(
            render_a > render_b + 80,
            "mixed-ping peers must have distinct render times (speed={speed_mps}): render_a={render_a}, render_b={render_b}"
        );

        peers.insert(peer_a, rp_a);
        peers.insert(peer_b, rp_b);

        let fallback_render_ms = Some(render_b); // deliberately set fallback to Peer B's time
        let (targets, peer_times) = sample_shot_targets_with_peer_clocks(
            peers.iter().map(|(&id, rp)| (id, rp)),
            &clocks,
            fallback_render_ms,
            local_ms,
        );

        // Aim directly at Peer A's rendered body -> must hit Peer A & transmit render_a!
        let rendered_a = peers[&peer_a]
            .sample_at_server_time(render_a)
            .expect("rendered A");
        let plan_a = plan_local_shot(
            [rendered_a.pos[0], 0.0, 0.4],
            0.0,
            pistol,
            Some(([rendered_a.pos[0], -3.0, 1.0], [0.0, 1.0, 0.0])),
            250.0,
            &targets,
        );
        let (hit_a, hit_pos_a, _) = plan_a.hit.expect("shot aimed at Peer A must hit");
        assert_eq!(hit_a, peer_a);
        assert!(
            dist3(hit_pos_a, rendered_a.pos) < 0.05,
            "Peer A hit pos misaligned by {:.3} m",
            dist3(hit_pos_a, rendered_a.pos)
        );
        let view_a = shot_view_time_for_target_ms(
            Some(hit_a),
            &peer_times,
            fallback_render_ms,
            Some(local_ms),
        );
        assert_eq!(
            view_a, render_a as u32,
            "shot at Peer A must send Peer A's render time ({render_a}), not fallback ({render_b})"
        );

        // Aim directly at Peer B's rendered body -> must hit Peer B & transmit render_b!
        let rendered_b = peers[&peer_b]
            .sample_at_server_time(render_b)
            .expect("rendered B");
        let plan_b = plan_local_shot(
            [rendered_b.pos[0], 0.0, 0.4],
            0.0,
            pistol,
            Some(([rendered_b.pos[0], -3.0, 1.0], [0.0, 1.0, 0.0])),
            250.0,
            &targets,
        );
        let (hit_b, hit_pos_b, _) = plan_b.hit.expect("shot aimed at Peer B must hit");
        assert_eq!(hit_b, peer_b);
        assert!(
            dist3(hit_pos_b, rendered_b.pos) < 0.05,
            "Peer B hit pos misaligned by {:.3} m",
            dist3(hit_pos_b, rendered_b.pos)
        );
        let view_b = shot_view_time_for_target_ms(
            Some(hit_b),
            &peer_times,
            fallback_render_ms,
            Some(local_ms),
        );
        assert_eq!(
            view_b, render_b as u32,
            "shot at Peer B must send Peer B's render time ({render_b})"
        );

        // Miss -> falls back to fallback_render_ms.
        let view_miss =
            shot_view_time_for_target_ms(None, &peer_times, fallback_render_ms, Some(local_ms));
        assert_eq!(view_miss, render_b as u32);
    }
}

// ---------------------------------------------------------------------------------------------
// 3. Mixed-ping BEFORE (shared RenderClock) vs AFTER (PerPlayerRenderClocks) replay benchmark
// ---------------------------------------------------------------------------------------------

#[derive(Default, Debug, Clone)]
struct ReplayPeerMetrics {
    mean_delay_ms: f64,
    p95_delay_ms: f64,
    speed_cv_pct: f64,
    worst_speed_ratio_pct: f64,
    back_steps: u32,
    jumps_over_0_5m: u32,
    extrap_pct: f64,
    mean_effective_age_ms: f64,
    max_shot_pose_err_cm: f64,
}

fn percentile_f64(sorted: &[f64], p: usize) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    sorted[(p * sorted.len()).div_ceil(100) - 1]
}

fn run_mixed_ping_replay(use_per_player: bool) -> (ReplayPeerMetrics, ReplayPeerMetrics) {
    let mut rng_a = Rng(0x2026_0000_0000_0001);
    let mut rng_b = Rng(0x2026_0000_0000_0002);
    let mut viewer_rng = Rng(0x2026_0000_0000_0003);

    let mut pipe_a: Pipe<(u64, u32, PlayerState)> = Pipe::new();
    let mut pipe_b: Pipe<(u64, u32, PlayerState)> = Pipe::new();

    let peer_a = PlayerId(1);
    let peer_b = PlayerId(2);
    let mut rp_a = RemotePlayer::new(peer_a, "Peer20ms", 1);
    let mut rp_b = RemotePlayer::new(peer_b, "Peer180ms", 1);
    rp_a.set_snapshot_interval_ms(40);
    rp_b.set_snapshot_interval_ms(40);

    let mut shared_clock = RenderClock::new(40.0);
    let mut peer_clocks = PerPlayerRenderClocks::new(40.0);

    let speed = 5.5_f64;
    let end_ms = 12_000.0;
    let tick_ms = 40.0;
    let mut next_tick = 40.0;
    let mut next_frame = 16.0;
    let mut seq = 0u32;
    let mut last_poll_ms: Option<u64> = None;
    let mut injected_hitch = false;

    // Collect rendered samples: (t_ms, pos, delay_ms, render_ms, extrapolated)
    let mut samples_a: Vec<(f64, [f64; 3], f64, u64, bool)> = Vec::new();
    let mut samples_b: Vec<(f64, [f64; 3], f64, u64, bool)> = Vec::new();
    let mut max_shot_err_a_cm = 0.0_f64;
    let mut max_shot_err_b_cm = 0.0_f64;

    let mut t = 0.0_f64;
    while t < end_ms {
        // Server emits 25 Hz states for both peers.
        if t >= next_tick {
            let srv = next_tick as u64;
            next_tick += tick_ms;
            seq += 1;
            let x = if srv < 1_000 {
                0.0
            } else {
                speed * ((srv - 1_000) as f64 / 1000.0)
            };
            let vx = if srv < 1_000 { 0.0 } else { speed as f32 };
            let st_a = PlayerState {
                player_id: peer_a,
                seq,
                pos: [x as f32, 15.0, 1.0],
                vel: [vx, 0.0, 0.0],
                ped_model: 1,
                ..PlayerState::default()
            };
            let st_b = PlayerState {
                player_id: peer_b,
                seq,
                pos: [x as f32, 35.0, 1.0],
                vel: [vx, 0.0, 0.0],
                ped_model: 1,
                ..PlayerState::default()
            };
            pipe_a.send(&mut rng_a, PEER_20MS, t, (srv, seq, st_a));
            pipe_b.send(&mut rng_b, PEER_180MS, t, (srv, seq, st_b));
        }

        // Viewer 60 FPS frame with one 220 ms local frame hitch at t = 6_000 ms.
        if t >= next_frame {
            let local_ms = t as u64;
            let poll_gap_ms = last_poll_ms.map_or(16, |p| local_ms.saturating_sub(p));
            last_poll_ms = Some(local_ms);
            if !injected_hitch && t >= 6_000.0 {
                injected_hitch = true;
                next_frame = t + 220.0;
            } else {
                next_frame = t + (1000.0 / 60.0) * (0.95 + 0.10 * viewer_rng.unit());
            }

            for (_arr, (srv, _s, st)) in pipe_a.recv_until(t) {
                let moving = st.vel[0].hypot(st.vel[1]) >= 0.1;
                rp_a.push_snapshot_with_server_time(st, local_ms, srv);
                if use_per_player {
                    peer_clocks.observe_peer(peer_a, local_ms, srv, poll_gap_ms, moving);
                } else {
                    shared_clock.observe_polled(local_ms, srv, poll_gap_ms);
                }
            }
            for (_arr, (srv, _s, st)) in pipe_b.recv_until(t) {
                let moving = st.vel[0].hypot(st.vel[1]) >= 0.1;
                rp_b.push_snapshot_with_server_time(st, local_ms, srv);
                if use_per_player {
                    peer_clocks.observe_peer(peer_b, local_ms, srv, poll_gap_ms, moving);
                } else {
                    shared_clock.observe_polled(local_ms, srv, poll_gap_ms);
                }
            }

            let (render_a, delay_a, render_b, delay_b) = if use_per_player {
                let ra = peer_clocks.advance_peer(peer_a, local_ms, poll_gap_ms);
                let rb = peer_clocks.advance_peer(peer_b, local_ms, poll_gap_ms);
                (
                    ra,
                    peer_clocks.delay_ms(peer_a).unwrap_or(0.0) as f64,
                    rb,
                    peer_clocks.delay_ms(peer_b).unwrap_or(0.0) as f64,
                )
            } else {
                let r = shared_clock.render_ms(local_ms);
                let d = shared_clock.delay_ms() as f64;
                (r, d, r, d)
            };

            if let Some(ra) = render_a
                && let Some(ist) = rp_a.sample_at_server_time(ra)
            {
                let extrap = rp_a.newest_server_time_ms().is_some_and(|n| ra > n);
                samples_a.push((
                    t,
                    [ist.pos[0] as f64, ist.pos[1] as f64, ist.pos[2] as f64],
                    delay_a,
                    ra,
                    extrap,
                ));
                if (3_000.0..=11_000.0).contains(&t) && (t as u64) % 200 < 17 {
                    // Server rewound ground truth at view_time_ms:
                    let view_ms = if use_per_player {
                        shot_view_time_for_target_ms(
                            Some(peer_a),
                            &[(peer_a, ra), (peer_b, render_b.unwrap_or(ra))],
                            render_b,
                            Some(local_ms),
                        ) as u64
                    } else {
                        ra
                    };
                    let truth_x = speed * (view_ms.saturating_sub(1_000) as f64 / 1000.0);
                    max_shot_err_a_cm =
                        max_shot_err_a_cm.max((ist.pos[0] as f64 - truth_x).abs() * 100.0);
                }
            }

            if let Some(rb) = render_b
                && let Some(ist) = rp_b.sample_at_server_time(rb)
            {
                let extrap = rp_b.newest_server_time_ms().is_some_and(|n| rb > n);
                samples_b.push((
                    t,
                    [ist.pos[0] as f64, ist.pos[1] as f64, ist.pos[2] as f64],
                    delay_b,
                    rb,
                    extrap,
                ));
                if (3_000.0..=11_000.0).contains(&t) && (t as u64) % 200 < 17 {
                    let view_ms = if use_per_player {
                        shot_view_time_for_target_ms(
                            Some(peer_b),
                            &[(peer_a, render_a.unwrap_or(rb)), (peer_b, rb)],
                            render_a,
                            Some(local_ms),
                        ) as u64
                    } else {
                        rb
                    };
                    let truth_x = speed * (view_ms.saturating_sub(1_000) as f64 / 1000.0);
                    max_shot_err_b_cm =
                        max_shot_err_b_cm.max((ist.pos[0] as f64 - truth_x).abs() * 100.0);
                }
            }
        }
        t += 0.5;
    }

    let score = |samples: &[(f64, [f64; 3], f64, u64, bool)], shot_err_cm: f64| -> ReplayPeerMetrics {
        let mut speeds = Vec::new();
        let mut delays = Vec::new();
        let mut ages = Vec::new();
        let mut back = 0u32;
        let mut jumps = 0u32;
        let mut extrap_count = 0usize;
        let mut steady_count = 0usize;

        for w in samples.windows(2) {
            let (t0, p0, _, _, _) = w[0];
            let (t1, p1, d1, _, ext1) = w[1];
            let dt_ms = t1 - t0;
            // Exclude the single injected 220 ms local hitch frame from speed CV calculation.
            if dt_ms <= 0.0 || dt_ms > 150.0 {
                continue;
            }
            if t1 < 3_000.0 || t1 > 11_500.0 {
                continue;
            }
            let dt = dt_ms / 1000.0;
            let dx = p1[0] - p0[0];
            let step = dx.hypot(p1[1] - p0[1]);
            if step > 0.5 + speed * dt {
                jumps += 1;
            }
            if dx < -0.001 {
                back += 1;
            }
            speeds.push(step / dt);
            delays.push(d1);
            ages.push(t1 - (p1[0] / speed * 1000.0 + 1_000.0));
            steady_count += 1;
            if ext1 {
                extrap_count += 1;
            }
        }
        delays.sort_by(f64::total_cmp);
        let n = speeds.len().max(1) as f64;
        let mean_v = speeds.iter().sum::<f64>() / n;
        let var_v = speeds.iter().map(|v| (v - mean_v).powi(2)).sum::<f64>() / n;
        ReplayPeerMetrics {
            mean_delay_ms: delays.iter().sum::<f64>() / delays.len().max(1) as f64,
            p95_delay_ms: percentile_f64(&delays, 95),
            speed_cv_pct: var_v.sqrt() / mean_v.max(1e-6) * 100.0,
            worst_speed_ratio_pct: speeds
                .iter()
                .map(|v| (v / speed - 1.0).abs() * 100.0)
                .fold(0.0, f64::max),
            back_steps: back,
            jumps_over_0_5m: jumps,
            extrap_pct: extrap_count as f64 / steady_count.max(1) as f64 * 100.0,
            mean_effective_age_ms: ages.iter().sum::<f64>() / ages.len().max(1) as f64,
            max_shot_pose_err_cm: shot_err_cm,
        }
    };

    (
        score(&samples_a, max_shot_err_a_cm),
        score(&samples_b, max_shot_err_b_cm),
    )
}

#[test]
fn t024_mixed_ping_20ms_and_180ms_peers_before_vs_after_replay() {
    let (before_20, before_180) = run_mixed_ping_replay(false);
    let (after_20, after_180) = run_mixed_ping_replay(true);

    println!("\n=== T-024 Mixed-Ping Replay (20 ms peer + 180 ms peer, 60 FPS + 220 ms local hitch) ===");
    println!(
        "{:<8} {:<12} | {:>9} {:>9} {:>8} {:>9} {:>5} {:>6} {:>8} {:>9} {:>10}",
        "mode",
        "peer",
        "delay_avg",
        "delay_p95",
        "CV%",
        "worst|v|",
        "back",
        "jumps",
        "extrap%",
        "eff_age",
        "shot_err"
    );
    for (mode, name, m) in [
        ("BEFORE", "20 ms peer", &before_20),
        ("BEFORE", "180 ms peer", &before_180),
        ("AFTER", "20 ms peer", &after_20),
        ("AFTER", "180 ms peer", &after_180),
    ] {
        println!(
            "{:<8} {:<12} | {:>7.1}ms {:>7.1}ms {:>7.2}% {:>8.1}% {:>5} {:>6} {:>7.2}% {:>7.1}ms {:>8.2}cm",
            mode,
            name,
            m.mean_delay_ms,
            m.p95_delay_ms,
            m.speed_cv_pct,
            m.worst_speed_ratio_pct,
            m.back_steps,
            m.jumps_over_0_5m,
            m.extrap_pct,
            m.mean_effective_age_ms,
            m.max_shot_pose_err_cm,
        );
    }

    // 1. 20 ms peer gets huge render-delay reduction (no longer dragged up by the 180 ms peer!).
    assert!(
        after_20.mean_delay_ms < 70.0,
        "AFTER 20 ms peer render delay should be < 70 ms, got {:.1} ms (BEFORE was {:.1} ms)",
        after_20.mean_delay_ms,
        before_20.mean_delay_ms
    );
    assert!(
        after_20.mean_delay_ms + 50.0 < before_20.mean_delay_ms,
        "AFTER 20 ms peer should save > 50 ms over BEFORE: after={:.1} ms vs before={:.1} ms",
        after_20.mean_delay_ms,
        before_20.mean_delay_ms
    );
    assert!(
        after_20.speed_cv_pct < 5.0 && after_20.back_steps == 0 && after_20.jumps_over_0_5m == 0,
        "AFTER 20 ms peer smoothness regression: {after_20:?}"
    );

    // 2. 180 ms peer gets its own higher adaptive smoothing delay and stays smooth with low extrap.
    assert!(
        after_180.mean_delay_ms > after_20.mean_delay_ms + 30.0,
        "180 ms peer must have independent higher delay than 20 ms peer: 180ms={:.1} ms vs 20ms={:.1} ms",
        after_180.mean_delay_ms,
        after_20.mean_delay_ms
    );
    assert!(
        after_180.speed_cv_pct < 6.0 && after_180.back_steps == 0 && after_180.jumps_over_0_5m == 0,
        "AFTER 180 ms peer smoothness regression: {after_180:?}"
    );

    // 3. Shot pose accuracy stays pixel-aligned (< 5 cm) for BOTH peers!
    assert!(
        after_20.max_shot_pose_err_cm < 5.0 && after_180.max_shot_pose_err_cm < 5.0,
        "shot pose error too high: 20ms={:.2} cm, 180ms={:.2} cm",
        after_20.max_shot_pose_err_cm,
        after_180.max_shot_pose_err_cm
    );
}

// ---------------------------------------------------------------------------------------------
// 4. Equal-ping parity table (LAN / WAN 60ms / WAN rough across 60/60, 37/60, 60/17 FPS)
// ---------------------------------------------------------------------------------------------

fn run_equal_ping_single(link: PeerLink, receiver_fps: f64, use_per_player: bool) -> ReplayPeerMetrics {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ (link.one_way_ms as u64 * 31 + receiver_fps as u64));
    let mut viewer_rng = Rng(0xd1b5_4a32_d192_ed03 ^ receiver_fps as u64);
    let mut pipe: Pipe<(u64, u32, PlayerState)> = Pipe::new();
    let pid = PlayerId(2);
    let mut rp = RemotePlayer::new(pid, "EqualPeer", 1);
    rp.set_snapshot_interval_ms(40);
    let mut shared = RenderClock::new(40.0);
    let mut per_peer = PerPlayerRenderClocks::new(40.0);

    let speed = 5.5_f64;
    let mut next_tick = 40.0;
    let mut next_frame = 16.0;
    let mut seq = 0u32;
    let mut last_poll_ms: Option<u64> = None;
    let mut samples: Vec<(f64, [f64; 3], f64, bool)> = Vec::new();

    let mut t = 0.0_f64;
    while t < 12_000.0 {
        if t >= next_tick {
            let srv = next_tick as u64;
            next_tick += 40.0;
            seq += 1;
            let x = if srv < 1_000 {
                0.0
            } else {
                speed * ((srv - 1_000) as f64 / 1000.0)
            };
            let vx = if srv < 1_000 { 0.0 } else { speed as f32 };
            pipe.send(
                &mut rng,
                link,
                t,
                (
                    srv,
                    seq,
                    PlayerState {
                        player_id: pid,
                        seq,
                        pos: [x as f32, 0.0, 10.0],
                        vel: [vx, 0.0, 0.0],
                        ped_model: 1,
                        ..PlayerState::default()
                    },
                ),
            );
        }
        if t >= next_frame {
            let local_ms = t as u64;
            let poll_gap_ms = last_poll_ms.map_or(16, |p| local_ms.saturating_sub(p));
            last_poll_ms = Some(local_ms);
            next_frame = t + (1000.0 / receiver_fps) * (0.9 + 0.2 * viewer_rng.unit());
            for (_arr, (srv, _s, st)) in pipe.recv_until(t) {
                let moving = st.vel[0].hypot(st.vel[1]) >= 0.1;
                rp.push_snapshot_with_server_time(st, local_ms, srv);
                if use_per_player {
                    per_peer.observe_peer(pid, local_ms, srv, poll_gap_ms, moving);
                } else {
                    shared.observe_polled(local_ms, srv, poll_gap_ms);
                }
            }
            let (render_ms, delay_ms) = if use_per_player {
                (
                    per_peer.advance_peer(pid, local_ms, poll_gap_ms),
                    per_peer.delay_ms(pid).unwrap_or(0.0) as f64,
                )
            } else {
                (shared.render_ms(local_ms), shared.delay_ms() as f64)
            };
            if let Some(r) = render_ms
                && let Some(ist) = rp.sample_at_server_time(r)
            {
                let extrap = rp.newest_server_time_ms().is_some_and(|n| r > n);
                samples.push((
                    t,
                    [ist.pos[0] as f64, ist.pos[1] as f64, ist.pos[2] as f64],
                    delay_ms,
                    extrap,
                ));
            }
        }
        t += 0.5;
    }

    let mut speeds = Vec::new();
    let mut delays = Vec::new();
    let mut ages = Vec::new();
    let mut back = 0u32;
    let mut jumps = 0u32;
    let mut extrap_count = 0usize;
    for w in samples.windows(2) {
        let (t0, p0, _, _) = w[0];
        let (t1, p1, d1, ext1) = w[1];
        if t1 < 2_500.0 || t1 > 11_500.0 {
            continue;
        }
        let dt = (t1 - t0) / 1000.0;
        if dt <= 0.0 {
            continue;
        }
        let dx = p1[0] - p0[0];
        let step = dx.hypot(p1[1] - p0[1]);
        if step > 0.5 + speed * dt {
            jumps += 1;
        }
        if dx < -0.001 {
            back += 1;
        }
        speeds.push(step / dt);
        delays.push(d1);
        ages.push(t1 - (p1[0] / speed * 1000.0 + 1_000.0));
        if ext1 {
            extrap_count += 1;
        }
    }
    delays.sort_by(f64::total_cmp);
    assert!(
        speeds.len() > 100,
        "expected >100 steady samples for {} @ {} fps, got {}",
        link.name,
        receiver_fps,
        speeds.len()
    );
    let n = speeds.len() as f64;
    let mean_v = speeds.iter().sum::<f64>() / n;
    let var_v = speeds.iter().map(|v| (v - mean_v).powi(2)).sum::<f64>() / n;
    ReplayPeerMetrics {
        mean_delay_ms: delays.iter().sum::<f64>() / delays.len().max(1) as f64,
        p95_delay_ms: percentile_f64(&delays, 95),
        speed_cv_pct: var_v.sqrt() / mean_v.max(1e-6) * 100.0,
        worst_speed_ratio_pct: speeds
            .iter()
            .map(|v| (v / speed - 1.0).abs() * 100.0)
            .fold(0.0, f64::max),
        back_steps: back,
        jumps_over_0_5m: jumps,
        extrap_pct: extrap_count as f64 / speeds.len().max(1) as f64 * 100.0,
        mean_effective_age_ms: ages.iter().sum::<f64>() / ages.len().max(1) as f64,
        max_shot_pose_err_cm: 0.0,
    }
}

#[test]
fn t024_equal_ping_parity_lan_wan_rough_and_17fps_viewer() {
    println!("\n=== T-024 Equal-Ping Parity (BEFORE shared RenderClock vs AFTER PeerRenderClock) ===");
    println!(
        "{:<10} {:>6} {:<7} | {:>9} {:>8} {:>9} {:>5} {:>6} {:>8} {:>9}",
        "link", "rx_fps", "mode", "delay_avg", "CV%", "worst|v|", "back", "jumps", "extrap%", "eff_age"
    );
    let mut lan_60_age = 0.0_f64;
    let mut lan_17_age = 0.0_f64;
    let mut rows = Vec::new();
    for link in [LAN_LINK, WAN_LINK, ROUGH_LINK] {
        for rx_fps in [60.0, 17.0] {
            let before = run_equal_ping_single(link, rx_fps, false);
            let after = run_equal_ping_single(link, rx_fps, true);
            for (mode, m) in [("BEFORE", &before), ("AFTER", &after)] {
                println!(
                    "{:<10} {:>6.0} {:<7} | {:>7.1}ms {:>7.2}% {:>8.1}% {:>5} {:>6} {:>7.2}% {:>7.1}ms",
                    link.name,
                    rx_fps,
                    mode,
                    m.mean_delay_ms,
                    m.speed_cv_pct,
                    m.worst_speed_ratio_pct,
                    m.back_steps,
                    m.jumps_over_0_5m,
                    m.extrap_pct,
                    m.mean_effective_age_ms,
                );
            }
            if link.name == LAN_LINK.name {
                if rx_fps >= 60.0 {
                    lan_60_age = after.mean_effective_age_ms;
                } else {
                    lan_17_age = after.mean_effective_age_ms;
                }
            }
            rows.push((link.name, rx_fps, before, after));
        }
    }
    for (name, rx_fps, before, after) in rows {
        assert!(
            after.speed_cv_pct < 6.0 && after.back_steps == 0 && after.jumps_over_0_5m == 0,
            "equal-ping regression on {name} @ {rx_fps} fps: {after:?}"
        );
        assert!(
            after.extrap_pct <= before.extrap_pct + 0.01,
            "equal-ping extrapolation regression on {name} @ {rx_fps} fps: after={:.2}% > before={:.2}% (delay after={:.1}ms vs before={:.1}ms)",
            after.extrap_pct,
            before.extrap_pct,
            after.mean_delay_ms,
            before.mean_delay_ms
        );
        assert!(
            after.worst_speed_ratio_pct <= before.worst_speed_ratio_pct + 3.2,
            "equal-ping worst |v| regression on {name} @ {rx_fps} fps: after={:.1}% > before={:.1}%",
            after.worst_speed_ratio_pct,
            before.worst_speed_ratio_pct
        );
        assert!(
            after.speed_cv_pct <= before.speed_cv_pct + 0.75,
            "equal-ping speed CV regression on {name} @ {rx_fps} fps: after={:.2}% > before={:.2}%",
            after.speed_cv_pct,
            before.speed_cv_pct
        );
    }
    assert!(
        lan_17_age < lan_60_age + 30.0,
        "17 FPS viewer over-buffered vs 60 FPS: 17fps={lan_17_age:.1} ms vs 60fps={lan_60_age:.1} ms"
    );
}

#[test]
fn t024_sample_peers_now_auto_ingests_snapshots_prunes_departed_and_tracks_stats() {
    use std::time::{Duration, Instant};

    let peer_a = PlayerId(10);
    let peer_b = PlayerId(20);
    let mut peers = BTreeMap::new();
    peers.insert(peer_a, RemotePlayer::new(peer_a, "Fast", 1));
    peers.insert(peer_b, RemotePlayer::new(peer_b, "Slow", 1));

    let mut clocks = PerPlayerRenderClocks::new(40.0);
    let t0 = Instant::now();

    // Simulate 50 frames at 25 Hz (40 ms) with transport epoch offset (+5000 ms vs world_sync Instant).
    for k in 0..50u64 {
        let wall_ms = k * 40;
        let transport_ms = 5_000 + wall_ms;
        let srv_a = transport_ms - 10;
        let jitter_b = if k % 10 == 0 { 0 } else { 70 };
        let srv_b = transport_ms - 90 - jitter_b;

        peers.get_mut(&peer_a).unwrap().push_snapshot_with_server_time(
            PlayerState {
                player_id: peer_a,
                seq: (k + 1) as u32,
                pos: [5.5 * (srv_a as f32 / 1000.0), 0.0, 1.0],
                vel: [5.5, 0.0, 0.0],
                ..PlayerState::default()
            },
            transport_ms,
            srv_a,
        );
        peers.get_mut(&peer_b).unwrap().push_snapshot_with_server_time(
            PlayerState {
                player_id: peer_b,
                seq: (k + 1) as u32,
                pos: [5.5 * (srv_b as f32 / 1000.0), 20.0, 1.0],
                vel: [5.5, 0.0, 0.0],
                ..PlayerState::default()
            },
            transport_ms,
            srv_b,
        );

        let now = t0 + Duration::from_millis(wall_ms);
        let mut seen = Vec::new();
        clocks.sample_peers_now(now, 40.0, None, &peers, |pid, _ist, _rp, r_ms| {
            seen.push((pid, r_ms));
        });
        assert_eq!(seen.len(), 2);
    }

    let delay_a = clocks.delay_ms(peer_a).expect("peer A tracked");
    let delay_b = clocks.delay_ms(peer_b).expect("peer B tracked");
    assert!(
        delay_a < 60.0 && delay_b > 75.0,
        "auto-ingested delays must diverge: A={delay_a:.1} ms, B={delay_b:.1} ms"
    );
    let stats = clocks.take_interp_stats();
    assert_eq!(stats.samples, 100);
    assert_eq!(clocks.stats_snapshot().len(), 2);

    // Peer B disconnects -> pruned automatically on next sample_peers_now.
    peers.remove(&peer_b);
    let mut remaining = Vec::new();
    clocks.sample_peers_now(
        t0 + Duration::from_millis(2_040),
        40.0,
        None,
        &peers,
        |pid, _, _, _| remaining.push(pid),
    );
    assert_eq!(remaining, vec![peer_a]);
    assert!(clocks.peer_clock(peer_b).is_none());
}

// ---------------------------------------------------------------------------------------------
// 5. Fix #2: Seated passengers and their vehicle MUST share the exact same render timestamp
// ---------------------------------------------------------------------------------------------

#[test]
fn t024_seated_passenger_and_vehicle_share_exact_same_render_time() {
    use std::time::Instant;

    let driver_slow = PlayerId(1); // 180 ms peer driving car V1
    let pass_fast = PlayerId(2); // 20 ms peer seated in car V1 (seat 1)
    let foot_fast = PlayerId(3); // 20 ms peer sprinting independently on foot
    let driver_fast = PlayerId(4); // 20 ms peer driving car V2
    let pass_slow = PlayerId(5); // 180 ms peer seated in car V2 (seat 1)
    let solo_fast = PlayerId(6); // 20 ms peer driving solo car V3

    let car1_id = NetEntityId(101);
    let car2_id = NetEntityId(102);
    let car3_id = NetEntityId(103);

    let mut peers = BTreeMap::new();
    for (pid, name) in [
        (driver_slow, "SlowDriver180ms"),
        (pass_fast, "FastPass20ms"),
        (foot_fast, "FastFoot20ms"),
        (driver_fast, "FastDriver20ms"),
        (pass_slow, "SlowPass180ms"),
        (solo_fast, "SoloFast20ms"),
    ] {
        let mut rp = RemotePlayer::new(pid, name, 1);
        rp.set_snapshot_interval_ms(40);
        peers.insert(pid, rp);
    }

    let mut world_sync = StandaloneWorldSync::new();
    let mut car1_buf = VehicleInterpBuffer::new([0.0, 0.0, 0.0, 1.0]);
    let mut car2_buf = VehicleInterpBuffer::new([0.0, 0.0, 0.0, 1.0]);
    let epoch = Instant::now();

    let car_speed = 28.0_f32;
    let foot_speed = 5.5_f32;
    let mut max_pass1_drift_m = 0.0_f32;
    let mut max_pass2_drift_m = 0.0_f32;
    let mut checked_frames = 0u32;

    // 75 ticks at 25 Hz (3 s) so 20 ms and 180 ms clocks converge to distinct render timestamps.
    for step in 0..75u64 {
        let srv = 1_000 + step * 40;
        let t_s = (srv - 1_000) as f32 / 1000.0;
        let car1_pos = [car_speed * t_s, 10.0, 2.0];
        let car2_pos = [car_speed * t_s, 50.0, 2.0];
        let car3_pos = [car_speed * t_s, 130.0, 2.0];
        let foot_pos = [foot_speed * t_s, 90.0, 1.0];

        let slow_jitter = if step % 10 == 0 { 0 } else { 70 };
        let fast_jitter = if step % 5 == 0 { 2 } else { 0 };
        let recv_slow = srv + 90 + slow_jitter;
        let recv_fast = srv + 10 + fast_jitter;
        let local_ms = recv_slow;

        // Car 1: 180 ms driver + 20 ms passenger
        peers.get_mut(&driver_slow).unwrap().push_snapshot_with_server_time(
            PlayerState {
                player_id: driver_slow,
                seq: (step + 1) as u32,
                pos: car1_pos,
                vel: [car_speed, 0.0, 0.0],
                flags: player_flags::IN_VEHICLE,
                veh_net_id: car1_id,
                veh_pos: car1_pos,
                seat_idx: 0,
                ..PlayerState::default()
            },
            recv_slow,
            srv,
        );
        peers.get_mut(&pass_fast).unwrap().push_snapshot_with_server_time(
            PlayerState {
                player_id: pass_fast,
                seq: (step + 1) as u32,
                pos: car1_pos,
                vel: [car_speed, 0.0, 0.0],
                flags: player_flags::IN_VEHICLE,
                veh_net_id: car1_id,
                veh_pos: car1_pos,
                seat_idx: 1,
                ..PlayerState::default()
            },
            recv_fast,
            srv,
        );
        // Independent 20 ms peer on foot
        peers.get_mut(&foot_fast).unwrap().push_snapshot_with_server_time(
            PlayerState {
                player_id: foot_fast,
                seq: (step + 1) as u32,
                pos: foot_pos,
                vel: [foot_speed, 0.0, 0.0],
                ..PlayerState::default()
            },
            recv_fast,
            srv,
        );
        // Car 2: 20 ms driver + 180 ms passenger
        peers.get_mut(&driver_fast).unwrap().push_snapshot_with_server_time(
            PlayerState {
                player_id: driver_fast,
                seq: (step + 1) as u32,
                pos: car2_pos,
                vel: [car_speed, 0.0, 0.0],
                flags: player_flags::IN_VEHICLE,
                veh_net_id: car2_id,
                veh_pos: car2_pos,
                seat_idx: 0,
                ..PlayerState::default()
            },
            recv_fast,
            srv,
        );
        peers.get_mut(&pass_slow).unwrap().push_snapshot_with_server_time(
            PlayerState {
                player_id: pass_slow,
                seq: (step + 1) as u32,
                pos: car2_pos,
                vel: [car_speed, 0.0, 0.0],
                flags: player_flags::IN_VEHICLE,
                veh_net_id: car2_id,
                veh_pos: car2_pos,
                seat_idx: 1,
                ..PlayerState::default()
            },
            recv_slow,
            srv,
        );

        // Car 3: solo 20 ms driver (must stay on its own low-delay clock!)
        peers.get_mut(&solo_fast).unwrap().push_snapshot_with_server_time(
            PlayerState {
                player_id: solo_fast,
                seq: (step + 1) as u32,
                pos: car3_pos,
                vel: [car_speed, 0.0, 0.0],
                flags: player_flags::IN_VEHICLE,
                veh_net_id: car3_id,
                veh_pos: car3_pos,
                seat_idx: 0,
                ..PlayerState::default()
            },
            recv_fast,
            srv,
        );

        let veh1 = VehicleState {
            net_id: car1_id,
            owner: driver_slow,
            pos: car1_pos,
            rot_quat: [0.0, 0.0, 0.0, 1.0],
            vel: [car_speed, 0.0, 0.0],
            seat_occupants: vec![(0, driver_slow), (1, pass_fast)],
            ..VehicleState::default()
        };
        let veh2 = VehicleState {
            net_id: car2_id,
            owner: driver_fast,
            pos: car2_pos,
            rot_quat: [0.0, 0.0, 0.0, 1.0],
            vel: [car_speed, 0.0, 0.0],
            seat_occupants: vec![(0, driver_fast), (1, pass_slow)],
            ..VehicleState::default()
        };
        let veh3 = VehicleState {
            net_id: car3_id,
            owner: solo_fast,
            pos: car3_pos,
            rot_quat: [0.0, 0.0, 0.0, 1.0],
            vel: [car_speed, 0.0, 0.0],
            seat_occupants: vec![(0, solo_fast)],
            ..VehicleState::default()
        };
        let vehicles = vec![
            (car1_id, veh1.clone()),
            (car2_id, veh2.clone()),
            (car3_id, veh3.clone()),
        ];

        let mut sampled_times: BTreeMap<PlayerId, Option<u64>> = BTreeMap::new();
        let mut sampled_pos: BTreeMap<PlayerId, [f32; 3]> = BTreeMap::new();
        world_sync
            .peer_render_clocks_mut()
            .sample_peers_with_vehicles_at_ms(
                local_ms,
                Some(srv.saturating_sub(200)), // deliberately distinct shared transport fallback
                &peers,
                &vehicles,
                |pid, ist, _rp, r_ms| {
                    sampled_times.insert(pid, r_ms);
                    sampled_pos.insert(pid, ist.pos);
                },
            );

        let car1_r = world_sync
            .vehicle_render_ms(&veh1)
            .expect("car1 render_ms");
        let car2_r = world_sync
            .vehicle_render_ms(&veh2)
            .expect("car2 render_ms");
        let car3_r = world_sync
            .vehicle_render_ms(&veh3)
            .expect("car3 render_ms");

        // Exact render-timestamp lock: car == driver == seated passenger!
        assert_eq!(
            sampled_times[&driver_slow],
            Some(car1_r),
            "Car 1 driver must sample the exact same render_ms as Car 1"
        );
        assert_eq!(
            sampled_times[&pass_fast],
            Some(car1_r),
            "Car 1 seated 20 ms passenger must sample the exact same render_ms as Car 1"
        );
        assert_eq!(
            world_sync.peer_render_clocks().effective_render_ms(pass_fast),
            Some(car1_r),
            "ped_playout effective_render_ms for seated passenger must match Car 1"
        );
        assert_eq!(
            sampled_times[&driver_fast],
            Some(car2_r),
            "Car 2 driver must sample the exact same render_ms as Car 2"
        );
        assert_eq!(
            sampled_times[&pass_slow],
            Some(car2_r),
            "Car 2 seated 180 ms passenger must sample the exact same render_ms as Car 2"
        );
        assert_eq!(
            sampled_times[&solo_fast],
            Some(car3_r),
            "Car 3 solo 20 ms driver must sample the exact same render_ms as Car 3"
        );

        // Sample actual vehicle poses through VehicleInterpBuffer::sample_motion at car1_r / car2_r.
        let stamp = VehicleStamp {
            server_ms: srv,
            tick: (step + 1) as u32,
        };
        let pose1 = car1_buf
            .sample_motion(epoch, &[], VehicleMotion::from_state(stamp, &veh1), car1_r, 40)
            .expect("car1 pose");
        let pose2 = car2_buf
            .sample_motion(epoch, &[], VehicleMotion::from_state(stamp, &veh2), car2_r, 40)
            .expect("car2 pose");

        if step >= 30 {
            checked_frames += 1;
            max_pass1_drift_m = max_pass1_drift_m.max(dist3(sampled_pos[&pass_fast], pose1.pos));
            max_pass2_drift_m = max_pass2_drift_m.max(dist3(sampled_pos[&pass_slow], pose2.pos));

            // Meanwhile, the independent 20 ms on-foot peer AND solo 20 ms car keep their own
            // low-delay clocks!
            let foot_r = sampled_times[&foot_fast].expect("foot peer render_ms");
            assert!(
                foot_r > car1_r + 40,
                "independent 20 ms on-foot peer must stay ahead of 180 ms car1: foot={foot_r}, car1={car1_r}"
            );
            assert!(
                car3_r > car1_r + 40,
                "solo 20 ms driver's Car 3 must stay ahead of 180 ms Car 1: car3={car3_r}, car1={car1_r}"
            );
        }
    }

    assert!(checked_frames >= 40);
    assert!(
        max_pass1_drift_m < 0.05 && max_pass2_drift_m < 0.05,
        "seated passenger drifted off car: car1_pass={max_pass1_drift_m:.3} m, car2_pass={max_pass2_drift_m:.3} m"
    );
}

// ---------------------------------------------------------------------------------------------
// 6. Fix #3: Single-pass sampling per frame (no double-sampling on shot frames)
// ---------------------------------------------------------------------------------------------

#[test]
fn t024_shot_frame_reuses_single_sample_without_double_counting() {
    use std::time::{Duration, Instant};

    let peer_a = PlayerId(1);
    let peer_b = PlayerId(2);
    let mut peers = BTreeMap::new();
    peers.insert(peer_a, RemotePlayer::new(peer_a, "PeerA", 1));
    peers.insert(peer_b, RemotePlayer::new(peer_b, "PeerB", 1));

    let mut clocks = PerPlayerRenderClocks::new(40.0);
    let t0 = Instant::now();

    for k in 0..20u64 {
        let wall_ms = k * 40;
        let srv = 1_000 + wall_ms;
        for (pid, y) in [(peer_a, 10.0_f32), (peer_b, 25.0_f32)] {
            peers.get_mut(&pid).unwrap().push_snapshot_with_server_time(
                PlayerState {
                    player_id: pid,
                    seq: (k + 1) as u32,
                    pos: [5.5 * (srv as f32 / 1000.0), y, 1.0],
                    vel: [5.5, 0.0, 0.0],
                    ..PlayerState::default()
                },
                srv + 10,
                srv,
            );
        }
        let now = t0 + Duration::from_millis(wall_ms);
        let mut frame_peds = Vec::new();
        let mut frame_times = Vec::new();
        // Single sample per frame reused for both shot planning and world sync.
        clocks.sample_peers_with_vehicles_now(now, 40.0, None, &peers, &[], |pid, ist, _, r_ms| {
            frame_peds.push((pid, ist.pos));
            if let Some(r) = r_ms {
                frame_times.push((pid, r));
            }
        });
        assert_eq!(frame_peds.len(), 2);
        assert_eq!(frame_times.len(), 2);
        let stats = clocks.take_interp_stats();
        assert_eq!(
            stats.samples, 2,
            "each frame (including shot frames) must sample each peer exactly once, got {}",
            stats.samples
        );
    }
}
