//! Headless live check of remote-movement feel through the real server and real UDP.
//!
//! Movers send at game-like frame cadences (54 ms for a 37 FPS client behind the 33 ms send gate,
//! 33-35 ms for faster ones) with periodic 120 ms hitches, one of them driving a car. An
//! observer, under simulated LAN / WAN / rough-WAN impairment, samples every remote at 60 FPS
//! exactly as the game client does and measures what a player would see: speed steadiness,
//! backwards steps, jumps, and how often the buffer ran dry.
//!
//! Run: `cargo test -p americasm-server --test netfeel_live -- --ignored --nocapture`

use std::collections::BTreeMap;
use std::net::{SocketAddr, UdpSocket};
use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::{
    ClientTransport, ConnectionStatus, NetEntityId, NetImpairmentConfig, PlayerId, PlayerState,
    VehicleState,
};
use americasm_server::{RateLimitPolicy, Server, ServerConfig};

const WARMUP: Duration = Duration::from_millis(2_000);
const RUN: Duration = Duration::from_millis(9_000);
const OBSERVER_FRAME: Duration = Duration::from_micros(16_667);
const CAR_MODEL: u64 = 0x56c8_a501;

/// A sender frame hitch: no state goes out for this long. The mover keeps going in real time,
/// so observers see a short slow-down and catch-up (pessimistic: a real game stalls its own
/// simulation too).
const HITCH: Duration = Duration::from_millis(120);

/// A remote that moves on a circle around the observer.
struct Mover {
    radius: f32,
    speed: f32,
    phase: f32,
    send_every: Duration,
    hitch_every: Duration,
    drives: bool,
}

impl Mover {
    fn pose(&self, t: f32) -> ([f32; 3], [f32; 3], f32) {
        let w = self.speed / self.radius;
        let a = self.phase + w * t;
        let pos = [self.radius * a.cos(), self.radius * a.sin(), 20.0];
        let vel = [-self.speed * a.sin(), self.speed * a.cos(), 0.0];
        let heading = (-vel[0]).atan2(vel[1]);
        (pos, vel, heading)
    }
}

#[derive(Default)]
struct Track {
    last: Option<[f32; 3]>,
    speeds: Vec<f32>,
    back_steps: u32,
    jumps: u32,
}

impl Track {
    fn frame(&mut self, pos: [f32; 3], true_speed: f32, dt: f32, measure: bool) {
        if let Some(prev) = self.last
            && measure
        {
            let d = [pos[0] - prev[0], pos[1] - prev[1]];
            let step = (d[0] * d[0] + d[1] * d[1]).sqrt();
            // Tangent of a CCW circle through `prev`.
            let r = (prev[0] * prev[0] + prev[1] * prev[1]).sqrt().max(1e-3);
            let tangent = [-prev[1] / r, prev[0] / r];
            if d[0] * tangent[0] + d[1] * tangent[1] < -0.01 {
                self.back_steps += 1;
            }
            if step > (true_speed * dt * 3.0).max(1.0) {
                self.jumps += 1;
            }
            self.speeds.push(step / dt);
        }
        self.last = Some(pos);
    }

    fn cv_pct(&self) -> f32 {
        let n = self.speeds.len().max(1) as f32;
        let mean = self.speeds.iter().sum::<f32>() / n;
        let var = self.speeds.iter().map(|s| (s - mean).powi(2)).sum::<f32>() / n;
        if mean > 1e-3 {
            var.sqrt() / mean * 100.0
        } else {
            0.0
        }
    }
}

struct Report {
    name: &'static str,
    ped_cv_pct: f32,
    ped_back_steps: u32,
    ped_jumps: u32,
    car_stamp_speed_cv_pct: f32,
    extrapolated_pct: f32,
    max_extrapolation_ms: u32,
    render_delay_ms: f32,
    jitter_ms: f32,
    clock_snaps: u32,
    snapbacks: u32,
    loss_pct: f32,
    rtt_ms: u32,
}

