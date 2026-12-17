//! Multi-client LMP2/LMP3 AEAD UDP stress & rubber-banding verification harness.
//!
//! Spawns `N` independent [`ClientTransport`] sessions (each with its own unique Ed25519
//! [`PlayerIdentity`] and UDP socket), completes the full authenticated handshake, drives
//! smooth circular movement at 25 Hz (configurable), periodically sends chat & state-bag
//! updates, and inspects every received remote player snapshot for backward rubber-banding
//! snapbacks, position discontinuities, disconnects, packet loss, and RTT percentiles.

use std::collections::BTreeMap;
use std::f32::consts::{FRAC_PI_2, TAU};
use std::fmt::Write as _;
use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::{
    BagTarget, BagValue, ClientEvent, ClientTransport, ConnectionStatus, PlayerId, PlayerIdentity,
    PlayerState, RemotePlayer,
};

/// Default target server UDP address.
pub const DEFAULT_STRESS_ADDR: &str = "127.0.0.1:30120";
/// Default number of simultaneous encrypted clients.
pub const DEFAULT_STRESS_CLIENTS: usize = 32;
/// Default steady-state measurement duration in seconds.
pub const DEFAULT_STRESS_DURATION_SECS: u64 = 15;
/// Default movement update rate in Hz.
pub const DEFAULT_STRESS_TICK_HZ: u16 = 25;
/// Default stagger interval (ms) after the initial burst of 5 handshakes so loopback stress
/// runs stay cleanly inside the server's per-IP 4 handshakes/sec token bucket.
pub const DEFAULT_STRESS_RAMP_MS: u64 = 520;
/// Initial burst of clients connected simultaneously before staggered ramp-up.
const INITIAL_HANDSHAKE_BURST: usize = 5;
/// Default backward snapback threshold in meters.
pub const DEFAULT_SNAPBACK_THRESHOLD_M: f32 = 0.5;
/// Default single-step position discontinuity threshold in meters.
pub const DEFAULT_DISCONTINUITY_THRESHOLD_M: f32 = 3.0;
/// Fastest a stress client is assumed to move between two samples. Peers the server sends at a low
/// rate (out of the nearest 64, or far away) move several metres between samples; only a step
/// longer than the threshold plus this speed times the gap counts as a discontinuity.
pub const MAX_PLAUSIBLE_SPEED_MPS: f32 = 10.0;
/// Default circular orbit radius in meters (keeps all clients well inside `NEAR_RADIUS_M = 120 m`).
const DEFAULT_ORBIT_RADIUS_M: f32 = 25.0;
/// Default tangential movement speed in m/s (realistic jog/sprint speed).
const DEFAULT_ORBIT_SPEED_MPS: f32 = 6.0;
/// Clients driven by one thread while measuring. Every client decodes every other client, so a
/// single thread falls behind in a crowd and then reports its own delay as server lag.
const CLIENTS_PER_DRIVER: usize = 32;
/// How often each client sends a chat line and a state bag write.
const CHAT_INTERVAL: Duration = Duration::from_secs(3);
const BAG_INTERVAL: Duration = Duration::from_secs(2);
/// Orbit center coordinates in world space.
const ORBIT_CENTER: [f32; 3] = [100.0, 100.0, 10.0];
/// Default ped model hash used by synthetic stress clients.
const DEFAULT_STRESS_PED_MODEL: u64 = 0x705E_61F2;

/// Configuration for [`run_stress_test`].
#[derive(Clone, Debug)]
pub struct StressConfig {
    pub addr: String,
    pub clients: usize,
    pub duration_secs: u64,
    pub tick_hz: u16,
    pub ramp_ms: u64,
    pub connect_timeout_secs: u64,
    pub snapback_threshold_m: f32,
    pub discontinuity_threshold_m: f32,
    pub orbit_radius_m: f32,
    pub orbit_speed_mps: f32,
}

impl Default for StressConfig {
    fn default() -> Self {
        Self {
            addr: DEFAULT_STRESS_ADDR.to_owned(),
            clients: DEFAULT_STRESS_CLIENTS,
            duration_secs: DEFAULT_STRESS_DURATION_SECS,
            tick_hz: DEFAULT_STRESS_TICK_HZ,
            ramp_ms: DEFAULT_STRESS_RAMP_MS,
            connect_timeout_secs: 10,
            snapback_threshold_m: DEFAULT_SNAPBACK_THRESHOLD_M,
            discontinuity_threshold_m: DEFAULT_DISCONTINUITY_THRESHOLD_M,
            orbit_radius_m: DEFAULT_ORBIT_RADIUS_M,
            orbit_speed_mps: DEFAULT_ORBIT_SPEED_MPS,
        }
    }
}

/// RTT percentile summary in milliseconds.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RttPercentiles {
    pub samples: usize,
    pub min_ms: u32,
    pub p50_ms: u32,
    pub p95_ms: u32,
    pub p99_ms: u32,
    pub max_ms: u32,
}

