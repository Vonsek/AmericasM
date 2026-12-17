//! Server-authoritative lag-compensated combat hit validation.
//!
//! Maintains a rolling position history ring buffer per player. When a client submits a
//! [`WeaponFireEvent`], the server clamps lag-compensation rewind strictly to
//! `min(rtt_ms / 2 + interp_delay_ms, 250)` ms, enforces server-authoritative weapon damage,
//! minimum fire-interval rate limiting, and ray/cone headshot verification before mutating
//! victim health and emitting a [`DamageAck`].

use std::collections::{HashMap, HashSet, VecDeque};

use americasm_proto::{DamageAck, PlayerId, WeaponFireEvent};

/// Ring-buffer history retention window in milliseconds.
pub const LAG_COMP_HISTORY_MS: u32 = 500;

/// Strict upper ceiling (ms) on historical lag-compensation rewind (`min(rtt/2 + interp, 250)`).
pub const MAX_LAG_COMP_REWIND_MS: u32 = 250;

/// Default client interpolation buffer (ms) added to one-way RTT when computing rewind bounds.
pub const DEFAULT_INTERP_DELAY_MS: u32 = 100;

/// Maximum buffered position samples per player.
const MAX_HISTORY_SAMPLES: usize = 64;

/// Default full ped health on spawn/respawn.
pub const DEFAULT_MAX_HEALTH: f32 = 100.0;

/// Default body-shot damage per validated hit.
pub const BASE_SHOT_DAMAGE: f32 = 25.0;

/// Default headshot damage per validated hit.
pub const HEADSHOT_DAMAGE: f32 = 50.0;

/// Default minimum milliseconds between successive shots (anti-rapid-fire floor).
pub const DEFAULT_MIN_FIRE_INTERVAL_MS: u32 = 80;

/// Maximum validated weapon range in meters.
pub const MAX_SHOT_RANGE_M: f32 = 300.0;

/// Maximum allowed distance (meters) between a shooter's server-known position and their
/// reported `WeaponFireEvent::origin` (blocks map-wide magic-bullet origin spoofing).
pub const MAX_SHOT_ORIGIN_OFFSET_M: f32 = 8.0;

/// Ped hitbox capsule radius in meters (includes small animation/latency margin).
pub const PED_CAPSULE_RADIUS_M: f32 = 0.85;

/// Ped hitbox capsule full height in meters (`pos.z - 0.90 .. pos.z + 0.90`, centered on host engine pelvis).
pub const PED_CAPSULE_HEIGHT_M: f32 = 1.80;

/// Half-height of the host engine pelvis-centered ped capsule (`[pos.z - 0.90, pos.z + 0.90]`).
pub const PED_CAPSULE_HALF_HEIGHT_M: f32 = 0.90;

/// Vertical hit acceptance half-span above/below host engine pelvis (`pos.z ± 0.95 m`).
pub const PED_CAPSULE_VERTICAL_TOLERANCE_M: f32 = 0.95;

/// Head center elevation relative to host engine pelvis (`pos.z + 0.65 m`).
pub const PED_HEAD_CENTER_Z: f32 = 0.65;

/// Maximum ray-to-head-center perpendicular distance (m) allowed for a server-verified headshot.
pub const PED_HEAD_RADIUS_M: f32 = 0.45;

/// Minimum hit elevation relative to host engine pelvis (`pos.z + 0.45 m`) for a server-verified headshot.
pub const PED_HEAD_MIN_Z: f32 = 0.45;

/// Maximum allowed discrepancy between the rewound ray hit and client's `claimed_hit_pos`.
const CLAIMED_HIT_TOLERANCE_M: f32 = 2.5;

/// Fastest a client's own health report may raise its server health (natural regeneration).
/// Healing beyond this (items, revives) comes from the server itself.
pub const CLIENT_HEALTH_REGEN_PER_SEC: f32 = 2.0;

/// After a server-applied hit a client report never raises health for this long: the report
/// may have been read before the client applied the hit.
pub const CLIENT_HEALTH_RAISE_HOLDOFF_MS: u32 = 2_000;

/// A shot may reach the server this much sooner than its weapon's cadence allows: shots sent a
/// cadence apart arrive bunched up after network jitter. Over any run of shots the cadence holds.
pub const FIRE_RATE_JITTER_MS: u32 = 60;

/// More shots than this in one second is a flood that no weapon or client makes (the fastest gun
/// fires about 13 a second, clicking is capped at about 12): only a flood counts against a player.
pub const SHOT_FLOOD_PER_SEC: u16 = 30;

/// What the fire-rate check says about one shot.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FireRateVerdict {
    /// Within the weapon's cadence.
    Allowed,
    /// Sooner than the weapon fires (fast clicking): the shot is dropped, nothing more.
    TooSoon,
    /// More shots in a second than any weapon or client makes.
    Flood,
}

/// Server-authoritative weapon ballistic & fire-rate profile.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct WeaponProfile {
    pub body_damage: f32,
    pub headshot_damage: f32,
    pub min_fire_interval_ms: u32,
    pub max_range_m: f32,
}

/// Returns the server-authoritative [`WeaponProfile`] for `weapon_hash`.
#[inline]
pub fn weapon_profile(weapon_hash: u32) -> WeaponProfile {
    match weapon_hash {
        // Unarmed / melee (hash 0): strictly short melee range & low DPS!
        0 => WeaponProfile {
            body_damage: 10.0,
            headshot_damage: 15.0,
            min_fire_interval_ms: 400,
            max_range_m: 3.0,
        },
        // Standard sidearms (Pistol / Combat Pistol / AP Pistol)
        0x1b06_d571 | 0x5ef9_fec4 => WeaponProfile {
            body_damage: 25.0,
            headshot_damage: 50.0,
            min_fire_interval_ms: 150,
            max_range_m: 120.0,
        },
        0x22d8_fe39 => WeaponProfile {
            body_damage: 20.0,
            headshot_damage: 45.0,
            min_fire_interval_ms: 75,
            max_range_m: 120.0,
        },
        // SMGs & Rifles (Micro SMG / SMG / Assault Rifle / Carbine Rifle)
        0x1353_2244 | 0x2be6_766b | 0xbfefff6d | 0x83bf_0278 => WeaponProfile {
            body_damage: 22.0,
            headshot_damage: 48.0,
            min_fire_interval_ms: 75,
            max_range_m: 220.0,
        },
        // Shotguns (Pump Shotgun / Sawed-Off)
        0x1d07_3a89 | 0x7846_a318 => WeaponProfile {
            body_damage: 40.0,
            headshot_damage: 70.0,
            min_fire_interval_ms: 450,
            max_range_m: 60.0,
        },
        // Precision / Sniper Rifles
        0x05fc_3c11 | 0x0c47_2fe2 => WeaponProfile {
            body_damage: 75.0,
            headshot_damage: 100.0,
            min_fire_interval_ms: 700,
            max_range_m: MAX_SHOT_RANGE_M,
        },
        other => group_profile(other),
    }
}

