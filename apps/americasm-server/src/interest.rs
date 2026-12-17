//! Unified flat sorted-array spatial interest grid.
//!
//! Replaces the legacy non-gating `InterestGrid` with a single zero-per-query-allocation
//! flat sorted-array [`SpatialHashGrid`] that gates all player & vehicle snapshots as well as
//! `V3_SCOPED_STATE_BAGS` replication:
//! - **Near (`0..=60 m`):** tick divisor `1` (`25 Hz` / `30 Hz`)
//! - **Mid (`60..=160 m`):** tick divisor `2` (`12.5 Hz` / `15 Hz`, staggered phase)
//! - **Far (`160..=320 m`):** tick divisor `5` (`5 Hz` / `6 Hz`, staggered phase)
//! - **Hysteresis & Dwell:** enter at `320 m`, exit at `360 m` (`40 m` hysteresis band),
//!   plus a **10 s minimum dwell** before eviction (immediate eviction on disconnect,
//!   routing-bucket change, or teleport > `640 m`).
//! - **Priority Ranking:** `same_vehicle > combat+voice > combat (5 s) > voice (2 s) > near/mid > in-range far > out-of-exit dwell`.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use americasm_proto::PlayerId;

/// Default shared world routing bucket (dimension 0).
pub const DEFAULT_ROUTING_BUCKET: u32 = 0;

/// Base routing bucket ID for optional private Character Creator isolation (`10_000 + player_id`).
pub const CREATOR_ROUTING_BUCKET_BASE: u32 = 10_000;

/// Distance threshold for full-rate updates (meters).
pub const NEAR_RADIUS_M: f32 = 60.0;

/// Distance threshold for half-rate updates (meters).
pub const MID_RADIUS_M: f32 = 160.0;

const NEAR_RADIUS_SQ: f32 = NEAR_RADIUS_M * NEAR_RADIUS_M;
const MID_RADIUS_SQ: f32 = MID_RADIUS_M * MID_RADIUS_M;

/// Tick-rate divisor for each spatial tier (shared by `PeerDelivery` / `VehicleDelivery`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum InterestTier {
    /// `0..=60 m` — every tick (divisor 1: 25 Hz / 30 Hz).
    Near,
    /// `60..=160 m` — every 2nd tick (divisor 2: 12.5 Hz / 15 Hz).
    Mid,
    /// `> 160 m` — every 5th tick (divisor 5: 5 Hz / 6 Hz).
    Far,
}

impl InterestTier {
    #[inline(always)]
    pub const fn tick_divisor(self) -> u32 {
        match self {
            Self::Near => 1,
            Self::Mid => 2,
            Self::Far => 5,
        }
    }

    #[inline(always)]
    pub fn from_distance_sq(dist_sq: f32) -> Self {
        if dist_sq <= NEAR_RADIUS_SQ {
            Self::Near
        } else if dist_sq <= MID_RADIUS_SQ {
            Self::Mid
        } else {
            Self::Far
        }
    }
}

// ============================================================================
// V3.0 OneSync Infinity — Flat Sorted-Array Spatial Hash Grid, 4-Tier LOD,
// 320/360 m Hysteresis + 10 s Dwell, Priority Signals, and Zone Owner Election
// ============================================================================

/// 2D spatial hash grid cell edge length for OneSync Infinity (`80.0 m`).
pub const INFINITY_CELL_SIZE_M: f32 = 80.0;
const INV_INFINITY_CELL_SIZE_M: f32 = 1.0 / INFINITY_CELL_SIZE_M;

/// 4-tier OneSync Infinity LOD radius thresholds (meters).
pub const LOD_NEAR_RADIUS_M: f32 = 60.0;
pub const LOD_MID_RADIUS_M: f32 = 160.0;
/// Enter-scope radius (`320.0 m`).
pub const LOD_FAR_RADIUS_M: f32 = 320.0;
/// Exit-scope hysteresis radius (`360.0 m`, 40 m hysteresis band above `LOD_FAR_RADIUS_M`).
pub const LOD_EXIT_RADIUS_M: f32 = 360.0;
/// Hard eviction distance (`640.0 m`): entities that teleport or jump beyond 2× enter radius
/// leave scope immediately instead of holding a 10 s dwell slot across the map.
pub const SCOPE_HARD_EVICT_RADIUS_M: f32 = 640.0;

/// Minimum dwell time an entity remains in an observer's scope before boundary/cap eviction.
pub const SCOPE_MIN_DWELL: Duration = Duration::from_secs(10);

/// At the scope caps, an entity already in scope ranks as if this much closer (squared distance
/// factor; 0.72 is 15% closer). In a crowd where many peers are about as near as each other, pure
/// distance ranking swaps the last ones in and out of scope on every small step; a newcomer now
/// has to be clearly nearer to take a slot.
pub const SCOPE_CAP_KEEP_FACTOR_SQ: f32 = 0.72;

/// Duration after transmitting a voice frame during which a speaker receives `voice_active` priority.
pub const VOICE_ACTIVE_WINDOW: Duration = Duration::from_secs(2);

/// Duration after firing or taking a hit during which a player receives `combat_relevant` priority.
pub const COMBAT_RELEVANT_WINDOW: Duration = Duration::from_secs(5);

const LOD_NEAR_RADIUS_SQ: f32 = LOD_NEAR_RADIUS_M * LOD_NEAR_RADIUS_M;
const LOD_MID_RADIUS_SQ: f32 = LOD_MID_RADIUS_M * LOD_MID_RADIUS_M;
const LOD_FAR_RADIUS_SQ: f32 = LOD_FAR_RADIUS_M * LOD_FAR_RADIUS_M;
const LOD_EXIT_RADIUS_SQ: f32 = LOD_EXIT_RADIUS_M * LOD_EXIT_RADIUS_M;
const SCOPE_HARD_EVICT_RADIUS_SQ: f32 = SCOPE_HARD_EVICT_RADIUS_M * SCOPE_HARD_EVICT_RADIUS_M;

/// Default per-observer hard entity pool caps (prevents client pool overflow in 256–512p scenes).
pub const DEFAULT_MAX_SCOPED_PEDS: usize = 64;
pub const DEFAULT_MAX_SCOPED_VEHICLES: usize = 64;
pub const DEFAULT_MAX_SCOPED_PROPS: usize = 128;

/// 160.0 m population zone cell size for OneSync Infinity lowest-RTT owner election.
pub const POPULATION_ZONE_SIZE_M: f32 = 160.0;
const INV_POPULATION_ZONE_SIZE_M: f32 = 1.0 / POPULATION_ZONE_SIZE_M;

/// Server event names corresponding to [`ScopeDelta`] transitions.
pub const EVENT_ENTITY_ENTERED_SCOPE: &str = "entityEnteredScope";
pub const EVENT_ENTITY_LEFT_SCOPE: &str = "entityLeftScope";

