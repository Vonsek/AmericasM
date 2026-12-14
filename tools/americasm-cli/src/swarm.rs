//! Realistic many-player load generator (`americasm-cli swarm`).
//!
//! Where `stress` drives N clients on one smooth circle to prove there is no rubber-banding,
//! `swarm` tries to look like a real full server so the numbers mean something for real players:
//!
//! - **Behaviour mix:** walkers, runners, drivers (a real server-assigned car), AFK players and
//!   fighters (weapon fire at nearby players), on smooth paths with turn-rate limits.
//! - **Where players are:** a share of players crowd into a few hotspots (city centre, events),
//!   the rest spread over the whole map, so the server sees both 150-player crowds and empty areas.
//! - **Network conditions:** every player gets a home connection (fibre, cable, Wi-Fi, mobile) with
//!   its own round trip, jitter and loss, applied in both directions by [`NetImpairmentConfig`].
//! - **Traffic:** proximity voice in bursts, chat, state bags, emotes, and join/leave churn
//!   (clean quits and hard drops that the server has to time out).
//! - **Measured like a player sees it:** each bot renders its peers on the client's real render
//!   clock and compares them with where those players really are (all bots live in this process,
//!   so the truth is known). That gives visual delay, position error, hitches (stutter) and
//!   rubber-band snaps, plus whether nearby players are visible at all.
//!
//! One source IP per player: against a loopback server each player binds its own `127.x.y.z`, so
//! the server's per-IP rate limits see 1024 players, not one IP sending 25 000 packets a second.

use std::collections::{BTreeMap, HashMap};
use std::f32::consts::TAU;
use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::impair::NetImpairmentConfig;
use americasm_proto::{
    AnimSync, BagTarget, BagValue, ClientEvent, ClientTransport, ConnectionStatus, NetEntityId,
    PlayerId, PlayerIdentity, PlayerState, VehicleState, VoiceFrame, VoiceRange, WeaponFireEvent,
    WorldSyncEvent,
};

/// Ped model sent by every simulated player (same as `stress`).
const PED_MODEL: u64 = 0x705E_61F2;
/// `rage9_archetype_hash("sultan")`, a sedan in the server's speed envelope table.
const VEHICLE_MODEL: u64 = 0x17E4_7FD6_41C9_4862;
/// Pistol-like weapon hash for fighters.
const WEAPON_HASH: u32 = 0x1B06_D571;
/// Peers rendered this close count as "nearby" for the visibility check (the server's full-rate tier).
const NEAR_M: f32 = 60.0;
/// Peers this close are scored for delay, hitches and snaps (what a player looks at).
const SCORE_RADIUS_M: f32 = 120.0;
/// How often each bot renders its peers (game frames are faster; 20 Hz keeps 1024 bots affordable).
const RENDER_INTERVAL: Duration = Duration::from_millis(50);
const CHAT_LINES: &[&str] = &[
    "anyone selling a car?",
    "lol",
    "where is the garage",
    "need a ride downtown",
    "gg",
    "who shot me??",
    "meet at the gas station",
    "brb",
    "how do i get a job",
    "this server is fun",
    "police are at the bank",
    "anyone wanna race",
    "ty",
    "ok",
    "where are you",
    "on my way",
];
const FIRST_NAMES: &[&str] = &[
    "Jake", "Mia", "Carlos", "Ava", "Tyrone", "Sofia", "Liam", "Emma", "Marcus", "Chloe", "Diego",
    "Zoe", "Ethan", "Lily", "Andre", "Nina", "Kyle", "Maya", "Omar", "Grace", "Lucas", "Ella",
    "Mason", "Aria", "Jamal", "Ruby", "Noah", "Ivy", "Leo", "Jade", "Ryan", "Luna", "Dante",
    "Kira",
];
const LAST_NAMES: &[&str] = &[
    "Miller", "Garcia", "Brooks", "Reyes", "Hayes", "Turner", "Price", "Lopez", "Ward", "Stone",
    "Cruz", "Bennett", "Vega", "Ross", "Hunt", "Diaz", "Fox", "Wells", "Pena", "Blake", "Cole",
];
const NICK_STYLES: &[&str] = &[
    "{f}{l}{n}",
    "{f}_{l}",
    "x{f}{n}x",
    "{l}{f}",
    "{f}.{l}{n}",
    "Officer{l}",
    "{f}TheGreat",
    "{f}{n}",
];

/// A believable player name (`JakeMiller92`, `Mia_Reyes`, ...), unique per index.
fn human_nick(idx: usize, seed: u64) -> String {
    let mut r = Rng::new(seed ^ 0x4E49_434B ^ (idx as u64).wrapping_mul(0x9E37));
    let f = FIRST_NAMES[(r.next_u64() % FIRST_NAMES.len() as u64) as usize];
    let l = LAST_NAMES[(r.next_u64() % LAST_NAMES.len() as u64) as usize];
    let style = NICK_STYLES[(r.next_u64() % NICK_STYLES.len() as u64) as usize];
    // The index is the name's number, which keeps names unique and reads like any gamer tag.
    let n = idx.to_string();
    if style.contains("{n}") {
        style.replace("{f}", f).replace("{l}", l).replace("{n}", &n)
    } else {
        format!("{}{n}", style.replace("{f}", f).replace("{l}", l))
    }
}

/// Network condition mix applied to the simulated players.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NetMix {
    /// No added latency or loss (pure server capacity).
    Lan,
    /// Fibre / cable / Wi-Fi / mobile mix of a public server.
    Realistic,
    /// Mostly poor connections (Wi-Fi, mobile, far away).
    Bad,
}

impl NetMix {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "lan" | "none" | "off" => Some(Self::Lan),
            "realistic" | "real" | "mixed" => Some(Self::Realistic),
            "bad" | "poor" => Some(Self::Bad),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lan => "lan",
            Self::Realistic => "realistic",
            Self::Bad => "bad",
        }
    }
}

/// A real spot on the game map.
#[derive(Clone, Debug, PartialEq)]
pub struct Place {
    pub label: String,
    pub pos: [f32; 3],
    /// How popular the place is, relative to the others.
    pub weight: f32,
    /// Radius players roam around it (m).
    pub radius_m: f32,
}

/// Around the harbor town every bundled resource uses (`asx-*`, `americasm-jobs-starter`).
pub const DEFAULT_MAP_BOUNDS: [f32; 4] = [-8300.0, 500.0, -2300.0, 6500.0];

/// Real coordinates from the bundled resources (shops, bank, garages, hospital, spawn points).
pub fn default_places() -> Vec<Place> {
    let p = |label: &str, x: f32, y: f32, z: f32, weight: f32, radius_m: f32| Place {
        label: label.to_owned(),
        pos: [x, y, z],
        weight,
        radius_m,
    };
    vec![
        p("Downtown 24/7 Market", -5348.0, 3505.0, 66.8, 3.0, 90.0),
        p("Harbor Central Bank", -5352.0, 3476.0, 66.8, 2.5, 70.0),
        p("Harbor Medical", -5329.7, 3437.0, 66.8, 2.0, 70.0),
        p("Alpha Gas Station", -5285.5, 3507.0, 65.7, 2.0, 80.0),
        p("Harbor Roadside Parking", -5284.2, 3466.2, 65.9, 1.5, 80.0),
        p("Truck Route Parking", -5311.0, 3414.9, 65.4, 1.5, 120.0),
        p("Back Alley Loading Bay", -5364.0, 3456.1, 66.8, 1.0, 60.0),
        p("Spawn point north", -4920.0, 3810.0, 69.5, 1.5, 200.0),
        p("Spawn point harbor", -5351.0, 3492.5, 66.8, 1.0, 60.0),
    ]
}

/// Reads places from a CSV file: `label,x,y,z,weight,radius_m` (lines starting with `#` skipped).
pub fn load_places(path: &std::path::Path) -> Result<Vec<Place>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("label,") {
            continue;
        }
        let f: Vec<&str> = line.split(',').map(str::trim).collect();
        if f.len() < 4 {
            return Err(format!(
                "{}:{}: need label,x,y,z[,weight,radius_m]",
                path.display(),
                n + 1
            ));
        }
        let num = |i: usize, def: f32| -> Result<f32, String> {
            f.get(i).map_or(Ok(def), |v| {
                v.parse::<f32>()
                    .ok()
                    .filter(|x| x.is_finite())
                    .ok_or_else(|| format!("{}:{}: bad number '{v}'", path.display(), n + 1))
            })
        };
        out.push(Place {
            label: f[0].to_owned(),
            pos: [num(1, 0.0)?, num(2, 0.0)?, num(3, 0.0)?],
            weight: num(4, 1.0)?.max(0.01),
            radius_m: num(5, 80.0)?.clamp(5.0, 2000.0),
        });
    }
    if out.is_empty() {
        return Err(format!("{}: no places", path.display()));
    }
    Ok(out)
}

/// Ground height at `(x, y)`: the nearest place's height (no heightmap of the game world here).
fn ground_z(places: &[Place], x: f32, y: f32) -> f32 {
    places
        .iter()
        .min_by(|a, b| {
            let da = (a.pos[0] - x).powi(2) + (a.pos[1] - y).powi(2);
            let db = (b.pos[0] - x).powi(2) + (b.pos[1] - y).powi(2);
            da.total_cmp(&db)
        })
        .map_or(0.0, |p| p.pos[2])
}