/// Profiles for this game's own weapon items (clients send those since they give real items),
/// by weapon group, matching the FiveM weapons above.
fn group_profile(weapon_hash: u32) -> WeaponProfile {
    use americasm_proto::game_weapons::{WeaponGroup, weapon_group};
    match weapon_group(weapon_hash) {
        Some(WeaponGroup::Unarmed) => weapon_profile(0),
        Some(WeaponGroup::Melee) => WeaponProfile {
            body_damage: 20.0,
            headshot_damage: 25.0,
            min_fire_interval_ms: 600,
            max_range_m: 3.0,
        },
        Some(WeaponGroup::Pistol | WeaponGroup::Revolver) => weapon_profile(0x1b06_d571),
        Some(WeaponGroup::Smg | WeaponGroup::Rifle | WeaponGroup::Heavy) => {
            weapon_profile(0x83bf_0278)
        }
        Some(WeaponGroup::Shotgun) => weapon_profile(0x1d07_3a89),
        Some(WeaponGroup::Sniper) => weapon_profile(0x05fc_3c11),
        _ => WeaponProfile {
            body_damage: BASE_SHOT_DAMAGE,
            headshot_damage: HEADSHOT_DAMAGE,
            min_fire_interval_ms: DEFAULT_MIN_FIRE_INTERVAL_MS,
            max_range_m: MAX_SHOT_RANGE_M,
        },
    }
}

/// Computes the strict RTT-clamped lag-compensation rewind ceiling in milliseconds:
/// `min(shooter_rtt_ms / 2 + interp_delay_ms, MAX_LAG_COMP_REWIND_MS (250 ms))`.
#[inline]
pub fn max_rewind_window_ms(shooter_rtt_ms: u32, interp_delay_ms: u32) -> u32 {
    (shooter_rtt_ms / 2)
        .saturating_add(interp_delay_ms)
        .min(MAX_LAG_COMP_REWIND_MS)
}

/// Maximum past age (ms) for a client-reported `WeaponFireEvent::client_time_ms` to be treated as
/// a plausible server-timeline view time rather than an unsynchronized clock. Ages in
/// `(MAX_LAG_COMP_REWIND_MS, MAX_PLAUSIBLE_CLIENT_TIME_PAST_MS]` clamp to
/// [`MAX_LAG_COMP_REWIND_MS`] (250 ms); older timestamps fall back to `rtt / 2 + interp`.
pub const MAX_PLAUSIBLE_CLIENT_TIME_PAST_MS: i32 = 2_000;

/// Maximum small forward clock skew (ms) before treating `WeaponFireEvent::client_time_ms` as
/// implausible. Skew in `[-MAX_PLAUSIBLE_CLIENT_TIME_FUTURE_MS, 0)` clamps to `now_ms` (never
/// rewinding into the future); timestamps further ahead fall back to `rtt / 2 + interp`.
pub const MAX_PLAUSIBLE_CLIENT_TIME_FUTURE_MS: i32 = 250;

/// Resolves the historical server timestamp (ms) to evaluate a shot against.
///
/// Uses `client_time_ms` (mapped by the client onto the server timeline through its clock offset)
/// clamped strictly to `[now_ms - MAX_LAG_COMP_REWIND_MS, now_ms]` — never exceeding the 250 ms
/// ceiling and never rewinding into the future. Falls back to the legacy `rtt / 2 + interp`
/// window when `client_time_ms == 0` or the reported timestamp is implausible.
#[inline]
pub fn resolve_rewind_time_ms(
    now_ms: u32,
    client_time_ms: u32,
    shooter_rtt_ms: u32,
    interp_delay_ms: u32,
) -> u32 {
    let fallback_rewind_ms = max_rewind_window_ms(shooter_rtt_ms, interp_delay_ms);
    let fallback = if shooter_rtt_ms < 10 && client_time_ms == 0 {
        now_ms.saturating_sub((shooter_rtt_ms / 2).min(fallback_rewind_ms))
    } else {
        now_ms.saturating_sub(fallback_rewind_ms)
    };
    if client_time_ms == 0 {
        return fallback;
    }
    let delta = now_ms.wrapping_sub(client_time_ms) as i32;
    if !(-MAX_PLAUSIBLE_CLIENT_TIME_FUTURE_MS..=MAX_PLAUSIBLE_CLIENT_TIME_PAST_MS).contains(&delta)
    {
        return fallback;
    }
    let rewind_ms = delta.clamp(0, MAX_LAG_COMP_REWIND_MS as i32) as u32;
    now_ms.saturating_sub(rewind_ms)
}

/// Single timestamped position sample in a player's lag-compensation ring buffer.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct HistorySample {
    pub time_ms: u32,
    pub pos: [f32; 3],
}

/// Per-player RTT-clamped lag-compensation history, fire-rate tracker, and authoritative health.
pub struct LagCompensator {
    history: HashMap<PlayerId, VecDeque<HistorySample>>,
    health: HashMap<PlayerId, f32>,
    dead: HashSet<PlayerId>,
    next_allowed_fire_ms: HashMap<PlayerId, u32>,
    /// Shots received per player in the current one-second window: `(window start, count)`.
    shot_window: HashMap<PlayerId, (u32, u16)>,
    interp_delay_ms: u32,
    /// Server time of the last hit the server applied to each player.
    last_damage_ms: HashMap<PlayerId, u32>,
    /// Server time of each player's last own-health report.
    last_vitals_ms: HashMap<PlayerId, u32>,
}

impl Default for LagCompensator {
    fn default() -> Self {
        Self::new()
    }
}

impl LagCompensator {
    pub fn new() -> Self {
        Self {
            history: HashMap::new(),
            health: HashMap::new(),
            dead: HashSet::new(),
            next_allowed_fire_ms: HashMap::new(),
            shot_window: HashMap::new(),
            interp_delay_ms: DEFAULT_INTERP_DELAY_MS,
            last_damage_ms: HashMap::new(),
            last_vitals_ms: HashMap::new(),
        }
    }

    pub fn interp_delay_ms(&self) -> u32 {
        self.interp_delay_ms
    }

    pub fn set_interp_delay_ms(&mut self, interp_delay_ms: u32) {
        self.interp_delay_ms = interp_delay_ms.min(MAX_LAG_COMP_REWIND_MS);
    }

