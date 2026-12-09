//! Track V3.6 — Server-Authoritative Anti-Cheat v2 & Queue Crash-Grace.
//!
//! Clean-room Rust implementation providing:
//! - Movement & physics envelope validation (per-mode speed & acceleration bounds with
//!   server-teleport, ragdoll, and RTT-latency grace windows for 0% false positives).
//! - Combat integrity checks (weapon fire-rate & range sanity, godmode damage-vs-health
//!   discrepancy scoring, and entity-spawn spam rate limiting).
//! - Configurable per-rule [`AntiCheatAction`] (`Log | Warn | Snapback | Kick | Ban`).
//! - [`SaltedBanMatcher`]: BLAKE3 keyed/salted non-reversible token-set ban matching.
//! - [`QueueGraceTable`]: 3-minute disconnect slot hold for crash/reconnect priority.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use americasm_proto::PlayerId;

/// Default queue crash-grace hold window (3 minutes = 180 seconds).
pub const DEFAULT_QUEUE_GRACE_DURATION: Duration = Duration::from_secs(180);

/// Default server-teleport grace window (1.5 s tolerates 1-2 RTTs of in-flight client packets).
pub const DEFAULT_TELEPORT_GRACE: Duration = Duration::from_millis(1_500);

/// Default ragdoll / explosion knockback grace window (2.5 s).
pub const DEFAULT_RAGDOLL_GRACE: Duration = Duration::from_millis(2_500);

/// Action enforced when an Anti-Cheat v2 rule triggers.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum AntiCheatAction {
    Log,
    Warn,
    Snapback,
    Kick,
    Ban,
}

/// Distinct Anti-Cheat v2 rule categories for per-rule action configuration.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum AntiCheatRule {
    MovementSpeed,
    MovementAcceleration,
    Teleport,
    FireRate,
    WeaponRange,
    Godmode,
    EntitySpam,
}

/// Configurable per-rule action policy for Anti-Cheat v2.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AntiCheatPolicy {
    pub movement_speed: AntiCheatAction,
    pub movement_acceleration: AntiCheatAction,
    pub teleport: AntiCheatAction,
    pub fire_rate: AntiCheatAction,
    pub weapon_range: AntiCheatAction,
    pub godmode: AntiCheatAction,
    pub entity_spam: AntiCheatAction,
    /// Maximum entity spawns allowed inside `entity_spam_window`.
    pub max_entity_spawns_per_window: usize,
    pub entity_spam_window: Duration,
    /// Minimum accumulated unaccounted damage before flagging godmode.
    pub godmode_damage_threshold: u32,
}

impl Default for AntiCheatPolicy {
    fn default() -> Self {
        Self {
            movement_speed: AntiCheatAction::Snapback,
            movement_acceleration: AntiCheatAction::Warn,
            teleport: AntiCheatAction::Snapback,
            fire_rate: AntiCheatAction::Warn,
            weapon_range: AntiCheatAction::Log,
            godmode: AntiCheatAction::Kick,
            entity_spam: AntiCheatAction::Kick,
            max_entity_spawns_per_window: 10,
            entity_spam_window: Duration::from_secs(5),
            godmode_damage_threshold: 150,
        }
    }
}

impl AntiCheatPolicy {
    #[inline]
    pub const fn action_for(&self, rule: AntiCheatRule) -> AntiCheatAction {
        match rule {
            AntiCheatRule::MovementSpeed => self.movement_speed,
            AntiCheatRule::MovementAcceleration => self.movement_acceleration,
            AntiCheatRule::Teleport => self.teleport,
            AntiCheatRule::FireRate => self.fire_rate,
            AntiCheatRule::WeaponRange => self.weapon_range,
            AntiCheatRule::Godmode => self.godmode,
            AntiCheatRule::EntitySpam => self.entity_spam,
        }
    }
}

/// Movement/vehicle locomotion mode determining physical speed & acceleration envelopes.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum MovementMode {
    OnFoot,
    Swimming,
    Parachute,
    GroundVehicle,
    Boat,
    Aircraft,
}

/// Physical speed & acceleration envelope for a [`MovementMode`].
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct PhysicsEnvelope {
    pub max_speed_mps: f32,
    pub max_accel_mps2: f32,
    pub base_jitter_m: f32,
}