/// 4-tier distance LOD for OneSync Infinity replication.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum LodTier {
    /// `0..=60 m` — tick divisor 1 (`25 Hz` @ 25 Hz / `30 Hz` @ 30 Hz).
    Near,
    /// `60..=160 m` — tick divisor 2 (`12.5 Hz` @ 25 Hz / `15 Hz` @ 30 Hz).
    Mid,
    /// `160..=320 m` (or `320..=360 m` hysteresis) — tick divisor 5 (`5 Hz` @ 25 Hz / `6 Hz` @ 30 Hz).
    Far,
    /// Beyond scope — culled (`0 Hz` unless `blip_mode = "global"` replicates 1 Hz distant blips).
    Culled,
}

impl LodTier {
    /// Classifies `dist_sq` against the enter-scope thresholds (`60 / 160 / 320 m`).
    #[inline(always)]
    pub fn from_distance_sq(dist_sq: f32) -> Self {
        Self::from_distance_sq_hysteresis(dist_sq, false)
    }

    /// Classifies `dist_sq` applying the `320 m` enter / `360 m` exit hysteresis band when
    /// `was_visible` is `true`.
    #[inline(always)]
    pub fn from_distance_sq_hysteresis(dist_sq: f32, was_visible: bool) -> Self {
        let cutoff_sq = if was_visible {
            LOD_EXIT_RADIUS_SQ
        } else {
            LOD_FAR_RADIUS_SQ
        };
        if !dist_sq.is_finite() || dist_sq > cutoff_sq {
            Self::Culled
        } else if dist_sq <= LOD_NEAR_RADIUS_SQ {
            Self::Near
        } else if dist_sq <= LOD_MID_RADIUS_SQ {
            Self::Mid
        } else {
            Self::Far
        }
    }

    /// Converts an active [`LodTier`] to the corresponding [`InterestTier`].
    #[inline(always)]
    pub const fn to_interest_tier(self) -> InterestTier {
        match self {
            Self::Near => InterestTier::Near,
            Self::Mid => InterestTier::Mid,
            Self::Far | Self::Culled => InterestTier::Far,
        }
    }

    /// Target replication cadence in Hz for an arbitrary server `tick_rate_hz` (`25` default, `30` opt-in).
    #[inline(always)]
    pub const fn target_hz_for_tick_rate(self, tick_rate_hz: u16) -> u16 {
        match self {
            Self::Near => tick_rate_hz,
            Self::Mid => tick_rate_hz / 2,
            Self::Far => tick_rate_hz / 5,
            Self::Culled => 0,
        }
    }

    /// Target replication cadence in Hz at the default 25 Hz server tick rate.
    #[inline(always)]
    pub const fn target_hz(self) -> u16 {
        self.target_hz_for_tick_rate(25)
    }

    /// Tick divisor (`None` when culled): `1` Near, `2` Mid, `5` Far.
    #[inline(always)]
    pub const fn tick_divisor(self) -> Option<u32> {
        match self {
            Self::Near => Some(1),
            Self::Mid => Some(2),
            Self::Far => Some(5),
            Self::Culled => None,
        }
    }

    /// Deterministic staggered cadence check so updates spread evenly across server ticks.
    #[inline(always)]
    pub const fn should_send_on_tick(
        self,
        server_tick: u32,
        observer: PlayerId,
        entity_id: u32,
    ) -> bool {
        match self {
            Self::Near => true,
            Self::Mid => {
                let phase = (observer.raw() as u32).wrapping_add(entity_id) & 1;
                (server_tick & 1) == phase
            }
            Self::Far => {
                let phase = (observer.raw() as u32).wrapping_add(entity_id) % 5;
                (server_tick % 5) == phase
            }
            Self::Culled => false,
        }
    }
}

/// Entity category for per-observer hard pool caps.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ScopedEntityKind {
    Player,
    Ped,
    Vehicle,
    Prop,
}

/// Entity entry indexed into [`SpatialHashGrid`].
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct ScopedEntity {
    pub entity_id: u32,
    pub kind: ScopedEntityKind,
    pub pos: [f32; 3],
    pub routing_bucket: u32,
    pub voice_active: bool,
    pub combat_relevant: bool,
    /// Networked vehicle ID when seated in a vehicle (or the vehicle's own net ID); `0` otherwise.
    pub vehicle_id: u32,
    /// When `Some(pid)`, observer `pid` will never include its own ped in its scope.
    pub owner_player: Option<PlayerId>,
}

/// Per-observer hard entity pool caps.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ScopeCaps {
    pub max_peds: usize,
    pub max_vehicles: usize,
    pub max_props: usize,
}

impl Default for ScopeCaps {
    fn default() -> Self {
        Self {
            max_peds: DEFAULT_MAX_SCOPED_PEDS,
            max_vehicles: DEFAULT_MAX_SCOPED_VEHICLES,
            max_props: DEFAULT_MAX_SCOPED_PROPS,
        }
    }
}

/// Visible entity selected into an observer's active scope.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct ScopeEntry {
    pub entity_id: u32,
    pub kind: ScopedEntityKind,
    pub tier: LodTier,
    pub dist_sq: f32,
}

/// Deterministic scope transition delta emitted for `entityEnteredScope` / `entityLeftScope`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ScopeDelta {
    pub entered: Vec<u32>,
    pub left: Vec<u32>,
}

impl ScopeDelta {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entered.is_empty() && self.left.is_empty()
    }

    #[inline]
    pub fn clear(&mut self) {
        self.entered.clear();
        self.left.clear();
    }
}

#[derive(Copy, Clone, Debug)]
struct ObserverScopedMember {
    entity_id: u32,
    entered_at: Instant,
}

#[derive(Clone, Debug, Default)]
struct ObserverScopeState {
    /// Sorted ascending by `entity_id` for O(log K) binary search and O(K) merge diff.
    members: Vec<ObserverScopedMember>,
}

/// Observers whose scope is recomputed in one tick before the work is spread over several.
const SCOPE_OBSERVERS_PER_TICK: usize = 64;

/// Longest time between two scope updates of one observer, in ticks (0.32 s at 25 Hz).
pub const MAX_SCOPE_REFRESH_TICKS: u32 = 8;

/// In how many ticks every observer's scope is recomputed once. Comparing each observer with
/// each entity costs the square of the player count, so with many observers each tick takes
/// only a share of them. Up to 127 observers all are updated every tick.
#[inline]
pub fn scope_refresh_ticks(observers: usize) -> u32 {
    u32::try_from(observers / SCOPE_OBSERVERS_PER_TICK)
        .unwrap_or(MAX_SCOPE_REFRESH_TICKS)
        .clamp(1, MAX_SCOPE_REFRESH_TICKS)
}

