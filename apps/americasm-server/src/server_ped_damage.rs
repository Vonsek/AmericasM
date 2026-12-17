//! Health, damage and death of script-spawned server peds (`SpawnServerPed`).
//!
//! Every client draws the same body for a server ped. When the local player hurts it, that
//! client reports the hit ([`americasm_proto::EVENT_SERVER_PED_DAMAGE`]); the server checks the
//! hit the way it checks shared pedestrian hits (attacker alive, same world, in reach of the held
//! weapon, damage capped by the held weapon, rate limited), applies it to the ped's health and
//! sends the new health to everyone through the ped's state bag. The owning resource hears about
//! it through `pedDamaged` and `pedDied`.

use std::collections::HashMap;

use americasm_proto::{NetEntityId, NpcDamageWire, PlayerId};

use crate::entity_authority::{
    SERVER_PED_MAX_DEATH_SECONDS, SERVER_PED_MAX_HEALTH_LIMIT, ServerPed,
};
use crate::shared_npc::{max_npc_damage_for_weapon, max_npc_damage_range_for_weapon};

/// Most hit reports one player may send on server peds per second.
pub const MAX_SERVER_PED_HITS_PER_SEC: u32 = 16;

/// Why a reported hit on a server ped was refused.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ServerPedHitReject {
    AttackerDead,
    RateLimited,
    ZeroDamage,
    UnknownPed,
    NotDamageable,
    Invincible,
    AlreadyDead,
    DifferentBucket,
    OutOfRange,
}

/// What the server tells the attacker's world and the owning resource about an accepted hit.
#[derive(Clone, Debug, PartialEq)]
pub struct ServerPedHit {
    pub net_id: NetEntityId,
    pub owner_resource: String,
    pub attacker: PlayerId,
    /// The attacker's held weapon as the server knows it (`0` = unarmed).
    pub weapon_hash: u32,
    /// Health taken, on the ped's own scale.
    pub damage: f32,
    /// Health left (`0` once dead).
    pub remaining: f32,
    pub lethal: bool,
}

/// The attacker as the server sees it when a hit report arrives.
#[derive(Copy, Clone, Debug)]
pub struct Attacker {
    pub id: PlayerId,
    pub pos: [f32; 3],
    pub bucket: u32,
    pub alive: bool,
    pub weapon_hash: u32,
}

#[derive(Copy, Clone, Debug, Default)]
struct HitWindow {
    tick: u64,
    count: u32,
}

/// Per-attacker hit pacing for server peds.
#[derive(Debug, Default)]
pub struct ServerPedDamage {
    windows: HashMap<PlayerId, HitWindow>,
    pub hits_applied_total: u64,
    pub hits_rejected_total: u64,
}

