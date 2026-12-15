//! Server security hardening: authenticated Ed25519 admin authorization, per-IP and
//! per-client token-bucket rate limiting with strike escalation, and server-authoritative
//! anticheat sanity validation.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::time::{Duration, Instant};

use americasm_proto::{
    BagTarget, MAX_EVENT_PAYLOAD_LEN, MAX_STRING_LEN, PlayerId, PlayerIdentityId, PlayerState,
};

/// Maximum tracked distinct IP entries before evicting stale entries.
const MAX_TRACKED_IPS: usize = 4096;

/// World coordinate bounds covering all of Harbor with generous headroom.
pub const MAX_WORLD_XY: f32 = 16_000.0;
pub const MIN_WORLD_Z: f32 = -500.0;
pub const MAX_WORLD_Z: f32 = 5_000.0;

/// Maximum sustained player speeds before anticheat flags a violation.
pub const MAX_FOOT_SPEED_MPS: f32 = 250.0;
pub const MAX_VEHICLE_SPEED_MPS: f32 = 450.0;

/// Single-step teleport distance burst allowance for normal physics/latency jitter.
pub(crate) const JITTER_ALLOWANCE_M: f32 = 35.0;

/// Token bucket rate limiter.
#[derive(Clone, Debug)]
pub struct TokenBucket {
    tokens: f64,
    capacity: f64,
    refill_per_sec: f64,
    last_refill: Instant,
}

impl TokenBucket {
    pub fn new(capacity: f64, refill_per_sec: f64, now: Instant) -> Self {
        let safe_cap = if capacity.is_finite() && capacity > 0.0 {
            capacity
        } else {
            0.0
        };
        let safe_refill = if refill_per_sec.is_finite() && refill_per_sec > 0.0 {
            refill_per_sec
        } else {
            0.0
        };
        Self {
            tokens: safe_cap,
            capacity: safe_cap,
            refill_per_sec: safe_refill,
            last_refill: now,
        }
    }

    pub fn allow(&mut self, cost: f64, now: Instant) -> bool {
        if !cost.is_finite() || cost < 0.0 {
            return false;
        }
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        if elapsed > 0.0 {
            self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
            self.last_refill = now;
        }
        if self.tokens >= cost {
            self.tokens -= cost;
            true
        } else {
            false
        }
    }
}

/// Action recommended by the rate-limiter / strike escalator.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum StrikeAction {
    Allow,
    Drop,
    Warn,
    Kick,
    TempBan(Duration),
}

/// Configurable rate-limit and strike-escalation policy.
#[derive(Copy, Clone, Debug)]
pub struct RateLimitPolicy {
    pub handshake_burst: f64,
    pub handshakes_per_sec: f64,
    pub packet_burst: f64,
    pub packets_per_sec: f64,
    pub event_burst: f64,
    pub events_per_sec: f64,
    pub chat_burst: f64,
    pub chat_per_sec: f64,
    pub warn_strikes: u32,
    pub kick_strikes: u32,
    pub temp_ban_strikes: u32,
    pub temp_ban_duration: Duration,
}

impl Default for RateLimitPolicy {
    fn default() -> Self {
        Self {
            handshake_burst: 12.0,
            handshakes_per_sec: 4.0,
            packet_burst: 320.0,
            packets_per_sec: 180.0,
            event_burst: 24.0,
            events_per_sec: 12.0,
            chat_burst: 5.0,
            chat_per_sec: 1.5,
            warn_strikes: 6,
            kick_strikes: 16,
            temp_ban_strikes: 32,
            temp_ban_duration: Duration::from_secs(60),
        }
    }
}

struct IpEntry {
    handshake_bucket: TokenBucket,
    packet_bucket: TokenBucket,
    bad_strikes: u32,
    last_seen: Instant,
    last_strike_decay: Instant,
}

/// Per-IP rate limiter and malformed/bad-AEAD storm detector.
pub struct IpGuard {
    policy: RateLimitPolicy,
    entries: HashMap<IpAddr, IpEntry>,
    /// Tracked IPs in insertion order, so a full table evicts in O(1) instead of scanning.
    order: VecDeque<IpAddr>,
}

