//! Non-culling 128 m × 128 m spatial interest grid with distance-scaled tick rates.
//!
//! **CRITICAL INVARIANT ("invisible players must never occur"):**
//! Every connected player within `max_players` is ALWAYS replicated to every other player —
//! players are NEVER culled or hidden by distance. Bandwidth scales cleanly to 64–128+
//! players purely by lowering update cadence for distant peers:
//! - `0..=120 m` (Near): divisor `1` (full tick rate, e.g. 25 Hz)
//! - `120..=350 m` (Mid): divisor `2` (~12.5 Hz, staggered across ticks)
//! - `> 350 m` (Far): divisor `5` (~5 Hz, staggered across ticks)

use std::collections::{BTreeSet, HashMap};

use americasm_proto::PlayerId;

/// Default shared world routing bucket (dimension 0).
pub const DEFAULT_ROUTING_BUCKET: u32 = 0;

/// Base routing bucket ID for optional private Character Creator isolation (`10_000 + player_id`).
pub const CREATOR_ROUTING_BUCKET_BASE: u32 = 10_000;

/// Grid cell edge length in world meters (128 m cells).
pub const INTEREST_CELL_SIZE_M: f32 = 128.0;

/// Reciprocal cell size (`1.0 / 128.0`) for multiplication instead of float division.
const INV_CELL_SIZE_M: f32 = 1.0 / INTEREST_CELL_SIZE_M;

/// Distance threshold for full-rate updates (meters).
pub const NEAR_RADIUS_M: f32 = 120.0;

/// Distance threshold for half-rate updates (meters). Beyond this, peers use far-rate (5 Hz).
pub const MID_RADIUS_M: f32 = 350.0;

const NEAR_RADIUS_SQ: f32 = NEAR_RADIUS_M * NEAR_RADIUS_M;
const MID_RADIUS_SQ: f32 = MID_RADIUS_M * MID_RADIUS_M;

/// Tick-rate divisor for each spatial tier.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum InterestTier {
    /// `0..=120 m` — every tick (divisor 1, e.g. 25 Hz).
    Near,
    /// `120..=350 m` — every 2nd tick (divisor 2, e.g. 12.5 Hz).
    Mid,
    /// `> 350 m` — every 5th tick (divisor 5, e.g. 5 Hz). Never culled!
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

/// 2D cell coordinates (`floor(x / 128)`, `floor(y / 128)`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct GridCell {
    pub x: i32,
    pub y: i32,
}

impl GridCell {
    #[inline(always)]
    pub fn from_pos(pos: [f32; 3]) -> Self {
        Self {
            x: (pos[0] * INV_CELL_SIZE_M).floor() as i32,
            y: (pos[1] * INV_CELL_SIZE_M).floor() as i32,
        }
    }
}

/// 128 m × 128 m flat spatial index rebuilt in-place per broadcast tick with zero steady-state
/// heap allocations (contiguous sorted cell ranges + flat actor slice).
#[derive(Clone, Debug, Default)]
pub struct InterestGrid {
    scratch_pairs: Vec<(GridCell, PlayerId)>,
    cell_actors: Vec<PlayerId>,
    /// Sorted by `GridCell` `(x, y)` for O(log C) cache-hot binary search.
    cell_ranges: Vec<(GridCell, u32, u32)>,
}

impl InterestGrid {
    pub fn new() -> Self {
        Self::default()
    }

    /// Rebuilds the 128 m × 128 m grid in-place from the current tick's active `(PlayerId, pos)`
    /// list with zero per-cell `Vec` allocations.
    pub fn rebuild(&mut self, actors: impl IntoIterator<Item = (PlayerId, [f32; 3])>) {
        self.scratch_pairs.clear();
        self.cell_actors.clear();
        self.cell_ranges.clear();

        for (id, pos) in actors {
            self.scratch_pairs.push((GridCell::from_pos(pos), id));
        }
        if self.scratch_pairs.is_empty() {
            return;
        }
        self.scratch_pairs.sort_unstable_by_key(|&(cell, _)| cell);

        let mut i = 0usize;
        let len = self.scratch_pairs.len();
        while i < len {
            let cell = self.scratch_pairs[i].0;
            let start = self.cell_actors.len() as u32;
            while i < len && self.scratch_pairs[i].0 == cell {
                self.cell_actors.push(self.scratch_pairs[i].1);
                i += 1;
            }
            let end = self.cell_actors.len() as u32;
            self.cell_ranges.push((cell, start, end));
        }
    }