impl MovementMode {
    #[inline]
    pub const fn envelope(self) -> PhysicsEnvelope {
        match self {
            Self::OnFoot => PhysicsEnvelope {
                max_speed_mps: 14.0,
                max_accel_mps2: 45.0,
                base_jitter_m: 6.0,
            },
            Self::Swimming => PhysicsEnvelope {
                max_speed_mps: 8.5,
                max_accel_mps2: 30.0,
                base_jitter_m: 5.0,
            },
            Self::Parachute => PhysicsEnvelope {
                max_speed_mps: 65.0,
                max_accel_mps2: 60.0,
                base_jitter_m: 12.0,
            },
            Self::GroundVehicle => PhysicsEnvelope {
                max_speed_mps: 115.0,
                max_accel_mps2: 90.0,
                base_jitter_m: 16.0,
            },
            Self::Boat => PhysicsEnvelope {
                max_speed_mps: 65.0,
                max_accel_mps2: 55.0,
                base_jitter_m: 12.0,
            },
            Self::Aircraft => PhysicsEnvelope {
                max_speed_mps: 260.0,
                max_accel_mps2: 140.0,
                base_jitter_m: 25.0,
            },
        }
    }
}

/// Structured violation emitted by [`AntiCheatEngine`].
#[derive(Clone, Debug, PartialEq)]
pub struct AntiCheatFinding {
    pub player_id: PlayerId,
    pub rule: AntiCheatRule,
    pub action: AntiCheatAction,
    pub detail: String,
    pub snapback_pos: Option<[f32; 3]>,
}

/// Per-player Anti-Cheat v2 tracking state.
#[derive(Clone, Debug)]
struct PlayerTrack {
    last_pos: Option<[f32; 3]>,
    last_vel_mps: f32,
    last_sample_at: Option<Instant>,
    teleport_grace_until: Option<Instant>,
    ragdoll_grace_until: Option<Instant>,
    last_shot_at: Option<Instant>,
    rapid_fire_streak: u32,
    expected_damage_unaccounted: u32,
    last_observed_health: Option<u16>,
    entity_spawns: VecDeque<Instant>,
}

impl Default for PlayerTrack {
    fn default() -> Self {
        Self {
            last_pos: None,
            last_vel_mps: 0.0,
            last_sample_at: None,
            teleport_grace_until: None,
            ragdoll_grace_until: None,
            last_shot_at: None,
            rapid_fire_streak: 0,
            expected_damage_unaccounted: 0,
            last_observed_health: None,
            entity_spawns: VecDeque::new(),
        }
    }
}

/// Server-authoritative Anti-Cheat v2 validator.
#[derive(Clone, Debug)]
pub struct AntiCheatEngine {
    policy: AntiCheatPolicy,
    players: HashMap<PlayerId, PlayerTrack>,
}

impl Default for AntiCheatEngine {
    fn default() -> Self {
        Self::new(AntiCheatPolicy::default())
    }
}

impl AntiCheatEngine {
    pub fn new(policy: AntiCheatPolicy) -> Self {
        Self {
            policy,
            players: HashMap::new(),
        }
    }

    pub fn policy(&self) -> &AntiCheatPolicy {
        &self.policy
    }

    pub fn set_policy(&mut self, policy: AntiCheatPolicy) {
        self.policy = policy;
    }

    /// Removes all tracking state when a player disconnects.
    pub fn remove_player(&mut self, player_id: PlayerId) {
        self.players.remove(&player_id);
    }

    /// Grants a server-authorized teleport grace window and snaps the reference position so
    /// legitimate spawns/admin teleports produce 0% false positives.
    pub fn grant_teleport_grace(
        &mut self,
        player_id: PlayerId,
        target_pos: [f32; 3],
        now: Instant,
        duration: Duration,
    ) {
        let track = self.players.entry(player_id).or_default();
        track.last_pos = Some(target_pos);
        track.last_vel_mps = 0.0;
        track.last_sample_at = Some(now);
        track.teleport_grace_until = Some(now + duration);
    }