fn run_scenario(name: &'static str, impair: Option<NetImpairmentConfig>) -> Report {
    let mut server = Server::bind(ServerConfig {
        name: format!("netfeel {name}"),
        bind: "127.0.0.1:0".to_owned(),
        max_players: 16,
        rate_limit: RateLimitPolicy {
            handshake_burst: 64.0,
            handshakes_per_sec: 64.0,
            ..RateLimitPolicy::default()
        },
        ..ServerConfig::default()
    })
    .expect("bind server");
    let addr = server.local_addr().to_string();

    let movers = [
        Mover {
            radius: 25.0,
            speed: 1.6,
            phase: 0.0,
            send_every: Duration::from_millis(54),
            hitch_every: Duration::from_millis(2_300),
            drives: false,
        },
        Mover {
            radius: 30.0,
            speed: 5.5,
            phase: 1.0,
            send_every: Duration::from_millis(33),
            hitch_every: Duration::from_millis(3_100),
            drives: false,
        },
        Mover {
            radius: 35.0,
            speed: 7.0,
            phase: 2.0,
            send_every: Duration::from_millis(35),
            hitch_every: Duration::from_millis(2_700),
            drives: false,
        },
        Mover {
            radius: 55.0,
            speed: 20.0,
            phase: 3.0,
            send_every: Duration::from_millis(54),
            hitch_every: Duration::from_millis(2_900),
            drives: true,
        },
    ];
    let mut senders: Vec<ClientTransport> = movers.iter().map(|_| ClientTransport::new()).collect();
    for (i, c) in senders.iter_mut().enumerate() {
        // The movers sit behind the same kind of link as the observer.
        c.set_impairment(impair);
        c.connect(&addr, format!("Mover{i}"), 0x1000 + i as u64)
            .expect("connect mover");
    }
    let mut observer = ClientTransport::new();
    observer.set_impairment(impair);
    observer
        .connect(&addr, "Observer", 0x2000)
        .expect("connect observer");

    let connect_deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < connect_deadline {
        server.step(Instant::now());
        for c in senders.iter_mut().chain(std::iter::once(&mut observer)) {
            let _ = c.poll();
        }
        if senders
            .iter()
            .chain(std::iter::once(&observer))
            .all(|c| c.status() == ConnectionStatus::Connected)
        {
            break;
        }
        thread::sleep(Duration::from_millis(3));
    }
    assert_eq!(
        observer.status(),
        ConnectionStatus::Connected,
        "{name}: observer did not connect"
    );
    let ids: Vec<PlayerId> = senders
        .iter()
        .map(|c| c.local_player_id().expect("mover id"))
        .collect();

    let start = Instant::now();
    let mut next_send: Vec<Instant> = vec![start; movers.len()];
    let mut hitch_until: Vec<Instant> = vec![start; movers.len()];
    let mut next_hitch: Vec<Instant> = movers.iter().map(|m| start + m.hitch_every).collect();
    let mut car_id = NetEntityId::NONE;
    let mut next_frame = start;
    let mut last_frame = start;
    let mut tracks: BTreeMap<PlayerId, Track> = BTreeMap::new();
    let mut car_last: Option<(u64, [f32; 3])> = None;
    let mut car_speeds: Vec<f32> = Vec::new();
    let mut loss_samples: Vec<f32> = Vec::new();
    let mut snapbacks = 0u32;
    let mut observer_seq_sent = start;
    let _ = observer.take_interp_stats();

    while start.elapsed() < WARMUP + RUN {
        let now = Instant::now();
        let t = now.saturating_duration_since(start).as_secs_f32();
        for (i, m) in movers.iter().enumerate() {
            if now >= next_hitch[i] {
                next_hitch[i] += m.hitch_every;
                hitch_until[i] = now + HITCH;
            }
            if now < next_send[i] || now < hitch_until[i] {
                continue;
            }
            next_send[i] = now + m.send_every;
            let (pos, vel, heading) = m.pose(t);
            let c = &mut senders[i];
            if m.drives {
                if car_id == NetEntityId::NONE {
                    car_id = server
                        .entity_authority()
                        .vehicles_slice()
                        .iter()
                        .find(|v| v.owner == ids[i] && v.model == CAR_MODEL)
                        .map_or(NetEntityId::NONE, |v| v.net_id);
                }
                let half = heading * 0.5;
                let _ = c.send_vehicle_state(&VehicleState {
                    net_id: car_id,
                    owner: ids[i],
                    model: CAR_MODEL,
                    pos,
                    rot_quat: [0.0, 0.0, half.sin(), half.cos()],
                    vel,
                    ang_vel: [0.0, 0.0, m.speed / m.radius],
                    ..VehicleState::default()
                });
                let _ = c.send_local_state(&PlayerState {
                    pos,
                    vel,
                    heading,
                    ped_model: 0x1000 + i as u64,
                    veh_model: CAR_MODEL,
                    veh_net_id: car_id,
                    veh_pos: pos,
                    veh_heading: heading,
                    seat_idx: 0,
                    ..PlayerState::default()
                });
            } else {
                let _ = c.send_local_state(&PlayerState {
                    pos,
                    vel,
                    heading,
                    ped_model: 0x1000 + i as u64,
                    ..PlayerState::default()
                });
            }
        }
        if now.saturating_duration_since(observer_seq_sent) >= Duration::from_millis(100) {
            observer_seq_sent = now;
            let _ = observer.send_local_state(&PlayerState {
                pos: [0.0, 0.0, 20.0],
                ped_model: 0x2000,
                ..PlayerState::default()
            });
        }

        server.step(Instant::now());
        for c in &mut senders {
            let _ = c.poll();
            snapbacks += c.drain_force_teleports().len() as u32;
        }
        let _ = observer.poll();

        if now >= next_frame {
            next_frame += OBSERVER_FRAME;
            let measure = now.saturating_duration_since(start) >= WARMUP;
            if !measure {
                let _ = observer.take_interp_stats();
            }
            // Time the frame at the sampling call itself: the server step and polls above take
            // a variable couple of ms in a debug build, which would otherwise read as speed noise.
            let frame_at = Instant::now();
            let sampled = observer.sample_remote_players();
            let dt = frame_at
                .saturating_duration_since(last_frame)
                .as_secs_f32()
                .max(1e-3);
            last_frame = frame_at;
            if measure {
                loss_samples.push(observer.packet_loss_pct());
            }
            for (id, st) in sampled {
                let Some(idx) = ids.iter().position(|&m| m == id) else {
                    continue;
                };
                if movers[idx].drives {
                    continue;
                }
                tracks
                    .entry(id)
                    .or_default()
                    .frame(st.pos, movers[idx].speed, dt, measure);
            }
            if car_id != NetEntityId::NONE
                && let (Some(ms), Some(v)) = (
                    observer.vehicle_server_time_ms(car_id),
                    observer.vehicles().get(&car_id),
                )
                && car_last.is_none_or(|(last_ms, _)| ms > last_ms)
            {
                if let Some((last_ms, last_pos)) = car_last
                    && measure
                {
                    let d = [v.pos[0] - last_pos[0], v.pos[1] - last_pos[1]];
                    car_speeds.push(
                        (d[0] * d[0] + d[1] * d[1]).sqrt() / ((ms - last_ms) as f32 / 1000.0),
                    );
                }
                car_last = Some((ms, v.pos));
            }
        }
        thread::sleep(Duration::from_millis(1));
    }

    let stats = observer.take_interp_stats();
    let clock = observer.render_clock();
    let all = |f: &dyn Fn(&Track) -> u32| tracks.values().map(f).sum::<u32>();
    let car_mean = car_speeds.iter().sum::<f32>() / car_speeds.len().max(1) as f32;
    let car_cv = (car_speeds
        .iter()
        .map(|s| (s - car_mean).powi(2))
        .sum::<f32>()
        / car_speeds.len().max(1) as f32)
        .sqrt()
        / car_mean.max(1e-3)
        * 100.0;
    assert_eq!(
        tracks.len(),
        3,
        "{name}: observer must see all walking movers"
    );
    assert!(
        car_speeds.len() > 50,
        "{name}: car snapshots missing ({})",
        car_speeds.len()
    );
    Report {
        name,
        ped_cv_pct: tracks.values().map(Track::cv_pct).fold(0.0, f32::max),
        ped_back_steps: all(&|t| t.back_steps),
        ped_jumps: all(&|t| t.jumps),
        car_stamp_speed_cv_pct: car_cv,
        extrapolated_pct: stats.extrapolated as f32 / stats.samples.max(1) as f32 * 100.0,
        max_extrapolation_ms: stats.max_extrapolation_ms,
        render_delay_ms: clock.delay_ms(),
        jitter_ms: clock.jitter_ms(),
        clock_snaps: clock.snap_count(),
        snapbacks,
        loss_pct: loss_samples.iter().sum::<f32>() / loss_samples.len().max(1) as f32,
        rtt_ms: observer.rtt_ms(),
    }
}

