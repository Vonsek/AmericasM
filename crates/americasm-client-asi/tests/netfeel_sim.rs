//! Deterministic end-to-end "net feel" simulator: sender game frames -> uplink -> 25 Hz server
//! relay -> downlink -> receiver render frames, using the real interpolation code.
//!
//! It measures how smoothly a remote player and a remote car are *rendered* on another client
//! (speed pulsing, backward steps, orientation stepping, latency) for a legacy pipeline and the
//! current one, across LAN / WAN / rough-WAN links and 37 / 60 FPS game frames.
//!
//! Run `cargo test -p americasm-client-asi --test netfeel_sim -- --nocapture` for the table.

use std::time::{Duration, Instant};

use americasm::world_sync::VehicleInterpBuffer;
use americasm_proto::{
    PlayerId, PlayerState, RemotePlayer, RenderClock, SenderTimeline, relay_age_ms,
    resample_player_state,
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
    let mut rng = Rng(sc.seed);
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
            next_rframe = t + (1000.0 / sc.receiver_fps) * (0.9 + 0.2 * rng.unit());
            let local_ms = t as u64;
            let poll_gap_ms = last_poll_ms.map_or(0, |p| local_ms.saturating_sub(p));
            last_poll_ms = Some(local_ms);
            for (rseq, (_arrive, pkt)) in (rp.last_seq + 1..).zip(down.recv_until(t)) {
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