/// Flat sorted-array 80 m spatial hash grid with 4-tier LOD, `320/360 m` hysteresis, `10 s`
/// minimum dwell, priority-ranked hard entity caps, and zero-per-query-allocation steady state.
#[derive(Clone, Debug, Default)]
pub struct SpatialHashGrid {
    entities: Vec<ScopedEntity>,
    /// Sorted ascending by `entity_id` -> index in `entities` for O(log N) dwell lookups.
    entity_id_index: Vec<(u32, u32)>,
    /// Flat rebuild scratch pairs `((cx, cy), entity_index)` sorted in-place each tick.
    rebuild_pairs: Vec<((i32, i32), u32)>,
    /// Contiguous flat array of entity indices grouped by spatial cell.
    cell_entities: Vec<u32>,
    /// Sorted ascending by `(cx, cy)` -> `(start, end)` half-open slice into `cell_entities`.
    cell_ranges: Vec<((i32, i32), u32, u32)>,
    /// Per-observer sorted visible scope + enter timestamps.
    observer_visible: HashMap<PlayerId, ObserverScopeState>,
    /// Reusable per-query scratch buffers (zero heap allocations after warmup).
    query_scratch: Vec<usize>,
    ped_candidates: Vec<(u8, f32, ScopeEntry)>,
    veh_candidates: Vec<(u8, f32, ScopeEntry)>,
    prop_candidates: Vec<(u8, f32, ScopeEntry)>,
    next_members_scratch: Vec<ObserverScopedMember>,
}