/// Settings for [`run_swarm`].
#[derive(Clone, Debug)]
pub struct SwarmConfig {
    pub addr: String,
    pub players: usize,
    /// Seconds measured after the last player joined.
    pub duration_secs: u64,
    /// Players that start connecting per second.
    pub join_rate: f32,
    /// Client movement send rate (the game sends 25-30 Hz).
    pub tick_hz: u16,
    pub net_mix: NetMix,
    /// Playable area `[min_x, min_y, max_x, max_y]` for players who live outside a hotspot.
    pub map_bounds: [f32; 4],
    /// Real places players gather at (shops, garages, hospital...). Also give the ground height.
    pub places: Vec<Place>,
    /// Share of players living around a place (0..=1); the rest are anywhere in `map_bounds`.
    pub hotspot_share: f32,
    /// Percent of connected players that leave each minute (half come back).
    pub churn_pct_per_min: f32,
    /// Share of players who talk on proximity voice now and then.
    pub voice_share: f32,
    /// Mean seconds between chat lines per player (0 = no chat).
    pub chat_mean_secs: f32,
    /// Driver threads; 0 = one per CPU core.
    pub threads: usize,
    /// One `127.x.y.z` source IP per player when the server is on loopback.
    pub spread_source_ips: bool,
    pub seed: u64,
    /// Per-second timeline CSV.
    pub timeline_csv: Option<std::path::PathBuf>,
    /// Final summary JSON.
    pub summary_json: Option<std::path::PathBuf>,
    /// Print a progress line every N seconds (0 = quiet).
    pub progress_secs: u64,
    /// Chaos storms during the measured window: mass disconnect + reconnect, everyone talking
    /// at once, instant quit-and-rejoin with the same identity.
    pub chaos: bool,
    /// Relative weights of walker, runner, driver, afk, fighter.
    pub role_mix: [f32; 5],
    /// The last N players cheat (teleport, speed hack, chat spam) to test the anticheat under load.
    pub cheaters: usize,
}

impl Default for SwarmConfig {
    fn default() -> Self {
        Self {
            addr: "127.0.0.1:30120".to_owned(),
            players: 64,
            duration_secs: 60,
            join_rate: 20.0,
            tick_hz: 25,
            net_mix: NetMix::Realistic,
            map_bounds: DEFAULT_MAP_BOUNDS,
            places: default_places(),
            hotspot_share: 0.5,
            churn_pct_per_min: 3.0,
            voice_share: 0.25,
            chat_mean_secs: 120.0,
            threads: 0,
            spread_source_ips: true,
            seed: 0x5157_4152_4D00_0001,
            timeline_csv: None,
            summary_json: None,
            progress_secs: 5,
            chaos: false,
            role_mix: DEFAULT_ROLE_MIX,
            cheaters: 0,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Small deterministic PRNG (no new dependencies).
// ---------------------------------------------------------------------------------------------

#[derive(Clone)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9E37_79B9_7F4A_7C15)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// Uniform in `[0, 1)`.
    fn f(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1u64 << 24) as f32
    }
    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.f()
    }
    fn chance(&mut self, p: f32) -> bool {
        self.f() < p
    }
    /// Exponential with the given mean.
    fn exp(&mut self, mean: f32) -> f32 {
        -mean * (1.0 - self.f()).max(1e-6).ln()
    }
}

// ---------------------------------------------------------------------------------------------
// Truth table: where every simulated player really is, shared by all driver threads.
// ---------------------------------------------------------------------------------------------

struct TruthSlot {
    x: AtomicU32,
    y: AtomicU32,
    vx: AtomicU32,
    vy: AtomicU32,
    online: AtomicBool,
}

impl TruthSlot {
    fn new() -> Self {
        Self {
            x: AtomicU32::new(0),
            y: AtomicU32::new(0),
            vx: AtomicU32::new(0),
            vy: AtomicU32::new(0),
            online: AtomicBool::new(false),
        }
    }
    fn store(&self, pos: [f32; 2], vel: [f32; 2]) {
        self.x.store(pos[0].to_bits(), Ordering::Relaxed);
        self.y.store(pos[1].to_bits(), Ordering::Relaxed);
        self.vx.store(vel[0].to_bits(), Ordering::Relaxed);
        self.vy.store(vel[1].to_bits(), Ordering::Relaxed);
    }
    fn load(&self) -> ([f32; 2], [f32; 2]) {
        (
            [
                f32::from_bits(self.x.load(Ordering::Relaxed)),
                f32::from_bits(self.y.load(Ordering::Relaxed)),
            ],
            [
                f32::from_bits(self.vx.load(Ordering::Relaxed)),
                f32::from_bits(self.vy.load(Ordering::Relaxed)),
            ],
        )
    }
}

// ---------------------------------------------------------------------------------------------
// Behaviour and movement.
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Role {
    Walker,
    Runner,
    Driver,
    Afk,
    Fighter,
    /// Teleports, speed-hacks and spams chat now and then: the anticheat should catch it.
    Cheater,
}

/// Default behaviour mix: walker, runner, driver, afk, fighter (relative weights).
pub const DEFAULT_ROLE_MIX: [f32; 5] = [35.0, 15.0, 30.0, 10.0, 10.0];