    /// Grants a ragdoll/knockback grace window so explosion launches or falls never trigger false positives.
    pub fn grant_ragdoll_grace(
        &mut self,
        player_id: PlayerId,
        now: Instant,
        duration: Duration,
    ) {
        let track = self.players.entry(player_id).or_default();
        track.ragdoll_grace_until = Some(now + duration);
    }

    /// Validates a player's movement sample against the mode's speed & acceleration envelope,
    /// taking RTT latency and teleport/ragdoll grace windows into account.
    #[allow(clippy::too_many_arguments)]
    pub fn validate_movement(
        &mut self,
        player_id: PlayerId,
        pos: [f32; 3],
        mode: MovementMode,
        rtt_ms: u32,
        is_ragdoll: bool,
        now: Instant,
    ) -> Result<(), AntiCheatFinding> {
        if !pos.iter().all(|c| c.is_finite()) {
            return Err(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::Teleport,
                action: self.policy.action_for(AntiCheatRule::Teleport),
                detail: "non-finite position coordinates".to_owned(),
                snapback_pos: self.players.get(&player_id).and_then(|t| t.last_pos),
            });
        }

        let track = self.players.entry(player_id).or_default();
        if is_ragdoll {
            track.ragdoll_grace_until = Some(now + DEFAULT_RAGDOLL_GRACE);
        }

        let (Some(prev_pos), Some(prev_at)) = (track.last_pos, track.last_sample_at) else {
            track.last_pos = Some(pos);
            track.last_vel_mps = 0.0;
            track.last_sample_at = Some(now);
            return Ok(());
        };

        // Inside server-teleport or ragdoll grace window: accept seamlessly and update anchor.
        let in_tp_grace = track.teleport_grace_until.is_some_and(|until| now < until);
        let in_ragdoll_grace = track.ragdoll_grace_until.is_some_and(|until| now < until);
        if in_tp_grace || in_ragdoll_grace {
            track.last_pos = Some(pos);
            track.last_vel_mps = 0.0;
            track.last_sample_at = Some(now);
            return Ok(());
        }

        let dt_s = now
            .saturating_duration_since(prev_at)
            .as_secs_f32()
            .max(0.016);
        let dx = pos[0] - prev_pos[0];
        let dy = pos[1] - prev_pos[1];
        let dz = pos[2] - prev_pos[2];
        let dist_m = (dx * dx + dy * dy + dz * dz).sqrt();
        let env = mode.envelope();

        // RTT-scaled latency allowance: high-latency jitter can bunch 2-3 packets together.
        let rtt_sec = (rtt_ms.min(1_000) as f32) / 1000.0;
        let latency_allowance_m = env.base_jitter_m + env.max_speed_mps * (rtt_sec * 0.5);
        let max_step_m = env.max_speed_mps * dt_s + latency_allowance_m;