impl IpGuard {
    pub fn new(policy: RateLimitPolicy) -> Self {
        Self {
            policy,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub fn policy(&self) -> &RateLimitPolicy {
        &self.policy
    }

    /// Checks whether a raw incoming UDP packet from `ip` is within the per-IP packet budget.
    pub fn allow_packet(&mut self, ip: IpAddr, now: Instant) -> StrikeAction {
        let policy = self.policy;
        let entry = self.get_or_insert(ip, now);
        entry.last_seen = now;
        decay_ip_strikes(entry, now);
        if entry.packet_bucket.allow(1.0, now) {
            StrikeAction::Allow
        } else {
            escalate_strikes(&mut entry.bad_strikes, 1, &policy)
        }
    }

    /// Checks whether a new handshake attempt (`ClientHello`/`ClientAuth`) from `ip` is allowed.
    pub fn allow_handshake(&mut self, ip: IpAddr, now: Instant) -> bool {
        let entry = self.get_or_insert(ip, now);
        entry.last_seen = now;
        entry.handshake_bucket.allow(1.0, now)
    }

    /// Records a malformed, plaintext, replayed, or bad-AEAD packet from `ip`.
    pub fn record_bad_packet(&mut self, ip: IpAddr, now: Instant) -> StrikeAction {
        let policy = self.policy;
        let entry = self.get_or_insert(ip, now);
        entry.last_seen = now;
        decay_ip_strikes(entry, now);
        escalate_strikes(&mut entry.bad_strikes, 1, &policy)
    }

    /// Evicts stale IP entries not seen for 60 seconds to keep memory strictly bounded.
    pub fn prune_stale(&mut self, now: Instant) {
        let cutoff = Duration::from_secs(60);
        self.entries
            .retain(|_, e| now.saturating_duration_since(e.last_seen) < cutoff);
        let entries = &self.entries;
        self.order.retain(|ip| entries.contains_key(ip));
    }

    fn get_or_insert(&mut self, ip: IpAddr, now: Instant) -> &mut IpEntry {
        // Canonicalize IPv4-mapped IPv6 (`::ffff:a.b.c.d` -> `a.b.c.d`) so dual-stack sockets
        // cannot split per-IP rate limits or strike escalation across two entries.
        let ip = canonical_ip(ip);
        // Full table: evict the oldest-tracked IP in O(1). Stale entries are pruned on the
        // housekeeping timer, never per packet (a spoofed-source flood must not scan the table).
        if !self.entries.contains_key(&ip) {
            if self.entries.len() >= MAX_TRACKED_IPS {
                while let Some(oldest_ip) = self.order.pop_front() {
                    if self.entries.remove(&oldest_ip).is_some() {
                        break;
                    }
                }
            }
            self.order.push_back(ip);
        }
        let policy = &self.policy;
        self.entries.entry(ip).or_insert_with(|| IpEntry {
            handshake_bucket: TokenBucket::new(
                policy.handshake_burst,
                policy.handshakes_per_sec,
                now,
            ),
            packet_bucket: TokenBucket::new(policy.packet_burst, policy.packets_per_sec, now),
            bad_strikes: 0,
            last_seen: now,
            last_strike_decay: now,
        })
    }
}

fn decay_ip_strikes(entry: &mut IpEntry, now: Instant) {
    let elapsed = now.saturating_duration_since(entry.last_strike_decay);
    if elapsed >= Duration::from_secs(10) {
        let steps = (elapsed.as_secs() / 10) as u32;
        entry.bad_strikes = entry.bad_strikes.saturating_sub(steps.saturating_mul(4));
        entry.last_strike_decay = now;
    }
}

/// Specific anticheat sanity failure detected on an incoming `PlayerState`.
#[derive(Clone, Debug, PartialEq)]
pub enum AnticheatViolation {
    NonFiniteFloat,
    OutOfWorldBounds {
        pos: [f32; 3],
    },
    SpoofedPlayerId {
        expected: PlayerId,
        reported: PlayerId,
    },
    ImpossibleVelocity {
        speed_mps: f32,
        max_mps: f32,
    },
    ImpossibleSpeed {
        speed_mps: f32,
        max_mps: f32,
        distance_m: f32,
        dt_s: f32,
    },
    /// Stale in-flight packet near the already-penalized position while waiting 1 RTT for the
    /// client to apply a server-issued `ForceTeleport` snap-back: drop silently (do NOT accept
    /// or broadcast, and do NOT pile up duplicate strikes).
    PendingSnapBack,
}

/// Each movement validator follows its own accepted positions. Only the initial on-foot
/// landing can recover. Leaving the spawn permanently closes the window for this session.
#[derive(Clone, Debug, Default)]
pub(crate) struct BootLanding {
    until: Option<Instant>,
}

impl BootLanding {
    pub(crate) fn is_recovery(
        &mut self,
        from: Option<[f32; 3]>,
        to: [f32; 3],
        on_foot: bool,
        now: Instant,
    ) -> bool {
        if !on_foot || !americasm_proto::near_boot_spawn(to) {
            self.until = None;
            return false;
        }
        let Some(from) = from else {
            self.until = Some(now + americasm_proto::SPAWN_LANDING_HOLD);
            return false;
        };
        self.until.is_some_and(|until| now < until)
            && americasm_proto::boot_spawn_recovery(from, to)
    }
}

/// Per-client rate limiter + server-authoritative anticheat tracker.
pub struct ClientGuard {
    boot_landing: BootLanding,
    event_bucket: TokenBucket,
    chat_bucket: TokenBucket,
    strikes: u32,
    last_strike_decay: Instant,
    last_pos: Option<[f32; 3]>,
    /// The last accepted on-foot position where the player was not falling: where a player
    /// who fell out of the world is put back.
    last_grounded_pos: Option<[f32; 3]>,
    last_state_at: Option<Instant>,
    sustained_speed_strikes: u32,
    teleport_grace_until: Option<Instant>,
    expected_snap: Option<([f32; 3], Option<[f32; 3]>, Instant, Instant)>,
    ping_bucket: TokenBucket,
    /// Own packet budget for AEAD-authenticated datagrams, which skip the shared per-IP bucket.
    session_packet_bucket: TokenBucket,
    /// OneSync ambient promotions (a legit population owner sends at most 6 per second).
    ambient_promote_bucket: TokenBucket,
    /// Messages dropped for going over a rate limit in the current [`FLOOD_WINDOW`].
    flood_drops: u32,
    flood_window_start: Instant,
    /// A packet that was not near the snap-back target arrived during the current snap window.
    snap_noncompliant: bool,
    /// Snap-back windows in a row that ended with the client still reporting elsewhere.
    snaps_ignored: u32,
}

/// Window over which rate-limit drops are counted for [`FLOOD_KICK_DROPS`].
pub const FLOOD_WINDOW: Duration = Duration::from_secs(10);

/// Over-limit messages in one [`FLOOD_WINDOW`] before a client is kicked for flooding. Going a bit
/// over a limit (chat mashing, a chatty resource, a burst flushed after a lag spike) only drops
/// the extra messages; only a sustained flood of about 40 extra messages a second for 10 s, which
/// no unmodified client sends, kicks.
pub const FLOOD_KICK_DROPS: u32 = 400;

/// How long a client gets to apply a movement snap-back (`ForceTeleport`, sent reliably) before
/// the window counts as ignored. Covers a second of ping plus resends and a hitching frame.
pub const SNAP_BACK_WINDOW: Duration = Duration::from_secs(4);

/// Snap-back windows ignored in a row before the client is kicked. An unmodified client always
/// applies a snap-back; three in a row (at least 12 s of reporting a refused position) only
/// happen when the client drops them on purpose.
pub const SNAPS_IGNORED_KICK: u32 = 3;

impl ClientGuard {
    pub fn new(policy: &RateLimitPolicy, now: Instant) -> Self {
        Self {
            boot_landing: BootLanding::default(),
            event_bucket: TokenBucket::new(policy.event_burst, policy.events_per_sec, now),
            chat_bucket: TokenBucket::new(policy.chat_burst, policy.chat_per_sec, now),
            strikes: 0,
            last_strike_decay: now,
            last_pos: None,
            last_grounded_pos: None,
            last_state_at: None,
            sustained_speed_strikes: 0,
            teleport_grace_until: None,
            expected_snap: None,
            ping_bucket: TokenBucket::new(4.0, 2.0, now),
            session_packet_bucket: TokenBucket::new(
                policy.packet_burst,
                policy.packets_per_sec,
                now,
            ),
            ambient_promote_bucket: TokenBucket::new(12.0, 6.0, now),
            flood_drops: 0,
            flood_window_start: now,
            snap_noncompliant: false,
            snaps_ignored: 0,
        }
    }

    /// Counts one message dropped for going over a rate limit: `Drop`, or `Kick` once a client
    /// floods past [`FLOOD_KICK_DROPS`] in one [`FLOOD_WINDOW`].
    pub fn record_flood(&mut self, now: Instant) -> StrikeAction {
        if now.saturating_duration_since(self.flood_window_start) >= FLOOD_WINDOW {
            self.flood_window_start = now;
            self.flood_drops = 0;
        }
        self.flood_drops = self.flood_drops.saturating_add(1);
        if self.flood_drops >= FLOOD_KICK_DROPS {
            StrikeAction::Kick
        } else {
            StrikeAction::Drop
        }
    }

    /// Verdict for a refused movement packet (impossible speed, teleport, out of the world): the
    /// packet is always dropped and the client snapped back; it is kicked only after ignoring
    /// [`SNAPS_IGNORED_KICK`] snap-backs in a row.
    pub fn movement_verdict(&self) -> StrikeAction {
        if self.snaps_ignored >= SNAPS_IGNORED_KICK {
            StrikeAction::Kick
        } else {
            StrikeAction::Drop
        }
    }

    /// Snap-back windows the client has ignored in a row.
    pub fn snaps_ignored(&self) -> u32 {
        self.snaps_ignored
    }

    /// Per-session budget for authenticated datagrams (same rate as the per-IP packet budget).
    pub fn allow_session_packet(&mut self, now: Instant) -> bool {
        self.session_packet_bucket.allow(1.0, now)
    }

    /// Per-client OneSync ambient vehicle promotion budget (burst 12, 6/sec).
    pub fn allow_ambient_promote(&mut self, now: Instant) -> bool {
        self.ambient_promote_bucket.allow(1.0, now)
    }

    /// Per-client `ReliableMsg::Ping` token bucket (burst 4, 2/sec) preventing Pong amplification.
    pub fn allow_ping(&mut self, now: Instant) -> bool {
        self.ping_bucket.allow(1.0, now)
    }

    pub fn strikes(&self) -> u32 {
        self.strikes
    }

    /// Event rate limit. Over the limit the event is dropped; only a sustained flood kicks
    /// (see [`Self::record_flood`]). Never a strike: resources, not players, decide how many
    /// events a client sends.
    pub fn allow_event(&mut self, _policy: &RateLimitPolicy, now: Instant) -> StrikeAction {
        if self.event_bucket.allow(1.0, now) {
            StrikeAction::Allow
        } else {
            self.record_flood(now)
        }
    }

    /// Chat rate limit; same rules as [`Self::allow_event`].
    pub fn allow_chat(&mut self, _policy: &RateLimitPolicy, now: Instant) -> StrikeAction {
        if self.chat_bucket.allow(1.0, now) {
            StrikeAction::Allow
        } else {
            self.record_flood(now)
        }
    }

    pub fn record_violation(
        &mut self,
        weight: u32,
        policy: &RateLimitPolicy,
        now: Instant,
    ) -> StrikeAction {
        self.decay_strikes(now);
        escalate_strikes(&mut self.strikes, weight, policy)
    }

    /// Grants a temporary server-authorized teleport window so legitimate server teleports
    /// (`tp`/`bring`/`respawn`) aren't flagged by anticheat.
    pub fn grant_teleport_grace(&mut self, until: Instant) {
        self.teleport_grace_until = Some(until);
        self.expected_snap = None;
        self.sustained_speed_strikes = 0;
    }

    /// Sets a bounded anticheat snap-back target: until `until`, only packets arriving within
    /// `<= 12.0 m` of `snap_pos` are accepted (never arbitrary new teleport targets!).
    /// Stale in-flight packets within `15.0 m` of `rejected_pos` during the first 500 ms RTT
    /// window are dropped without piling up duplicate strikes.
    pub fn set_snap_back_target(&mut self, snap_pos: [f32; 3], until: Instant) {
        self.set_snap_back_target_with_origin(snap_pos, None, Instant::now(), until);
    }

    /// Same as [`Self::set_snap_back_target`], recording the already-penalized `rejected_pos`
    /// so in-flight UDP packets from the same RTT are cleanly dropped instead of causing false kicks.
    pub fn set_snap_back_target_with_origin(
        &mut self,
        snap_pos: [f32; 3],
        rejected_pos: Option<[f32; 3]>,
        now: Instant,
        until: Instant,
    ) {
        let rtt_drop_until = (now + Duration::from_millis(500)).min(until);
        self.expected_snap = Some((snap_pos, rejected_pos, rtt_drop_until, until));
        self.snap_noncompliant = false;
    }

    /// Returns the last server-accepted position for this client (used for anticheat snap-back).
    pub fn last_accepted_pos(&self) -> Option<[f32; 3]> {
        self.last_pos
    }

    /// The last accepted on-foot position where the player was not falling.
    pub fn last_grounded_pos(&self) -> Option<[f32; 3]> {
        self.last_grounded_pos
    }

    /// Resets the anticheat anchor to an authoritative server-assigned position (e.g. `Tp`/`Respawn`).
    pub fn reset_accepted_pos(&mut self, pos: [f32; 3], now: Instant) {
        self.last_pos = Some(pos);
        self.last_state_at = Some(now);
        self.sustained_speed_strikes = 0;
    }

    /// Validates an incoming `PlayerState` against coordinate bounds, spoofed `player_id`,
    /// velocity caps, and sustained impossible speed/teleport heuristics.
    ///
    /// Crucially:
    /// - `self.last_pos` / `self.last_state_at` ONLY advance when a state is ACCEPTED and `dt >= 50 ms`
    ///   (or on the very first state / during server-authorized teleport grace).
    /// - Fast packets (`dt < 50 ms`) accumulate elapsed time from the last accepted anchor AND still
    ///   reject blatant single-packet teleports immediately so 50+ Hz packet spam cannot bypass checks!
    pub fn validate_state(
        &mut self,
        expected_id: PlayerId,
        state: &PlayerState,
        now: Instant,
    ) -> Result<(), AnticheatViolation> {
        self.validate_state_authoritative(expected_id, state, false, None, now)
    }

    /// Same as [`Self::validate_state`], plus passenger-following awareness (legacy wrapper).
    pub fn validate_state_with_passenger_vehicle(
        &mut self,
        expected_id: PlayerId,
        state: &PlayerState,
        tracked_vehicle_pos: Option<[f32; 3]>,
        now: Instant,
    ) -> Result<(), AnticheatViolation> {
        self.validate_state_authoritative(
            expected_id,
            state,
            tracked_vehicle_pos.is_some(),
            tracked_vehicle_pos,
            now,
        )
    }

    /// Server-authoritative state validation:
    /// - `server_in_veh` MUST come from server-tracked [`crate::EntityAuthority::player_seat`]
    ///   (NEVER trusting client-reported `state.seat_idx`/`state.veh_model` to unlock 450 m/s!).
    /// - Bounded snap-back grace (`expected_snap`) accepts ONLY positions arriving within 12 m
    ///   of the server-issued `snap_pos`, blocking arbitrary relocation during snap-back.
    /// - Rejects overspeed packets immediately on strike 1 (never broadcasting invalid states).
    pub fn validate_state_authoritative(
        &mut self,
        expected_id: PlayerId,
        state: &PlayerState,
        server_in_veh: bool,
        tracked_vehicle_pos: Option<[f32; 3]>,
        now: Instant,
    ) -> Result<(), AnticheatViolation> {
        let res =
            self.validate_state_inner(expected_id, state, server_in_veh, tracked_vehicle_pos, now);
        if res.is_ok()
            && !server_in_veh
            && state.veh_model == 0
            && state.vel[2].abs() < GROUNDED_MAX_VERTICAL_SPEED_MPS
            && state.pos[2] > MIN_WORLD_Z + 300.0
        {
            self.last_grounded_pos = Some(state.pos);
        }
        res
    }

    fn validate_state_inner(
        &mut self,
        expected_id: PlayerId,
        state: &PlayerState,
        server_in_veh: bool,
        tracked_vehicle_pos: Option<[f32; 3]>,
        now: Instant,
    ) -> Result<(), AnticheatViolation> {
        const PASSENGER_VEHICLE_ATTACH_RADIUS_M: f32 = 25.0;
        const SNAP_BACK_ACCEPT_RADIUS_M: f32 = 12.0;

        // 1. Finite float sanity check.
        let floats = [
            state.pos[0],
            state.pos[1],
            state.pos[2],
            state.heading,
            state.vel[0],
            state.vel[1],
            state.vel[2],
            state.veh_pos[0],
            state.veh_pos[1],
            state.veh_pos[2],
            state.veh_heading,
        ];
        if floats.iter().any(|v| !v.is_finite()) {
            return Err(AnticheatViolation::NonFiniteFloat);
        }

        // 2. Spoofed player_id check (`PlayerId::NONE` is allowed as unset, any other mismatch is rejected).
        if state.player_id.is_valid() && state.player_id != expected_id {
            return Err(AnticheatViolation::SpoofedPlayerId {
                expected: expected_id,
                reported: state.player_id,
            });
        }

        // 3. World bounds check.
        if !in_world_bounds(state.pos) {
            return Err(AnticheatViolation::OutOfWorldBounds { pos: state.pos });
        }
        if (state.veh_model != 0 || state.veh_net_id.is_valid()) && !in_world_bounds(state.veh_pos) {
            return Err(AnticheatViolation::OutOfWorldBounds { pos: state.veh_pos });
        }

        let near_tracked_vehicle = tracked_vehicle_pos.is_some_and(|vpos| {
            let dx = state.pos[0] - vpos[0];
            let dy = state.pos[1] - vpos[1];
            let dz = state.pos[2] - vpos[2];
            let d_sq = dx * dx + dy * dy + dz * dz;
            d_sq.is_finite()
                && d_sq <= PASSENGER_VEHICLE_ATTACH_RADIUS_M * PASSENGER_VEHICLE_ATTACH_RADIUS_M
        });

        // 4. Reported velocity magnitude sanity using SERVER-AUTHORITATIVE vehicle status only!
        let in_veh = server_in_veh || near_tracked_vehicle;
        let max_vel = if in_veh {
            MAX_VEHICLE_SPEED_MPS + 50.0
        } else {
            MAX_FOOT_SPEED_MPS + 50.0
        };
        let vel_sq =
            state.vel[0] * state.vel[0] + state.vel[1] * state.vel[1] + state.vel[2] * state.vel[2];
        if vel_sq > max_vel * max_vel {
            return Err(AnticheatViolation::ImpossibleVelocity {
                speed_mps: vel_sq.sqrt(),
                max_mps: max_vel,
            });
        }

        // 5. Displacement / speed check against last ACCEPTED anchor.
        let in_admin_grace = self.teleport_grace_until.is_some_and(|u| now <= u);
        if in_admin_grace || near_tracked_vehicle {
            self.last_pos = Some(state.pos);
            self.last_state_at = Some(now);
            return Ok(());
        }

        // Bounded snap-back convergence window: ONLY accept positions converging within 12 m of
        // the server-issued `snap_pos` — reject any attempt to warp to an unrelated coordinate!
        if let Some((snap_pos, _rejected_pos, _rtt_drop_until, until)) = self.expected_snap {
            let sdx = state.pos[0] - snap_pos[0];
            let sdy = state.pos[1] - snap_pos[1];
            let sdz = state.pos[2] - snap_pos[2];
            let snap_dist_sq = sdx * sdx + sdy * sdy + sdz * sdz;
            if snap_dist_sq <= SNAP_BACK_ACCEPT_RADIUS_M * SNAP_BACK_ACCEPT_RADIUS_M {
                self.expected_snap = None;
                self.snap_noncompliant = false;
                self.snaps_ignored = 0;
                self.last_pos = Some(state.pos);
                self.last_state_at = Some(now);
                self.sustained_speed_strikes = 0;
                return Ok(());
            }
            if now <= until {
                // Still inside the window: packets sent before the client saw the snap-back
                // (lag, resends, a hitch flushing queued states) are dropped, never counted.
                self.snap_noncompliant = true;
                return Err(AnticheatViolation::PendingSnapBack);
            }
            // Window over and the client still reports elsewhere: one ignored snap-back. The
            // packet is then judged against the snap target, which issues a fresh snap-back.
            self.expected_snap = None;
            if std::mem::take(&mut self.snap_noncompliant) {
                self.snaps_ignored = self.snaps_ignored.saturating_add(1);
            }
        }

        // A boot lift changes the anchor for this sample only, after validating identity,
        // bounds, velocity and pending corrections. It grants no teleport grace.
        if self.boot_landing.is_recovery(
            self.last_pos,
            state.pos,
            !in_veh && state.veh_model == 0,
            now,
        ) {
            self.reset_accepted_pos(state.pos, now);
            return Ok(());
        }

        let Some((prev_pos, prev_at)) = self.last_pos.zip(self.last_state_at) else {
            self.last_pos = Some(state.pos);
            self.last_state_at = Some(now);
            return Ok(());
        };

        let dt = now.saturating_duration_since(prev_at);
        let dx = state.pos[0] - prev_pos[0];
        let dy = state.pos[1] - prev_pos[1];
        let dz = state.pos[2] - prev_pos[2];
        let dist_sq = dx * dx + dy * dy + dz * dz;
        let max_speed = if in_veh {
            MAX_VEHICLE_SPEED_MPS
        } else {
            MAX_FOOT_SPEED_MPS
        };

        if dt < Duration::from_millis(50) {
            // Fast sub-50ms packet: DO NOT advance `last_pos`/`last_state_at` so `dt` accumulates
            // across packets, AND cap single-packet displacement at the exact 50 ms envelope so
            // cheaters cannot blink-teleport 50-135 m away and back inside a sub-50ms window!
            let instant_cap = JITTER_ALLOWANCE_M + max_speed * 0.05;
            if dist_sq > instant_cap * instant_cap {
                let dist = dist_sq.sqrt();
                let dt_s = dt.as_secs_f32().max(0.001);
                return Err(AnticheatViolation::ImpossibleSpeed {
                    speed_mps: (dist - JITTER_ALLOWANCE_M).max(0.0) / dt_s,
                    max_mps: max_speed,
                    distance_m: dist,
                    dt_s,
                });
            }
            return Ok(());
        }

        let dt_s = dt.as_secs_f32();
        let safe_dist = JITTER_ALLOWANCE_M + max_speed * dt_s;
        if dist_sq <= safe_dist * safe_dist {
            self.sustained_speed_strikes = self.sustained_speed_strikes.saturating_sub(1);
            self.last_pos = Some(state.pos);
            self.last_state_at = Some(now);
            return Ok(());
        }

        // Violation! NEVER advance `self.last_pos` or broadcast the overspeed state (reject from strike 1!).
        let dist = dist_sq.sqrt();
        let effective_dist = (dist - JITTER_ALLOWANCE_M).max(0.0);
        let speed = effective_dist / dt_s;
        self.sustained_speed_strikes = self.sustained_speed_strikes.saturating_add(1);
        Err(AnticheatViolation::ImpossibleSpeed {
            speed_mps: speed,
            max_mps: max_speed,
            distance_m: dist,
            dt_s,
        })
    }

    fn decay_strikes(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last_strike_decay);
        if elapsed >= Duration::from_secs(10) {
            let steps = (elapsed.as_secs() / 10) as u32;
            self.strikes = self.strikes.saturating_sub(steps.saturating_mul(2));
            self.last_strike_decay = now;
        }
    }
}

/// Checks whether a verified Ed25519 client is authorized to invoke `admin:*` events.
///
/// Non-loopback clients MUST be explicitly listed in `admin_identities`.
/// Loopback (`127.0.0.1` / `::1`) clients are authorized only when `allow_loopback_admin` is true.
pub fn is_authorized_admin(
    identity_id: &PlayerIdentityId,
    src_ip: IpAddr,
    admin_identities: &[String],
    allow_loopback_admin: bool,
) -> bool {
    if allow_loopback_admin && src_ip.is_loopback() {
        return true;
    }
    let ident = identity_id.as_str().trim();
    if ident.is_empty() {
        return false;
    }
    admin_identities.iter().any(|allowed| {
        let trimmed = allowed.trim();
        !trimmed.is_empty() && trimmed.eq_ignore_ascii_case(ident)
    })
}

/// Canonicalizes IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) to their IPv4 form.
#[inline]
pub fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    }
}