    pub fn clear(&mut self) {
        self.history.clear();
        self.health.clear();
        self.dead.clear();
        self.next_allowed_fire_ms.clear();
        self.shot_window.clear();
        self.last_damage_ms.clear();
        self.last_vitals_ms.clear();
    }

    /// Removes all history, health, & fire-rate state when a player leaves.
    pub fn remove_player(&mut self, player_id: PlayerId) {
        self.history.remove(&player_id);
        self.health.remove(&player_id);
        self.dead.remove(&player_id);
        self.next_allowed_fire_ms.remove(&player_id);
        self.shot_window.remove(&player_id);
        self.last_damage_ms.remove(&player_id);
        self.last_vitals_ms.remove(&player_id);
    }

    /// Notes that the server applied a hit to `player_id` at `now_ms`.
    pub fn note_damage(&mut self, player_id: PlayerId, now_ms: u32) {
        self.last_damage_ms.insert(player_id, now_ms);
    }

    /// Applies a client's report of its own health (falls, crashes, NPC hits the server never
    /// saw). A lower value is taken at once (never below 1: a death arrives as `PlayerDied`); a
    /// higher one only at [`CLIENT_HEALTH_REGEN_PER_SEC`] since the previous report, and not within
    /// [`CLIENT_HEALTH_RAISE_HOLDOFF_MS`] of a server hit. Returns the new health when it changed.
    pub fn apply_client_health_report(
        &mut self,
        player_id: PlayerId,
        reported: f32,
        now_ms: u32,
    ) -> Option<f32> {
        let prev_report = self.last_vitals_ms.insert(player_id, now_ms);
        if !reported.is_finite() || self.is_dead(player_id) {
            return None;
        }
        let cur = self.health(player_id);
        let reported = reported.clamp(1.0, DEFAULT_MAX_HEALTH * 2.0);
        let next = if reported < cur {
            reported
        } else {
            let recently_hit = self
                .last_damage_ms
                .get(&player_id)
                .is_some_and(|&t| now_ms.wrapping_sub(t) < CLIENT_HEALTH_RAISE_HOLDOFF_MS);
            let prev = prev_report?;
            if recently_hit {
                return None;
            }
            let secs = now_ms.wrapping_sub(prev).min(10_000) as f32 / 1000.0;
            // Slow regen, and never past full health.
            reported
                .min(cur + CLIENT_HEALTH_REGEN_PER_SEC * secs)
                .min(DEFAULT_MAX_HEALTH.max(cur))
        };
        if (next - cur).abs() < 0.01 {
            return None;
        }
        self.health.insert(player_id, next);
        Some(next)
    }

    /// Enforces server-authoritative fire cooldown based on the PREVIOUSLY fired weapon's
    /// `min_fire_interval_ms` so switching from a slow weapon (e.g. sniper) to a fast weapon
    /// (e.g. SMG) cannot bypass the sniper's cooldown.
    ///
    /// Each allowed shot books the next one a cadence after the later of now and its own slot,
    /// so a shot up to [`FIRE_RATE_JITTER_MS`] early still counts, yet no run of shots beats the
    /// cadence. A shot sooner than that is only dropped: a player clicking faster than the
    /// weapon fires is not cheating. Only [`SHOT_FLOOD_PER_SEC`] is.
    pub fn check_fire_rate(
        &mut self,
        shooter_id: PlayerId,
        weapon_hash: u32,
        now_ms: u32,
    ) -> FireRateVerdict {
        let window = self.shot_window.entry(shooter_id).or_insert((now_ms, 0));
        if now_ms.wrapping_sub(window.0) >= 1_000 {
            *window = (now_ms, 0);
        }
        window.1 = window.1.saturating_add(1);
        if window.1 > SHOT_FLOOD_PER_SEC {
            return FireRateVerdict::Flood;
        }
        let booked = self
            .next_allowed_fire_ms
            .get(&shooter_id)
            .copied()
            .filter(|&t| (1..60_000).contains(&(t.wrapping_sub(now_ms) as i32)));
        if booked.is_some_and(|t| t.wrapping_sub(now_ms) > FIRE_RATE_JITTER_MS) {
            return FireRateVerdict::TooSoon;
        }
        let min_interval = weapon_profile(weapon_hash).min_fire_interval_ms;
        self.next_allowed_fire_ms.insert(
            shooter_id,
            booked.unwrap_or(now_ms).wrapping_add(min_interval),
        );
        FireRateVerdict::Allowed
    }

    /// Returns a player's current authoritative health (defaults to [`DEFAULT_MAX_HEALTH`]).
    pub fn health(&self, player_id: PlayerId) -> f32 {
        self.health
            .get(&player_id)
            .copied()
            .unwrap_or(DEFAULT_MAX_HEALTH)
    }

    pub fn is_dead(&self, player_id: PlayerId) -> bool {
        self.dead.contains(&player_id)
    }

    /// Restores a player's authoritative health and clears their dead state (e.g. on respawn).
    pub fn reset_player_health(&mut self, player_id: PlayerId, health: f32) {
        let clamped = if health.is_finite() {
            health.clamp(1.0, DEFAULT_MAX_HEALTH * 2.0)
        } else {
            DEFAULT_MAX_HEALTH
        };
        self.health.insert(player_id, clamped);
        self.dead.remove(&player_id);
    }

    /// Sets a player's authoritative health (`0.0..=200.0`), updating dead status accordingly.
    pub fn set_player_health(&mut self, player_id: PlayerId, health: f32) -> f32 {
        let clamped = if health.is_finite() {
            health.clamp(0.0, DEFAULT_MAX_HEALTH * 2.0)
        } else {
            DEFAULT_MAX_HEALTH
        };
        self.health.insert(player_id, clamped);
        if clamped <= 0.0 {
            self.dead.insert(player_id);
        } else {
            self.dead.remove(&player_id);
        }
        clamped
    }