        // Blatant single-step teleport check (> 4x allowed step and > 60 m).
        if dist_m > (max_step_m * 4.0).max(60.0) {
            return Err(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::Teleport,
                action: self.policy.action_for(AntiCheatRule::Teleport),
                detail: format!(
                    "teleport jump {:.1}m in {:.3}s (max_step={:.1}m, mode={mode:?})",
                    dist_m, dt_s, max_step_m
                ),
                snapback_pos: Some(prev_pos),
            });
        }

        // Sustained speed envelope check.
        if dist_m > max_step_m {
            let eff_speed = dist_m / dt_s;
            return Err(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::MovementSpeed,
                action: self.policy.action_for(AntiCheatRule::MovementSpeed),
                detail: format!(
                    "speed {:.1}m/s exceeds envelope {:.1}m/s (dist={:.1}m, dt={:.3}s, mode={mode:?})",
                    eff_speed, env.max_speed_mps, dist_m, dt_s
                ),
                snapback_pos: Some(prev_pos),
            });
        }

        // Acceleration envelope check (after subtracting latency jitter).
        let effective_dist = (dist_m - latency_allowance_m).max(0.0);
        let speed_mps = effective_dist / dt_s;
        let accel_mps2 = (speed_mps - track.last_vel_mps).abs() / dt_s;
        if effective_dist > 0.0 && accel_mps2 > env.max_accel_mps2 * 2.5 {
            return Err(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::MovementAcceleration,
                action: self.policy.action_for(AntiCheatRule::MovementAcceleration),
                detail: format!(
                    "acceleration {:.1}m/s^2 exceeds limit {:.1}m/s^2 (mode={mode:?})",
                    accel_mps2,
                    env.max_accel_mps2 * 2.5
                ),
                snapback_pos: Some(prev_pos),
            });
        }

        track.last_pos = Some(pos);
        track.last_vel_mps = (dist_m / dt_s).min(env.max_speed_mps);
        track.last_sample_at = Some(now);
        Ok(())
    }

    /// Validates a weapon shot's fire-rate and range against the authoritative weapon bounds.
    pub fn validate_weapon_shot(
        &mut self,
        player_id: PlayerId,
        min_fire_interval_ms: u32,
        max_range_m: f32,
        reported_distance_m: f32,
        now: Instant,
    ) -> Result<(), AntiCheatFinding> {
        if !reported_distance_m.is_finite()
            || reported_distance_m < 0.0
            || reported_distance_m > max_range_m
        {
            return Err(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::WeaponRange,
                action: self.policy.action_for(AntiCheatRule::WeaponRange),
                detail: format!(
                    "shot distance {:.1}m exceeds weapon max range {:.1}m",
                    reported_distance_m, max_range_m
                ),
                snapback_pos: None,
            });
        }

        let track = self.players.entry(player_id).or_default();
        // Allow 15% network jitter margin on fire interval.
        let min_interval = Duration::from_millis(((min_fire_interval_ms as f32) * 0.85) as u64);
        if let Some(prev) = track.last_shot_at {
            let elapsed = now.saturating_duration_since(prev);
            if elapsed < min_interval {
                track.rapid_fire_streak = track.rapid_fire_streak.saturating_add(1);
                if track.rapid_fire_streak >= 3 {
                    return Err(AntiCheatFinding {
                        player_id,
                        rule: AntiCheatRule::FireRate,
                        action: self.policy.action_for(AntiCheatRule::FireRate),
                        detail: format!(
                            "rapid fire: interval {}ms < min {}ms (streak={})",
                            elapsed.as_millis(),
                            min_interval.as_millis(),
                            track.rapid_fire_streak
                        ),
                        snapback_pos: None,
                    });
                }
            } else {
                track.rapid_fire_streak = 0;
            }
        }
        track.last_shot_at = Some(now);
        Ok(())
    }

    /// Records server-authoritative damage applied to `player_id` for godmode discrepancy scoring.
    pub fn record_expected_damage(&mut self, player_id: PlayerId, damage: u16) {
        let track = self.players.entry(player_id).or_default();
        track.expected_damage_unaccounted = track
            .expected_damage_unaccounted
            .saturating_add(u32::from(damage));
    }

    /// Reports the client's observed health and checks for godmode damage-vs-health discrepancy.
    pub fn report_observed_health(
        &mut self,
        player_id: PlayerId,
        observed_health: u16,
    ) -> Result<(), AntiCheatFinding> {
        let track = self.players.entry(player_id).or_default();
        if let Some(prev_hp) = track.last_observed_health {
            let actual_drop = u32::from(prev_hp.saturating_sub(observed_health));
            track.expected_damage_unaccounted = track
                .expected_damage_unaccounted
                .saturating_sub(actual_drop);
        }
        track.last_observed_health = Some(observed_health);

        if track.expected_damage_unaccounted >= self.policy.godmode_damage_threshold
            && observed_health > 0
        {
            let unaccounted = track.expected_damage_unaccounted;
            return Err(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::Godmode,
                action: self.policy.action_for(AntiCheatRule::Godmode),
                detail: format!(
                    "godmode discrepancy: {} expected damage unaccounted while health={}",
                    unaccounted, observed_health
                ),
                snapback_pos: None,
            });
        }
        Ok(())
    }

    /// Sliding-window entity-spawn spam detector.
    pub fn check_entity_spawn(
        &mut self,
        player_id: PlayerId,
        now: Instant,
    ) -> Result<(), AntiCheatFinding> {
        let track = self.players.entry(player_id).or_default();
        let window = self.policy.entity_spam_window;
        while let Some(&front) = track.entity_spawns.front() {
            if now.saturating_duration_since(front) > window {
                track.entity_spawns.pop_front();
            } else {
                break;
            }
        }
        if track.entity_spawns.len() >= self.policy.max_entity_spawns_per_window {
            return Err(AntiCheatFinding {
                player_id,
                rule: AntiCheatRule::EntitySpam,
                action: self.policy.action_for(AntiCheatRule::EntitySpam),
                detail: format!(
                    "entity spawn spam: {} spawns within {}s (cap={})",
                    track.entity_spawns.len(),
                    window.as_secs(),
                    self.policy.max_entity_spawns_per_window
                ),
                snapback_pos: None,
            });
        }
        track.entity_spawns.push_back(now);
        Ok(())
    }
}

