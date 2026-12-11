//! Red-team suite for the anticheat (1.0.0): real encrypted clients over loopback UDP.
//!
//! Two halves:
//! - attacks a modified client can make (teleport, speedhack, ignoring corrections, floods):
//!   each must be refused, and a client that keeps refusing the server must be kicked;
//! - normal play that looks odd on the wire (lag spikes, packet loss, falls, skydives, taxi
//!   rides, chat or resource-event bursts, weapon bursts after a hitch, non-admins pressing
//!   admin keys): none of it may ever kick or ban.
//!
//! Every kick must reach the client as a `Disconnect` within about a second, also with heavy
//! packet loss, so a kicked player is never left in a dead session that still plays sound.

use std::time::{Duration, Instant};

use americasm_proto::{
    ClientEvent, ClientTransport, ConnectionStatus, NetEntityId, NetImpairmentConfig, PlayerId,
    PlayerState, WeaponFireEvent,
};
use americasm_server::{
    AntiCheatAction, AntiCheatConfig, AntiCheatPolicy, DEFAULT_SERVER_TOML, Server, ServerCommand,
    ServerConfig,
};

/// Ground spot far from the Creator stage.
const START: [f32; 3] = [1200.0, -800.0, 40.0];

struct Sim {
    server: Server,
    clients: Vec<ClientTransport>,
    events: Vec<Vec<ClientEvent>>,
    seq: Vec<u32>,
}