fn dist_sq(a: [f32; 3], b: [f32; 3]) -> f32 {
    let d = [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
    d[0] * d[0] + d[1] * d[1] + d[2] * d[2]
}

impl ServerPedDamage {
    pub fn new() -> Self {
        Self::default()
    }

    /// Forgets a player who left.
    pub fn forget(&mut self, player: PlayerId) {
        self.windows.remove(&player);
    }

    /// Checks one hit report on `ped` and applies it. On success the ped's health (and death)
    /// is already updated.
    pub fn apply_hit(
        &mut self,
        ped: &mut ServerPed,
        attacker: Attacker,
        report: &NpcDamageWire,
        server_tick: u64,
        tick_rate_hz: u32,
    ) -> Result<ServerPedHit, ServerPedHitReject> {
        let res = self.check_and_apply(ped, attacker, report, server_tick, tick_rate_hz);
        match res {
            Ok(_) => self.hits_applied_total = self.hits_applied_total.saturating_add(1),
            Err(_) => self.hits_rejected_total = self.hits_rejected_total.saturating_add(1),
        }
        res
    }

    fn check_and_apply(
        &mut self,
        ped: &mut ServerPed,
        attacker: Attacker,
        report: &NpcDamageWire,
        server_tick: u64,
        tick_rate_hz: u32,
    ) -> Result<ServerPedHit, ServerPedHitReject> {
        if !attacker.alive {
            return Err(ServerPedHitReject::AttackerDead);
        }
        let window = self.windows.entry(attacker.id).or_default();
        if server_tick.saturating_sub(window.tick) >= u64::from(tick_rate_hz.max(1)) {
            *window = HitWindow {
                tick: server_tick,
                count: 0,
            };
        }
        if window.count >= MAX_SERVER_PED_HITS_PER_SEC {
            return Err(ServerPedHitReject::RateLimited);
        }
        if report.damage == 0 {
            return Err(ServerPedHitReject::ZeroDamage);
        }
        if ped.net_id != report.net_id {
            return Err(ServerPedHitReject::UnknownPed);
        }
        if !ped.damageable {
            return Err(ServerPedHitReject::NotDamageable);
        }
        if ped.invincible {
            return Err(ServerPedHitReject::Invincible);
        }
        if ped.dead || ped.health <= 0.0 {
            return Err(ServerPedHitReject::AlreadyDead);
        }
        if ped.routing_bucket != attacker.bucket {
            return Err(ServerPedHitReject::DifferentBucket);
        }
        let reach = max_npc_damage_range_for_weapon(attacker.weapon_hash);
        if !attacker.pos.iter().all(|v| v.is_finite())
            || dist_sq(attacker.pos, ped.pos) > reach * reach
        {
            return Err(ServerPedHitReject::OutOfRange);
        }
        window.count = window.count.saturating_add(1);

        let percent = report
            .damage
            .min(max_npc_damage_for_weapon(attacker.weapon_hash));
        let damage = (f32::from(percent) * ped.max_health.max(1.0) / 100.0).min(ped.health);
        ped.health = (ped.health - damage).max(0.0);
        let lethal = ped.health <= 0.0;
        if lethal {
            ped.health = 0.0;
            ped.dead = true;
            ped.died_at_tick = Some(server_tick);
        }
        Ok(ServerPedHit {
            net_id: ped.net_id,
            owner_resource: ped.owner_resource.clone(),
            attacker: attacker.id,
            weapon_hash: attacker.weapon_hash,
            damage,
            remaining: ped.health,
            lethal,
        })
    }
}

/// Applies `SetPedHealth`. Returns `Some(true)` when this call killed the ped, `Some(false)` when
/// it changed health otherwise, `None` when nothing changed.
pub fn set_health(ped: &mut ServerPed, health: f32, server_tick: u64) -> Option<bool> {
    if !health.is_finite() {
        return None;
    }
    let health = health.clamp(0.0, ped.max_health);
    let was_dead = ped.dead;
    if health == ped.health && was_dead == (health <= 0.0) {
        return None;
    }
    ped.health = health;
    if health <= 0.0 {
        ped.dead = true;
        if !was_dead {
            ped.died_at_tick = Some(server_tick);
        }
        Some(!was_dead)
    } else {
        // Health above 0 on a dead ped revives it.
        ped.dead = false;
        ped.died_at_tick = None;
        Some(false)
    }
}

/// Applies `SetPedMaxHealth`; health above the new pool drops to it. `false` when unchanged.
pub fn set_max_health(ped: &mut ServerPed, max_health: f32) -> bool {
    if !max_health.is_finite() {
        return false;
    }
    let max_health = max_health.clamp(1.0, SERVER_PED_MAX_HEALTH_LIMIT);
    if max_health == ped.max_health {
        return false;
    }
    ped.max_health = max_health;
    ped.health = ped.health.min(max_health);
    true
}

/// Applies `SpawnServerPed`'s `max_health`, `health` and `death_seconds` options.
pub fn apply_spawn_health(
    ped: &mut ServerPed,
    max_health: Option<f32>,
    health: Option<f32>,
    death_seconds: Option<u32>,
) {
    if let Some(max) = max_health {
        set_max_health(ped, max);
    }
    ped.health = ped.max_health;
    if let Some(hp) = health.filter(|v| v.is_finite()) {
        // A ped starts alive: at least a sliver of health.
        ped.health = hp.clamp(1.0, ped.max_health);
    }
    if let Some(secs) = death_seconds {
        ped.death_seconds = secs.min(SERVER_PED_MAX_DEATH_SECONDS);
    }
}

/// Whether a dead ped's body timer has run out at `server_tick`.
pub fn body_expired(ped: &ServerPed, server_tick: u64, tick_rate_hz: u32) -> bool {
    match ped.died_at_tick {
        Some(died) if ped.dead && ped.death_seconds > 0 => {
            server_tick.saturating_sub(died)
                >= u64::from(ped.death_seconds) * u64::from(tick_rate_hz.max(1))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_authority::{SERVER_PED_DEFAULT_DEATH_SECONDS, SERVER_PED_DEFAULT_HEALTH};

    const PISTOL: u32 = 0x1b06_d571;

    fn ped(bucket: u32) -> ServerPed {
        ServerPed {
            net_id: NetEntityId(42),
            model: 0x1234,
            pos: [0.0, 0.0, 0.0],
            heading: 0.0,
            routing_bucket: bucket,
            frozen: false,
            invincible: false,
            scenario: String::new(),
            owner_resource: "city".into(),
            meta_json: String::new(),
            health: SERVER_PED_DEFAULT_HEALTH,
            max_health: SERVER_PED_DEFAULT_HEALTH,
            dead: false,
            death_seconds: SERVER_PED_DEFAULT_DEATH_SECONDS,
            died_at_tick: None,
            damageable: true,
        }
    }

    fn shooter(bucket: u32) -> Attacker {
        Attacker {
            id: PlayerId(3),
            pos: [10.0, 0.0, 0.0],
            bucket,
            alive: true,
            weapon_hash: PISTOL,
        }
    }

    fn hit(damage: u8) -> NpcDamageWire {
        NpcDamageWire {
            net_id: NetEntityId(42),
            owner_epoch: 0,
            attacker: PlayerId(3),
            damage,
            weapon_hash: 0xdead_beef,
            hit_pos: [0.0, 0.0, 1.0],
        }
    }

    #[test]
    fn a_shot_takes_health_and_the_last_one_kills() {
        let mut dmg = ServerPedDamage::new();
        let mut p = ped(0);
        let first = dmg.apply_hit(&mut p, shooter(0), &hit(30), 1, 30).unwrap();
        assert_eq!(first.damage, 30.0);
        assert_eq!(first.remaining, 70.0);
        assert!(!first.lethal);
        // The weapon reported by the client is ignored; the server's held weapon counts.
        assert_eq!(first.weapon_hash, PISTOL);
        // A pistol hit is capped at 50 % of the pool even if the client claims 100.
        let second = dmg.apply_hit(&mut p, shooter(0), &hit(100), 2, 30).unwrap();
        assert_eq!(second.damage, 50.0);
        let third = dmg.apply_hit(&mut p, shooter(0), &hit(40), 3, 30).unwrap();
        assert_eq!(third.damage, 20.0);
        assert!(third.lethal);
        assert!(p.dead);
        assert_eq!(p.died_at_tick, Some(3));
        assert_eq!(p.health_percent(), 0);
        assert_eq!(
            dmg.apply_hit(&mut p, shooter(0), &hit(10), 4, 30),
            Err(ServerPedHitReject::AlreadyDead)
        );
    }

    #[test]
    fn damage_scales_to_the_pool() {
        let mut dmg = ServerPedDamage::new();
        let mut p = ped(0);
        apply_spawn_health(&mut p, Some(400.0), None, None);
        assert_eq!(p.health, 400.0);
        let h = dmg.apply_hit(&mut p, shooter(0), &hit(25), 1, 30).unwrap();
        assert_eq!(h.damage, 100.0);
        assert_eq!(h.remaining, 300.0);
        assert_eq!(p.health_percent(), 75);
    }

    #[test]
    fn refusals() {
        let mut dmg = ServerPedDamage::new();
        let mut p = ped(7);
        assert_eq!(
            dmg.apply_hit(&mut p, shooter(0), &hit(10), 1, 30),
            Err(ServerPedHitReject::DifferentBucket)
        );
        p.damageable = false;
        assert_eq!(
            dmg.apply_hit(&mut p, shooter(7), &hit(10), 1, 30),
            Err(ServerPedHitReject::NotDamageable)
        );
        p.damageable = true;
        p.invincible = true;
        assert_eq!(
            dmg.apply_hit(&mut p, shooter(7), &hit(10), 1, 30),
            Err(ServerPedHitReject::Invincible)
        );
        p.invincible = false;
        let mut far = shooter(7);
        far.pos = [5_000.0, 0.0, 0.0];
        assert_eq!(
            dmg.apply_hit(&mut p, far, &hit(10), 1, 30),
            Err(ServerPedHitReject::OutOfRange)
        );
        let mut fist = shooter(7);
        fist.weapon_hash = 0;
        assert_eq!(
            dmg.apply_hit(&mut p, fist, &hit(10), 1, 30),
            Err(ServerPedHitReject::OutOfRange),
            "a punch from 10 m does not land"
        );
        let mut dead = shooter(7);
        dead.alive = false;
        assert_eq!(
            dmg.apply_hit(&mut p, dead, &hit(10), 1, 30),
            Err(ServerPedHitReject::AttackerDead)
        );
        assert_eq!(
            dmg.apply_hit(&mut p, shooter(7), &hit(0), 1, 30),
            Err(ServerPedHitReject::ZeroDamage)
        );
        assert_eq!(p.health, 100.0, "no refused hit changed health");
    }

    #[test]
    fn hits_are_rate_limited_per_second() {
        let mut dmg = ServerPedDamage::new();
        let mut p = ped(0);
        apply_spawn_health(&mut p, Some(10_000.0), None, None);
        for _ in 0..MAX_SERVER_PED_HITS_PER_SEC {
            dmg.apply_hit(&mut p, shooter(0), &hit(1), 5, 30).unwrap();
        }
        assert_eq!(
            dmg.apply_hit(&mut p, shooter(0), &hit(1), 6, 30),
            Err(ServerPedHitReject::RateLimited)
        );
        assert!(dmg.apply_hit(&mut p, shooter(0), &hit(1), 35, 30).is_ok());
    }

    #[test]
    fn set_health_kills_and_revives() {
        let mut p = ped(0);
        assert_eq!(set_health(&mut p, 100.0, 1), None);
        assert_eq!(set_health(&mut p, 40.0, 1), Some(false));
        assert_eq!(set_health(&mut p, 0.0, 9), Some(true));
        assert!(p.dead);
        assert_eq!(p.died_at_tick, Some(9));
        assert_eq!(set_health(&mut p, 0.0, 10), None);
        assert_eq!(set_health(&mut p, 500.0, 11), Some(false));
        assert!(!p.dead);
        assert_eq!(p.health, 100.0, "clamped to the pool");
        assert!(set_max_health(&mut p, 50.0));
        assert_eq!(p.health, 50.0);
        assert!(!set_max_health(&mut p, f32::NAN));
    }

    #[test]
    fn body_timer() {
        let mut p = ped(0);
        assert!(!body_expired(&p, 10_000, 30));
        set_health(&mut p, 0.0, 100);
        assert!(!body_expired(&p, 100 + 30 * 30 - 1, 30));
        assert!(body_expired(&p, 100 + 30 * 30, 30));
        p.death_seconds = 0;
        assert!(!body_expired(&p, u64::MAX, 30), "0 keeps the body");
        apply_spawn_health(&mut p, None, Some(0.0), Some(99_999));
        assert_eq!(p.death_seconds, SERVER_PED_MAX_DEATH_SECONDS);
        assert_eq!(p.health, 1.0, "a spawned ped starts alive");
    }
}