/// Stored ban entry holding ONLY non-reversible BLAKE3 keyed digests (never raw tokens).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SaltedBanRecord {
    pub ban_id: String,
    pub reason: String,
    pub token_hashes: Vec<[u8; 32]>,
}

/// BLAKE3 keyed/salted non-reversible token-set ban matcher.
#[derive(Clone, Debug)]
pub struct SaltedBanMatcher {
    salt: [u8; 32],
    records: Vec<SaltedBanRecord>,
}

impl SaltedBanMatcher {
    pub fn new(salt: [u8; 32]) -> Self {
        Self {
            salt,
            records: Vec::new(),
        }
    }

    /// Computes a non-reversible salted BLAKE3 digest for a raw hardware/identity token.
    pub fn hash_token(&self, raw_token: &str) -> [u8; 32] {
        let normalized = raw_token.trim().to_ascii_lowercase();
        *blake3::keyed_hash(&self.salt, normalized.as_bytes()).as_bytes()
    }

    /// Inserts a ban record by hashing all raw tokens with this matcher's secret salt.
    /// Raw tokens are discarded immediately and never stored in memory.
    pub fn add_ban_tokens(
        &mut self,
        ban_id: impl Into<String>,
        reason: impl Into<String>,
        raw_tokens: &[&str],
    ) -> usize {
        let mut token_hashes: Vec<[u8; 32]> = raw_tokens
            .iter()
            .filter(|t| !t.trim().is_empty())
            .map(|t| self.hash_token(t))
            .collect();
        token_hashes.sort_unstable();
        token_hashes.dedup();
        let count = token_hashes.len();
        if count > 0 {
            self.records.push(SaltedBanRecord {
                ban_id: ban_id.into(),
                reason: reason.into(),
                token_hashes,
            });
        }
        count
    }