impl Sim {
    fn new(cfg: ServerConfig) -> Self {
        let server = Server::bind(ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            ..cfg
        })
        .expect("bind server");
        Self {
            server,
            clients: Vec::new(),
            events: Vec::new(),
            seq: Vec::new(),
        }
    }

    fn shipped() -> Self {
        Self::new(shipped_config())
    }

    fn join(&mut self, name: &str) -> usize {
        let addr = self.server.local_addr().to_string();
        let mut c = ClientTransport::new();
        c.connect(&addr, name, 0).expect("connect");
        self.clients.push(c);
        self.events.push(Vec::new());
        self.seq.push(0);
        let i = self.clients.len() - 1;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && self.clients[i].status() != ConnectionStatus::Connected {
            self.pump(Duration::from_millis(5));
        }
        assert_eq!(
            self.clients[i].status(),
            ConnectionStatus::Connected,
            "{name} joins"
        );
        i
    }

    fn pump(&mut self, dur: Duration) {
        let end = Instant::now() + dur;
        loop {
            self.server.step(Instant::now());
            for (i, c) in self.clients.iter_mut().enumerate() {
                let out = c.poll();
                self.events[i].extend(out.events);
            }
            if Instant::now() >= end {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn id(&self, i: usize) -> PlayerId {
        self.clients[i].local_player_id().expect("player id")
    }

    fn send(&mut self, i: usize, pos: [f32; 3], vel: [f32; 3]) {
        self.seq[i] = self.seq[i].wrapping_add(1);
        let st = PlayerState {
            player_id: self.clients[i].local_player_id().unwrap_or(PlayerId::NONE),
            seq: self.seq[i],
            pos,
            vel,
            ..PlayerState::default()
        };
        let _ = self.clients[i].send_local_state(&st);
    }

    fn send_state(&mut self, i: usize, mut st: PlayerState) {
        self.seq[i] = self.seq[i].wrapping_add(1);
        st.seq = self.seq[i];
        st.player_id = self.clients[i].local_player_id().unwrap_or(PlayerId::NONE);
        let _ = self.clients[i].send_local_state(&st);
    }

    fn connected(&self, i: usize) -> bool {
        self.clients[i].status() == ConnectionStatus::Connected
    }

    fn disconnect_reason(&self, i: usize) -> Option<String> {
        self.events[i].iter().find_map(|e| match e {
            ClientEvent::Disconnected { reason } => Some(reason.clone()),
            _ => None,
        })
    }

    fn force_teleports(&mut self, i: usize) -> usize {
        self.clients[i].drain_force_teleports().len()
    }

    fn server_pos(&self, i: usize) -> Option<[f32; 3]> {
        let id = self.clients[i].local_player_id()?;
        self.server
            .players_snapshot()
            .into_iter()
            .find(|p| p.player_id == id)
            .map(|p| p.pos)
    }

    /// Walks client `i` from `from` along `vel` for `secs`, at 20 Hz, pumping in real time.
    /// Returns where it ended.
    fn walk(&mut self, i: usize, from: [f32; 3], vel: [f32; 3], secs: f32) -> [f32; 3] {
        let mut pos = from;
        let steps = (secs * 20.0) as u32;
        for _ in 0..steps {
            for (k, p) in pos.iter_mut().enumerate() {
                *p += vel[k] * 0.05;
            }
            self.send(i, pos, vel);
            self.pump(Duration::from_millis(50));
        }
        pos
    }
}

/// The anticheat as a 1.0.0 server ships it: the generated server.toml (`enable_anticheat`,
/// v2 speed and teleport on snapback).
fn shipped_config() -> ServerConfig {
    let shipped = ServerConfig::parse_toml(DEFAULT_SERVER_TOML);
    assert!(shipped.enable_anticheat);
    assert_eq!(
        shipped.anticheat.policy.movement_speed,
        AntiCheatAction::Snapback
    );
    assert_eq!(shipped.anticheat.policy.teleport, AntiCheatAction::Snapback);
    ServerConfig {
        enable_anticheat: true,
        anticheat: shipped.anticheat,
        ..ServerConfig::default()
    }
}

fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

fn assert_never_kicked(sim: &Sim, i: usize, what: &str) {
    assert!(
        sim.connected(i),
        "{what}: honest player was disconnected: {:?}",
        sim.disconnect_reason(i)
    );
    assert!(sim.server.client_count() >= 1);
}

// ---------------------------------------------------------------------------------------------
// Kicks must really disconnect.
// ---------------------------------------------------------------------------------------------

#[test]
fn admin_kick_reaches_client_through_heavy_packet_loss() {
    let mut sim = Sim::shipped();
    let c = sim.join("Kickee");
    sim.walk(c, START, [0.0; 3], 0.5);
    sim.clients[c].set_impairment(Some(NetImpairmentConfig {
        loss_pct: 60.0,
        seed: 7,
        ..NetImpairmentConfig::default()
    }));
    let pid = sim.id(c);
    let cmd = ServerCommand::parse(&format!("kick {}", pid.raw()))
        .unwrap()
        .unwrap();
    let kicked_at = Instant::now();
    sim.server.execute_command(cmd);
    // The client keeps sending (it does not know yet); the server must keep telling it.
    let mut pos = START;
    while sim.connected(c) && kicked_at.elapsed() < Duration::from_secs(5) {
        pos[0] += 0.3;
        sim.send(c, pos, [6.0, 0.0, 0.0]);
        sim.pump(Duration::from_millis(50));
    }
    let took = kicked_at.elapsed();
    assert!(
        !sim.connected(c),
        "kicked client never learned it was kicked (60% loss)"
    );
    assert!(
        took < Duration::from_secs(3),
        "kick took {took:?} to reach the client"
    );
    let reason = sim.disconnect_reason(c).unwrap_or_default();
    assert!(
        !reason.contains("timed out"),
        "client only timed out: {reason}"
    );
}

#[test]
fn anticheat_v2_kick_tells_the_client_at_once() {
    let mut cfg = shipped_config();
    cfg.anticheat = AntiCheatConfig {
        enabled: true,
        policy: AntiCheatPolicy {
            teleport: AntiCheatAction::Kick,
            ..AntiCheatConfig::default().policy
        },
    };
    let mut sim = Sim::new(cfg);
    let c = sim.join("V2Kick");
    let pos = sim.walk(c, START, [0.0; 3], 0.5);
    // 120 m in one packet after 0.5 s of silence: under the v1 hard cap (35 m + 250 m/s),
    // over the v2 teleport check (4x the on-foot envelope).
    sim.pump(Duration::from_millis(500));
    let t0 = Instant::now();
    sim.send(c, [pos[0] + 120.0, pos[1], pos[2]], [0.0; 3]);
    while sim.connected(c) && t0.elapsed() < Duration::from_secs(3) {
        sim.pump(Duration::from_millis(20));
    }
    assert!(!sim.connected(c), "v2 kick never reached the client");
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "took {:?}",
        t0.elapsed()
    );
    let reason = sim.disconnect_reason(c).unwrap_or_default();
    assert!(
        reason.to_ascii_lowercase().contains("anticheat"),
        "reason should name the anticheat: {reason}"
    );
}

// ---------------------------------------------------------------------------------------------
// Attacks.
// ---------------------------------------------------------------------------------------------

#[test]
fn teleport_hack_is_refused_and_kicked_when_client_ignores_corrections() {
    let mut sim = Sim::shipped();
    let cheater = sim.join("TpHacker");
    let pos = sim.walk(cheater, START, [0.0; 3], 0.5);
    let target = [pos[0] + 3000.0, pos[1] + 1500.0, 60.0];
    let t0 = Instant::now();
    let mut corrections = 0;
    while sim.connected(cheater) && t0.elapsed() < Duration::from_secs(25) {
        // A cheat client that drops ForceTeleport and keeps reporting the target.
        sim.send(cheater, target, [0.0; 3]);
        sim.pump(Duration::from_millis(50));
        corrections += sim.force_teleports(cheater);
        if let Some(p) = sim.server_pos(cheater) {
            assert!(
                dist(p, target) > 100.0,
                "server accepted the teleport target {p:?}"
            );
        }
    }
    assert!(corrections >= 1, "no correction was sent");
    assert!(
        !sim.connected(cheater),
        "a client that ignores every correction for 25 s must be kicked"
    );
    let reason = sim.disconnect_reason(cheater).unwrap_or_default();
    assert!(!reason.contains("timed out"), "only timed out: {reason}");
}

#[test]
fn teleport_glitch_that_obeys_the_correction_is_never_kicked() {
    let mut sim = Sim::shipped();
    let c = sim.join("Glitchy");
    let pos = sim.walk(c, START, [0.0; 3], 0.5);
    // Three separate one-off jumps (game glitch) that the client corrects each time.
    for round in 0..3 {
        sim.send(c, [pos[0] + 900.0, pos[1], pos[2]], [0.0; 3]);
        let mut snapped = false;
        for _ in 0..40 {
            sim.pump(Duration::from_millis(25));
            if sim.force_teleports(c) > 0 {
                snapped = true;
                break;
            }
        }
        assert!(snapped, "round {round}: no correction");
        sim.walk(c, pos, [0.0; 3], 2.0);
    }
    sim.walk(c, pos, [0.0; 3], 3.0);
    assert_never_kicked(&sim, c, "obeyed corrections");
}

#[test]
fn on_foot_speedhack_is_corrected() {
    let mut sim = Sim::shipped();
    let cheater = sim.join("Speedy");
    let watcher = sim.join("Watcher");
    let _ = watcher;
    let start = sim.walk(cheater, START, [0.0; 3], 0.5);
    // 60 m/s on flat ground for 4 s, ignoring corrections.
    let end = sim.walk(cheater, start, [60.0, 0.0, 0.0], 4.0);
    let accepted = sim.server_pos(cheater).unwrap();
    let ft = sim.force_teleports(cheater);
    assert!(
        ft >= 1,
        "60 m/s on foot got no correction (server pos {accepted:?}, client at {end:?})"
    );
    assert!(
        dist(accepted, start) < 80.0,
        "server accepted {:.0} m of a 240 m speedhack run",
        dist(accepted, start)
    );
}

#[test]
fn speedhacker_ignoring_corrections_is_kicked_and_one_who_obeys_is_not() {
    let mut sim = Sim::shipped();
    let cheater = sim.join("Speedy2");
    let honest = sim.join("Sprinter");
    let mut cp = sim.walk(cheater, START, [0.0; 3], 0.5);
    let mut hp = sim.walk(honest, [START[0], START[1] + 50.0, START[2]], [0.0; 3], 0.5);
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(25) {
        // Cheater: 45 m/s, drops every correction.
        for k in 0..2 {
            cp[k] += [45.0, 0.0][k] * 0.05;
        }
        if sim.connected(cheater) {
            sim.send(cheater, cp, [45.0, 0.0, 0.0]);
            let _ = sim.force_teleports(cheater);
        }
        // Honest-but-glitchy: 20 m/s bursts (a mod-free fast run downhill), obeys corrections.
        hp[0] += 20.0 * 0.05;
        if let Some(ft) = sim.clients[honest].drain_force_teleports().pop() {
            hp = ft.pos;
        }
        sim.send(honest, hp, [20.0, 0.0, 0.0]);
        sim.pump(Duration::from_millis(50));
        if !sim.connected(cheater) && t0.elapsed() > Duration::from_secs(20) {
            break;
        }
    }
    assert!(
        !sim.connected(cheater),
        "45 m/s speedhacker ignoring corrections for 25 s must be kicked"
    );
    let reason = sim.disconnect_reason(cheater).unwrap_or_default();
    assert!(reason.contains("anticheat"), "reason: {reason}");
    assert_never_kicked(&sim, honest, "obeying sprinter");
}

#[test]
fn extreme_event_flood_is_kicked() {
    let mut sim = Sim::shipped();
    let c = sim.join("Flooder");
    sim.walk(c, START, [0.0; 3], 0.3);
    let t0 = Instant::now();
    while sim.connected(c) && t0.elapsed() < Duration::from_secs(12) {
        for _ in 0..40 {
            let _ = sim.clients[c].send_net_event("flood:event", b"x");
        }
        sim.pump(Duration::from_millis(20));
    }
    assert!(!sim.connected(c), "2000 events/s for 12 s must be kicked");
}

// ---------------------------------------------------------------------------------------------
// Normal play that must never kick.
// ---------------------------------------------------------------------------------------------

#[test]
fn lag_spikes_loss_and_bunched_packets_never_kick() {
    let mut sim = Sim::shipped();
    let c = sim.join("Laggy");
    sim.clients[c].set_impairment(Some(NetImpairmentConfig {
        loss_pct: 15.0,
        rtt_ms: 350,
        jitter_ms: 150,
        reorder_pct: 10.0,
        duplicate_pct: 5.0,
        seed: 11,
        ..NetImpairmentConfig::default()
    }));
    let mut pos = START;
    let vel = [8.5, 3.0, 0.0];
    for second in 0..14 {
        // 1 s of normal 20 Hz sprinting.
        pos = sim.walk(c, pos, vel, 1.0);
        if second % 3 == 1 {
            // A 2.5 s hitch (alt-tab / loading / AMD iGPU stall): the game kept moving and
            // flushes all 50 queued states at once.
            let mut queued = Vec::new();
            for _ in 0..50 {
                for k in 0..3 {
                    pos[k] += vel[k] * 0.05;
                }
                queued.push(pos);
            }
            sim.pump(Duration::from_millis(2500));
            for p in queued {
                sim.send(c, p, vel);
            }
        }
    }
    sim.pump(Duration::from_secs(1));
    assert_never_kicked(&sim, c, "lag spikes");
}

#[test]
fn falls_skydives_and_car_flings_are_not_flagged() {
    let mut sim = Sim::shipped();
    let c = sim.join("Skydiver");
    let mut pos = [START[0], START[1], 1400.0];
    pos = sim.walk(c, pos, [0.0; 3], 0.5);
    // Skydive: 30 m/s forward, 55 m/s down, for 20 s.
    pos = sim.walk(c, pos, [30.0, 0.0, -55.0], 20.0);
    // Parachute open: 12 m/s forward, 6 m/s down.
    pos = sim.walk(c, pos, [12.0, 0.0, -6.0], 5.0);
    // Hit by a car: flung at 28 m/s for 0.6 s.
    pos = sim.walk(c, pos, [28.0, 0.0, 2.0], 0.6);
    sim.walk(c, pos, [0.0; 3], 1.0);
    let ft = sim.force_teleports(c);
    assert_eq!(ft, 0, "honest fall/skydive/fling was corrected {ft} times");
    assert_never_kicked(&sim, c, "skydive");
}

#[test]
fn taxi_passenger_in_untracked_vehicle_is_not_flagged() {
    let mut sim = Sim::shipped();
    let c = sim.join("TaxiRider");
    let mut pos = sim.walk(c, START, [0.0; 3], 0.5);
    let vel = [38.0, 5.0, 0.0];
    for _ in 0..(12 * 20) {
        for k in 0..3 {
            pos[k] += vel[k] * 0.05;
        }
        let st = PlayerState {
            pos,
            vel,
            seat_idx: 2,
            veh_model: 0xC703_DB5F,
            veh_net_id: NetEntityId::NONE,
            veh_pos: pos,
            ..PlayerState::default()
        };
        sim.send_state(c, st);
        sim.pump(Duration::from_millis(50));
    }
    let ft = sim.force_teleports(c);
    assert_eq!(ft, 0, "taxi passenger corrected {ft} times");
    assert_never_kicked(&sim, c, "taxi");
}

#[test]
fn chat_spam_and_resource_event_bursts_never_kick() {
    let mut sim = Sim::shipped();
    let c = sim.join("Chatty");
    let mut pos = sim.walk(c, START, [0.0; 3], 0.3);
    // Someone mashing Enter in chat: 40 lines in 4 s.
    for i in 0..40 {
        let _ = sim.clients[c].send_chat(&format!("hello {i}"));
        pos = sim.walk(c, pos, [0.0; 3], 0.1);
    }
    // A chatty resource: 60 events/s for 8 s (HUD sync, emote menu, inventory).
    for _ in 0..(8 * 20) {
        for _ in 0..3 {
            let _ = sim.clients[c].send_net_event("hud:sync", b"{}");
        }
        pos = sim.walk(c, pos, [0.0; 3], 0.05);
    }
    // Non-admin pressing the admin menu keys a few dozen times.
    for _ in 0..30 {
        let _ = sim.clients[c].send_net_event("admin:openMenu", b"");
        pos = sim.walk(c, pos, [0.0; 3], 0.05);
    }
    sim.pump(Duration::from_secs(1));
    assert_never_kicked(&sim, c, "chat/events");
}

#[test]
fn weapon_burst_flushed_after_a_hitch_never_kicks() {
    let mut sim = Sim::shipped();
    let c = sim.join("Gunner");
    let mut pos = sim.walk(c, START, [0.0; 3], 0.5);
    for round in 0..4u32 {
        // 1.5 s hitch while holding fire with a fast SMG: 40 shots arrive together.
        sim.pump(Duration::from_millis(1500));
        for s in 0..40u32 {
            let ev = WeaponFireEvent {
                shooter_id: sim.id(c),
                shot_seq: round * 100 + s + 1,
                client_time_ms: 0,
                weapon_hash: 0, // unarmed: owned by everyone
                origin: pos,
                dir: [1.0, 0.0, 0.0],
                claimed_target: None,
                claimed_hit_pos: [pos[0] + 5.0, pos[1], pos[2]],
                headshot: false,
            };
            let _ = sim.clients[c].send_weapon_fire(&ev);
        }
        pos = sim.walk(c, pos, [0.0; 3], 0.5);
    }
    sim.pump(Duration::from_secs(1));
    assert_never_kicked(&sim, c, "weapon burst");
}
