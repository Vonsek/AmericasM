//! Deterministic end-to-end "net feel" simulator: sender game frames -> uplink -> 25 Hz server
//! relay -> downlink -> receiver render frames, using the real interpolation code.
//!
//! It measures how smoothly a remote player and a remote car are *rendered* on another client
//! (speed pulsing, backward steps, orientation stepping, latency) for a legacy pipeline and the
//! current one, across LAN / WAN / rough-WAN links and 37 / 60 FPS game frames.
//!
//! Run `cargo test -p americasm-client-asi --test netfeel_sim -- --nocapture` for the table.

#[path = "netfeel_sim/runner_replay.rs"]
mod runner_replay;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use americasm::world_sync::{PerPlayerRenderClocks, VehicleInterpBuffer};
use americasm_proto::{
    NetEntityId, PlayerId, PlayerState, RemotePlayer, RenderClock, SenderTimeline, VehicleState,
    client::{VehicleMotion, VehicleStamp},
    player_flags, relay_age_ms, resample_player_state,
};

// ---------------------------------------------------------------------------------------------
// Deterministic PRNG and network link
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
struct Link {
    name: &'static str,
    one_way_ms: f64,
    jitter_ms: f64,
    loss: f64,
}

const LAN: Link = Link {
    name: "LAN",
    one_way_ms: 1.0,
    jitter_ms: 1.0,
    loss: 0.0,
};
const WAN: Link = Link {
    name: "WAN 60ms",
    one_way_ms: 30.0,
    jitter_ms: 8.0,
    loss: 0.005,
};
const ROUGH: Link = Link {
    name: "WAN rough",
    one_way_ms: 60.0,
    jitter_ms: 35.0,
    loss: 0.03,
};