    /// Checks whether any incoming raw token matches a banned salted token set.
    /// Uses constant-time 32-byte comparison so timing never leaks stored digests.
    pub fn match_tokens(&self, candidate_tokens: &[&str]) -> Option<&SaltedBanRecord> {
        let candidate_hashes: Vec<[u8; 32]> = candidate_tokens
            .iter()
            .filter(|t| !t.trim().is_empty())
            .map(|t| self.hash_token(t))
            .collect();
        if candidate_hashes.is_empty() {
            return None;
        }
        for record in &self.records {
            for stored in &record.token_hashes {
                for cand in &candidate_hashes {
                    if ct_eq_32(stored, cand) {
                        return Some(record);
                    }
                }
            }
        }
        None
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

#[inline]
fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// 3-minute disconnect slot hold table so crashed/reconnecting players skip the join queue.
#[derive(Clone, Debug)]
pub struct QueueGraceTable {
    grace_duration: Duration,
    holds: HashMap<String, Instant>,
}

impl Default for QueueGraceTable {
    fn default() -> Self {
        Self::new(DEFAULT_QUEUE_GRACE_DURATION)
    }
}

impl QueueGraceTable {
    pub fn new(grace_duration: Duration) -> Self {
        Self {
            grace_duration,
            holds: HashMap::new(),
        }
    }

    #[inline]
    pub fn grace_duration(&self) -> Duration {
        self.grace_duration
    }

    /// Records a disconnect for `identity_id`, holding their slot until `now + grace_duration`.
    pub fn record_disconnect(&mut self, identity_id: impl Into<String>, now: Instant) {
        let id = identity_id.into();
        if id.trim().is_empty() {
            return;
        }
        self.holds.insert(id, now + self.grace_duration);
    }

    /// Returns `true` if `identity_id` currently has an unexpired crash-grace slot hold.
    pub fn has_active_grace(&self, identity_id: &str, now: Instant) -> bool {
        self.holds
            .get(identity_id)
            .is_some_and(|&expires_at| now < expires_at)
    }

    /// Consumes and returns `true` if `identity_id` reconnects before their 3-minute grace expires.
    pub fn consume_grace(&mut self, identity_id: &str, now: Instant) -> bool {
        match self.holds.remove(identity_id) {
            Some(expires_at) => now < expires_at,
            None => false,
        }
    }

    /// Evicts expired holds and returns the number of entries removed.
    pub fn prune_expired(&mut self, now: Instant) -> usize {
        let before = self.holds.len();
        self.holds.retain(|_, &mut expires_at| now < expires_at);
        before - self.holds.len()
    }

    /// Counts currently active (unexpired) slot holds.
    pub fn active_count(&self, now: Instant) -> usize {
        self.holds.values().filter(|&&exp| now < exp).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn movement_zero_false_positives_on_normal_gameplay_and_server_teleports() {
        let mut ac = AntiCheatEngine::default();
        let pid = PlayerId(1);
        let t0 = Instant::now();

        // Normal sprinting on foot (8 m/s) across 20 ticks.
        for i in 0..20u64 {
            let t = t0 + Duration::from_millis(i * 100);
            let x = (i as f32) * 0.8;
            assert!(
                ac.validate_movement(pid, [x, 0.0, 10.0], MovementMode::OnFoot, 60, false, t)
                    .is_ok()
            );
        }

        // Server-initiated teleport 5,000 m across the map -> 0 false positives!
        let t_tp = t0 + Duration::from_millis(2_100);
        ac.grant_teleport_grace(pid, [5_000.0, -2_000.0, 50.0], t_tp, DEFAULT_TELEPORT_GRACE);
        assert!(
            ac.validate_movement(
                pid,
                [5_000.0, -2_000.0, 50.0],
                MovementMode::OnFoot,
                80,
                false,
                t_tp + Duration::from_millis(100),
            )
            .is_ok()
        );

        // After teleport grace expires, a blatant client-side 1,000 m jump MUST be caught!
        let t_cheat = t_tp + DEFAULT_TELEPORT_GRACE + Duration::from_millis(200);
        let finding = ac
            .validate_movement(
                pid,
                [6_000.0, -2_000.0, 50.0],
                MovementMode::OnFoot,
                40,
                false,
                t_cheat,
            )
            .expect_err("blatant teleport must be flagged");
        assert_eq!(finding.rule, AntiCheatRule::Teleport);
        assert_eq!(finding.action, AntiCheatAction::Snapback);
        assert_eq!(finding.snapback_pos, Some([5_000.0, -2_000.0, 50.0]));
    }

    #[test]
    fn combat_rapid_fire_range_godmode_and_entity_spam_detection() {
        let policy = AntiCheatPolicy {
            fire_rate: AntiCheatAction::Kick,
            godmode: AntiCheatAction::Ban,
            max_entity_spawns_per_window: 3,
            ..Default::default()
        };
        let mut ac = AntiCheatEngine::new(policy);
        let pid = PlayerId(7);
        let t0 = Instant::now();

        // Out-of-range shot caught immediately.
        let range_err = ac
            .validate_weapon_shot(pid, 150, 120.0, 250.0, t0)
            .expect_err("out of range");
        assert_eq!(range_err.rule, AntiCheatRule::WeaponRange);

        // Rapid fire (20ms between shots when min is 150ms) caught on 3rd consecutive violation.
        assert!(ac.validate_weapon_shot(pid, 150, 120.0, 30.0, t0).is_ok());
        assert!(
            ac.validate_weapon_shot(pid, 150, 120.0, 30.0, t0 + Duration::from_millis(20))
                .is_ok()
        );
        assert!(
            ac.validate_weapon_shot(pid, 150, 120.0, 30.0, t0 + Duration::from_millis(40))
                .is_ok()
        );
        let rf_err = ac
            .validate_weapon_shot(pid, 150, 120.0, 30.0, t0 + Duration::from_millis(60))
            .expect_err("rapid fire must trigger");
        assert_eq!(rf_err.rule, AntiCheatRule::FireRate);
        assert_eq!(rf_err.action, AntiCheatAction::Kick);

        // Godmode: normal player who loses HP as expected -> 0 false positives.
        let legit = PlayerId(8);
        assert!(ac.report_observed_health(legit, 200).is_ok());
        ac.record_expected_damage(legit, 80);
        assert!(ac.report_observed_health(legit, 120).is_ok());

        // Cheater takes 200 expected damage but health stays locked at 200 -> flagged!
        let cheater = PlayerId(9);
        assert!(ac.report_observed_health(cheater, 200).is_ok());
        ac.record_expected_damage(cheater, 100);
        assert!(ac.report_observed_health(cheater, 200).is_ok());
        ac.record_expected_damage(cheater, 100);
        let gm_err = ac
            .report_observed_health(cheater, 200)
            .expect_err("godmode must trigger");
        assert_eq!(gm_err.rule, AntiCheatRule::Godmode);
        assert_eq!(gm_err.action, AntiCheatAction::Ban);

        // Entity spam: 3 spawns allowed, 4th within window rejected.
        for i in 0..3u64 {
            assert!(
                ac.check_entity_spawn(pid, t0 + Duration::from_millis(i * 100))
                    .is_ok()
            );
        }
        let spam_err = ac
            .check_entity_spawn(pid, t0 + Duration::from_millis(350))
            .expect_err("entity spam must trigger");
        assert_eq!(spam_err.rule, AntiCheatRule::EntitySpam);
    }

    #[test]
    fn salted_ban_matcher_non_reversible_and_salt_isolated() {
        let salt_a = [0x42u8; 32];
        let salt_b = [0x99u8; 32];
        let mut matcher_a = SaltedBanMatcher::new(salt_a);
        let matcher_b = SaltedBanMatcher::new(salt_b);

        let added = matcher_a.add_ban_tokens(
            "ban-001",
            "cheating",
            &["hwid:ABC-123", "cta:deadbeef01", "mac:00:11:22:33"],
        );
        assert_eq!(added, 3);
        assert_eq!(matcher_a.len(), 1);

        // Case-insensitive match on any single token in the set.
        let hit = matcher_a
            .match_tokens(&["hwid:abc-123", "cta:unrelated"])
            .expect("must match banned token");
        assert_eq!(hit.ban_id, "ban-001");
        assert_eq!(hit.reason, "cheating");

        // Clean user does not match.
        assert!(matcher_a.match_tokens(&["hwid:clean-999"]).is_none());

        // Different salt produces distinct non-reversible digest.
        assert_ne!(
            matcher_a.hash_token("hwid:abc-123"),
            matcher_b.hash_token("hwid:abc-123")
        );
    }

    #[test]
    fn queue_grace_table_holds_slot_for_3_minutes_and_expires() {
        let mut table = QueueGraceTable::default();
        assert_eq!(table.grace_duration(), Duration::from_secs(180));
        let t0 = Instant::now();

        table.record_disconnect("cta:player1", t0);
        assert!(table.has_active_grace("cta:player1", t0 + Duration::from_secs(60)));
        assert_eq!(table.active_count(t0 + Duration::from_secs(60)), 1);

        // Reconnect at 179 s -> honored and consumed!
        assert!(table.consume_grace("cta:player1", t0 + Duration::from_secs(179)));
        assert!(!table.consume_grace("cta:player1", t0 + Duration::from_secs(179)));

        // Record another disconnect and verify expiry at 180 s.
        table.record_disconnect("cta:player2", t0);
        assert!(!table.has_active_grace("cta:player2", t0 + Duration::from_secs(180)));
        assert!(!table.consume_grace("cta:player2", t0 + Duration::from_secs(181)));

        // Prune expired entries cleanly.
        table.record_disconnect("cta:player3", t0);
        assert_eq!(table.prune_expired(t0 + Duration::from_secs(181)), 1);
        assert_eq!(table.active_count(t0 + Duration::from_secs(181)), 0);
    }
}
