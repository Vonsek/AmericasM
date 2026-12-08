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
    interp_delay_ms: u32,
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
            interp_delay_ms: DEFAULT_INTERP_DELAY_MS,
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
    }

    /// Removes all history, health, & fire-rate state when a player leaves.
    pub fn remove_player(&mut self, player_id: PlayerId) {
        self.history.remove(&player_id);
        self.health.remove(&player_id);
        self.dead.remove(&player_id);
        self.next_allowed_fire_ms.remove(&player_id);
    }

    /// Enforces server-authoritative fire cooldown based on the PREVIOUSLY fired weapon's
    /// `min_fire_interval_ms` so switching from a slow weapon (e.g. sniper) to a fast weapon
    /// (e.g. SMG) cannot bypass the sniper's cooldown.
    pub fn check_fire_rate(&mut self, shooter_id: PlayerId, weapon_hash: u32, now_ms: u32) -> bool {
        if let Some(&next_ok) = self.next_allowed_fire_ms.get(&shooter_id) {
            let remaining = next_ok.wrapping_sub(now_ms) as i32;
            if remaining > 0 && remaining < 60_000 {
                return false;
            }
        }
        let min_interval = weapon_profile(weapon_hash).min_fire_interval_ms;
        self.next_allowed_fire_ms
            .insert(shooter_id, now_ms.wrapping_add(min_interval));
        true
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

        // Derive historical rewind strictly server-side from measured RTT + interp delay,
        // clamped to `<= 250 ms` (never trusting unsynchronized client clocks!).
        // On ultra-low-RTT loopback (`< 10 ms`) without client interpolation timestamp, use `rtt / 2`.
        let max_rewind_ms = max_rewind_window_ms(shooter_rtt_ms, self.interp_delay_ms);
        let rewind_ms = if shooter_rtt_ms < 10 && event.client_time_ms == 0 {
            now_ms.saturating_sub((shooter_rtt_ms / 2).min(max_rewind_ms))
        } else {
            now_ms.saturating_sub(max_rewind_ms)
        };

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
    use super::*;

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
        assert!(lc.check_fire_rate(PlayerId(1), 0x1b06_d571, 1000));
        assert!(
            !lc.check_fire_rate(PlayerId(1), 0x1b06_d571, 1050),
            "50 ms < 150 ms pistol cadence must be rejected"
        );
        assert!(
            lc.check_fire_rate(PlayerId(1), 0x1b06_d571, 1150),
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
        assert!(lc.check_fire_rate(PlayerId(1), sniper_hash, 1000));
        // Switching to SMG 100 ms after sniper shot MUST still be blocked by sniper's 700 ms cooldown!
        assert!(
            !lc.check_fire_rate(PlayerId(1), smg_hash, 1100),
            "SMG follow-up 100 ms after sniper must be rejected"
        );
        // Allowed once 700 ms have elapsed!
        assert!(lc.check_fire_rate(PlayerId(1), smg_hash, 1700));
    }
}
