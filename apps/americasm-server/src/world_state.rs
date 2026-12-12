//! World environment synchronization (clock, weather, opt-in population control),
//! networked door states, and authoritative server-driven player respawn points.
//!
//! By default `server_controls_population` is `false` so local ambient NPCs, traffic,
//! and police stay active unless explicitly opted in by the server.

use std::collections::BTreeMap;

use americasm_proto::{DoorState, PlayerId, ServerRespawn, WorldEnvState};

use crate::lag_comp::DEFAULT_MAX_HEALTH;

/// Default Leonida respawn points `(pos, heading_rad)`, used when no resource handles a death:
/// the client boot spawn (Starlet Motel lot) and the two hospitals of `americasm-death-respawn`.
/// (These replaced GTA V coordinates that lie outside the Leonida map.)
pub const DEFAULT_RESPAWN_POINTS: &[([f32; 3], f32)] = &[
    ([-5351.0, 3492.5, 66.8], std::f32::consts::PI),
    ([-5310.0, 3420.0, 67.0], 0.0),
    ([-4920.0, 3810.0, 69.5], std::f32::consts::FRAC_PI_2),
];

/// Maximum 3D distance (meters) a non-admin player may be from a door to mutate its state.
pub const MAX_DOOR_INTERACT_DIST_M: f32 = 12.0;

/// Most door states held at once, global and per routing bucket each.
const MAX_DOORS: usize = 2048;

/// Manages synchronized world environment, doors, and authoritative respawns.
///
/// Doors have two layers. A script or console write ([`Self::set_door`]) is global: it applies
/// to every routing bucket and replaces any bucket's own state for that door. A player's door
/// interaction ([`Self::validate_and_set_door`]) is instanced: it is stored for the player's
/// routing bucket only, so a parallel instance at the same location keeps its own door.
pub struct WorldStateManager {
    env: WorldEnvState,
    doors: BTreeMap<u32, DoorState>,
    /// Per-bucket door states from player interactions, keyed `(routing_bucket, door_hash)`.
    bucket_doors: BTreeMap<(u32, u32), DoorState>,
    door_positions: BTreeMap<u32, [f32; 3]>,
    respawn_points: Vec<([f32; 3], f32)>,
    next_respawn_idx: usize,
    clock_accum_secs: f32,
}

impl Default for WorldStateManager {
    fn default() -> Self {
        Self::new()
    }
}

impl WorldStateManager {
    pub fn new() -> Self {
        Self {
            env: WorldEnvState::default(),
            doors: BTreeMap::new(),
            bucket_doors: BTreeMap::new(),
            door_positions: BTreeMap::new(),
            respawn_points: DEFAULT_RESPAWN_POINTS.to_vec(),
            next_respawn_idx: 0,
            clock_accum_secs: 0.0,
        }
    }

    pub fn env(&self) -> &WorldEnvState {
        &self.env
    }

    pub fn set_env(&mut self, mut env: WorldEnvState) -> WorldEnvState {
        env.hour %= 24;
        env.minute %= 60;
        env.second %= 60;
        env.transition_pct = if env.transition_pct.is_finite() {
            env.transition_pct.clamp(0.0, 1.0)
        } else {
            0.0
        };
        env.population_density = if env.population_density.is_finite() {
            env.population_density.clamp(0.0, 2.0)
        } else {
            1.0
        };
        self.env = env.clone();
        env
    }

    /// Opt-in server population control (`false` by default so ambient NPCs/traffic/police stay ON).
    pub fn set_population_control(&mut self, enabled: bool, density: f32) -> WorldEnvState {
        self.env.server_controls_population = enabled;
        if density.is_finite() {
            self.env.population_density = density.clamp(0.0, 2.0);
        }
        self.env.clone()
    }

    /// Advances the synchronized world clock (1 game minute per 2 real seconds) unless frozen.
    /// Returns `true` when the displayed minute ticked over.
    pub fn advance_clock(&mut self, dt_secs: f32) -> bool {
        if self.env.freeze_clock || !dt_secs.is_finite() || dt_secs <= 0.0 {
            return false;
        }
        self.clock_accum_secs += dt_secs;
        let mut minute_changed = false;
        while self.clock_accum_secs >= 2.0 {
            self.clock_accum_secs -= 2.0;
            minute_changed = true;
            self.env.minute += 1;
            if self.env.minute >= 60 {
                self.env.minute = 0;
                self.env.hour = (self.env.hour + 1) % 24;
            }
        }
        minute_changed
    }