    /// Records a timestamped world position into the player's 500 ms ring buffer.
    pub fn record_sample(&mut self, player_id: PlayerId, time_ms: u32, pos: [f32; 3]) {
        if !player_id.is_valid() || pos.iter().any(|v| !v.is_finite()) {
            return;
        }
        self.health.entry(player_id).or_insert(DEFAULT_MAX_HEALTH);
        let ring = self.history.entry(player_id).or_default();
        // `time_ms` is the server clock truncated to u32 and wraps every 49.7 days. The ring is
        // ordered by plain `<`, so pre-wrap samples would pin `sample_at` to a stale position and
        // block trimming until they age out by count: restart the ring instead.
        if ring
            .back()
            .is_some_and(|l| time_ms < l.time_ms && l.time_ms - time_ms > u32::MAX / 2)
        {
            ring.clear();
        }
        if let Some(last) = ring.back_mut()
            && last.time_ms == time_ms
        {
            last.pos = pos;
            return;
        }
        ring.push_back(HistorySample { time_ms, pos });
        while ring.len() > MAX_HISTORY_SAMPLES {
            ring.pop_front();
        }
        let cutoff = time_ms.saturating_sub(LAG_COMP_HISTORY_MS);
        while ring.len() > 2 && ring.front().is_some_and(|s| s.time_ms < cutoff) {
            ring.pop_front();
        }
    }

    /// Rewinds `player_id`'s position to `target_time_ms` via linear interpolation across the
    /// 500 ms history ring buffer.
    pub fn sample_at(&self, player_id: PlayerId, target_time_ms: u32) -> Option<[f32; 3]> {
        let ring = self.history.get(&player_id)?;
        let first = ring.front()?;
        let last = ring.back()?;
        if target_time_ms <= first.time_ms {
            return Some(first.pos);
        }
        if target_time_ms >= last.time_ms {
            return Some(last.pos);
        }
        for idx in 0..ring.len().saturating_sub(1) {
            let a = ring[idx];
            let b = ring[idx + 1];
            if target_time_ms >= a.time_ms && target_time_ms <= b.time_ms {
                let span = b.time_ms.saturating_sub(a.time_ms);
                if span == 0 {
                    return Some(b.pos);
                }
                let t = (target_time_ms.saturating_sub(a.time_ms) as f32) / (span as f32);
                return Some([
                    a.pos[0] + (b.pos[0] - a.pos[0]) * t,
                    a.pos[1] + (b.pos[1] - a.pos[1]) * t,
                    a.pos[2] + (b.pos[2] - a.pos[2]) * t,
                ]);
            }
        }
        Some(last.pos)
    }
}

/// Result of a validated weapon shot hit prior to committing damage to victim health.
#[derive(Clone, Debug)]
pub struct ValidatedShotHit {
    pub shot_seq: u32,
    pub shooter_id: PlayerId,
    pub victim_id: PlayerId,
    pub weapon_hash: u32,
    pub damage: f32,
    pub hit_bone: u32,
    pub hit_pos: [f32; 3],
}

impl LagCompensator {
    /// Validates a [`WeaponFireEvent`] against the rewound 500 ms history buffer WITHOUT mutating
    /// victim health yet, allowing cancellable server hooks (`OnWeaponDamage`) to block damage.
    pub fn preview_shot(
        &self,
        event: &WeaponFireEvent,
        shooter_pos: Option<[f32; 3]>,
        shooter_rtt_ms: u32,
        now_ms: u32,
    ) -> Result<ValidatedShotHit, DamageAck> {
        let victim_id = event.claimed_target.unwrap_or(PlayerId::NONE);
        let reject = |remaining_health: f32| DamageAck {
            shot_seq: event.shot_seq,
            shooter_id: event.shooter_id,
            victim_id,
            weapon_hash: event.weapon_hash,
            accepted: false,
            damage: 0.0,
            remaining_health,
            lethal: false,
            hit_pos: event.claimed_hit_pos,
        };

        if !victim_id.is_valid() || victim_id == event.shooter_id {
            return Err(reject(0.0));
        }
        if event.origin.iter().any(|v| !v.is_finite())
            || event.dir.iter().any(|v| !v.is_finite())
            || event.claimed_hit_pos.iter().any(|v| !v.is_finite())
        {
            return Err(reject(self.health(victim_id)));
        }
        if self.is_dead(event.shooter_id) {
            return Err(reject(self.health(victim_id)));
        }
        // Fail closed when shooter has no authoritative recorded position!
        let Some(spos) = shooter_pos else {
            return Err(reject(self.health(victim_id)));
        };
        if dist_3d(event.origin, spos) > MAX_SHOT_ORIGIN_OFFSET_M {
            return Err(reject(self.health(victim_id)));
        }
        if self.is_dead(victim_id) {
            return Err(reject(0.0));
        }

        let dir_len = (event.dir[0].powi(2) + event.dir[1].powi(2) + event.dir[2].powi(2)).sqrt();
        if !dir_len.is_finite() || dir_len < 1e-4 {
            return Err(reject(self.health(victim_id)));
        }
        let dir = [
            event.dir[0] / dir_len,
            event.dir[1] / dir_len,
            event.dir[2] / dir_len,
        ];

        // Rewind to the shooter's rendered view time (`WeaponFireEvent::client_time_ms` on the
        // server timeline), strictly clamped to `<= 250 ms` and never into the future, falling
        // back to `rtt / 2 + interp` when `client_time_ms == 0` or implausible.
        let rewind_ms = resolve_rewind_time_ms(
            now_ms,
            event.client_time_ms,
            shooter_rtt_ms,
            self.interp_delay_ms,
        );

        let Some(victim_pos) = self.sample_at(victim_id, rewind_ms) else {
            return Err(reject(self.health(victim_id)));
        };

        let profile = weapon_profile(event.weapon_hash);
        // host engine `CEntity::pos.z` is pelvis/center-of-mass -> capsule spans `[pos.z - 0.90, pos.z + 0.90]`.
        let capsule_bot = [
            victim_pos[0],
            victim_pos[1],
            victim_pos[2] - PED_CAPSULE_HALF_HEIGHT_M,
        ];
        let capsule_top = [
            victim_pos[0],
            victim_pos[1],
            victim_pos[2] + PED_CAPSULE_HALF_HEIGHT_M,
        ];
        let Some((closest_ray_pt, dist_to_capsule)) = ray_to_segment_distance(
            event.origin,
            dir,
            profile.max_range_m,
            capsule_bot,
            capsule_top,
        ) else {
            return Err(reject(self.health(victim_id)));
        };

        if dist_to_capsule > PED_CAPSULE_RADIUS_M
            || closest_ray_pt[2] < victim_pos[2] - PED_CAPSULE_VERTICAL_TOLERANCE_M
            || closest_ray_pt[2] > victim_pos[2] + PED_CAPSULE_VERTICAL_TOLERANCE_M
        {
            return Err(reject(self.health(victim_id)));
        }

        // If client provided a non-zero claimed hit point, verify it is near the rewound capsule.
        let claimed_nonzero = event.claimed_hit_pos.iter().any(|v| v.abs() > 1e-3);
        if claimed_nonzero
            && dist_3d(event.claimed_hit_pos, closest_ray_pt) > CLAIMED_HIT_TOLERANCE_M
        {
            return Err(reject(self.health(victim_id)));
        }

        // Server-side headshot sanity verification against shooter-to-victim head sphere/cone.
        let headshot_verified = if event.headshot {
            let head_center = [
                victim_pos[0],
                victim_pos[1],
                victim_pos[2] + PED_HEAD_CENTER_Z,
            ];
            let to_head = [
                head_center[0] - event.origin[0],
                head_center[1] - event.origin[1],
                head_center[2] - event.origin[2],
            ];
            let t_head = dot(to_head, dir).clamp(0.0, profile.max_range_m);
            let head_ray_pt = [
                event.origin[0] + dir[0] * t_head,
                event.origin[1] + dir[1] * t_head,
                event.origin[2] + dir[2] * t_head,
            ];
            let head_dist = dist_3d(head_ray_pt, head_center);
            head_dist <= PED_HEAD_RADIUS_M && closest_ray_pt[2] >= victim_pos[2] + PED_HEAD_MIN_Z
        } else {
            false
        };

        let (damage, hit_bone) = if headshot_verified {
            (profile.headshot_damage, 1u32)
        } else {
            (profile.body_damage, 0u32)
        };
        Ok(ValidatedShotHit {
            shot_seq: event.shot_seq,
            shooter_id: event.shooter_id,
            victim_id,
            weapon_hash: event.weapon_hash,
            damage,
            hit_bone,
            hit_pos: closest_ray_pt,
        })
    }

