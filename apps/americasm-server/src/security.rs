//! Server security hardening: authenticated Ed25519 admin authorization, per-IP and
//! per-client token-bucket rate limiting with strike escalation, and server-authoritative
//! anticheat sanity validation.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::time::{Duration, Instant};

use americasm_proto::{PlayerId, PlayerIdentityId, PlayerState};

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

/// Single-tick blatant teleport speed threshold (triggers immediate rejection).
const BLATANT_TELEPORT_SPEED_MPS: f32 = 2000.0;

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
        Self {
            tokens: capacity,
            capacity,
            refill_per_sec,
            last_refill: now,
        }
    }

    pub fn allow(&mut self, cost: f64, now: Instant) -> bool {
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

/// Per-client rate limiter + server-authoritative anticheat tracker.
pub struct ClientGuard {
    event_bucket: TokenBucket,
    chat_bucket: TokenBucket,
    strikes: u32,
    last_strike_decay: Instant,
    last_pos: Option<[f32; 3]>,
    last_state_at: Option<Instant>,
    sustained_speed_strikes: u32,
    teleport_grace_until: Option<Instant>,
    expected_snap: Option<([f32; 3], Option<[f32; 3]>, Instant, Instant)>,
    ping_bucket: TokenBucket,
    /// Own packet budget for AEAD-authenticated datagrams, which skip the shared per-IP bucket.
    session_packet_bucket: TokenBucket,
    /// OneSync ambient promotions (a legit population owner sends at most 6 per second).
    ambient_promote_bucket: TokenBucket,
}

impl ClientGuard {
    pub fn new(policy: &RateLimitPolicy, now: Instant) -> Self {
        Self {
            event_bucket: TokenBucket::new(policy.event_burst, policy.events_per_sec, now),
            chat_bucket: TokenBucket::new(policy.chat_burst, policy.chat_per_sec, now),
            strikes: 0,
            last_strike_decay: now,
            last_pos: None,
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
        }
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

    pub fn allow_event(&mut self, policy: &RateLimitPolicy, now: Instant) -> StrikeAction {
        self.decay_strikes(now);
        if self.event_bucket.allow(1.0, now) {
            StrikeAction::Allow
        } else {
            escalate_strikes(&mut self.strikes, 2, policy)
        }
    }

    pub fn allow_chat(&mut self, policy: &RateLimitPolicy, now: Instant) -> StrikeAction {
        self.decay_strikes(now);
        if self.chat_bucket.allow(1.0, now) {
            StrikeAction::Allow
        } else {
            escalate_strikes(&mut self.strikes, 2, policy)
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
    }

    /// Returns the last server-accepted position for this client (used for anticheat snap-back).
    pub fn last_accepted_pos(&self) -> Option<[f32; 3]> {
        self.last_pos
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
        if state.veh_model != 0 && !in_world_bounds(state.veh_pos) {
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
        if let Some((snap_pos, rejected_pos, rtt_drop_until, until)) = self.expected_snap {
            if now <= until {
                let sdx = state.pos[0] - snap_pos[0];
                let sdy = state.pos[1] - snap_pos[1];
                let sdz = state.pos[2] - snap_pos[2];
                let snap_dist_sq = sdx * sdx + sdy * sdy + sdz * sdz;
                if snap_dist_sq <= SNAP_BACK_ACCEPT_RADIUS_M * SNAP_BACK_ACCEPT_RADIUS_M {
                    self.expected_snap = None;
                    self.last_pos = Some(state.pos);
                    self.last_state_at = Some(now);
                    self.sustained_speed_strikes = 0;
                    return Ok(());
                }
                if now <= rtt_drop_until
                    && let Some(rpos) = rejected_pos
                {
                    let rdx = state.pos[0] - rpos[0];
                    let rdy = state.pos[1] - rpos[1];
                    let rdz = state.pos[2] - rpos[2];
                    let r_dist_sq = rdx * rdx + rdy * rdy + rdz * rdz;
                    if r_dist_sq <= 15.0 * 15.0 {
                        return Err(AnticheatViolation::PendingSnapBack);
                    }
                }
                let dist = snap_dist_sq.sqrt();
                return Err(AnticheatViolation::ImpossibleSpeed {
                    speed_mps: dist,
                    max_mps: if in_veh {
                        MAX_VEHICLE_SPEED_MPS
                    } else {
                        MAX_FOOT_SPEED_MPS
                    },
                    distance_m: dist,
                    dt_s: 0.1,
                });
            } else {
                self.expected_snap = None;
            }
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
            // across packets, AND still immediately catch blatant instant teleports!
            let instant_cap = JITTER_ALLOWANCE_M + BLATANT_TELEPORT_SPEED_MPS * 0.05;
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
    admin_identities
        .iter()
        .any(|allowed| allowed.trim().eq_ignore_ascii_case(identity_id.as_str()))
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

        // Client attempts to jump to unrelated C (500 m away) during snap-back window -> MUST reject!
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
            Err(AnticheatViolation::ImpossibleSpeed { .. })
        ));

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