impl Role {
    fn pick(rng: &mut Rng, mix: [f32; 5]) -> Self {
        let total: f32 = mix.iter().map(|w| w.max(0.0)).sum::<f32>().max(1e-6);
        let mut r = rng.f() * total;
        for (i, w) in mix.iter().enumerate() {
            if r < w.max(0.0) {
                return [
                    Self::Walker,
                    Self::Runner,
                    Self::Driver,
                    Self::Afk,
                    Self::Fighter,
                ][i];
            }
            r -= w.max(0.0);
        }
        Self::Walker
    }
    fn label(self) -> &'static str {
        match self {
            Self::Walker => "walker",
            Self::Runner => "runner",
            Self::Driver => "driver",
            Self::Afk => "afk",
            Self::Fighter => "fighter",
            Self::Cheater => "cheater",
        }
    }
    /// `(cruise speed m/s, turn rate rad/s, roam radius m, acceleration m/s²)`.
    fn motion(self, rng: &mut Rng) -> (f32, f32, f32, f32) {
        match self {
            Self::Walker => (rng.range(1.3, 1.9), 3.0, 90.0, 4.0),
            Self::Runner | Self::Fighter | Self::Cheater => (rng.range(4.5, 6.8), 3.5, 160.0, 6.0),
            Self::Driver => (rng.range(11.0, 27.0), 0.7, 700.0, 3.5),
            Self::Afk => (0.0, 1.0, 0.0, 1.0),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct NetProfile {
    name: &'static str,
    rtt_ms: u32,
    jitter_ms: u32,
    loss_pct: f32,
}

fn pick_net_profile(mix: NetMix, rng: &mut Rng) -> NetProfile {
    let r = rng.f();
    let (name, rtt, jitter, loss) = match mix {
        NetMix::Lan => ("lan", 0.0, 0, 0.0),
        NetMix::Realistic => {
            if r < 0.30 {
                ("fibre", rng.range(12.0, 35.0), 2, 0.0)
            } else if r < 0.70 {
                ("cable", rng.range(35.0, 80.0), 6, 0.3)
            } else if r < 0.90 {
                ("wifi", rng.range(80.0, 150.0), 15, 1.0)
            } else {
                ("mobile", rng.range(150.0, 260.0), 35, 3.0)
            }
        }
        NetMix::Bad => {
            if r < 0.40 {
                ("wifi", rng.range(80.0, 150.0), 20, 1.5)
            } else {
                ("mobile", rng.range(150.0, 320.0), 45, 4.0)
            }
        }
    };
    NetProfile {
        name,
        rtt_ms: rtt as u32,
        jitter_ms: jitter,
        loss_pct: loss,
    }
}

struct Mover {
    pos: [f32; 2],
    z: f32,
    heading: f32,
    speed: f32,
    cruise: f32,
    turn_rate: f32,
    accel: f32,
    home: [f32; 2],
    roam: f32,
    target: [f32; 2],
    pause_until: Option<Instant>,
}

impl Mover {
    fn vel(&self) -> [f32; 2] {
        [
            self.speed * self.heading.cos(),
            self.speed * self.heading.sin(),
        ]
    }

    fn step(&mut self, dt: f32, now: Instant, rng: &mut Rng, bounds: [f32; 4]) {
        if self.cruise <= 0.0 {
            self.speed = 0.0;
            return;
        }
        if let Some(until) = self.pause_until {
            self.speed = (self.speed - self.accel * 2.0 * dt).max(0.0);
            if now >= until {
                self.pause_until = None;
            }
        } else {
            let dx = self.target[0] - self.pos[0];
            let dy = self.target[1] - self.pos[1];
            let dist = (dx * dx + dy * dy).sqrt();
            if dist < 4.0 + self.speed {
                self.pick_target(rng, bounds);
                if rng.chance(0.4) {
                    self.pause_until = Some(now + Duration::from_secs_f32(rng.range(1.0, 8.0)));
                }
            }
            let want = dy.atan2(dx);
            let mut diff = (want - self.heading).rem_euclid(TAU);
            if diff > std::f32::consts::PI {
                diff -= TAU;
            }
            let max_turn = self.turn_rate * dt;
            self.heading = (self.heading + diff.clamp(-max_turn, max_turn)).rem_euclid(TAU);
            // Slow down for sharp turns like a person or a car would.
            let target_speed = if diff.abs() > 1.2 {
                self.cruise * 0.35
            } else {
                self.cruise
            };
            if self.speed < target_speed {
                self.speed = (self.speed + self.accel * dt).min(target_speed);
            } else {
                self.speed = (self.speed - self.accel * 1.5 * dt).max(target_speed);
            }
        }
        let v = self.vel();
        self.pos[0] = (self.pos[0] + v[0] * dt).clamp(bounds[0], bounds[2]);
        self.pos[1] = (self.pos[1] + v[1] * dt).clamp(bounds[1], bounds[3]);
    }

    fn pick_target(&mut self, rng: &mut Rng, bounds: [f32; 4]) {
        let a = rng.range(0.0, TAU);
        let r = self.roam * rng.f().sqrt();
        self.target = [
            (self.home[0] + r * a.cos()).clamp(bounds[0], bounds[2]),
            (self.home[1] + r * a.sin()).clamp(bounds[1], bounds[3]),
        ];
    }
}

// ---------------------------------------------------------------------------------------------
// Per-second statistics, kept per driver thread and merged at the end.
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Sec {
    online: u32,
    rtt: Vec<u32>,
    /// Measured RTT minus the simulated link RTT (what the server and load add).
    added_rtt: Vec<i32>,
    loss_sum: f32,
    loss_n: u32,
    rx_pps_sum: u64,
    rx_bytes: u64,
    tx_states: u64,
    snapshots: u64,
    visual_err_m: Vec<f32>,
    visual_delay_ms: Vec<f32>,
    render_samples: u64,
    hitches: u64,
    snaps_back: u64,
    extrapolated: u64,
    interp_samples: u64,
    max_extrap_ms: u32,
    near_truth: u64,
    near_seen: u64,
    peers_seen_sum: u64,
    peers_seen_n: u64,
    join_ms: Vec<u32>,
    joins: u32,
    join_fail: u32,
    drops: u32,
    quits: u32,
    force_tp: u32,
    chat_tx: u32,
    chat_rx: u64,
    voice_tx: u64,
    voice_rx: u64,
    shots: u32,
    damage_acks: u32,
    deaths: u32,
    respawns: u32,
    gen_lag_max_us: u64,
    event: Option<&'static str>,
    cheats: u32,
    cheaters_kicked: u32,
}

impl Sec {
    fn merge(&mut self, o: &Self) {
        self.online += o.online;
        self.rtt.extend_from_slice(&o.rtt);
        self.added_rtt.extend_from_slice(&o.added_rtt);
        self.loss_sum += o.loss_sum;
        self.loss_n += o.loss_n;
        self.rx_pps_sum += o.rx_pps_sum;
        self.rx_bytes += o.rx_bytes;
        self.tx_states += o.tx_states;
        self.snapshots += o.snapshots;
        self.visual_err_m.extend_from_slice(&o.visual_err_m);
        self.visual_delay_ms.extend_from_slice(&o.visual_delay_ms);
        self.render_samples += o.render_samples;
        self.hitches += o.hitches;
        self.snaps_back += o.snaps_back;
        self.extrapolated += o.extrapolated;
        self.interp_samples += o.interp_samples;
        self.max_extrap_ms = self.max_extrap_ms.max(o.max_extrap_ms);
        self.near_truth += o.near_truth;
        self.near_seen += o.near_seen;
        self.peers_seen_sum += o.peers_seen_sum;
        self.peers_seen_n += o.peers_seen_n;
        self.join_ms.extend_from_slice(&o.join_ms);
        self.joins += o.joins;
        self.join_fail += o.join_fail;
        self.drops += o.drops;
        self.quits += o.quits;
        self.force_tp += o.force_tp;
        self.chat_tx += o.chat_tx;
        self.chat_rx += o.chat_rx;
        self.voice_tx += o.voice_tx;
        self.voice_rx += o.voice_rx;
        self.shots += o.shots;
        self.damage_acks += o.damage_acks;
        self.deaths += o.deaths;
        self.respawns += o.respawns;
        self.gen_lag_max_us = self.gen_lag_max_us.max(o.gen_lag_max_us);
        if self.event.is_none() {
            self.event = o.event;
        }
        self.cheats += o.cheats;
        self.cheaters_kicked += o.cheaters_kicked;
    }
}

#[derive(Default)]
struct ThreadOut {
    secs: Vec<Sec>,
    disconnect_reasons: BTreeMap<String, u32>,
    join_fail_reasons: BTreeMap<String, u32>,
    cheater_kick_reasons: BTreeMap<String, u32>,
    vehicle_assigned: u32,
    vehicle_missing: u32,
    send_errors: u64,
    roles: BTreeMap<&'static str, u32>,
    nets: BTreeMap<&'static str, u32>,
}

impl ThreadOut {
    fn sec(&mut self, idx: usize) -> &mut Sec {
        if self.secs.len() <= idx {
            self.secs.resize_with(idx + 1, Sec::default);
        }
        &mut self.secs[idx]
    }
}

// ---------------------------------------------------------------------------------------------
// One simulated player.
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Waiting,
    Joining,
    Online,
    /// Left; may come back at the instant.
    Away(Option<Instant>),
}

struct PeerView {
    last_pos: [f32; 2],
    last_at: Instant,
}

struct Bot {
    idx: usize,
    nick: String,
    identity: PlayerIdentity,
    role: Role,
    net: NetProfile,
    bind_ip: Option<IpAddr>,
    transport: ClientTransport,
    phase: Phase,
    join_at: Instant,
    join_started: Instant,
    local_id: Option<PlayerId>,
    mover: Mover,
    rng: Rng,
    veh_net_id: NetEntityId,
    veh_requested_at: Option<Instant>,
    veh_reported: bool,
    peer_idx: HashMap<PlayerId, usize>,
    views: HashMap<PlayerId, PeerView>,
    next_render: Instant,
    next_sample: Instant,
    next_chat: Instant,
    next_bag: Instant,
    next_anim: Instant,
    talker: bool,
    natural_talker: bool,
    talk_until: Option<Instant>,
    next_talk: Instant,
    voice_seq: u32,
    voice_sent_until: Instant,
    fight_until: Option<Instant>,
    next_fight: Instant,
    next_shot: Instant,
    shot_seq: u32,
    bag_counter: i64,
    last_rx_bytes: u64,
    next_cheat: Instant,
    speedhack_until: Option<Instant>,
}

impl Bot {
    #[allow(clippy::too_many_arguments)]
    fn new(
        idx: usize,
        cfg: &SwarmConfig,
        bind_ip: Option<IpAddr>,
        join_at: Instant,
    ) -> Result<Self, String> {
        let mut rng = Rng::new(cfg.seed ^ (idx as u64).wrapping_mul(0xA24B_AED4_963E_E407));
        let role = if idx >= cfg.players.saturating_sub(cfg.cheaters) {
            let _ = Role::pick(&mut rng, cfg.role_mix);
            Role::Cheater
        } else {
            Role::pick(&mut rng, cfg.role_mix)
        };
        let net = pick_net_profile(cfg.net_mix, &mut rng);
        let b = cfg.map_bounds;
        let places = &cfg.places;
        let (home, roam_cap) = if !places.is_empty() && rng.chance(cfg.hotspot_share) {
            let total: f32 = places.iter().map(|p| p.weight).sum();
            let mut pick = rng.range(0.0, total);
            let mut chosen = &places[0];
            for p in places {
                if pick < p.weight {
                    chosen = p;
                    break;
                }
                pick -= p.weight;
            }
            let a = rng.range(0.0, TAU);
            let r = chosen.radius_m * rng.f().sqrt();
            (
                [chosen.pos[0] + r * a.cos(), chosen.pos[1] + r * a.sin()],
                chosen.radius_m,
            )
        } else {
            ([rng.range(b[0], b[2]), rng.range(b[1], b[3])], f32::MAX)
        };
        let (cruise, turn_rate, roam, accel) = role.motion(&mut rng);
        // People at a place stay around it on foot; drivers still roam the town.
        let roam = if role == Role::Driver {
            roam
        } else {
            roam.min(roam_cap.max(30.0))
        };
        let mut mover = Mover {
            pos: home,
            z: ground_z(places, home[0], home[1]) + 1.0,
            heading: rng.range(0.0, TAU),
            speed: 0.0,
            cruise,
            turn_rate,
            accel,
            home,
            roam,
            target: home,
            pause_until: None,
        };
        mover.pick_target(&mut rng, b);
        let identity =
            PlayerIdentity::generate().map_err(|e| format!("player {idx}: identity: {e}"))?;
        let talker = rng.chance(cfg.voice_share);
        let now = Instant::now();
        let chat_first = if cfg.chat_mean_secs > 0.0 {
            now + Duration::from_secs_f32(rng.exp(cfg.chat_mean_secs) + 5.0)
        } else {
            now + Duration::from_secs(u64::from(u32::MAX))
        };
        Ok(Self {
            idx,
            nick: human_nick(idx, cfg.seed),
            identity,
            role,
            net,
            bind_ip,
            transport: ClientTransport::new(),
            phase: Phase::Waiting,
            join_at,
            join_started: now,
            local_id: None,
            mover,
            veh_net_id: NetEntityId::NONE,
            veh_requested_at: None,
            veh_reported: false,
            peer_idx: HashMap::new(),
            views: HashMap::new(),
            next_render: now,
            next_sample: now,
            next_chat: chat_first,
            next_bag: now + Duration::from_secs_f32(rng.range(2.0, 12.0)),
            next_anim: now + Duration::from_secs_f32(rng.range(10.0, 40.0)),
            talker,
            natural_talker: talker,
            talk_until: None,
            next_talk: now + Duration::from_secs_f32(rng.range(3.0, 30.0)),
            voice_seq: 0,
            voice_sent_until: now,
            fight_until: None,
            next_fight: now + Duration::from_secs_f32(rng.range(5.0, 30.0)),
            next_shot: now,
            shot_seq: 0,
            bag_counter: 0,
            last_rx_bytes: 0,
            next_cheat: now + Duration::from_secs_f32(rng.range(10.0, 25.0)),
            speedhack_until: None,
            rng,
        })
    }

    fn start_connect(&mut self, cfg: &SwarmConfig, now: Instant) -> Result<(), String> {
        let mut t = ClientTransport::new();
        t.set_identity(self.identity.clone());
        t.set_timeouts(Duration::from_secs(20), Duration::from_secs(15));
        t.set_local_bind_ip(self.bind_ip);
        if self.net.rtt_ms > 0 || self.net.loss_pct > 0.0 {
            t.set_impairment(Some(NetImpairmentConfig {
                loss_pct: self.net.loss_pct,
                rtt_ms: self.net.rtt_ms,
                jitter_ms: self.net.jitter_ms,
                reorder_pct: 0.0,
                duplicate_pct: 0.0,
                mtu_bytes: 0,
                seed: self.rng.next_u64(),
            }));
        }
        self.transport = t;
        self.local_id = None;
        self.veh_net_id = NetEntityId::NONE;
        self.veh_requested_at = None;
        self.views.clear();
        self.peer_idx.clear();
        self.last_rx_bytes = 0;
        self.join_started = now;
        self.phase = Phase::Joining;
        self.transport
            .connect(&cfg.addr, self.nick.clone(), PED_MODEL)
            .map_err(|e| e.to_string())
    }

    fn local_state(&self, id: PlayerId) -> PlayerState {
        let v = self.mover.vel();
        let pos = [self.mover.pos[0], self.mover.pos[1], self.mover.z];
        let mut st = PlayerState {
            player_id: id,
            pos,
            heading: self.mover.heading,
            vel: [v[0], v[1], 0.0],
            ped_model: PED_MODEL,
            seat_idx: -1,
            ..PlayerState::default()
        };
        if self.role == Role::Fighter {
            st.weapon_hash = WEAPON_HASH;
        }
        if self.role == Role::Driver {
            st.seat_idx = 0;
            st.veh_model = VEHICLE_MODEL;
            st.veh_net_id = self.veh_net_id;
            st.veh_pos = pos;
            st.veh_heading = self.mover.heading;
        }
        st
    }

    fn vehicle_state(&self, id: PlayerId) -> VehicleState {
        let v = self.mover.vel();
        let half = self.mover.heading * 0.5;
        VehicleState {
            net_id: self.veh_net_id,
            owner: id,
            model: VEHICLE_MODEL,
            pos: [self.mover.pos[0], self.mover.pos[1], self.mover.z - 0.5],
            rot_quat: [0.0, 0.0, half.sin(), half.cos()],
            vel: [v[0], v[1], 0.0],
            seat_occupants: vec![(0, id)],
            ..VehicleState::default()
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Report.
// ---------------------------------------------------------------------------------------------

/// Distribution summary.
#[derive(Clone, Copy, Debug, Default)]
pub struct Dist {
    pub n: usize,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
}

fn dist<T: Copy + Into<f64>>(v: &[T]) -> Dist {
    if v.is_empty() {
        return Dist::default();
    }
    let mut s: Vec<f64> = v.iter().map(|&x| x.into()).collect();
    s.sort_by(f64::total_cmp);
    let n = s.len();
    let at = |p: usize| s[((n * p).div_ceil(100)).saturating_sub(1).min(n - 1)];
    Dist {
        n,
        p50: at(50),
        p95: at(95),
        p99: at(99),
        max: s[n - 1],
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(clippy::enum_variant_names)]
enum Chaos {
    DropStorm,
    VoiceStorm,
    RejoinStorm,
}

impl Chaos {
    fn label(self) -> &'static str {
        match self {
            Self::DropStorm => "chaos:drop_storm_30pct",
            Self::VoiceStorm => "chaos:everyone_talks_and_chats",
            Self::RejoinStorm => "chaos:quit_rejoin_storm_20pct",
        }
    }
}

/// Final result of [`run_swarm`].
#[derive(Clone, Debug, Default)]
pub struct SwarmReport {
    pub players: usize,
    pub net_mix: String,
    pub peak_online: u32,
    pub online_at_end: u32,
    pub join_time_ms: Dist,
    pub join_failures: u32,
    pub unexpected_disconnects: u32,
    pub churn_quits: u32,
    pub rtt_ms: Dist,
    pub added_rtt_ms: Dist,
    pub avg_loss_pct: f64,
    pub avg_rx_pps: f64,
    pub avg_rx_kbps: f64,
    pub visual_delay_ms: Dist,
    pub visual_err_m: Dist,
    pub hitches_per_min_per_peer: f64,
    pub snaps_back: u64,
    pub extrapolated_pct: f64,
    pub max_extrapolation_ms: u32,
    pub near_visible_pct: f64,
    pub avg_peers_seen: f64,
    pub force_teleports: u32,
    pub chat_tx: u64,
    pub chat_rx: u64,
    pub voice_tx: u64,
    pub voice_rx: u64,
    pub shots: u64,
    pub damage_acks: u64,
    pub vehicles_assigned: u32,
    pub vehicles_missing: u32,
    pub send_errors: u64,
    pub generator_lag_ms: Dist,
    pub generator_overloaded: bool,
    pub disconnect_reasons: BTreeMap<String, u32>,
    pub join_fail_reasons: BTreeMap<String, u32>,
    pub cheaters: usize,
    pub cheat_actions: u32,
    pub cheaters_kicked: u32,
    pub cheater_kick_reasons: BTreeMap<String, u32>,
    pub roles: BTreeMap<String, u32>,
    pub nets: BTreeMap<String, u32>,
}

fn dist_json(d: &Dist) -> String {
    format!(
        "{{\"n\":{},\"p50\":{:.2},\"p95\":{:.2},\"p99\":{:.2},\"max\":{:.2}}}",
        d.n, d.p50, d.p95, d.p99, d.max
    )
}

fn map_json<V: std::fmt::Display>(m: &BTreeMap<String, V>) -> String {
    let items: Vec<String> = m
        .iter()
        .map(|(k, v)| format!("\"{}\":{}", json_escape(k), v))
        .collect();
    format!("{{{}}}", items.join(","))
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

impl SwarmReport {
    /// Problems a real player would notice, worst first. Empty = looks healthy.
    pub fn problems(&self) -> Vec<String> {
        let mut p = Vec::new();
        if self.generator_overloaded {
            p.push(format!(
                "load generator itself fell behind (p99 {:.0} ms late): give it more CPU cores before trusting the other numbers",
                self.generator_lag_ms.p99
            ));
        }
        if self.join_failures > 0 {
            p.push(format!("{} joins failed", self.join_failures));
        }
        if self.unexpected_disconnects > 0 {
            p.push(format!(
                "{} players were disconnected by the server or timed out",
                self.unexpected_disconnects
            ));
        }
        if self.peak_online < self.players as u32 {
            p.push(format!(
                "only {} of {} players were online at once",
                self.peak_online, self.players
            ));
        }
        if self.added_rtt_ms.p95 > 50.0 {
            p.push(format!(
                "server adds {:.0} ms round trip at p95 (lag on top of the players' own connections)",
                self.added_rtt_ms.p95
            ));
        }
        if self.visual_delay_ms.p95 > 400.0 {
            p.push(format!(
                "players see others {:.0} ms in the past at p95",
                self.visual_delay_ms.p95
            ));
        }
        if self.hitches_per_min_per_peer > 1.0 {
            p.push(format!(
                "{:.1} visible hitches per minute per nearby player (stutter)",
                self.hitches_per_min_per_peer
            ));
        }
        if self.snaps_back > 0 {
            p.push(format!("{} rubber-band snaps seen", self.snaps_back));
        }
        if self.near_visible_pct < 95.0 && self.near_visible_pct > 0.0 {
            p.push(format!(
                "only {:.1}% of players within {NEAR_M:.0} m are visible",
                self.near_visible_pct
            ));
        }
        if self.force_teleports > 0 {
            p.push(format!(
                "{} server force-teleports (anticheat corrections)",
                self.force_teleports
            ));
        }
        if self.vehicles_missing > 0 {
            p.push(format!(
                "{} drivers never got their car from the server",
                self.vehicles_missing
            ));
        }
        p
    }

    pub fn to_json(&self) -> String {
        let problems: Vec<String> = self
            .problems()
            .iter()
            .map(|s| format!("\"{}\"", json_escape(s)))
            .collect();
        format!(
            concat!(
                "{{\"players\":{},\"net_mix\":\"{}\",\"peak_online\":{},\"online_at_end\":{},",
                "\"join_time_ms\":{},\"join_failures\":{},\"unexpected_disconnects\":{},\"churn_quits\":{},",
                "\"rtt_ms\":{},\"added_rtt_ms\":{},\"avg_loss_pct\":{:.3},\"avg_rx_pps\":{:.1},\"avg_rx_kbps\":{:.1},",
                "\"visual_delay_ms\":{},\"visual_err_m\":{},\"hitches_per_min_per_peer\":{:.3},\"snaps_back\":{},",
                "\"extrapolated_pct\":{:.2},\"max_extrapolation_ms\":{},\"near_visible_pct\":{:.2},\"avg_peers_seen\":{:.1},",
                "\"force_teleports\":{},\"chat_tx\":{},\"chat_rx\":{},\"voice_tx\":{},\"voice_rx\":{},\"shots\":{},\"damage_acks\":{},",
                "\"vehicles_assigned\":{},\"vehicles_missing\":{},\"send_errors\":{},\"generator_lag_ms\":{},\"generator_overloaded\":{},",
                "\"cheaters\":{},\"cheat_actions\":{},\"cheaters_kicked\":{},\"cheater_kick_reasons\":{},",
                "\"disconnect_reasons\":{},\"join_fail_reasons\":{},\"roles\":{},\"nets\":{},\"problems\":[{}]}}"
            ),
            self.players,
            self.net_mix,
            self.peak_online,
            self.online_at_end,
            dist_json(&self.join_time_ms),
            self.join_failures,
            self.unexpected_disconnects,
            self.churn_quits,
            dist_json(&self.rtt_ms),
            dist_json(&self.added_rtt_ms),
            self.avg_loss_pct,
            self.avg_rx_pps,
            self.avg_rx_kbps,
            dist_json(&self.visual_delay_ms),
            dist_json(&self.visual_err_m),
            self.hitches_per_min_per_peer,
            self.snaps_back,
            self.extrapolated_pct,
            self.max_extrapolation_ms,
            self.near_visible_pct,
            self.avg_peers_seen,
            self.force_teleports,
            self.chat_tx,
            self.chat_rx,
            self.voice_tx,
            self.voice_rx,
            self.shots,
            self.damage_acks,
            self.vehicles_assigned,
            self.vehicles_missing,
            self.send_errors,
            dist_json(&self.generator_lag_ms),
            self.generator_overloaded,
            self.cheaters,
            self.cheat_actions,
            self.cheaters_kicked,
            map_json(&self.cheater_kick_reasons),
            map_json(&self.disconnect_reasons),
            map_json(&self.join_fail_reasons),
            map_json(&self.roles),
            map_json(&self.nets),
            problems.join(","),
        )
    }

    pub fn format_table(&self) -> String {
        let mut o = String::new();
        let _ = writeln!(
            o,
            "=== AmericasM swarm: {} simulated players ({} network) ===",
            self.players, self.net_mix
        );
        let _ = writeln!(
            o,
            "Online            : peak {} / end {} (join p50 {:.0} ms, p99 {:.0} ms, {} failed)",
            self.peak_online,
            self.online_at_end,
            self.join_time_ms.p50,
            self.join_time_ms.p99,
            self.join_failures
        );
        let _ = writeln!(
            o,
            "Disconnects       : {} unexpected, {} churn quits",
            self.unexpected_disconnects, self.churn_quits
        );
        let _ = writeln!(
            o,
            "RTT               : p50 {:.0} / p95 {:.0} / p99 {:.0} ms (server-added p50 {:.0} / p95 {:.0} / p99 {:.0} ms)",
            self.rtt_ms.p50,
            self.rtt_ms.p95,
            self.rtt_ms.p99,
            self.added_rtt_ms.p50,
            self.added_rtt_ms.p95,
            self.added_rtt_ms.p99
        );
        let _ = writeln!(
            o,
            "Downlink          : {:.1} pkt/s, {:.1} kbit/s per player, loss {:.2}%",
            self.avg_rx_pps, self.avg_rx_kbps, self.avg_loss_pct
        );
        let _ = writeln!(
            o,
            "What players see  : others {:.0} ms behind (p95 {:.0}, p99 {:.0}), error p95 {:.1} m",
            self.visual_delay_ms.p50,
            self.visual_delay_ms.p95,
            self.visual_delay_ms.p99,
            self.visual_err_m.p95
        );
        let _ = writeln!(
            o,
            "Smoothness        : {:.2} hitches/min/peer, {} snaps back, {:.2}% extrapolated (max {} ms)",
            self.hitches_per_min_per_peer,
            self.snaps_back,
            self.extrapolated_pct,
            self.max_extrapolation_ms
        );
        let _ = writeln!(
            o,
            "Visibility        : {:.1}% of players within {NEAR_M:.0} m visible, {:.1} peers streamed to each player on average",
            self.near_visible_pct, self.avg_peers_seen
        );
        let _ = writeln!(
            o,
            "Traffic           : chat {}/{} tx/rx, voice {}/{} frames, {} shots, {} damage acks",
            self.chat_tx, self.chat_rx, self.voice_tx, self.voice_rx, self.shots, self.damage_acks
        );
        let _ = writeln!(
            o,
            "Cars              : {} assigned, {} missing; {} force-teleports; {} send errors",
            self.vehicles_assigned, self.vehicles_missing, self.force_teleports, self.send_errors
        );
        let _ = writeln!(
            o,
            "Load generator    : p99 {:.1} ms late{}",
            self.generator_lag_ms.p99,
            if self.generator_overloaded {
                " (OVERLOADED)"
            } else {
                ""
            }
        );
        if self.cheaters > 0 {
            let _ = writeln!(
                o,
                "Cheaters          : {} cheating players, {} cheat actions, {} kicked by the server",
                self.cheaters, self.cheat_actions, self.cheaters_kicked
            );
            for (k, v) in &self.cheater_kick_reasons {
                let _ = writeln!(o, "  {v:>5} x {k}");
            }
        }
        if !self.disconnect_reasons.is_empty() {
            let _ = writeln!(o, "Disconnect reasons:");
            for (k, v) in &self.disconnect_reasons {
                let _ = writeln!(o, "  {v:>5} x {k}");
            }
        }
        if !self.join_fail_reasons.is_empty() {
            let _ = writeln!(o, "Join failure reasons:");
            for (k, v) in &self.join_fail_reasons {
                let _ = writeln!(o, "  {v:>5} x {k}");
            }
        }
        let problems = self.problems();
        if problems.is_empty() {
            let _ = writeln!(o, "Verdict           : no player-visible problems found");
        } else {
            let _ = writeln!(o, "Problems:");
            for p in problems {
                let _ = writeln!(o, "  - {p}");
            }
        }
        o
    }
}

// ---------------------------------------------------------------------------------------------
// Runner.
// ---------------------------------------------------------------------------------------------

fn source_ip_for(idx: usize) -> IpAddr {
    let k = idx + 1;
    IpAddr::V4(Ipv4Addr::new(127, 10, (k / 250) as u8, (k % 250 + 1) as u8))
}

fn resolve(addr: &str) -> Result<SocketAddr, String> {
    addr.to_socket_addrs()
        .map_err(|e| format!("cannot resolve {addr}: {e}"))?
        .next()
        .ok_or_else(|| format!("no address for {addr}"))
}

fn normalize_reason(r: &str) -> String {
    // Collapse numbers so "timed out after 15.2 s" and "... 15.4 s" count together.
    let mut out = String::with_capacity(r.len());
    let mut last_digit = false;
    for ch in r.chars().take(160) {
        if ch.is_ascii_digit() {
            if !last_digit {
                out.push('#');
            }
            last_digit = true;
        } else {
            if !(last_digit && ch == '.') {
                out.push(ch);
            }
            last_digit = false;
        }
    }
    out
}

struct Shared {
    truth: Vec<TruthSlot>,
    /// Simulated player nickname -> index (real players are not in it and are not scored).
    nicks: HashMap<String, usize>,
    online: AtomicUsize,
    joined_ever: AtomicUsize,
    failed: AtomicUsize,
    disconnects: AtomicUsize,
    stop: AtomicBool,
    measure_from: AtomicU64,
}

/// Runs the swarm and returns the report. Blocks for join time + `duration_secs`.
pub fn run_swarm(cfg: &SwarmConfig) -> Result<SwarmReport, String> {
    if cfg.players == 0 {
        return Err("players must be >= 1".to_owned());
    }
    if cfg.players > 60_000 {
        return Err("at most 60000 players".to_owned());
    }
    let target = resolve(&cfg.addr)?;
    let spread = cfg.spread_source_ips && target.ip().is_loopback() && target.is_ipv4();
    let threads = if cfg.threads == 0 {
        thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get)
    } else {
        cfg.threads
    }
    .clamp(1, cfg.players);
    let tick = Duration::from_secs_f64(1.0 / f64::from(cfg.tick_hz.clamp(5, 120)));
    let join_rate = cfg.join_rate.max(0.1);

    let start = Instant::now() + Duration::from_millis(200);
    let join_secs = cfg.players as f32 / join_rate;
    let measure_from = start + Duration::from_secs_f32(join_secs + 5.0);
    let end = measure_from + Duration::from_secs(cfg.duration_secs);

    let shared = Arc::new(Shared {
        truth: (0..cfg.players).map(|_| TruthSlot::new()).collect(),
        nicks: (0..cfg.players)
            .map(|i| (human_nick(i, cfg.seed), i))
            .collect(),
        online: AtomicUsize::new(0),
        joined_ever: AtomicUsize::new(0),
        failed: AtomicUsize::new(0),
        disconnects: AtomicUsize::new(0),
        stop: AtomicBool::new(false),
        measure_from: AtomicU64::new(0),
    });

    // Build bots, interleaved over threads so joins spread over all of them.
    let mut per_thread: Vec<Vec<Bot>> = (0..threads).map(|_| Vec::new()).collect();
    for idx in 0..cfg.players {
        let join_at = start + Duration::from_secs_f32(idx as f32 / join_rate);
        let ip = spread.then(|| source_ip_for(idx));
        per_thread[idx % threads].push(Bot::new(idx, cfg, ip, join_at)?);
    }

    eprintln!(
        "swarm: {} players -> {} on {} threads, joining at {:.1}/s (~{:.0} s), then measuring {} s; {} source IPs; network {}",
        cfg.players,
        cfg.addr,
        threads,
        join_rate,
        join_secs,
        cfg.duration_secs,
        if spread { "one per player" } else { "shared" },
        cfg.net_mix.as_str()
    );

    let progress = {
        let shared = Arc::clone(&shared);
        let every = cfg.progress_secs;
        let players = cfg.players;
        thread::spawn(move || {
            if every == 0 {
                return;
            }
            let t0 = Instant::now();
            while !shared.stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_secs(every));
                eprintln!(
                    "[{:>5.0}s] online {}/{}  joined {}  join-failed {}  disconnects {}",
                    t0.elapsed().as_secs_f32(),
                    shared.online.load(Ordering::Relaxed),
                    players,
                    shared.joined_ever.load(Ordering::Relaxed),
                    shared.failed.load(Ordering::Relaxed),
                    shared.disconnects.load(Ordering::Relaxed),
                );
            }
        })
    };

    let outs: Vec<ThreadOut> = thread::scope(|scope| {
        let handles: Vec<_> = per_thread
            .into_iter()
            .map(|bots| {
                let shared = Arc::clone(&shared);
                scope.spawn(move || drive(bots, cfg, &shared, start, measure_from, end, tick))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join())
            .collect::<Result<Vec<_>, _>>()
    })
    .map_err(|_| "a swarm driver thread panicked (load generator bug, see stderr)".to_owned())?;
    shared.stop.store(true, Ordering::Relaxed);
    let _ = progress.join();
    let _ = shared.measure_from.load(Ordering::Relaxed);

    // Merge.
    let mut secs: Vec<Sec> = Vec::new();
    let mut report = SwarmReport {
        players: cfg.players,
        net_mix: cfg.net_mix.as_str().to_owned(),
        ..SwarmReport::default()
    };
    for o in &outs {
        if secs.len() < o.secs.len() {
            secs.resize_with(o.secs.len(), Sec::default);
        }
        for (i, s) in o.secs.iter().enumerate() {
            secs[i].merge(s);
        }
        for (k, v) in &o.disconnect_reasons {
            *report.disconnect_reasons.entry(k.clone()).or_default() += v;
        }
        for (k, v) in &o.join_fail_reasons {
            *report.join_fail_reasons.entry(k.clone()).or_default() += v;
        }
        for (k, v) in &o.cheater_kick_reasons {
            *report.cheater_kick_reasons.entry(k.clone()).or_default() += v;
        }
        for (k, v) in &o.roles {
            *report.roles.entry((*k).to_owned()).or_default() += v;
        }
        for (k, v) in &o.nets {
            *report.nets.entry((*k).to_owned()).or_default() += v;
        }
        report.vehicles_assigned += o.vehicle_assigned;
        report.vehicles_missing += o.vehicle_missing;
        report.send_errors += o.send_errors;
    }

    let measure_sec = measure_from.saturating_duration_since(start).as_secs() as usize;
    let mut steady = Sec::default();
    let mut all = Sec::default();
    let mut gen_lag: Vec<f64> = Vec::new();
    for (i, s) in secs.iter().enumerate() {
        all.merge(s);
        if i >= measure_sec {
            steady.merge(s);
            gen_lag.push(s.gen_lag_max_us as f64 / 1000.0);
        }
        report.peak_online = report.peak_online.max(s.online);
    }
    // The last second is cut short by the stop, so take the one before it.
    report.online_at_end = secs
        .iter()
        .rev()
        .filter(|s| s.online > 0)
        .nth(1)
        .map_or(0, |s| s.online);
    report.join_time_ms = dist(&all.join_ms);
    report.join_failures = all.join_fail;
    report.unexpected_disconnects = all.drops;
    report.churn_quits = all.quits;
    report.rtt_ms = dist(&steady.rtt);
    report.added_rtt_ms = dist(&steady.added_rtt);
    report.avg_loss_pct = if steady.loss_n > 0 {
        f64::from(steady.loss_sum) / f64::from(steady.loss_n)
    } else {
        0.0
    };
    let player_secs = secs
        .iter()
        .skip(measure_sec)
        .map(|s| u64::from(s.online))
        .sum::<u64>()
        .max(1) as f64;
    report.avg_rx_pps = steady.rx_pps_sum as f64 / f64::from(steady.loss_n.max(1));
    report.avg_rx_kbps = steady.rx_bytes as f64 * 8.0 / 1000.0 / player_secs;
    report.visual_delay_ms = dist(&steady.visual_delay_ms);
    report.visual_err_m = dist(&steady.visual_err_m);
    // Each render sample is one peer for 50 ms.
    let peer_minutes = steady.render_samples as f64 * RENDER_INTERVAL.as_secs_f64() / 60.0;
    report.hitches_per_min_per_peer = if peer_minutes > 0.0 {
        steady.hitches as f64 / peer_minutes
    } else {
        0.0
    };
    report.snaps_back = steady.snaps_back;
    report.extrapolated_pct = if steady.interp_samples > 0 {
        steady.extrapolated as f64 * 100.0 / steady.interp_samples as f64
    } else {
        0.0
    };
    report.max_extrapolation_ms = steady.max_extrap_ms;
    report.near_visible_pct = if steady.near_truth > 0 {
        steady.near_seen as f64 * 100.0 / steady.near_truth as f64
    } else {
        100.0
    };
    report.avg_peers_seen = if steady.peers_seen_n > 0 {
        steady.peers_seen_sum as f64 / steady.peers_seen_n as f64
    } else {
        0.0
    };
    report.force_teleports = all.force_tp;
    report.cheaters = cfg.cheaters;
    report.cheat_actions = all.cheats;
    report.cheaters_kicked = all.cheaters_kicked;
    report.chat_tx = u64::from(all.chat_tx);
    report.chat_rx = all.chat_rx;
    report.voice_tx = all.voice_tx;
    report.voice_rx = all.voice_rx;
    report.shots = u64::from(all.shots);
    report.damage_acks = u64::from(all.damage_acks);
    report.generator_lag_ms = dist(&gen_lag);
    report.generator_overloaded = report.generator_lag_ms.p95 > 2.0 * tick.as_secs_f64() * 1000.0;

    if let Some(path) = &cfg.timeline_csv {
        let mut csv = String::from(
            "t_s,phase,online,joins,join_fail,drops,quits,rtt_p50,rtt_p99,added_rtt_p50,added_rtt_p95,added_rtt_p99,loss_pct,rx_pps,rx_kbps,visual_delay_p50,visual_delay_p95,visual_err_p95_m,hitches,snaps_back,extrap_pct,near_visible_pct,peers_seen,force_tp,chat_rx,voice_tx,voice_rx,shots,damage_acks,gen_lag_ms,event\n",
        );
        for (i, s) in secs.iter().enumerate() {
            let rtt = dist(&s.rtt);
            let added = dist(&s.added_rtt);
            let vd = dist(&s.visual_delay_ms);
            let ve = dist(&s.visual_err_m);
            let _ = writeln!(
                csv,
                "{i},{},{},{},{},{},{},{:.0},{:.0},{:.0},{:.0},{:.0},{:.3},{:.1},{:.1},{:.0},{:.0},{:.2},{},{},{:.2},{:.1},{:.1},{},{},{},{},{},{},{:.2},{}",
                if i >= measure_sec { "steady" } else { "join" },
                s.online,
                s.joins,
                s.join_fail,
                s.drops,
                s.quits,
                rtt.p50,
                rtt.p99,
                added.p50,
                added.p95,
                added.p99,
                if s.loss_n > 0 {
                    f64::from(s.loss_sum) / f64::from(s.loss_n)
                } else {
                    0.0
                },
                if s.loss_n > 0 {
                    s.rx_pps_sum as f64 / f64::from(s.loss_n)
                } else {
                    0.0
                },
                if s.online > 0 {
                    s.rx_bytes as f64 * 8.0 / 1000.0 / f64::from(s.online)
                } else {
                    0.0
                },
                vd.p50,
                vd.p95,
                ve.p95,
                s.hitches,
                s.snaps_back,
                if s.interp_samples > 0 {
                    s.extrapolated as f64 * 100.0 / s.interp_samples as f64
                } else {
                    0.0
                },
                if s.near_truth > 0 {
                    s.near_seen as f64 * 100.0 / s.near_truth as f64
                } else {
                    100.0
                },
                if s.peers_seen_n > 0 {
                    s.peers_seen_sum as f64 / s.peers_seen_n as f64
                } else {
                    0.0
                },
                s.force_tp,
                s.chat_rx,
                s.voice_tx,
                s.voice_rx,
                s.shots,
                s.damage_acks,
                s.gen_lag_max_us as f64 / 1000.0,
                s.event.unwrap_or(""),
            );
        }
        std::fs::write(path, csv).map_err(|e| format!("write {}: {e}", path.display()))?;
    }
    if let Some(path) = &cfg.summary_json {
        std::fs::write(path, report.to_json() + "\n")
            .map_err(|e| format!("write {}: {e}", path.display()))?;
    }
    Ok(report)
}

#[allow(clippy::too_many_lines)]
fn drive(
    mut bots: Vec<Bot>,
    cfg: &SwarmConfig,
    shared: &Shared,
    start: Instant,
    measure_from: Instant,
    end: Instant,
    tick: Duration,
) -> ThreadOut {
    let mut out = ThreadOut::default();
    for b in &bots {
        *out.roles.entry(b.role.label()).or_default() += 1;
        *out.nets.entry(b.net.name).or_default() += 1;
    }
    let bounds = cfg.map_bounds;
    let churn_per_sec = (cfg.churn_pct_per_min / 100.0 / 60.0).max(0.0);
    let mut next_tick = start;
    let mut last_step = start;
    let mut next_second = start + Duration::from_secs(1);
    let mut voice_payload = [0u8; 96];
    let mut second_lag_us = 0u64;
    // Chaos storms at fixed points of the measured window, the same instant on every thread.
    let window = end.saturating_duration_since(measure_from);
    let mut chaos: Vec<(Instant, Chaos)> = if cfg.chaos {
        vec![
            (measure_from + window.mul_f32(0.25), Chaos::DropStorm),
            (measure_from + window.mul_f32(0.50), Chaos::VoiceStorm),
            (measure_from + window.mul_f32(0.70), Chaos::RejoinStorm),
        ]
    } else {
        Vec::new()
    };

    while Instant::now() < end {
        let now = Instant::now();
        let sec_idx = now.saturating_duration_since(start).as_secs() as usize;
        let steady = now >= measure_from;
        let do_tick = now >= next_tick;
        if do_tick {
            let lag = now.saturating_duration_since(next_tick);
            second_lag_us = second_lag_us.max(lag.as_micros() as u64);
            next_tick += tick;
            if now.saturating_duration_since(next_tick) > tick * 4 {
                next_tick = now + tick;
            }
        }
        let dt = now.saturating_duration_since(last_step).as_secs_f32();
        if do_tick {
            last_step = now;
        }
        let per_second = now >= next_second;
        if per_second {
            next_second += Duration::from_secs(1);
        }
        let fire: Option<Chaos> = match chaos.first() {
            Some(&(at, kind)) if now >= at => {
                chaos.remove(0);
                out.sec(sec_idx).event = Some(kind.label());
                Some(kind)
            }
            _ => None,
        };

        for b in &mut bots {
            match b.phase {
                Phase::Waiting => {
                    if now >= b.join_at
                        && let Err(e) = b.start_connect(cfg, now)
                    {
                        *out.join_fail_reasons
                            .entry(normalize_reason(&e))
                            .or_default() += 1;
                        out.sec(sec_idx).join_fail += 1;
                        shared.failed.fetch_add(1, Ordering::Relaxed);
                        b.phase = Phase::Away(None);
                    }
                    continue;
                }
                Phase::Away(back) => {
                    if back.is_some_and(|t| now >= t)
                        && let Err(e) = b.start_connect(cfg, now)
                    {
                        *out.join_fail_reasons
                            .entry(normalize_reason(&e))
                            .or_default() += 1;
                        out.sec(sec_idx).join_fail += 1;
                        b.phase = Phase::Away(None);
                    }
                    continue;
                }
                Phase::Joining | Phase::Online => {}
            }

            let polled = b.transport.poll();
            for ev in polled.events {
                match ev {
                    ClientEvent::Connected {
                        local_player_id, ..
                    } => {
                        b.local_id = Some(local_player_id);
                        b.phase = Phase::Online;
                        shared.online.fetch_add(1, Ordering::Relaxed);
                        shared.joined_ever.fetch_add(1, Ordering::Relaxed);
                        // Cheaters jump around on purpose; they are not scored as normal players.
                        if b.role != Role::Cheater {
                            shared.truth[b.idx].online.store(true, Ordering::Relaxed);
                        }
                        let s = out.sec(sec_idx);
                        s.joins += 1;
                        s.join_ms
                            .push(now.saturating_duration_since(b.join_started).as_millis() as u32);
                        let st = b.local_state(local_player_id);
                        let _ = b.transport.send_local_state(&st);
                        if b.role == Role::Driver {
                            b.veh_requested_at = Some(now);
                        }
                    }
                    ClientEvent::Disconnected { reason } => {
                        let key = normalize_reason(&reason);
                        if b.phase == Phase::Online {
                            shared.online.fetch_sub(1, Ordering::Relaxed);
                            shared.disconnects.fetch_add(1, Ordering::Relaxed);
                            shared.truth[b.idx].online.store(false, Ordering::Relaxed);
                            if b.role == Role::Cheater {
                                *out.cheater_kick_reasons.entry(key).or_default() += 1;
                                out.sec(sec_idx).cheaters_kicked += 1;
                            } else {
                                *out.disconnect_reasons.entry(key).or_default() += 1;
                                out.sec(sec_idx).drops += 1;
                            }
                        } else {
                            shared.failed.fetch_add(1, Ordering::Relaxed);
                            *out.join_fail_reasons.entry(key).or_default() += 1;
                            out.sec(sec_idx).join_fail += 1;
                        }
                        // A real player would try again after a short while.
                        let back = now + Duration::from_secs_f32(b.rng.range(5.0, 20.0));
                        b.phase = Phase::Away(Some(back));
                    }
                    ClientEvent::SnapshotReceived { .. } => out.sec(sec_idx).snapshots += 1,
                    ClientEvent::Chat { .. } => out.sec(sec_idx).chat_rx += 1,
                    _ => {}
                }
            }
            if b.phase != Phase::Online || b.transport.status() != ConnectionStatus::Connected {
                continue;
            }
            let Some(local_id) = b.local_id else { continue };

            // Keep the client's queues drained like the game does.
            let _ = b.transport.drain_state_bag_deltas();
            let _ = b.transport.drain_instance_var_changes();
            let voice_in = b.transport.drain_voice_frames().len() as u64;
            let tps = b.transport.drain_force_teleports();
            {
                let s = out.sec(sec_idx);
                s.voice_rx += voice_in;
                s.force_tp += tps.len() as u32;
            }
            for tp in tps {
                // Obey the server like the game does.
                b.mover.pos = [tp.pos[0], tp.pos[1]];
                b.mover.z = tp.pos[2];
                b.mover.speed = 0.0;
            }
            for ev in b.transport.drain_world_events() {
                let s = out.sec(sec_idx);
                match ev {
                    WorldSyncEvent::DamageAck(_) => s.damage_acks += 1,
                    WorldSyncEvent::PlayerDied(_) => s.deaths += 1,
                    WorldSyncEvent::ServerRespawn(_) => s.respawns += 1,
                    _ => {}
                }
            }
            for _ in b.transport.drain_vehicle_motion() {}

            match fire {
                Some(Chaos::DropStorm) if b.rng.chance(0.3) => {
                    // Connection loss for 30% at once (an ISP hiccup), all back 8-15 s later.
                    b.transport = ClientTransport::new();
                    b.phase =
                        Phase::Away(Some(now + Duration::from_secs_f32(b.rng.range(8.0, 15.0))));
                    shared.online.fetch_sub(1, Ordering::Relaxed);
                    shared.truth[b.idx].online.store(false, Ordering::Relaxed);
                    out.sec(sec_idx).quits += 1;
                    continue;
                }
                Some(Chaos::VoiceStorm) => {
                    b.talker = true;
                    b.talk_until = Some(now + Duration::from_secs(10));
                    b.voice_sent_until = now;
                    b.next_chat = now + Duration::from_secs_f32(b.rng.range(0.0, 3.0));
                }
                Some(Chaos::RejoinStorm) if b.rng.chance(0.2) => {
                    // Quit and come straight back with the same identity (game restart / alt-F4).
                    b.transport.disconnect("player quit");
                    b.transport = ClientTransport::new();
                    b.phase =
                        Phase::Away(Some(now + Duration::from_secs_f32(b.rng.range(0.5, 2.0))));
                    shared.online.fetch_sub(1, Ordering::Relaxed);
                    shared.truth[b.idx].online.store(false, Ordering::Relaxed);
                    out.sec(sec_idx).quits += 1;
                    continue;
                }
                _ => {}
            }

            // Churn: some players leave (cleanly or by losing connection) and come back later.
            if per_second && churn_per_sec > 0.0 && b.rng.chance(churn_per_sec) {
                let back = b
                    .rng
                    .chance(0.5)
                    .then(|| now + Duration::from_secs_f32(b.rng.range(10.0, 60.0)));
                if b.rng.chance(0.7) {
                    b.transport.disconnect("player quit");
                }
                // A hard drop just stops sending; the server must time the player out.
                b.transport = ClientTransport::new();
                b.phase = Phase::Away(back);
                shared.online.fetch_sub(1, Ordering::Relaxed);
                shared.truth[b.idx].online.store(false, Ordering::Relaxed);
                out.sec(sec_idx).quits += 1;
                continue;
            }

            if b.role == Role::Cheater && steady {
                if b.speedhack_until.is_some_and(|t| now >= t) {
                    b.speedhack_until = None;
                    b.mover.cruise = 6.0;
                }
                if now >= b.next_cheat {
                    b.next_cheat = now + Duration::from_secs_f32(b.rng.range(12.0, 25.0));
                    let s = out.sec(sec_idx);
                    s.cheats += 1;
                    match b.rng.next_u64() % 3 {
                        0 => {
                            // Teleport 300 m in one packet.
                            b.mover.pos[0] += 300.0 * b.mover.heading.cos();
                            b.mover.pos[1] += 300.0 * b.mover.heading.sin();
                        }
                        1 => {
                            // Speed hack: 45 m/s on foot for 4 s.
                            b.mover.cruise = 45.0;
                            b.mover.speed = 45.0;
                            b.mover.accel = 200.0;
                            b.speedhack_until = Some(now + Duration::from_secs(4));
                        }
                        _ => {
                            for i in 0..15 {
                                let _ = b.transport.send_chat(&format!("BUY CHEAP MONEY {i}"));
                            }
                        }
                    }
                }
            }

            // Movement + state at the client send rate.
            if do_tick {
                b.mover.step(dt.min(0.25), now, &mut b.rng, bounds);
                shared.truth[b.idx].store(b.mover.pos, b.mover.vel());
                let st = b.local_state(local_id);
                match b.transport.send_local_state(&st) {
                    Ok(()) => out.sec(sec_idx).tx_states += 1,
                    Err(_) => out.send_errors += 1,
                }
                if b.role == Role::Driver {
                    if !b.veh_net_id.is_valid() {
                        let found = b.transport.vehicles().values().find(|v| {
                            v.owner == local_id
                                || v.seat_occupants
                                    .iter()
                                    .any(|&(seat, p)| seat == 0 && p == local_id)
                        });
                        if let Some(v) = found {
                            b.veh_net_id = v.net_id;
                            out.vehicle_assigned += 1;
                            b.veh_reported = true;
                        } else if !b.veh_reported
                            && b.veh_requested_at.is_some_and(|t| {
                                now.saturating_duration_since(t) > Duration::from_secs(10)
                            })
                        {
                            out.vehicle_missing += 1;
                            b.veh_reported = true;
                        }
                    }
                    if b.veh_net_id.is_valid() {
                        let vs = b.vehicle_state(local_id);
                        if b.transport.send_vehicle_state(&vs).is_err() {
                            out.send_errors += 1;
                        }
                    }
                }
            }

            // Voice: 20 ms Opus-sized frames while talking.
            if b.talker {
                match b.talk_until {
                    Some(until) if now < until => {
                        let mut sent = 0u64;
                        while b.voice_sent_until <= now && sent < 4 {
                            b.voice_seq = b.voice_seq.wrapping_add(1);
                            let len = 40 + (b.rng.next_u64() % 40) as usize;
                            for byte in voice_payload.iter_mut().take(len) {
                                *byte = b.rng.next_u64() as u8;
                            }
                            let frame = VoiceFrame {
                                speaker_id: local_id,
                                seq: b.voice_seq,
                                codec_id: 0,
                                sample_rate: 48_000,
                                channels: 1,
                                range: VoiceRange::Normal,
                                radio_freq: 0,
                                data: voice_payload[..len].to_vec(),
                            };
                            if b.transport.send_voice_frame(&frame).is_ok() {
                                sent += 1;
                            }
                            b.voice_sent_until += Duration::from_millis(20);
                        }
                        out.sec(sec_idx).voice_tx += sent;
                    }
                    Some(_) => {
                        b.talk_until = None;
                        b.talker = b.natural_talker;
                        b.next_talk = now + Duration::from_secs_f32(b.rng.range(10.0, 60.0));
                    }
                    None if now >= b.next_talk => {
                        b.talk_until = Some(now + Duration::from_secs_f32(b.rng.range(1.5, 6.0)));
                        b.voice_sent_until = now;
                    }
                    None => {}
                }
            }

            // Fighters: short fire fights at the nearest player they can see.
            if b.role == Role::Fighter {
                match b.fight_until {
                    Some(until) if now < until => {
                        if now >= b.next_shot {
                            b.next_shot = now + Duration::from_millis(300 + b.rng.next_u64() % 200);
                            let me = b.mover.pos;
                            let nearest = b
                                .transport
                                .remote_players()
                                .iter()
                                .filter_map(|(&pid, rp)| {
                                    let st = rp.latest_state()?;
                                    let d2 =
                                        (st.pos[0] - me[0]).powi(2) + (st.pos[1] - me[1]).powi(2);
                                    (d2 < 50.0 * 50.0).then_some((pid, st.pos, d2))
                                })
                                .min_by(|a, b| a.2.total_cmp(&b.2));
                            let (target, aim) = match nearest {
                                Some((pid, p, _)) => (Some(pid), p),
                                None => (
                                    None,
                                    [
                                        me[0] + b.mover.heading.cos() * 20.0,
                                        me[1] + b.mover.heading.sin() * 20.0,
                                        b.mover.z,
                                    ],
                                ),
                            };
                            let dir = {
                                let d = [aim[0] - me[0], aim[1] - me[1], 0.0];
                                let l = (d[0] * d[0] + d[1] * d[1]).sqrt().max(0.01);
                                [d[0] / l, d[1] / l, 0.0]
                            };
                            let hit = target.is_some() && b.rng.chance(0.3);
                            b.shot_seq = b.shot_seq.wrapping_add(1);
                            let ev = WeaponFireEvent {
                                shooter_id: local_id,
                                shot_seq: b.shot_seq,
                                client_time_ms: b.transport.local_tick_ms(),
                                weapon_hash: WEAPON_HASH,
                                origin: [me[0], me[1], b.mover.z + 0.4],
                                dir,
                                claimed_target: if hit { target } else { None },
                                claimed_hit_pos: aim,
                                headshot: false,
                            };
                            if b.transport.send_weapon_fire(&ev).is_ok() {
                                out.sec(sec_idx).shots += 1;
                            }
                        }
                    }
                    Some(_) => {
                        b.fight_until = None;
                        b.next_fight = now + Duration::from_secs_f32(b.rng.range(15.0, 60.0));
                    }
                    None if now >= b.next_fight => {
                        b.fight_until = Some(now + Duration::from_secs_f32(b.rng.range(2.0, 5.0)));
                    }
                    None => {}
                }
            }

            // Chat, state bags, emotes.
            if now >= b.next_chat {
                b.next_chat =
                    now + Duration::from_secs_f32(b.rng.exp(cfg.chat_mean_secs.max(1.0)) + 1.0);
                let line = CHAT_LINES[(b.rng.next_u64() % CHAT_LINES.len() as u64) as usize];
                if b.transport.send_chat(line).is_ok() {
                    out.sec(sec_idx).chat_tx += 1;
                }
            }
            if now >= b.next_bag {
                b.next_bag = now + Duration::from_secs_f32(b.rng.range(8.0, 20.0));
                b.bag_counter += 1;
                let _ = b.transport.set_state_bag(
                    BagTarget::Player(local_id),
                    "player:custom:swarm_status",
                    BagValue::Int(b.bag_counter),
                    true,
                );
            }
            if now >= b.next_anim {
                b.next_anim = now + Duration::from_secs_f32(b.rng.range(20.0, 90.0));
                let anim = AnimSync {
                    player_id: local_id,
                    dict_hash: 0x5157_0001,
                    clip_hash: 0x5157_0002 + (b.rng.next_u64() % 8) as u32,
                    phase: 0.0,
                    speed: 1.0,
                    flags: 0,
                };
                let _ = b.transport.send_anim_sync(&anim);
            }

            // Render peers like the game, and score them against the truth.
            if now >= b.next_render {
                b.next_render = now + RENDER_INTERVAL;
                render_and_score(b, shared, now, steady, out.sec(sec_idx));
            }

            // Once a second: transport telemetry and nearby-visibility check.
            if now >= b.next_sample {
                b.next_sample = now + Duration::from_secs(1);
                let rtt = b.transport.rtt_ms();
                let loss = b.transport.packet_loss_pct();
                let pps = b.transport.rx_packets_per_sec();
                let rx = b.transport.rx_wire_bytes();
                let rx_delta = rx.saturating_sub(b.last_rx_bytes);
                b.last_rx_bytes = rx;
                let me = b.mover.pos;
                let mut near_truth = 0u64;
                let mut near_seen = 0u64;
                let visible: std::collections::HashSet<usize> = b
                    .transport
                    .remote_players()
                    .keys()
                    .filter_map(|pid| b.peer_idx.get(pid).copied())
                    .collect();
                for (j, slot) in shared.truth.iter().enumerate() {
                    if j == b.idx || !slot.online.load(Ordering::Relaxed) {
                        continue;
                    }
                    let (p, _) = slot.load();
                    let d2 = (p[0] - me[0]).powi(2) + (p[1] - me[1]).powi(2);
                    if d2 <= NEAR_M * NEAR_M {
                        near_truth += 1;
                        if visible.contains(&j) {
                            near_seen += 1;
                        }
                    }
                }
                let s = out.sec(sec_idx);
                s.online += 1;
                s.rx_bytes += rx_delta;
                if rtt > 0 {
                    s.rtt.push(rtt);
                    s.added_rtt.push(rtt as i32 - b.net.rtt_ms as i32);
                }
                s.loss_sum += loss;
                s.loss_n += 1;
                s.rx_pps_sum += u64::from(pps);
                // A player who only just joined has not been told about everyone yet.
                if now.saturating_duration_since(b.join_started) > Duration::from_secs(5) {
                    s.near_truth += near_truth;
                    s.near_seen += near_seen;
                }
            }
        }

        if per_second {
            let s = out.sec(sec_idx.saturating_sub(1));
            s.gen_lag_max_us = s.gen_lag_max_us.max(second_lag_us);
            second_lag_us = 0;
        }

        let until_tick = next_tick.saturating_duration_since(Instant::now());
        thread::sleep(until_tick.min(Duration::from_millis(2)));
    }

    for b in &mut bots {
        if b.phase == Phase::Online {
            b.transport.disconnect("swarm finished");
            let _ = b.transport.poll();
        }
    }
    out
}

fn render_and_score(b: &mut Bot, shared: &Shared, now: Instant, steady: bool, s: &mut Sec) {
    // Learn which peers are simulated players (by nickname) once.
    for (&pid, rp) in b.transport.remote_players() {
        if !b.peer_idx.contains_key(&pid)
            && let Some(&j) = shared.nicks.get(&rp.nickname)
        {
            b.peer_idx.insert(pid, j);
        }
    }
    let render_ms = b.transport.render_server_time_ms();
    let mut rendered: Vec<(PlayerId, [f32; 2])> = Vec::new();
    let mut fresh = 0u64;
    b.transport
        .sample_remote_players_at(render_ms, |pid, st, rp| {
            // Streamed = sent within the last 600 ms (out-of-scope map blips come at 1 Hz and do not count).
            if let (Some(r), Some(n)) = (render_ms, rp.newest_server_time_ms())
                && r.saturating_sub(n) < 600
            {
                fresh += 1;
            }
            rendered.push((pid, [st.pos[0], st.pos[1]]));
        });
    if steady {
        s.peers_seen_sum += fresh;
        s.peers_seen_n += 1;
    }
    let stats = b.transport.take_interp_stats();
    if !steady {
        b.views.clear();
        return;
    }
    s.extrapolated += stats.extrapolated;
    s.interp_samples += stats.samples;
    s.max_extrap_ms = s.max_extrap_ms.max(stats.max_extrapolation_ms);
    let mut scored = 0;
    let me = b.mover.pos;
    for (pid, pos) in rendered {
        let Some(&j) = b.peer_idx.get(&pid) else {
            continue;
        };
        let slot = &shared.truth[j];
        if !slot.online.load(Ordering::Relaxed) {
            continue;
        }
        let (truth, vel) = slot.load();
        // Judge smoothness where a player would notice it: peers within view distance.
        let d2 = (truth[0] - me[0]).powi(2) + (truth[1] - me[1]).powi(2);
        if d2 > SCORE_RADIUS_M * SCORE_RADIUS_M {
            b.views.remove(&pid);
            continue;
        }
        let speed = (vel[0] * vel[0] + vel[1] * vel[1]).sqrt();
        let err = ((pos[0] - truth[0]).powi(2) + (pos[1] - truth[1]).powi(2)).sqrt();
        s.render_samples += 1;
        // Score a few peers per frame for the distributions (keeps memory bounded).
        if scored < 4 {
            scored += 1;
            s.visual_err_m.push(err);
            if speed > 2.0 && err < 200.0 {
                s.visual_delay_ms.push(err / speed * 1000.0);
            }
        }
        // Hitch / snap detection on the rendered path.
        if let Some(prev) = b.views.get(&pid) {
            let dt = now
                .saturating_duration_since(prev.last_at)
                .as_secs_f32()
                .max(0.001);
            let step = [pos[0] - prev.last_pos[0], pos[1] - prev.last_pos[1]];
            let step_len = (step[0] * step[0] + step[1] * step[1]).sqrt();
            let expected = speed * dt;
            if step_len > expected * 3.0 + 1.0 {
                s.hitches += 1;
            }
            // Moving against the peer's real direction by more than half a meter = rubber band.
            if speed > 1.0 {
                let along = (step[0] * vel[0] + step[1] * vel[1]) / speed;
                if along < -0.5 {
                    s.snaps_back += 1;
                }
            }
        }
        b.views.insert(
            pid,
            PeerView {
                last_pos: pos,
                last_at: now,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_ips_are_unique_and_loopback() {
        let mut seen = std::collections::HashSet::new();
        for i in 0..5000 {
            let ip = source_ip_for(i);
            assert!(ip.is_loopback());
            assert!(seen.insert(ip), "duplicate source ip for {i}");
        }
    }

    #[test]
    fn mover_stays_on_map_and_under_speed() {
        let mut rng = Rng::new(7);
        let mut m = Mover {
            pos: [1990.0, 1990.0],
            z: 10.0,
            heading: 0.0,
            speed: 0.0,
            cruise: 27.0,
            turn_rate: 0.7,
            accel: 3.5,
            home: [1990.0, 1990.0],
            roam: 700.0,
            target: [0.0, 0.0],
            pause_until: None,
        };
        let mut now = Instant::now();
        for _ in 0..10_000 {
            now += Duration::from_millis(40);
            let before = m.pos;
            m.step(0.04, now, &mut rng, [-2000.0, -2000.0, 2000.0, 2000.0]);
            let step = ((m.pos[0] - before[0]).powi(2) + (m.pos[1] - before[1]).powi(2)).sqrt();
            assert!(step <= 27.0 * 0.04 + 1e-3);
            assert!(m.pos[0].abs() <= 2000.0 && m.pos[1].abs() <= 2000.0);
        }
    }

    #[test]
    fn human_nicks_are_unique_and_short() {
        let mut seen = std::collections::HashSet::new();
        for i in 0..5000 {
            let n = human_nick(i, 1);
            assert!(n.len() <= 32, "{n}");
            assert!(seen.insert(n), "duplicate nick for {i}");
        }
    }

    #[test]
    fn reasons_collapse_numbers() {
        assert_eq!(
            normalize_reason("timed out after 15.2 s"),
            normalize_reason("timed out after 15.9 s")
        );
        assert_eq!(normalize_reason("kicked: 3 strikes"), "kicked: # strikes");
    }

    #[test]
    fn dist_percentiles() {
        let d = dist(&(1..=100).map(|x| x as f32).collect::<Vec<_>>());
        assert_eq!(d.n, 100);
        assert!((d.p50 - 50.0).abs() < 1e-9);
        assert!((d.p99 - 99.0).abs() < 1e-9);
        assert!((d.max - 100.0).abs() < 1e-9);
    }
}
