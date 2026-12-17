//! Server-authoritative shared on-foot NPC registry, epoch-fenced ownership, and scoped relay.
//!
//! Each `V3_SHARED_NPCS` client owns up to [`MAX_OWNED_NPCS_PER_PLAYER`] (24) nearest on-foot NPCs
//! within [`SHARED_NPC_SCOPE_RADIUS_M`] (120 m). Ownership leases live in [`EntityAuthority`] so
//! shared NPCs reuse the exact T-008 monotonic `owner_epoch` fencing and `EVENT_LMP3_OWNERSHIP_EPOCH`
//! transfer stream used by vehicles.

use std::collections::{BTreeMap, HashMap};

use americasm_proto::{
    LocalNpcBatch, MAX_NPC_COORD_ABS, MAX_NPCS_PER_SNAPSHOT_PACKET, MAX_OWNED_NPCS_PER_PLAYER,
    NetEntityId, NpcAssignment, NpcDamageWire, PlayerId, SHARED_NPC_MIGRATION_HYSTERESIS_M,
    SHARED_NPC_OWNER_STALE_SECS, SHARED_NPC_SCOPE_RADIUS_M, SharedNpcState, npc_flags,
    npc_vel_is_nonzero,
};

use crate::entity_authority::{EntityAuthority, EpochOwnershipTransfer, VehicleAuthError};

/// Spatial deduplication radius (meters) for newly reported ambient NPCs of the same model.
pub const NPC_DEDUP_SAME_MODEL_RADIUS_M: f32 = 2.5;
/// Tight overlap deduplication radius (meters) regardless of model hash.
pub const NPC_DEDUP_ANY_MODEL_RADIUS_M: f32 = 1.2;
/// Maximum shared NPCs permitted inside one 120 m spatial zone (same routing bucket).
pub const MAX_SHARED_NPCS_PER_ZONE: usize = 48;
/// Default global cap floor for shared NPCs (dynamically scaled by `max_players * 24`, capped at 1024).
pub const MIN_GLOBAL_SHARED_NPCS: usize = 192;
pub const MAX_GLOBAL_SHARED_NPCS: usize = 1024;
/// Seconds a dead shared NPC lingers so nearby viewers observe the death before despawn cleanup.
pub const NPC_CORPSE_LINGER_SECS: u64 = 8;
/// Seconds without owner updates before migrating or pruning a stale shared NPC.
pub const NPC_OWNER_STALE_SECS: u64 = SHARED_NPC_OWNER_STALE_SECS;
/// Maximum distance (meters) between attacker and target NPC accepted for routed damage.
pub const MAX_NPC_DAMAGE_RANGE_M: f32 = 160.0;
/// Maximum damage reports accepted per attacker per second (anti-spam).
pub const MAX_NPC_DAMAGE_REPORTS_PER_SEC: u32 = 16;
/// Least time (milliseconds) between two "the server no longer has this NPC" notices to one
/// owner. The owner keeps reporting until the notice arrives, so a skipped one is sent again.
pub const NPC_DROPPED_NOTICE_INTERVAL_MS: u64 = 400;

const SCOPE_RADIUS_SQ: f32 = SHARED_NPC_SCOPE_RADIUS_M * SHARED_NPC_SCOPE_RADIUS_M;
const MIGRATE_RADIUS_M: f32 = SHARED_NPC_SCOPE_RADIUS_M + SHARED_NPC_MIGRATION_HYSTERESIS_M;
const MIGRATE_RADIUS_SQ: f32 = MIGRATE_RADIUS_M * MIGRATE_RADIUS_M;

/// One server-authoritative shared on-foot NPC tracked by [`SharedNpcManager`].
#[derive(Clone, Debug, PartialEq)]
pub struct AuthoritativeSharedNpc {
    pub net_id: NetEntityId,
    pub owner: PlayerId,
    pub owner_epoch: u32,
    pub routing_bucket: u32,
    pub model: u64,
    pub pos: [f32; 3],
    pub heading: f32,
    pub vel: [f32; 3],
    pub health: u8,
    pub flags: u8,
    pub last_update_tick: u64,
    pub dead_since_tick: Option<u64>,
    pub owner_local_id: Option<u32>,
}

/// Per-viewer tracking entry for one replicated shared NPC so unchanged fields and redundant
/// updates are suppressed on the wire while late-joiners immediately receive full descriptors.
#[derive(Copy, Clone, Debug)]
struct ViewerNpcTrack {
    last_sent_tick: u64,
    last_model_tick: u64,
    last_owner: PlayerId,
    last_epoch: u32,
    last_pos: [f32; 3],
    last_heading: f32,
    last_health: u8,
    last_flags: u8,
}

/// Per-client shared NPC replication state kept inside `ClientSlot`.
#[derive(Clone, Debug, Default)]
pub struct ViewerNpcState {
    known: HashMap<NetEntityId, ViewerNpcTrack>,
    damage_window_tick: u64,
    damage_window_count: u32,
    last_dropped_notice_tick: Option<u64>,
}

impl ViewerNpcState {
    pub fn clear(&mut self) {
        self.known.clear();
        self.damage_window_tick = 0;
        self.damage_window_count = 0;
        self.last_dropped_notice_tick = None;
    }

    pub fn known_count(&self) -> usize {
        self.known.len()
    }

    /// Returns `true`, and starts the wait for the next one, when this owner may be told now
    /// that the server no longer has NPCs it still reports.
    pub fn allow_dropped_notice(&mut self, server_tick: u64, tick_rate_hz: u32) -> bool {
        let hz = u64::from(tick_rate_hz.max(1));
        let min_ticks = (hz.saturating_mul(NPC_DROPPED_NOTICE_INTERVAL_MS) / 1_000).max(1);
        if self
            .last_dropped_notice_tick
            .is_some_and(|last| server_tick.saturating_sub(last) < min_ticks)
        {
            return false;
        }
        self.last_dropped_notice_tick = Some(server_tick);
        true
    }
}

/// Outcome returned by [`SharedNpcManager::ingest_local_batch`].
#[derive(Clone, Debug, Default)]
pub struct NpcIngestOutcome {
    pub assignments: Vec<NpcAssignment>,
    pub updated: usize,
    pub stale_epoch_rejects: usize,
    pub non_owner_rejects: usize,
    pub dedup_skips: usize,
    /// Ids the owner still reports although the server no longer has that NPC (it was pruned
    /// as stale or its corpse time ran out). The owner is told, so it stops naming a dead id
    /// and registers the pedestrian again instead of having every update thrown away.
    pub dropped_net_ids: Vec<NetEntityId>,
}

/// Outcome returned by [`SharedNpcManager::migrate_and_prune`] or [`SharedNpcManager::on_owner_disconnect`].
#[derive(Clone, Debug, Default)]
pub struct NpcMaintenanceOutcome {
    pub transfers: Vec<(u32, EpochOwnershipTransfer)>,
    pub despawned: Vec<NetEntityId>,
}

/// Outcome returned by [`SharedNpcManager::build_viewer_snapshot`].
#[derive(Clone, Debug, Default)]
pub struct ViewerNpcSnapshotOutcome {
    pub updates: Vec<SharedNpcState>,
    pub despawns: Vec<NetEntityId>,
}