/// Validation error for an incoming client `NetEvent` name/payload envelope.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PayloadViolation {
    EmptyEventName,
    EventNameTooLong { len: usize, max: usize },
    InvalidEventNameControlChar,
    ReservedNamespaceSpoof,
    PayloadTooLarge { len: usize, max: usize },
}

/// Validates a client-originated `NetEvent` envelope against string bombs, control characters,
/// oversized payloads, and reserved internal namespace (`__am:*`, `__lmp3:*`) forgery.
///
/// Pass `allow_rpc_request = true` only on the server path that explicitly routes `__am:rpc:req`
/// into the rate-limited RPC dispatcher.
pub fn validate_net_event_envelope(
    name: &str,
    payload: &[u8],
    allow_rpc_request: bool,
) -> Result<(), PayloadViolation> {
    if name.is_empty() {
        return Err(PayloadViolation::EmptyEventName);
    }
    if name.len() > MAX_STRING_LEN {
        return Err(PayloadViolation::EventNameTooLong {
            len: name.len(),
            max: MAX_STRING_LEN,
        });
    }
    if name.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(PayloadViolation::InvalidEventNameControlChar);
    }
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("__lmp3:") {
        return Err(PayloadViolation::ReservedNamespaceSpoof);
    }
    if lower.starts_with("__am:") && !(allow_rpc_request && name == "__am:rpc:req") {
        return Err(PayloadViolation::ReservedNamespaceSpoof);
    }
    if payload.len() > MAX_EVENT_PAYLOAD_LEN {
        return Err(PayloadViolation::PayloadTooLarge {
            len: payload.len(),
            max: MAX_EVENT_PAYLOAD_LEN,
        });
    }
    Ok(())
}