#[test]
#[ignore = "real-time soak (~35 s); run with --ignored --nocapture"]
fn netfeel_live_remote_movement_under_lan_wan_and_rough_links() {
    let wan = |rtt_ms, jitter_ms, loss_pct| NetImpairmentConfig {
        rtt_ms,
        jitter_ms,
        loss_pct,
        ..NetImpairmentConfig::default()
    };
    let reports = [
        run_scenario("lan", None),
        run_scenario("wan", Some(wan(60, 8, 0.5))),
        run_scenario("rough", Some(wan(120, 35, 3.0))),
    ];
    println!(
        "{:<6} {:>8} {:>5} {:>5} {:>8} {:>7} {:>7} {:>7} {:>7} {:>5} {:>6} {:>5} {:>6}",
        "link",
        "pedCV%",
        "back",
        "jump",
        "carCV%",
        "extr%",
        "maxExt",
        "delay",
        "jitter",
        "snap",
        "loss%",
        "rtt",
        "sback"
    );
    for r in &reports {
        println!(
            "{:<6} {:>8.1} {:>5} {:>5} {:>8.1} {:>7.1} {:>7} {:>7.1} {:>7.1} {:>5} {:>6.1} {:>5} {:>6}",
            r.name,
            r.ped_cv_pct,
            r.ped_back_steps,
            r.ped_jumps,
            r.car_stamp_speed_cv_pct,
            r.extrapolated_pct,
            r.max_extrapolation_ms,
            r.render_delay_ms,
            r.jitter_ms,
            r.clock_snaps,
            r.loss_pct,
            r.rtt_ms,
            r.snapbacks
        );
    }
    for r in &reports {
        assert_eq!(r.ped_jumps, 0, "{}: remote players jumped", r.name);
        assert_eq!(
            r.ped_back_steps, 0,
            "{}: remote players stepped backwards",
            r.name
        );
        assert_eq!(r.clock_snaps, 0, "{}: render clock snapped", r.name);
        assert_eq!(r.snapbacks, 0, "{}: server snapped a mover back", r.name);
    }
    // With `HITCH = 0` every link measures about 3 %; the hitches account for the rest.
    for r in &reports[..2] {
        assert!(
            r.ped_cv_pct < 15.0,
            "{}: walking speed pulses ({:.1} %)",
            r.name,
            r.ped_cv_pct
        );
        assert!(
            r.car_stamp_speed_cv_pct < 15.0,
            "{}: car speed pulses",
            r.name
        );
    }
}