/// Reusable scratch buffers for [`SharedNpcManager::build_viewer_snapshot_into`] so per-tick
/// viewer snapshot generation performs zero steady-state heap allocations.
#[derive(Clone, Debug, Default)]
pub struct ViewerSnapshotScratch {
    in_scope: Vec<(f32, NetEntityId)>,
    pub updates: Vec<SharedNpcState>,
    pub despawns: Vec<NetEntityId>,
}

impl ViewerSnapshotScratch {
    pub fn with_capacity() -> Self {
        Self {
            in_scope: Vec::with_capacity(MAX_NPCS_PER_SNAPSHOT_PACKET * 2),
            updates: Vec::with_capacity(MAX_NPCS_PER_SNAPSHOT_PACKET),
            despawns: Vec::with_capacity(8),
        }
    }

    pub fn clear(&mut self) {
        self.in_scope.clear();
        self.updates.clear();
        self.despawns.clear();
    }
}

/// Rejection reasons for [`SharedNpcManager::validate_and_route_damage`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum NpcDamageReject {
    AttackerDead,
    UnknownNpc,
    DifferentBucket,
    AlreadyDead,
    SelfOwned,
    OutOfRange,
    ZeroDamage,
    RateLimited,
}

/// Authoritative per-hit shared NPC damage cap (`1..=100`) derived strictly from the attacker's
/// server-known held weapon (`PlayerState::weapon_hash`). Never trusts client-claimed damage
/// values above the held weapon class ceiling or forged weapon hashes.
pub fn max_npc_damage_for_weapon(attacker_weapon_hash: u32) -> u8 {
    use americasm_proto::game_weapons::{WeaponGroup, weapon_group};
    match attacker_weapon_hash {
        0 => 15,
        // Known legacy weapon hash aliases matching `lag_comp::weapon_profile`.
        0x1b06_d571 | 0x5ef9_fec4 => 50,
        0x22d8_fe39 => 45,
        0x1353_2244 | 0x2be6_766b | 0xbfefff6d | 0x83bf_0278 => 48,
        0x1d07_3a89 | 0x7846_a318 => 70,
        0x05fc_3c11 | 0x0c47_2fe2 => 100,
        other => match weapon_group(other) {
            Some(WeaponGroup::Unarmed | WeaponGroup::StunGun) => 15,
            Some(WeaponGroup::Melee) => 25,
            Some(WeaponGroup::Pistol | WeaponGroup::Revolver) => 50,
            Some(WeaponGroup::Smg | WeaponGroup::Rifle | WeaponGroup::Heavy) => 48,
            Some(WeaponGroup::Shotgun) => 70,
            Some(WeaponGroup::Thrown) => 60,
            Some(WeaponGroup::Sniper | WeaponGroup::Launcher) => 100,
            None => 25,
        },
    }
}

/// Authoritative maximum distance (meters) allowed for a shared NPC hit based on the attacker's
/// held weapon class, strictly bounded by [`MAX_NPC_DAMAGE_RANGE_M`].
pub fn max_npc_damage_range_for_weapon(attacker_weapon_hash: u32) -> f32 {
    use americasm_proto::game_weapons::{WeaponGroup, weapon_group};
    if attacker_weapon_hash == 0
        || matches!(
            weapon_group(attacker_weapon_hash),
            Some(WeaponGroup::Unarmed | WeaponGroup::Melee)
        )
    {
        // Short melee reach with a modest latency margin for walking NPCs.
        return 6.0;
    }
    crate::lag_comp::weapon_profile(attacker_weapon_hash)
        .max_range_m
        .min(MAX_NPC_DAMAGE_RANGE_M)
}

/// Server-authoritative shared on-foot NPC manager.
pub struct SharedNpcManager {
    max_global_npcs: usize,
    npcs: BTreeMap<NetEntityId, AuthoritativeSharedNpc>,
    owner_local_map: HashMap<(PlayerId, u32), NetEntityId>,
    pub stale_epoch_rejects_total: u64,
    pub migrations_total: u64,
    pub damage_routed_total: u64,
}

impl Default for SharedNpcManager {
    fn default() -> Self {
        Self::with_max_players(64)
    }
}

impl SharedNpcManager {
    pub fn with_max_players(max_players: u16) -> Self {
        let cap = (usize::from(max_players).saturating_mul(MAX_OWNED_NPCS_PER_PLAYER))
            .clamp(MIN_GLOBAL_SHARED_NPCS, MAX_GLOBAL_SHARED_NPCS);
        Self {
            max_global_npcs: cap,
            npcs: BTreeMap::new(),
            owner_local_map: HashMap::new(),
            stale_epoch_rejects_total: 0,
            migrations_total: 0,
            damage_routed_total: 0,
        }
    }

    pub fn set_max_players(&mut self, max_players: u16) {
        self.max_global_npcs = (usize::from(max_players).saturating_mul(MAX_OWNED_NPCS_PER_PLAYER))
            .clamp(MIN_GLOBAL_SHARED_NPCS, MAX_GLOBAL_SHARED_NPCS);
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.npcs.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.npcs.is_empty()
    }

    #[inline]
    pub fn contains(&self, net_id: NetEntityId) -> bool {
        self.npcs.contains_key(&net_id)
    }