    /// Commits a previously validated shot hit to victim health and produces [`DamageAck`].
    pub fn apply_validated_hit(&mut self, hit: ValidatedShotHit) -> DamageAck {
        let hp_entry = self
            .health
            .entry(hit.victim_id)
            .or_insert(DEFAULT_MAX_HEALTH);
        *hp_entry = (*hp_entry - hit.damage).max(0.0);
        let remaining_health = *hp_entry;
        let lethal = remaining_health <= 0.0;
        if lethal {
            self.dead.insert(hit.victim_id);
        }

        DamageAck {
            shot_seq: hit.shot_seq,
            shooter_id: hit.shooter_id,
            victim_id: hit.victim_id,
            weapon_hash: hit.weapon_hash,
            accepted: true,
            damage: hit.damage,
            remaining_health,
            lethal,
            hit_pos: hit.hit_pos,
        }
    }
}

impl LagCompensator {
    /// Validates a [`WeaponFireEvent`] against the rewound 500 ms history buffer (and shooter's
    /// server-known position when available) and produces a server-authoritative [`DamageAck`].
    pub fn validate_shot(
        &mut self,
        event: &WeaponFireEvent,
        shooter_pos: Option<[f32; 3]>,
        shooter_rtt_ms: u32,
        now_ms: u32,
    ) -> DamageAck {
        match self.preview_shot(event, shooter_pos, shooter_rtt_ms, now_ms) {
            Ok(hit) => self.apply_validated_hit(hit),
            Err(reject_ack) => reject_ack,
        }
    }
}

/// Computes the closest point on ray `origin + t * dir` (`0 <= t <= max_range`) to line segment
/// `[seg_a, seg_b]` and returns `(closest_ray_point, distance)`.
fn ray_to_segment_distance(
    origin: [f32; 3],
    dir: [f32; 3],
    max_range: f32,
    seg_a: [f32; 3],
    seg_b: [f32; 3],
) -> Option<([f32; 3], f32)> {
    // Evaluate distance along the vertical ped capsule (3 representative heights + continuous min).
    let seg_dir = [
        seg_b[0] - seg_a[0],
        seg_b[1] - seg_a[1],
        seg_b[2] - seg_a[2],
    ];
    let seg_len_sq = dot(seg_dir, seg_dir);
    let w0 = [
        origin[0] - seg_a[0],
        origin[1] - seg_a[1],
        origin[2] - seg_a[2],
    ];
    let a = dot(dir, dir); // ~1.0
    let b = dot(dir, seg_dir);
    let c = seg_len_sq;
    let d = dot(dir, w0);
    let e = dot(seg_dir, w0);
    let denom = a * c - b * b;

    let mut t_seg = if denom.abs() < 1e-6 {
        (e / c.max(1e-6)).clamp(0.0, 1.0)
    } else {
        (a * e - b * d) / denom
    };

    t_seg = t_seg.clamp(0.0, 1.0);
    let seg_pt = [
        seg_a[0] + seg_dir[0] * t_seg,
        seg_a[1] + seg_dir[1] * t_seg,
        seg_a[2] + seg_dir[2] * t_seg,
    ];
    let to_seg = [
        seg_pt[0] - origin[0],
        seg_pt[1] - origin[1],
        seg_pt[2] - origin[2],
    ];
    let t_ray = dot(to_seg, dir).clamp(0.0, max_range);
    let ray_pt = [
        origin[0] + dir[0] * t_ray,
        origin[1] + dir[1] * t_ray,
        origin[2] + dir[2] * t_ray,
    ];

    // Re-project ray_pt onto segment once more to guarantee exact clamped minimum.
    let rel = [
        ray_pt[0] - seg_a[0],
        ray_pt[1] - seg_a[1],
        ray_pt[2] - seg_a[2],
    ];
    let t_seg2 = (dot(rel, seg_dir) / seg_len_sq.max(1e-6)).clamp(0.0, 1.0);
    let seg_pt2 = [
        seg_a[0] + seg_dir[0] * t_seg2,
        seg_a[1] + seg_dir[1] * t_seg2,
        seg_a[2] + seg_dir[2] * t_seg2,
    ];

    let dist = dist_3d(ray_pt, seg_pt2);
    if dist.is_finite() {
        Some((ray_pt, dist))
    } else {
        None
    }
}

