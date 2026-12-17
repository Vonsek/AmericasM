//! Authoritative network entity ownership & automatic migration (`NetEntityId -> PlayerId`).
//!
//! Tracks 6-DOF [`VehicleState`] entities with a single authoritative owner per entity.
//! Ownership automatically migrates to the nearest connected peer when:
//! - the current owner disconnects, or
//! - the current owner moves farther than [`OWNERSHIP_MIGRATION_DISTANCE_M`] (200 m) from the
//!   entity while another player is closer (with hysteresis to prevent ping-ponging).

use std::collections::{BTreeMap, HashMap, VecDeque};

use americasm_proto::{NetEntityId, OwnershipTransfer, PlayerId, VehicleState, vehicle_flags};
pub use americasm_scripting::EntityOrphanMode;
use americasm_scripting::RoutingBucketOp;

use crate::interest::DEFAULT_ROUTING_BUCKET;

/// One script dispatch can move an entire car and its riders in either order.
#[derive(Default)]
pub(crate) struct BucketChanges {
    pub players: BTreeMap<PlayerId, u32>,
    pub entities: BTreeMap<NetEntityId, u32>,
    pub detached: Vec<(PlayerId, NetEntityId)>,
}

/// Distance threshold (meters) beyond which vehicle ownership migrates to a closer peer.
pub const OWNERSHIP_MIGRATION_DISTANCE_M: f32 = 200.0;

const OWNERSHIP_MIGRATION_DISTANCE_SQ: f32 =
    OWNERSHIP_MIGRATION_DISTANCE_M * OWNERSHIP_MIGRATION_DISTANCE_M;

/// V3.1 OneSync Infinity seamless handoff distance threshold (220.0 m).
pub const INFINITY_MIGRATION_DISTANCE_M: f32 = 220.0;

const INFINITY_MIGRATION_DISTANCE_SQ: f32 =
    INFINITY_MIGRATION_DISTANCE_M * INFINITY_MIGRATION_DISTANCE_M;

/// Distance hysteresis (meters) required before migrating away from a distant owner.
pub const MIGRATION_HYSTERESIS_M: f32 = 15.0;

/// Maximum concurrent authoritative networked vehicles tracked by the server (anti-DoS cap).
pub const MAX_AUTHORITATIVE_VEHICLES: usize = 256;

/// Maximum concurrent server-authoritative replicated `WorldProp`s tracked globally.
pub const MAX_WORLD_PROPS: usize = 512;

/// Maximum server-authoritative `WorldProp`s permitted inside a single 160 m spatial zone
/// (within the same routing bucket).
pub const MAX_WORLD_PROPS_PER_ZONE: usize = 64;

/// State bag key replicating `WorldProp` descriptors over `BagTarget::Entity(net_id)`.
pub const WORLD_PROP_META_BAG_KEY: &str = "prop:meta";

/// Maximum concurrent server-authoritative replicated NPC peds (`ServerPed`) tracked globally.
pub const MAX_SERVER_PEDS: usize = 128;

/// Maximum server-authoritative replicated NPC peds permitted inside a single 160 m spatial zone
/// (within the same routing bucket).
pub const MAX_SERVER_PEDS_PER_ZONE: usize = 16;

/// State bag key replicating `ServerPed` descriptors over `BagTarget::Entity(net_id)`.
pub const SERVER_PED_META_BAG_KEY: &str = "ped:meta";

/// Server-authoritative replicated NPC ped (`SpawnServerPed` / OneSync ambient ped).
#[derive(Clone, Debug, PartialEq)]
pub struct ServerPed {
    pub net_id: NetEntityId,
    pub model: u64,
    pub pos: [f32; 3],
    pub heading: f32,
    pub routing_bucket: u32,
    pub frozen: bool,
    pub invincible: bool,
    pub scenario: String,
    pub owner_resource: String,
    pub meta_json: String,
    /// Health pool on the owning resource's own scale (`SetPedMaxHealth`, default 100).
    pub health: f32,
    pub max_health: f32,
    /// Set once health reaches 0; the body stays down until it is deleted.
    pub dead: bool,
    /// Seconds a dead body stays before the server removes it (`0` = until the resource does).
    pub death_seconds: u32,
    /// Server tick of death, for the body timer.
    pub died_at_tick: Option<u64>,
    /// Whether players can hurt it: the owning resource holds `ped_damage`.
    pub damageable: bool,
}

/// Default and upper bound of a `ServerPed` health pool.
pub const SERVER_PED_DEFAULT_HEALTH: f32 = 100.0;
pub const SERVER_PED_MAX_HEALTH_LIMIT: f32 = 10_000.0;
/// Default seconds a dead `ServerPed` body stays in the world before it is removed.
pub const SERVER_PED_DEFAULT_DEATH_SECONDS: u32 = 30;
/// Longest body timer a resource can ask for (one hour).
pub const SERVER_PED_MAX_DEATH_SECONDS: u32 = 3_600;

impl ServerPed {
    /// Health as a whole percent of the pool (`0..=100`) as clients draw it. A living ped never
    /// shows 0, so a sliver of health is still alive on every screen.
    pub fn health_percent(&self) -> u8 {
        if self.dead || self.health <= 0.0 {
            return 0;
        }
        let max = self.max_health.max(1.0);
        ((self.health / max) * 100.0).ceil().clamp(1.0, 100.0) as u8
    }

    /// Serializes this `ServerPed` into compact JSON for `BagTarget::Entity(net_id)` `"ped:meta"`.
    pub fn to_state_bag_json(&self) -> String {
        format!(
            r#"{{"model":"0x{:016x}","pos":[{:.3},{:.3},{:.3}],"heading":{:.4},"frozen":{},"invincible":{},"bucket":{},"scenario":"{}","res":"{}","meta":"{}","hp":{},"dead":{},"dmg":{}}}"#,
            self.model,
            self.pos[0],
            self.pos[1],
            self.pos[2],
            self.heading,
            self.frozen,
            self.invincible,
            self.routing_bucket,
            escape_json_str(&self.scenario),
            escape_json_str(&self.owner_resource),
            escape_json_str(&self.meta_json),
            self.health_percent(),
            self.dead,
            self.damageable,
        )
    }
}

/// Server-authoritative static or interactive world prop replicated via `BagTarget::Entity(net_id)`.
#[derive(Clone, Debug, PartialEq)]
pub struct WorldProp {
    pub net_id: NetEntityId,
    pub model: u64,
    pub pos: [f32; 3],
    pub rot_quat: [f32; 4],
    pub heading: f32,
    pub routing_bucket: u32,
    pub frozen: bool,
    pub owner_resource: String,
    pub meta_json: String,
    pub persist: bool,
}

impl WorldProp {
    /// Serializes this `WorldProp` into compact JSON for `BagTarget::Entity(net_id)` `"prop:meta"`.
    pub fn to_state_bag_json(&self) -> String {
        format!(
            r#"{{"model":"0x{:016x}","pos":[{:.3},{:.3},{:.3}],"heading":{:.4},"frozen":{},"bucket":{},"res":"{}","meta":"{}"}}"#,
            self.model,
            self.pos[0],
            self.pos[1],
            self.pos[2],
            self.heading,
            self.frozen,
            self.routing_bucket,
            escape_json_str(&self.owner_resource),
            escape_json_str(&self.meta_json),
        )
    }
}

fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

/// Wire flag bit in `VehicleState.flags` indicating a OneSync zone population-owner ambient street
/// vehicle promotion (registered as unowned `PlayerId::NONE` so any player can adopt and drive it).
pub const VEHICLE_FLAG_AMBIENT_PROMOTE: u16 = 0x8000;

/// Maximum synced ambient street vehicles promoted within [`ONESYNC_ZONE_RADIUS_M`] of a zone.
pub const MAX_AMBIENT_VEHICLES_PER_ZONE: usize = 12;

/// Spatial zone radius (meters) used for OneSync ambient vehicle density & deduplication.
pub const ONESYNC_ZONE_RADIUS_M: f32 = 160.0;

/// Minimum spacing (meters) between a newly promoted ambient street vehicle and any existing
/// authoritative vehicle in the same routing bucket (eliminates duplicate overlap spawns).
const AMBIENT_PROMOTE_DEDUP_DIST_M: f32 = 5.5;

/// Ambient promotions stop once the vehicle table holds this many entries, so promoted street
/// cars can never take the last quarter of [`MAX_AUTHORITATIVE_VEHICLES`] from player-created
/// and server-spawned vehicles.
pub const MAX_AMBIENT_PROMOTE_TABLE_FILL: usize = MAX_AUTHORITATIVE_VEHICLES * 3 / 4;

/// Maximum authoritative vehicles a single player may simultaneously create/own.
pub const MAX_VEHICLES_PER_PLAYER: usize = 4;

/// Authoritative driver seat index (`0` = driver, `1..=MAX_VEHICLE_SEAT_IDX` = passenger).
pub const DRIVER_SEAT_IDX: i8 = 0;

/// Maximum valid vehicle seat index accepted by seat reservation.
pub const MAX_VEHICLE_SEAT_IDX: i8 = 15;

/// Maximum 3D proximity (m) allowed between a player and a vehicle when reserving a seat
/// or adopting ownership of an unowned vehicle.
pub const MAX_SEAT_INTERACT_DIST_M: f32 = 15.0;

/// Rejection reasons from [`EntityAuthority::register_or_update`].
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum VehicleAuthError {
    NotOwner(PlayerId),
    CapacityReached,
    OwnerQuotaReached,
    ImpossibleTeleport { prev_pos: [f32; 3] },
    StaleEpoch { provided: u32, current: u32 },
}

/// Monotonic ownership lease for any replicated entity (vehicle, `ServerPed`, or dynamic `WorldProp`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct EntityOwnershipLease {
    pub owner: PlayerId,
    pub owner_epoch: u32,
}

/// Epoch-stamped ownership handoff record emitted on disconnect, vehicle exit, or >220 m migration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EpochOwnershipTransfer {
    pub net_id: NetEntityId,
    pub old_owner: PlayerId,
    pub new_owner: PlayerId,
    pub owner_epoch: u32,
    pub reason: String,
}

/// Server-authoritative registry of networked vehicles, their owners, and exclusive seat locks.
///
/// Dynamically scaled global entity caps for 64p–512p servers:
/// - `max_vehicles = clamp(max_players * 4, 256, 2048)`
/// - `max_peds = clamp(max_players * 2, 128, 1024)`
/// - `max_props = clamp(max_players * 8, 512, 4096)`
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DynamicEntityCaps {
    pub max_vehicles: usize,
    pub max_peds: usize,
    pub max_props: usize,
}

impl DynamicEntityCaps {
    #[inline]
    pub const fn for_max_players(max_players: u16) -> Self {
        let mp = max_players as usize;
        let max_vehicles = clamp_usize(mp.saturating_mul(4), MAX_AUTHORITATIVE_VEHICLES, 2048);
        let max_peds = clamp_usize(mp.saturating_mul(2), MAX_SERVER_PEDS, 1024);
        let max_props = clamp_usize(mp.saturating_mul(8), MAX_WORLD_PROPS, 4096);
        Self {
            max_vehicles,
            max_peds,
            max_props,
        }
    }

    #[inline]
    pub const fn max_ambient_promote_table_fill(self) -> usize {
        self.max_vehicles * 3 / 4
    }
}