    /// `(global_doors, bucket_doors, cap)`: how full each door table is against its cap.
    pub fn door_usage(&self) -> (usize, usize, usize) {
        (self.doors.len(), self.bucket_doors.len(), MAX_DOORS)
    }

    /// Drops per-bucket door states of buckets no player or bot is in; returns how many.
    pub fn prune_bucket_doors(&mut self, live_buckets: &std::collections::BTreeSet<u32>) -> usize {
        let before = self.bucket_doors.len();
        self.bucket_doors
            .retain(|(b, _), _| live_buckets.contains(b));
        before - self.bucket_doors.len()
    }

    /// Global door states (script and console writes).
    pub fn doors(&self) -> impl Iterator<Item = &DoorState> {
        self.doors.values()
    }

    /// The global state of one door.
    pub fn door(&self, door_hash: u32) -> Option<&DoorState> {
        self.doors.get(&door_hash)
    }

    /// The state players in `bucket` see for one door: the bucket's own, else the global one.
    pub fn door_in_bucket(&self, bucket: u32, door_hash: u32) -> Option<&DoorState> {
        self.bucket_doors
            .get(&(bucket, door_hash))
            .or_else(|| self.doors.get(&door_hash))
    }

    /// Every door state players in `bucket` see, for a join or a bucket change.
    pub fn doors_in_bucket(&self, bucket: u32) -> Vec<DoorState> {
        let mut out: BTreeMap<u32, DoorState> = self
            .doors
            .iter()
            .map(|(hash, d)| (*hash, d.clone()))
            .collect();
        for ((_, hash), d) in self.bucket_doors.range((bucket, 0)..=(bucket, u32::MAX)) {
            out.insert(*hash, d.clone());
        }
        out.into_values().collect()
    }

    /// What a player moving from bucket `from` to bucket `to` must be told: the state in `to` of
    /// every door whose state differs between the two (the default closed, unlocked state for a
    /// door that has a state only in `from`).
    pub fn door_changes_between(&self, from: u32, to: u32) -> Vec<DoorState> {
        let mut hashes: Vec<u32> = self
            .bucket_doors
            .range((from, 0)..=(from, u32::MAX))
            .chain(self.bucket_doors.range((to, 0)..=(to, u32::MAX)))
            .map(|((_, hash), _)| *hash)
            .collect();
        hashes.sort_unstable();
        hashes.dedup();
        hashes
            .into_iter()
            .filter_map(|hash| {
                let old = self.door_in_bucket(from, hash);
                let new = self.door_in_bucket(to, hash);
                (old != new).then(|| {
                    new.cloned().unwrap_or(DoorState {
                        door_hash: hash,
                        locked: false,
                        open_ratio: 0.0,
                    })
                })
            })
            .collect()
    }

    /// Registers a canonical world coordinate for `door_hash` (used for 12 m proximity validation).
    pub fn register_door_position(&mut self, door_hash: u32, pos: [f32; 3]) {
        if pos.iter().all(|v| v.is_finite())
            && (self.door_positions.len() < MAX_DOORS
                || self.door_positions.contains_key(&door_hash))
        {
            self.door_positions.insert(door_hash, pos);
        }
    }

    /// Returns the registered world position for `door_hash`, if known.
    pub fn door_position(&self, door_hash: u32) -> Option<[f32; 3]> {
        self.door_positions.get(&door_hash).copied()
    }