#[inline]
fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn dist_3d(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_games_own_weapon_items_get_the_profile_of_their_kind() {
        use super::weapon_profile;
        assert_eq!(weapon_profile(0x29eb_8ae0), weapon_profile(0x1b06_d571));
        assert_eq!(weapon_profile(0x6370_1876), weapon_profile(0x1b06_d571));
        assert_eq!(weapon_profile(0x01b4_2dd9), weapon_profile(0x83bf_0278));
        assert_eq!(weapon_profile(0x218c_bd7d), weapon_profile(0x1d07_3a89));
        assert_eq!(weapon_profile(0x0567_1924), weapon_profile(0));
        assert_eq!(
            weapon_profile(0x0208_ac5f).max_range_m,
            3.0,
            "melee stays close"
        );
    }

    use super::*;

    #[test]
    fn client_health_reports_lower_at_once_and_raise_only_slowly() {
        let mut lc = LagCompensator::new();
        let p = PlayerId(5);
        // A fall: taken at once.
        assert_eq!(lc.apply_client_health_report(p, 62.0, 1_000), Some(62.0));
        assert_eq!(lc.health(p), 62.0);
        // A claim of full health one second later only regenerates 2 points.
        assert_eq!(lc.apply_client_health_report(p, 100.0, 2_000), Some(64.0));
        // A report read before a server hit was applied does not undo the hit.
        lc.note_damage(p, 2_500);
        lc.set_player_health(p, 39.0);
        assert_eq!(lc.apply_client_health_report(p, 64.0, 3_000), None);
        assert_eq!(lc.health(p), 39.0);
        // Two seconds after the hit regeneration resumes.
        assert_eq!(lc.apply_client_health_report(p, 64.0, 5_000), Some(43.0));
        // Never below 1 from a report (a death arrives as PlayerDied) and never for the dead.
        assert_eq!(lc.apply_client_health_report(p, 0.0, 5_100), Some(1.0));
        lc.set_player_health(p, 0.0);
        assert_eq!(lc.apply_client_health_report(p, 50.0, 9_000), None);
        // Garbage is ignored.
        let q = PlayerId(6);
        assert_eq!(lc.apply_client_health_report(q, f32::NAN, 1_000), None);
        assert_eq!(lc.health(q), DEFAULT_MAX_HEALTH);
    }

    #[test]
    fn rewinds_and_validates_hit_and_miss() {
        let mut lc = LagCompensator::new();
        // Victim walks along +X from x=0 at t=1000ms to x=20 at t=1200ms.
        lc.record_sample(PlayerId(2), 1000, [0.0, 10.0, 0.0]);
        lc.record_sample(PlayerId(2), 1100, [10.0, 10.0, 0.0]);
        lc.record_sample(PlayerId(2), 1200, [20.0, 10.0, 0.0]);

        // Shooter fires at victim's rewound t=1050ms position (x=5, y=10, z=+0.65 head relative to pelvis).
        let hit_ev = WeaponFireEvent {
            shooter_id: PlayerId(1),
            shot_seq: 1,
            client_time_ms: 1050,
            weapon_hash: 0x1b06_d571,
            origin: [5.0, 0.0, 0.65],
            dir: [0.0, 1.0, 0.0],
            claimed_target: Some(PlayerId(2)),
            claimed_hit_pos: [5.0, 10.0, 0.65],
            headshot: true,
        };
        let ack = lc.validate_shot(&hit_ev, Some([5.0, 0.0, 0.0]), 100, 1200);
        assert!(ack.accepted);
        assert_eq!(ack.damage, HEADSHOT_DAMAGE);
        assert_eq!(ack.remaining_health, 50.0);
        assert!(!ack.lethal);

        // Magic-bullet spoofed origin (> 8 m from shooter pos) is rejected!
        let spoof_ack = lc.validate_shot(&hit_ev, Some([50.0, 0.0, 0.0]), 100, 1200);
        assert!(!spoof_ack.accepted);
        assert_eq!(spoof_ack.remaining_health, 50.0);

        // Missing shot aimed far away is rejected.
        let miss_ev = WeaponFireEvent {
            shot_seq: 2,
            origin: [50.0, 0.0, 0.65],
            claimed_hit_pos: [50.0, 10.0, 0.65],
            ..hit_ev.clone()
        };
        let miss_ack = lc.validate_shot(&miss_ev, Some([50.0, 0.0, 0.0]), 100, 1200);
        assert!(!miss_ack.accepted);
        assert_eq!(miss_ack.remaining_health, 50.0);

        // Second headshot is lethal.
        let kill_ev = WeaponFireEvent {
            shot_seq: 3,
            ..hit_ev
        };
        let kill_ack = lc.validate_shot(&kill_ev, Some([5.0, 0.0, 0.0]), 100, 1200);
        assert!(kill_ack.accepted);
        assert!(kill_ack.lethal);
        assert_eq!(kill_ack.remaining_health, 0.0);
        assert!(lc.is_dead(PlayerId(2)));
    }

    #[test]
    fn rtt_clamped_rewind_cap_250ms_fire_rate_and_headshot_sanity() {
        assert_eq!(max_rewind_window_ms(40, 100), 120);
        assert_eq!(max_rewind_window_ms(100, 100), 150);
        assert_eq!(max_rewind_window_ms(800, 100), MAX_LAG_COMP_REWIND_MS);
        assert_eq!(MAX_LAG_COMP_REWIND_MS, 250);

        let mut lc = LagCompensator::new();
        // Victim moves along +X from x=0 (t=600ms) to x=40 (t=1000ms) at 100 m/s.
        lc.record_sample(PlayerId(2), 600, [0.0, 10.0, 0.0]);
        lc.record_sample(PlayerId(2), 750, [15.0, 10.0, 0.0]);
        lc.record_sample(PlayerId(2), 1000, [40.0, 10.0, 0.0]);

        // Even with huge 800 ms RTT, rewind clamps strictly to 250 ms (t=750, x=15) —
        // aiming at the 400 ms old position (t=600, x=0) MUST MISS!
        let ancient_shot = WeaponFireEvent {
            shooter_id: PlayerId(1),
            shot_seq: 1,
            client_time_ms: 600,
            weapon_hash: 0x1b06_d571,
            origin: [0.0, 0.0, 0.65],
            dir: [0.0, 1.0, 0.0],
            claimed_target: Some(PlayerId(2)),
            claimed_hit_pos: [0.0, 10.0, 0.65],
            headshot: true,
        };
        let ancient_ack = lc.validate_shot(&ancient_shot, Some([0.0, 0.0, 0.0]), 800, 1000);
        assert!(
            !ancient_ack.accepted,
            "400 ms rewind MUST be clamped to <= 250 ms ceiling"
        );

        // Pelvis-centered capsule: ray at `pos.z + 1.2` (above head) MUST MISS!
        let over_head = WeaponFireEvent {
            shooter_id: PlayerId(1),
            shot_seq: 9,
            client_time_ms: 0,
            weapon_hash: 0x1b06_d571,
            origin: [15.0, 0.0, 1.2],
            dir: [0.0, 1.0, 0.0],
            claimed_target: Some(PlayerId(2)),
            claimed_hit_pos: [15.0, 10.0, 1.2],
            headshot: true,
        };
        assert!(
            !lc.validate_shot(&over_head, Some([15.0, 0.0, 0.0]), 800, 1000)
                .accepted,
            "ray at pos.z + 1.2 above pelvis-centered capsule must miss"
        );

        // Aiming at victim's legs (pos.z - 0.5) hits body AND downgrades spoofed `headshot: true`!
        let leg_spoof = WeaponFireEvent {
            shooter_id: PlayerId(1),
            shot_seq: 2,
            client_time_ms: 750,
            weapon_hash: 0x1b06_d571,
            origin: [15.0, 0.0, -0.5],
            dir: [0.0, 1.0, 0.0],
            claimed_target: Some(PlayerId(2)),
            claimed_hit_pos: [15.0, 10.0, -0.5],
            headshot: true,
        };
        let leg_ack = lc.validate_shot(&leg_spoof, Some([15.0, 0.0, 0.0]), 800, 1000);
        assert!(
            leg_ack.accepted,
            "ray at pos.z - 0.5 must hit pelvis-centered capsule"
        );
        assert_eq!(
            leg_ack.damage,
            weapon_profile(0x1b06_d571).body_damage,
            "leg shot with spoofed headshot=true must deal body damage only"
        );
        assert_eq!(leg_ack.remaining_health, 75.0);

        // True head-elevation shot (pos.z + 0.65) is verified as a headshot!
        let true_headshot = WeaponFireEvent {
            shooter_id: PlayerId(1),
            shot_seq: 3,
            client_time_ms: 750,
            weapon_hash: 0x1b06_d571,
            origin: [15.0, 0.0, 0.65],
            dir: [0.0, 1.0, 0.0],
            claimed_target: Some(PlayerId(2)),
            claimed_hit_pos: [15.0, 10.0, 0.65],
            headshot: true,
        };
        let hs_ack = lc.validate_shot(&true_headshot, Some([15.0, 0.0, 0.0]), 800, 1000);
        assert!(hs_ack.accepted);
        assert_eq!(hs_ack.damage, weapon_profile(0x1b06_d571).headshot_damage);
        assert_eq!(hs_ack.remaining_health, 25.0);

        // Minimum fire-interval enforcement blocks rapid-fire and allows after weapon cadence!
        let allowed = FireRateVerdict::Allowed;
        assert_eq!(lc.check_fire_rate(PlayerId(1), 0x1b06_d571, 1000), allowed);
        assert_eq!(
            lc.check_fire_rate(PlayerId(1), 0x1b06_d571, 1050),
            FireRateVerdict::TooSoon,
            "50 ms < 150 ms pistol cadence must be rejected"
        );
        assert_eq!(
            lc.check_fire_rate(PlayerId(1), 0x1b06_d571, 1150),
            allowed,
            "150 ms elapsed must be allowed"
        );
    }

    #[test]
    fn unarmed_weapon_hash_zero_rejected_beyond_melee_range() {
        let mut lc = LagCompensator::new();
        lc.record_sample(PlayerId(2), 1000, [0.0, 10.0, 0.0]);
        let punch_far = WeaponFireEvent {
            shooter_id: PlayerId(1),
            shot_seq: 1,
            client_time_ms: 0,
            weapon_hash: 0,
            origin: [0.0, 0.0, 0.0],
            dir: [0.0, 1.0, 0.0],
            claimed_target: Some(PlayerId(2)),
            claimed_hit_pos: [0.0, 10.0, 0.0],
            headshot: false,
        };
        let ack = lc.validate_shot(&punch_far, Some([0.0, 0.0, 0.0]), 0, 1000);
        assert!(
            !ack.accepted,
            "unarmed weapon_hash=0 at 10 m must be rejected"
        );
        // Missing shooter_pos must fail closed even within range.
        let close = WeaponFireEvent {
            origin: [0.0, 8.0, 0.0],
            ..punch_far
        };
        assert!(!lc.validate_shot(&close, None, 0, 1000).accepted);
        assert!(
            lc.validate_shot(&close, Some([0.0, 8.0, 0.0]), 0, 1000)
                .accepted
        );
    }

    #[test]
    fn sniper_to_smg_switch_respects_previous_shot_cooldown() {
        let mut lc = LagCompensator::new();
        let sniper_hash = 0x05fc_3c11; // 700 ms cooldown
        let smg_hash = 0x1353_2244; // 75 ms cooldown
        let allowed = FireRateVerdict::Allowed;
        assert_eq!(lc.check_fire_rate(PlayerId(1), sniper_hash, 1000), allowed);
        // Switching to SMG 100 ms after sniper shot MUST still be blocked by sniper's 700 ms cooldown!
        assert_eq!(
            lc.check_fire_rate(PlayerId(1), smg_hash, 1100),
            FireRateVerdict::TooSoon,
            "SMG follow-up 100 ms after sniper must be rejected"
        );
        // Allowed once 700 ms have elapsed!
        assert_eq!(lc.check_fire_rate(PlayerId(1), smg_hash, 1700), allowed);
    }

    #[test]
    fn fast_clicking_and_full_auto_are_never_a_flood() {
        // Fists clicked every 85 ms (the client's own cap) for 10 s: about one punch in five
        // counts, the rest are dropped, and none of it is a flood (12:48Z kick).
        let mut lc = LagCompensator::new();
        let p = PlayerId(1);
        let mut counted = 0;
        for i in 0..118u32 {
            match lc.check_fire_rate(p, 0, 1_000 + i * 85) {
                FireRateVerdict::Allowed => counted += 1,
                FireRateVerdict::TooSoon => {}
                FireRateVerdict::Flood => panic!("clicking at shot {i} called a flood"),
            }
        }
        assert!((24..=27).contains(&counted), "{counted} punches in 10 s");

        // A rifle at its 75 ms cadence with packets arriving 35 ms early and late in turn:
        // every round counts.
        let rifle = 0x83bf_0278;
        let q = PlayerId(2);
        let mut t = 50_000u32;
        for i in 0..40u32 {
            assert_eq!(
                lc.check_fire_rate(q, rifle, t),
                FireRateVerdict::Allowed,
                "round {i} at {t}"
            );
            t += if i % 2 == 0 { 40 } else { 110 };
        }
    }

    #[test]
    fn record_sample_restarts_history_when_the_u32_ms_clock_wraps() {
        let mut lc = LagCompensator::new();
        lc.record_sample(PlayerId(2), u32::MAX - 50, [100.0, 0.0, 0.0]);
        lc.record_sample(PlayerId(2), u32::MAX - 10, [101.0, 0.0, 0.0]);
        lc.record_sample(PlayerId(2), 30, [5.0, 0.0, 0.0]);
        // Without the restart the rewind lands on a pre-wrap sample, 100 m away.
        assert_eq!(lc.sample_at(PlayerId(2), 30), Some([5.0, 0.0, 0.0]));
        assert_eq!(lc.sample_at(PlayerId(2), 0), Some([5.0, 0.0, 0.0]));
    }

    #[test]
    fn only_a_shot_flood_is_flagged() {
        let mut lc = LagCompensator::new();
        let p = PlayerId(3);
        let verdicts: Vec<_> = (0..40u32)
            .map(|i| lc.check_fire_rate(p, 0x83bf_0278, 1_000 + i * 20))
            .collect();
        assert!(!verdicts[..30].contains(&FireRateVerdict::Flood));
        assert!(verdicts[30..].iter().all(|&v| v == FireRateVerdict::Flood));
        // The next second starts clean.
        assert_eq!(
            lc.check_fire_rate(p, 0x83bf_0278, 3_000),
            FireRateVerdict::Allowed
        );
    }

    #[test]
    fn t007_server_rewind_matches_shooter_view_on_rough_wan_and_enforces_bounds() {
        use americasm_proto::net_timeline::RenderClock;

        // T-005 rough-WAN profile: 120 ms nominal RTT (60 ms one-way), 35 ms symmetric jitter
        // (matching `NetImpairmentConfig(120, 35, 3.0)`), ~190-194 ms adaptive RenderClock delay.
        let mut lc = LagCompensator::new();
        let victim = PlayerId(2);
        let shooter = PlayerId(1);
        let speed_mps = 20.0_f32; // driving car at 20 m/s along +X
        for t in (0..=4000u32).step_by(20) {
            let x = speed_mps * (t as f32 / 1000.0);
            lc.record_sample(victim, t, [x, 15.0, 0.0]);
        }

        // Drive a real RenderClock with rough-WAN arrival jitter (25..95 ms one-way downlink)
        // and an arbitrary non-zero client/server clock offset (+50_000 ms).
        let clock_offset: u64 = 50_000;
        let mut rc = RenderClock::new(40.0);
        let jitter_pattern: [u64; 8] = [25, 95, 40, 88, 30, 92, 55, 60];
        for (i, s_ms) in (40..=3600u64).step_by(40).enumerate() {
            let d_down = jitter_pattern[i % jitter_pattern.len()];
            let local_arr = clock_offset + s_ms + d_down;
            rc.observe_polled(local_arr, s_ms, 0);
            let _ = rc.render_ms(local_arr);
        }

        // Verify RenderClock adapted up into the T-005 rough-WAN delay regime (~180-200 ms).
        assert!(
            rc.delay_ms() >= 175.0,
            "expected rough-WAN render delay >= 175 ms, got {:.1} ms",
            rc.delay_ms()
        );

        // Shooter fires at true server time 3600 ms; packet arrives after 50 ms uplink (now=3650),
        // with observed RTT = 101 ms (T-005 netfeel_live rough WAN).
        let s_fire = 3600u64;
        let d_up = 50u32;
        let now_ms = s_fire as u32 + d_up;
        let rtt_ms = 101u32;
        let render_ms = rc.render_ms(clock_offset + s_fire).expect("render_ms");
        let rendered_victim_x = speed_mps * (render_ms as f32 / 1000.0);

        let shot = WeaponFireEvent {
            shooter_id: shooter,
            shot_seq: 1,
            client_time_ms: render_ms as u32,
            weapon_hash: 0x1b06_d571,
            origin: [rendered_victim_x, 0.0, 0.0],
            dir: [0.0, 1.0, 0.0],
            claimed_target: Some(victim),
            claimed_hit_pos: [rendered_victim_x, 15.0, 0.0],
            headshot: false,
        };
        let hit = lc
            .preview_shot(&shot, Some([rendered_victim_x, 0.0, 0.0]), rtt_ms, now_ms)
            .expect(
                "shot aimed directly at shooter's rendered 20 m/s target on rough WAN must hit",
            );
        let rewound_time_ms = (hit.hit_pos[0] / speed_mps * 1000.0).round() as i64;
        let view_err_ms = (rewound_time_ms - render_ms as i64).abs();
        assert!(
            view_err_ms <= 30,
            "server rewind must match shooter's view within 30 ms on rough WAN (got err={view_err_ms} ms, rewound={rewound_time_ms}, render={render_ms})"
        );

        // Future client_time_ms must NEVER rewind into the future (clamped to now_ms).
        let now_x = speed_mps * (now_ms as f32 / 1000.0);
        let future_shot = WeaponFireEvent {
            shooter_id: shooter,
            shot_seq: 2,
            client_time_ms: now_ms + 80,
            weapon_hash: 0x1b06_d571,
            origin: [now_x, 0.0, 0.0],
            dir: [0.0, 1.0, 0.0],
            claimed_target: Some(victim),
            claimed_hit_pos: [now_x, 15.0, 0.0],
            headshot: false,
        };
        let future_hit = lc
            .preview_shot(&future_shot, Some([now_x, 0.0, 0.0]), rtt_ms, now_ms)
            .expect("small future skew clamps to now_ms (never future)");
        assert!(
            (future_hit.hit_pos[0] - now_x).abs() < 0.1,
            "future timestamp must clamp to now_ms (x={now_x}), got x={}",
            future_hit.hit_pos[0]
        );

        // Implausible client_time_ms (wildly stale) must fall back to rtt/2 + interp (150 ms).
        let fallback_ms = now_ms - max_rewind_window_ms(rtt_ms, lc.interp_delay_ms());
        let fallback_x = speed_mps * (fallback_ms as f32 / 1000.0);
        let implausible_shot = WeaponFireEvent {
            shooter_id: shooter,
            shot_seq: 3,
            client_time_ms: 1, // > 3.6 s stale -> implausible
            weapon_hash: 0x1b06_d571,
            origin: [fallback_x, 0.0, 0.0],
            dir: [0.0, 1.0, 0.0],
            claimed_target: Some(victim),
            claimed_hit_pos: [fallback_x, 15.0, 0.0],
            headshot: false,
        };
        assert!(
            lc.preview_shot(
                &implausible_shot,
                Some([fallback_x, 0.0, 0.0]),
                rtt_ms,
                now_ms
            )
            .is_ok(),
            "implausible client_time_ms must fall back to rtt/2 + interp"
        );

        // client_time_ms == 0 must keep rtt/2 + interp fallback.
        let zero_ts_shot = WeaponFireEvent {
            client_time_ms: 0,
            ..implausible_shot
        };
        assert!(
            lc.preview_shot(&zero_ts_shot, Some([fallback_x, 0.0, 0.0]), rtt_ms, now_ms)
                .is_ok(),
            "client_time_ms == 0 must keep rtt/2 + interp fallback"
        );
    }
}