    #[inline]
    pub fn cell_count(&self) -> usize {
        self.cell_ranges.len()
    }

    /// Returns all actors currently located in `cell` (O(log C) over flat L1-friendly array).
    #[inline]
    pub fn actors_in_cell(&self, cell: GridCell) -> &[PlayerId] {
        match self.cell_ranges.binary_search_by_key(&cell, |&(c, _, _)| c) {
            Ok(idx) => {
                let (_, start, end) = self.cell_ranges[idx];
                &self.cell_actors[start as usize..end as usize]
            }
            Err(_) => &[],
        }
    }

    /// Computes the [`InterestTier`] between `observer_pos` and `subject_pos`.
    #[inline(always)]
    pub fn tier_between(observer_pos: [f32; 3], subject_pos: [f32; 3]) -> InterestTier {
        let dx = observer_pos[0] - subject_pos[0];
        let dy = observer_pos[1] - subject_pos[1];
        InterestTier::from_distance_sq(dx * dx + dy * dy)
    }

    /// Fast-path [`Self::should_send`] using caller-precomputed `tick_mod_2` (`server_tick & 1`)
    /// and `tick_mod_5` (`server_tick % 5`) to eliminate integer division inside O(N²) loops.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn should_send_precomputed(
        &self,
        recipient: PlayerId,
        recipient_pos: [f32; 3],
        subject: PlayerId,
        subject_pos: [f32; 3],
        tick_mod_2: u32,
        tick_mod_5: u32,
        first_sync: bool,
    ) -> bool {
        if recipient == subject {
            return false;
        }
        if first_sync {
            return true;
        }
        let dx = recipient_pos[0] - subject_pos[0];
        let dy = recipient_pos[1] - subject_pos[1];
        let dist_sq = dx * dx + dy * dy;
        if dist_sq <= NEAR_RADIUS_SQ {
            true
        } else if dist_sq <= MID_RADIUS_SQ {
            let sum = u32::from(recipient.raw()).wrapping_add(u32::from(subject.raw()));
            (sum & 1) == tick_mod_2
        } else {
            let sum = u32::from(recipient.raw()).wrapping_add(u32::from(subject.raw()));
            (sum % 5) == tick_mod_5
        }
    }

    /// Returns whether `subject` in `subject_bucket` should be replicated to `recipient` in
    /// `recipient_bucket` on `server_tick`.
    ///
    /// Enforces strict dimension isolation across distinct routing buckets while preserving
    /// **zero culling** within the same bucket.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn should_send_in_bucket(
        &self,
        recipient: PlayerId,
        recipient_pos: [f32; 3],
        recipient_bucket: u32,
        subject: PlayerId,
        subject_pos: [f32; 3],
        subject_bucket: u32,
        server_tick: u32,
        first_sync: bool,
    ) -> bool {
        if recipient_bucket != subject_bucket {
            return false;
        }
        self.should_send(
            recipient,
            recipient_pos,
            subject,
            subject_pos,
            server_tick,
            first_sync,
        )
    }

    /// Returns whether `subject` should be included in `recipient`'s snapshot on `server_tick`.
    ///
    /// Guarantees **zero culling**: every subject is sent on `first_sync` (immediate initial
    /// visibility!) and thereafter on a deterministic staggered cadence (`divisor` 1, 2, or 5)
    /// so packets spread evenly across server ticks.
    #[inline(always)]
    pub fn should_send(
        &self,
        recipient: PlayerId,
        recipient_pos: [f32; 3],
        subject: PlayerId,
        subject_pos: [f32; 3],
        server_tick: u32,
        first_sync: bool,
    ) -> bool {
        if recipient == subject {
            return false;
        }
        if first_sync {
            return true;
        }
        let dx = recipient_pos[0] - subject_pos[0];
        let dy = recipient_pos[1] - subject_pos[1];
        let dist_sq = dx * dx + dy * dy;
        if dist_sq <= NEAR_RADIUS_SQ {
            true
        } else if dist_sq <= MID_RADIUS_SQ {
            let sum = u32::from(recipient.raw()).wrapping_add(u32::from(subject.raw()));
            (server_tick & 1) == (sum & 1)
        } else {
            let sum = u32::from(recipient.raw()).wrapping_add(u32::from(subject.raw()));
            (server_tick % 5) == (sum % 5)
        }
    }
}