    /// Validates a client's `DoorState` mutation against `MAX_DOOR_INTERACT_DIST_M` (12 m).
    ///
    /// - Admins bypass proximity checks (and may anchor/mutate any door).
    /// - Non-admins must have a known world position (`actor_pos = Some(pos)`) AND `door_hash`
    ///   MUST already be registered/anchored by the server (preventing unanchored door hijacking),
    ///   with Euclidean distance `<= 12 m`.
    ///
    /// The accepted state is stored for the actor's routing `bucket` only.
    pub fn validate_and_set_door(
        &mut self,
        door: DoorState,
        actor_pos: Option<[f32; 3]>,
        is_admin: bool,
        bucket: u32,
    ) -> Result<Option<DoorState>, f32> {
        if !is_admin {
            let Some(pos) = actor_pos else {
                return Err(f32::INFINITY);
            };
            let Some(door_pos) = self.door_positions.get(&door.door_hash).copied() else {
                return Err(f32::INFINITY);
            };
            let dx = pos[0] - door_pos[0];
            let dy = pos[1] - door_pos[1];
            let dz = pos[2] - door_pos[2];
            let dist_sq = dx * dx + dy * dy + dz * dz;
            if dist_sq > MAX_DOOR_INTERACT_DIST_M * MAX_DOOR_INTERACT_DIST_M {
                return Err(dist_sq.sqrt());
            }
        }
        let door = clamp_door(door);
        let key = (bucket, door.door_hash);
        if self.bucket_doors.len() >= MAX_DOORS && !self.bucket_doors.contains_key(&key) {
            // Table full: nothing was stored, so `None` tells the caller not to broadcast a
            // state that later joiners would never see.
            return Ok(None);
        }
        self.bucket_doors.insert(key, door.clone());
        Ok(Some(door))
    }

    /// Sets a door's global state (every routing bucket), clamping `open_ratio` to `0.0..=1.0`.
    /// Any bucket's own state for this door is replaced.
    pub fn set_door(&mut self, door: DoorState) -> DoorState {
        let door = clamp_door(door);
        if self.doors.len() < MAX_DOORS || self.doors.contains_key(&door.door_hash) {
            self.doors.insert(door.door_hash, door.clone());
            self.bucket_doors
                .retain(|(_, hash), _| *hash != door.door_hash);
        }
        door
    }

    /// Builds an authoritative [`ServerRespawn`] directive cycling through registered spawn points.
    pub fn build_respawn(&mut self, player_id: PlayerId, ped_model: u64) -> ServerRespawn {
        let (pos, heading) = if self.respawn_points.is_empty() {
            ([0.0, 0.0, 10.0], 0.0)
        } else {
            let idx = self.next_respawn_idx % self.respawn_points.len();
            self.next_respawn_idx = self.next_respawn_idx.wrapping_add(1);
            self.respawn_points[idx]
        };
        ServerRespawn {
            player_id,
            pos,
            heading,
            ped_model,
            health: DEFAULT_MAX_HEALTH,
        }
    }
}