impl SpatialHashGrid {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline(always)]
    pub fn cell_of(pos: [f32; 3]) -> (i32, i32) {
        (
            (pos[0] * INV_INFINITY_CELL_SIZE_M).floor() as i32,
            (pos[1] * INV_INFINITY_CELL_SIZE_M).floor() as i32,
        )
    }

    #[inline]
    pub fn entity_count(&self) -> usize {
        self.entities.len()
    }

    #[inline]
    pub fn cell_count(&self) -> usize {
        self.cell_ranges.len()
    }

    /// Rebuilds the flat sorted-array 80 m spatial index in-place from the current tick's entity
    /// slice with zero per-cell `Vec` allocations.
    pub fn rebuild(&mut self, entities: &[ScopedEntity]) {
        self.entities.clear();
        self.entities.extend_from_slice(entities);
        self.entity_id_index.clear();
        self.rebuild_pairs.clear();
        self.cell_entities.clear();
        self.cell_ranges.clear();

        if self.entities.is_empty() {
            return;
        }

        self.entity_id_index.reserve(self.entities.len());
        self.rebuild_pairs.reserve(self.entities.len());
        for (idx, ent) in self.entities.iter().enumerate() {
            if !ent.pos[0].is_finite() || !ent.pos[1].is_finite() {
                continue;
            }
            let idx_u32 = idx as u32;
            self.entity_id_index.push((ent.entity_id, idx_u32));
            self.rebuild_pairs.push((Self::cell_of(ent.pos), idx_u32));
        }

        self.entity_id_index
            .sort_unstable_by_key(|&(entity_id, _)| entity_id);
        self.rebuild_pairs.sort_unstable_by_key(|&(cell, _)| cell);

        self.cell_entities.reserve(self.rebuild_pairs.len());
        let mut i = 0usize;
        let len = self.rebuild_pairs.len();
        while i < len {
            let cell = self.rebuild_pairs[i].0;
            let start = self.cell_entities.len() as u32;
            while i < len && self.rebuild_pairs[i].0 == cell {
                self.cell_entities.push(self.rebuild_pairs[i].1);
                i += 1;
            }
            let end = self.cell_entities.len() as u32;
            self.cell_ranges.push((cell, start, end));
        }
    }

    /// Appends indices of all entities located in cells overlapping `radius_m` around `center`
    /// using cache-hot column binary search on the flat sorted cell array (zero allocations).
    pub fn query_radius(&self, center: [f32; 3], radius_m: f32, out: &mut Vec<usize>) {
        out.clear();
        if self.cell_ranges.is_empty()
            || !center[0].is_finite()
            || !center[1].is_finite()
            || !radius_m.is_finite()
            || radius_m < 0.0
        {
            return;
        }
        let min_cx = ((center[0] - radius_m) * INV_INFINITY_CELL_SIZE_M).floor() as i32;
        let max_cx = ((center[0] + radius_m) * INV_INFINITY_CELL_SIZE_M).floor() as i32;
        let min_cy = ((center[1] - radius_m) * INV_INFINITY_CELL_SIZE_M).floor() as i32;
        let max_cy = ((center[1] + radius_m) * INV_INFINITY_CELL_SIZE_M).floor() as i32;

        // `cell_ranges` is sorted lexicographically by `(cx, cy)`. Binary-search once per `cx`
        // column and scan contiguously while `cy <= max_cy`.
        for cx in min_cx..=max_cx {
            let start_pos = self
                .cell_ranges
                .partition_point(|&(cell, _, _)| cell < (cx, min_cy));
            let mut idx = start_pos;
            while idx < self.cell_ranges.len() {
                let ((cell_x, cell_y), start, end) = self.cell_ranges[idx];
                if cell_x != cx || cell_y > max_cy {
                    break;
                }
                for &ent_idx in &self.cell_entities[start as usize..end as usize] {
                    out.push(ent_idx as usize);
                }
                idx += 1;
            }
        }
    }

    /// Removes all tracked visibility state for a disconnected observer.
    pub fn remove_observer(&mut self, observer: PlayerId) -> Vec<u32> {
        self.observer_visible
            .remove(&observer)
            .map(|st| st.members.into_iter().map(|m| m.entity_id).collect())
            .unwrap_or_default()
    }

    /// Returns `true` if `entity_id` is currently in `observer`'s active scope (O(log K)).
    #[inline]
    pub fn is_visible(&self, observer: PlayerId, entity_id: u32) -> bool {
        self.observer_visible.get(&observer).is_some_and(|st| {
            st.members
                .binary_search_by_key(&entity_id, |m| m.entity_id)
                .is_ok()
        })
    }

    /// Returns the number of currently scoped entities tracked for `observer`.
    #[inline]
    pub fn visible_count(&self, observer: PlayerId) -> usize {
        self.observer_visible
            .get(&observer)
            .map_or(0, |st| st.members.len())
    }

    /// Returns an iterator over all entity IDs currently visible to `observer` (ascending order).
    pub fn visible_ids(&self, observer: PlayerId) -> impl Iterator<Item = u32> + '_ {
        self.observer_visible
            .get(&observer)
            .into_iter()
            .flat_map(|st| st.members.iter().map(|m| m.entity_id))
    }

    /// Computes `observer`'s capped, priority-ranked visible entity scope into caller-owned
    /// `out_visible` and `out_delta` buffers with **zero steady-state heap allocations**.
    ///
    /// Enforces `320 m` enter / `360 m` exit hysteresis, `10 s` minimum dwell before boundary or
    /// cap eviction (up to `640 m` hard cutoff), and priority order:
    /// `same_vehicle > combat+voice > combat > voice > dwelling > distance`.
    #[allow(clippy::too_many_arguments)]
    pub fn compute_observer_scope_into(
        &mut self,
        observer: PlayerId,
        observer_pos: [f32; 3],
        observer_bucket: u32,
        observer_vehicle_id: u32,
        caps: ScopeCaps,
        now: Instant,
        out_visible: &mut Vec<ScopeEntry>,
        out_delta: &mut ScopeDelta,
    ) {
        out_visible.clear();
        out_delta.clear();

        let mut scratch = std::mem::take(&mut self.query_scratch);
        self.query_radius(observer_pos, LOD_EXIT_RADIUS_M, &mut scratch);

        self.ped_candidates.clear();
        self.veh_candidates.clear();
        self.prop_candidates.clear();

        let prev_members_slice: &[ObserverScopedMember] = self
            .observer_visible
            .get(&observer)
            .map_or(&[], |st| st.members.as_slice());

        let lookup_prev = |entity_id: u32| -> Option<Instant> {
            prev_members_slice
                .binary_search_by_key(&entity_id, |m| m.entity_id)
                .ok()
                .map(|i| prev_members_slice[i].entered_at)
        };

        let priority_for = |ent: &ScopedEntity, tier: LodTier, out_of_exit_dwell: bool| -> u8 {
            if observer_vehicle_id != 0 && ent.vehicle_id == observer_vehicle_id {
                return 0;
            }
            match (ent.combat_relevant, ent.voice_active) {
                (true, true) => 1,
                (true, false) => 2,
                (false, true) => 3,
                (false, false) => {
                    if out_of_exit_dwell {
                        // Out-of-exit-radius (360..640 m) dwelling entities yield to fresh
                        // Near/Mid/in-range entities so crowded scenes never starve adjacent peers.
                        6
                    } else if matches!(tier, LodTier::Near | LodTier::Mid) {
                        4
                    } else {
                        5
                    }
                }
            }
        };

        for &idx in &scratch {
            let ent = self.entities[idx];
            if ent.routing_bucket != observer_bucket || ent.owner_player == Some(observer) {
                continue;
            }
            let prev_entered = lookup_prev(ent.entity_id);
            let dx = observer_pos[0] - ent.pos[0];
            let dy = observer_pos[1] - ent.pos[1];
            let dist_sq = dx * dx + dy * dy;
            let tier = LodTier::from_distance_sq_hysteresis(dist_sq, prev_entered.is_some());
            if tier == LodTier::Culled {
                continue;
            }
            let prio = priority_for(&ent, tier, false);
            // Ranking distance for the caps (the entry keeps the real one).
            let rank_sq = if prev_entered.is_some() {
                dist_sq * SCOPE_CAP_KEEP_FACTOR_SQ
            } else {
                dist_sq
            };
            let entry = ScopeEntry {
                entity_id: ent.entity_id,
                kind: ent.kind,
                tier,
                dist_sq,
            };
            match ent.kind {
                ScopedEntityKind::Player | ScopedEntityKind::Ped => {
                    self.ped_candidates.push((prio, rank_sq, entry));
                }
                ScopedEntityKind::Vehicle => {
                    self.veh_candidates.push((prio, rank_sq, entry));
                }
                ScopedEntityKind::Prop => {
                    self.prop_candidates.push((prio, rank_sq, entry));
                }
            }
        }
        self.query_scratch = scratch;

        // Preserve still-dwelling entities that stepped into `(360 m, 640 m]` within `SCOPE_MIN_DWELL`
        // so brief boundary excursions never thrash client entity pools. Entities that disconnected,
        // changed routing bucket, or jumped > 640 m are evicted immediately.
        for &member in prev_members_slice {
            if now.saturating_duration_since(member.entered_at) >= SCOPE_MIN_DWELL {
                continue;
            }
            let Ok(map_idx) = self
                .entity_id_index
                .binary_search_by_key(&member.entity_id, |&(eid, _)| eid)
            else {
                continue;
            };
            let ent = self.entities[self.entity_id_index[map_idx].1 as usize];
            if ent.routing_bucket != observer_bucket || ent.owner_player == Some(observer) {
                continue;
            }
            let dx = observer_pos[0] - ent.pos[0];
            let dy = observer_pos[1] - ent.pos[1];
            let dist_sq = dx * dx + dy * dy;
            // Already handled above if within the 360 m hysteresis query radius.
            if !dist_sq.is_finite()
                || dist_sq <= LOD_EXIT_RADIUS_SQ
                || dist_sq > SCOPE_HARD_EVICT_RADIUS_SQ
            {
                continue;
            }
            let prio = priority_for(&ent, LodTier::Far, true);
            let rank_sq = dist_sq * SCOPE_CAP_KEEP_FACTOR_SQ;
            let entry = ScopeEntry {
                entity_id: ent.entity_id,
                kind: ent.kind,
                tier: LodTier::Far,
                dist_sq,
            };
            match ent.kind {
                ScopedEntityKind::Player | ScopedEntityKind::Ped => {
                    self.ped_candidates.push((prio, rank_sq, entry));
                }
                ScopedEntityKind::Vehicle => {
                    self.veh_candidates.push((prio, rank_sq, entry));
                }
                ScopedEntityKind::Prop => {
                    self.prop_candidates.push((prio, rank_sq, entry));
                }
            }
        }

        let cmp_candidate = |a: &(u8, f32, ScopeEntry), b: &(u8, f32, ScopeEntry)| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.total_cmp(&b.1))
                .then_with(|| a.2.entity_id.cmp(&b.2.entity_id))
        };

        // Only the capped best have to be in order: in a crowd most candidates are cut.
        for (candidates, cap) in [
            (&mut self.ped_candidates, caps.max_peds),
            (&mut self.veh_candidates, caps.max_vehicles),
            (&mut self.prop_candidates, caps.max_props),
        ] {
            if candidates.len() > cap {
                candidates.select_nth_unstable_by(cap, cmp_candidate);
                candidates.truncate(cap);
            }
            candidates.sort_unstable_by(cmp_candidate);
        }

        self.next_members_scratch.clear();
        for &(_, _, entry) in self
            .ped_candidates
            .iter()
            .chain(self.veh_candidates.iter())
            .chain(self.prop_candidates.iter())
        {
            let entered_at = lookup_prev(entry.entity_id).unwrap_or(now);
            self.next_members_scratch.push(ObserverScopedMember {
                entity_id: entry.entity_id,
                entered_at,
            });
            out_visible.push(entry);
        }

        out_visible.sort_unstable_by_key(|e| e.entity_id);
        self.next_members_scratch
            .sort_unstable_by_key(|m| m.entity_id);

        // Two-pointer linear merge diff between sorted `prev_members` and `next_members_scratch`.
        let obs_state = self.observer_visible.entry(observer).or_default();
        let prev = obs_state.members.as_slice();
        let next = self.next_members_scratch.as_slice();
        let (mut pi, mut ni) = (0usize, 0usize);
        while pi < prev.len() && ni < next.len() {
            let pid = prev[pi].entity_id;
            let nid = next[ni].entity_id;
            match pid.cmp(&nid) {
                std::cmp::Ordering::Less => {
                    out_delta.left.push(pid);
                    pi += 1;
                }
                std::cmp::Ordering::Greater => {
                    out_delta.entered.push(nid);
                    ni += 1;
                }
                std::cmp::Ordering::Equal => {
                    pi += 1;
                    ni += 1;
                }
            }
        }
        while pi < prev.len() {
            out_delta.left.push(prev[pi].entity_id);
            pi += 1;
        }
        while ni < next.len() {
            out_delta.entered.push(next[ni].entity_id);
            ni += 1;
        }

        // Swap reusable `Vec` storage so steady-state updates never reallocate.
        std::mem::swap(&mut obs_state.members, &mut self.next_members_scratch);
    }

    /// Convenience wrapper returning an owned [`ScopeDelta`] at timestamp `now`.
    #[allow(clippy::too_many_arguments)]
    pub fn compute_observer_scope_at(
        &mut self,
        observer: PlayerId,
        observer_pos: [f32; 3],
        observer_bucket: u32,
        observer_vehicle_id: u32,
        caps: ScopeCaps,
        now: Instant,
        out_visible: &mut Vec<ScopeEntry>,
    ) -> ScopeDelta {
        let mut delta = ScopeDelta::default();
        self.compute_observer_scope_into(
            observer,
            observer_pos,
            observer_bucket,
            observer_vehicle_id,
            caps,
            now,
            out_visible,
            &mut delta,
        );
        delta
    }

    /// Computes a read-only spatial scope query for an unanchored observer (e.g. before its first
    /// `PlayerState` arrives) without mutating `observer_visible` or firing scope deltas.
    pub fn query_untracked_scope(
        &self,
        observer: PlayerId,
        observer_pos: [f32; 3],
        observer_bucket: u32,
        caps: ScopeCaps,
        query_scratch: &mut Vec<usize>,
        out_visible: &mut Vec<ScopeEntry>,
    ) {
        out_visible.clear();
        self.query_radius(observer_pos, LOD_FAR_RADIUS_M, query_scratch);

        let mut peds: Vec<ScopeEntry> = Vec::new();
        let mut vehs: Vec<ScopeEntry> = Vec::new();
        let mut props: Vec<ScopeEntry> = Vec::new();
        for &idx in query_scratch.iter() {
            let ent = self.entities[idx];
            if ent.routing_bucket != observer_bucket || ent.owner_player == Some(observer) {
                continue;
            }
            let dx = observer_pos[0] - ent.pos[0];
            let dy = observer_pos[1] - ent.pos[1];
            let dist_sq = dx * dx + dy * dy;
            let tier = LodTier::from_distance_sq(dist_sq);
            if tier == LodTier::Culled {
                continue;
            }
            let entry = ScopeEntry {
                entity_id: ent.entity_id,
                kind: ent.kind,
                tier,
                dist_sq,
            };
            match ent.kind {
                ScopedEntityKind::Player | ScopedEntityKind::Ped => peds.push(entry),
                ScopedEntityKind::Vehicle => vehs.push(entry),
                ScopedEntityKind::Prop => props.push(entry),
            }
        }
        let cmp_dist = |a: &ScopeEntry, b: &ScopeEntry| {
            a.dist_sq
                .total_cmp(&b.dist_sq)
                .then_with(|| a.entity_id.cmp(&b.entity_id))
        };
        for (candidates, cap) in [
            (&mut peds, caps.max_peds),
            (&mut vehs, caps.max_vehicles),
            (&mut props, caps.max_props),
        ] {
            if candidates.len() > cap {
                candidates.select_nth_unstable_by(cap, cmp_dist);
                candidates.truncate(cap);
            }
            candidates.sort_unstable_by(cmp_dist);
        }

        out_visible.extend(peds);
        out_visible.extend(vehs);
        out_visible.extend(props);
        out_visible.sort_unstable_by_key(|e| e.entity_id);
    }
}