// ============================================================================
// V3.1 OneSync Infinity — Hierarchical Spatial Hash Grid, 4-Tier LOD, Hard Caps,
// Scope Enter/Leave Deltas, and 160 m Lowest-RTT Zone Population Owner Election
// ============================================================================

/// 2D spatial hash grid cell edge length for OneSync Infinity (80.0 m).
pub const INFINITY_CELL_SIZE_M: f32 = 80.0;
const INV_INFINITY_CELL_SIZE_M: f32 = 1.0 / INFINITY_CELL_SIZE_M;

/// 4-tier OneSync Infinity LOD radius thresholds (meters).
pub const LOD_NEAR_RADIUS_M: f32 = 40.0;
pub const LOD_MID_RADIUS_M: f32 = 120.0;
pub const LOD_FAR_RADIUS_M: f32 = 300.0;

const LOD_NEAR_RADIUS_SQ: f32 = LOD_NEAR_RADIUS_M * LOD_NEAR_RADIUS_M;
const LOD_MID_RADIUS_SQ: f32 = LOD_MID_RADIUS_M * LOD_MID_RADIUS_M;
const LOD_FAR_RADIUS_SQ: f32 = LOD_FAR_RADIUS_M * LOD_FAR_RADIUS_M;

/// Default per-observer hard entity pool caps (prevents client pool overflow in 256-player scenes).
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
    /// `0..=40 m` — 30 Hz (tick divisor 1 at 30 Hz server tick).
    Near,
    /// `40..=120 m` — 15 Hz (tick divisor 2).
    Mid,
    /// `120..=300 m` — 5 Hz (tick divisor 6).
    Far,
    /// `> 300 m` — culled (0 Hz, out of observer scope).
    Culled,
}

impl LodTier {
    #[inline(always)]
    pub fn from_distance_sq(dist_sq: f32) -> Self {
        if !dist_sq.is_finite() || dist_sq > LOD_FAR_RADIUS_SQ {
            Self::Culled
        } else if dist_sq <= LOD_NEAR_RADIUS_SQ {
            Self::Near
        } else if dist_sq <= LOD_MID_RADIUS_SQ {
            Self::Mid
        } else {
            Self::Far
        }
    }

    /// Target replication cadence in Hz assuming a 30 Hz server tick.
    #[inline(always)]
    pub const fn target_hz(self) -> u16 {
        match self {
            Self::Near => 30,
            Self::Mid => 15,
            Self::Far => 5,
            Self::Culled => 0,
        }
    }