/// Maximum UTF-8 byte length of a client-supplied State Bag key.
pub const MAX_STATE_BAG_KEY_LEN: usize = 64;

/// Validation error for a client-initiated State Bag mutation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StateBagViolation {
    InvalidKey,
    ForbiddenGlobalWrite,
    CrossPlayerWrite { sender: PlayerId, target: PlayerId },
    UnownedEntityWrite { sender: PlayerId },
    ServerOnlyKey { key: String },
}

/// Validates whether `sender` is authorized to write `key` on `target` State Bag.
///
/// Non-admin clients may NEVER write `Global`, another player's bag, an entity they do not own,
/// or any key outside the strict server allowlist (`player:anim`, `player:voice_mode`,
/// `player:custom:<suffix>`, `entity:anim`, `entity:lights`, `entity:custom:<suffix>`).
pub fn validate_state_bag_write_policy(
    sender: PlayerId,
    is_admin: bool,
    target: BagTarget,
    key: &str,
    entity_owner: Option<PlayerId>,
) -> Result<(), StateBagViolation> {
    if key.is_empty()
        || key.len() > MAX_STATE_BAG_KEY_LEN
        || key.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return Err(StateBagViolation::InvalidKey);
    }
    if is_admin {
        return Ok(());
    }
    match target {
        BagTarget::Global => Err(StateBagViolation::ForbiddenGlobalWrite),
        BagTarget::Player(target_id) => {
            if target_id != sender {
                return Err(StateBagViolation::CrossPlayerWrite {
                    sender,
                    target: target_id,
                });
            }
            if crate::server::is_client_writable_player_bag_key(key) {
                Ok(())
            } else {
                Err(StateBagViolation::ServerOnlyKey {
                    key: key.to_owned(),
                })
            }
        }
        BagTarget::Entity(_) => {
            if entity_owner != Some(sender) {
                return Err(StateBagViolation::UnownedEntityWrite { sender });
            }
            if crate::server::is_client_writable_entity_bag_key(key) {
                Ok(())
            } else {
                Err(StateBagViolation::ServerOnlyKey {
                    key: key.to_owned(),
                })
            }
        }
    }
}