fn clamp_door(mut door: DoorState) -> DoorState {
    door.open_ratio = if door.open_ratio.is_finite() {
        door.open_ratio.clamp(0.0, 1.0)
    } else {
        0.0
    };
    door
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_keep_ambient_population_enabled_locally() {
        let mut ws = WorldStateManager::new();
        assert!(!ws.env().server_controls_population);
        assert_eq!(ws.env().population_density, 1.0);

        let d = ws.set_door(DoorState {
            door_hash: 0xdead_beef,
            locked: true,
            open_ratio: 1.5,
        });
        assert_eq!(d.open_ratio, 1.0);
        assert_eq!(ws.door(0xdead_beef), Some(&d));

        let respawn = ws.build_respawn(PlayerId(4), 0x1234);
        assert_eq!(respawn.player_id, PlayerId(4));
        assert_eq!(respawn.health, DEFAULT_MAX_HEALTH);
    }

    #[test]
    fn rejects_non_admin_unanchored_door_hijack() {
        let mut ws = WorldStateManager::new();
        let door = DoorState {
            door_hash: 0x9999_aaaa,
            locked: true,
            open_ratio: 0.0,
        };
        // Non-admin cannot anchor or mutate an unregistered door hash.
        assert!(
            ws.validate_and_set_door(door.clone(), Some([100.0, 200.0, 10.0]), false, 0)
                .is_err()
        );
        assert!(ws.door_position(0x9999_aaaa).is_none());
        assert!(ws.door_in_bucket(0, 0x9999_aaaa).is_none());

        // Once server anchors the door, nearby non-admin succeeds and far non-admin fails.
        ws.register_door_position(0x9999_aaaa, [10.0, 20.0, 5.0]);
        assert!(
            ws.validate_and_set_door(door.clone(), Some([12.0, 20.0, 5.0]), false, 0)
                .is_ok()
        );
        assert!(
            ws.validate_and_set_door(door, Some([100.0, 20.0, 5.0]), false, 0)
                .is_err()
        );
    }

    #[test]
    fn prune_frees_full_bucket_table_for_empty_buckets() {
        let mut ws = WorldStateManager::new();
        for h in 0..MAX_DOORS as u32 {
            let d = DoorState {
                door_hash: h,
                locked: false,
                open_ratio: 1.0,
            };
            assert!(matches!(
                ws.validate_and_set_door(d, None, true, 7),
                Ok(Some(_))
            ));
        }
        assert_eq!(ws.door_usage().1, MAX_DOORS);
        let live = std::collections::BTreeSet::from([0u32]);
        assert_eq!(ws.prune_bucket_doors(&live), MAX_DOORS);
        assert_eq!(ws.door_usage().1, 0);
        let d = DoorState {
            door_hash: 1,
            locked: false,
            open_ratio: 1.0,
        };
        assert!(matches!(
            ws.validate_and_set_door(d, None, true, 0),
            Ok(Some(_))
        ));
    }

    #[test]
    fn full_door_table_reports_not_stored() {
        let mut ws = WorldStateManager::new();
        for h in 0..MAX_DOORS as u32 {
            let d = DoorState {
                door_hash: h,
                locked: false,
                open_ratio: 1.0,
            };
            assert!(matches!(
                ws.validate_and_set_door(d, None, true, 0),
                Ok(Some(_))
            ));
        }
        let extra = DoorState {
            door_hash: MAX_DOORS as u32,
            locked: false,
            open_ratio: 1.0,
        };
        assert_eq!(ws.validate_and_set_door(extra, None, true, 0), Ok(None));
        assert!(ws.door_in_bucket(0, MAX_DOORS as u32).is_none());
        // An existing door can still change.
        let again = DoorState {
            door_hash: 0,
            locked: true,
            open_ratio: 0.0,
        };
        assert!(matches!(
            ws.validate_and_set_door(again, None, true, 0),
            Ok(Some(_))
        ));
    }

    #[test]
    fn player_doors_stay_in_their_bucket_and_global_doors_reach_all() {
        // R59: before, a door opened in one instance opened in every instance.
        let mut ws = WorldStateManager::new();
        let hash = 0x1111_2222;
        ws.register_door_position(hash, [0.0, 0.0, 0.0]);
        let open = DoorState {
            door_hash: hash,
            locked: false,
            open_ratio: 1.0,
        };
        assert!(
            ws.validate_and_set_door(open.clone(), Some([1.0, 0.0, 0.0]), false, 7)
                .is_ok()
        );
        assert_eq!(ws.door_in_bucket(7, hash), Some(&open));
        assert!(ws.door_in_bucket(0, hash).is_none());
        assert!(ws.doors_in_bucket(0).is_empty());
        assert_eq!(ws.doors_in_bucket(7), vec![open.clone()]);
        // Leaving bucket 7 for bucket 0 resets the door; entering 7 opens it.
        let closed = DoorState {
            door_hash: hash,
            locked: false,
            open_ratio: 0.0,
        };
        assert_eq!(ws.door_changes_between(7, 0), vec![closed]);
        assert_eq!(ws.door_changes_between(0, 7), vec![open]);
        assert!(ws.door_changes_between(0, 3).is_empty());
        // A global (script) lock replaces the instance state everywhere.
        let locked = ws.set_door(DoorState {
            door_hash: hash,
            locked: true,
            open_ratio: 0.0,
        });
        assert_eq!(ws.door_in_bucket(7, hash), Some(&locked));
        assert_eq!(ws.door_in_bucket(0, hash), Some(&locked));
        assert!(ws.door_changes_between(7, 0).is_empty());
    }
}