/// Computes nearest-rank min/p50/p95/p99/max percentiles over `samples`.
pub fn compute_rtt_percentiles(samples: &[u32]) -> RttPercentiles {
    if samples.is_empty() {
        return RttPercentiles::default();
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    let idx = |pct: usize| -> usize {
        // Nearest-rank index in 0..n
        let rank = (n * pct).div_ceil(100);
        rank.saturating_sub(1).min(n - 1)
    };
    RttPercentiles {
        samples: n,
        min_ms: sorted[0],
        p50_ms: sorted[idx(50)],
        p95_ms: sorted[idx(95)],
        p99_ms: sorted[idx(99)],
        max_ms: sorted[n - 1],
    }
}

/// Per-remote-player snapshot motion analyzer that detects backward direction reversals
/// (rubber-banding snapbacks) and sudden position discontinuities.
#[derive(Clone, Debug)]
pub struct SnapshotMotionTracker {
    snapback_threshold_m: f32,
    discontinuity_threshold_m: f32,
    last_seen_key: Option<(u64, u32)>,
    last_pos: Option<[f32; 3]>,
    /// Server time of `last_pos`, when known.
    last_time_ms: Option<u64>,
    travel_dir: Option<[f32; 3]>,
    backward_accum_m: f32,
    pub samples_processed: u64,
    pub rubberband_snapbacks: u64,
    pub max_snapback_m: f32,
    pub position_discontinuities: u64,
    first_discontinuity_sample: Option<u64>,
    pub max_step_m: f32,
}

impl SnapshotMotionTracker {
    pub fn new(snapback_threshold_m: f32, discontinuity_threshold_m: f32) -> Self {
        Self {
            snapback_threshold_m: snapback_threshold_m.max(0.01),
            discontinuity_threshold_m: discontinuity_threshold_m.max(0.1),
            last_seen_key: None,
            last_pos: None,
            last_time_ms: None,
            travel_dir: None,
            backward_accum_m: 0.0,
            samples_processed: 0,
            rubberband_snapbacks: 0,
            max_snapback_m: 0.0,
            position_discontinuities: 0,
            first_discontinuity_sample: None,
            max_step_m: 0.0,
        }
    }

    /// Resets anomaly counters and motion baseline while keeping the last deduplication key
    /// so previously buffered ramp-up snapshots are not re-evaluated.
    pub fn reset_measurement(&mut self, current_pos: Option<[f32; 3]>) {
        self.last_pos = current_pos;
        // The baseline keeps its time, so the first measured step gets its gap allowance.
        self.travel_dir = None;
        self.backward_accum_m = 0.0;
        self.samples_processed = 0;
        self.rubberband_snapbacks = 0;
        self.max_snapback_m = 0.0;
        self.position_discontinuities = 0;
        self.first_discontinuity_sample = None;
        self.max_step_m = 0.0;
    }

    /// Feeds every unseen snapshot currently buffered in `remote` in chronological order.
    /// If `record_anomalies` is `false` (during ramp-up/warm-up), only advances deduplication
    /// and position baseline without counting snapbacks or discontinuities.
    pub fn ingest_remote_player(&mut self, remote: &RemotePlayer, record_anomalies: bool) {
        for (_recv_ms, server_time_ms, state) in remote.snapshots_iter() {
            let key = (server_time_ms, state.seq);
            if let Some(prev_key) = self.last_seen_key
                && key <= prev_key
            {
                continue;
            }
            self.last_seen_key = Some(key);
            if record_anomalies {
                self.push_position_at(state.pos, Some(server_time_ms));
            } else {
                self.last_pos = Some(state.pos);
                self.last_time_ms = Some(server_time_ms);
            }
        }
    }

    /// Evaluates a single chronological position sample `[x, y, z]` with no time attached.
    pub fn push_position(&mut self, pos: [f32; 3]) {
        self.push_position_at(pos, None);
    }

    /// Evaluates a sample taken at server time `time_ms`. With a time, a step is only a
    /// discontinuity when it is longer than the threshold plus [`MAX_PLAUSIBLE_SPEED_MPS`] times
    /// the gap since the last sample, so a peer sent at a low rate is not one.
    pub fn push_position_at(&mut self, pos: [f32; 3], time_ms: Option<u64>) {
        let gap_s = match (self.last_time_ms, time_ms) {
            (Some(a), Some(b)) if b > a => (b - a) as f32 / 1000.0,
            _ => 0.0,
        };
        if time_ms.is_some() {
            self.last_time_ms = time_ms;
        }
        self.samples_processed += 1;
        let Some(prev) = self.last_pos else {
            self.last_pos = Some(pos);
            return;
        };

        let dx = pos[0] - prev[0];
        let dy = pos[1] - prev[1];
        let dz = pos[2] - prev[2];
        let dist = (dx * dx + dy * dy + dz * dz).sqrt();
        if !dist.is_finite() {
            return;
        }

        if dist > self.max_step_m {
            self.max_step_m = dist;
        }
        if dist > self.discontinuity_threshold_m + MAX_PLAUSIBLE_SPEED_MPS * gap_s {
            self.position_discontinuities += 1;
            self.first_discontinuity_sample
                .get_or_insert(self.samples_processed);
        }

        if dist >= 0.02 {
            let unit = [dx / dist, dy / dist, dz / dist];
            if let Some(dir) = self.travel_dir {
                let proj = dx * dir[0] + dy * dir[1] + dz * dir[2];
                if proj < 0.0 {
                    let back = -proj;
                    self.backward_accum_m += back;
                    if self.backward_accum_m > self.max_snapback_m {
                        self.max_snapback_m = self.backward_accum_m;
                    }
                    if self.backward_accum_m > self.snapback_threshold_m {
                        self.rubberband_snapbacks += 1;
                        self.backward_accum_m = 0.0;
                    }
                    // Do not overwrite `travel_dir` with a backward snap vector.
                } else {
                    if proj >= 0.05 {
                        self.backward_accum_m = 0.0;
                    }
                    self.travel_dir = Some(unit);
                }
            } else {
                self.travel_dir = Some(unit);
            }
        }

        self.last_pos = Some(pos);
    }
}

/// Minimum fresh (post warm-up) motion samples required per expected peer for a PASS.
pub const MIN_FRESH_SAMPLES_PER_PEER: u64 = 3;

/// Whether a remote player is one of this run's stress clients (`stress-NNN`).
fn is_stress_peer(nickname: &str) -> bool {
    nickname
        .strip_prefix("stress-")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Complete report produced by [`run_stress_test`].
#[derive(Clone, Debug)]
pub struct StressReport {
    pub addr: String,
    pub clients_requested: usize,
    pub clients_connected: usize,
    pub clients_encrypted: usize,
    pub handshake_failures: usize,
    pub unexpected_disconnects: usize,
    pub ramp_duration_ms: u64,
    pub steady_duration_ms: u64,
    pub tick_hz: u16,
    pub total_state_updates_sent: u64,
    pub total_snapshots_received: u64,
    pub total_remote_samples_checked: u64,
    /// Fewest fresh motion samples observed for any expected (client, peer) pair; 0 when a
    /// client never tracked one of its expected peers.
    pub min_peer_samples: u64,
    pub chat_sent: u64,
    pub chat_received: u64,
    pub state_bags_sent: u64,
    pub state_bag_deltas_received: u64,
    pub rubberband_snapbacks: u64,
    pub force_teleports_received: u64,
    pub max_snapback_m: f32,
    pub position_discontinuities: u64,
    pub max_step_m: f32,
    pub avg_packet_loss_pct: f32,
    pub max_packet_loss_pct: f32,
    pub avg_rx_pps: f32,
    pub rtt: RttPercentiles,
    pub errors: Vec<String>,
}

impl StressReport {
    /// Returns `true` iff every client completed its encrypted handshake, zero clients
    /// disconnected unexpectedly, and the measured circular tracks had sufficient
    /// coverage and no discontinuities, snapbacks or forced teleports.
    pub fn passed(&self) -> bool {
        self.clients_requested > 0
            && self.handshake_failures == 0
            && self.clients_connected == self.clients_requested
            && self.clients_encrypted == self.clients_requested
            && self.unexpected_disconnects == 0
            && self.rubberband_snapbacks == 0
            && self.position_discontinuities == 0
            && self.force_teleports_received == 0
            && (self.clients_requested < 2 || self.min_peer_samples >= MIN_FRESH_SAMPLES_PER_PEER)
    }

    /// Formats a concise human-readable table summary.
    pub fn format_table(&self) -> String {
        let verdict = if self.passed() { "PASS" } else { "FAIL" };
        let mut out = String::new();
        let _ = writeln!(
            out,
            "=== AmericasM LMP2/LMP3 Stress Verification [{verdict}] ==="
        );
        let _ = writeln!(out, "{:<28} : {}", "Target Server", self.addr);
        let _ = writeln!(
            out,
            "{:<28} : {}/{} connected ({} AEAD encrypted, {} handshake fail, {} disconnect)",
            "Clients",
            self.clients_connected,
            self.clients_requested,
            self.clients_encrypted,
            self.handshake_failures,
            self.unexpected_disconnects
        );
        let _ = writeln!(
            out,
            "{:<28} : ramp={} ms, steady={} ms @ {} Hz",
            "Duration", self.ramp_duration_ms, self.steady_duration_ms, self.tick_hz
        );
        let _ = writeln!(
            out,
            "{:<28} : {} sent, {} snapshots rx, {} remote samples checked (min {} per peer)",
            "Movement / Snapshots",
            self.total_state_updates_sent,
            self.total_snapshots_received,
            self.total_remote_samples_checked,
            self.min_peer_samples
        );
        let _ = writeln!(
            out,
            "{:<28} : chat {}/{} (tx/rx), state_bags {}/{} (tx/rx deltas)",
            "Chat & State Bags",
            self.chat_sent,
            self.chat_received,
            self.state_bags_sent,
            self.state_bag_deltas_received
        );
        let _ = writeln!(
            out,
            "{:<28} : {} snapbacks (max {:.3} m), {} force_tp, {} discontinuities (max step {:.3} m)",
            "Rubber-Banding",
            self.rubberband_snapbacks,
            self.max_snapback_m,
            self.force_teleports_received,
            self.position_discontinuities,
            self.max_step_m
        );
        let _ = writeln!(
            out,
            "{:<28} : avg={:.2}%, max={:.2}% (avg rx {:.1} pkt/s/client)",
            "Packet Loss & Throughput",
            self.avg_packet_loss_pct,
            self.max_packet_loss_pct,
            self.avg_rx_pps
        );
        let _ = writeln!(
            out,
            "{:<28} : p50={} ms, p95={} ms, p99={} ms, max={} ms (min={} ms, n={})",
            "RTT",
            self.rtt.p50_ms,
            self.rtt.p95_ms,
            self.rtt.p99_ms,
            self.rtt.max_ms,
            self.rtt.min_ms,
            self.rtt.samples
        );
        if !self.errors.is_empty() {
            let _ = writeln!(out, "Errors ({}):", self.errors.len());
            for err in self.errors.iter().take(10) {
                let _ = writeln!(out, "  - {err}");
            }
            if self.errors.len() > 10 {
                let _ = writeln!(out, "  ... ({} more)", self.errors.len() - 10);
            }
        }
        out
    }

    /// Serializes the report as a single compact JSON object without external serde dependencies.
    pub fn to_json(&self) -> String {
        let verdict = if self.passed() { "PASS" } else { "FAIL" };
        format!(
            "{{\"verdict\":\"{}\",\"addr\":\"{}\",\"clients_requested\":{},\"clients_connected\":{},\"clients_encrypted\":{},\"handshake_failures\":{},\"unexpected_disconnects\":{},\"ramp_duration_ms\":{},\"steady_duration_ms\":{},\"tick_hz\":{},\"state_updates_sent\":{},\"snapshots_received\":{},\"remote_samples_checked\":{},\"min_peer_samples\":{},\"chat_sent\":{},\"chat_received\":{},\"state_bags_sent\":{},\"state_bag_deltas_received\":{},\"rubberband_snapbacks\":{},\"force_teleports_received\":{},\"max_snapback_m\":{:.4},\"position_discontinuities\":{},\"max_step_m\":{:.4},\"avg_packet_loss_pct\":{:.3},\"max_packet_loss_pct\":{:.3},\"avg_rx_pps\":{:.2},\"rtt_samples\":{},\"rtt_min_ms\":{},\"rtt_p50_ms\":{},\"rtt_p95_ms\":{},\"rtt_p99_ms\":{},\"rtt_max_ms\":{}}}",
            verdict,
            json_escape(&self.addr),
            self.clients_requested,
            self.clients_connected,
            self.clients_encrypted,
            self.handshake_failures,
            self.unexpected_disconnects,
            self.ramp_duration_ms,
            self.steady_duration_ms,
            self.tick_hz,
            self.total_state_updates_sent,
            self.total_snapshots_received,
            self.total_remote_samples_checked,
            self.min_peer_samples,
            self.chat_sent,
            self.chat_received,
            self.state_bags_sent,
            self.state_bag_deltas_received,
            self.rubberband_snapbacks,
            self.force_teleports_received,
            self.max_snapback_m,
            self.position_discontinuities,
            self.max_step_m,
            self.avg_packet_loss_pct,
            self.max_packet_loss_pct,
            self.avg_rx_pps,
            self.rtt.samples,
            self.rtt.min_ms,
            self.rtt.p50_ms,
            self.rtt.p95_ms,
            self.rtt.p99_ms,
            self.rtt.max_ms,
        )
    }
}

pub(crate) fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// Computes the deterministic smooth circular trajectory `(pos, vel, heading)` for client `idx`.
pub fn circular_motion_state(
    idx: usize,
    total_clients: usize,
    elapsed_secs: f32,
    radius_m: f32,
    speed_mps: f32,
) -> ([f32; 3], [f32; 3], f32) {
    let n = total_clients.max(1) as f32;
    let phase = TAU * (idx as f32) / n;
    let omega = if radius_m > 0.01 {
        speed_mps / radius_m
    } else {
        0.0
    };
    let theta = phase + omega * elapsed_secs;
    let (sin_t, cos_t) = theta.sin_cos();
    let pos = [
        ORBIT_CENTER[0] + radius_m * cos_t,
        ORBIT_CENTER[1] + radius_m * sin_t,
        ORBIT_CENTER[2],
    ];
    let vel = [-speed_mps * sin_t, speed_mps * cos_t, 0.0];
    let heading = (theta + FRAC_PI_2).rem_euclid(TAU);
    (pos, vel, heading)
}

struct StressClient {
    idx: usize,
    transport: ClientTransport,
    started: bool,
    ever_connected: bool,
    handshake_failed: bool,
    disconnected_unexpectedly: bool,
    local_id: Option<PlayerId>,
    trackers: BTreeMap<PlayerId, SnapshotMotionTracker>,
    state_updates_sent: u64,
    snapshots_received: u64,
    chat_sent: u64,
    chat_received: u64,
    state_bags_sent: u64,
    state_bag_deltas_received: u64,
    force_teleports_received: u64,
    next_chat_at: Instant,
    next_bag_at: Instant,
    bag_counter: i64,
}

impl StressClient {
    fn new(idx: usize, connect_timeout: Duration, now: Instant) -> Result<Self, String> {
        let identity = PlayerIdentity::generate()
            .map_err(|e| format!("client {idx}: failed to generate Ed25519 identity: {e}"))?;
        let mut transport = ClientTransport::new();
        transport.set_identity(identity);
        transport.set_timeouts(connect_timeout, Duration::from_secs(15));
        let stagger_chat = Duration::from_millis(500 + ((idx as u64) * 137) % 2500);
        let stagger_bag = Duration::from_millis(400 + ((idx as u64) * 97) % 1800);
        Ok(Self {
            idx,
            transport,
            started: false,
            ever_connected: false,
            handshake_failed: false,
            disconnected_unexpectedly: false,
            local_id: None,
            trackers: BTreeMap::new(),
            state_updates_sent: 0,
            snapshots_received: 0,
            chat_sent: 0,
            chat_received: 0,
            state_bags_sent: 0,
            state_bag_deltas_received: 0,
            force_teleports_received: 0,
            next_chat_at: now + stagger_chat,
            next_bag_at: now + stagger_bag,
            bag_counter: 0,
        })
    }
}

/// Runs a live multi-client LMP2/LMP3 UDP stress and rubber-banding verification session.
pub fn run_stress_test(config: &StressConfig) -> Result<StressReport, String> {
    if config.clients == 0 {
        return Err("clients must be >= 1".to_owned());
    }
    if config.duration_secs == 0 {
        return Err("duration must be >= 1 second".to_owned());
    }
    let tick_hz = config.tick_hz.clamp(5, 120);
    let tick_period = Duration::from_secs_f64(1.0 / f64::from(tick_hz));
    let connect_timeout = Duration::from_secs(config.connect_timeout_secs.max(3));
    let ramp_step = Duration::from_millis(config.ramp_ms);
    let steady_target = Duration::from_secs(config.duration_secs);

    let run_origin = Instant::now();
    let mut clients = Vec::with_capacity(config.clients);
    for idx in 0..config.clients {
        clients.push(StressClient::new(idx, connect_timeout, run_origin)?);
    }

    let mut errors: Vec<String> = Vec::new();
    let mut next_to_start = 0usize;
    let mut next_ramp_at = run_origin;
    let mut next_tick_at = run_origin;

    let mut rtt_samples: Vec<u32> = Vec::new();
    let mut loss_samples: Vec<f32> = Vec::new();
    let mut rx_pps_samples: Vec<u32> = Vec::new();

    // Phase 1: Ramp up & complete handshakes for all N clients (while keeping connected clients alive & moving).
    let ramp_start = Instant::now();
    let max_ramp_deadline = ramp_start
        + ramp_step * (config.clients.saturating_sub(INITIAL_HANDSHAKE_BURST) as u32)
        + connect_timeout
        + Duration::from_secs(5);

    let mut all_settled = false;
    while Instant::now() < max_ramp_deadline {
        let now = Instant::now();

        // Start initial burst immediately, then stagger remaining clients to respect per-IP handshake budget.
        while next_to_start < clients.len() {
            let allow_now = next_to_start < INITIAL_HANDSHAKE_BURST || now >= next_ramp_at;
            if !allow_now {
                break;
            }
            let c = &mut clients[next_to_start];
            let nick = format!("stress-{:03}", c.idx);
            match c
                .transport
                .connect(&config.addr, nick, DEFAULT_STRESS_PED_MODEL)
            {
                Ok(()) => {
                    c.started = true;
                }
                Err(err) => {
                    c.started = true;
                    c.handshake_failed = true;
                    errors.push(format!("client {} connect() failed: {err}", c.idx));
                }
            }
            next_to_start += 1;
            if next_to_start >= INITIAL_HANDSHAKE_BURST {
                next_ramp_at = now + ramp_step;
            }
        }

        let do_tick = now >= next_tick_at;
        if do_tick {
            next_tick_at = now + tick_period;
        }
        let elapsed_secs = now.saturating_duration_since(run_origin).as_secs_f32();

        poll_and_drive_clients(
            &mut clients,
            config,
            now,
            elapsed_secs,
            do_tick,
            false, // do not record ramp-up spawn jumps or chat/bag yet
            &mut errors,
        );

        let done_count = clients
            .iter()
            .filter(|c| c.started && (c.ever_connected || c.handshake_failed))
            .count();
        if done_count == clients.len() {
            all_settled = true;
            break;
        }

        thread::sleep(Duration::from_millis(2));
    }

    if !all_settled {
        for c in &mut clients {
            if !c.ever_connected && !c.handshake_failed {
                c.handshake_failed = true;
                let reason = c
                    .transport
                    .last_disconnect_reason()
                    .unwrap_or("ramp-up handshake timeout");
                errors.push(format!("client {} handshake timed out: {reason}", c.idx));
            }
        }
    }

    // Brief 350 ms orbit warm-up so every connected client's position is smoothly on the circle
    // before we start steady-state rubber-banding and discontinuity measurement.
    let warmup_end = Instant::now() + Duration::from_millis(350);
    while Instant::now() < warmup_end {
        let now = Instant::now();
        let do_tick = now >= next_tick_at;
        if do_tick {
            next_tick_at = now + tick_period;
        }
        let elapsed_secs = now.saturating_duration_since(run_origin).as_secs_f32();
        poll_and_drive_clients(
            &mut clients,
            config,
            now,
            elapsed_secs,
            do_tick,
            false,
            &mut errors,
        );
        thread::sleep(Duration::from_millis(2));
    }

    let ramp_duration_ms = ramp_start.elapsed().as_millis() as u64;

    // Reset per-tracker baselines and steady-state counters right before measurement begins.
    for c in &mut clients {
        for (pid, tracker) in &mut c.trackers {
            let current_pos = c
                .transport
                .remote_player(*pid)
                .and_then(|rp| rp.latest_state())
                .map(|s| s.pos);
            tracker.reset_measurement(current_pos);
        }
        c.state_updates_sent = 0;
        c.snapshots_received = 0;
        c.chat_sent = 0;
        c.chat_received = 0;
        c.state_bags_sent = 0;
        c.state_bag_deltas_received = 0;
        c.force_teleports_received = 0;
    }

    // Spread the first chat line and bag write of all clients over one interval. The start
    // times set at connect are long past here, and every client would send in the same instant.
    let steady_start = Instant::now();
    for c in &mut clients {
        let share = c.idx as f64 / config.clients as f64;
        c.next_chat_at = steady_start + CHAT_INTERVAL.mul_f64(share);
        c.next_bag_at = steady_start + BAG_INTERVAL.mul_f64(share);
    }

    // Phase 2: Steady-state N-client movement, chat/state-bag updates, RTT & rubber-banding verification.
    let steady_deadline = steady_start + steady_target;
    let drivers = thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(clients.len().div_ceil(CLIENTS_PER_DRIVER));
    let chunk_size = clients.len().div_ceil(drivers);
    thread::scope(|scope| -> Result<(), String> {
        let handles: Vec<_> = clients
            .chunks_mut(chunk_size)
            .map(|chunk| {
                scope.spawn(move || {
                    drive_steady_state(chunk, config, run_origin, steady_deadline, tick_period)
                })
            })
            .collect();
        for handle in handles {
            let t = handle
                .join()
                .map_err(|_| "a client driver thread panicked".to_owned())?;
            rtt_samples.extend(t.rtt);
            loss_samples.extend(t.loss);
            rx_pps_samples.extend(t.rx_pps);
            errors.extend(t.errors);
        }
        Ok(())
    })?;

    let steady_duration_ms = steady_start.elapsed().as_millis() as u64;

    // Final telemetry sample before clean disconnect.
    for c in &clients {
        if c.transport.status() == ConnectionStatus::Connected {
            let rtt = c.transport.rtt_ms();
            if rtt > 0 || rtt_samples.is_empty() {
                rtt_samples.push(rtt);
            }
            loss_samples.push(c.transport.packet_loss_pct());
            rx_pps_samples.push(c.transport.rx_packets_per_sec());
        }
    }

    // Aggregate metrics before disconnecting clients.
    let mut clients_connected = 0usize;
    let mut clients_encrypted = 0usize;
    let mut handshake_failures = 0usize;
    let mut unexpected_disconnects = 0usize;
    let mut total_state_updates_sent = 0u64;
    let mut total_snapshots_received = 0u64;
    let mut total_remote_samples_checked = 0u64;
    let mut chat_sent = 0u64;
    let mut chat_received = 0u64;
    let mut state_bags_sent = 0u64;
    let mut state_bag_deltas_received = 0u64;
    let mut rubberband_snapbacks = 0u64;
    let mut force_teleports_received = 0u64;
    let mut max_snapback_m = 0.0f32;
    let mut position_discontinuities = 0u64;
    let mut max_step_m = 0.0f32;
    let mut min_peer_samples = u64::MAX;
    let expected_peers = config.clients.saturating_sub(1);

    for c in &mut clients {
        if c.ever_connected {
            clients_connected += 1;
        }
        if c.transport.status() == ConnectionStatus::Connected && c.transport.is_encrypted() {
            clients_encrypted += 1;
        }
        if c.handshake_failed {
            handshake_failures += 1;
        }
        if c.disconnected_unexpectedly {
            unexpected_disconnects += 1;
        }
        total_state_updates_sent += c.state_updates_sent;
        total_snapshots_received += c.snapshots_received;
        chat_sent += c.chat_sent;
        chat_received += c.chat_received;
        state_bags_sent += c.state_bags_sent;
        state_bag_deltas_received += c.state_bag_deltas_received;
        force_teleports_received += c.force_teleports_received;

        if expected_peers > 0 {
            if c.trackers.len() < expected_peers {
                min_peer_samples = 0;
            }
            for tracker in c.trackers.values() {
                min_peer_samples = min_peer_samples.min(tracker.samples_processed);
            }
        }
        for (&pid, tracker) in &c.trackers {
            if let Some(sample) = tracker.first_discontinuity_sample {
                errors.push(format!(
                    "client {} observed player {} jump between samples {} and {sample}",
                    c.idx,
                    pid.raw(),
                    sample - 1
                ));
            }
            total_remote_samples_checked += tracker.samples_processed;
            rubberband_snapbacks += tracker.rubberband_snapbacks;
            if tracker.max_snapback_m > max_snapback_m {
                max_snapback_m = tracker.max_snapback_m;
            }
            position_discontinuities += tracker.position_discontinuities;
            if tracker.max_step_m > max_step_m {
                max_step_m = tracker.max_step_m;
            }
        }

        if c.transport.status() != ConnectionStatus::Disconnected {
            c.transport.disconnect("stress test complete");
        }
    }

    let avg_packet_loss_pct = if loss_samples.is_empty() {
        0.0
    } else {
        loss_samples.iter().copied().sum::<f32>() / (loss_samples.len() as f32)
    };
    let max_packet_loss_pct = loss_samples.iter().copied().fold(0.0f32, f32::max);
    let avg_rx_pps = if rx_pps_samples.is_empty() {
        0.0
    } else {
        let sum: u64 = rx_pps_samples.iter().map(|&v| u64::from(v)).sum();
        (sum as f32) / (rx_pps_samples.len() as f32)
    };

    Ok(StressReport {
        addr: config.addr.clone(),
        clients_requested: config.clients,
        clients_connected,
        clients_encrypted,
        handshake_failures,
        unexpected_disconnects,
        ramp_duration_ms,
        steady_duration_ms,
        tick_hz,
        total_state_updates_sent,
        total_snapshots_received,
        total_remote_samples_checked,
        min_peer_samples: if min_peer_samples == u64::MAX {
            0
        } else {
            min_peer_samples
        },
        chat_sent,
        chat_received,
        state_bags_sent,
        state_bag_deltas_received,
        rubberband_snapbacks,
        force_teleports_received,
        max_snapback_m,
        position_discontinuities,
        max_step_m,
        avg_packet_loss_pct,
        max_packet_loss_pct,
        avg_rx_pps,
        rtt: compute_rtt_percentiles(&rtt_samples),
        errors,
    })
}

/// What one driver thread measured.
#[derive(Default)]
struct DriverTelemetry {
    rtt: Vec<u32>,
    loss: Vec<f32>,
    rx_pps: Vec<u32>,
    errors: Vec<String>,
}

/// Runs `clients` in the measured phase until `deadline`.
fn drive_steady_state(
    clients: &mut [StressClient],
    config: &StressConfig,
    run_origin: Instant,
    deadline: Instant,
    tick_period: Duration,
) -> DriverTelemetry {
    let mut out = DriverTelemetry::default();
    let mut next_tick_at = Instant::now();
    let mut next_telemetry_at = next_tick_at + Duration::from_millis(500);
    while Instant::now() < deadline {
        let now = Instant::now();
        let do_tick = now >= next_tick_at;
        if do_tick {
            next_tick_at = now + tick_period;
        }
        let elapsed_secs = now.saturating_duration_since(run_origin).as_secs_f32();

        poll_and_drive_clients(
            clients,
            config,
            now,
            elapsed_secs,
            do_tick,
            true,
            &mut out.errors,
        );

        if now >= next_telemetry_at {
            next_telemetry_at = now + Duration::from_millis(500);
            for c in &*clients {
                if c.transport.status() == ConnectionStatus::Connected {
                    let rtt = c.transport.rtt_ms();
                    if rtt > 0 {
                        out.rtt.push(rtt);
                    }
                    out.loss.push(c.transport.packet_loss_pct());
                    out.rx_pps.push(c.transport.rx_packets_per_sec());
                }
            }
        }

        thread::sleep(Duration::from_millis(2));
    }
    out
}

fn poll_and_drive_clients(
    clients: &mut [StressClient],
    config: &StressConfig,
    now: Instant,
    elapsed_secs: f32,
    do_tick: bool,
    steady_state: bool,
    errors: &mut Vec<String>,
) {
    let total_clients = config.clients;
    for c in clients.iter_mut() {
        if !c.started || c.handshake_failed || c.disconnected_unexpectedly {
            continue;
        }

        let out = c.transport.poll();
        for ev in out.events {
            match ev {
                ClientEvent::Connected {
                    local_player_id, ..
                } => {
                    c.ever_connected = true;
                    c.local_id = Some(local_player_id);
                    // Send initial position on the circle right away so remote peers see us there.
                    let (pos, vel, heading) = circular_motion_state(
                        c.idx,
                        total_clients,
                        elapsed_secs,
                        config.orbit_radius_m,
                        config.orbit_speed_mps,
                    );
                    let state = PlayerState {
                        player_id: local_player_id,
                        pos,
                        heading,
                        vel,
                        ped_model: DEFAULT_STRESS_PED_MODEL,
                        seat_idx: -1,
                        ..PlayerState::default()
                    };
                    let _ = c.transport.send_local_state(&state);
                }
                ClientEvent::Disconnected { reason } => {
                    if c.ever_connected {
                        c.disconnected_unexpectedly = true;
                        errors.push(format!("client {} disconnected: {reason}", c.idx));
                    } else {
                        c.handshake_failed = true;
                        errors.push(format!("client {} handshake failed: {reason}", c.idx));
                    }
                }
                ClientEvent::SnapshotReceived { .. } => {
                    if steady_state {
                        c.snapshots_received += 1;
                    }
                }
                ClientEvent::Chat { .. } => {
                    if steady_state {
                        c.chat_received += 1;
                    }
                }
                _ => {}
            }
        }

        if c.transport.status() != ConnectionStatus::Connected {
            continue;
        }

        // Drain optional queues so bounded buffers never overflow.
        let bag_deltas = c.transport.drain_state_bag_deltas();
        if steady_state {
            c.state_bag_deltas_received += bag_deltas.len() as u64;
        }
        let _ = c.transport.drain_world_events();
        let _ = c.transport.drain_voice_frames();

        let force_tps = c.transport.drain_force_teleports();
        if steady_state && !force_tps.is_empty() {
            c.force_teleports_received += force_tps.len() as u64;
            for ft in force_tps {
                errors.push(format!(
                    "client {} received server ForceTeleport to [{:.2}, {:.2}, {:.2}]",
                    c.idx, ft.pos[0], ft.pos[1], ft.pos[2]
                ));
            }
        }

        // Inspect every other stress client's snapshots for rubber-banding and discontinuities.
        // Only those: their path is a known smooth circle. A server bot or a real player turns
        // sharply on purpose, which the backward-motion check would count as a snapback.
        for (&pid, rp) in c.transport.remote_players() {
            if !is_stress_peer(&rp.nickname) {
                continue;
            }
            let tracker = c.trackers.entry(pid).or_insert_with(|| {
                SnapshotMotionTracker::new(
                    config.snapback_threshold_m,
                    config.discontinuity_threshold_m,
                )
            });
            tracker.ingest_remote_player(rp, steady_state);
        }

        // Drive smooth circular movement at `tick_hz`.
        if do_tick && let Some(local_id) = c.local_id {
            let (pos, vel, heading) = circular_motion_state(
                c.idx,
                total_clients,
                elapsed_secs,
                config.orbit_radius_m,
                config.orbit_speed_mps,
            );
            let state = PlayerState {
                player_id: local_id,
                pos,
                heading,
                vel,
                ped_model: DEFAULT_STRESS_PED_MODEL,
                seat_idx: -1,
                ..PlayerState::default()
            };
            if c.transport.send_local_state(&state).is_ok() && steady_state {
                c.state_updates_sent += 1;
            }
        }

        // Periodic chat and state-bag updates during steady-state.
        if steady_state {
            if now >= c.next_chat_at {
                c.next_chat_at = now + CHAT_INTERVAL;
                let msg = format!("stress-ping c={} n={}", c.idx, c.chat_sent);
                if c.transport.send_chat(&msg).is_ok() {
                    c.chat_sent += 1;
                }
            }
            if now >= c.next_bag_at
                && let Some(local_id) = c.local_id
            {
                c.next_bag_at = now + BAG_INTERVAL;
                c.bag_counter += 1;
                if c.transport
                    .set_state_bag(
                        BagTarget::Player(local_id),
                        "player:custom:stress_seq",
                        BagValue::Int(c.bag_counter),
                        true,
                    )
                    .is_ok()
                {
                    c.state_bags_sent += 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_stress_clients_are_scored() {
        assert!(is_stress_peer("stress-007"));
        assert!(!is_stress_peer("stress-"));
        assert!(!is_stress_peer("crowd bot 3"));
        assert!(!is_stress_peer("FreshMan"));
        assert!(!is_stress_peer("stress-7a"));
    }

    #[test]
    fn smooth_circular_motion_has_zero_snapbacks_and_discontinuities() {
        let mut tracker = SnapshotMotionTracker::new(0.5, 3.0);
        // 15 seconds at 25 Hz = 375 samples along a 25 m circle at 6 m/s.
        for tick in 0..375 {
            let t = (tick as f32) / 25.0;
            let (pos, _vel, _hdg) = circular_motion_state(0, 32, t, 25.0, 6.0);
            tracker.push_position(pos);
        }
        assert_eq!(tracker.samples_processed, 375);
        assert_eq!(tracker.rubberband_snapbacks, 0);
        assert_eq!(tracker.position_discontinuities, 0);
        assert!(
            tracker.max_step_m > 0.20 && tracker.max_step_m < 0.30,
            "expected ~0.24 m per 25 Hz step, got {}",
            tracker.max_step_m
        );
        assert_eq!(tracker.max_snapback_m, 0.0);
    }

    #[test]
    fn detects_backward_rubberband_snapback_over_half_meter() {
        let mut tracker = SnapshotMotionTracker::new(0.5, 3.0);
        // Move forward smoothly along +X.
        for i in 0..10 {
            tracker.push_position([(i as f32) * 0.25, 0.0, 10.0]);
        }
        assert_eq!(tracker.rubberband_snapbacks, 0);

        // Snap backward by 0.8 m along -X (> 0.5 m threshold).
        tracker.push_position([2.25 - 0.80, 0.0, 10.0]);
        assert_eq!(tracker.rubberband_snapbacks, 1);
        assert!(tracker.max_snapback_m >= 0.79);
    }

    #[test]
    fn detects_multi_tick_accumulated_backward_snapback() {
        let mut tracker = SnapshotMotionTracker::new(0.5, 3.0);
        for i in 0..5 {
            tracker.push_position([(i as f32) * 0.3, 0.0, 0.0]);
        }
        // Two consecutive -0.3 m backward steps = -0.6 m total (> 0.5 m).
        tracker.push_position([1.2 - 0.3, 0.0, 0.0]);
        assert_eq!(tracker.rubberband_snapbacks, 0);
        tracker.push_position([1.2 - 0.6, 0.0, 0.0]);
        assert_eq!(tracker.rubberband_snapbacks, 1);
    }

    #[test]
    fn detects_position_discontinuity_jump() {
        let mut tracker = SnapshotMotionTracker::new(0.5, 3.0);
        tracker.push_position([0.0, 0.0, 0.0]);
        tracker.push_position([0.25, 0.0, 0.0]);
        tracker.push_position([5.0, 0.0, 0.0]); // +4.75 m jump > 3.0 m
        assert_eq!(tracker.position_discontinuities, 1);
        assert!(tracker.max_step_m >= 4.74);
    }

    #[test]
    fn rtt_percentiles_exact_nearest_rank() {
        let samples: Vec<u32> = (1..=100).collect();
        let p = compute_rtt_percentiles(&samples);
        assert_eq!(p.samples, 100);
        assert_eq!(p.min_ms, 1);
        assert_eq!(p.p50_ms, 50);
        assert_eq!(p.p95_ms, 95);
        assert_eq!(p.p99_ms, 99);
        assert_eq!(p.max_ms, 100);

        let empty = compute_rtt_percentiles(&[]);
        assert_eq!(empty.samples, 0);
        assert_eq!(empty.p50_ms, 0);
    }

    #[test]
    fn report_passed_gate_and_json_format() {
        let mut report = StressReport {
            addr: "127.0.0.1:30129".to_owned(),
            clients_requested: 16,
            clients_connected: 16,
            clients_encrypted: 16,
            handshake_failures: 0,
            unexpected_disconnects: 0,
            ramp_duration_ms: 5000,
            steady_duration_ms: 15000,
            tick_hz: 25,
            total_state_updates_sent: 6000,
            total_snapshots_received: 6000,
            total_remote_samples_checked: 90000,
            min_peer_samples: 5000,
            chat_sent: 80,
            chat_received: 1200,
            state_bags_sent: 112,
            state_bag_deltas_received: 1680,
            rubberband_snapbacks: 0,
            force_teleports_received: 0,
            max_snapback_m: 0.0,
            position_discontinuities: 0,
            max_step_m: 0.25,
            avg_packet_loss_pct: 0.0,
            max_packet_loss_pct: 0.0,
            avg_rx_pps: 25.0,
            rtt: RttPercentiles {
                samples: 480,
                min_ms: 1,
                p50_ms: 2,
                p95_ms: 5,
                p99_ms: 8,
                max_ms: 12,
            },
            errors: Vec::new(),
        };
        assert!(report.passed());
        let json = report.to_json();
        assert!(json.contains("\"verdict\":\"PASS\""));
        assert!(json.contains("\"rtt_p99_ms\":8"));

        // A straight-ahead jump crosses the discontinuity threshold without
        // reversing direction. The same verdict feeds both CLI exit and JSON.
        let mut track = SnapshotMotionTracker::new(0.5, 3.0);
        for x in [0.0, 0.25, 5.0] {
            track.push_position([x, 0.0, 0.0]);
        }
        assert_eq!(track.rubberband_snapbacks, 0);
        assert_eq!(track.position_discontinuities, 1);
        assert_eq!(track.first_discontinuity_sample, Some(3));
        assert!(json.contains(r#""min_peer_samples":5000"#));
        report.position_discontinuities = track.position_discontinuities;
        assert!(!report.passed());
        assert!(report.to_json().contains(r#""verdict":"FAIL""#));
        assert!(report.format_table().contains("[FAIL]"));
        report.position_discontinuities = 0;

        report.rubberband_snapbacks = 1;
        assert!(!report.passed());
        assert!(report.to_json().contains("\"verdict\":\"FAIL\""));
    }

    #[test]
    fn connected_but_motionless_run_fails() {
        let mut report = StressReport {
            addr: "127.0.0.1:30129".to_owned(),
            clients_requested: 4,
            clients_connected: 4,
            clients_encrypted: 4,
            handshake_failures: 0,
            unexpected_disconnects: 0,
            ramp_duration_ms: 0,
            steady_duration_ms: 0,
            tick_hz: 25,
            total_state_updates_sent: 0,
            total_snapshots_received: 0,
            total_remote_samples_checked: 0,
            min_peer_samples: 0,
            chat_sent: 0,
            chat_received: 0,
            state_bags_sent: 0,
            state_bag_deltas_received: 0,
            rubberband_snapbacks: 0,
            force_teleports_received: 0,
            max_snapback_m: 0.0,
            position_discontinuities: 0,
            max_step_m: 0.0,
            avg_packet_loss_pct: 0.0,
            max_packet_loss_pct: 0.0,
            avg_rx_pps: 0.0,
            rtt: compute_rtt_percentiles(&[]),
            errors: Vec::new(),
        };
        assert!(!report.passed());
        report.min_peer_samples = MIN_FRESH_SAMPLES_PER_PEER;
        assert!(report.passed());
    }

    #[test]
    fn a_peer_sent_at_a_low_rate_is_not_a_discontinuity() {
        let mut t = SnapshotMotionTracker::new(
            DEFAULT_SNAPBACK_THRESHOLD_M,
            DEFAULT_DISCONTINUITY_THRESHOLD_M,
        );
        // 1 Hz updates of a peer jogging at 6 m/s: 6 m steps one second apart.
        for i in 0..5u64 {
            t.push_position_at([i as f32 * 6.0, 0.0, 0.0], Some(1_000 * i));
        }
        assert_eq!(t.position_discontinuities, 0);
        // The same 6 m in one 40 ms tick is a jump.
        t.push_position_at([30.0, 0.0, 0.0], Some(4_040));
        assert_eq!(t.position_discontinuities, 1);
        // A teleport is one whatever the gap: 200 m after 2 s.
        t.push_position_at([230.0, 0.0, 0.0], Some(6_040));
        assert_eq!(t.position_discontinuities, 2);
        // Without a time, the plain threshold applies, as before.
        let mut plain = SnapshotMotionTracker::new(
            DEFAULT_SNAPBACK_THRESHOLD_M,
            DEFAULT_DISCONTINUITY_THRESHOLD_M,
        );
        plain.push_position([0.0, 0.0, 0.0]);
        plain.push_position([6.0, 0.0, 0.0]);
        assert_eq!(plain.position_discontinuities, 1);
        // Re-baselining for the measurement keeps the time of the kept position.
        let mut t2 = SnapshotMotionTracker::new(
            DEFAULT_SNAPBACK_THRESHOLD_M,
            DEFAULT_DISCONTINUITY_THRESHOLD_M,
        );
        t2.push_position_at([0.0, 0.0, 0.0], Some(1_000));
        t2.reset_measurement(Some([0.0, 0.0, 0.0]));
        t2.push_position_at([6.0, 0.0, 0.0], Some(2_000));
        assert_eq!(t2.position_discontinuities, 0);
    }
}