/// A player moving up or down slower than this on foot is standing on something.
const GROUNDED_MAX_VERTICAL_SPEED_MPS: f32 = 1.0;

/// Under the world inside its area: the player fell through it (ground not streamed in yet),
/// which is no cheat; a cheater gains nothing down there.
pub fn fell_out_of_world(pos: [f32; 3]) -> bool {
    pos[2] < MIN_WORLD_Z && pos[0].abs() <= MAX_WORLD_XY && pos[1].abs() <= MAX_WORLD_XY
}

#[inline]
fn in_world_bounds(pos: [f32; 3]) -> bool {
    pos[0].abs() <= MAX_WORLD_XY
        && pos[1].abs() <= MAX_WORLD_XY
        && pos[2] >= MIN_WORLD_Z
        && pos[2] <= MAX_WORLD_Z
}

#[inline]
fn escalate_strikes(strikes: &mut u32, weight: u32, policy: &RateLimitPolicy) -> StrikeAction {
    *strikes = strikes.saturating_add(weight);
    if *strikes >= policy.temp_ban_strikes {
        StrikeAction::TempBan(policy.temp_ban_duration)
    } else if *strikes >= policy.kick_strikes {
        StrikeAction::Kick
    } else if *strikes >= policy.warn_strikes {
        StrikeAction::Warn
    } else {
        StrikeAction::Drop
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snap_back_grace_rejects_arbitrary_new_teleport_target() {
        let policy = RateLimitPolicy::default();
        let t0 = Instant::now();
        let mut guard = ClientGuard::new(&policy, t0);
        let pos_a = [10.0, 20.0, 5.0];
        let st_a = PlayerState {
            player_id: PlayerId(1),
            pos: pos_a,
            ..PlayerState::default()
        };
        assert!(
            guard
                .validate_state_authoritative(PlayerId(1), &st_a, false, None, t0)
                .is_ok()
        );

        // Trigger bounded snap-back to A (valid for 3 s).
        guard.set_snap_back_target(pos_a, t0 + Duration::from_secs(3));

        // Client attempts to jump to unrelated C (500 m away) during snap-back window -> MUST be
        // refused (dropped while the snap-back is pending, never accepted).
        let st_c = PlayerState {
            player_id: PlayerId(1),
            pos: [510.0, 20.0, 5.0],
            ..PlayerState::default()
        };
        assert!(matches!(
            guard.validate_state_authoritative(
                PlayerId(1),
                &st_c,
                false,
                None,
                t0 + Duration::from_millis(500)
            ),
            Err(AnticheatViolation::PendingSnapBack)
        ));
        assert_eq!(guard.last_accepted_pos(), Some(pos_a), "C was not accepted");

        // Returning within 12 m of snap target A is accepted cleanly!
        let st_snap = PlayerState {
            player_id: PlayerId(1),
            pos: [12.0, 20.0, 5.0],
            ..PlayerState::default()
        };
        assert!(
            guard
                .validate_state_authoritative(
                    PlayerId(1),
                    &st_snap,
                    false,
                    None,
                    t0 + Duration::from_millis(600)
                )
                .is_ok()
        );
    }

    #[test]
    fn a_fall_out_of_the_world_goes_back_to_the_last_ground() {
        let policy = RateLimitPolicy::default();
        let t0 = Instant::now();
        let mut guard = ClientGuard::new(&policy, t0);
        let standing = PlayerState {
            player_id: PlayerId(1),
            pos: [-5329.7, 3437.0, 66.7],
            ..PlayerState::default()
        };
        assert!(
            guard
                .validate_state_authoritative(PlayerId(1), &standing, false, None, t0)
                .is_ok()
        );
        let falling = PlayerState {
            pos: [-5329.7, 3437.0, 40.0],
            vel: [0.0, 0.0, -25.0],
            ..standing.clone()
        };
        assert!(
            guard
                .validate_state_authoritative(
                    PlayerId(1),
                    &falling,
                    false,
                    None,
                    t0 + Duration::from_millis(1500)
                )
                .is_ok()
        );
        assert_eq!(guard.last_grounded_pos(), Some(standing.pos));
        assert!(fell_out_of_world([-5329.2, 3435.8, -520.0]));
        assert!(!fell_out_of_world([-5329.2, 3435.8, 20.0]));
        assert!(!fell_out_of_world([MAX_WORLD_XY + 10.0, 0.0, -520.0]));
    }

    #[test]
    fn on_foot_client_spoofing_veh_model_cannot_exceed_foot_speed() {
        let policy = RateLimitPolicy::default();
        let t0 = Instant::now();
        let mut guard = ClientGuard::new(&policy, t0);
        let st0 = PlayerState {
            player_id: PlayerId(1),
            pos: [0.0, 0.0, 10.0],
            ..PlayerState::default()
        };
        assert!(
            guard
                .validate_state_authoritative(PlayerId(1), &st0, false, None, t0)
                .is_ok()
        );

        // Client spoofs veh_model != 0 and seat_idx = 0 while server_in_veh = false, moving at 350 m/s
        // (above MAX_FOOT_SPEED_MPS=250 + 50, below MAX_VEHICLE_SPEED_MPS=450)!
        let spoof = PlayerState {
            player_id: PlayerId(1),
            pos: [350.0, 0.0, 10.0],
            vel: [350.0, 0.0, 0.0],
            veh_model: 0xDEAD_BEEF,
            seat_idx: 0,
            ..PlayerState::default()
        };
        assert!(
            guard
                .validate_state_authoritative(
                    PlayerId(1),
                    &spoof,
                    false,
                    None,
                    t0 + Duration::from_secs(1)
                )
                .is_err(),
            "spoofed veh_model while server_in_veh=false must be rejected on strike 1"
        );
    }

    /// wire-02: once the table is full, a packet from a new source must not cost a full-table
    /// scan (spoofed-source floods would otherwise stall the single-threaded step loop).
    #[test]
    fn audit_full_ip_table_new_source_is_not_a_table_scan() {
        let t0 = Instant::now();
        let mut guard = IpGuard::new(RateLimitPolicy::default());
        let ip = |n: u32| IpAddr::V4(std::net::Ipv4Addr::from(0x0A00_0000 | n));
        for n in 0..MAX_TRACKED_IPS as u32 {
            assert_eq!(guard.allow_packet(ip(n), t0), StrikeAction::Allow);
        }
        let start = Instant::now();
        for n in 0..20_000u32 {
            assert_eq!(
                guard.allow_packet(ip(MAX_TRACKED_IPS as u32 + n), t0),
                StrikeAction::Allow
            );
        }
        let elapsed = start.elapsed();
        assert!(guard.entries.len() <= MAX_TRACKED_IPS);
        assert!(
            elapsed < Duration::from_millis(500),
            "20k new-source packets on a full table took {elapsed:?}"
        );
    }
}

/// How often one player may fire `OnSuspiciousAction` for one category. A flood (chat spam,
/// spoofed writes) is reported, not once per offending packet: each report runs every resource's
/// handlers and a script flush on the main thread.
pub const SUSPICIOUS_HOOK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);
/// Player and category pairs remembered before old ones are forgotten.
const SUSPICIOUS_HOOK_MAX_TRACKED: usize = 4096;