/// Forwards one client's UDP traffic to the server and counts what the client receives.
struct CountingRelay {
    front: UdpSocket,
    back: UdpSocket,
    client: Option<SocketAddr>,
    down_bytes: u64,
    down_packets: u64,
}

impl CountingRelay {
    fn new(server: SocketAddr) -> Self {
        let front = UdpSocket::bind("127.0.0.1:0").expect("relay front");
        let back = UdpSocket::bind("127.0.0.1:0").expect("relay back");
        back.connect(server).expect("relay connect");
        front.set_nonblocking(true).unwrap();
        back.set_nonblocking(true).unwrap();
        Self {
            front,
            back,
            client: None,
            down_bytes: 0,
            down_packets: 0,
        }
    }

    fn addr(&self) -> String {
        self.front.local_addr().unwrap().to_string()
    }

    fn pump(&mut self) {
        let mut buf = [0u8; 2048];
        while let Ok((n, from)) = self.front.recv_from(&mut buf) {
            self.client = Some(from);
            let _ = self.back.send(&buf[..n]);
        }
        while let Ok(n) = self.back.recv(&mut buf) {
            if let Some(to) = self.client {
                self.down_bytes += n as u64;
                self.down_packets += 1;
                let _ = self.front.send_to(&buf[..n], to);
            }
        }
    }
}