/// Packets in flight, delivered in arrival order (reordering allowed by jitter).
struct Pipe<T> {
    q: Vec<(f64, T)>,
}
impl<T> Pipe<T> {
    fn new() -> Self {
        Self { q: Vec::new() }
    }
    fn send(&mut self, rng: &mut Rng, link: Link, now: f64, item: T) {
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

// ---------------------------------------------------------------------------------------------
// Ground truth motion
// ---------------------------------------------------------------------------------------------

/// On-foot route: stand 1 s, sprint straight +X at 5.5 m/s until 6 s, curve at 0.6 rad/s until
/// 10 s, then stop. Returns `(pos, vel)`.
fn ped_truth(t: f64) -> ([f64; 3], [f64; 3]) {
    let v = 5.5;
    if t < 1.0 {
        return ([0.0, 0.0, 10.0], [0.0; 3]);
    }
    let x_end_straight = v * 5.0;
    if t < 6.0 {
        return ([v * (t - 1.0), 0.0, 10.0], [v, 0.0, 0.0]);
    }
    let w = 0.6;
    let r = v / w;
    let tc = (t.min(10.0)) - 6.0;
    let ang = w * tc;
    let pos = [x_end_straight + r * ang.sin(), r * (1.0 - ang.cos()), 10.0];
    if t < 10.0 {
        ([pos[0], pos[1], 10.0], [v * ang.cos(), v * ang.sin(), 0.0])
    } else {
        (pos, [0.0; 3])
    }
}

/// Car: 28 m/s on a 0.35 rad/s turn (20 deg/s). Returns `(pos, vel, yaw)`.
fn car_truth(t: f64) -> ([f64; 3], [f64; 3], f64) {
    let v = 28.0;
    let w = 0.35;
    let r = v / w;
    let yaw = w * t;
    (
        [r * yaw.sin(), r * (1.0 - yaw.cos()), 30.0],
        [v * yaw.cos(), v * yaw.sin(), 0.0],
        yaw,
    )
}

fn yaw_quat(yaw: f64) -> [f32; 4] {
    [0.0, 0.0, (yaw * 0.5).sin() as f32, (yaw * 0.5).cos() as f32]
}

fn yaw_of(q: [f32; 4]) -> f64 {
    let (x, y, z, w) = (q[0] as f64, q[1] as f64, q[2] as f64, q[3] as f64);
    (2.0 * (w * z + x * y)).atan2(1.0 - 2.0 * (y * y + z * z))
}

// ---------------------------------------------------------------------------------------------
// Pipelines
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pipeline {
    /// Behaviour before this audit: `>= 33 ms` send gate, server relays the latest state stamped
    /// with the relay time, receiver renders `EMA(server clock) - 100 ms`, vehicles interpolate
    /// on local frame time with the 0.08 rad orientation deadzone.
    Legacy,
    /// Current: server relays each state as of the relay instant on the sender's clock, smooth
    /// monotonic render clock, vehicles on the server timeline with error-decay recovery.
    Current,
}

#[derive(Clone, Debug)]
struct UpPkt {
    seq: u32,
    client_ms: u64,
    pos: [f64; 3],
    vel: [f64; 3],
    yaw: f64,
}

#[derive(Clone, Debug)]
struct DownPkt {
    server_ms: u64,
    pos: [f32; 3],
    vel: [f32; 3],
    yaw: f32,
}

#[derive(Default, Debug, Clone)]
struct Metrics {
    speed_cv_pct: f64,
    worst_speed_ratio: f64,
    back_steps: u32,
    jumps_over_0_5m: u32,
    mean_latency_ms: f64,
    yaw_step_max_deg: f64,
    yaw_frozen_frames_pct: f64,
}

struct Scenario {
    link: Link,
    sender_fps: f64,
    receiver_fps: f64,
    seed: u64,
}

/// Simulates one remote entity end to end and returns rendered `(t_ms, pos, yaw)` frames.
fn run(sc: &Scenario, pipe: Pipeline, car: bool) -> Vec<(f64, [f64; 3], f64)> {
    run_observed(sc, pipe, car, |_, _| {})
}

fn run_observed(
    sc: &Scenario,
    pipe: Pipeline,
    car: bool,
    mut on_arrival: impl FnMut(f64, &DownPkt),
) -> Vec<(f64, [f64; 3], f64)> {
    let mut rng = Rng(sc.seed);
    // A faster viewer must not consume the sender or network's random draws.
    let mut viewer_rng = Rng(sc.seed ^ 0xd1b5_4a32_d192_ed03);
    let mut up: Pipe<UpPkt> = Pipe::new();
    let mut down: Pipe<DownPkt> = Pipe::new();
    let end_ms = 12_000.0;
    let tick_ms = 40.0;
    let client_epoch = 7_000.0; // sender clock starts at a different origin than the server

    // Sender state.
    let mut next_frame = 0.0;
    let mut last_send = -1e9;
    let mut seq = 0u32;

    // Server state.
    let mut next_tick = 3.0;
    let mut latest: Option<UpPkt> = None;
    let mut timeline = SenderTimeline::new();
    let mut last_broadcast: Option<(f32, f32, f32, f32)> = None;
    let mut tick_no = 0u64;

    // Receiver state.
    let recv_epoch = Instant::now();
    let mut next_rframe = 5.0;
    let mut rp = RemotePlayer::new(PlayerId(2), "peer", 1);
    let mut clock = RenderClock::new(tick_ms as f32);
    let mut last_poll_ms: Option<u64> = None;
    let mut ema_offset: Option<i64> = None;
    let mut veh = VehicleInterpBuffer::new(yaw_quat(0.0));
    let mut latest_veh: Option<DownPkt> = None;
    let mut rendered = Vec::new();

    let mut t = 0.0f64;
    while t < end_ms {
        // --- sender game frame ---
        if t >= next_frame {
            let frame_dt = 1000.0 / sc.sender_fps;
            next_frame = t + frame_dt * (0.9 + 0.2 * rng.unit());
            // Both pipelines keep the client's `>= 33 ms` send gate (18.5 Hz at 37 FPS).
            if t - last_send >= 33.0 {
                last_send = t;
                seq += 1;
                let secs = t / 1000.0;
                let (pos, vel, yaw) = if car {
                    car_truth(secs)
                } else {
                    let (p, v) = ped_truth(secs);
                    (p, v, 0.0)
                };
                up.send(
                    &mut rng,
                    sc.link,
                    t,
                    UpPkt {
                        seq,
                        client_ms: (t + client_epoch) as u64,
                        pos,
                        vel,
                        yaw,
                    },
                );
            }
        }

        // --- server: receive continuously, broadcast on ticks ---
        for (arrive, pkt) in up.recv_until(t) {
            timeline.observe(pkt.client_ms, arrive as u64);
            if latest.as_ref().is_none_or(|l| pkt.seq > l.seq) {
                latest = Some(pkt);
            }
        }
        if t >= next_tick {
            next_tick += tick_ms;
            tick_no += 1;
            if let Some(l) = latest.as_ref() {
                let server_ms = t as u64;
                let mut state = PlayerState {
                    player_id: PlayerId(2),
                    seq: l.seq,
                    pos: [l.pos[0] as f32, l.pos[1] as f32, l.pos[2] as f32],
                    vel: [l.vel[0] as f32, l.vel[1] as f32, l.vel[2] as f32],
                    heading: l.yaw as f32,
                    ped_model: 1,
                    ..PlayerState::default()
                };
                if pipe == Pipeline::Current {
                    let age = relay_age_ms(&timeline, l.client_ms, server_ms).unwrap_or(0);
                    state = resample_player_state(&state, age);
                    // Heading follows the yaw rate on the same timeline (car case).
                    if car {
                        state.heading += (0.35 * age as f64 / 1000.0) as f32;
                    }
                }
                let key = (state.pos[0], state.pos[1], state.vel[0], state.heading);
                let dirty = last_broadcast.is_none_or(|p| {
                    let d = (key.0 - p.0).powi(2) + (key.1 - p.1).powi(2);
                    d > 2.5e-7 || (key.2 - p.2).abs() > 1e-3 || (key.3 - p.3).abs() > 1e-3
                });
                if dirty || tick_no.is_multiple_of(15) {
                    last_broadcast = Some(key);
                    down.send(
                        &mut rng,
                        sc.link,
                        t,
                        DownPkt {
                            server_ms,
                            pos: state.pos,
                            vel: state.vel,
                            yaw: state.heading,
                        },
                    );
                }
            }
        }

        // --- receiver render frame ---
        if t >= next_rframe {
            next_rframe = t + (1000.0 / sc.receiver_fps) * (0.9 + 0.2 * viewer_rng.unit());
            let local_ms = t as u64;
            let poll_gap_ms = last_poll_ms.map_or(0, |p| local_ms.saturating_sub(p));
            last_poll_ms = Some(local_ms);
            for (rseq, (arrival, pkt)) in (rp.last_seq + 1..).zip(down.recv_until(t)) {
                on_arrival(arrival, &pkt);
                // Frame-quantized arrival: the game sees packets on its frame tick.
                let off = local_ms as i64 - pkt.server_ms as i64;
                ema_offset = Some(match ema_offset {
                    None => off,
                    Some(prev) if (off - prev).abs() > 2000 => off,
                    Some(prev) => prev + (off - prev) / 8,
                });
                if pipe == Pipeline::Current {
                    clock.observe_polled(local_ms, pkt.server_ms, poll_gap_ms);
                } else {
                    clock.observe(local_ms, pkt.server_ms);
                }
                let st = PlayerState {
                    player_id: PlayerId(2),
                    seq: rseq,
                    pos: pkt.pos,
                    vel: pkt.vel,
                    heading: pkt.yaw,
                    ped_model: 1,
                    ..PlayerState::default()
                };
                rp.push_snapshot_with_server_time(st, local_ms, pkt.server_ms);
                if latest_veh
                    .as_ref()
                    .is_none_or(|l| pkt.server_ms > l.server_ms)
                {
                    latest_veh = Some(pkt);
                }
            }
            let now_inst = recv_epoch + Duration::from_millis(local_ms);
            if car {
                if let Some(v) = latest_veh.as_ref() {
                    let q = yaw_quat(v.yaw as f64);
                    let pose = match pipe {
                        Pipeline::Legacy => {
                            veh.push(now_inst, v.pos, q, v.vel, [0.0; 3], 0.0);
                            veh.sample(now_inst)
                        }
                        Pipeline::Current => {
                            let server_at = recv_epoch + Duration::from_millis(v.server_ms);
                            veh.push_server_sample(
                                server_at,
                                v.pos,
                                q,
                                v.vel,
                                [0.0, 0.0, 0.35],
                                0.0,
                                Duration::from_millis(tick_ms as u64),
                            );
                            clock.render_ms(local_ms).and_then(|r| {
                                veh.sample_at(recv_epoch + Duration::from_millis(r), 0.0)
                            })
                        }
                    };
                    if let Some(p) = pose {
                        rendered.push((
                            t,
                            [p.pos[0] as f64, p.pos[1] as f64, p.pos[2] as f64],
                            yaw_of(p.rot_quat),
                        ));
                    }
                }
            } else {
                let sample = match pipe {
                    Pipeline::Legacy => ema_offset.and_then(|off| {
                        let server_now = (local_ms as i64 - off).max(0) as u64;
                        rp.sample_server_timeline(server_now)
                    }),
                    Pipeline::Current => clock
                        .render_ms(local_ms)
                        .and_then(|r| rp.sample_at_server_time(r)),
                };
                if let Some(s) = sample {
                    rendered.push((
                        t,
                        [s.pos[0] as f64, s.pos[1] as f64, s.pos[2] as f64],
                        s.heading as f64,
                    ));
                }
            }
        }
        t += 0.25;
    }
    rendered
}

fn measure(frames: &[(f64, [f64; 3], f64)], car: bool) -> Metrics {
    let mut m = Metrics::default();
    // Steady window: straight sprint (ped) or the whole turn after warm-up (car).
    let (w0, w1) = if car {
        (2_000.0, 11_000.0)
    } else {
        (2_500.0, 5_800.0)
    };
    let true_speed = if car { 28.0 } else { 5.5 };
    let mut speeds = Vec::new();
    let mut lat = Vec::new();
    let mut frozen = 0u32;
    let mut turning_frames = 0u32;
    let wrap = |a: f64| {
        (a + std::f64::consts::PI).rem_euclid(std::f64::consts::TAU) - std::f64::consts::PI
    };
    let mut yaw_unwrapped = frames.first().map_or(0.0, |f| f.2);
    for w in frames.windows(2) {
        let (t0, p0, y0) = w[0];
        let (t1, p1, y1) = w[1];
        yaw_unwrapped += wrap(y1 - y0);
        let dt = (t1 - t0) / 1000.0;
        if dt <= 0.0 {
            continue;
        }
        let d = [p1[0] - p0[0], p1[1] - p0[1], p1[2] - p0[2]];
        let step = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
        if step > 0.5 + true_speed * dt {
            m.jumps_over_0_5m += 1;
        }
        if t1 < w0 || t1 > w1 {
            continue;
        }
        speeds.push(step / dt);
        // Direction of travel from ground truth heading at this point.
        let dir = if car {
            [y1.cos(), y1.sin()]
        } else {
            [1.0, 0.0]
        };
        if d[0] * dir[0] + d[1] * dir[1] < -0.001 {
            m.back_steps += 1;
        }
        if car {
            turning_frames += 1;
            let dy = wrap(y1 - y0).abs().to_degrees();
            let expected = (0.35 * dt).to_degrees();
            m.yaw_step_max_deg = m.yaw_step_max_deg.max((dy - expected).abs());
            if dy < 1e-4 {
                frozen += 1;
            }
            // Latency: rendered yaw lags truth yaw (0.35 rad/s).
            lat.push((t1 / 1000.0 - yaw_unwrapped / 0.35) * 1000.0);
        } else {
            lat.push((t1 / 1000.0 - (p1[0] / 5.5 + 1.0)) * 1000.0);
        }
    }
    let n = speeds.len().max(1) as f64;
    let mean = speeds.iter().sum::<f64>() / n;
    let var = speeds.iter().map(|s| (s - mean).powi(2)).sum::<f64>() / n;
    m.speed_cv_pct = var.sqrt() / mean.max(1e-6) * 100.0;
    m.worst_speed_ratio = speeds
        .iter()
        .map(|s| (s / true_speed - 1.0).abs())
        .fold(0.0, f64::max);
    m.mean_latency_ms = lat.iter().sum::<f64>() / lat.len().max(1) as f64;
    m.yaw_frozen_frames_pct = f64::from(frozen) / f64::from(turning_frames.max(1)) * 100.0;
    m
}

#[test]
fn viewer_fps_does_not_change_the_relay_stream() {
    let received = |receiver_fps| {
        let sc = Scenario {
            link: ROUGH,
            sender_fps: 60.0,
            receiver_fps,
            seed: 0x9e37_79b9_7f4a_7c15,
        };
        let mut packets = Vec::new();
        run_observed(&sc, Pipeline::Current, false, |arrival, packet| {
            // Exclude the final frame: the slower viewer may still have packets in flight.
            if arrival < 11_900.0 {
                packets.push((arrival, packet.server_ms, packet.pos, packet.vel));
            }
        });
        packets
    };
    let slow = received(30.0);
    let fast = received(60.0);
    assert!(!slow.is_empty());
    assert_eq!(slow.len(), fast.len(), "delivered packet counts");
    for (a, b) in slow.iter().zip(&fast) {
        assert_eq!(a, b, "arrival time or payload changed with viewer FPS");
    }
}

fn scenarios() -> Vec<Scenario> {
    let mut v = Vec::new();
    for (i, link) in [LAN, WAN, ROUGH].into_iter().enumerate() {
        for (j, fps) in [37.0, 60.0].into_iter().enumerate() {
            v.push(Scenario {
                link,
                sender_fps: fps,
                receiver_fps: 60.0,
                seed: 0x9e37_79b9_7f4a_7c15 ^ ((i * 7 + j) as u64 + 1),
            });
        }
        // A viewer on a slow PC: the game reads the socket once per 60 ms frame.
        v.push(Scenario {
            link,
            sender_fps: 60.0,
            receiver_fps: 17.0,
            seed: 0x9e37_79b9_7f4a_7c15 ^ (i as u64 * 7 + 5),
        });
    }
    v
}

#[test]
fn netfeel_remote_ped_and_car_smoothness_table() {
    let mut worst_cur_ped = Metrics::default();
    let mut worst_cur_car = Metrics::default();
    // Worst mean latency on LAN with the current pipeline: (60 FPS viewer, 17 FPS viewer).
    let mut lan_latency_ms = (0.0f64, 0.0f64);
    println!(
        "\n{:<10} {:>7} {:<7} | {:>14} {:>10} {:>9} {:>7} {:>10} | {:>10} {:>9}",
        "link",
        "fps s/r",
        "pipe",
        "kind",
        "speed CV%",
        "worst |v|",
        "back",
        "jumps>.5m",
        "latency",
        "yaw step"
    );
    for sc in scenarios() {
        for pipe in [Pipeline::Legacy, Pipeline::Current] {
            for car in [false, true] {
                let frames = run(&sc, pipe, car);
                // `NETFEEL_SIM_TRACE=<dir>` writes each rendered path as CSV for graphs.
                if let Some(dir) = std::env::var_os("NETFEEL_SIM_TRACE") {
                    let viewer = if sc.receiver_fps < 60.0 {
                        format!("_r{}", sc.receiver_fps)
                    } else {
                        String::new()
                    };
                    let path = std::path::Path::new(&dir).join(format!(
                        "{}_{}fps{viewer}_{pipe:?}_{}.csv",
                        sc.link.name,
                        sc.sender_fps,
                        if car { "car" } else { "ped" }
                    ));
                    let csv: String = std::iter::once("t_ms,x,y,z,yaw\n".to_owned())
                        .chain(frames.iter().map(|(t, p, y)| {
                            format!("{t:.3},{:.4},{:.4},{:.4},{y:.6}\n", p[0], p[1], p[2])
                        }))
                        .collect();
                    std::fs::write(&path, csv).expect("write sim trace");
                }
                let m = measure(&frames, car);
                println!(
                    "{:<10} {:>7} {:<7} | {:>14} {:>10.1} {:>8.0}% {:>7} {:>10} | {:>8.0}ms {:>7.2}deg",
                    sc.link.name,
                    format!("{}/{}", sc.sender_fps, sc.receiver_fps),
                    format!("{pipe:?}"),
                    if car { "car 28 m/s" } else { "ped sprint" },
                    m.speed_cv_pct,
                    m.worst_speed_ratio * 100.0,
                    m.back_steps,
                    m.jumps_over_0_5m,
                    m.mean_latency_ms,
                    m.yaw_step_max_deg,
                );
                if pipe == Pipeline::Current && sc.link.name == LAN.name {
                    let slot = if sc.receiver_fps < 60.0 {
                        &mut lan_latency_ms.1
                    } else {
                        &mut lan_latency_ms.0
                    };
                    *slot = slot.max(m.mean_latency_ms);
                }
                if pipe == Pipeline::Current && sc.link.name != ROUGH.name {
                    let w = if car {
                        &mut worst_cur_car
                    } else {
                        &mut worst_cur_ped
                    };
                    w.speed_cv_pct = w.speed_cv_pct.max(m.speed_cv_pct);
                    w.back_steps = w.back_steps.max(m.back_steps);
                    w.jumps_over_0_5m = w.jumps_over_0_5m.max(m.jumps_over_0_5m);
                    w.yaw_step_max_deg = w.yaw_step_max_deg.max(m.yaw_step_max_deg);
                }
            }
        }
    }
    // Regression gates for LAN and normal WAN with the current pipeline.
    assert!(
        worst_cur_ped.speed_cv_pct < 8.0,
        "ped speed CV {:?}",
        worst_cur_ped
    );
    assert_eq!(
        worst_cur_ped.back_steps, 0,
        "ped back steps {:?}",
        worst_cur_ped
    );
    assert_eq!(
        worst_cur_ped.jumps_over_0_5m, 0,
        "ped jumps {:?}",
        worst_cur_ped
    );
    assert!(
        worst_cur_car.speed_cv_pct < 5.0,
        "car speed CV {:?}",
        worst_cur_car
    );
    assert_eq!(
        worst_cur_car.back_steps, 0,
        "car back steps {:?}",
        worst_cur_car
    );
    assert!(
        worst_cur_car.yaw_step_max_deg < 1.0,
        "car yaw steps {:?}",
        worst_cur_car
    );
    // Reading the socket once per slow frame is not network jitter: a 17 FPS viewer must not
    // buffer much more than a 60 FPS one (164 ms vs 101 ms before polling was discounted).
    assert!(
        lan_latency_ms.1 < lan_latency_ms.0 + 25.0,
        "17 FPS viewer latency {:.0} ms vs {:.0} ms at 60 FPS",
        lan_latency_ms.1,
        lan_latency_ms.0
    );
}

// ---------------------------------------------------------------------------------------------
// T-024 (Sync #11): PerPlayerRenderClocks end-to-end mixed-ping & equal-ping netfeel_sim replay
// ---------------------------------------------------------------------------------------------

const MIXED_20MS: Link = Link {
    name: "20ms",
    one_way_ms: 10.0,
    jitter_ms: 4.0,
    loss: 0.0,
};

const MIXED_180MS: Link = Link {
    name: "180ms",
    one_way_ms: 90.0,
    jitter_ms: 30.0,
    loss: 0.02,
};

/// Runs the real end-to-end `netfeel_sim` pipeline (sender -> uplink -> 25 Hz server relay ->
/// downlink -> receiver) with TWO simultaneous remote peers (20 ms + 180 ms) through either the
/// shared `RenderClock` (BEFORE) or `PerPlayerRenderClocks` (AFTER), for both ped and car.
fn run_mixed_ping_netfeel(
    use_per_player: bool,
    car: bool,
) -> (Vec<(f64, [f64; 3], f64)>, Vec<(f64, [f64; 3], f64)>) {
    let mut rng_a = Rng(0x2026_1111_0000_0001 ^ u64::from(car));
    let mut rng_b = Rng(0x2026_1111_0000_0002 ^ u64::from(car));
    let mut viewer_rng = Rng(0x2026_1111_0000_0003 ^ u64::from(car));

    let mut up_a: Pipe<UpPkt> = Pipe::new();
    let mut up_b: Pipe<UpPkt> = Pipe::new();
    let mut down_a: Pipe<DownPkt> = Pipe::new();
    let mut down_b: Pipe<DownPkt> = Pipe::new();

    let end_ms = 12_000.0;
    let tick_ms = 40.0;
    let client_epoch = 7_000.0;

    let (mut next_frame_a, mut last_send_a, mut seq_a) = (0.0, -1e9, 0u32);
    let (mut next_frame_b, mut last_send_b, mut seq_b) = (0.0, -1e9, 0u32);
    let mut next_tick = 3.0;
    let mut tick_no = 0u64;

    let mut latest_a: Option<UpPkt> = None;
    let mut latest_b: Option<UpPkt> = None;
    let mut tl_a = SenderTimeline::new();
    let mut tl_b = SenderTimeline::new();

    let pid_a = PlayerId(1);
    let pid_b = PlayerId(2);
    let vid_a = NetEntityId(10);
    let vid_b = NetEntityId(20);

    let recv_epoch = Instant::now();
    let mut next_rframe = 5.0;
    let mut peers = BTreeMap::new();
    let mut rp_a = RemotePlayer::new(pid_a, "peer_20ms", 1);
    let mut rp_b = RemotePlayer::new(pid_b, "peer_180ms", 1);
    rp_a.set_snapshot_interval_ms(40);
    rp_b.set_snapshot_interval_ms(40);
    peers.insert(pid_a, rp_a);
    peers.insert(pid_b, rp_b);

    let mut shared_clock = RenderClock::new(tick_ms as f32);
    let mut peer_clocks = PerPlayerRenderClocks::new(tick_ms as f32);
    let mut last_poll_ms: Option<u64> = None;

    let mut veh_buf_a = VehicleInterpBuffer::new(yaw_quat(0.0));
    let mut veh_buf_b = VehicleInterpBuffer::new(yaw_quat(0.0));
    let mut latest_veh_a: Option<DownPkt> = None;
    let mut latest_veh_b: Option<DownPkt> = None;
    let mut veh_tick_a = 0u32;
    let mut veh_tick_b = 0u32;
    let mut out_a = Vec::new();
    let mut out_b = Vec::new();

    let mut t = 0.0_f64;
    while t < end_ms {
        // Senders at 60 FPS on their respective links.
        if t >= next_frame_a {
            next_frame_a = t + (1000.0 / 60.0) * (0.9 + 0.2 * rng_a.unit());
            if t - last_send_a >= 33.0 {
                last_send_a = t;
                seq_a += 1;
                let secs = t / 1000.0;
                let (pos, vel, yaw) = if car {
                    car_truth(secs)
                } else {
                    let (p, v) = ped_truth(secs);
                    (p, v, 0.0)
                };
                up_a.send(
                    &mut rng_a,
                    MIXED_20MS,
                    t,
                    UpPkt {
                        seq: seq_a,
                        client_ms: (t + client_epoch) as u64,
                        pos,
                        vel,
                        yaw,
                    },
                );
            }
        }
        if t >= next_frame_b {
            next_frame_b = t + (1000.0 / 60.0) * (0.9 + 0.2 * rng_b.unit());
            if t - last_send_b >= 33.0 {
                last_send_b = t;
                seq_b += 1;
                let secs = t / 1000.0;
                let (pos, vel, yaw) = if car {
                    car_truth(secs)
                } else {
                    let (p, v) = ped_truth(secs);
                    (p, v, 0.0)
                };
                up_b.send(
                    &mut rng_b,
                    MIXED_180MS,
                    t,
                    UpPkt {
                        seq: seq_b,
                        client_ms: (t + client_epoch) as u64,
                        pos,
                        vel,
                        yaw,
                    },
                );
            }
        }

        // Server receives & relays at 25 Hz on each peer's downlink.
        for (arrive, pkt) in up_a.recv_until(t) {
            tl_a.observe(pkt.client_ms, arrive as u64);
            if latest_a.as_ref().is_none_or(|l| pkt.seq > l.seq) {
                latest_a = Some(pkt);
            }
        }
        for (arrive, pkt) in up_b.recv_until(t) {
            tl_b.observe(pkt.client_ms, arrive as u64);
            if latest_b.as_ref().is_none_or(|l| pkt.seq > l.seq) {
                latest_b = Some(pkt);
            }
        }
        if t >= next_tick {
            next_tick += tick_ms;
            tick_no += 1;
            let server_ms = t as u64;
            for (pid, latest, tl, down, link, rng) in [
                (pid_a, &latest_a, &tl_a, &mut down_a, MIXED_20MS, &mut rng_a),
                (
                    pid_b,
                    &latest_b,
                    &tl_b,
                    &mut down_b,
                    MIXED_180MS,
                    &mut rng_b,
                ),
            ] {
                if let Some(l) = latest.as_ref() {
                    let mut st = PlayerState {
                        player_id: pid,
                        seq: l.seq,
                        pos: [l.pos[0] as f32, l.pos[1] as f32, l.pos[2] as f32],
                        vel: [l.vel[0] as f32, l.vel[1] as f32, l.vel[2] as f32],
                        heading: l.yaw as f32,
                        ped_model: 1,
                        ..PlayerState::default()
                    };
                    let age = relay_age_ms(tl, l.client_ms, server_ms).unwrap_or(0);
                    st = resample_player_state(&st, age);
                    if car {
                        st.heading += (0.35 * age as f64 / 1000.0) as f32;
                    }
                    let _ = tick_no;
                    down.send(
                        rng,
                        link,
                        t,
                        DownPkt {
                            server_ms,
                            pos: st.pos,
                            vel: st.vel,
                            yaw: st.heading,
                        },
                    );
                }
            }
        }

        // Receiver at 60 FPS.
        if t >= next_rframe {
            next_rframe = t + (1000.0 / 60.0) * (0.9 + 0.2 * viewer_rng.unit());
            let local_ms = t as u64;
            let poll_gap_ms = last_poll_ms.map_or(0, |p| local_ms.saturating_sub(p));
            last_poll_ms = Some(local_ms);

            let mut arriving_a = Vec::new();
            let mut arriving_b = Vec::new();
            for (_arr, pkt) in down_a.recv_until(t) {
                shared_clock.observe_polled(local_ms, pkt.server_ms, poll_gap_ms);
                let rp = peers.get_mut(&pid_a).unwrap();
                let next_seq = rp.last_seq + 1;
                rp.push_snapshot_with_server_time(
                    PlayerState {
                        player_id: pid_a,
                        seq: next_seq,
                        pos: pkt.pos,
                        vel: pkt.vel,
                        heading: pkt.yaw,
                        ped_model: 1,
                        flags: if car { player_flags::IN_VEHICLE } else { 0 },
                        veh_net_id: if car { vid_a } else { NetEntityId::NONE },
                        seat_idx: if car { 0 } else { -1 },
                        ..PlayerState::default()
                    },
                    local_ms,
                    pkt.server_ms,
                );
                if latest_veh_a
                    .as_ref()
                    .is_none_or(|l| pkt.server_ms > l.server_ms)
                {
                    veh_tick_a += 1;
                    arriving_a.push((veh_tick_a, pkt.clone()));
                    latest_veh_a = Some(pkt);
                }
            }
            for (_arr, pkt) in down_b.recv_until(t) {
                shared_clock.observe_polled(local_ms, pkt.server_ms, poll_gap_ms);
                let rp = peers.get_mut(&pid_b).unwrap();
                let next_seq = rp.last_seq + 1;
                rp.push_snapshot_with_server_time(
                    PlayerState {
                        player_id: pid_b,
                        seq: next_seq,
                        pos: pkt.pos,
                        vel: pkt.vel,
                        heading: pkt.yaw,
                        ped_model: 1,
                        flags: if car { player_flags::IN_VEHICLE } else { 0 },
                        veh_net_id: if car { vid_b } else { NetEntityId::NONE },
                        seat_idx: if car { 0 } else { -1 },
                        ..PlayerState::default()
                    },
                    local_ms,
                    pkt.server_ms,
                );
                if latest_veh_b
                    .as_ref()
                    .is_none_or(|l| pkt.server_ms > l.server_ms)
                {
                    veh_tick_b += 1;
                    arriving_b.push((veh_tick_b, pkt.clone()));
                    latest_veh_b = Some(pkt);
                }
            }

            let shared_r = shared_clock.render_ms(local_ms);
            let mut vehicles = Vec::new();
            if car {
                if let Some(v) = latest_veh_a.as_ref() {
                    vehicles.push((
                        vid_a,
                        VehicleState {
                            net_id: vid_a,
                            owner: pid_a,
                            pos: v.pos,
                            rot_quat: yaw_quat(v.yaw as f64),
                            vel: v.vel,
                            ang_vel: [0.0, 0.0, 0.35],
                            seat_occupants: vec![(0, pid_a)],
                            ..VehicleState::default()
                        },
                    ));
                }
                if let Some(v) = latest_veh_b.as_ref() {
                    vehicles.push((
                        vid_b,
                        VehicleState {
                            net_id: vid_b,
                            owner: pid_b,
                            pos: v.pos,
                            rot_quat: yaw_quat(v.yaw as f64),
                            vel: v.vel,
                            ang_vel: [0.0, 0.0, 0.35],
                            seat_occupants: vec![(0, pid_b)],
                            ..VehicleState::default()
                        },
                    ));
                }
            }

            if use_per_player {
                let mut ped_samples = BTreeMap::new();
                peer_clocks.sample_peers_with_vehicles_at_ms(
                    local_ms,
                    shared_r,
                    &peers,
                    &vehicles,
                    |pid, ist, _rp, _r| {
                        ped_samples.insert(pid, ist);
                    },
                );
                if car {
                    for (vid, buf, arriving, latest, out) in [
                        (
                            vid_a,
                            &mut veh_buf_a,
                            &arriving_a,
                            &latest_veh_a,
                            &mut out_a,
                        ),
                        (
                            vid_b,
                            &mut veh_buf_b,
                            &arriving_b,
                            &latest_veh_b,
                            &mut out_b,
                        ),
                    ] {
                        if let Some((_, veh_st)) = vehicles.iter().find(|(id, _)| *id == vid)
                            && let Some(r_ms) = peer_clocks.resolve_vehicle_render_ms(veh_st, shared_r)
                            && let Some(v) = latest.as_ref()
                        {
                            let to_motion = |tk: u32, p: &DownPkt| VehicleMotion {
                                stamp: VehicleStamp {
                                    server_ms: p.server_ms,
                                    tick: tk,
                                },
                                pos: p.pos,
                                rot_quat: yaw_quat(p.yaw as f64),
                                vel: p.vel,
                                ang_vel: [0.0, 0.0, 0.35],
                                steer_angle: 0.0,
                            };
                            let (earlier, last) = if let Some((last_pkt, prev)) = arriving.split_last() {
                                (
                                    prev.iter().map(|(tk, p)| to_motion(*tk, p)).collect::<Vec<_>>(),
                                    to_motion(last_pkt.0, &last_pkt.1),
                                )
                            } else {
                                let tk = if vid == vid_a { veh_tick_a } else { veh_tick_b };
                                (Vec::new(), to_motion(tk, v))
                            };
                            if let Some(p) =
                                buf.sample_motion(recv_epoch, &earlier, last, r_ms, tick_ms as u64)
                            {
                                out.push((
                                    t,
                                    [p.pos[0] as f64, p.pos[1] as f64, p.pos[2] as f64],
                                    yaw_of(p.rot_quat),
                                ));
                            }
                        }
                    }
                } else {
                    if let Some(s) = ped_samples.get(&pid_a) {
                        out_a.push((t, [s.pos[0] as f64, s.pos[1] as f64, s.pos[2] as f64], s.heading as f64));
                    }
                    if let Some(s) = ped_samples.get(&pid_b) {
                        out_b.push((t, [s.pos[0] as f64, s.pos[1] as f64, s.pos[2] as f64], s.heading as f64));
                    }
                }
            } else if let Some(r_ms) = shared_r {
                if car {
                    for (buf, latest, out) in [
                        (&mut veh_buf_a, &latest_veh_a, &mut out_a),
                        (&mut veh_buf_b, &latest_veh_b, &mut out_b),
                    ] {
                        if let Some(v) = latest.as_ref() {
                            buf.push_server_sample(
                                recv_epoch + Duration::from_millis(v.server_ms),
                                v.pos,
                                yaw_quat(v.yaw as f64),
                                v.vel,
                                [0.0, 0.0, 0.35],
                                0.0,
                                Duration::from_millis(tick_ms as u64),
                            );
                            if let Some(p) = buf.sample_at(recv_epoch + Duration::from_millis(r_ms), 0.0) {
                                out.push((
                                    t,
                                    [p.pos[0] as f64, p.pos[1] as f64, p.pos[2] as f64],
                                    yaw_of(p.rot_quat),
                                ));
                            }
                        }
                    }
                } else {
                    if let Some(s) = peers[&pid_a].sample_at_server_time(r_ms) {
                        out_a.push((t, [s.pos[0] as f64, s.pos[1] as f64, s.pos[2] as f64], s.heading as f64));
                    }
                    if let Some(s) = peers[&pid_b].sample_at_server_time(r_ms) {
                        out_b.push((t, [s.pos[0] as f64, s.pos[1] as f64, s.pos[2] as f64], s.heading as f64));
                    }
                }
            }
        }
        t += 0.25;
    }
    (out_a, out_b)
}

#[test]
fn netfeel_mixed_ping_20ms_and_180ms_per_player_clocks_ped_and_car() {
    println!("\n=== netfeel_sim Mixed-Ping Replay (20 ms + 180 ms peers, ped & car, BEFORE vs AFTER) ===");
    println!(
        "{:<8} {:<10} {:<10} | {:>9} {:>9} {:>5} {:>6} {:>9} {:>8}",
        "mode", "kind", "peer", "speed CV%", "worst|v|", "back", "jumps", "latency", "yaw_step"
    );
    for car in [false, true] {
        let kind = if car { "car 28m/s" } else { "ped 5.5m/s" };
        let (b20_f, b180_f) = run_mixed_ping_netfeel(false, car);
        let (a20_f, a180_f) = run_mixed_ping_netfeel(true, car);
        let (b20, b180) = (measure(&b20_f, car), measure(&b180_f, car));
        let (a20, a180) = (measure(&a20_f, car), measure(&a180_f, car));

        for (mode, peer, m) in [
            ("BEFORE", "20 ms", &b20),
            ("BEFORE", "180 ms", &b180),
            ("AFTER", "20 ms", &a20),
            ("AFTER", "180 ms", &a180),
        ] {
            println!(
                "{:<8} {:<10} {:<10} | {:>8.2}% {:>8.1}% {:>5} {:>6} {:>7.1}ms {:>6.2}deg",
                mode,
                kind,
                peer,
                m.speed_cv_pct,
                m.worst_speed_ratio * 100.0,
                m.back_steps,
                m.jumps_over_0_5m,
                m.mean_latency_ms,
                m.yaw_step_max_deg
            );
        }

        // 20 ms peer saves > 80 ms of rendered latency on BOTH ped and car!
        assert!(
            a20.mean_latency_ms + 80.0 < b20.mean_latency_ms,
            "{kind}: AFTER 20 ms peer must save >80 ms latency: after={:.1}ms vs before={:.1}ms",
            a20.mean_latency_ms,
            b20.mean_latency_ms
        );
        assert!(
            a20.back_steps == 0 && a20.jumps_over_0_5m == 0 && a20.speed_cv_pct < 6.0,
            "{kind}: AFTER 20 ms peer smoothness regression: {a20:?}"
        );
        assert!(
            a180.back_steps == 0 && a180.jumps_over_0_5m == 0 && a180.speed_cv_pct < 8.0,
            "{kind}: AFTER 180 ms peer smoothness regression: {a180:?}"
        );
        if car {
            assert!(
                a20.yaw_step_max_deg < 1.0 && a180.yaw_step_max_deg < 1.5,
                "car yaw step regression: 20ms={:.2}deg 180ms={:.2}deg",
                a20.yaw_step_max_deg,
                a180.yaw_step_max_deg
            );
        }
    }
}

/// Runs `netfeel_sim`'s single-peer scenario through `PerPlayerRenderClocks` (for equal-ping
/// zero-regression comparison against `Pipeline::Current`'s shared `RenderClock`).
fn run_per_player_single(sc: &Scenario, car: bool) -> Vec<(f64, [f64; 3], f64)> {
    let mut rng = Rng(sc.seed);
    let mut viewer_rng = Rng(sc.seed ^ 0xd1b5_4a32_d192_ed03);
    let mut up: Pipe<UpPkt> = Pipe::new();
    let mut down: Pipe<DownPkt> = Pipe::new();
    let end_ms = 12_000.0;
    let tick_ms = 40.0;
    let client_epoch = 7_000.0;

    let (mut next_frame, mut last_send, mut seq) = (0.0, -1e9, 0u32);
    let (mut next_tick, mut tick_no) = (3.0, 0u64);
    let mut latest: Option<UpPkt> = None;
    let mut timeline = SenderTimeline::new();
    let mut last_broadcast: Option<(f32, f32, f32, f32)> = None;

    let recv_epoch = Instant::now();
    let mut next_rframe = 5.0;
    let pid = PlayerId(2);
    let vid = NetEntityId(2);
    let mut peers = BTreeMap::new();
    let mut rp = RemotePlayer::new(pid, "peer", 1);
    rp.set_snapshot_interval_ms(40);
    peers.insert(pid, rp);

    let mut peer_clocks = PerPlayerRenderClocks::new(tick_ms as f32);
    let mut veh = VehicleInterpBuffer::new(yaw_quat(0.0));
    let mut latest_veh: Option<DownPkt> = None;
    let mut rendered = Vec::new();

    let mut t = 0.0_f64;
    while t < end_ms {
        if t >= next_frame {
            let frame_dt = 1000.0 / sc.sender_fps;
            next_frame = t + frame_dt * (0.9 + 0.2 * rng.unit());
            if t - last_send >= 33.0 {
                last_send = t;
                seq += 1;
                let secs = t / 1000.0;
                let (pos, vel, yaw) = if car {
                    car_truth(secs)
                } else {
                    let (p, v) = ped_truth(secs);
                    (p, v, 0.0)
                };
                up.send(
                    &mut rng,
                    sc.link,
                    t,
                    UpPkt {
                        seq,
                        client_ms: (t + client_epoch) as u64,
                        pos,
                        vel,
                        yaw,
                    },
                );
            }
        }
        for (arrive, pkt) in up.recv_until(t) {
            timeline.observe(pkt.client_ms, arrive as u64);
            if latest.as_ref().is_none_or(|l| pkt.seq > l.seq) {
                latest = Some(pkt);
            }
        }
        if t >= next_tick {
            next_tick += tick_ms;
            tick_no += 1;
            if let Some(l) = latest.as_ref() {
                let server_ms = t as u64;
                let mut state = PlayerState {
                    player_id: pid,
                    seq: l.seq,
                    pos: [l.pos[0] as f32, l.pos[1] as f32, l.pos[2] as f32],
                    vel: [l.vel[0] as f32, l.vel[1] as f32, l.vel[2] as f32],
                    heading: l.yaw as f32,
                    ped_model: 1,
                    ..PlayerState::default()
                };
                let age = relay_age_ms(&timeline, l.client_ms, server_ms).unwrap_or(0);
                state = resample_player_state(&state, age);
                if car {
                    state.heading += (0.35 * age as f64 / 1000.0) as f32;
                }
                let key = (state.pos[0], state.pos[1], state.vel[0], state.heading);
                let dirty = last_broadcast.is_none_or(|p| {
                    let d = (key.0 - p.0).powi(2) + (key.1 - p.1).powi(2);
                    d > 2.5e-7 || (key.2 - p.2).abs() > 1e-3 || (key.3 - p.3).abs() > 1e-3
                });
                if dirty || tick_no.is_multiple_of(15) {
                    last_broadcast = Some(key);
                    down.send(
                        &mut rng,
                        sc.link,
                        t,
                        DownPkt {
                            server_ms,
                            pos: state.pos,
                            vel: state.vel,
                            yaw: state.heading,
                        },
                    );
                }
            }
        }
        if t >= next_rframe {
            next_rframe = t + (1000.0 / sc.receiver_fps) * (0.9 + 0.2 * viewer_rng.unit());
            let local_ms = t as u64;
            for (_arr, pkt) in down.recv_until(t) {
                let rp_mut = peers.get_mut(&pid).unwrap();
                let rseq = rp_mut.last_seq + 1;
                rp_mut.push_snapshot_with_server_time(
                    PlayerState {
                        player_id: pid,
                        seq: rseq,
                        pos: pkt.pos,
                        vel: pkt.vel,
                        heading: pkt.yaw,
                        ped_model: 1,
                        flags: if car { player_flags::IN_VEHICLE } else { 0 },
                        veh_net_id: if car { vid } else { NetEntityId::NONE },
                        seat_idx: if car { 0 } else { -1 },
                        ..PlayerState::default()
                    },
                    local_ms,
                    pkt.server_ms,
                );
                if latest_veh
                    .as_ref()
                    .is_none_or(|l| pkt.server_ms > l.server_ms)
                {
                    latest_veh = Some(pkt);
                }
            }
            let vehicles = if car {
                latest_veh
                    .as_ref()
                    .map(|v| {
                        vec![(
                            vid,
                            VehicleState {
                                net_id: vid,
                                owner: pid,
                                pos: v.pos,
                                rot_quat: yaw_quat(v.yaw as f64),
                                vel: v.vel,
                                ang_vel: [0.0, 0.0, 0.35],
                                seat_occupants: vec![(0, pid)],
                                ..VehicleState::default()
                            },
                        )]
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let mut ped_sample = None;
            peer_clocks.sample_peers_with_vehicles_at_ms(
                local_ms,
                None,
                &peers,
                &vehicles,
                |_pid, ist, _rp, _r| ped_sample = Some(ist),
            );
            if car {
                if let Some(v) = latest_veh.as_ref()
                    && let Some((_, veh_st)) = vehicles.first()
                    && let Some(r_ms) = peer_clocks.resolve_vehicle_render_ms(veh_st, None)
                {
                    let server_at = recv_epoch + Duration::from_millis(v.server_ms);
                    veh.push_server_sample(
                        server_at,
                        v.pos,
                        yaw_quat(v.yaw as f64),
                        v.vel,
                        [0.0, 0.0, 0.35],
                        0.0,
                        Duration::from_millis(tick_ms as u64),
                    );
                    if let Some(p) = veh.sample_at(recv_epoch + Duration::from_millis(r_ms), 0.0) {
                        rendered.push((
                            t,
                            [p.pos[0] as f64, p.pos[1] as f64, p.pos[2] as f64],
                            yaw_of(p.rot_quat),
                        ));
                    }
                }
            } else if let Some(s) = ped_sample {
                rendered.push((
                    t,
                    [s.pos[0] as f64, s.pos[1] as f64, s.pos[2] as f64],
                    s.heading as f64,
                ));
            }
        }
        t += 0.25;
    }
    rendered
}

#[test]
fn netfeel_equal_ping_per_player_clocks_zero_regression() {
    println!("\n=== netfeel_sim Equal-Ping BEFORE (RenderClock) vs AFTER (PerPlayerRenderClocks) ===");
    println!(
        "{:<10} {:>7} {:<7} | {:>10} {:>9} {:>9} {:>5} {:>6} {:>9} {:>8}",
        "link", "fps s/r", "mode", "kind", "speed CV%", "worst|v|", "back", "jumps", "latency", "yaw_step"
    );
    let mut rows = Vec::new();
    for sc in scenarios() {
        for car in [false, true] {
            let before = measure(&run(&sc, Pipeline::Current, car), car);
            let after = measure(&run_per_player_single(&sc, car), car);
            let kind = if car { "car 28m/s" } else { "ped 5.5m/s" };
            for (mode, m) in [("BEFORE", &before), ("AFTER", &after)] {
                println!(
                    "{:<10} {:>7} {:<7} | {:>10} {:>8.2}% {:>8.1}% {:>5} {:>6} {:>7.1}ms {:>6.2}deg",
                    sc.link.name,
                    format!("{}/{}", sc.sender_fps, sc.receiver_fps),
                    mode,
                    kind,
                    m.speed_cv_pct,
                    m.worst_speed_ratio * 100.0,
                    m.back_steps,
                    m.jumps_over_0_5m,
                    m.mean_latency_ms,
                    m.yaw_step_max_deg
                );
            }
            rows.push((sc.link.name, sc.sender_fps, sc.receiver_fps, car, kind, before, after));
        }
    }
    for (link_name, s_fps, r_fps, car, kind, before, after) in rows {
        assert_eq!(
            after.back_steps, 0,
            "{link_name} {s_fps}/{r_fps} {kind} back steps: {after:?}"
        );
        assert_eq!(
            after.jumps_over_0_5m, 0,
            "{link_name} {s_fps}/{r_fps} {kind} jumps: {after:?}"
        );
        assert!(
            after.speed_cv_pct <= before.speed_cv_pct + 1.0,
            "{link_name} {s_fps}/{r_fps} {kind} CV regression: after={:.2}% vs before={:.2}%",
            after.speed_cv_pct,
            before.speed_cv_pct
        );
        assert!(
            after.worst_speed_ratio <= before.worst_speed_ratio + 0.045,
            "{link_name} {s_fps}/{r_fps} {kind} worst |v| regression: after={:.1}% vs before={:.1}%",
            after.worst_speed_ratio * 100.0,
            before.worst_speed_ratio * 100.0
        );
        if car {
            assert!(
                after.yaw_step_max_deg < 1.0,
                "{link_name} {s_fps}/{r_fps} car yaw step regression: {:.2} deg",
                after.yaw_step_max_deg
            );
        }
    }
}