/// Lets an `OnSuspiciousAction` report through at most once per [`SUSPICIOUS_HOOK_INTERVAL`] per
/// player and category, and counts the ones held back.
#[derive(Debug, Default)]
pub struct SuspiciousHookGate {
    last: std::collections::HashMap<(americasm_proto::PlayerId, String), std::time::Instant>,
    /// Reports held back since start (diagnostics).
    pub held_back: u64,
}

impl SuspiciousHookGate {
    pub fn admit(
        &mut self,
        player: americasm_proto::PlayerId,
        category: &str,
        now: std::time::Instant,
    ) -> bool {
        let key = (player, category.to_owned());
        if let Some(at) = self.last.get(&key)
            && now.saturating_duration_since(*at) < SUSPICIOUS_HOOK_INTERVAL
        {
            self.held_back = self.held_back.saturating_add(1);
            return false;
        }
        if self.last.len() >= SUSPICIOUS_HOOK_MAX_TRACKED {
            self.last
                .retain(|_, at| now.saturating_duration_since(*at) < SUSPICIOUS_HOOK_INTERVAL);
        }
        self.last.insert(key, now);
        true
    }
}

#[cfg(test)]
mod suspicious_hook_gate_tests {
    use super::*;
    use americasm_proto::PlayerId;
    use std::time::{Duration, Instant};

    #[test]
    fn one_report_per_player_and_category_per_interval() {
        let mut g = SuspiciousHookGate::default();
        let t0 = Instant::now();
        assert!(g.admit(PlayerId(1), "flood", t0));
        for ms in [1, 50, 249] {
            assert!(!g.admit(PlayerId(1), "flood", t0 + Duration::from_millis(ms)));
        }
        // Another category, another player: their own interval.
        assert!(g.admit(PlayerId(1), "movement", t0));
        assert!(g.admit(PlayerId(2), "flood", t0));
        assert!(g.admit(PlayerId(1), "flood", t0 + SUSPICIOUS_HOOK_INTERVAL));
        assert_eq!(g.held_back, 3);
    }

    #[test]
    fn the_table_stays_bounded() {
        let mut g = SuspiciousHookGate::default();
        let t0 = Instant::now();
        for id in 0..10_000u16 {
            assert!(g.admit(PlayerId(id), "flood", t0 + Duration::from_secs(u64::from(id))));
        }
        assert!(g.last.len() <= SUSPICIOUS_HOOK_MAX_TRACKED);
    }
}