    /// Tick divisor for a 30 Hz base tick (`None` when culled).
    #[inline(always)]
    pub const fn tick_divisor(self) -> Option<u32> {
        match self {
            Self::Near => Some(1),
            Self::Mid => Some(2),
            Self::Far => Some(6),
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
                let phase = (observer.raw() as u32).wrapping_add(entity_id) % 6;
                (server_tick % 6) == phase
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
}

/// Fast 2D 80 m spatial hash grid with 4-tier LOD, priority-ranked hard entity caps,
/// and per-observer deterministic scope enter/leave tracking.
#[derive(Clone, Debug, Default)]
pub struct SpatialHashGrid {
    entities: Vec<ScopedEntity>,
    cells: HashMap<(i32, i32), Vec<usize>>,
    observer_visible: HashMap<PlayerId, BTreeSet<u32>>,
    query_scratch: Vec<usize>,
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
        self.cells.len()
    }

    /// Rebuilds the 80 m spatial hash grid from the current tick's entity slice.
    pub fn rebuild(&mut self, entities: &[ScopedEntity]) {
        self.entities.clear();
        self.entities.extend_from_slice(entities);
        for bucket in self.cells.values_mut() {
            bucket.clear();
        }
        for (idx, ent) in self.entities.iter().enumerate() {
            if !ent.pos[0].is_finite() || !ent.pos[1].is_finite() {
                continue;
            }
            let cell = Self::cell_of(ent.pos);
            self.cells.entry(cell).or_default().push(idx);
        }
        self.cells.retain(|_, v| !v.is_empty());
    }

    /// Appends indices of all entities located in cells overlapping `radius_m` around `center`.
    pub fn query_radius(&self, center: [f32; 3], radius_m: f32, out: &mut Vec<usize>) {
        out.clear();
        if !center[0].is_finite()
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

        for cx in min_cx..=max_cx {
            for cy in min_cy..=max_cy {
                if let Some(indices) = self.cells.get(&(cx, cy)) {
                    out.extend_from_slice(indices);
                }
            }
        }
    }

    /// Removes all tracked visibility state for a disconnected observer.
    pub fn remove_observer(&mut self, observer: PlayerId) -> Vec<u32> {
        self.observer_visible
            .remove(&observer)
            .map(|set| set.into_iter().collect())
            .unwrap_or_default()
    }

    /// Returns the currently visible entity IDs for `observer` (if tracked).
    pub fn visible_set(&self, observer: PlayerId) -> Option<&BTreeSet<u32>> {
        self.observer_visible.get(&observer)
    }

    /// Computes `observer`'s capped, priority-ranked visible entity scope and emits a deterministic
    /// [`ScopeDelta`] (`entered` / `left`) relative to the observer's previous tick.
    pub fn compute_observer_scope(
        &mut self,
        observer: PlayerId,
        observer_pos: [f32; 3],
        observer_bucket: u32,
        caps: ScopeCaps,
        out_visible: &mut Vec<ScopeEntry>,
    ) -> ScopeDelta {
        out_visible.clear();
        let mut scratch = std::mem::take(&mut self.query_scratch);
        self.query_radius(observer_pos, LOD_FAR_RADIUS_M, &mut scratch);

        let mut ped_candidates: Vec<(u8, f32, ScopeEntry)> = Vec::new();
        let mut veh_candidates: Vec<(u8, f32, ScopeEntry)> = Vec::new();
        let mut prop_candidates: Vec<(u8, f32, ScopeEntry)> = Vec::new();

        for &idx in &scratch {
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
            // Priority bucket (lower = higher priority):
            // 0 = combat + voice, 1 = combat, 2 = voice, 3 = standard proximity.
            let priority_rank: u8 = match (ent.combat_relevant, ent.voice_active) {
                (true, true) => 0,
                (true, false) => 1,
                (false, true) => 2,
                (false, false) => 3,
            };
            let entry = ScopeEntry {
                entity_id: ent.entity_id,
                kind: ent.kind,
                tier,
                dist_sq,
            };
            match ent.kind {
                ScopedEntityKind::Player | ScopedEntityKind::Ped => {
                    ped_candidates.push((priority_rank, dist_sq, entry));
                }
                ScopedEntityKind::Vehicle => {
                    veh_candidates.push((priority_rank, dist_sq, entry));
                }
                ScopedEntityKind::Prop => {
                    prop_candidates.push((priority_rank, dist_sq, entry));
                }
            }
        }
        self.query_scratch = scratch;

        let cmp_candidate = |a: &(u8, f32, ScopeEntry), b: &(u8, f32, ScopeEntry)| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.total_cmp(&b.1))
                .then_with(|| a.2.entity_id.cmp(&b.2.entity_id))
        };

        ped_candidates.sort_unstable_by(cmp_candidate);
        veh_candidates.sort_unstable_by(cmp_candidate);
        prop_candidates.sort_unstable_by(cmp_candidate);