/// 160 m × 160 m population-zone lowest-RTT owner election for spatial streaming.
#[derive(Clone, Debug, Default)]
pub struct ZonePopulationOwner {
    /// `(routing_bucket, zone_x, zone_y) -> (owner_player_id, best_rtt_ms)`
    owners: HashMap<(u32, i32, i32), (PlayerId, u32)>,
}

impl ZonePopulationOwner {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline(always)]
    pub fn zone_key(pos: [f32; 3], routing_bucket: u32) -> (u32, i32, i32) {
        (
            routing_bucket,
            (pos[0] * INV_POPULATION_ZONE_SIZE_M).floor() as i32,
            (pos[1] * INV_POPULATION_ZONE_SIZE_M).floor() as i32,
        )
    }

    /// Re-elects the lowest-RTT owner in every 160 m population zone from
    /// `(player_id, pos, routing_bucket, rtt_ms)`. Ties break deterministically by lowest `PlayerId`.
    pub fn elect(&mut self, players: &[(PlayerId, [f32; 3], u32, u32)]) {
        self.owners.clear();
        for &(pid, pos, bucket, rtt_ms) in players {
            if !pid.is_valid() || !pos[0].is_finite() || !pos[1].is_finite() {
                continue;
            }
            let key = Self::zone_key(pos, bucket);
            self.owners
                .entry(key)
                .and_modify(|cur| {
                    if rtt_ms < cur.1 || (rtt_ms == cur.1 && pid.raw() < cur.0.raw()) {
                        *cur = (pid, rtt_ms);
                    }
                })
                .or_insert((pid, rtt_ms));
        }
    }

    #[inline]
    pub fn owner_for_pos(&self, pos: [f32; 3], routing_bucket: u32) -> Option<PlayerId> {
        self.owners
            .get(&Self::zone_key(pos, routing_bucket))
            .map(|&(pid, _)| pid)
    }

    #[inline]
    pub fn is_zone_owner(&self, player_id: PlayerId, pos: [f32; 3], routing_bucket: u32) -> bool {
        self.owner_for_pos(pos, routing_bucket) == Some(player_id)
    }

    #[inline]
    pub fn zone_count(&self) -> usize {
        self.owners.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lod_tiers_and_tick_rate_aware_cadences_match_v3_0_spec() {
        assert_eq!(LodTier::from_distance_sq(0.0), LodTier::Near);
        assert_eq!(LodTier::from_distance_sq(60.0 * 60.0), LodTier::Near);
        assert_eq!(LodTier::Near.tick_divisor(), Some(1));
        assert_eq!(LodTier::Near.target_hz_for_tick_rate(25), 25);
        assert_eq!(LodTier::Near.target_hz_for_tick_rate(30), 30);

        assert_eq!(LodTier::from_distance_sq(60.1 * 60.1), LodTier::Mid);
        assert_eq!(LodTier::from_distance_sq(160.0 * 160.0), LodTier::Mid);
        assert_eq!(LodTier::Mid.tick_divisor(), Some(2));
        assert_eq!(LodTier::Mid.target_hz_for_tick_rate(25), 12);
        assert_eq!(LodTier::Mid.target_hz_for_tick_rate(30), 15);

        assert_eq!(LodTier::from_distance_sq(160.1 * 160.1), LodTier::Far);
        assert_eq!(LodTier::from_distance_sq(320.0 * 320.0), LodTier::Far);
        assert_eq!(LodTier::Far.tick_divisor(), Some(5));
        assert_eq!(LodTier::Far.target_hz_for_tick_rate(25), 5);
        assert_eq!(LodTier::Far.target_hz_for_tick_rate(30), 6);

        // 320 m enter vs 360 m hysteresis exit.
        assert_eq!(
            LodTier::from_distance_sq_hysteresis(340.0 * 340.0, false),
            LodTier::Culled
        );
        assert_eq!(
            LodTier::from_distance_sq_hysteresis(340.0 * 340.0, true),
            LodTier::Far
        );
        assert_eq!(
            LodTier::from_distance_sq_hysteresis(360.0 * 360.0, true),
            LodTier::Far
        );
        assert_eq!(
            LodTier::from_distance_sq_hysteresis(360.1 * 360.1, true),
            LodTier::Culled
        );
        assert_eq!(LodTier::Culled.tick_divisor(), None);
        assert!(!LodTier::Culled.should_send_on_tick(0, PlayerId(1), 42));
    }

    #[test]
    fn spatial_grid_hysteresis_320_360m_and_10s_dwell_prevent_thrashing() {
        let mut grid = SpatialHashGrid::new();
        let t0 = Instant::now();
        let mut visible = Vec::new();
        let mut delta = ScopeDelta::default();

        // Entity at 340 m (outside 320 m enter radius) does NOT enter.
        let mut ent = ScopedEntity {
            entity_id: 100,
            kind: ScopedEntityKind::Player,
            pos: [340.0, 0.0, 10.0],
            routing_bucket: DEFAULT_ROUTING_BUCKET,
            voice_active: false,
            combat_relevant: false,
            vehicle_id: 0,
            owner_player: None,
        };
        grid.rebuild(&[ent]);
        grid.compute_observer_scope_into(
            PlayerId(1),
            [0.0, 0.0, 10.0],
            DEFAULT_ROUTING_BUCKET,
            0,
            ScopeCaps::default(),
            t0,
            &mut visible,
            &mut delta,
        );
        assert!(visible.is_empty());
        assert!(delta.is_empty());

        // Move inside 315 m -> enters scope.
        ent.pos[0] = 315.0;
        grid.rebuild(&[ent]);
        grid.compute_observer_scope_into(
            PlayerId(1),
            [0.0, 0.0, 10.0],
            DEFAULT_ROUTING_BUCKET,
            0,
            ScopeCaps::default(),
            t0 + Duration::from_secs(1),
            &mut visible,
            &mut delta,
        );
        assert_eq!(delta.entered, vec![100]);
        assert!(delta.left.is_empty());

        // Step back out to 350 m (inside 320..=360 m hysteresis band) even 20 s later -> stays!
        ent.pos[0] = 350.0;
        grid.rebuild(&[ent]);
        grid.compute_observer_scope_into(
            PlayerId(1),
            [0.0, 0.0, 10.0],
            DEFAULT_ROUTING_BUCKET,
            0,
            ScopeCaps::default(),
            t0 + Duration::from_secs(21),
            &mut visible,
            &mut delta,
        );
        assert_eq!(visible.len(), 1);
        assert!(
            delta.is_empty(),
            "350 m must remain in 320/360 hysteresis band"
        );

        // Now test 10 s minimum dwell: fresh entity enters at t=30 s, moves to 400 m at t=35 s
        // (beyond 360 m, within 640 m hard cutoff) -> stays due to 10 s dwell!
        let mut ent2 = ScopedEntity {
            entity_id: 200,
            kind: ScopedEntityKind::Player,
            pos: [100.0, 0.0, 10.0],
            routing_bucket: DEFAULT_ROUTING_BUCKET,
            voice_active: false,
            combat_relevant: false,
            vehicle_id: 0,
            owner_player: None,
        };
        grid.rebuild(&[ent, ent2]);
        grid.compute_observer_scope_into(
            PlayerId(1),
            [0.0, 0.0, 10.0],
            DEFAULT_ROUTING_BUCKET,
            0,
            ScopeCaps::default(),
            t0 + Duration::from_secs(30),
            &mut visible,
            &mut delta,
        );
        assert_eq!(delta.entered, vec![200]);

        ent2.pos[0] = 400.0;
        grid.rebuild(&[ent, ent2]);
        grid.compute_observer_scope_into(
            PlayerId(1),
            [0.0, 0.0, 10.0],
            DEFAULT_ROUTING_BUCKET,
            0,
            ScopeCaps::default(),
            t0 + Duration::from_secs(35),
            &mut visible,
            &mut delta,
        );
        assert!(
            grid.is_visible(PlayerId(1), 200),
            "entity must remain in scope during 10 s minimum dwell"
        );
        assert!(delta.left.is_empty());

        // At t=41 s (>= 10 s dwell elapsed) -> cleanly evicted!
        grid.compute_observer_scope_into(
            PlayerId(1),
            [0.0, 0.0, 10.0],
            DEFAULT_ROUTING_BUCKET,
            0,
            ScopeCaps::default(),
            t0 + Duration::from_secs(41),
            &mut visible,
            &mut delta,
        );
        assert!(!grid.is_visible(PlayerId(1), 200));
        assert_eq!(delta.left, vec![200]);
    }

    #[test]
    fn spatial_grid_256_entities_caps_priority_and_scope_deltas() {
        let mut grid = SpatialHashGrid::new();
        let mut entities = Vec::with_capacity(256);

        // 160 peds + 96 vehicles around the origin, plus a few far (>320m) culled ones.
        for i in 1..=160u32 {
            let angle = (i as f32) * 0.25;
            let dist = if i <= 150 {
                5.0 + (i as f32) * 1.5
            } else {
                350.0 + (i as f32)
            };
            entities.push(ScopedEntity {
                entity_id: i,
                kind: if i % 2 == 0 {
                    ScopedEntityKind::Player
                } else {
                    ScopedEntityKind::Ped
                },
                pos: [angle.cos() * dist, angle.sin() * dist, 10.0],
                routing_bucket: DEFAULT_ROUTING_BUCKET,
                // Make entity 140 voice-active, 145 combat-relevant, and 148 same-vehicle despite being further!
                voice_active: i == 140,
                combat_relevant: i == 145,
                vehicle_id: if i == 148 { 777 } else { 0 },
                owner_player: None,
            });
        }
        for i in 161..=256u32 {
            let dist = 10.0 + ((i - 161) as f32) * 2.5;
            entities.push(ScopedEntity {
                entity_id: i,
                kind: ScopedEntityKind::Vehicle,
                pos: [dist, 0.0, 10.0],
                routing_bucket: DEFAULT_ROUTING_BUCKET,
                voice_active: false,
                combat_relevant: false,
                vehicle_id: i,
                owner_player: None,
            });
        }

        let t0 = Instant::now();
        grid.rebuild(&entities);
        let mut visible = Vec::new();
        let delta1 = grid.compute_observer_scope_at(
            PlayerId(1),
            [0.0, 0.0, 10.0],
            DEFAULT_ROUTING_BUCKET,
            777,
            ScopeCaps::default(),
            t0,
            &mut visible,
        );

        let ped_count = visible
            .iter()
            .filter(|e| matches!(e.kind, ScopedEntityKind::Player | ScopedEntityKind::Ped))
            .count();
        let veh_count = visible
            .iter()
            .filter(|e| e.kind == ScopedEntityKind::Vehicle)
            .count();
        assert_eq!(ped_count, DEFAULT_MAX_SCOPED_PEDS, "hard cap max_peds=64");
        assert_eq!(
            veh_count, DEFAULT_MAX_SCOPED_VEHICLES,
            "hard cap max_vehicles=64"
        );
        // Priority overrides: voice (140), combat (145), and same_vehicle (148) MUST be included!
        assert!(visible.iter().any(|e| e.entity_id == 140));
        assert!(visible.iter().any(|e| e.entity_id == 145));
        assert!(visible.iter().any(|e| e.entity_id == 148));
        // Culled entities (>320m) MUST NOT be included.
        assert!(
            !visible
                .iter()
                .any(|e| e.entity_id >= 151 && e.entity_id <= 160)
        );
        // First tick: every visible entity entered scope, none left.
        assert_eq!(delta1.entered.len(), 128);
        assert!(delta1.left.is_empty());

        // Move observer > 1400 m away (> 640 m hard cutoff) -> all previous entities leave immediately!
        let delta2 = grid.compute_observer_scope_at(
            PlayerId(1),
            [1000.0, 1000.0, 10.0],
            DEFAULT_ROUTING_BUCKET,
            0,
            ScopeCaps::default(),
            t0 + Duration::from_millis(40),
            &mut visible,
        );
        assert!(visible.is_empty());
        assert!(delta2.entered.is_empty());
        assert_eq!(delta2.left.len(), 128);
    }

    #[test]
    fn spatial_grid_zero_alloc_steady_state_queries_and_rebuilds() {
        let mut grid = SpatialHashGrid::new();
        let entities: Vec<ScopedEntity> = (1..=128u32)
            .map(|i| ScopedEntity {
                entity_id: i,
                kind: ScopedEntityKind::Player,
                pos: [(i as f32) * 3.0, ((i % 16) as f32) * 12.0, 10.0],
                routing_bucket: DEFAULT_ROUTING_BUCKET,
                voice_active: false,
                combat_relevant: false,
                vehicle_id: 0,
                owner_player: None,
            })
            .collect();

        let t0 = Instant::now();
        let mut visible = Vec::with_capacity(128);
        let mut delta = ScopeDelta {
            entered: Vec::with_capacity(128),
            left: Vec::with_capacity(128),
        };

        // Warm up capacities on tick 0.
        grid.rebuild(&entities);
        grid.compute_observer_scope_into(
            PlayerId(1),
            [50.0, 50.0, 10.0],
            DEFAULT_ROUTING_BUCKET,
            0,
            ScopeCaps::default(),
            t0,
            &mut visible,
            &mut delta,
        );

        let cap_entities = grid.entities.capacity();
        let cap_ranges = grid.cell_ranges.capacity();
        let cap_cell_ents = grid.cell_entities.capacity();
        let cap_query = grid.query_scratch.capacity();
        let cap_peds = grid.ped_candidates.capacity();
        let cap_vis = visible.capacity();

        // 50 steady-state ticks must grow zero internal scratch vectors.
        for tick in 1..=50u64 {
            grid.rebuild(&entities);
            grid.compute_observer_scope_into(
                PlayerId(1),
                [50.0, 50.0, 10.0],
                DEFAULT_ROUTING_BUCKET,
                0,
                ScopeCaps::default(),
                t0 + Duration::from_millis(tick * 40),
                &mut visible,
                &mut delta,
            );
            assert!(delta.is_empty());
        }

        assert_eq!(grid.entities.capacity(), cap_entities);
        assert_eq!(grid.cell_ranges.capacity(), cap_ranges);
        assert_eq!(grid.cell_entities.capacity(), cap_cell_ents);
        assert_eq!(grid.query_scratch.capacity(), cap_query);
        assert_eq!(grid.ped_candidates.capacity(), cap_peds);
        assert_eq!(visible.capacity(), cap_vis);
    }

    #[test]
    fn scope_refresh_covers_every_observer_once_per_cycle() {
        assert_eq!(scope_refresh_ticks(0), 1);
        assert_eq!(scope_refresh_ticks(127), 1);
        assert_eq!(scope_refresh_ticks(128), 2);
        assert_eq!(scope_refresh_ticks(256), 4);
        assert_eq!(scope_refresh_ticks(1028), MAX_SCOPE_REFRESH_TICKS);
        assert_eq!(scope_refresh_ticks(usize::MAX), MAX_SCOPE_REFRESH_TICKS);
    }

    /// The capped scope of a crowd is the nearest entities, as a full sort would pick them.
    #[test]
    fn crowd_scope_keeps_the_nearest_entities() {
        let entities: Vec<ScopedEntity> = (0..1024u32)
            .map(|i| ScopedEntity {
                entity_id: i,
                kind: ScopedEntityKind::Player,
                // A scrambled order, so the input is not already sorted by distance.
                pos: [((i * 389) % 1024) as f32 * 0.05, 0.0, 10.0],
                routing_bucket: DEFAULT_ROUTING_BUCKET,
                voice_active: false,
                combat_relevant: false,
                vehicle_id: 0,
                owner_player: None,
            })
            .collect();
        let mut grid = SpatialHashGrid::new();
        grid.rebuild(&entities);
        let mut visible = Vec::new();
        let mut delta = ScopeDelta::default();
        grid.compute_observer_scope_into(
            PlayerId(1),
            [0.0, 0.0, 10.0],
            DEFAULT_ROUTING_BUCKET,
            0,
            ScopeCaps::default(),
            Instant::now(),
            &mut visible,
            &mut delta,
        );
        let mut expected: Vec<(u32, u32)> = entities
            .iter()
            .map(|e| ((e.entity_id * 389) % 1024, e.entity_id))
            .collect();
        expected.sort_unstable();
        let mut expected: Vec<u32> = expected[..DEFAULT_MAX_SCOPED_PEDS]
            .iter()
            .map(|e| e.1)
            .collect();
        expected.sort_unstable();
        let got: Vec<u32> = visible.iter().map(|e| e.entity_id).collect();
        assert_eq!(got, expected);
    }

    #[test]
    fn zone_population_owner_elects_lowest_rtt_per_160m_zone() {
        let mut election = ZonePopulationOwner::new();
        election.elect(&[
            (PlayerId(1), [10.0, 20.0, 5.0], 0, 85),
            (PlayerId(2), [150.0, 10.0, 5.0], 0, 22), // same 160m zone (0,0), lowest RTT
            (PlayerId(3), [50.0, 50.0, 5.0], 0, 22),  // same RTT, higher PlayerId -> loses tie
            (PlayerId(4), [200.0, 10.0, 5.0], 0, 60), // zone (1,0)
            (PlayerId(5), [10.0, 20.0, 5.0], 7, 10),  // different routing bucket 7
        ]);

        assert_eq!(election.zone_count(), 3);
        assert_eq!(
            election.owner_for_pos([25.0, 25.0, 5.0], 0),
            Some(PlayerId(2))
        );
        assert!(election.is_zone_owner(PlayerId(2), [10.0, 20.0, 5.0], 0));
        assert!(!election.is_zone_owner(PlayerId(1), [10.0, 20.0, 5.0], 0));
        assert_eq!(
            election.owner_for_pos([210.0, 15.0, 5.0], 0),
            Some(PlayerId(4))
        );
        assert_eq!(
            election.owner_for_pos([10.0, 20.0, 5.0], 7),
            Some(PlayerId(5))
        );
    }

    #[test]
    fn p1_3_fresh_near_entity_beats_out_of_exit_dwelling_entity_and_untracked_sorts_by_distance() {
        let mut grid = SpatialHashGrid::new();
        let t0 = Instant::now();
        let caps = ScopeCaps {
            max_peds: 2,
            max_vehicles: 2,
            max_props: 2,
        };
        let mut vis = Vec::new();
        let mut delta = ScopeDelta::default();

        // Populate 2 entities at 200 m so they enter scope and start dwelling.
        grid.rebuild(&[
            ScopedEntity {
                entity_id: 10,
                kind: ScopedEntityKind::Ped,
                pos: [200.0, 0.0, 0.0],
                routing_bucket: 0,
                owner_player: None,
                vehicle_id: 0,
                combat_relevant: false,
                voice_active: false,
            },
            ScopedEntity {
                entity_id: 11,
                kind: ScopedEntityKind::Ped,
                pos: [210.0, 0.0, 0.0],
                routing_bucket: 0,
                owner_player: None,
                vehicle_id: 0,
                combat_relevant: false,
                voice_active: false,
            },
        ]);
        grid.compute_observer_scope_into(
            PlayerId(1),
            [0.0, 0.0, 0.0],
            0,
            0,
            caps,
            t0,
            &mut vis,
            &mut delta,
        );
        assert_eq!(vis.len(), 2);

        // Move both dwelling entities out to 500 m (in 360..640 m dwell band) at t+2s,
        // and place a brand-new Near entity at 2 m! The brand-new 2 m entity MUST beat them.
        grid.rebuild(&[
            ScopedEntity {
                entity_id: 10,
                kind: ScopedEntityKind::Ped,
                pos: [500.0, 0.0, 0.0],
                routing_bucket: 0,
                owner_player: None,
                vehicle_id: 0,
                combat_relevant: false,
                voice_active: false,
            },
            ScopedEntity {
                entity_id: 11,
                kind: ScopedEntityKind::Ped,
                pos: [510.0, 0.0, 0.0],
                routing_bucket: 0,
                owner_player: None,
                vehicle_id: 0,
                combat_relevant: false,
                voice_active: false,
            },
            ScopedEntity {
                entity_id: 99,
                kind: ScopedEntityKind::Ped,
                pos: [2.0, 0.0, 0.0],
                routing_bucket: 0,
                owner_player: None,
                vehicle_id: 0,
                combat_relevant: false,
                voice_active: false,
            },
        ]);
        grid.compute_observer_scope_into(
            PlayerId(1),
            [0.0, 0.0, 0.0],
            0,
            0,
            caps,
            t0 + Duration::from_secs(2),
            &mut vis,
            &mut delta,
        );
        assert!(
            vis.iter().any(|e| e.entity_id == 99),
            "brand-new 2 m entity must never be starved by 500 m out-of-exit dwelling entities: {vis:?}"
        );

        // query_untracked_scope must sort by dist_sq before truncating to cap=2.
        let batch: Vec<ScopedEntity> = [(1, 250.0), (2, 180.0), (3, 12.0), (4, 5.0), (5, 300.0)]
            .into_iter()
            .map(|(id, x)| ScopedEntity {
                entity_id: id,
                kind: ScopedEntityKind::Ped,
                pos: [x, 0.0, 0.0],
                routing_bucket: 0,
                owner_player: None,
                vehicle_id: 0,
                combat_relevant: false,
                voice_active: false,
            })
            .collect();
        grid.rebuild(&batch);
        let mut scratch = Vec::new();
        grid.query_untracked_scope(
            PlayerId(1),
            [0.0, 0.0, 0.0],
            0,
            caps,
            &mut scratch,
            &mut vis,
        );
        let ids: Vec<u32> = vis.iter().map(|e| e.entity_id).collect();
        assert_eq!(
            ids,
            vec![3, 4],
            "untracked scope must pick the 2 closest entities"
        );
    }

    /// Scope changes over 200 steps of a 128-player crowd within 5-25 m of the observer, every
    /// player moving up to 0.5 m a step (deterministic). Returns entered + left.
    fn crowd_churn() -> usize {
        let mut seed = 0x2545_F491_4F6C_DD1D_u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f32 / (1u64 << 53) as f32
        };
        let mut pos: Vec<[f32; 2]> = (0..128)
            .map(|_| {
                let a = rnd() * std::f32::consts::TAU;
                let r = 5.0 + rnd() * 20.0;
                [a.cos() * r, a.sin() * r]
            })
            .collect();
        let mut grid = SpatialHashGrid::new();
        let mut visible = Vec::new();
        let t0 = Instant::now();
        let mut churn = 0;
        for step in 0..200u64 {
            for p in &mut pos {
                p[0] += (rnd() - 0.5) * 1.0;
                p[1] += (rnd() - 0.5) * 1.0;
            }
            let entities: Vec<ScopedEntity> = pos
                .iter()
                .enumerate()
                .map(|(i, p)| ScopedEntity {
                    entity_id: 1000 + i as u32,
                    kind: ScopedEntityKind::Player,
                    pos: [p[0], p[1], 0.0],
                    routing_bucket: DEFAULT_ROUTING_BUCKET,
                    voice_active: false,
                    combat_relevant: false,
                    vehicle_id: 0,
                    owner_player: None,
                })
                .collect();
            grid.rebuild(&entities);
            let delta = grid.compute_observer_scope_at(
                PlayerId(1),
                [0.0, 0.0, 0.0],
                DEFAULT_ROUTING_BUCKET,
                0,
                ScopeCaps::default(),
                t0 + Duration::from_millis(40 * step),
                &mut visible,
            );
            if step > 0 {
                churn += delta.entered.len() + delta.left.len();
            }
        }
        churn
    }

    #[test]
    fn a_crowd_does_not_swap_peers_in_and_out_at_the_cap() {
        let churn = crowd_churn();
        println!("scope churn over 199 steps: {churn}");
        // Pure distance ranking swapped peers on most steps (see the PR); held members only
        // change when a newcomer is clearly nearer.
        assert!(churn < 200, "scope churn {churn}");
    }
}