/// Downstream cost for one viewer of a busy server: 24 players moving (half of them at a 54 ms
/// send cadence, half at 33 ms) and 16 standing still with sensor-noise velocity.
#[test]
#[ignore = "real-time bandwidth measurement (~10 s); run with --ignored --nocapture"]
fn netfeel_viewer_bandwidth_with_40_players() {
    const MOVING: usize = 24;
    const STANDING: usize = 16;
    let mut server = Server::bind(ServerConfig {
        name: "netfeel bandwidth".to_owned(),
        bind: "127.0.0.1:0".to_owned(),
        max_players: 64,
        rate_limit: RateLimitPolicy {
            handshake_burst: 128.0,
            handshakes_per_sec: 128.0,
            ..RateLimitPolicy::default()
        },
        ..ServerConfig::default()
    })
    .expect("bind server");
    let addr = server.local_addr().to_string();
    let mut relay = CountingRelay::new(server.local_addr());
    let mut players: Vec<ClientTransport> = (0..MOVING + STANDING)
        .map(|_| ClientTransport::new())
        .collect();
    for (i, c) in players.iter_mut().enumerate() {
        c.connect(&addr, format!("P{i:02}"), 0x1000 + i as u64)
            .expect("connect player");
    }
    let mut viewer = ClientTransport::new();
    viewer
        .connect(&relay.addr(), "Viewer", 0x2000)
        .expect("connect viewer");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        server.step(Instant::now());
        relay.pump();
        for c in players.iter_mut().chain(std::iter::once(&mut viewer)) {
            let _ = c.poll();
        }
        relay.pump();
        if players
            .iter()
            .chain(std::iter::once(&viewer))
            .all(|c| c.status() == ConnectionStatus::Connected)
        {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(viewer.status(), ConnectionStatus::Connected);

    let start = Instant::now();
    let mut next_send = vec![start; players.len()];
    let mut rng = 0x2545_f491_4f6c_dd1du64;
    let mut noise = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        ((rng >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
    };
    let warmup = Duration::from_secs(2);
    let run = Duration::from_secs(6);
    let mut counted_from: Option<(u64, u64)> = None;
    while start.elapsed() < warmup + run {
        let now = Instant::now();
        let t = now.saturating_duration_since(start).as_secs_f32();
        for (i, c) in players.iter_mut().enumerate() {
            if now < next_send[i] {
                continue;
            }
            let moving = i < MOVING;
            next_send[i] = now + Duration::from_millis(if moving && i % 2 == 0 { 54 } else { 33 });
            let r = 10.0 + i as f32;
            let a = i as f32 + if moving { 3.0 / r * t } else { 0.0 };
            let (vel, heading) = if moving {
                ([-3.0 * a.sin(), 3.0 * a.cos(), 0.0], a)
            } else {
                ([0.03 * noise(), 0.03 * noise(), 0.0], 0.5)
            };
            let _ = c.send_local_state(&PlayerState {
                pos: [r * a.cos(), r * a.sin(), 20.0],
                vel,
                heading,
                ped_model: 0x1000 + i as u64,
                ..PlayerState::default()
            });
        }
        if counted_from.is_none() && now.saturating_duration_since(start) >= warmup {
            counted_from = Some((relay.down_bytes, relay.down_packets));
        }
        server.step(Instant::now());
        relay.pump();
        for c in &mut players {
            let _ = c.poll();
        }
        let _ = viewer.poll();
        relay.pump();
        thread::sleep(Duration::from_millis(1));
    }
    let (b0, p0) = counted_from.expect("measured");
    let secs = run.as_secs_f32();
    let kbps = (relay.down_bytes - b0) as f32 * 8.0 / 1000.0 / secs;
    let pps = (relay.down_packets - p0) as f32 / secs;
    println!(
        "\nviewer downstream with {MOVING} moving + {STANDING} standing players: {kbps:.0} kbit/s, {pps:.0} packets/s"
    );
    assert_eq!(viewer.remote_players().len(), MOVING + STANDING);
}
