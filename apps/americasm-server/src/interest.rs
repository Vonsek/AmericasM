//! Non-culling 128 m × 128 m spatial interest grid with distance-scaled tick rates.
//!
//! **CRITICAL INVARIANT ("invisible players must never occur"):**
//! Every connected player within `max_players` is ALWAYS replicated to every other player —
//! players are NEVER culled or hidden by distance. Bandwidth scales cleanly to 64–128+
//! players purely by lowering update cadence for distant peers:
//! - `0..=120 m` (Near): divisor `1` (full tick rate, e.g. 25 Hz)
//! - `120..=350 m` (Mid): divisor `2` (~12.5 Hz, staggered across ticks)
//! - `> 350 m` (Far): divisor `5` (~5 Hz, staggered across ticks)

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