        ped_candidates.truncate(caps.max_peds);
        veh_candidates.truncate(caps.max_vehicles);
        prop_candidates.truncate(caps.max_props);

        let mut new_set = BTreeSet::new();
        for (_, _, entry) in ped_candidates
            .into_iter()
            .chain(veh_candidates)
            .chain(prop_candidates)
        {
            new_set.insert(entry.entity_id);
            out_visible.push(entry);
        }
        out_visible.sort_unstable_by_key(|e| e.entity_id);

        let prev_set = self.observer_visible.entry(observer).or_default();
        let entered: Vec<u32> = new_set.difference(prev_set).copied().collect();
        let left: Vec<u32> = prev_set.difference(&new_set).copied().collect();
        *prev_set = new_set;

        ScopeDelta { entered, left }
    }
}

/// 160 m × 160 m population-zone lowest-RTT owner election for OneSync Infinity.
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
    fn lod_tiers_and_cadences_match_v3_1_spec() {
        assert_eq!(LodTier::from_distance_sq(0.0), LodTier::Near);
        assert_eq!(LodTier::from_distance_sq(40.0 * 40.0), LodTier::Near);
        assert_eq!(LodTier::Near.target_hz(), 30);
        assert_eq!(LodTier::Near.tick_divisor(), Some(1));

        assert_eq!(LodTier::from_distance_sq(40.1 * 40.1), LodTier::Mid);
        assert_eq!(LodTier::from_distance_sq(120.0 * 120.0), LodTier::Mid);
        assert_eq!(LodTier::Mid.target_hz(), 15);
        assert_eq!(LodTier::Mid.tick_divisor(), Some(2));

        assert_eq!(LodTier::from_distance_sq(120.1 * 120.1), LodTier::Far);
        assert_eq!(LodTier::from_distance_sq(300.0 * 300.0), LodTier::Far);
        assert_eq!(LodTier::Far.target_hz(), 5);
        assert_eq!(LodTier::Far.tick_divisor(), Some(6));

        assert_eq!(LodTier::from_distance_sq(300.1 * 300.1), LodTier::Culled);
        assert_eq!(LodTier::Culled.target_hz(), 0);
        assert_eq!(LodTier::Culled.tick_divisor(), None);
        assert!(!LodTier::Culled.should_send_on_tick(0, PlayerId(1), 42));
    }

    #[test]
    fn spatial_grid_256_entities_caps_priority_and_scope_deltas() {
        let mut grid = SpatialHashGrid::new();
        let mut entities = Vec::with_capacity(256);

        // 160 peds + 96 vehicles around the origin, plus a few far (>300m) culled ones.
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
                // Make entity 140 voice-active and entity 145 combat-relevant despite being further!
                voice_active: i == 140,
                combat_relevant: i == 145,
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
                owner_player: None,
            });
        }

        grid.rebuild(&entities);
        let mut visible = Vec::new();
        let delta1 = grid.compute_observer_scope(
            PlayerId(1),
            [0.0, 0.0, 10.0],
            DEFAULT_ROUTING_BUCKET,
            ScopeCaps::default(),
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
        // Priority overrides: distant voice (140) and combat (145) MUST be included despite >64 closer peds!
        assert!(visible.iter().any(|e| e.entity_id == 140));
        assert!(visible.iter().any(|e| e.entity_id == 145));
        // Culled entities (>300m) MUST NOT be included.
        assert!(
            !visible
                .iter()
                .any(|e| e.entity_id >= 151 && e.entity_id <= 160)
        );
        // First tick: every visible entity entered scope, none left.
        assert_eq!(delta1.entered.len(), 128);
        assert!(delta1.left.is_empty());

        // Move observer 600 m away -> all previous entities leave scope!
        let delta2 = grid.compute_observer_scope(
            PlayerId(1),
            [1000.0, 1000.0, 10.0],
            DEFAULT_ROUTING_BUCKET,
            ScopeCaps::default(),
            &mut visible,
        );
        assert!(visible.is_empty());
        assert!(delta2.entered.is_empty());
        assert_eq!(delta2.left.len(), 128);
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
}
