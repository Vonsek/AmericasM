//! World environment synchronization (clock, weather, opt-in population control),
//! networked door states, and authoritative server-driven player respawn points.
//!
//! By default `server_controls_population` is `false` so local ambient NPCs, traffic,
//! and police stay active unless explicitly opted in by the server.

use std::collections::BTreeMap;

use americasm_proto::{DoorState, PlayerId, ServerRespawn, WorldEnvState};

use crate::lag_comp::DEFAULT_MAX_HEALTH;

/// Default Harbor / Midtown / Westside respawn points `(pos, heading_rad)`.
pub const DEFAULT_RESPAWN_POINTS: &[([f32; 3], f32)] = &[
    ([298.5, -584.2, 43.3], 1.22),
    ([-449.7, -340.8, 34.5], 0.45),
    ([356.1, -1396.4, 32.5], 2.10),
    ([-1154.0, -1520.5, 4.4], 0.0),
];

/// Maximum 3D distance (meters) a non-admin player may be from a door to mutate its state.
pub const MAX_DOOR_INTERACT_DIST_M: f32 = 12.0;

/// Manages synchronized world environment, doors, and authoritative respawns.
pub struct WorldStateManager {
    env: WorldEnvState,
    doors: BTreeMap<u32, DoorState>,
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

    pub fn doors(&self) -> impl Iterator<Item = &DoorState> {
        self.doors.values()
    }

    pub fn door(&self, door_hash: u32) -> Option<&DoorState> {
        self.doors.get(&door_hash)
    }

    /// Registers a canonical world coordinate for `door_hash` (used for 12 m proximity validation).
    pub fn register_door_position(&mut self, door_hash: u32, pos: [f32; 3]) {
        const MAX_DOORS: usize = 2048;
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
    pub fn validate_and_set_door(
        &mut self,
        door: DoorState,
        actor_pos: Option<[f32; 3]>,
        is_admin: bool,
    ) -> Result<DoorState, f32> {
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
        Ok(self.set_door(door))
    }

    /// Updates or inserts a door state, clamping `open_ratio` to `0.0..=1.0`.
    pub fn set_door(&mut self, mut door: DoorState) -> DoorState {
        const MAX_DOORS: usize = 2048;
        door.open_ratio = if door.open_ratio.is_finite() {
            door.open_ratio.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if self.doors.len() < MAX_DOORS || self.doors.contains_key(&door.door_hash) {
            self.doors.insert(door.door_hash, door.clone());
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
            ws.validate_and_set_door(door.clone(), Some([100.0, 200.0, 10.0]), false)
                .is_err()
        );
        assert!(ws.door_position(0x9999_aaaa).is_none());
        assert!(ws.door(0x9999_aaaa).is_none());

        // Once server anchors the door, nearby non-admin succeeds and far non-admin fails.
        ws.register_door_position(0x9999_aaaa, [10.0, 20.0, 5.0]);
        assert!(
            ws.validate_and_set_door(door.clone(), Some([12.0, 20.0, 5.0]), false)
                .is_ok()
        );
        assert!(
            ws.validate_and_set_door(door, Some([100.0, 20.0, 5.0]), false)
                .is_err()
        );
    }
}