    #[inline]
    pub fn get(&self, net_id: NetEntityId) -> Option<&AuthoritativeSharedNpc> {
        self.npcs.get(&net_id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &AuthoritativeSharedNpc> {
        self.npcs.values()
    }

    pub fn owned_count(&self, owner: PlayerId) -> usize {
        self.npcs.values().filter(|n| n.owner == owner).count()
    }

    /// Ingests an owner's `LocalNpcBatch`, enforcing nearest-24-within-120m caps, T-008 monotonic
    /// `owner_epoch` fencing, spatial deduplication, and zone density limits.
    #[allow(clippy::too_many_arguments)]
    pub fn ingest_local_batch(
        &mut self,
        owner: PlayerId,
        bucket: u32,
        owner_pos: [f32; 3],
        batch: &LocalNpcBatch,
        server_tick: u64,
        auth: &mut EntityAuthority,
        mut alloc_id: impl FnMut(&EntityAuthority) -> NetEntityId,
    ) -> NpcIngestOutcome {
        let mut out = NpcIngestOutcome::default();
        if !owner.is_valid() || !is_valid_pos(owner_pos) {
            return out;
        }

        // Filter to valid, finite, within-range entries, sort nearest first, cap at 24.
        let mut candidates: Vec<(f32, &americasm_proto::LocalNpcEntry)> = batch
            .npcs
            .iter()
            .filter_map(|entry| {
                if !is_valid_pos(entry.pos)
                    || !entry.heading.is_finite()
                    || !entry.vel.iter().all(|v| v.is_finite())
                {
                    return None;
                }
                let d2 = dist_sq(owner_pos, entry.pos);
                let max_sq = if entry.net_id.is_valid() {
                    MIGRATE_RADIUS_SQ
                } else {
                    SCOPE_RADIUS_SQ
                };
                (d2 <= max_sq).then_some((d2, entry))
            })
            .collect();
        candidates.sort_by(|a, b| a.0.total_cmp(&b.0));
        candidates.truncate(MAX_OWNED_NPCS_PER_PLAYER);

        for (_, entry) in candidates {
            let mut resolved_net_id = entry.net_id;
            let mut resolved_epoch = entry.owner_epoch;

            // If client has not received its `NpcAssignment` yet, deduplicate by `(owner, local_id)`.
            if !resolved_net_id.is_valid()
                && entry.local_id != 0
                && let Some(&existing_id) = self.owner_local_map.get(&(owner, entry.local_id))
                && let Some(existing) = self.npcs.get(&existing_id)
                && existing.owner == owner
            {
                resolved_net_id = existing_id;
                resolved_epoch = existing.owner_epoch;
                out.assignments.push(NpcAssignment {
                    local_id: entry.local_id,
                    net_id: existing_id,
                    owner_epoch: existing.owner_epoch,
                });
            }

            if resolved_net_id.is_valid() {
                if !self.npcs.contains_key(&resolved_net_id) {
                    out.non_owner_rejects += 1;
                    out.dropped_net_ids.push(resolved_net_id);
                    continue;
                }
                // Epoch-fenced authoritative owner update.
                match auth.validate_owner_epoch(resolved_net_id, owner, resolved_epoch) {
                    Ok(cur_epoch) => {
                        if let Some(npc) = self.npcs.get_mut(&resolved_net_id) {
                            npc.owner_epoch = cur_epoch;
                            npc.routing_bucket = bucket;
                            if entry.model != 0 {
                                npc.model = entry.model;
                            }
                            npc.pos = entry.pos;
                            npc.heading = entry.heading;
                            npc.vel = entry.vel;
                            npc.health = entry.health.min(100);
                            npc.flags = entry.flags & npc_flags::ALL_KNOWN;
                            if npc.health == 0 {
                                npc.flags |= npc_flags::DEAD;
                            }
                            if (npc.flags & npc_flags::DEAD) != 0 && npc.dead_since_tick.is_none() {
                                npc.dead_since_tick = Some(server_tick);
                            }
                            npc.last_update_tick = server_tick;
                            out.updated += 1;
                        }
                    }
                    Err(VehicleAuthError::StaleEpoch { .. }) => {
                        out.stale_epoch_rejects += 1;
                        self.stale_epoch_rejects_total =
                            self.stale_epoch_rejects_total.saturating_add(1);
                    }
                    Err(_) => {
                        out.non_owner_rejects += 1;
                    }
                }
                continue;
            }

            // Newly discovered ambient NPC: enforce owner quota, global cap, dedup, and zone cap.
            if entry.model == 0 || self.npcs.len() >= self.max_global_npcs {
                continue;
            }
            if self.owned_count(owner) >= MAX_OWNED_NPCS_PER_PLAYER {
                continue;
            }
            let same_model_sq = NPC_DEDUP_SAME_MODEL_RADIUS_M * NPC_DEDUP_SAME_MODEL_RADIUS_M;
            let any_model_sq = NPC_DEDUP_ANY_MODEL_RADIUS_M * NPC_DEDUP_ANY_MODEL_RADIUS_M;
            let mut zone_count = 0usize;
            let mut duplicate = false;
            for existing in self.npcs.values() {
                if existing.routing_bucket != bucket {
                    continue;
                }
                let d2 = dist_sq(existing.pos, entry.pos);
                if d2 <= SCOPE_RADIUS_SQ {
                    zone_count += 1;
                }
                if d2 <= any_model_sq || (existing.model == entry.model && d2 <= same_model_sq) {
                    duplicate = true;
                    break;
                }
            }
            if duplicate {
                out.dedup_skips += 1;
                continue;
            }
            if zone_count >= MAX_SHARED_NPCS_PER_ZONE {
                continue;
            }

            let net_id = alloc_id(auth);
            if !net_id.is_valid() {
                continue;
            }
            let owner_epoch = auth.register_shared_npc_lease(net_id, owner, bucket);
            let mut flags = entry.flags & npc_flags::ALL_KNOWN;
            let health = entry.health.min(100);
            if health == 0 {
                flags |= npc_flags::DEAD;
            }
            let dead_since_tick = ((flags & npc_flags::DEAD) != 0).then_some(server_tick);
            let owner_local_id = (entry.local_id != 0).then_some(entry.local_id);
            if let Some(lid) = owner_local_id {
                self.owner_local_map.insert((owner, lid), net_id);
            }
            self.npcs.insert(
                net_id,
                AuthoritativeSharedNpc {
                    net_id,
                    owner,
                    owner_epoch,
                    routing_bucket: bucket,
                    model: entry.model,
                    pos: entry.pos,
                    heading: entry.heading,
                    vel: entry.vel,
                    health,
                    flags,
                    last_update_tick: server_tick,
                    dead_since_tick,
                    owner_local_id,
                },
            );
            out.assignments.push(NpcAssignment {
                local_id: entry.local_id,
                net_id,
                owner_epoch,
            });
        }

        out
    }

    /// Migrates or cleans up all NPCs owned by a disconnecting player.
    ///
    /// `remaining_peers` contains `(player_id, pos, routing_bucket, supports_shared_npcs)` for all
    /// remaining connected players.
    pub fn on_owner_disconnect(
        &mut self,
        disconnected: PlayerId,
        remaining_peers: &[(PlayerId, [f32; 3], u32, bool)],
        server_tick: u64,
        auth: &mut EntityAuthority,
    ) -> NpcMaintenanceOutcome {
        let mut out = NpcMaintenanceOutcome::default();
        self.owner_local_map
            .retain(|&(pid, _), _| pid != disconnected);

        let owned_ids: Vec<NetEntityId> = self
            .npcs
            .values()
            .filter(|n| n.owner == disconnected)
            .map(|n| n.net_id)
            .collect();
        if owned_ids.is_empty() {
            return out;
        }

        let mut owner_counts = self.build_owner_counts();
        for net_id in owned_ids {
            let Some((bucket, pos)) = self.npcs.get(&net_id).map(|n| (n.routing_bucket, n.pos))
            else {
                continue;
            };
            if let Some(new_owner) =
                pick_migration_candidate(disconnected, bucket, pos, remaining_peers, &owner_counts)
                && let Some(transfer) =
                    auth.migrate_shared_npc_lease(net_id, new_owner, "owner_disconnect")
            {
                if let Some(npc) = self.npcs.get_mut(&net_id) {
                    npc.owner = new_owner;
                    npc.owner_epoch = transfer.owner_epoch;
                    npc.owner_local_id = None;
                    npc.last_update_tick = server_tick;
                }
                *owner_counts.entry(new_owner).or_insert(0) += 1;
                self.migrations_total = self.migrations_total.saturating_add(1);
                out.transfers.push((bucket, transfer));
                continue;
            }
            self.remove_npc(net_id, auth);
            out.despawned.push(net_id);
        }

        out
    }

    /// Periodic maintenance: migrates NPCs whose owner moved beyond `120 m + 15 m` hysteresis,
    /// changed routing bucket, or stopped updating; prunes expired corpses and orphan NPCs.
    pub fn migrate_and_prune(
        &mut self,
        server_tick: u64,
        tick_rate_hz: u32,
        peers: &[(PlayerId, [f32; 3], u32, bool)],
        auth: &mut EntityAuthority,
    ) -> NpcMaintenanceOutcome {
        let mut out = NpcMaintenanceOutcome::default();
        if self.npcs.is_empty() {
            return out;
        }
        let hz = u64::from(tick_rate_hz.max(1));
        let corpse_linger_ticks = hz.saturating_mul(NPC_CORPSE_LINGER_SECS);
        let stale_ticks = hz.saturating_mul(NPC_OWNER_STALE_SECS);

        let peer_lookup: HashMap<PlayerId, ([f32; 3], u32, bool)> = peers
            .iter()
            .map(|&(pid, pos, bucket, cap)| (pid, (pos, bucket, cap)))
            .collect();

        let ids: Vec<NetEntityId> = self.npcs.keys().copied().collect();
        let mut owner_counts = self.build_owner_counts();

        for net_id in ids {
            let Some(npc) = self.npcs.get(&net_id) else {
                continue;
            };
            if let Some(dead_at) = npc.dead_since_tick
                && server_tick.saturating_sub(dead_at) >= corpse_linger_ticks
            {
                self.remove_npc(net_id, auth);
                out.despawned.push(net_id);
                continue;
            }

            let owner = npc.owner;
            let bucket = npc.routing_bucket;
            let pos = npc.pos;
            let is_stale = server_tick.saturating_sub(npc.last_update_tick) >= stale_ticks;
            let migration_reason: Option<&'static str> = match peer_lookup.get(&owner) {
                None => Some("owner_missing"),
                Some(&(_, obucket, _)) if obucket != bucket => Some("owner_bucket_change"),
                Some(&(opos, _, _)) if dist_sq(opos, pos) > MIGRATE_RADIUS_SQ => {
                    Some("owner_out_of_range")
                }
                Some(_) if is_stale => Some("owner_stale"),
                _ => None,
            };

            let Some(reason) = migration_reason else {
                continue;
            };

            if let Some(new_owner) =
                pick_migration_candidate(owner, bucket, pos, peers, &owner_counts)
                && let Some(transfer) = auth.migrate_shared_npc_lease(net_id, new_owner, reason)
            {
                if let Some(old_cnt) = owner_counts.get_mut(&owner) {
                    *old_cnt = old_cnt.saturating_sub(1);
                }
                *owner_counts.entry(new_owner).or_insert(0) += 1;
                if let Some(npc_mut) = self.npcs.get_mut(&net_id) {
                    if let Some(lid) = npc_mut.owner_local_id.take() {
                        self.owner_local_map.remove(&(owner, lid));
                    }
                    npc_mut.owner = new_owner;
                    npc_mut.owner_epoch = transfer.owner_epoch;
                    npc_mut.last_update_tick = server_tick;
                }
                self.migrations_total = self.migrations_total.saturating_add(1);
                out.transfers.push((bucket, transfer));
            } else {
                if let Some(old_cnt) = owner_counts.get_mut(&owner) {
                    *old_cnt = old_cnt.saturating_sub(1);
                }
                self.remove_npc(net_id, auth);
                out.despawned.push(net_id);
            }
        }

        out
    }

    /// Builds the scoped, LOD-paced `CompactNpcSnapshot` delta and out-of-scope despawn list for
    /// one `V3_SHARED_NPCS` viewer into reusable `scratch` buffers (zero per-tick per-viewer
    /// scratch allocations in steady state).
    #[allow(clippy::too_many_arguments)]
    pub fn build_viewer_snapshot_into(
        &self,
        viewer_id: PlayerId,
        viewer_pos: [f32; 3],
        viewer_bucket: u32,
        server_tick: u64,
        tick_rate_hz: u32,
        viewer_state: &mut ViewerNpcState,
        scratch: &mut ViewerSnapshotScratch,
    ) {
        scratch.clear();
        if !is_valid_pos(viewer_pos) {
            return;
        }

        // Gather all non-self-owned NPCs in same routing bucket within 120 m, nearest 24 first.
        for npc in self.npcs.values() {
            if npc.routing_bucket != viewer_bucket || npc.owner == viewer_id {
                continue;
            }
            let d2 = dist_sq(viewer_pos, npc.pos);
            if d2 <= SCOPE_RADIUS_SQ {
                scratch.in_scope.push((d2, npc.net_id));
            }
        }
        scratch
            .in_scope
            .sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        scratch.in_scope.truncate(MAX_NPCS_PER_SNAPSHOT_PACKET);

        // `in_scope.len() <= 24`: linear scan over u32 IDs avoids per-viewer `HashSet` builds.
        // An NPC that left the list because this viewer now owns it is not a despawn: the
        // viewer's game keeps simulating it, and a despawn would make it drop the id it was
        // just handed.
        let in_scope = &scratch.in_scope;
        let despawns = &mut scratch.despawns;
        let npcs = &self.npcs;
        viewer_state.known.retain(|&nid, _| {
            if in_scope.iter().any(|&(_, id)| id == nid) {
                true
            } else {
                if npcs.get(&nid).is_none_or(|npc| npc.owner != viewer_id) {
                    despawns.push(nid);
                }
                false
            }
        });

        let hz = u64::from(tick_rate_hz.max(1));
        let near_interval = (hz / 10).max(1); // ~10 Hz within 40 m
        let mid_interval = (hz / 5).max(1); // ~5 Hz within 40..80 m
        let far_interval = (hz / 2).max(1); // ~2 Hz within 80..120 m
        let idle_interval = hz.saturating_mul(2).max(1); // 0.5 Hz stationary heartbeat
        let model_refresh_interval = hz.saturating_mul(4).max(1); // 0.25 Hz model safety refresh

        for &(d2, net_id) in &scratch.in_scope {
            let Some(npc) = self.npcs.get(&net_id) else {
                continue;
            };
            let track = viewer_state.known.get(&npc.net_id).copied();
            let first_sight = track.is_none();
            let owner_changed =
                track.is_some_and(|t| t.last_owner != npc.owner || t.last_epoch != npc.owner_epoch);
            let vital_changed =
                track.is_some_and(|t| t.last_health != npc.health || t.last_flags != npc.flags);
            let ticks_since_send =
                track.map_or(u64::MAX, |t| server_tick.saturating_sub(t.last_sent_tick));
            let ticks_since_model =
                track.map_or(u64::MAX, |t| server_tick.saturating_sub(t.last_model_tick));

            let moved = track.is_some_and(|t| {
                dist_sq(t.last_pos, npc.pos) >= 0.06 * 0.06
                    || angle_diff(t.last_heading, npc.heading) >= 0.04
                    || npc_vel_is_nonzero(npc.vel)
            });

            let lod_interval = if moved {
                if d2 <= 40.0 * 40.0 {
                    near_interval
                } else if d2 <= 80.0 * 80.0 {
                    mid_interval
                } else {
                    far_interval
                }
            } else {
                idle_interval
            };

            let need_model = first_sight || ticks_since_model >= model_refresh_interval;
            let should_send =
                first_sight || owner_changed || vital_changed || ticks_since_send >= lod_interval;
            if !should_send {
                continue;
            }

            let include_owner_epoch = first_sight || owner_changed;
            scratch.updates.push(SharedNpcState {
                net_id: npc.net_id,
                owner: if include_owner_epoch {
                    npc.owner
                } else {
                    PlayerId::NONE
                },
                owner_epoch: if include_owner_epoch {
                    npc.owner_epoch
                } else {
                    0
                },
                model: if need_model { npc.model } else { 0 },
                pos: npc.pos,
                heading: npc.heading,
                vel: npc.vel,
                health: npc.health,
                flags: npc.flags,
            });

            viewer_state.known.insert(
                npc.net_id,
                ViewerNpcTrack {
                    last_sent_tick: server_tick,
                    last_model_tick: if need_model {
                        server_tick
                    } else {
                        track.map_or(server_tick, |t| t.last_model_tick)
                    },
                    last_owner: npc.owner,
                    last_epoch: npc.owner_epoch,
                    last_pos: npc.pos,
                    last_heading: npc.heading,
                    last_health: npc.health,
                    last_flags: npc.flags,
                },
            );
        }
    }

    /// Convenience wrapper around [`Self::build_viewer_snapshot_into`] for tests and one-off callers.
    pub fn build_viewer_snapshot(
        &self,
        viewer_id: PlayerId,
        viewer_pos: [f32; 3],
        viewer_bucket: u32,
        server_tick: u64,
        tick_rate_hz: u32,
        viewer_state: &mut ViewerNpcState,
    ) -> ViewerNpcSnapshotOutcome {
        let mut scratch = ViewerSnapshotScratch::default();
        self.build_viewer_snapshot_into(
            viewer_id,
            viewer_pos,
            viewer_bucket,
            server_tick,
            tick_rate_hz,
            viewer_state,
            &mut scratch,
        );
        ViewerNpcSnapshotOutcome {
            updates: scratch.updates,
            despawns: scratch.despawns,
        }
    }

    /// Validates an attacker's damage report on a remote NPC copy — requiring the attacker to be
    /// alive and capping damage & reach strictly by the attacker's server-known held weapon class —
    /// and returns the authoritative `(owner_player_id, stamped_damage)` to forward reliably.
    #[allow(clippy::too_many_arguments)]
    pub fn validate_and_route_damage(
        &mut self,
        attacker: PlayerId,
        attacker_pos: [f32; 3],
        attacker_bucket: u32,
        attacker_alive: bool,
        attacker_weapon_hash: u32,
        report: &NpcDamageWire,
        server_tick: u64,
        tick_rate_hz: u32,
        attacker_state: &mut ViewerNpcState,
    ) -> Result<(PlayerId, NpcDamageWire), NpcDamageReject> {
        if !attacker_alive {
            return Err(NpcDamageReject::AttackerDead);
        }
        let hz = u64::from(tick_rate_hz.max(1));
        if server_tick.saturating_sub(attacker_state.damage_window_tick) >= hz {
            attacker_state.damage_window_tick = server_tick;
            attacker_state.damage_window_count = 0;
        }
        if attacker_state.damage_window_count >= MAX_NPC_DAMAGE_REPORTS_PER_SEC {
            return Err(NpcDamageReject::RateLimited);
        }
        if report.damage == 0 {
            return Err(NpcDamageReject::ZeroDamage);
        }
        let Some(npc) = self.npcs.get(&report.net_id) else {
            return Err(NpcDamageReject::UnknownNpc);
        };
        if npc.routing_bucket != attacker_bucket {
            return Err(NpcDamageReject::DifferentBucket);
        }
        if (npc.flags & npc_flags::DEAD) != 0 || npc.health == 0 {
            return Err(NpcDamageReject::AlreadyDead);
        }
        if npc.owner == attacker {
            return Err(NpcDamageReject::SelfOwned);
        }
        let max_range = max_npc_damage_range_for_weapon(attacker_weapon_hash);
        if !is_valid_pos(attacker_pos) || dist_sq(attacker_pos, npc.pos) > max_range * max_range {
            return Err(NpcDamageReject::OutOfRange);
        }

        let weapon_damage_cap = max_npc_damage_for_weapon(attacker_weapon_hash);
        let clamped_damage = report.damage.min(weapon_damage_cap);

        attacker_state.damage_window_count = attacker_state.damage_window_count.saturating_add(1);
        self.damage_routed_total = self.damage_routed_total.saturating_add(1);
        let forward = NpcDamageWire {
            net_id: npc.net_id,
            owner_epoch: npc.owner_epoch,
            attacker,
            damage: clamped_damage,
            weapon_hash: attacker_weapon_hash,
            hit_pos: report.hit_pos,
        };
        Ok((npc.owner, forward))
    }

    fn build_owner_counts(&self) -> HashMap<PlayerId, usize> {
        let mut counts = HashMap::new();
        for npc in self.npcs.values() {
            *counts.entry(npc.owner).or_insert(0) += 1;
        }
        counts
    }

    fn remove_npc(&mut self, net_id: NetEntityId, auth: &mut EntityAuthority) {
        if let Some(removed) = self.npcs.remove(&net_id)
            && let Some(lid) = removed.owner_local_id
        {
            self.owner_local_map.remove(&(removed.owner, lid));
        }
        auth.remove_shared_npc_lease(net_id);
    }
}

fn pick_migration_candidate(
    exclude_owner: PlayerId,
    bucket: u32,
    pos: [f32; 3],
    peers: &[(PlayerId, [f32; 3], u32, bool)],
    owner_counts: &HashMap<PlayerId, usize>,
) -> Option<PlayerId> {
    peers
        .iter()
        .filter(|&&(pid, ppos, pbucket, supports_npcs)| {
            supports_npcs
                && pid.is_valid()
                && pid != exclude_owner
                && pbucket == bucket
                && is_valid_pos(ppos)
                && owner_counts.get(&pid).copied().unwrap_or(0) < MAX_OWNED_NPCS_PER_PLAYER
        })
        .filter_map(|&(pid, ppos, _, _)| {
            let d2 = dist_sq(ppos, pos);
            (d2 <= SCOPE_RADIUS_SQ).then_some((d2, pid))
        })
        .min_by(|(da, pa), (db, pb)| da.total_cmp(db).then_with(|| pa.cmp(pb)))
        .map(|(_, pid)| pid)
}

#[inline]
fn is_valid_pos(p: [f32; 3]) -> bool {
    p.iter()
        .all(|v| v.is_finite() && v.abs() <= MAX_NPC_COORD_ABS)
}

#[inline]
fn dist_sq(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    dx * dx + dy * dy + dz * dz
}

#[inline]
fn angle_diff(a: f32, b: f32) -> f32 {
    let mut d = (a - b) % std::f32::consts::TAU;
    if d > std::f32::consts::PI {
        d -= std::f32::consts::TAU;
    } else if d < -std::f32::consts::PI {
        d += std::f32::consts::TAU;
    }
    d.abs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use americasm_proto::LocalNpcEntry;

    fn make_entry(local_id: u32, model: u64, x: f32) -> LocalNpcEntry {
        LocalNpcEntry {
            local_id,
            net_id: NetEntityId::NONE,
            owner_epoch: 0,
            model,
            pos: [x, 0.0, 20.0],
            heading: 0.5,
            vel: [1.2, 0.0, 0.0],
            health: 100,
            flags: npc_flags::WALKING,
        }
    }

    #[test]
    fn nearest_24_within_120m_enforced_and_deduplicated() {
        let mut mgr = SharedNpcManager::with_max_players(32);
        let mut auth = EntityAuthority::with_max_players(32);
        let mut next_id = 100u32;
        let mut alloc = |_: &EntityAuthority| {
            let id = NetEntityId(next_id);
            next_id += 1;
            id
        };

        // Submit 30 NPCs: 26 inside 120 m, 4 beyond 120 m.
        let mut npcs = Vec::new();
        for i in 0..30u32 {
            let x = if i < 26 {
                3.0 + (i as f32) * 4.0 // 3..=103 m
            } else {
                130.0 + (i as f32) * 5.0 // > 120 m
            };
            npcs.push(make_entry(i + 1, 0xABCD_0001 + u64::from(i), x));
        }
        let batch = LocalNpcBatch { tick_ms: 100, npcs };
        let res = mgr.ingest_local_batch(
            PlayerId(1),
            0,
            [0.0, 0.0, 20.0],
            &batch,
            10,
            &mut auth,
            &mut alloc,
        );
        assert_eq!(res.assignments.len(), MAX_OWNED_NPCS_PER_PLAYER);
        assert_eq!(mgr.len(), MAX_OWNED_NPCS_PER_PLAYER);
        // Furthest accepted must be the 24th nearest (x = 3 + 23*4 = 95 m), never > 120 m.
        for npc in mgr.iter() {
            assert!(npc.pos[0] <= 95.5, "unexpected far npc at {}", npc.pos[0]);
            assert_eq!(auth.owner_epoch(npc.net_id), Some(1));
        }
    }

    #[test]
    fn owner_disconnect_migrates_with_epoch_bump_and_rejects_stale_owner() {
        let mut mgr = SharedNpcManager::with_max_players(32);
        let mut auth = EntityAuthority::with_max_players(32);
        let mut next_id = 200u32;
        let mut alloc = |_: &EntityAuthority| {
            let id = NetEntityId(next_id);
            next_id += 1;
            id
        };

        let batch = LocalNpcBatch {
            tick_ms: 100,
            npcs: vec![make_entry(7, 0x5555_1111, 10.0)],
        };
        let res = mgr.ingest_local_batch(
            PlayerId(1),
            0,
            [0.0, 0.0, 20.0],
            &batch,
            10,
            &mut auth,
            &mut alloc,
        );
        let nid = res.assignments[0].net_id;
        assert_eq!(res.assignments[0].owner_epoch, 1);

        // Owner 1 disconnects; peer 2 is within 120 m and supports V3_SHARED_NPCS.
        let maint = mgr.on_owner_disconnect(
            PlayerId(1),
            &[(PlayerId(2), [25.0, 0.0, 20.0], 0, true)],
            20,
            &mut auth,
        );
        assert_eq!(maint.transfers.len(), 1);
        assert!(maint.despawned.is_empty());
        assert_eq!(maint.transfers[0].1.new_owner, PlayerId(2));
        assert_eq!(maint.transfers[0].1.owner_epoch, 2);
        assert_eq!(auth.owner_epoch(nid), Some(2));

        // Stale update from old epoch=1 by new owner or old owner is rejected cleanly!
        let stale = LocalNpcBatch {
            tick_ms: 200,
            npcs: vec![LocalNpcEntry {
                local_id: 7,
                net_id: nid,
                owner_epoch: 1,
                model: 0x5555_1111,
                pos: [99.0, 0.0, 20.0],
                ..LocalNpcEntry::default()
            }],
        };
        let r_old = mgr.ingest_local_batch(
            PlayerId(2),
            0,
            [25.0, 0.0, 20.0],
            &stale,
            25,
            &mut auth,
            &mut alloc,
        );
        assert_eq!(r_old.stale_epoch_rejects, 1);
        assert_eq!(mgr.get(nid).unwrap().pos[0], 10.0);

        // Fresh update from new owner with epoch=2 succeeds!
        let fresh = LocalNpcBatch {
            tick_ms: 240,
            npcs: vec![LocalNpcEntry {
                local_id: 7,
                net_id: nid,
                owner_epoch: 2,
                model: 0x5555_1111,
                pos: [15.0, 0.0, 20.0],
                ..LocalNpcEntry::default()
            }],
        };
        let r_new = mgr.ingest_local_batch(
            PlayerId(2),
            0,
            [25.0, 0.0, 20.0],
            &fresh,
            26,
            &mut auth,
            &mut alloc,
        );
        assert_eq!(r_new.updated, 1);
        assert_eq!(mgr.get(nid).unwrap().pos[0], 15.0);
    }

    #[test]
    fn late_joiner_gets_full_descriptor_and_steady_updates_strip_model() {
        let mut mgr = SharedNpcManager::with_max_players(32);
        let mut auth = EntityAuthority::with_max_players(32);
        let mut next_id = 300u32;
        let mut alloc = |_: &EntityAuthority| {
            let id = NetEntityId(next_id);
            next_id += 1;
            id
        };

        let batch = LocalNpcBatch {
            tick_ms: 100,
            npcs: vec![make_entry(1, 0xCAFE_BEEF, 12.0)],
        };
        let res = mgr.ingest_local_batch(
            PlayerId(1),
            0,
            [0.0, 0.0, 20.0],
            &batch,
            10,
            &mut auth,
            &mut alloc,
        );
        let nid = res.assignments[0].net_id;

        let mut viewer_state = ViewerNpcState::default();
        let snap1 =
            mgr.build_viewer_snapshot(PlayerId(2), [5.0, 0.0, 20.0], 0, 11, 25, &mut viewer_state);
        assert_eq!(snap1.updates.len(), 1);
        assert_eq!(snap1.updates[0].model, 0xCAFE_BEEF);
        assert_eq!(snap1.updates[0].owner, PlayerId(1));
        assert_eq!(snap1.updates[0].owner_epoch, 1);

        // Next moving update strips unchanged owner/epoch/model for bandwidth efficiency!
        let moved = LocalNpcBatch {
            tick_ms: 250,
            npcs: vec![LocalNpcEntry {
                local_id: 1,
                net_id: nid,
                owner_epoch: 1,
                model: 0xCAFE_BEEF,
                pos: [13.0, 0.0, 20.0],
                vel: [1.5, 0.0, 0.0],
                ..LocalNpcEntry::default()
            }],
        };
        let _ = mgr.ingest_local_batch(
            PlayerId(1),
            0,
            [0.0, 0.0, 20.0],
            &moved,
            15,
            &mut auth,
            &mut alloc,
        );
        let snap2 =
            mgr.build_viewer_snapshot(PlayerId(2), [5.0, 0.0, 20.0], 0, 15, 25, &mut viewer_state);
        assert_eq!(snap2.updates.len(), 1);
        assert_eq!(snap2.updates[0].model, 0);
        assert_eq!(snap2.updates[0].owner, PlayerId::NONE);
        assert_eq!(snap2.updates[0].owner_epoch, 0);
    }

    #[test]
    fn t021_fix5_viewer_snapshot_scratch_reuses_allocations_across_ticks() {
        let mut mgr = SharedNpcManager::with_max_players(32);
        let mut auth = EntityAuthority::with_max_players(32);
        let mut next_id = 400u32;
        let mut alloc = |_: &EntityAuthority| {
            let id = NetEntityId(next_id);
            next_id += 1;
            id
        };

        let npcs: Vec<LocalNpcEntry> = (0..12u32)
            .map(|i| make_entry(i + 1, 0xABCD_1000 + u64::from(i), 5.0 + (i as f32) * 3.0))
            .collect();
        let _ = mgr.ingest_local_batch(
            PlayerId(1),
            0,
            [0.0, 0.0, 20.0],
            &LocalNpcBatch { tick_ms: 100, npcs },
            10,
            &mut auth,
            &mut alloc,
        );

        let mut viewer_state = ViewerNpcState::default();
        let mut scratch = ViewerSnapshotScratch::with_capacity();

        // First tick sends all 12 NPCs.
        mgr.build_viewer_snapshot_into(
            PlayerId(2),
            [5.0, 0.0, 20.0],
            0,
            11,
            25,
            &mut viewer_state,
            &mut scratch,
        );
        assert_eq!(scratch.updates.len(), 12);
        assert!(scratch.despawns.is_empty());
        let cap_in_scope = scratch.in_scope.capacity();
        let cap_updates = scratch.updates.capacity();
        let cap_despawns = scratch.despawns.capacity();

        // Subsequent idle tick produces zero updates and preserves scratch buffer capacities.
        mgr.build_viewer_snapshot_into(
            PlayerId(2),
            [5.0, 0.0, 20.0],
            0,
            12,
            25,
            &mut viewer_state,
            &mut scratch,
        );
        assert!(scratch.updates.is_empty());
        assert!(scratch.despawns.is_empty());
        assert_eq!(scratch.in_scope.capacity(), cap_in_scope);
        assert_eq!(scratch.updates.capacity(), cap_updates);
        assert_eq!(scratch.despawns.capacity(), cap_despawns);

        // Viewer moves > 120 m away -> all 12 NPCs emitted as despawns using the same scratch vec.
        mgr.build_viewer_snapshot_into(
            PlayerId(2),
            [500.0, 0.0, 20.0],
            0,
            13,
            25,
            &mut viewer_state,
            &mut scratch,
        );
        assert!(scratch.updates.is_empty());
        assert_eq!(scratch.despawns.len(), 12);
        assert_eq!(viewer_state.known_count(), 0);
    }

    #[test]
    fn t021_fix6_damage_rejects_dead_attacker_and_caps_by_held_weapon_class() {
        let mut mgr = SharedNpcManager::with_max_players(32);
        let mut auth = EntityAuthority::with_max_players(32);
        let mut next_id = 500u32;
        let mut alloc = |_: &EntityAuthority| {
            let id = NetEntityId(next_id);
            next_id += 1;
            id
        };

        let res = mgr.ingest_local_batch(
            PlayerId(1),
            0,
            [0.0, 0.0, 20.0],
            &LocalNpcBatch {
                tick_ms: 100,
                npcs: vec![make_entry(1, 0xFACE_0001, 10.0)],
            },
            10,
            &mut auth,
            &mut alloc,
        );
        let nid = res.assignments[0].net_id;
        let mut attacker_state = ViewerNpcState::default();

        let make_report = |damage: u8, claimed_weapon: u32| NpcDamageWire {
            net_id: nid,
            owner_epoch: 0,
            attacker: PlayerId(2),
            damage,
            weapon_hash: claimed_weapon,
            hit_pos: [10.0, 0.0, 20.0],
        };

        // 1. Dead attacker MUST be rejected regardless of weapon or distance.
        assert_eq!(
            mgr.validate_and_route_damage(
                PlayerId(2),
                [11.0, 0.0, 20.0],
                0,
                false,
                0x05fc_3c11,
                &make_report(100, 0x05fc_3c11),
                11,
                25,
                &mut attacker_state,
            ),
            Err(NpcDamageReject::AttackerDead)
        );

        // 2. Unarmed attacker claiming 100 dmg with a forged sniper hash is capped to 15 & stamped 0.
        let (_, fwd_unarmed) = mgr
            .validate_and_route_damage(
                PlayerId(2),
                [12.0, 0.0, 20.0],
                0,
                true,
                0,
                &make_report(100, 0x05fc_3c11),
                12,
                25,
                &mut attacker_state,
            )
            .expect("close unarmed hit");
        assert_eq!(fwd_unarmed.damage, 15);
        assert_eq!(fwd_unarmed.weapon_hash, 0);

        // Unarmed attacker beyond melee reach (20 m) is rejected out-of-range.
        assert_eq!(
            mgr.validate_and_route_damage(
                PlayerId(2),
                [30.0, 0.0, 20.0],
                0,
                true,
                0,
                &make_report(15, 0),
                13,
                25,
                &mut attacker_state,
            ),
            Err(NpcDamageReject::OutOfRange)
        );

        // 3. Weapon-class damage ceilings enforced from attacker's server-held weapon.
        let melee_item = americasm_proto::game_weapons::GROUP_ITEMS
            .iter()
            .find(|(g, _)| *g == americasm_proto::game_weapons::WeaponGroup::Melee)
            .map(|(_, items)| items[0])
            .expect("melee item");
        let cases: &[(u32, u8)] = &[
            (melee_item, 25),   // Melee
            (0x1b06_d571, 50),  // Pistol
            (0x83bf_0278, 48),  // Rifle
            (0x1d07_3a89, 70),  // Shotgun
            (0x05fc_3c11, 100), // Sniper
            (0xDEAD_BEEF, 25),  // Unknown hash cannot exceed conservative cap
        ];
        for (i, &(held_weapon, expected_cap)) in cases.iter().enumerate() {
            let (_, fwd) = mgr
                .validate_and_route_damage(
                    PlayerId(2),
                    [12.0, 0.0, 20.0],
                    0,
                    true,
                    held_weapon,
                    &make_report(100, 0x05fc_3c11),
                    14 + i as u64,
                    25,
                    &mut attacker_state,
                )
                .expect("valid weapon hit");
            assert_eq!(
                fwd.damage, expected_cap,
                "weapon 0x{held_weapon:08X} must cap damage to {expected_cap}"
            );
            assert_eq!(fwd.weapon_hash, held_weapon);
        }
    }

    #[test]
    fn t021_owner_reporting_a_pruned_npc_is_told_and_registers_it_again() {
        let mut mgr = SharedNpcManager::with_max_players(32);
        let mut auth = EntityAuthority::with_max_players(32);
        let mut next_id = 400u32;
        let mut alloc = |_: &EntityAuthority| {
            let id = NetEntityId(next_id);
            next_id += 1;
            id
        };
        let hz = 25u32;
        let owner = PlayerId(1);
        let owner_pos = [0.0, 0.0, 20.0];
        let peers = [(owner, owner_pos, 0u32, true)];

        // The owner registers one pedestrian at tick 10.
        let res = mgr.ingest_local_batch(
            owner,
            0,
            owner_pos,
            &LocalNpcBatch {
                tick_ms: 100,
                npcs: vec![make_entry(7, 0x5555_1111, 10.0)],
            },
            10,
            &mut auth,
            &mut alloc,
        );
        let old_id = res.assignments[0].net_id;

        // The pedestrian falls out of the owner's nearest 24, so no update arrives. One tick
        // before the stale timeout the NPC is still kept, at the timeout it is removed (nobody
        // else is near enough to take it over).
        let stale_tick = 10 + u64::from(hz) * NPC_OWNER_STALE_SECS;
        let early = mgr.migrate_and_prune(stale_tick - 1, hz, &peers, &mut auth);
        assert!(early.despawned.is_empty());
        let maint = mgr.migrate_and_prune(stale_tick, hz, &peers, &mut auth);
        assert_eq!(maint.despawned, vec![old_id]);
        assert!(mgr.is_empty());

        // At that moment the pedestrian walks back in and the owner reports it under the old
        // id. The update cannot be used, and the owner must hear that the id is gone.
        let dead_report = LocalNpcBatch {
            tick_ms: 6_100,
            npcs: vec![LocalNpcEntry {
                net_id: old_id,
                owner_epoch: 1,
                model: 0,
                ..make_entry(7, 0, 11.0)
            }],
        };
        let res = mgr.ingest_local_batch(
            owner,
            0,
            owner_pos,
            &dead_report,
            stale_tick + 1,
            &mut auth,
            &mut alloc,
        );
        assert_eq!(res.updated, 0);
        assert!(res.assignments.is_empty());
        assert_eq!(res.dropped_net_ids, vec![old_id]);

        // Told so, the owner registers the pedestrian again and gets a new id.
        let res = mgr.ingest_local_batch(
            owner,
            0,
            owner_pos,
            &LocalNpcBatch {
                tick_ms: 6_200,
                npcs: vec![make_entry(7, 0x5555_1111, 11.5)],
            },
            stale_tick + 3,
            &mut auth,
            &mut alloc,
        );
        assert!(res.dropped_net_ids.is_empty());
        assert_eq!(res.assignments.len(), 1);
        let new_id = res.assignments[0].net_id;
        assert_ne!(new_id, old_id);

        // From then on its updates are applied again.
        let res = mgr.ingest_local_batch(
            owner,
            0,
            owner_pos,
            &LocalNpcBatch {
                tick_ms: 6_300,
                npcs: vec![LocalNpcEntry {
                    net_id: new_id,
                    owner_epoch: res.assignments[0].owner_epoch,
                    model: 0,
                    ..make_entry(7, 0, 12.0)
                }],
            },
            stale_tick + 5,
            &mut auth,
            &mut alloc,
        );
        assert_eq!(res.updated, 1);
        assert!(res.dropped_net_ids.is_empty());
        assert!((mgr.get(new_id).expect("npc").pos[0] - 12.0).abs() < 1e-4);
    }

    #[test]
    fn t021_update_for_an_npc_handed_to_someone_else_is_not_reported_as_dropped() {
        let mut mgr = SharedNpcManager::with_max_players(32);
        let mut auth = EntityAuthority::with_max_players(32);
        let mut next_id = 500u32;
        let mut alloc = |_: &EntityAuthority| {
            let id = NetEntityId(next_id);
            next_id += 1;
            id
        };
        let hz = 25u32;
        let res = mgr.ingest_local_batch(
            PlayerId(1),
            0,
            [0.0, 0.0, 20.0],
            &LocalNpcBatch {
                tick_ms: 100,
                npcs: vec![make_entry(7, 0x5555_1111, 10.0)],
            },
            10,
            &mut auth,
            &mut alloc,
        );
        let nid = res.assignments[0].net_id;

        // Player 2 stands next to the NPC and already has it on screen.
        let mut viewer = ViewerNpcState::default();
        let first =
            mgr.build_viewer_snapshot(PlayerId(2), [12.0, 0.0, 20.0], 0, 11, hz, &mut viewer);
        assert_eq!(first.updates.len(), 1);
        assert_eq!(viewer.known_count(), 1);

        // The owner goes quiet for the stale timeout: the NPC is handed to player 2.
        let peers = [
            (PlayerId(1), [0.0, 0.0, 20.0], 0u32, true),
            (PlayerId(2), [12.0, 0.0, 20.0], 0u32, true),
        ];
        let stale_tick = 10 + u64::from(hz) * NPC_OWNER_STALE_SECS;
        let maint = mgr.migrate_and_prune(stale_tick, hz, &peers, &mut auth);
        assert_eq!(maint.transfers.len(), 1);
        assert_eq!(mgr.get(nid).expect("npc").owner, PlayerId(2));

        // The new owner's next snapshot must not carry a despawn for the NPC it now simulates:
        // its game would drop the id it was just handed.
        let after = mgr.build_viewer_snapshot(
            PlayerId(2),
            [12.0, 0.0, 20.0],
            0,
            stale_tick + 1,
            hz,
            &mut viewer,
        );
        assert!(after.despawns.is_empty(), "despawns: {:?}", after.despawns);
        assert!(after.updates.is_empty());
        assert_eq!(viewer.known_count(), 0);

        // The old owner's late update is refused, but the NPC still exists, so this is not a
        // "dropped" notice: the ownership transfer already told that client.
        let late = mgr.ingest_local_batch(
            PlayerId(1),
            0,
            [0.0, 0.0, 20.0],
            &LocalNpcBatch {
                tick_ms: 6_200,
                npcs: vec![LocalNpcEntry {
                    net_id: nid,
                    owner_epoch: 2,
                    model: 0,
                    ..make_entry(7, 0, 10.5)
                }],
            },
            stale_tick + 2,
            &mut auth,
            &mut alloc,
        );
        assert_eq!(late.updated, 0);
        assert_eq!(late.non_owner_rejects, 1);
        assert!(late.dropped_net_ids.is_empty());
    }

    #[test]
    fn t021_dropped_notice_is_paced_per_owner() {
        let mut state = ViewerNpcState::default();
        let hz = 25u32;
        assert!(state.allow_dropped_notice(100, hz));
        // 400 ms at 25 Hz is 10 ticks.
        assert!(!state.allow_dropped_notice(101, hz));
        assert!(!state.allow_dropped_notice(109, hz));
        assert!(state.allow_dropped_notice(110, hz));
        state.clear();
        assert!(state.allow_dropped_notice(111, hz));
    }
}