#[inline]
const fn clamp_usize(v: usize, lo: usize, hi: usize) -> usize {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

impl Default for DynamicEntityCaps {
    fn default() -> Self {
        Self::for_max_players(64)
    }
}

/// Server-authoritative vehicle, server-ped, and world-prop registry & ownership manager.
///
/// Stored as a contiguous `Vec<VehicleState>` sorted by `NetEntityId` (dynamically capped via
/// [`DynamicEntityCaps`], `256..=2048`) so snapshot broadcasts borrow `&[VehicleState]` directly
/// with zero allocations or clones.
#[derive(Default)]
pub struct EntityAuthority {
    caps: DynamicEntityCaps,
    vehicles: Vec<VehicleState>,
    retired_vehicles: VecDeque<NetEntityId>,
    /// Server-authoritative replicated `WorldProp`s capped at [`MAX_WORLD_PROPS`] (512) and
    /// [`MAX_WORLD_PROPS_PER_ZONE`] (64) per 160 m spatial zone.
    props: BTreeMap<NetEntityId, WorldProp>,
    /// Server-authoritative replicated NPC `ServerPed`s capped at [`MAX_SERVER_PEDS`] (128) and
    /// [`MAX_SERVER_PEDS_PER_ZONE`] (16) per 160 m spatial zone.
    peds: BTreeMap<NetEntityId, ServerPed>,
    /// Per-entity routing bucket (absent entries default to `DEFAULT_ROUTING_BUCKET = 0`).
    buckets: HashMap<NetEntityId, u32>,
    /// Per-entity orphan retention policy (absent entries default to `DeleteWhenNotRelevant`).
    orphan_modes: HashMap<NetEntityId, EntityOrphanMode>,
    /// Monotonic `owner_epoch` lease table covering vehicles, `ServerPed`s, and dynamic `WorldProp`s.
    leases: HashMap<NetEntityId, EntityOwnershipLease>,
    /// Exclusive authoritative seat occupancy map: `(vehicle_net_id, seat_idx) -> occupant`.
    /// Guarantees two players can NEVER occupy the same seat simultaneously.
    seat_occupants: HashMap<(NetEntityId, i8), PlayerId>,
    /// Reverse lookup `player_id -> (vehicle_net_id, seat_idx)` for O(1) seat release & checks.
    player_seat: HashMap<PlayerId, (NetEntityId, i8)>,
    /// Last server tick each vehicle was created/updated/occupied (drives idle-vehicle GC).
    last_active_tick: HashMap<NetEntityId, u64>,
    /// Vehicles the server itself drives (driving bots), with the tick they last moved. While
    /// fresh they are never migrated to a nearby player, who would otherwise start simulating
    /// the bot's car and fight it every tick.
    server_driven: HashMap<NetEntityId, u64>,
    /// Monotonic server tick observed by this authority registry.
    current_tick: u64,
}

impl EntityAuthority {
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an [`EntityAuthority`] with global caps dynamically scaled to `max_players`.
    pub fn with_max_players(max_players: u16) -> Self {
        Self {
            caps: DynamicEntityCaps::for_max_players(max_players),
            ..Self::default()
        }
    }

    /// Updates the dynamic global entity caps when `max_players` is changed at runtime.
    pub fn set_max_players(&mut self, max_players: u16) {
        self.caps = DynamicEntityCaps::for_max_players(max_players);
    }

    /// Returns the active dynamically scaled global entity caps.
    #[inline]
    pub const fn caps(&self) -> DynamicEntityCaps {
        self.caps
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.vehicles.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.vehicles.is_empty()
    }

    pub fn clear(&mut self) {
        self.vehicles.clear();
        self.retired_vehicles.clear();
        self.props.clear();
        self.peds.clear();
        self.buckets.clear();
        self.orphan_modes.clear();
        self.leases.clear();
        self.seat_occupants.clear();
        self.player_seat.clear();
        self.last_active_tick.clear();
        self.server_driven.clear();
        self.current_tick = 0;
    }

    /// Initializes a monotonic ownership lease (`owner_epoch = 1`) for a newly registered entity.
    fn init_lease(&mut self, net_id: NetEntityId, owner: PlayerId) -> u32 {
        let lease = EntityOwnershipLease {
            owner,
            owner_epoch: 1,
        };
        self.leases.insert(net_id, lease);
        lease.owner_epoch
    }

    /// Bumps `owner_epoch` monotonically and updates the lease owner for `net_id`.
    fn bump_lease(&mut self, net_id: NetEntityId, new_owner: PlayerId) -> u32 {
        let next_epoch = self
            .leases
            .get(&net_id)
            .map_or(1, |l| l.owner_epoch.saturating_add(1).max(1));
        self.leases.insert(
            net_id,
            EntityOwnershipLease {
                owner: new_owner,
                owner_epoch: next_epoch,
            },
        );
        next_epoch
    }

    /// Returns the current monotonic `owner_epoch` for any tracked vehicle, `ServerPed`, or `WorldProp`.
    #[inline]
    pub fn owner_epoch(&self, net_id: NetEntityId) -> Option<u32> {
        self.leases.get(&net_id).map(|l| l.owner_epoch)
    }

    /// Current owner of every tracked entity (net ID -> player), for script `NetworkGetEntityOwner`.
    pub fn lease_owners(&self) -> HashMap<u32, PlayerId> {
        self.leases.iter().map(|(id, l)| (id.0, l.owner)).collect()
    }

    /// Returns the current [`EntityOwnershipLease`] for `net_id`, if tracked.
    #[inline]
    pub fn ownership_lease(&self, net_id: NetEntityId) -> Option<EntityOwnershipLease> {
        self.leases.get(&net_id).copied()
    }

    /// Validates that `sender` holds the current lease for `net_id` and that `epoch >= current_epoch`.
    /// Rejects stale in-flight packets from previous owners with [`VehicleAuthError::StaleEpoch`].
    pub fn validate_owner_epoch(
        &self,
        net_id: NetEntityId,
        sender: PlayerId,
        epoch: u32,
    ) -> Result<u32, VehicleAuthError> {
        let Some(lease) = self.leases.get(&net_id).copied() else {
            return Err(VehicleAuthError::NotOwner(PlayerId::NONE));
        };
        if epoch < lease.owner_epoch {
            return Err(VehicleAuthError::StaleEpoch {
                provided: epoch,
                current: lease.owner_epoch,
            });
        }
        if lease.owner != sender {
            return Err(VehicleAuthError::NotOwner(lease.owner));
        }
        Ok(lease.owner_epoch)
    }

    /// Registers a newly discovered shared NPC (`owner_epoch = 1`) in the unified monotonic
    /// `owner_epoch` lease table (reusing T-008 fencing).
    pub fn register_shared_npc_lease(
        &mut self,
        net_id: NetEntityId,
        owner: PlayerId,
        bucket: u32,
    ) -> u32 {
        if bucket != DEFAULT_ROUTING_BUCKET {
            self.buckets.insert(net_id, bucket);
        }
        self.init_lease(net_id, owner)
    }

    /// Migrates ownership of a tracked shared NPC to `new_owner`, bumping `owner_epoch`
    /// monotonically and returning an [`EpochOwnershipTransfer`] for `EVENT_LMP3_OWNERSHIP_EPOCH`.
    pub fn migrate_shared_npc_lease(
        &mut self,
        net_id: NetEntityId,
        new_owner: PlayerId,
        reason: &str,
    ) -> Option<EpochOwnershipTransfer> {
        let old_owner = self.leases.get(&net_id)?.owner;
        if old_owner == new_owner {
            return None;
        }
        let owner_epoch = self.bump_lease(net_id, new_owner);
        Some(EpochOwnershipTransfer {
            net_id,
            old_owner,
            new_owner,
            owner_epoch,
            reason: reason.to_owned(),
        })
    }

    /// Removes a despawned shared NPC's lease and bucket metadata from the authority table.
    pub fn remove_shared_npc_lease(&mut self, net_id: NetEntityId) {
        self.leases.remove(&net_id);
        self.buckets.remove(&net_id);
    }

    /// Returns the configured [`EntityOrphanMode`] for `net_id` (defaults to `DeleteWhenNotRelevant`).
    #[inline]
    pub fn orphan_mode_of(&self, net_id: NetEntityId) -> EntityOrphanMode {
        self.orphan_modes.get(&net_id).copied().unwrap_or_default()
    }

    /// Sets the [`EntityOrphanMode`] for any tracked vehicle, `ServerPed`, or `WorldProp`.
    /// Returns `true` if `net_id` exists in the authority registry, `false` otherwise.
    pub fn set_entity_orphan_mode(&mut self, net_id: NetEntityId, mode: EntityOrphanMode) -> bool {
        let tracked = self.find_idx(net_id).is_ok()
            || self.peds.contains_key(&net_id)
            || self.props.contains_key(&net_id);
        if !tracked {
            return false;
        }
        if mode == EntityOrphanMode::DeleteWhenNotRelevant {
            self.orphan_modes.remove(&net_id);
        } else {
            self.orphan_modes.insert(net_id, mode);
        }
        true
    }

    /// Split out vehicles so the server can notify observers of precisely these IDs.
    pub(crate) fn prune_orphaned_vehicles_on_disconnect(
        &mut self,
        disconnected: PlayerId,
    ) -> Vec<NetEntityId> {
        let mut veh_ids: Vec<NetEntityId> = self
            .vehicles
            .iter()
            .filter(|v| {
                v.owner == disconnected
                    && self.orphan_mode_of(v.net_id) == EntityOrphanMode::DeleteOnOwnerDisconnect
            })
            .map(|v| v.net_id)
            .collect();
        veh_ids.retain(|&id| self.delete_vehicle(id));
        veh_ids
    }

    /// Deletes any vehicles, `ServerPed`s, or `WorldProp`s owned by `disconnected` whose
    /// orphan mode is [`EntityOrphanMode::DeleteOnOwnerDisconnect`]. Returns the deleted IDs.
    pub fn prune_orphaned_on_disconnect(&mut self, disconnected: PlayerId) -> Vec<NetEntityId> {
        let mut deleted = self.prune_orphaned_vehicles_on_disconnect(disconnected);

        let ped_ids: Vec<NetEntityId> = self
            .peds
            .keys()
            .copied()
            .filter(|id| {
                self.leases.get(id).is_some_and(|l| l.owner == disconnected)
                    && self.orphan_mode_of(*id) == EntityOrphanMode::DeleteOnOwnerDisconnect
            })
            .collect();
        for net_id in ped_ids {
            if self.delete_server_ped(net_id).is_some() {
                deleted.push(net_id);
            }
        }

        let prop_ids: Vec<NetEntityId> = self
            .props
            .keys()
            .copied()
            .filter(|id| {
                self.leases.get(id).is_some_and(|l| l.owner == disconnected)
                    && self.orphan_mode_of(*id) == EntityOrphanMode::DeleteOnOwnerDisconnect
            })
            .collect();
        for net_id in prop_ids {
            if self.delete_world_prop(net_id).is_some() {
                deleted.push(net_id);
            }
        }

        deleted
    }

    /// Returns the number of active server-authoritative `WorldProp`s.
    #[inline]
    pub fn world_prop_count(&self) -> usize {
        self.props.len()
    }

    /// Returns a read-only reference to a tracked `WorldProp` by `net_id`.
    pub fn world_prop(&self, net_id: NetEntityId) -> Option<&WorldProp> {
        self.props.get(&net_id)
    }

    /// Iterates over all tracked `WorldProp`s in deterministic `NetEntityId` order.
    pub fn world_props(&self) -> impl Iterator<Item = &WorldProp> {
        self.props.values()
    }

    /// Counts `WorldProp`s in `bucket` within [`ONESYNC_ZONE_RADIUS_M`] (160 m) of `pos`.
    pub fn count_world_props_in_zone(&self, pos: [f32; 3], bucket: u32) -> usize {
        let r_sq = ONESYNC_ZONE_RADIUS_M * ONESYNC_ZONE_RADIUS_M;
        self.props
            .values()
            .filter(|p| p.routing_bucket == bucket && dist_3d_sq(p.pos, pos) <= r_sq)
            .count()
    }

    /// Loads a SQLite-persisted `WorldProp` on server boot (marked `persist = true`).
    #[allow(clippy::too_many_arguments)]
    pub fn load_persisted_prop(
        &mut self,
        net_id: NetEntityId,
        model: u64,
        pos: [f32; 3],
        rot_quat: [f32; 4],
        routing_bucket: u32,
        frozen: bool,
        owner_resource: String,
        meta_json: String,
    ) -> Option<&WorldProp> {
        if !net_id.is_valid()
            || model == 0
            || !pos.iter().all(|c| c.is_finite())
            || self.props.len() >= self.caps.max_props
            || self.props.contains_key(&net_id)
            || self.peds.contains_key(&net_id)
            || self.find_idx(net_id).is_ok()
        {
            return None;
        }
        let heading = 2.0 * rot_quat[2].atan2(rot_quat[3]);
        let prop = WorldProp {
            net_id,
            model,
            pos,
            rot_quat,
            heading: if heading.is_finite() { heading } else { 0.0 },
            routing_bucket,
            frozen,
            owner_resource,
            meta_json,
            persist: true,
        };
        if routing_bucket != DEFAULT_ROUTING_BUCKET {
            self.buckets.insert(net_id, routing_bucket);
        }
        self.props.insert(net_id, prop);
        self.init_lease(net_id, PlayerId::NONE);
        self.props.get(&net_id)
    }

    /// Spawns a server-authoritative `WorldProp`, enforcing global [`MAX_WORLD_PROPS`] (512) and
    /// per-160 m-zone [`MAX_WORLD_PROPS_PER_ZONE`] (64) caps scoped by routing bucket.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_world_prop(
        &mut self,
        requested_id: NetEntityId,
        model: u64,
        pos: [f32; 3],
        heading: f32,
        routing_bucket: u32,
        frozen: bool,
        owner_resource: String,
        meta_json: String,
        persist: bool,
        next_entity_id: &mut u32,
    ) -> Option<WorldProp> {
        if model == 0
            || !pos.iter().all(|c| c.is_finite())
            || !heading.is_finite()
            || self.props.len() >= self.caps.max_props
        {
            return None;
        }
        if self.count_world_props_in_zone(pos, routing_bucket) >= MAX_WORLD_PROPS_PER_ZONE {
            return None;
        }
        let net_id = if requested_id.is_valid()
            && (requested_id.raw() & ENTITY_SCOPE_RESERVED_BIT) == 0
            && !self.props.contains_key(&requested_id)
            && !self.peds.contains_key(&requested_id)
            && self.find_idx(requested_id).is_err()
        {
            *next_entity_id = advance_entity_id((*next_entity_id).max(requested_id.raw()));
            requested_id
        } else {
            loop {
                let raw = (*next_entity_id & !ENTITY_SCOPE_RESERVED_BIT).max(1);
                let id = NetEntityId(raw);
                *next_entity_id = advance_entity_id(raw);
                if !self.props.contains_key(&id)
                    && !self.peds.contains_key(&id)
                    && self.find_idx(id).is_err()
                {
                    break id;
                }
            }
        };
        let (sin_h, cos_h) = (heading * 0.5).sin_cos();
        let prop = WorldProp {
            net_id,
            model,
            pos,
            rot_quat: [0.0, 0.0, sin_h, cos_h],
            heading,
            routing_bucket,
            frozen,
            owner_resource,
            meta_json,
            persist,
        };
        if routing_bucket != DEFAULT_ROUTING_BUCKET {
            self.buckets.insert(net_id, routing_bucket);
        }
        self.props.insert(net_id, prop.clone());
        self.init_lease(net_id, PlayerId::NONE);
        Some(prop)
    }

    /// Removes a server-authoritative `WorldProp` by `net_id`. Returns the removed prop if found.
    pub fn delete_world_prop(&mut self, net_id: NetEntityId) -> Option<WorldProp> {
        let removed = self.props.remove(&net_id)?;
        self.buckets.remove(&net_id);
        self.orphan_modes.remove(&net_id);
        self.leases.remove(&net_id);
        Some(removed)
    }

    /// Returns the number of active server-authoritative `ServerPed`s.
    #[inline]
    pub fn server_ped_count(&self) -> usize {
        self.peds.len()
    }

    /// Returns a read-only reference to a tracked `ServerPed` by `net_id`.
    pub fn server_ped(&self, net_id: NetEntityId) -> Option<&ServerPed> {
        self.peds.get(&net_id)
    }

    /// Mutable access to a tracked `ServerPed` (health, damage and death state).
    pub fn server_ped_mut(&mut self, net_id: NetEntityId) -> Option<&mut ServerPed> {
        self.peds.get_mut(&net_id)
    }

    /// Iterates over all tracked `ServerPed`s in deterministic `NetEntityId` order.
    pub fn server_peds(&self) -> impl Iterator<Item = &ServerPed> {
        self.peds.values()
    }

    /// Counts `ServerPed`s in `bucket` within [`ONESYNC_ZONE_RADIUS_M`] (160 m) of `pos`.
    pub fn count_server_peds_in_zone(&self, pos: [f32; 3], bucket: u32) -> usize {
        let r_sq = ONESYNC_ZONE_RADIUS_M * ONESYNC_ZONE_RADIUS_M;
        self.peds
            .values()
            .filter(|p| p.routing_bucket == bucket && dist_3d_sq(p.pos, pos) <= r_sq)
            .count()
    }

    /// Spawns a server-authoritative `ServerPed`, enforcing global [`MAX_SERVER_PEDS`] (128) and
    /// per-160 m-zone [`MAX_SERVER_PEDS_PER_ZONE`] (16) caps scoped by routing bucket.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_server_ped(
        &mut self,
        requested_id: NetEntityId,
        model: u64,
        pos: [f32; 3],
        heading: f32,
        routing_bucket: u32,
        frozen: bool,
        invincible: bool,
        scenario: String,
        owner_resource: String,
        meta_json: String,
        next_entity_id: &mut u32,
    ) -> Option<ServerPed> {
        if model == 0
            || !pos.iter().all(|c| c.is_finite())
            || !heading.is_finite()
            || self.peds.len() >= self.caps.max_peds
        {
            return None;
        }
        if self.count_server_peds_in_zone(pos, routing_bucket) >= MAX_SERVER_PEDS_PER_ZONE {
            return None;
        }
        let net_id = if requested_id.is_valid()
            && (requested_id.raw() & ENTITY_SCOPE_RESERVED_BIT) == 0
            && !self.peds.contains_key(&requested_id)
            && !self.props.contains_key(&requested_id)
            && self.find_idx(requested_id).is_err()
        {
            *next_entity_id = advance_entity_id((*next_entity_id).max(requested_id.raw()));
            requested_id
        } else {
            loop {
                let raw = (*next_entity_id & !ENTITY_SCOPE_RESERVED_BIT).max(1);
                let id = NetEntityId(raw);
                *next_entity_id = advance_entity_id(raw);
                if !self.peds.contains_key(&id)
                    && !self.props.contains_key(&id)
                    && self.find_idx(id).is_err()
                {
                    break id;
                }
            }
        };
        let ped = ServerPed {
            net_id,
            model,
            pos,
            heading,
            routing_bucket,
            frozen,
            invincible,
            scenario,
            owner_resource,
            meta_json,
            health: SERVER_PED_DEFAULT_HEALTH,
            max_health: SERVER_PED_DEFAULT_HEALTH,
            dead: false,
            death_seconds: SERVER_PED_DEFAULT_DEATH_SECONDS,
            died_at_tick: None,
            damageable: false,
        };
        if routing_bucket != DEFAULT_ROUTING_BUCKET {
            self.buckets.insert(net_id, routing_bucket);
        }
        self.peds.insert(net_id, ped.clone());
        self.init_lease(net_id, PlayerId::NONE);
        Some(ped)
    }

    /// Removes a server-authoritative `ServerPed` by `net_id`. Returns the removed ped if found.
    pub fn delete_server_ped(&mut self, net_id: NetEntityId) -> Option<ServerPed> {
        let removed = self.peds.remove(&net_id)?;
        self.buckets.remove(&net_id);
        self.orphan_modes.remove(&net_id);
        self.leases.remove(&net_id);
        Some(removed)
    }

    /// Updates the current monotonic tick used to timestamp vehicle activity for idle GC.
    #[inline]
    pub fn set_current_tick(&mut self, tick: u64) {
        self.current_tick = tick;
        if !self.server_driven.is_empty() {
            self.server_driven
                .retain(|_, moved| moved.saturating_add(1) >= tick);
        }
    }

    /// `true` while the server drives `net_id` itself (moved this tick or the last).
    #[inline]
    pub fn is_server_driven(&self, net_id: NetEntityId) -> bool {
        self.server_driven
            .get(&net_id)
            .is_some_and(|moved| moved.saturating_add(1) >= self.current_tick)
    }

    /// Loads a SQLite-persisted parked vehicle on server boot as an unowned world entity
    /// (`PlayerId::NONE`) so any player can walk up, enter, and drive it after a relog or restart.
    pub fn load_persisted_vehicle(
        &mut self,
        net_id: NetEntityId,
        model: u64,
        pos: [f32; 3],
        rot_quat: [f32; 4],
        bucket: u32,
        locked: bool,
    ) {
        if !net_id.is_valid()
            || model == 0
            || self.vehicles.len() >= self.caps.max_vehicles
            || self.find_idx(net_id).is_ok()
        {
            return;
        }
        let flags = if locked { vehicle_flags::LOCKED } else { 0 };
        let state = VehicleState {
            net_id,
            owner: PlayerId::NONE,
            model,
            pos,
            rot_quat,
            vel: [0.0; 3],
            ang_vel: [0.0; 3],
            steer_angle: 0.0,
            flags,
            seat_occupants: Vec::new(),
            inputs: None,
        };
        let insert_at = self.find_idx(net_id).unwrap_or_else(|i| i);
        self.vehicles.insert(insert_at, state);
        self.last_active_tick.insert(net_id, self.current_tick);
        self.init_lease(net_id, PlayerId::NONE);
        if bucket != DEFAULT_ROUTING_BUCKET {
            self.buckets.insert(net_id, bucket);
        }
    }

    /// Spawns a server-originated authoritative vehicle (e.g. Lua `SpawnServerVehicle`) with an
    /// explicit `net_id` (falling back to `alloc_id` if already occupied or `NONE`).
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_server_vehicle(
        &mut self,
        requested_id: NetEntityId,
        model: u64,
        pos: [f32; 3],
        heading: f32,
        bucket: u32,
        flags: u16,
        next_vehicle_id: &mut u32,
    ) -> Option<NetEntityId> {
        if model == 0
            || !pos.iter().all(|c| c.is_finite())
            || !heading.is_finite()
            || self.vehicles.len() >= self.caps.max_vehicles
        {
            return None;
        }
        let net_id = if requested_id.is_valid()
            && (requested_id.raw() & ENTITY_SCOPE_RESERVED_BIT) == 0
            && self.find_idx(requested_id).is_err()
        {
            *next_vehicle_id = advance_entity_id((*next_vehicle_id).max(requested_id.raw()));
            requested_id
        } else {
            alloc_id(next_vehicle_id, &self.vehicles)
        };
        let (sin_h, cos_h) = (heading * 0.5).sin_cos();
        let state = VehicleState {
            net_id,
            owner: PlayerId::NONE,
            model,
            pos,
            rot_quat: [0.0, 0.0, sin_h, cos_h],
            vel: [0.0; 3],
            ang_vel: [0.0; 3],
            steer_angle: 0.0,
            flags,
            seat_occupants: Vec::new(),
            inputs: None,
        };
        let insert_at = self.find_idx(net_id).unwrap_or_else(|i| i);
        self.vehicles.insert(insert_at, state);
        self.last_active_tick.insert(net_id, self.current_tick);
        self.init_lease(net_id, PlayerId::NONE);
        if bucket != DEFAULT_ROUTING_BUCKET {
            self.buckets.insert(net_id, bucket);
        }
        Some(net_id)
    }

    // A nonzero ID can still arrive on either pose stream after a script removes
    // the car. Remember one full table of deletions, without keeping the cars.
    fn retire_vehicle_at(&mut self, idx: usize) {
        let net_id = self.vehicles.remove(idx).net_id;
        while self.retired_vehicles.len() >= self.caps.max_vehicles {
            self.retired_vehicles.pop_front();
        }
        self.retired_vehicles.push_back(net_id);
        self.buckets.remove(&net_id);
        self.orphan_modes.remove(&net_id);
        self.leases.remove(&net_id);
        self.last_active_tick.remove(&net_id);
    }

    /// Only consulted for untracked IDs. Live IDs always take precedence.
    pub(crate) fn recently_retired(&self, net_id: NetEntityId) -> bool {
        net_id.is_valid() && self.retired_vehicles.contains(&net_id)
    }

    /// Removes an authoritative vehicle and cleanly releases all seat reservations inside it.
    pub fn delete_vehicle(&mut self, net_id: NetEntityId) -> bool {
        let Ok(idx) = self.find_idx(net_id) else {
            return false;
        };
        self.retire_vehicle_at(idx);
        let seated: Vec<(i8, PlayerId)> = self
            .seat_occupants
            .iter()
            .filter_map(|(&(vid, seat), &pid)| (vid == net_id).then_some((seat, pid)))
            .collect();
        for (seat, pid) in seated {
            self.seat_occupants.remove(&(net_id, seat));
            if self.player_seat.get(&pid) == Some(&(net_id, seat)) {
                self.player_seat.remove(&pid);
            }
        }
        true
    }

    /// Counts authoritative vehicles in `bucket` within `radius_m` meters of `pos`.
    pub fn count_nearby_in_bucket(&self, pos: [f32; 3], bucket: u32, radius_m: f32) -> usize {
        let r_sq = radius_m * radius_m;
        self.vehicles
            .iter()
            .filter(|v| self.bucket_of(v.net_id) == bucket && dist_3d_sq(v.pos, pos) <= r_sq)
            .count()
    }

    /// Promotes an ambient street vehicle reported by the zone's OneSync population owner into a
    /// server-authoritative unowned (`PlayerId::NONE`) vehicle, deduplicating overlaps and capping
    /// per-zone density.
    pub fn promote_ambient_vehicle(
        &mut self,
        bucket: u32,
        mut state: VehicleState,
        next_vehicle_id: &mut u32,
    ) -> Option<NetEntityId> {
        if state.model == 0
            || !state.pos.iter().all(|c| c.is_finite())
            || self.vehicles.len() >= self.caps.max_ambient_promote_table_fill()
        {
            return None;
        }
        let dedup_sq = AMBIENT_PROMOTE_DEDUP_DIST_M * AMBIENT_PROMOTE_DEDUP_DIST_M;
        let zone_sq = ONESYNC_ZONE_RADIUS_M * ONESYNC_ZONE_RADIUS_M;
        let mut zone_count = 0usize;
        for existing in &self.vehicles {
            if self.bucket_of(existing.net_id) != bucket {
                continue;
            }
            let d2 = dist_3d_sq(existing.pos, state.pos);
            if d2 <= dedup_sq {
                return None;
            }
            if d2 <= zone_sq {
                zone_count += 1;
            }
        }
        if zone_count >= MAX_AMBIENT_VEHICLES_PER_ZONE {
            return None;
        }
        let net_id = alloc_id(next_vehicle_id, &self.vehicles);
        state.net_id = net_id;
        state.owner = PlayerId::NONE;
        state.flags &= !VEHICLE_FLAG_AMBIENT_PROMOTE;
        state.seat_occupants.clear();
        let insert_at = self.find_idx(net_id).unwrap_or_else(|i| i);
        self.vehicles.insert(insert_at, state);
        self.last_active_tick.insert(net_id, self.current_tick);
        self.init_lease(net_id, PlayerId::NONE);
        if bucket != DEFAULT_ROUTING_BUCKET {
            self.buckets.insert(net_id, bucket);
        }
        Some(net_id)
    }

    /// Evicts unoccupied vehicles whose last activity is older than `idle_ttl_ticks` ticks,
    /// freeing slots so cumulative spawns never permanently exhaust `MAX_AUTHORITATIVE_VEHICLES`.
    pub fn gc_idle_unoccupied(&mut self, now_tick: u64, idle_ttl_ticks: u64) -> Vec<NetEntityId> {
        self.gc_idle_unoccupied_with_observers(now_tick, idle_ttl_ticks, &[], 0.0)
    }

    /// Observer-aware idle vehicle GC: evicts unoccupied vehicles older than `idle_ttl_ticks`
    /// ONLY when no same-bucket player is within `protect_radius_m` (preventing parked cars from
    /// despawning in front of active players). Observed vehicles refresh `last_active_tick`.
    pub fn gc_idle_unoccupied_with_observers(
        &mut self,
        now_tick: u64,
        idle_ttl_ticks: u64,
        observers: &[(PlayerId, [f32; 3], u32)],
        protect_radius_m: f32,
    ) -> Vec<NetEntityId> {
        self.current_tick = now_tick;
        let protect_r_sq = if protect_radius_m > 0.0 && protect_radius_m.is_finite() {
            protect_radius_m * protect_radius_m
        } else {
            0.0
        };
        let mut evicted = Vec::new();
        let mut idx = 0usize;
        while idx < self.vehicles.len() {
            let net_id = self.vehicles[idx].net_id;
            let occupied = !self.vehicles[idx].seat_occupants.is_empty()
                || self.seat_occupants.keys().any(|&(vid, _)| vid == net_id);
            let last_tick = self.last_active_tick.get(&net_id).copied().unwrap_or(0);
            let keep = self.orphan_mode_of(net_id) == EntityOrphanMode::KeepEntity;
            if !occupied && !keep && now_tick.saturating_sub(last_tick) >= idle_ttl_ticks {
                if protect_r_sq > 0.0 {
                    let veh_pos = self.vehicles[idx].pos;
                    let veh_bucket = self.bucket_of(net_id);
                    let observer_nearby = observers.iter().any(|&(pid, ppos, pbucket)| {
                        pid.is_valid()
                            && pbucket == veh_bucket
                            && dist_3d_sq(ppos, veh_pos) <= protect_r_sq
                    });
                    if observer_nearby {
                        self.last_active_tick.insert(net_id, now_tick);
                        idx += 1;
                        continue;
                    }
                }
                self.retire_vehicle_at(idx);
                evicted.push(net_id);
            } else {
                idx += 1;
            }
        }
        evicted
    }

    /// Ensures a tracked authoritative vehicle exists for `owner` driving `model` in `bucket`,
    /// unifying driver `StateSnapshot.veh_net_id` and `VehicleSnapshot.net_id` under ONE ID!
    pub fn ensure_driver_vehicle(
        &mut self,
        owner: PlayerId,
        bucket: u32,
        model: u64,
        pos: [f32; 3],
        heading: f32,
        next_vehicle_id: &mut u32,
    ) -> Result<NetEntityId, VehicleAuthError> {
        if let Some((existing_id, seat)) = self.player_seat.get(&owner).copied()
            && seat == DRIVER_SEAT_IDX
            && let Ok(idx) = self.find_idx(existing_id)
            && self.vehicles[idx].model == model
            && self.bucket_of(existing_id) == bucket
        {
            self.vehicles[idx].pos = pos;
            self.vehicles[idx].owner = owner;
            self.last_active_tick.insert(existing_id, self.current_tick);
            return Ok(existing_id);
        }

        // A vehicle update can arrive before the first driver pose. Reuse
        // that car, never a distant parked car with the same model.
        let candidates = self.vehicles.iter().filter(|v| {
            v.owner == owner
                && self.bucket_of(v.net_id) == bucket
                && self
                    .seat_occupant(v.net_id, DRIVER_SEAT_IDX)
                    .is_none_or(|d| d == owner)
        });
        if let Some(existing_id) =
            americasm_proto::sync::nearest_owned_vehicle(candidates, owner, model, pos)
        {
            let _ = self.try_reserve_seat(owner, existing_id, DRIVER_SEAT_IDX);
            if let Ok(idx) = self.find_idx(existing_id) {
                self.vehicles[idx].pos = pos;
            }
            self.last_active_tick.insert(existing_id, self.current_tick);
            return Ok(existing_id);
        }

        let (sin_h, cos_h) = (heading * 0.5).sin_cos();
        let state = VehicleState {
            net_id: NetEntityId::NONE,
            owner,
            model,
            pos,
            rot_quat: [0.0, 0.0, sin_h, cos_h],
            ..VehicleState::default()
        };
        let (net_id, _) =
            self.register_or_update_in_bucket(owner, bucket, state, next_vehicle_id)?;
        let _ = self.try_reserve_seat(owner, net_id, DRIVER_SEAT_IDX);
        Ok(net_id)
    }

    /// Returns the authoritative occupant of `(net_id, seat_idx)`, if any.
    #[inline]
    pub fn seat_occupant(&self, net_id: NetEntityId, seat_idx: i8) -> Option<PlayerId> {
        self.seat_occupants.get(&(net_id, seat_idx)).copied()
    }

    /// Returns the `(vehicle_net_id, seat_idx)` currently reserved for `player_id`, if any.
    #[inline]
    pub fn player_seat(&self, player_id: PlayerId) -> Option<(NetEntityId, i8)> {
        self.player_seat.get(&player_id).copied()
    }

    /// Returns `true` when `player_id` currently holds a reserved passenger seat (`seat_idx > 0`).
    #[inline]
    pub fn is_seated_passenger(&self, player_id: PlayerId) -> bool {
        self.player_seat
            .get(&player_id)
            .is_some_and(|&(_, seat)| seat > DRIVER_SEAT_IDX)
    }

    /// Security-checked seat reservation enforcing vehicle existence, matching routing bucket,
    /// and 3D proximity (`<= MAX_SEAT_INTERACT_DIST_M` = 15 m) so a remote or cross-bucket client
    /// can never hijack seats or bypass anticheat via arbitrary `veh_net_id`.
    pub fn try_reserve_seat_checked(
        &mut self,
        player_id: PlayerId,
        player_bucket: u32,
        player_pos: [f32; 3],
        net_id: NetEntityId,
        seat_idx: i8,
    ) -> Result<Option<OwnershipTransfer>, PlayerId> {
        let Ok(idx) = self.find_idx(net_id) else {
            return Err(PlayerId::NONE);
        };
        if self.bucket_of(net_id) != player_bucket {
            return Err(self.vehicles[idx].owner);
        }
        // If the player is already seated in THIS exact vehicle, allow seat updates without re-checking entry distance.
        let already_in_vehicle = self
            .player_seat
            .get(&player_id)
            .is_some_and(|&(vid, _)| vid == net_id);
        if !already_in_vehicle {
            let vpos = self.vehicles[idx].pos;
            let dx = player_pos[0] - vpos[0];
            let dy = player_pos[1] - vpos[1];
            let dz = player_pos[2] - vpos[2];
            let d_sq = dx * dx + dy * dy + dz * dz;
            if !d_sq.is_finite() || d_sq > MAX_SEAT_INTERACT_DIST_M * MAX_SEAT_INTERACT_DIST_M {
                return Err(self.vehicles[idx].owner);
            }
        }
        self.try_reserve_seat(player_id, net_id, seat_idx)
    }

    /// Attempts to exclusively reserve `(net_id, seat_idx)` for `player_id`.
    ///
    /// - Rejects with `Err(existing_occupant)` if another player already holds `(net_id, seat_idx)`.
    /// - Cleanly releases any prior seat held by `player_id`.
    /// - When reserving the driver seat (`seat_idx == 0`) on a tracked vehicle whose current owner
    ///   differs from `player_id`, migrates ownership cleanly and returns `Ok(Some(transfer))`.
    pub fn try_reserve_seat(
        &mut self,
        player_id: PlayerId,
        net_id: NetEntityId,
        seat_idx: i8,
    ) -> Result<Option<OwnershipTransfer>, PlayerId> {
        if !player_id.is_valid()
            || !net_id.is_valid()
            || !(DRIVER_SEAT_IDX..=MAX_VEHICLE_SEAT_IDX).contains(&seat_idx)
        {
            return Err(PlayerId::NONE);
        }
        let seat = (net_id, seat_idx);
        let occupant = self.seat_occupants.get(&seat).copied();
        if let Some(other) = occupant
            && other != player_id
        {
            return Err(other);
        }

        // Every player pose renews the claim. Rebuild only when the seat
        // changes, while still refreshing activity and checking ownership.
        let previous = self.player_seat.get(&player_id).copied();
        if previous != Some(seat) || occupant.is_none() {
            if let Some(old) = previous
                && self.seat_occupants.get(&old) == Some(&player_id)
            {
                self.seat_occupants.remove(&old);
                if old.0 != net_id {
                    self.sync_vehicle_seat_list(old.0);
                }
            }
            self.seat_occupants.insert(seat, player_id);
            self.player_seat.insert(player_id, seat);
            self.sync_vehicle_seat_list(net_id);
        }
        self.last_active_tick.insert(net_id, self.current_tick);

        if seat_idx == DRIVER_SEAT_IDX
            && let Ok(idx) = self.find_idx(net_id)
        {
            let old_owner = self.vehicles[idx].owner;
            if old_owner != player_id {
                self.vehicles[idx].owner = player_id;
                self.bump_lease(net_id, player_id);
                return Ok(Some(OwnershipTransfer {
                    net_id,
                    old_owner,
                    new_owner: player_id,
                    reason: "driver_seat_handoff".to_owned(),
                }));
            }
        }
        Ok(None)
    }

    /// Cleanly releases any seat held by `player_id` (e.g. on vehicle exit or disconnect).
    pub fn release_player_seat(&mut self, player_id: PlayerId) -> Option<(NetEntityId, i8)> {
        let (net_id, seat_idx) = self.player_seat.remove(&player_id)?;
        if self.seat_occupants.get(&(net_id, seat_idx)) == Some(&player_id) {
            self.seat_occupants.remove(&(net_id, seat_idx));
        }
        // Refresh idle-GC timestamp on exit so a vehicle occupied for a long stretch is never
        // evicted immediately when the occupant steps out.
        if let Ok(idx) = self.find_idx(net_id) {
            self.last_active_tick.insert(net_id, self.current_tick);
            // Clear residual velocity when the driver vacates seat 0 so a lost or
            // UDP-reordered Park packet cannot strand a driverless vehicle moving.
            if seat_idx == DRIVER_SEAT_IDX {
                self.vehicles[idx].vel = [0.0; 3];
                self.vehicles[idx].ang_vel = [0.0; 3];
            }
        }
        self.sync_vehicle_seat_list(net_id);
        Some((net_id, seat_idx))
    }

    fn sync_vehicle_seat_list(&mut self, net_id: NetEntityId) {
        let Ok(idx) = self.find_idx(net_id) else {
            return;
        };
        let mut seats: Vec<(i8, PlayerId)> = self
            .seat_occupants
            .iter()
            .filter_map(|(&(vid, seat), &pid)| (vid == net_id).then_some((seat, pid)))
            .collect();
        seats.sort_by_key(|&(seat, _)| seat);
        self.vehicles[idx].seat_occupants = seats;
    }

    /// Returns the routing bucket of `net_id` (`0` default if unset).
    #[inline]
    pub fn bucket_of(&self, net_id: NetEntityId) -> u32 {
        self.buckets
            .get(&net_id)
            .copied()
            .unwrap_or(DEFAULT_ROUTING_BUCKET)
    }

    /// Assigns `net_id` to `bucket`. Returns `true` if `net_id` is a tracked vehicle or world prop.
    pub fn set_entity_bucket(&mut self, net_id: NetEntityId, bucket: u32) -> bool {
        self.apply_bucket_moves([RoutingBucketOp::Entity(net_id, bucket)])
            .entities
            .contains_key(&net_id)
    }

    /// Final destinations decide seat continuity. Preserve a whole vehicle
    /// transfer even when the script queues the player move first.
    pub(crate) fn apply_bucket_moves(
        &mut self,
        ops: impl IntoIterator<Item = RoutingBucketOp>,
    ) -> BucketChanges {
        let mut moves = BucketChanges::default();
        for op in ops {
            match op {
                RoutingBucketOp::Player(pid, bucket) => {
                    moves.players.insert(pid, bucket);
                }
                RoutingBucketOp::Entity(id, bucket) => {
                    moves.entities.insert(id, bucket);
                }
            }
        }
        for (&pid, &(car, _)) in &self.player_seat {
            let from = self.bucket_of(car);
            let player_to = moves.players.get(&pid).copied().unwrap_or(from);
            let car_to = moves.entities.get(&car).copied().unwrap_or(from);
            if player_to != car_to {
                moves.detached.push((pid, car));
            }
        }
        for &(pid, _) in &moves.detached {
            self.release_player_seat(pid);
        }
        moves
            .entities
            .retain(|&id, bucket| self.move_entity_bucket(id, *bucket));
        moves
    }

    fn move_entity_bucket(&mut self, net_id: NetEntityId, bucket: u32) -> bool {
        let is_veh = self.find_idx(net_id).is_ok();
        let is_prop = if let Some(prop) = self.props.get_mut(&net_id) {
            prop.routing_bucket = bucket;
            true
        } else {
            false
        };
        if !is_veh && !is_prop {
            return false;
        }
        if bucket == DEFAULT_ROUTING_BUCKET {
            self.buckets.remove(&net_id);
        } else {
            self.buckets.insert(net_id, bucket);
        }
        true
    }

    #[inline]
    fn find_idx(&self, net_id: NetEntityId) -> Result<usize, usize> {
        self.vehicles.binary_search_by_key(&net_id, |v| v.net_id)
    }

    #[inline]
    pub fn owner_of(&self, net_id: NetEntityId) -> Option<PlayerId> {
        self.find_idx(net_id).ok().map(|i| self.vehicles[i].owner)
    }

    /// Counts how many authoritative vehicles are currently owned by `owner`.
    #[inline]
    pub fn owned_count(&self, owner: PlayerId) -> usize {
        self.vehicles.iter().filter(|v| v.owner == owner).count()
    }

    /// Makes room under the per-player quota: returns `true` when `owner` is below it, or when an
    /// empty vehicle that was handed to `owner` by migration/auto-claim (lease epoch > 1, i.e. not
    /// created by them) could be released back to unowned. Self-created vehicles never count as
    /// releasable, so the quota still bounds what a player can spawn.
    fn make_room_for_owner(&mut self, owner: PlayerId) -> bool {
        if self.owned_count(owner) < MAX_VEHICLES_PER_PLAYER {
            return true;
        }
        let claimed = self.vehicles.iter().position(|v| {
            v.owner == owner
                && v.seat_occupants.is_empty()
                && self
                    .leases
                    .get(&v.net_id)
                    .is_some_and(|l| l.owner_epoch > 1)
        });
        let Some(i) = claimed else {
            return false;
        };
        let net_id = self.vehicles[i].net_id;
        self.vehicles[i].owner = PlayerId::NONE;
        self.bump_lease(net_id, PlayerId::NONE);
        true
    }

    /// Every vehicle the server tracks.
    pub fn vehicles(&self) -> impl Iterator<Item = &VehicleState> {
        self.vehicles.iter()
    }

    #[inline]
    pub fn vehicle(&self, net_id: NetEntityId) -> Option<&VehicleState> {
        self.find_idx(net_id).ok().map(|i| &self.vehicles[i])
    }

    /// Sets the whole motion state of a vehicle the server itself drives (a driving bot's car)
    /// for this tick: position, rotation and both velocities together, so observers get a pose
    /// that agrees with its velocity. `false` when `net_id` is unknown.
    pub fn set_server_driven_motion(
        &mut self,
        net_id: NetEntityId,
        pos: [f32; 3],
        rot_quat: [f32; 4],
        vel: [f32; 3],
        ang_vel: [f32; 3],
        steer_angle: f32,
    ) -> bool {
        let Ok(idx) = self.find_idx(net_id) else {
            return false;
        };
        let v = &mut self.vehicles[idx];
        v.pos = pos;
        v.rot_quat = rot_quat;
        v.vel = vel;
        v.ang_vel = ang_vel;
        v.steer_angle = steer_angle;
        v.inputs = None;
        self.last_active_tick.insert(net_id, self.current_tick);
        self.server_driven.insert(net_id, self.current_tick);
        true
    }

    /// Zero-copy contiguous slice of all authoritative vehicles sorted by `NetEntityId`.
    #[inline]
    pub fn vehicles_slice(&self) -> &[VehicleState] {
        &self.vehicles
    }

    pub fn snapshot_vehicles(&self) -> Vec<VehicleState> {
        self.vehicles.clone()
    }

    /// Registers a new vehicle entity or applies an owner-verified 6-DOF state update in `DEFAULT_ROUTING_BUCKET`.
    pub fn register_or_update(
        &mut self,
        sender: PlayerId,
        state: VehicleState,
        next_vehicle_id: &mut u32,
    ) -> Result<(NetEntityId, bool), VehicleAuthError> {
        self.register_or_update_in_bucket(sender, DEFAULT_ROUTING_BUCKET, state, next_vehicle_id)
    }

    /// Registers a new vehicle entity (inheriting `sender_bucket`) or applies an owner-verified
    /// 6-DOF update with unowned-adoption proximity checks and vehicle delta-speed validation.
    pub fn register_or_update_checked(
        &mut self,
        sender: PlayerId,
        sender_bucket: u32,
        sender_pos: Option<[f32; 3]>,
        mut state: VehicleState,
        dt_s: f32,
        next_vehicle_id: &mut u32,
    ) -> Result<(NetEntityId, bool), VehicleAuthError> {
        if state.net_id.is_valid()
            && let Ok(idx) = self.find_idx(state.net_id)
        {
            let net_id = state.net_id;
            let veh_bucket = self.bucket_of(net_id);
            let existing_owner = self.vehicles[idx].owner;
            if veh_bucket != sender_bucket {
                return Err(VehicleAuthError::NotOwner(existing_owner));
            }
            // Non-driver passengers (`seat_idx > 0`) MUST NEVER override vehicle transforms,
            // even if they previously owned the vehicle before moving into a passenger seat!
            if self
                .player_seat
                .get(&sender)
                .is_some_and(|&(vid, seat)| vid == net_id && seat > DRIVER_SEAT_IDX)
            {
                return Err(VehicleAuthError::NotOwner(
                    self.seat_occupant(net_id, DRIVER_SEAT_IDX)
                        .unwrap_or(existing_owner),
                ));
            }
            // If another player holds the authoritative driver seat (`seat_idx == 0`), reject.
            if let Some(driver) = self.seat_occupant(net_id, DRIVER_SEAT_IDX)
                && driver != sender
            {
                return Err(VehicleAuthError::NotOwner(driver));
            }
            if existing_owner.is_valid() && existing_owner != sender {
                let sender_is_driver = self.seat_occupant(net_id, DRIVER_SEAT_IDX) == Some(sender);
                if !sender_is_driver {
                    return Err(VehicleAuthError::NotOwner(existing_owner));
                }
            } else if !existing_owner.is_valid() {
                // Adopting an unowned vehicle requires proximity <= 15 m!
                let Some(ppos) = sender_pos else {
                    return Err(VehicleAuthError::NotOwner(PlayerId::NONE));
                };
                let vpos = self.vehicles[idx].pos;
                let d_sq = (ppos[0] - vpos[0]).powi(2)
                    + (ppos[1] - vpos[1]).powi(2)
                    + (ppos[2] - vpos[2]).powi(2);
                if !d_sq.is_finite() || d_sq > MAX_SEAT_INTERACT_DIST_M * MAX_SEAT_INTERACT_DIST_M {
                    return Err(VehicleAuthError::NotOwner(PlayerId::NONE));
                }
                // Adoption counts against the per-player quota like a new spawn (the seated
                // driver of this vehicle is exempt). Silent drop, not a strike.
                if self.seat_occupant(net_id, DRIVER_SEAT_IDX) != Some(sender)
                    && self.owned_count(sender) >= MAX_VEHICLES_PER_PLAYER
                {
                    return Err(VehicleAuthError::NotOwner(PlayerId::NONE));
                }
            }

            // A tracked net_id keeps its model (wsync-02): a model change makes every client
            // destroy and respawn the vehicle, including under seated passengers.
            if state.model != self.vehicles[idx].model {
                return Err(VehicleAuthError::NotOwner(existing_owner));
            }
            // Delta-speed / teleport check on existing tracked vehicle.
            let prev_pos = self.vehicles[idx].pos;
            let dx = state.pos[0] - prev_pos[0];
            let dy = state.pos[1] - prev_pos[1];
            let dz = state.pos[2] - prev_pos[2];
            let dist_sq = dx * dx + dy * dy + dz * dz;
            let max_step = crate::security::JITTER_ALLOWANCE_M
                + crate::security::MAX_VEHICLE_SPEED_MPS * dt_s.clamp(0.05, 5.0);
            if !dist_sq.is_finite() || dist_sq > max_step * max_step {
                return Err(VehicleAuthError::ImpossibleTeleport { prev_pos });
            }

            state.owner = sender;
            state.seat_occupants = std::mem::take(&mut self.vehicles[idx].seat_occupants);
            self.vehicles[idx] = state;
            if existing_owner != sender {
                self.bump_lease(net_id, sender);
            }
            self.last_active_tick.insert(net_id, self.current_tick);
            return Ok((net_id, false));
        }

        self.register_or_update_in_bucket(sender, sender_bucket, state, next_vehicle_id)
    }

    /// Registers a new vehicle entity (inheriting `sender_bucket`) or applies an owner-verified 6-DOF update.
    pub fn register_or_update_in_bucket(
        &mut self,
        sender: PlayerId,
        sender_bucket: u32,
        mut state: VehicleState,
        next_vehicle_id: &mut u32,
    ) -> Result<(NetEntityId, bool), VehicleAuthError> {
        if !state.net_id.is_valid() {
            if self.vehicles.len() >= self.caps.max_vehicles {
                return Err(VehicleAuthError::CapacityReached);
            }
            if !self.make_room_for_owner(sender) {
                return Err(VehicleAuthError::OwnerQuotaReached);
            }
            let net_id = alloc_id(next_vehicle_id, &self.vehicles);
            state.net_id = net_id;
            state.owner = sender;
            state.seat_occupants.clear();
            let insert_at = self.find_idx(net_id).unwrap_or_else(|i| i);
            self.vehicles.insert(insert_at, state);
            self.last_active_tick.insert(net_id, self.current_tick);
            self.init_lease(net_id, sender);
            if sender_bucket != DEFAULT_ROUTING_BUCKET {
                self.buckets.insert(net_id, sender_bucket);
            }
            return Ok((net_id, true));
        }

        let net_id = state.net_id;
        match self.find_idx(net_id) {
            Ok(idx) => {
                let veh_bucket = self.bucket_of(net_id);
                let existing_owner = self.vehicles[idx].owner;
                // Strict cross-bucket isolation: never allow a peer in another bucket to hijack or mutate!
                if veh_bucket != sender_bucket {
                    return Err(VehicleAuthError::NotOwner(existing_owner));
                }
                if self
                    .player_seat
                    .get(&sender)
                    .is_some_and(|&(vid, seat)| vid == net_id && seat > DRIVER_SEAT_IDX)
                {
                    return Err(VehicleAuthError::NotOwner(
                        self.seat_occupant(net_id, DRIVER_SEAT_IDX)
                            .unwrap_or(existing_owner),
                    ));
                }
                if let Some(driver) = self.seat_occupant(net_id, DRIVER_SEAT_IDX)
                    && driver != sender
                {
                    return Err(VehicleAuthError::NotOwner(driver));
                }
                if existing_owner.is_valid() && existing_owner != sender {
                    // Permit clean driver takeover ONLY when sender holds seat 0 (and old owner is not in seat 0).
                    let sender_is_driver =
                        self.seat_occupant(net_id, DRIVER_SEAT_IDX) == Some(sender);
                    if !sender_is_driver {
                        return Err(VehicleAuthError::NotOwner(existing_owner));
                    }
                }
                // A tracked net_id keeps its model (wsync-02).
                if state.model != self.vehicles[idx].model {
                    return Err(VehicleAuthError::NotOwner(existing_owner));
                }
                state.owner = sender;
                // Preserve server-authoritative seat reservations rather than trusting client vec.
                state.seat_occupants = std::mem::take(&mut self.vehicles[idx].seat_occupants);
                self.vehicles[idx] = state;
                if existing_owner != sender {
                    self.bump_lease(net_id, sender);
                }
                self.last_active_tick.insert(net_id, self.current_tick);
                Ok((net_id, false))
            }
            Err(_) => {
                // Unknown client-chosen `net_id`: allocate strictly server-side so a malicious client
                // can NEVER bump `next_vehicle_id` to `u32::MAX` or spoof arbitrary IDs!
                if self.vehicles.len() >= self.caps.max_vehicles {
                    return Err(VehicleAuthError::CapacityReached);
                }
                if !self.make_room_for_owner(sender) {
                    return Err(VehicleAuthError::OwnerQuotaReached);
                }
                let server_id = alloc_id(next_vehicle_id, &self.vehicles);
                state.net_id = server_id;
                state.owner = sender;
                state.seat_occupants.clear();
                let insert_at = self.find_idx(server_id).unwrap_or_else(|i| i);
                self.vehicles.insert(insert_at, state);
                self.last_active_tick.insert(server_id, self.current_tick);
                self.init_lease(server_id, sender);
                self.sync_vehicle_seat_list(server_id);
                if sender_bucket != DEFAULT_ROUTING_BUCKET {
                    self.buckets.insert(server_id, sender_bucket);
                }
                Ok((server_id, true))
            }
        }
    }

    /// Migrates all entities owned by `disconnected` to the nearest remaining connected peer
    /// (assuming all peers are in `DEFAULT_ROUTING_BUCKET`).
    pub fn migrate_on_disconnect(
        &mut self,
        disconnected: PlayerId,
        candidates: &[(PlayerId, [f32; 3])],
    ) -> Vec<OwnershipTransfer> {
        let with_buckets: Vec<(PlayerId, [f32; 3], u32)> = candidates
            .iter()
            .map(|&(id, pos)| (id, pos, DEFAULT_ROUTING_BUCKET))
            .collect();
        self.migrate_on_disconnect_in_bucket(disconnected, &with_buckets)
    }

    /// Migrates all entities owned by `disconnected` strictly to the nearest remaining peer
    /// in the **same routing bucket** (or `PlayerId::NONE` if none exist in that bucket).
    pub fn migrate_on_disconnect_in_bucket(
        &mut self,
        disconnected: PlayerId,
        candidates: &[(PlayerId, [f32; 3], u32)],
    ) -> Vec<OwnershipTransfer> {
        self.migrate_on_disconnect_in_bucket_filtered(disconnected, candidates, |_, _| true)
    }

    /// Like [`Self::migrate_on_disconnect_in_bucket`], gating candidates through `can_own(pid, net_id)`.
    pub fn migrate_on_disconnect_in_bucket_filtered<F>(
        &mut self,
        disconnected: PlayerId,
        candidates: &[(PlayerId, [f32; 3], u32)],
        can_own: F,
    ) -> Vec<OwnershipTransfer>
    where
        F: Fn(PlayerId, NetEntityId) -> bool,
    {
        let _ = self.release_player_seat(disconnected);
        let _ = self.prune_orphaned_on_disconnect(disconnected);
        let mut owned_counts: HashMap<PlayerId, usize> = HashMap::new();
        for v in &self.vehicles {
            if v.owner.is_valid() && v.owner != disconnected {
                *owned_counts.entry(v.owner).or_insert(0) += 1;
            }
        }
        let mut transfers = Vec::new();
        for veh in &mut self.vehicles {
            veh.seat_occupants.retain(|&(_, pid)| pid != disconnected);
            if veh.owner != disconnected {
                continue;
            }
            let veh_bucket = self
                .buckets
                .get(&veh.net_id)
                .copied()
                .unwrap_or(DEFAULT_ROUTING_BUCKET);
            // Prefer a remaining seated passenger in the same bucket before falling back
            // to the nearest quota-eligible bystander.
            let passenger_candidate = veh.seat_occupants.iter().find_map(|&(_, pid)| {
                (pid != disconnected
                    && pid.is_valid()
                    && can_own(pid, veh.net_id)
                    && candidates
                        .iter()
                        .any(|&(id, _, b)| id == pid && b == veh_bucket))
                .then_some(pid)
            });
            let new_owner = if let Some(p) = passenger_candidate {
                *owned_counts.entry(p).or_insert(0) += 1;
                p
            } else if let Some((best_id, _)) = nearest_eligible_player_in_bucket_filtered(
                veh.pos,
                veh_bucket,
                disconnected,
                candidates,
                &owned_counts,
                |pid| can_own(pid, veh.net_id),
            ) {
                *owned_counts.entry(best_id).or_insert(0) += 1;
                best_id
            } else {
                PlayerId::NONE
            };
            veh.owner = new_owner;
            let next_epoch = self
                .leases
                .get(&veh.net_id)
                .map_or(1, |l| l.owner_epoch.saturating_add(1).max(1));
            self.leases.insert(
                veh.net_id,
                EntityOwnershipLease {
                    owner: new_owner,
                    owner_epoch: next_epoch,
                },
            );
            transfers.push(OwnershipTransfer {
                net_id: veh.net_id,
                old_owner: disconnected,
                new_owner,
                reason: "owner_disconnected".to_owned(),
            });
        }
        transfers
    }

    /// Bucket-aware distance & cross-bucket ownership migration. Allocation-free unless an
    /// unowned vehicle exists (then owned counts are gathered for the quota check).
    pub fn check_distance_migrations_in_bucket_into(
        &mut self,
        players: &[(PlayerId, [f32; 3], u32)],
        out: &mut Vec<OwnershipTransfer>,
    ) {
        out.clear();
        // Auto-claims must respect MAX_VEHICLES_PER_PLAYER, or placing unowned vehicles around a
        // player pushes them over quota and their own spawns get rejected and struck.
        let mut owned_counts: HashMap<PlayerId, usize> = HashMap::new();
        if self.vehicles.iter().any(|v| !v.owner.is_valid()) {
            for v in &self.vehicles {
                if v.owner.is_valid() {
                    *owned_counts.entry(v.owner).or_insert(0) += 1;
                }
            }
        }
        for veh in &mut self.vehicles {
            if self
                .server_driven
                .get(&veh.net_id)
                .is_some_and(|moved| moved.saturating_add(1) >= self.current_tick)
            {
                continue;
            }
            let veh_bucket = self
                .buckets
                .get(&veh.net_id)
                .copied()
                .unwrap_or(DEFAULT_ROUTING_BUCKET);
            let old_owner = veh.owner;
            if !old_owner.is_valid() {
                if let Some((best_id, best_dist_sq)) = nearest_eligible_player_in_bucket(
                    veh.pos,
                    veh_bucket,
                    PlayerId::NONE,
                    players,
                    &owned_counts,
                ) && best_dist_sq <= OWNERSHIP_MIGRATION_DISTANCE_SQ
                {
                    *owned_counts.entry(best_id).or_insert(0) += 1;
                    veh.owner = best_id;
                    self.last_active_tick.insert(veh.net_id, self.current_tick);
                    let next_epoch = self
                        .leases
                        .get(&veh.net_id)
                        .map_or(1, |l| l.owner_epoch.saturating_add(1).max(1));
                    self.leases.insert(
                        veh.net_id,
                        EntityOwnershipLease {
                            owner: best_id,
                            owner_epoch: next_epoch,
                        },
                    );
                    out.push(OwnershipTransfer {
                        net_id: veh.net_id,
                        old_owner,
                        new_owner: best_id,
                        reason: "claimed_unowned".to_owned(),
                    });
                }
                continue;
            }

            // If owner moved to a different routing bucket, treat distance as INFINITY so an
            // in-bucket peer takes ownership immediately (or unown if bucket is empty).
            let owner_in_bucket = players
                .iter()
                .find(|&&(id, _, b)| id == old_owner && b == veh_bucket);
            let owner_dist_sq =
                owner_in_bucket.map_or(f32::INFINITY, |&(_, pos, _)| dist_3d_sq(pos, veh.pos));

            // An in-bucket owner seated as driver keeps the vehicle: migrating away from him
            // only flips back on his next update and re-broadcasts a transfer every tick.
            if owner_in_bucket.is_some()
                && self.seat_occupants.get(&(veh.net_id, DRIVER_SEAT_IDX)) == Some(&old_owner)
            {
                continue;
            }

            if owner_dist_sq <= OWNERSHIP_MIGRATION_DISTANCE_SQ {
                continue;
            }

            let owner_dist = owner_dist_sq.sqrt();
            if let Some((best_id, best_dist_sq)) =
                nearest_player_in_bucket(veh.pos, veh_bucket, old_owner, players)
                && best_dist_sq.sqrt() + MIGRATION_HYSTERESIS_M < owner_dist
            {
                veh.owner = best_id;
                let next_epoch = self
                    .leases
                    .get(&veh.net_id)
                    .map_or(1, |l| l.owner_epoch.saturating_add(1).max(1));
                self.leases.insert(
                    veh.net_id,
                    EntityOwnershipLease {
                        owner: best_id,
                        owner_epoch: next_epoch,
                    },
                );
                out.push(OwnershipTransfer {
                    net_id: veh.net_id,
                    old_owner,
                    new_owner: best_id,
                    reason: if owner_in_bucket.is_none() {
                        "bucket_migration".to_owned()
                    } else {
                        "distance_migration".to_owned()
                    },
                });
            } else if owner_in_bucket.is_none() {
                veh.owner = PlayerId::NONE;
                let next_epoch = self
                    .leases
                    .get(&veh.net_id)
                    .map_or(1, |l| l.owner_epoch.saturating_add(1).max(1));
                self.leases.insert(
                    veh.net_id,
                    EntityOwnershipLease {
                        owner: PlayerId::NONE,
                        owner_epoch: next_epoch,
                    },
                );
                out.push(OwnershipTransfer {
                    net_id: veh.net_id,
                    old_owner,
                    new_owner: PlayerId::NONE,
                    reason: "bucket_migration".to_owned(),
                });
            }
        }
    }

    /// Checks all owned entities and appends migrations into `out` (clearing `out` first)
    /// assuming all players are in `DEFAULT_ROUTING_BUCKET`.
    pub fn check_distance_migrations_into(
        &mut self,
        players: &[(PlayerId, [f32; 3])],
        out: &mut Vec<OwnershipTransfer>,
    ) {
        let with_buckets: Vec<(PlayerId, [f32; 3], u32)> = players
            .iter()
            .map(|&(id, pos)| (id, pos, DEFAULT_ROUTING_BUCKET))
            .collect();
        self.check_distance_migrations_in_bucket_into(&with_buckets, out);
    }

    /// Checks all owned entities and migrates ownership whenever the current owner is farther
    /// than [`OWNERSHIP_MIGRATION_DISTANCE_M`] (or unowned) and another peer is significantly closer.
    pub fn check_distance_migrations(
        &mut self,
        players: &[(PlayerId, [f32; 3])],
    ) -> Vec<OwnershipTransfer> {
        let mut transfers = Vec::new();
        self.check_distance_migrations_into(players, &mut transfers);
        transfers
    }

    // ========================================================================
    // V3.1 Seamless Ownership Migration with Monotonic `owner_epoch: u32`
    // ========================================================================

    /// Applies a vehicle state update after verifying monotonic `owner_epoch` (`epoch >= current_epoch`).
    /// Stale in-flight packets from previous owners are cleanly rejected with [`VehicleAuthError::StaleEpoch`].
    #[allow(clippy::too_many_arguments)]
    pub fn apply_vehicle_update_with_epoch(
        &mut self,
        sender: PlayerId,
        sender_bucket: u32,
        sender_pos: Option<[f32; 3]>,
        epoch: u32,
        state: VehicleState,
        dt_s: f32,
        next_vehicle_id: &mut u32,
    ) -> Result<(NetEntityId, u32), VehicleAuthError> {
        if state.net_id.is_valid()
            && let Some(lease) = self.leases.get(&state.net_id).copied()
            && epoch != lease.owner_epoch
        {
            return Err(VehicleAuthError::StaleEpoch {
                provided: epoch,
                current: lease.owner_epoch,
            });
        }
        let (net_id, _) = self.register_or_update_checked(
            sender,
            sender_bucket,
            sender_pos,
            state,
            dt_s,
            next_vehicle_id,
        )?;
        let current_epoch = self.owner_epoch(net_id).unwrap_or(1);
        Ok((net_id, current_epoch))
    }

    /// Applies an owner- and epoch-verified position/heading update to a tracked `ServerPed`.
    pub fn apply_ped_state_with_epoch(
        &mut self,
        net_id: NetEntityId,
        sender: PlayerId,
        epoch: u32,
        pos: [f32; 3],
        heading: f32,
    ) -> Result<u32, VehicleAuthError> {
        let current = self.validate_owner_epoch(net_id, sender, epoch)?;
        let Some(ped) = self.peds.get_mut(&net_id) else {
            return Err(VehicleAuthError::NotOwner(PlayerId::NONE));
        };
        if pos.iter().all(|c| c.is_finite()) && heading.is_finite() {
            ped.pos = pos;
            ped.heading = heading;
        }
        Ok(current)
    }

    /// Applies an owner- and epoch-verified transform update to a dynamic (`!frozen`) `WorldProp`.
    pub fn apply_prop_state_with_epoch(
        &mut self,
        net_id: NetEntityId,
        sender: PlayerId,
        epoch: u32,
        pos: [f32; 3],
        rot_quat: [f32; 4],
    ) -> Result<u32, VehicleAuthError> {
        let current = self.validate_owner_epoch(net_id, sender, epoch)?;
        let Some(prop) = self.props.get_mut(&net_id) else {
            return Err(VehicleAuthError::NotOwner(PlayerId::NONE));
        };
        if prop.frozen {
            return Err(VehicleAuthError::NotOwner(PlayerId::NONE));
        }
        if pos.iter().all(|c| c.is_finite()) && rot_quat.iter().all(|c| c.is_finite()) {
            prop.pos = pos;
            prop.rot_quat = rot_quat;
            let heading = 2.0 * rot_quat[2].atan2(rot_quat[3]);
            if heading.is_finite() {
                prop.heading = heading;
            }
        }
        Ok(current)
    }

    /// Seamless ownership handoff when `exiting_player` exits `net_id`.
    /// Preserves the vehicle's exact position/velocity (zero position reset), bumps `owner_epoch`,
    /// and transfers ownership to the nearest eligible same-bucket observer (preferring a seated passenger).
    pub fn handoff_on_vehicle_exit(
        &mut self,
        exiting_player: PlayerId,
        net_id: NetEntityId,
        candidates: &[(PlayerId, [f32; 3], u32)],
    ) -> Option<EpochOwnershipTransfer> {
        self.handoff_on_vehicle_exit_mode(exiting_player, net_id, candidates, true)
    }

    /// Unified exit handoff for both Infinity (`allow_nearby_observer = true`) and default
    /// non-Infinity (`allow_nearby_observer = false`, seated passenger only) population modes.
    pub fn handoff_on_vehicle_exit_mode(
        &mut self,
        exiting_player: PlayerId,
        net_id: NetEntityId,
        candidates: &[(PlayerId, [f32; 3], u32)],
        allow_nearby_observer: bool,
    ) -> Option<EpochOwnershipTransfer> {
        self.handoff_on_vehicle_exit_mode_filtered(
            exiting_player,
            net_id,
            candidates,
            allow_nearby_observer,
            |_, _| true,
        )
    }

    /// Like [`Self::handoff_on_vehicle_exit_mode`], gating every candidate through
    /// `can_own(candidate_pid, net_id)` so `V3_ENTITY_SPAWN_ACK` peers only inherit entities
    /// they have materialized locally.
    pub fn handoff_on_vehicle_exit_mode_filtered<F>(
        &mut self,
        exiting_player: PlayerId,
        net_id: NetEntityId,
        candidates: &[(PlayerId, [f32; 3], u32)],
        allow_nearby_observer: bool,
        can_own: F,
    ) -> Option<EpochOwnershipTransfer>
    where
        F: Fn(PlayerId, NetEntityId) -> bool,
    {
        let _ = self.release_player_seat(exiting_player);
        let idx = self.find_idx(net_id).ok()?;
        let old_owner = self.vehicles[idx].owner;
        if old_owner != exiting_player {
            return None;
        }
        let veh_pos = self.vehicles[idx].pos;
        let veh_bucket = self.bucket_of(net_id);

        // Prefer a remaining seated passenger first (in BOTH population modes); only hand an empty
        // vehicle to an on-foot observer when `allow_nearby_observer` (Infinity mode) is enabled.
        let passenger_candidate = self.vehicles[idx]
            .seat_occupants
            .iter()
            .find_map(|&(_, pid)| {
                (pid != exiting_player && pid.is_valid() && can_own(pid, net_id)).then_some(pid)
            });

        let new_owner = if let Some(p) = passenger_candidate {
            p
        } else if allow_nearby_observer
            && let Some((best_id, best_dist_sq)) = nearest_player_in_bucket_filtered(
                veh_pos,
                veh_bucket,
                exiting_player,
                candidates,
                |pid| can_own(pid, net_id),
            )
            && best_dist_sq <= INFINITY_MIGRATION_DISTANCE_SQ
        {
            best_id
        } else {
            return None;
        };

        self.vehicles[idx].owner = new_owner;
        let owner_epoch = self.bump_lease(net_id, new_owner);
        Some(EpochOwnershipTransfer {
            net_id,
            old_owner,
            new_owner,
            owner_epoch,
            reason: "vehicle_exit_handoff".to_owned(),
        })
    }

    /// Migrates all vehicles, `ServerPed`s, and dynamic `WorldProp`s owned by `disconnected`
    /// to the nearest eligible same-bucket observer with monotonic `owner_epoch` increments
    /// and zero position reset.
    pub fn migrate_all_on_disconnect_with_epoch(
        &mut self,
        disconnected: PlayerId,
        candidates: &[(PlayerId, [f32; 3], u32)],
    ) -> Vec<EpochOwnershipTransfer> {
        self.migrate_all_on_disconnect_with_epoch_filtered(disconnected, candidates, |_, _| true)
    }

    /// Like [`Self::migrate_all_on_disconnect_with_epoch`], gating every candidate through
    /// `can_own(candidate_pid, net_id)` so `V3_ENTITY_SPAWN_ACK` peers only inherit entities
    /// they have materialized locally.
    pub fn migrate_all_on_disconnect_with_epoch_filtered<F>(
        &mut self,
        disconnected: PlayerId,
        candidates: &[(PlayerId, [f32; 3], u32)],
        can_own: F,
    ) -> Vec<EpochOwnershipTransfer>
    where
        F: Fn(PlayerId, NetEntityId) -> bool,
    {
        let mut out = Vec::new();
        let veh_transfers =
            self.migrate_on_disconnect_in_bucket_filtered(disconnected, candidates, &can_own);
        for t in veh_transfers {
            let owner_epoch = self.owner_epoch(t.net_id).unwrap_or(1);
            out.push(EpochOwnershipTransfer {
                net_id: t.net_id,
                old_owner: t.old_owner,
                new_owner: t.new_owner,
                owner_epoch,
                reason: t.reason,
            });
        }

        let ped_ids: Vec<(NetEntityId, [f32; 3], u32)> = self
            .peds
            .values()
            .filter(|p| {
                self.leases
                    .get(&p.net_id)
                    .is_some_and(|l| l.owner == disconnected)
            })
            .map(|p| (p.net_id, p.pos, p.routing_bucket))
            .collect();
        for (net_id, pos, bucket) in ped_ids {
            let new_owner =
                nearest_player_in_bucket_filtered(pos, bucket, disconnected, candidates, |pid| {
                    can_own(pid, net_id)
                })
                .map_or(PlayerId::NONE, |(id, _)| id);
            let owner_epoch = self.bump_lease(net_id, new_owner);
            out.push(EpochOwnershipTransfer {
                net_id,
                old_owner: disconnected,
                new_owner,
                owner_epoch,
                reason: "owner_disconnected".to_owned(),
            });
        }

        let prop_ids: Vec<(NetEntityId, [f32; 3], u32)> = self
            .props
            .values()
            .filter(|p| {
                !p.frozen
                    && self
                        .leases
                        .get(&p.net_id)
                        .is_some_and(|l| l.owner == disconnected)
            })
            .map(|p| (p.net_id, p.pos, p.routing_bucket))
            .collect();
        for (net_id, pos, bucket) in prop_ids {
            let new_owner =
                nearest_player_in_bucket_filtered(pos, bucket, disconnected, candidates, |pid| {
                    can_own(pid, net_id)
                })
                .map_or(PlayerId::NONE, |(id, _)| id);
            let owner_epoch = self.bump_lease(net_id, new_owner);
            out.push(EpochOwnershipTransfer {
                net_id,
                old_owner: disconnected,
                new_owner,
                owner_epoch,
                reason: "owner_disconnected".to_owned(),
            });
        }

        out
    }

    /// Evaluates vehicles, `ServerPed`s, and dynamic (`!frozen`) `WorldProp`s for OneSync Infinity
    /// ownership migration whenever an entity is unowned or its owner is farther than `220.0 m`
    /// (`INFINITY_MIGRATION_DISTANCE_M`), bumping `owner_epoch` monotonically with zero position reset.
    pub fn check_infinity_migrations_with_epoch(
        &mut self,
        players: &[(PlayerId, [f32; 3], u32)],
    ) -> Vec<EpochOwnershipTransfer> {
        self.check_infinity_migrations_with_epoch_filtered(players, |_, _| true)
    }

    /// Like [`Self::check_infinity_migrations_with_epoch`], but gates every migration candidate
    /// through `can_own(candidate_pid, net_id)` so `V3_ENTITY_SPAWN_ACK` peers only inherit
    /// entities they have explicitly ACKed spawning locally (`220 m` radius, `15 m` hysteresis,
    /// never ripping from a seated driver).
    pub fn check_infinity_migrations_with_epoch_filtered<F>(
        &mut self,
        players: &[(PlayerId, [f32; 3], u32)],
        can_own: F,
    ) -> Vec<EpochOwnershipTransfer>
    where
        F: Fn(PlayerId, NetEntityId) -> bool,
    {
        let mut out = Vec::new();

        // 1. Vehicles (respect seated-driver lock, spawn-ack gate, and per-player vehicle quota).
        let mut owned_counts: HashMap<PlayerId, usize> = HashMap::new();
        if self.vehicles.iter().any(|v| !v.owner.is_valid()) {
            for v in &self.vehicles {
                if v.owner.is_valid() {
                    *owned_counts.entry(v.owner).or_insert(0) += 1;
                }
            }
        }
        for i in 0..self.vehicles.len() {
            let net_id = self.vehicles[i].net_id;
            if self.is_server_driven(net_id) {
                continue;
            }
            let pos = self.vehicles[i].pos;
            let old_owner = self.vehicles[i].owner;
            let bucket = self.bucket_of(net_id);
            if !old_owner.is_valid() {
                if let Some((best_id, best_dist_sq)) = nearest_eligible_player_in_bucket_filtered(
                    pos,
                    bucket,
                    PlayerId::NONE,
                    players,
                    &owned_counts,
                    |pid| can_own(pid, net_id),
                ) && best_dist_sq <= INFINITY_MIGRATION_DISTANCE_SQ
                {
                    *owned_counts.entry(best_id).or_insert(0) += 1;
                    self.vehicles[i].owner = best_id;
                    self.last_active_tick.insert(net_id, self.current_tick);
                    let owner_epoch = self.bump_lease(net_id, best_id);
                    out.push(EpochOwnershipTransfer {
                        net_id,
                        old_owner,
                        new_owner: best_id,
                        owner_epoch,
                        reason: "claimed_unowned".to_owned(),
                    });
                }
                continue;
            }
            let owner_in_bucket = players
                .iter()
                .any(|&(id, _, b)| id == old_owner && b == bucket);
            // Never rip ownership away from an in-bucket seated driver mid-drive (own-01).
            if owner_in_bucket
                && self.seat_occupants.get(&(net_id, DRIVER_SEAT_IDX)) == Some(&old_owner)
            {
                continue;
            }
            if let Some((new_owner, reason)) =
                pick_infinity_owner_filtered(pos, bucket, old_owner, players, |pid| {
                    can_own(pid, net_id)
                })
            {
                self.vehicles[i].owner = new_owner;
                if new_owner.is_valid() {
                    self.last_active_tick.insert(net_id, self.current_tick);
                }
                let owner_epoch = self.bump_lease(net_id, new_owner);
                out.push(EpochOwnershipTransfer {
                    net_id,
                    old_owner,
                    new_owner,
                    owner_epoch,
                    reason: reason.to_owned(),
                });
            }
        }

        // 2. ServerPeds
        let ped_snapshots: Vec<(NetEntityId, [f32; 3], u32, PlayerId)> = self
            .peds
            .values()
            .map(|p| {
                let owner = self
                    .leases
                    .get(&p.net_id)
                    .map_or(PlayerId::NONE, |l| l.owner);
                (p.net_id, p.pos, p.routing_bucket, owner)
            })
            .collect();
        for (net_id, pos, bucket, old_owner) in ped_snapshots {
            if let Some((new_owner, reason)) =
                pick_infinity_owner_filtered(pos, bucket, old_owner, players, |pid| {
                    can_own(pid, net_id)
                })
            {
                let owner_epoch = self.bump_lease(net_id, new_owner);
                out.push(EpochOwnershipTransfer {
                    net_id,
                    old_owner,
                    new_owner,
                    owner_epoch,
                    reason: reason.to_owned(),
                });
            }
        }

        // 3. Dynamic (non-frozen) WorldProps
        let prop_snapshots: Vec<(NetEntityId, [f32; 3], u32, PlayerId)> = self
            .props
            .values()
            .filter(|p| !p.frozen)
            .map(|p| {
                let owner = self
                    .leases
                    .get(&p.net_id)
                    .map_or(PlayerId::NONE, |l| l.owner);
                (p.net_id, p.pos, p.routing_bucket, owner)
            })
            .collect();
        for (net_id, pos, bucket, old_owner) in prop_snapshots {
            if let Some((new_owner, reason)) =
                pick_infinity_owner_filtered(pos, bucket, old_owner, players, |pid| {
                    can_own(pid, net_id)
                })
            {
                let owner_epoch = self.bump_lease(net_id, new_owner);
                out.push(EpochOwnershipTransfer {
                    net_id,
                    old_owner,
                    new_owner,
                    owner_epoch,
                    reason: reason.to_owned(),
                });
            }
        }

        out
    }
}

fn pick_infinity_owner_filtered<F>(
    pos: [f32; 3],
    bucket: u32,
    old_owner: PlayerId,
    players: &[(PlayerId, [f32; 3], u32)],
    can_own: F,
) -> Option<(PlayerId, &'static str)>
where
    F: Fn(PlayerId) -> bool,
{
    if !old_owner.is_valid() {
        let (best_id, best_dist_sq) =
            nearest_player_in_bucket_filtered(pos, bucket, PlayerId::NONE, players, &can_own)?;
        if best_dist_sq <= INFINITY_MIGRATION_DISTANCE_SQ {
            return Some((best_id, "claimed_unowned"));
        }
        return None;
    }

    let owner_in_bucket = players
        .iter()
        .find(|&&(id, _, b)| id == old_owner && b == bucket);
    let owner_dist_sq =
        owner_in_bucket.map_or(f32::INFINITY, |&(_, ppos, _)| dist_3d_sq(ppos, pos));
    if owner_dist_sq <= INFINITY_MIGRATION_DISTANCE_SQ {
        return None;
    }

    let owner_dist = owner_dist_sq.sqrt();
    if let Some((best_id, best_dist_sq)) =
        nearest_player_in_bucket_filtered(pos, bucket, old_owner, players, &can_own)
        && best_dist_sq.sqrt() + MIGRATION_HYSTERESIS_M < owner_dist
    {
        let reason = if owner_in_bucket.is_none() {
            "bucket_migration"
        } else {
            "distance_migration_220m"
        };
        return Some((best_id, reason));
    }

    if owner_in_bucket.is_none() {
        return Some((PlayerId::NONE, "bucket_migration"));
    }
    None
}

fn nearest_player_in_bucket_filtered<F>(
    origin: [f32; 3],
    bucket: u32,
    exclude: PlayerId,
    players: &[(PlayerId, [f32; 3], u32)],
    can_own: F,
) -> Option<(PlayerId, f32)>
where
    F: Fn(PlayerId) -> bool,
{
    let mut best: Option<(PlayerId, f32)> = None;
    for &(id, pos, p_bucket) in players {
        if id == exclude || !id.is_valid() || p_bucket != bucket || !can_own(id) {
            continue;
        }
        let d_sq = dist_3d_sq(pos, origin);
        if !d_sq.is_finite() {
            continue;
        }
        if best.is_none_or(|(_, best_d_sq)| d_sq < best_d_sq) {
            best = Some((id, d_sq));
        }
    }
    best
}

fn nearest_eligible_player_in_bucket_filtered<F>(
    origin: [f32; 3],
    bucket: u32,
    exclude: PlayerId,
    players: &[(PlayerId, [f32; 3], u32)],
    owned_counts: &HashMap<PlayerId, usize>,
    can_own: F,
) -> Option<(PlayerId, f32)>
where
    F: Fn(PlayerId) -> bool,
{
    let mut best: Option<(PlayerId, f32)> = None;
    for &(id, pos, p_bucket) in players {
        if id == exclude
            || !id.is_valid()
            || p_bucket != bucket
            || !can_own(id)
            || owned_counts.get(&id).copied().unwrap_or(0) >= MAX_VEHICLES_PER_PLAYER
        {
            continue;
        }
        let d_sq = dist_3d_sq(pos, origin);
        if !d_sq.is_finite() {
            continue;
        }
        if best.is_none_or(|(_, best_d_sq)| d_sq < best_d_sq) {
            best = Some((id, d_sq));
        }
    }
    best
}

/// Bit 31 is reserved by the spatial scope grid (`PLAYER_SCOPE_TAG = 0x8000_0000`) to
/// distinguish players from non-player entities; entity IDs must stay strictly in `1..=0x7FFF_FFFF`.
const ENTITY_SCOPE_RESERVED_BIT: u32 = 0x8000_0000;

#[inline]
fn advance_entity_id(cur: u32) -> u32 {
    let next = (cur & !ENTITY_SCOPE_RESERVED_BIT).wrapping_add(1);
    if next == 0 || (next & ENTITY_SCOPE_RESERVED_BIT) != 0 {
        1
    } else {
        next
    }
}

fn alloc_id(next_id: &mut u32, existing: &[VehicleState]) -> NetEntityId {
    loop {
        let raw = (*next_id & !ENTITY_SCOPE_RESERVED_BIT).max(1);
        let candidate = NetEntityId(raw);
        *next_id = advance_entity_id(raw);
        if existing
            .binary_search_by_key(&candidate, |v| v.net_id)
            .is_err()
        {
            return candidate;
        }
    }
}

fn nearest_eligible_player_in_bucket(
    origin: [f32; 3],
    bucket: u32,
    exclude: PlayerId,
    players: &[(PlayerId, [f32; 3], u32)],
    owned_counts: &HashMap<PlayerId, usize>,
) -> Option<(PlayerId, f32)> {
    let mut best: Option<(PlayerId, f32)> = None;
    for &(id, pos, p_bucket) in players {
        if id == exclude
            || !id.is_valid()
            || p_bucket != bucket
            || owned_counts.get(&id).copied().unwrap_or(0) >= MAX_VEHICLES_PER_PLAYER
        {
            continue;
        }
        let d_sq = dist_3d_sq(pos, origin);
        if !d_sq.is_finite() {
            continue;
        }
        if best.is_none_or(|(_, best_d_sq)| d_sq < best_d_sq) {
            best = Some((id, d_sq));
        }
    }
    best
}

fn nearest_player_in_bucket(
    origin: [f32; 3],
    bucket: u32,
    exclude: PlayerId,
    players: &[(PlayerId, [f32; 3], u32)],
) -> Option<(PlayerId, f32)> {
    let mut best: Option<(PlayerId, f32)> = None;
    for &(id, pos, p_bucket) in players {
        if id == exclude || !id.is_valid() || p_bucket != bucket {
            continue;
        }
        let d_sq = dist_3d_sq(pos, origin);
        if !d_sq.is_finite() {
            continue;
        }
        if best.is_none_or(|(_, best_d_sq)| d_sq < best_d_sq) {
            best = Some((id, d_sq));
        }
    }
    best
}

#[inline(always)]
fn dist_3d_sq(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    dx * dx + dy * dy + dz * dz
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_without_an_id_never_moves_a_distant_parked_twin() {
        let mut auth = EntityAuthority::new();
        let mut next = 1;
        let driver = PlayerId(4);
        let parked_at = [75.0, 3.0, 1.0];
        let parked = auth
            .ensure_driver_vehicle(driver, 0, 123, parked_at, 0.0, &mut next)
            .unwrap();
        assert_eq!(auth.release_player_seat(driver), Some((parked, 0)));
        let driven = auth
            .ensure_driver_vehicle(driver, 0, 123, [32.0, 3.0, 1.0], 0.0, &mut next)
            .unwrap();
        assert_ne!(driven, parked);
        assert_eq!(auth.vehicle(parked).unwrap().pos, parked_at);
        assert_eq!(auth.seat_occupant(parked, 0), None);
        assert_eq!(auth.player_seat(driver), Some((driven, 0)));
    }

    #[test]
    fn driver_without_an_id_uses_the_closest_owned_twin() {
        let mut auth = EntityAuthority::new();
        let mut next = 1;
        let driver = PlayerId(4);
        let mut register = |x| {
            let car = VehicleState {
                model: 123,
                pos: [x, 3.0, 1.0],
                ..VehicleState::default()
            };
            auth.register_or_update_in_bucket(driver, 0, car, &mut next)
                .unwrap()
                .0
        };
        let parked = register(24.0);
        let local = register(32.0);
        let driven = auth
            .ensure_driver_vehicle(driver, 0, 123, [31.9, 3.0, 1.0], 0.0, &mut next)
            .unwrap();
        assert_eq!(driven, local);
        assert_eq!(auth.vehicle(parked).unwrap().pos[0], 24.0);
        assert_eq!(auth.player_seat(driver), Some((local, 0)));
    }

    #[test]
    fn server_driven_bot_car_is_not_handed_to_nearby_players() {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1;
        let bot = PlayerId(50);
        let player = PlayerId(2);
        let near = [(player, [12.0, 0.0, 5.0], DEFAULT_ROUTING_BUCKET)];
        let car = auth
            .ensure_driver_vehicle(
                bot,
                DEFAULT_ROUTING_BUCKET,
                0x1111,
                [10.0, 0.0, 5.0],
                0.0,
                &mut next_id,
            )
            .expect("bot car");
        let mut out = Vec::new();
        for tick in 1..=5u64 {
            auth.set_current_tick(tick);
            let _ = auth.ensure_driver_vehicle(
                bot,
                DEFAULT_ROUTING_BUCKET,
                0x1111,
                [10.0, 0.0, 5.0],
                0.0,
                &mut next_id,
            );
            assert!(auth.set_server_driven_motion(
                car,
                [10.0 + tick as f32 * 0.5, 0.0, 5.0],
                [0.0, 0.0, 0.0, 1.0],
                [12.0, 0.0, 0.0],
                [0.0, 0.0, 0.6],
                0.2,
            ));
            assert!(
                auth.check_infinity_migrations_with_epoch(&near).is_empty(),
                "tick {tick}"
            );
            auth.check_distance_migrations_in_bucket_into(&near, &mut out);
            assert!(out.is_empty(), "tick {tick}");
            assert_eq!(auth.owner_of(car), Some(bot));
            assert_eq!(auth.vehicle(car).unwrap().vel, [12.0, 0.0, 0.0]);
            assert_eq!(auth.vehicle(car).unwrap().steer_angle, 0.2);
        }
        // Once the server stops driving it (bot removed), it is an ordinary car again.
        auth.set_current_tick(7);
        assert!(!auth.is_server_driven(car));
        let xfers = auth.check_infinity_migrations_with_epoch(&near);
        assert!(
            xfers
                .iter()
                .any(|t| t.net_id == car && t.new_owner == player),
            "{xfers:?}"
        );
        assert!(!auth.set_server_driven_motion(
            NetEntityId(9_999),
            [0.0; 3],
            [0.0, 0.0, 0.0, 1.0],
            [0.0; 3],
            [0.0; 3],
            0.0,
        ));
    }

    #[test]
    fn migrates_on_disconnect_and_distance() {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1;
        let veh = VehicleState {
            net_id: NetEntityId::NONE,
            model: 0x1111,
            pos: [10.0, 20.0, 5.0],
            ..VehicleState::default()
        };
        let (net_id, created) = auth
            .register_or_update(PlayerId(1), veh, &mut next_id)
            .expect("register");
        assert!(created);
        assert_eq!(auth.owner_of(net_id), Some(PlayerId(1)));

        // Non-owner update rejected.
        let mut spoof = auth.vehicle(net_id).unwrap().clone();
        spoof.pos = [99.0, 99.0, 5.0];
        assert_eq!(
            auth.register_or_update(PlayerId(2), spoof, &mut next_id),
            Err(VehicleAuthError::NotOwner(PlayerId(1)))
        );

        // Owner moves 250 m away while Player 2 stands 5 m away -> migrates.
        let xfers = auth.check_distance_migrations(&[
            (PlayerId(1), [260.0, 20.0, 5.0]),
            (PlayerId(2), [15.0, 20.0, 5.0]),
        ]);
        assert_eq!(xfers.len(), 1);
        assert_eq!(xfers[0].old_owner, PlayerId(1));
        assert_eq!(xfers[0].new_owner, PlayerId(2));
        assert_eq!(auth.owner_of(net_id), Some(PlayerId(2)));

        // Player 2 disconnects -> migrates to nearest remaining Player 3.
        let disc = auth.migrate_on_disconnect(
            PlayerId(2),
            &[
                (PlayerId(1), [260.0, 20.0, 5.0]),
                (PlayerId(3), [30.0, 20.0, 5.0]),
            ],
        );
        assert_eq!(disc.len(), 1);
        assert_eq!(disc[0].new_owner, PlayerId(3));
        assert_eq!(auth.owner_of(net_id), Some(PlayerId(3)));
    }

    #[test]
    fn disconnect_migration_prefers_seated_passenger_over_closer_bystander_and_zeros_vel() {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1u32;
        let car_pos = [100.0, 200.0, 10.0];
        let veh = VehicleState {
            pos: car_pos,
            vel: [12.0, -3.0, 0.0],
            ang_vel: [0.0, 0.0, 0.4],
            ..VehicleState::default()
        };
        let (net_id, _) = auth
            .register_or_update_in_bucket(PlayerId(1), 0, veh, &mut next_id)
            .unwrap();
        assert_eq!(auth.try_reserve_seat(PlayerId(1), net_id, 0), Ok(None));
        assert_eq!(auth.try_reserve_seat(PlayerId(2), net_id, 1), Ok(None));

        // Bystander (Player 3) is closer to veh.pos than Passenger (Player 2),
        // yet the seated passenger must inherit ownership when Driver 1 disconnects.
        let disc = auth.migrate_on_disconnect_in_bucket(
            PlayerId(1),
            &[
                (PlayerId(2), [102.0, 200.0, 10.0], 0),
                (PlayerId(3), [100.5, 200.0, 10.0], 0),
            ],
        );
        assert_eq!(disc.len(), 1);
        assert_eq!(disc[0].new_owner, PlayerId(2));
        assert_eq!(auth.owner_of(net_id), Some(PlayerId(2)));
        let v = auth.vehicle(net_id).unwrap();
        assert_eq!(v.vel, [0.0; 3]);
        assert_eq!(v.ang_vel, [0.0; 3]);
        assert_eq!(v.seat_occupants, [(1, PlayerId(2))]);
    }

    #[test]
    fn disconnect_migration_respects_bystander_vehicle_quota() {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1u32;
        let car_pos = [100.0, 200.0, 10.0];
        // Bystander Player 2 already owns MAX_VEHICLES_PER_PLAYER vehicles.
        for i in 0..MAX_VEHICLES_PER_PLAYER {
            let v = VehicleState {
                pos: [10.0 * i as f32, 0.0, 10.0],
                ..VehicleState::default()
            };
            auth.register_or_update_in_bucket(PlayerId(2), 0, v, &mut next_id)
                .unwrap();
        }
        let (net_id, _) = auth
            .register_or_update_in_bucket(
                PlayerId(1),
                0,
                VehicleState {
                    pos: car_pos,
                    ..VehicleState::default()
                },
                &mut next_id,
            )
            .unwrap();
        let disc = auth.migrate_on_disconnect_in_bucket(
            PlayerId(1),
            &[
                (PlayerId(2), [100.5, 200.0, 10.0], 0),
                (PlayerId(3), [105.0, 200.0, 10.0], 0),
            ],
        );
        assert_eq!(disc.len(), 1);
        assert_eq!(disc[0].new_owner, PlayerId(3));
        assert_eq!(auth.owner_of(net_id), Some(PlayerId(3)));
    }

    #[test]
    fn driver_exit_handoff_clears_velocity_so_reordered_park_cannot_leave_car_moving() {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1u32;
        let pos = [50.0, 60.0, 12.0];
        let (net_id, _) = auth
            .register_or_update_in_bucket(
                PlayerId(1),
                0,
                VehicleState {
                    pos,
                    vel: [10.0, 0.0, 0.0],
                    ang_vel: [0.0, 0.0, 0.5],
                    ..VehicleState::default()
                },
                &mut next_id,
            )
            .unwrap();
        assert_eq!(auth.try_reserve_seat(PlayerId(1), net_id, 0), Ok(None));
        assert_eq!(auth.try_reserve_seat(PlayerId(2), net_id, 1), Ok(None));

        let xfer = auth
            .handoff_on_vehicle_exit(PlayerId(1), net_id, &[(PlayerId(2), pos, 0)])
            .expect("handoff to seated passenger");
        assert_eq!(xfer.new_owner, PlayerId(2));
        let v = auth.vehicle(net_id).unwrap();
        assert_eq!(v.pos, pos);
        assert_eq!(v.vel, [0.0; 3]);
        assert_eq!(v.ang_vel, [0.0; 3]);
    }

    #[test]
    fn enforces_max_authoritative_vehicles_cap() {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1;
        for i in 0..MAX_AUTHORITATIVE_VEHICLES {
            let pid = PlayerId((i / MAX_VEHICLES_PER_PLAYER + 1) as u16);
            assert!(
                auth.register_or_update(pid, VehicleState::default(), &mut next_id)
                    .is_ok()
            );
        }
        assert_eq!(auth.len(), MAX_AUTHORITATIVE_VEHICLES);
        assert_eq!(
            auth.register_or_update(PlayerId(999), VehicleState::default(), &mut next_id),
            Err(VehicleAuthError::CapacityReached)
        );
    }

    #[test]
    fn enforces_per_player_vehicle_creation_quota() {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1;
        for _ in 0..MAX_VEHICLES_PER_PLAYER {
            assert!(
                auth.register_or_update(PlayerId(1), VehicleState::default(), &mut next_id)
                    .is_ok()
            );
        }
        assert_eq!(auth.owned_count(PlayerId(1)), MAX_VEHICLES_PER_PLAYER);
        assert_eq!(
            auth.register_or_update(PlayerId(1), VehicleState::default(), &mut next_id),
            Err(VehicleAuthError::OwnerQuotaReached)
        );
        // Existing vehicle updates by owner still succeed!
        let existing = auth.vehicles_slice()[0].clone();
        assert!(
            auth.register_or_update(PlayerId(1), existing, &mut next_id)
                .is_ok()
        );
    }

    #[test]
    fn strict_seat_reservation_collision_reject_release_and_driver_handoff() {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1;
        let veh = VehicleState {
            net_id: NetEntityId::NONE,
            model: 0x5555,
            pos: [10.0, 10.0, 1.0],
            ..VehicleState::default()
        };
        let (net_id, _) = auth
            .register_or_update(PlayerId(1), veh, &mut next_id)
            .expect("register vehicle");

        // Player 1 takes driver seat 0; Player 2 takes passenger seat 1.
        assert_eq!(auth.try_reserve_seat(PlayerId(1), net_id, 0), Ok(None));
        assert_eq!(auth.try_reserve_seat(PlayerId(2), net_id, 1), Ok(None));
        assert_eq!(auth.seat_occupant(net_id, 0), Some(PlayerId(1)));
        assert_eq!(auth.seat_occupant(net_id, 1), Some(PlayerId(2)));
        assert!(auth.is_seated_passenger(PlayerId(2)));
        assert!(!auth.is_seated_passenger(PlayerId(1)));

        // Duplicate claims on occupied driver OR passenger seats MUST be rejected!
        assert_eq!(
            auth.try_reserve_seat(PlayerId(3), net_id, 0),
            Err(PlayerId(1))
        );
        assert_eq!(
            auth.try_reserve_seat(PlayerId(3), net_id, 1),
            Err(PlayerId(2))
        );

        // Driver exits -> seat 0 freed -> Player 2 shifts from seat 1 to driver seat 0 -> clean handoff!
        assert_eq!(auth.release_player_seat(PlayerId(1)), Some((net_id, 0)));
        assert_eq!(auth.seat_occupant(net_id, 0), None);

        let transfer = auth
            .try_reserve_seat(PlayerId(2), net_id, 0)
            .expect("driver seat handoff succeeds")
            .expect("ownership transfer emitted");
        assert_eq!(transfer.net_id, net_id);
        assert_eq!(transfer.old_owner, PlayerId(1));
        assert_eq!(transfer.new_owner, PlayerId(2));
        assert_eq!(transfer.reason, "driver_seat_handoff");
        assert_eq!(auth.owner_of(net_id), Some(PlayerId(2)));
        assert_eq!(
            auth.seat_occupant(net_id, 1),
            None,
            "old passenger seat released"
        );
        assert_eq!(auth.seat_occupant(net_id, 0), Some(PlayerId(2)));

        // Disconnect cleans up Player 2's seat too!
        let _ = auth.migrate_on_disconnect_in_bucket(PlayerId(2), &[]);
        assert_eq!(auth.seat_occupant(net_id, 0), None);
        assert_eq!(auth.player_seat(PlayerId(2)), None);
    }

    #[test]
    fn cross_bucket_rejection_client_net_id_defense_and_idle_gc_past_256() {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1;

        // 1. Client-chosen spoofed net_id = u32::MAX must allocate server-side without bumping next_id!
        let spoof = VehicleState {
            net_id: NetEntityId(u32::MAX),
            model: 0x1234,
            ..VehicleState::default()
        };
        let (assigned, created) = auth
            .register_or_update_in_bucket(PlayerId(1), 0, spoof, &mut next_id)
            .expect("register");
        assert!(created);
        assert_eq!(assigned, NetEntityId(1));
        assert!(
            next_id < 10,
            "next_vehicle_id must not be bumped by client input"
        );

        // 2. Cross-bucket update MUST be rejected even by the owner!
        let cross = VehicleState {
            net_id: assigned,
            model: 0x1234,
            pos: [99.0, 0.0, 0.0],
            ..VehicleState::default()
        };
        assert_eq!(
            auth.register_or_update_in_bucket(PlayerId(1), 5, cross, &mut next_id),
            Err(VehicleAuthError::NotOwner(PlayerId(1)))
        );

        // 3. Idle GC evicts unoccupied vehicles so cumulative spawns exceed MAX_AUTHORITATIVE_VEHICLES (256)!
        auth.clear();
        next_id = 1;
        auth.set_current_tick(10);
        for i in 0..MAX_AUTHORITATIVE_VEHICLES {
            let pid = PlayerId((i / MAX_VEHICLES_PER_PLAYER + 1) as u16);
            assert!(
                auth.register_or_update_in_bucket(pid, 0, VehicleState::default(), &mut next_id)
                    .is_ok()
            );
        }
        assert_eq!(auth.len(), MAX_AUTHORITATIVE_VEHICLES);
        // Reserve seat 0 on vehicle #1 so it stays alive during GC!
        let kept_id = auth.vehicles_slice()[0].net_id;
        assert!(auth.try_reserve_seat(PlayerId(1), kept_id, 0).is_ok());

        let evicted = auth.gc_idle_unoccupied(500, 100);
        assert_eq!(evicted.len(), MAX_AUTHORITATIVE_VEHICLES - 1);
        assert_eq!(auth.len(), 1);
        assert!(auth.vehicle(kept_id).is_some());

        // New vehicle spawns cleanly past 256 cumulative spawns!
        assert!(
            auth.register_or_update_in_bucket(
                PlayerId(999),
                0,
                VehicleState::default(),
                &mut next_id
            )
            .is_ok()
        );
    }

    #[test]
    fn vehicle_bucket_change_cannot_carry_players_left_in_the_old_world() {
        let mut auth = EntityAuthority::new();
        let mut next = 1;
        let pos = [10., 20., 30.];
        let car = auth
            .spawn_server_vehicle(NetEntityId(10), 123, pos, 0., 4, 0, &mut next)
            .unwrap();
        let driver = PlayerId(1);
        let passenger = PlayerId(2);
        auth.try_reserve_seat_checked(driver, 4, pos, car, 0)
            .unwrap();
        auth.try_reserve_seat_checked(passenger, 4, pos, car, 1)
            .unwrap();
        assert!(auth.set_entity_bucket(car, 4));
        assert_eq!(auth.player_seat(driver), Some((car, 0)));
        assert!(auth.set_entity_bucket(car, 7));
        assert!(auth.vehicle(car).unwrap().seat_occupants.is_empty());
        for (seat, pid) in [(0, driver), (1, passenger)] {
            assert_eq!(auth.player_seat(pid), None);
            assert_eq!(auth.seat_occupant(car, seat), None);
            assert!(
                auth.try_reserve_seat_checked(pid, 4, pos, car, seat)
                    .is_err()
            );
            auth.try_reserve_seat_checked(PlayerId(pid.raw() + 2), 7, pos, car, seat)
                .unwrap();
        }
    }

    #[test]
    fn bucket_batch_preserves_only_riders_moving_with_the_car_in_either_order() {
        for car_first in [true, false] {
            let mut auth = EntityAuthority::new();
            let mut next = 1;
            let pos = [10., 20., 30.];
            let driver = PlayerId(1);
            let passenger = PlayerId(2);
            let car = auth
                .ensure_driver_vehicle(driver, 4, 123, pos, 0., &mut next)
                .unwrap();
            auth.try_reserve_seat_checked(passenger, 4, pos, car, 1)
                .unwrap();
            let epoch = auth.owner_epoch(car);
            let mut ops = [
                RoutingBucketOp::Entity(car, 7),
                RoutingBucketOp::Player(driver, 7),
                RoutingBucketOp::Player(passenger, 7),
            ];
            if !car_first {
                ops.reverse();
            }
            assert!(auth.apply_bucket_moves(ops).detached.is_empty());
            assert_eq!(auth.bucket_of(car), 7);
            assert_eq!(
                auth.vehicle(car).unwrap().seat_occupants,
                [(0, driver), (1, passenger)]
            );
            assert_eq!(auth.owner_epoch(car), epoch);

            // Last write wins for a rider who ends in a different world.
            let moves = auth.apply_bucket_moves([
                RoutingBucketOp::Player(passenger, 9),
                RoutingBucketOp::Entity(car, 9),
                RoutingBucketOp::Player(driver, 9),
                RoutingBucketOp::Player(passenger, 0),
            ]);
            assert_eq!(moves.detached, [(passenger, car)]);
            assert_eq!(auth.player_seat(passenger), None);
            assert_eq!(auth.seat_occupant(car, 1), None);
            assert_eq!(auth.player_seat(driver), Some((car, 0)));
            assert_eq!(auth.vehicle(car).unwrap().seat_occupants, [(0, driver)]);

            let moves = auth.apply_bucket_moves([RoutingBucketOp::Player(driver, 0)]);
            assert_eq!(moves.detached, [(driver, car)]);
            assert!(auth.vehicle(car).unwrap().seat_occupants.is_empty());
            assert_eq!(auth.player_seat(driver), None);
            assert_eq!(auth.seat_occupant(car, 0), None);
            auth.try_reserve_seat_checked(PlayerId(3), 9, pos, car, 0)
                .unwrap();
            assert_eq!(auth.owner_of(car), Some(PlayerId(3)));
        }
    }

    #[test]
    fn reserve_seat_rejects_cross_bucket_and_distant_player() {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1u32;
        let veh = VehicleState {
            pos: [100.0, 200.0, 10.0],
            ..VehicleState::default()
        };
        let (net_id, _) = auth
            .register_or_update_in_bucket(PlayerId(1), 0, veh, &mut next_id)
            .expect("spawn vehicle in bucket 0");

        // Cross-bucket player at identical coordinates -> rejected!
        assert!(
            auth.try_reserve_seat_checked(PlayerId(2), 5, [100.0, 200.0, 10.0], net_id, 1)
                .is_err()
        );
        // Same-bucket player > 15 m away -> rejected!
        assert!(
            auth.try_reserve_seat_checked(PlayerId(2), 0, [130.0, 200.0, 10.0], net_id, 1)
                .is_err()
        );
        // Non-existent vehicle -> rejected!
        assert!(
            auth.try_reserve_seat_checked(
                PlayerId(2),
                0,
                [100.0, 200.0, 10.0],
                NetEntityId(9999),
                1
            )
            .is_err()
        );
        // Same-bucket player within 15 m -> accepted!
        assert_eq!(
            auth.try_reserve_seat_checked(PlayerId(2), 0, [103.0, 200.0, 10.0], net_id, 1),
            Ok(None)
        );
    }

    #[test]
    fn stable_seats_refresh_activity_without_rebuilding_the_occupant_list() {
        let mut auth = EntityAuthority::new();
        let mut next = 1;
        let pos = [4., 0., 12.];
        let driver = PlayerId(1);
        let passenger = PlayerId(2);
        let (id, _) = auth
            .register_or_update_in_bucket(
                driver,
                3,
                VehicleState {
                    model: 43,
                    pos,
                    ..Default::default()
                },
                &mut next,
            )
            .unwrap();
        auth.try_reserve_seat_checked(driver, 3, pos, id, 0)
            .unwrap();
        auth.try_reserve_seat_checked(passenger, 3, pos, id, 1)
            .unwrap();
        let seats = auth.vehicle(id).unwrap().seat_occupants.as_ptr();
        auth.set_current_tick(8);
        for (rider, seat) in [(driver, 0), (passenger, 1)] {
            assert_eq!(
                auth.try_reserve_seat_checked(rider, 3, pos, id, seat),
                Ok(None)
            );
            assert_eq!(auth.vehicle(id).unwrap().seat_occupants.as_ptr(), seats);
        }
        assert_eq!(auth.last_active_tick.get(&id), Some(&8));
        assert!(
            auth.try_reserve_seat_checked(driver, 8, pos, id, 0)
                .is_err()
        );
        assert_eq!(
            auth.try_reserve_seat_checked(passenger, 3, pos, id, 0),
            Err(driver)
        );
        auth.try_reserve_seat_checked(passenger, 3, pos, id, 2)
            .unwrap();
        assert_eq!(
            auth.vehicle(id).unwrap().seat_occupants,
            [(0, driver), (2, passenger)]
        );
        assert_eq!(auth.seat_occupant(id, 1), None);
    }

    #[test]
    fn stable_seats_survive_driver_pose_updates_without_copying_or_accepting_client_seats() {
        for checked in [true, false] {
            let mut auth = EntityAuthority::new();
            let mut next = 1;
            let driver = PlayerId(1);
            let passenger = PlayerId(2);
            let mut state = VehicleState {
                model: 43,
                pos: [0., 0., 12.],
                ..Default::default()
            };
            let (id, _) = auth
                .register_or_update_in_bucket(driver, 0, state.clone(), &mut next)
                .unwrap();
            auth.try_reserve_seat(driver, id, 0).unwrap();
            auth.try_reserve_seat(passenger, id, 1).unwrap();
            let seats = auth.vehicle(id).unwrap().seat_occupants.as_ptr();
            for claims in [vec![], vec![(0, PlayerId(3))]] {
                state.net_id = id;
                state.pos[0] += 0.5;
                state.seat_occupants = claims;
                let result = if checked {
                    auth.register_or_update_checked(
                        driver,
                        0,
                        Some(state.pos),
                        state.clone(),
                        0.04,
                        &mut next,
                    )
                } else {
                    auth.register_or_update_in_bucket(driver, 0, state.clone(), &mut next)
                };
                assert_eq!(result, Ok((id, false)));
                let car = auth.vehicle(id).unwrap();
                assert_eq!(car.pos, state.pos);
                assert_eq!(car.seat_occupants, [(0, driver), (1, passenger)]);
                assert_eq!(car.seat_occupants.as_ptr(), seats);
            }
        }
    }

    #[test]
    fn v2_2_passenger_seat_cannot_override_vehicle_transforms() {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1;
        let base_veh = VehicleState {
            model: 0x4128_94d2,
            pos: [50.0, 60.0, 10.0],
            ..VehicleState::default()
        };
        let (net_id, _) = auth
            .register_or_update_in_bucket(PlayerId(1), 0, base_veh.clone(), &mut next_id)
            .expect("register vehicle");
        assert_eq!(auth.try_reserve_seat(PlayerId(1), net_id, 0), Ok(None));
        assert_eq!(auth.try_reserve_seat(PlayerId(2), net_id, 1), Ok(None));

        // Passenger (Player 2, seat 1) MUST be rejected by BOTH checked & unchecked updates!
        let spoof_by_p2 = VehicleState {
            net_id,
            pos: [52.0, 60.0, 10.0],
            ..base_veh.clone()
        };
        assert_eq!(
            auth.register_or_update_checked(
                PlayerId(2),
                0,
                Some([50.0, 60.0, 10.0]),
                spoof_by_p2.clone(),
                0.2,
                &mut next_id
            ),
            Err(VehicleAuthError::NotOwner(PlayerId(1)))
        );
        assert_eq!(
            auth.register_or_update_in_bucket(PlayerId(2), 0, spoof_by_p2, &mut next_id),
            Err(VehicleAuthError::NotOwner(PlayerId(1)))
        );

        // Even if original owner (Player 1) moves to passenger seat 1 while seat 0 is empty,
        // non-driver (`seat_idx > 0`) MUST STILL be rejected!
        assert_eq!(auth.release_player_seat(PlayerId(2)), Some((net_id, 1)));
        assert_eq!(auth.try_reserve_seat(PlayerId(1), net_id, 1), Ok(None));
        let spoof_by_owner_passenger = VehicleState {
            net_id,
            pos: [51.0, 60.0, 10.0],
            ..base_veh.clone()
        };
        assert!(
            auth.register_or_update_checked(
                PlayerId(1),
                0,
                Some([50.0, 60.0, 10.0]),
                spoof_by_owner_passenger.clone(),
                0.2,
                &mut next_id
            )
            .is_err(),
            "owner seated as passenger (seat_idx > 0) must not override vehicle transform"
        );
        assert!(
            auth.register_or_update_in_bucket(
                PlayerId(1),
                0,
                spoof_by_owner_passenger,
                &mut next_id
            )
            .is_err()
        );

        // Returning to driver seat 0 restores transform authority cleanly.
        assert_eq!(auth.try_reserve_seat(PlayerId(1), net_id, 0), Ok(None));
        let valid_driver = VehicleState {
            net_id,
            pos: [51.0, 60.0, 10.0],
            ..base_veh
        };
        assert_eq!(
            auth.register_or_update_checked(
                PlayerId(1),
                0,
                Some([50.0, 60.0, 10.0]),
                valid_driver,
                0.2,
                &mut next_id
            ),
            Ok((net_id, false))
        );
        assert_eq!(auth.vehicle(net_id).unwrap().pos, [51.0, 60.0, 10.0]);
    }

    #[test]
    fn v3_1_owner_epoch_handoff_zero_reset_and_stale_packet_rejection() {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1u32;

        // 1. Register vehicle owned by Player 1 -> owner_epoch == 1.
        let initial_pos = [120.5, -45.25, 12.0];
        let veh = VehicleState {
            model: 0xABCD,
            pos: initial_pos,
            vel: [8.0, 0.0, 0.0],
            ..VehicleState::default()
        };
        let (veh_id, epoch1) = auth
            .apply_vehicle_update_with_epoch(
                PlayerId(1),
                0,
                Some(initial_pos),
                1,
                veh,
                0.05,
                &mut next_id,
            )
            .expect("register vehicle with epoch 1");
        assert_eq!(epoch1, 1);
        assert_eq!(auth.owner_epoch(veh_id), Some(1));
        assert_eq!(auth.try_reserve_seat(PlayerId(1), veh_id, 0), Ok(None));

        // 2. Player 1 exits vehicle while Player 2 is nearby -> seamless handoff, epoch bumps to 2, zero position reset.
        let exit_xfer = auth
            .handoff_on_vehicle_exit(
                PlayerId(1),
                veh_id,
                &[
                    (PlayerId(1), initial_pos, 0),
                    (PlayerId(2), [125.0, -45.25, 12.0], 0),
                ],
            )
            .expect("handoff on vehicle exit");
        assert_eq!(exit_xfer.old_owner, PlayerId(1));
        assert_eq!(exit_xfer.new_owner, PlayerId(2));
        assert_eq!(exit_xfer.owner_epoch, 2);
        assert_eq!(
            auth.vehicle(veh_id).unwrap().pos,
            initial_pos,
            "handoff must never reset vehicle position"
        );

        // 3. Stale in-flight packet from Player 1 with epoch 1 MUST be rejected with StaleEpoch!
        let mut stale_pkt = auth.vehicle(veh_id).unwrap().clone();
        stale_pkt.pos = [121.0, -45.25, 12.0];
        assert_eq!(
            auth.apply_vehicle_update_with_epoch(
                PlayerId(1),
                0,
                Some(initial_pos),
                1,
                stale_pkt,
                0.05,
                &mut next_id,
            ),
            Err(VehicleAuthError::StaleEpoch {
                provided: 1,
                current: 2
            })
        );

        // 4. Spawn a ServerPed and a dynamic (!frozen) WorldProp; verify >220m migration & disconnect handoff.
        let ped = auth
            .spawn_server_ped(
                NetEntityId::NONE,
                0x2222,
                [10.0, 10.0, 5.0],
                0.5,
                0,
                false,
                false,
                String::new(),
                "test".to_owned(),
                String::new(),
                &mut next_id,
            )
            .expect("spawn ped");
        let prop = auth
            .spawn_world_prop(
                NetEntityId::NONE,
                0x3333,
                [12.0, 10.0, 5.0],
                0.0,
                0,
                false, // dynamic prop
                "test".to_owned(),
                String::new(),
                false,
                &mut next_id,
            )
            .expect("spawn dynamic prop");

        // Initial claim by Player 3 at [11, 10, 5].
        let claimed = auth.check_infinity_migrations_with_epoch(&[
            (PlayerId(2), [125.0, -45.25, 12.0], 0),
            (PlayerId(3), [11.0, 10.0, 5.0], 0),
        ]);
        assert!(
            claimed
                .iter()
                .any(|t| t.net_id == ped.net_id && t.new_owner == PlayerId(3))
        );
        assert!(
            claimed
                .iter()
                .any(|t| t.net_id == prop.net_id && t.new_owner == PlayerId(3))
        );
        let ped_ep = auth.owner_epoch(ped.net_id).unwrap();
        let prop_ep = auth.owner_epoch(prop.net_id).unwrap();

        // Player 3 updates ped & prop with valid epoch.
        assert_eq!(
            auth.apply_ped_state_with_epoch(
                ped.net_id,
                PlayerId(3),
                ped_ep,
                [10.5, 10.0, 5.0],
                1.0
            ),
            Ok(ped_ep)
        );
        assert_eq!(
            auth.apply_prop_state_with_epoch(
                prop.net_id,
                PlayerId(3),
                prop_ep,
                [12.5, 10.0, 5.0],
                [0.0, 0.0, 0.0, 1.0]
            ),
            Ok(prop_ep)
        );

        // Player 3 moves 240 m away (> 220 m threshold) while Player 4 is at [13, 10, 5] -> migrates cleanly!
        let dist_xfers = auth.check_infinity_migrations_with_epoch(&[
            (PlayerId(2), [125.0, -45.25, 12.0], 0),
            (PlayerId(3), [260.0, 10.0, 5.0], 0),
            (PlayerId(4), [13.0, 10.0, 5.0], 0),
        ]);
        assert!(dist_xfers.iter().any(|t| t.net_id == ped.net_id
            && t.old_owner == PlayerId(3)
            && t.new_owner == PlayerId(4)
            && t.owner_epoch == ped_ep + 1));
        assert!(dist_xfers.iter().any(|t| t.net_id == prop.net_id
            && t.old_owner == PlayerId(3)
            && t.new_owner == PlayerId(4)
            && t.owner_epoch == prop_ep + 1));
        assert_eq!(auth.server_ped(ped.net_id).unwrap().pos, [10.5, 10.0, 5.0]);
        assert_eq!(auth.world_prop(prop.net_id).unwrap().pos, [12.5, 10.0, 5.0]);

        // Stale ped/prop updates from Player 3 with old epoch MUST fail with StaleEpoch.
        assert_eq!(
            auth.apply_ped_state_with_epoch(ped.net_id, PlayerId(3), ped_ep, [0.0, 0.0, 0.0], 0.0),
            Err(VehicleAuthError::StaleEpoch {
                provided: ped_ep,
                current: ped_ep + 1
            })
        );
        assert_eq!(
            auth.apply_prop_state_with_epoch(
                prop.net_id,
                PlayerId(3),
                prop_ep,
                [0.0, 0.0, 0.0],
                [0.0, 0.0, 0.0, 1.0]
            ),
            Err(VehicleAuthError::StaleEpoch {
                provided: prop_ep,
                current: prop_ep + 1
            })
        );

        // Player 4 disconnects -> ped & prop seamlessly migrate to Player 2 with bumped epoch!
        let disc = auth.migrate_all_on_disconnect_with_epoch(
            PlayerId(4),
            &[(PlayerId(2), [20.0, 10.0, 5.0], 0)],
        );
        assert!(disc.iter().any(|t| t.net_id == ped.net_id
            && t.new_owner == PlayerId(2)
            && t.owner_epoch == ped_ep + 2));
        assert!(disc.iter().any(|t| t.net_id == prop.net_id
            && t.new_owner == PlayerId(2)
            && t.owner_epoch == prop_ep + 2));
    }

    /// veh-auth-01: adopting an unowned vehicle counts against `MAX_VEHICLES_PER_PLAYER`.
    #[test]
    fn audit_unowned_adoption_respects_per_player_quota() {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1u32;
        for i in 0..MAX_VEHICLES_PER_PLAYER {
            let v = VehicleState {
                model: 0x1111,
                pos: [i as f32 * 20.0, 0.0, 0.0],
                ..VehicleState::default()
            };
            auth.register_or_update_in_bucket(PlayerId(1), 0, v, &mut next_id)
                .expect("own vehicle");
        }
        let parked = auth
            .spawn_server_vehicle(
                NetEntityId::NONE,
                0x2222,
                [500.0, 0.0, 0.0],
                0.0,
                0,
                0,
                &mut next_id,
            )
            .expect("unowned parked vehicle");
        let adopt = VehicleState {
            net_id: parked,
            model: 0x2222,
            pos: [500.5, 0.0, 0.0],
            ..VehicleState::default()
        };
        assert_eq!(
            auth.register_or_update_checked(
                PlayerId(1),
                0,
                Some([501.0, 0.0, 0.0]),
                adopt.clone(),
                0.2,
                &mut next_id
            ),
            Err(VehicleAuthError::NotOwner(PlayerId::NONE)),
            "a player at quota must not adopt a fifth vehicle"
        );
        assert_eq!(auth.owner_of(parked), Some(PlayerId::NONE));
        // A player under quota still adopts normally.
        assert_eq!(
            auth.register_or_update_checked(
                PlayerId(2),
                0,
                Some([501.0, 0.0, 0.0]),
                adopt,
                0.2,
                &mut next_id
            ),
            Ok((parked, false))
        );
    }

    /// onesync-01: promotion rejects non-finite positions and never fills the last quarter of
    /// the vehicle table.
    #[test]
    fn audit_ambient_promote_rejects_nan_and_keeps_table_headroom() {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1u32;
        let nan = VehicleState {
            model: 0x3333,
            pos: [f32::NAN, 0.0, 0.0],
            ..VehicleState::default()
        };
        assert_eq!(auth.promote_ambient_vehicle(0, nan, &mut next_id), None);
        assert!(auth.is_empty());

        let mut promoted = 0usize;
        for i in 0..MAX_AUTHORITATIVE_VEHICLES {
            let v = VehicleState {
                model: 0x3333,
                pos: [i as f32 * 400.0 - 50_000.0, 0.0, 0.0],
                ..VehicleState::default()
            };
            if auth.promote_ambient_vehicle(0, v, &mut next_id).is_some() {
                promoted += 1;
            }
        }
        assert!(
            promoted < MAX_AUTHORITATIVE_VEHICLES,
            "ambient promotions alone must not exhaust the vehicle table (promoted {promoted})"
        );
        let mut player_next = next_id;
        assert!(
            auth.register_or_update_in_bucket(
                PlayerId(7),
                0,
                VehicleState {
                    model: 0x4444,
                    ..VehicleState::default()
                },
                &mut player_next
            )
            .is_ok(),
            "players must still be able to register a vehicle after an ambient flood"
        );
    }

    /// own-01: distance migration never moves a vehicle away from its seated driver.
    #[test]
    fn audit_seated_driver_blocks_distance_migration() {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1u32;
        let (net_id, _) = auth
            .register_or_update(
                PlayerId(1),
                VehicleState {
                    model: 0x1111,
                    pos: [0.0, 0.0, 0.0],
                    ..VehicleState::default()
                },
                &mut next_id,
            )
            .expect("register");
        assert_eq!(auth.try_reserve_seat(PlayerId(1), net_id, 0), Ok(None));
        // Driver reports the vehicle 300 m from his own position, next to player 2.
        auth.register_or_update(
            PlayerId(1),
            VehicleState {
                net_id,
                model: 0x1111,
                pos: [300.0, 0.0, 0.0],
                ..VehicleState::default()
            },
            &mut next_id,
        )
        .expect("driver update");
        let transfers = auth.check_distance_migrations(&[
            (PlayerId(1), [0.0, 0.0, 0.0]),
            (PlayerId(2), [301.0, 0.0, 0.0]),
        ]);
        assert!(transfers.is_empty(), "unexpected transfers {transfers:?}");
        assert_eq!(auth.owner_of(net_id), Some(PlayerId(1)));
    }

    #[test]
    fn entity_orphan_modes_govern_idle_gc_and_owner_disconnect() {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1;
        auth.set_current_tick(10);

        let mk = |pos: [f32; 3]| VehicleState {
            net_id: NetEntityId::NONE,
            owner: PlayerId::NONE,
            model: 0x1111,
            pos,
            rot_quat: [0.0, 0.0, 0.0, 1.0],
            vel: [0.0; 3],
            ang_vel: [0.0; 3],
            steer_angle: 0.0,
            flags: 0,
            seat_occupants: Vec::new(),
            inputs: None,
        };

        let (v_default, _) = auth
            .register_or_update(PlayerId(1), mk([0.0, 0.0, 0.0]), &mut next_id)
            .unwrap();
        let (v_delete_disc, _) = auth
            .register_or_update(PlayerId(1), mk([10.0, 0.0, 0.0]), &mut next_id)
            .unwrap();
        let (v_keep, _) = auth
            .register_or_update(PlayerId(1), mk([20.0, 0.0, 0.0]), &mut next_id)
            .unwrap();

        assert_eq!(
            auth.orphan_mode_of(v_default),
            EntityOrphanMode::DeleteWhenNotRelevant
        );
        assert!(
            auth.set_entity_orphan_mode(v_delete_disc, EntityOrphanMode::DeleteOnOwnerDisconnect)
        );
        assert!(auth.set_entity_orphan_mode(v_keep, EntityOrphanMode::KeepEntity));
        assert!(!auth.set_entity_orphan_mode(NetEntityId(9999), EntityOrphanMode::KeepEntity));

        // 1. Owner disconnects: `v_delete_disc` is deleted immediately; `v_default` & `v_keep` migrate.
        let pruned = auth.prune_orphaned_on_disconnect(PlayerId(1));
        assert_eq!(pruned, vec![v_delete_disc]);
        assert!(auth.vehicle(v_delete_disc).is_none());
        assert!(auth.vehicle(v_default).is_some());
        assert!(auth.vehicle(v_keep).is_some());

        // 2. Idle GC: `v_default` is evicted after TTL, while `v_keep` survives indefinitely!
        let evicted = auth.gc_idle_unoccupied(500, 100);
        assert_eq!(evicted, vec![v_default]);
        assert!(auth.vehicle(v_default).is_none());
        assert!(auth.vehicle(v_keep).is_some());
    }

    /// Auto-claim of unowned vehicles must not push a player over MAX_VEHICLES_PER_PLAYER.
    #[test]
    fn audit_claimed_unowned_respects_per_player_quota() {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1u32;
        for i in 0..MAX_VEHICLES_PER_PLAYER {
            let v = VehicleState {
                model: 0x1111,
                pos: [i as f32 * 20.0, 0.0, 0.0],
                ..VehicleState::default()
            };
            auth.register_or_update_in_bucket(PlayerId(1), 0, v, &mut next_id)
                .expect("own vehicle");
        }
        let parked = auth
            .spawn_server_vehicle(
                NetEntityId::NONE,
                0x2222,
                [10.0, 0.0, 0.0],
                0.0,
                0,
                0,
                &mut next_id,
            )
            .expect("unowned parked vehicle");

        let xfers = auth.check_distance_migrations(&[(PlayerId(1), [0.0, 0.0, 0.0])]);
        assert!(
            xfers.iter().all(|t| t.net_id != parked),
            "a player at quota must not auto-claim an unowned vehicle"
        );
        assert_eq!(auth.owner_of(parked), Some(PlayerId::NONE));
        assert_eq!(auth.owned_count(PlayerId(1)), MAX_VEHICLES_PER_PLAYER);

        // A nearer player under quota still claims it.
        let xfers = auth.check_distance_migrations(&[
            (PlayerId(1), [0.0, 0.0, 0.0]),
            (PlayerId(2), [12.0, 0.0, 0.0]),
        ]);
        assert!(
            xfers
                .iter()
                .any(|t| t.net_id == parked && t.new_owner == PlayerId(2))
        );
        assert_eq!(auth.owner_of(parked), Some(PlayerId(2)));
    }

    #[test]
    fn wsync02_model_change_on_tracked_net_id_is_rejected() {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1u32;
        let (net_id, _) = auth
            .register_or_update(
                PlayerId(1),
                VehicleState {
                    model: 0x1111,
                    pos: [10.0, 10.0, 1.0],
                    ..VehicleState::default()
                },
                &mut next_id,
            )
            .expect("register");
        assert_eq!(auth.try_reserve_seat(PlayerId(1), net_id, 0), Ok(None));
        assert_eq!(auth.try_reserve_seat(PlayerId(2), net_id, 1), Ok(None));

        let swapped = VehicleState {
            net_id,
            model: 0x2222,
            pos: [10.0, 10.0, 1.0],
            ..VehicleState::default()
        };
        assert_eq!(
            auth.register_or_update(PlayerId(1), swapped.clone(), &mut next_id),
            Err(VehicleAuthError::NotOwner(PlayerId(1)))
        );
        assert_eq!(
            auth.register_or_update_checked(
                PlayerId(1),
                DEFAULT_ROUTING_BUCKET,
                Some([10.0, 10.0, 1.0]),
                swapped,
                0.1,
                &mut next_id
            ),
            Err(VehicleAuthError::NotOwner(PlayerId(1)))
        );
        assert_eq!(auth.vehicle(net_id).map(|v| v.model), Some(0x1111));

        // The same model still updates normally.
        let moved = VehicleState {
            net_id,
            model: 0x1111,
            pos: [11.0, 10.0, 1.0],
            ..VehicleState::default()
        };
        assert_eq!(
            auth.register_or_update(PlayerId(1), moved, &mut next_id),
            Ok((net_id, false))
        );
    }

    #[test]
    fn audit_release_seat_refreshes_idle_gc_tick_and_nearby_observer_protects_parked_car() {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1u32;
        auth.set_current_tick(10);
        let (net_id, _) = auth
            .register_or_update(
                PlayerId(1),
                VehicleState {
                    model: 0x1111,
                    pos: [100.0, 100.0, 5.0],
                    ..VehicleState::default()
                },
                &mut next_id,
            )
            .expect("register");
        assert_eq!(auth.try_reserve_seat(PlayerId(1), net_id, 0), Ok(None));

        // Player sits parked for 500 ticks (> idle_ttl_ticks = 100) then steps out.
        auth.set_current_tick(510);
        assert_eq!(auth.release_player_seat(PlayerId(1)), Some((net_id, 0)));

        // Immediate GC sweep right after exit must NOT evict the vehicle!
        let evicted = auth.gc_idle_unoccupied_with_observers(511, 100, &[], 0.0);
        assert!(
            evicted.is_empty(),
            "car must not despawn immediately on exit"
        );
        assert!(auth.vehicle(net_id).is_some());

        // Even past TTL, a same-bucket observer within 160 m protects the parked vehicle.
        let evicted = auth.gc_idle_unoccupied_with_observers(
            700,
            100,
            &[(PlayerId(2), [110.0, 100.0, 5.0], DEFAULT_ROUTING_BUCKET)],
            ONESYNC_ZONE_RADIUS_M,
        );
        assert!(
            evicted.is_empty(),
            "nearby observer must prevent parked car despawn"
        );
        assert!(auth.vehicle(net_id).is_some());

        // Once all observers leave and TTL elapses again, GC reclaims it cleanly.
        let evicted = auth.gc_idle_unoccupied_with_observers(
            805,
            100,
            &[(PlayerId(2), [500.0, 500.0, 5.0], DEFAULT_ROUTING_BUCKET)],
            ONESYNC_ZONE_RADIUS_M,
        );
        assert_eq!(evicted, vec![net_id]);
        assert!(auth.vehicle(net_id).is_none());
    }

    #[test]
    fn audit_unowned_claim_falls_back_to_second_nearest_under_quota() {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1u32;
        for i in 0..MAX_VEHICLES_PER_PLAYER {
            let v = VehicleState {
                model: 0x1111,
                pos: [i as f32 * 20.0, 0.0, 0.0],
                ..VehicleState::default()
            };
            auth.register_or_update_in_bucket(PlayerId(1), 0, v, &mut next_id)
                .expect("own vehicle");
        }
        let parked = auth
            .spawn_server_vehicle(
                NetEntityId::NONE,
                0x2222,
                [10.0, 0.0, 0.0],
                0.0,
                0,
                0,
                &mut next_id,
            )
            .expect("unowned parked vehicle");

        // Player 1 is closer (1 m away) but at quota; Player 2 is 8 m away and under quota.
        let xfers = auth.check_distance_migrations(&[
            (PlayerId(1), [11.0, 0.0, 0.0]),
            (PlayerId(2), [18.0, 0.0, 0.0]),
        ]);
        assert!(
            xfers
                .iter()
                .any(|t| t.net_id == parked && t.new_owner == PlayerId(2)),
            "second-nearest under-quota player must claim unowned vehicle"
        );
        assert_eq!(auth.owner_of(parked), Some(PlayerId(2)));
    }

    #[test]
    fn audit_infinity_migration_protects_seated_driver_and_respects_quota() {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1u32;
        let (driven_id, _) = auth
            .register_or_update(
                PlayerId(1),
                VehicleState {
                    model: 0x1111,
                    pos: [300.0, 0.0, 0.0],
                    ..VehicleState::default()
                },
                &mut next_id,
            )
            .expect("register");
        assert_eq!(auth.try_reserve_seat(PlayerId(1), driven_id, 0), Ok(None));

        // Fill Player 1's remaining quota to MAX_VEHICLES_PER_PLAYER.
        for i in 1..MAX_VEHICLES_PER_PLAYER {
            let _ = auth
                .register_or_update(
                    PlayerId(1),
                    VehicleState {
                        model: 0x1111,
                        pos: [i as f32 * 5.0, 0.0, 0.0],
                        ..VehicleState::default()
                    },
                    &mut next_id,
                )
                .expect("quota fill");
        }
        let unowned = auth
            .spawn_server_vehicle(
                NetEntityId::NONE,
                0x2222,
                [1.0, 0.0, 0.0],
                0.0,
                0,
                0,
                &mut next_id,
            )
            .expect("unowned");

        let xfers = auth.check_infinity_migrations_with_epoch(&[
            (PlayerId(1), [0.0, 0.0, 0.0], 0),
            (PlayerId(2), [301.0, 0.0, 0.0], 0),
        ]);
        assert!(
            xfers.iter().all(|t| t.net_id != driven_id),
            "Infinity migration must not rip ownership from a seated driver"
        );
        assert_eq!(auth.owner_of(driven_id), Some(PlayerId(1)));
        assert!(
            xfers.iter().all(|t| t.net_id != unowned),
            "Infinity unowned claim must not push Player 1 over MAX_VEHICLES_PER_PLAYER"
        );
        assert_eq!(auth.owner_of(unowned), Some(PlayerId::NONE));
    }

    #[test]
    fn dynamic_entity_caps_scale_from_64p_to_512p_and_allow_over_256_vehicles() {
        assert_eq!(
            DynamicEntityCaps::for_max_players(32),
            DynamicEntityCaps {
                max_vehicles: 256,
                max_peds: 128,
                max_props: 512,
            }
        );
        assert_eq!(
            DynamicEntityCaps::for_max_players(256),
            DynamicEntityCaps {
                max_vehicles: 1024,
                max_peds: 512,
                max_props: 2048,
            }
        );
        assert_eq!(
            DynamicEntityCaps::for_max_players(512),
            DynamicEntityCaps {
                max_vehicles: 2048,
                max_peds: 1024,
                max_props: 4096,
            }
        );
        assert_eq!(
            DynamicEntityCaps::for_max_players(1024),
            DynamicEntityCaps {
                max_vehicles: 2048,
                max_peds: 1024,
                max_props: 4096,
            }
        );

        let mut auth = EntityAuthority::with_max_players(256);
        let mut next_id = 1u32;
        for i in 0..300u32 {
            let spawned = auth.spawn_server_vehicle(
                NetEntityId::NONE,
                0x1111,
                [i as f32 * 5.0, 0.0, 10.0],
                0.0,
                0,
                0,
                &mut next_id,
            );
            assert!(
                spawned.is_some(),
                "256p dynamic cap (1024 vehicles) must allow vehicle #{i}"
            );
        }
        assert_eq!(auth.len(), 300);
    }

    #[test]
    fn p0_1_p1_3_p1_7_filtered_disconnect_exit_exact_epoch_and_bit31_id_guard() {
        let mut auth = EntityAuthority::new();
        // Bit 31 (PLAYER_SCOPE_TAG) must NEVER be allocated even if next_id approaches 0x8000_0000.
        let mut next_id = 0x7FFF_FFFFu32;
        let v1 = auth
            .spawn_server_vehicle(
                NetEntityId::NONE,
                0x1111,
                [0.0, 0.0, 0.0],
                0.0,
                0,
                0,
                &mut next_id,
            )
            .unwrap();
        let v2 = auth
            .spawn_server_vehicle(
                NetEntityId::NONE,
                0x1111,
                [10.0, 0.0, 0.0],
                0.0,
                0,
                0,
                &mut next_id,
            )
            .unwrap();
        assert_eq!(v1.raw() & 0x8000_0000, 0);
        assert_eq!(v2.raw() & 0x8000_0000, 0);
        assert_eq!(v2.raw(), 1);

        // Assign v1 to PlayerId(1), verify exact epoch enforcement rejects future epochs too!
        let mut st = auth.vehicle(v1).unwrap().clone();
        st.owner = PlayerId(1);
        let (_, ep) = auth
            .apply_vehicle_update_with_epoch(
                PlayerId(1),
                0,
                Some([0.0, 0.0, 0.0]),
                1,
                st.clone(),
                0.1,
                &mut next_id,
            )
            .unwrap();
        let future_err = auth
            .apply_vehicle_update_with_epoch(
                PlayerId(1),
                0,
                Some([0.0, 0.0, 0.0]),
                ep + 5,
                st,
                0.1,
                &mut next_id,
            )
            .expect_err("future epoch must be rejected");
        assert!(matches!(future_err, VehicleAuthError::StaleEpoch { .. }));

        // Filtered exit handoff skips un-spawned peer PlayerId(2) and picks ACKed peer PlayerId(3).
        let candidates = vec![
            (PlayerId(2), [1.0, 0.0, 0.0], 0),
            (PlayerId(3), [25.0, 0.0, 0.0], 0),
        ];
        let transfer = auth
            .handoff_on_vehicle_exit_mode_filtered(PlayerId(1), v1, &candidates, true, |pid, _| {
                pid == PlayerId(3)
            })
            .expect("exit handoff should pick ACKed peer 3");
        assert_eq!(transfer.new_owner, PlayerId(3));

        // Filtered disconnect migration also respects can_own predicate.
        let disc = auth.migrate_all_on_disconnect_with_epoch_filtered(
            PlayerId(3),
            &[(PlayerId(2), [2.0, 0.0, 0.0], 0)],
            |_, _| false,
        );
        assert_eq!(disc.len(), 1);
        assert_eq!(disc[0].new_owner, PlayerId::NONE);
    }
}
