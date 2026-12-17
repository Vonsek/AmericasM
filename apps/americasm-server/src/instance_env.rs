//! Independent per-routing-bucket world environments (F09).
//!
//! Extends AmericasM routing buckets with isolated weather, time of day, independent clock
//! progression/freeze/time-scale, smooth weather transitions, default inheritance from the
//! global world environment, late-join synchronization, bucket transition restoration,
//! monotonic instance generation tracking, and automatic cleanup on destroy or empty reuse.
//!
//! # Performance & Bounds
//! - Bounded override table ([`MAX_INSTANCE_ENVS`]) and generation table ([`MAX_TRACKED_GENERATIONS`]).
//! - Zero per-frame heap allocations on [`InstanceEnvManager::tick`] and
//!   [`InstanceEnvManager::plan_tick_broadcasts`] once scratch buffers are warmed.

use std::collections::{BTreeMap, BTreeSet};

use americasm_proto::instance_state::{InstanceEnvSyncFrame, sanitize_world_env};
use americasm_proto::{PlayerId, WorldEnvState};
use americasm_scripting::instance_world_api::InstanceEnvOp;

use crate::interest::DEFAULT_ROUTING_BUCKET;

/// Base real seconds per in-game minute at `time_scale = 1.0` (matches `WorldStateManager`).
pub const BASE_SECONDS_PER_GAME_MINUTE: f32 = 2.0;

/// Maximum concurrent routing buckets holding custom environment overrides.
pub const MAX_INSTANCE_ENVS: usize = 1024;

/// Maximum active bucket lifecycle generation records retained simultaneously.
pub const MAX_TRACKED_GENERATIONS: usize = 4096;

/// Maximum per-player transition epoch entries tracked simultaneously (above `MAX_ALLOWED_PLAYERS`).
pub const MAX_TRACKED_PLAYER_EPOCHS: usize = 2048;

/// Maximum single-step `dt_secs` accepted by clock advancement (24 real hours) for O(1) safety.
const MAX_CLOCK_STEP_SECS: f64 = 86_400.0;

/// Minimum progress increment (`5%`) between network broadcasts during a smooth weather transition.
pub const WEATHER_TRANSITION_SYNC_STEP: f32 = 0.05;

/// Default grace period (seconds) before an unoccupied script-preconfigured instance is
/// auto-pruned by housekeeping (if no player ever entered it yet).
pub const DEFAULT_PRE_JOIN_GRACE_SECS: f32 = 60.0;

/// Maximum permitted smooth weather transition duration (1 hour).
pub const MAX_WEATHER_TRANSITION_SECS: f32 = 3600.0;

/// Maximum permitted per-instance clock speed multiplier.
pub const MAX_TIME_SCALE: f32 = 60.0;

/// Active linear weather transition state.
#[derive(Copy, Clone, Debug, PartialEq)]
struct WeatherTransition {
    elapsed_secs: f32,
    duration_secs: f32,
    last_synced_pct: f32,
}

/// Optional per-instance weather override state.
#[derive(Copy, Clone, Debug, PartialEq)]
struct WeatherOverride {
    weather_hash: u32,
    next_weather_hash: u32,
    transition_pct: f32,
    transition: Option<WeatherTransition>,
}

/// Optional per-instance clock override state.
#[derive(Copy, Clone, Debug, PartialEq)]
struct TimeOverride {
    hour: u8,
    minute: u8,
    second: u8,
    clock_accum_secs: f32,
}

/// Per-routing-bucket environment override record.
///
/// Any `None` field transparently inherits from the global [`WorldEnvState`].
#[derive(Clone, Debug, PartialEq)]
struct InstanceEnvEntry {
    weather: Option<WeatherOverride>,
    time: Option<TimeOverride>,
    freeze_clock: Option<bool>,
    time_scale: f32,
    population_density: Option<f32>,
    server_controls_population: Option<bool>,
    enable_wanted_police: Option<bool>,
    auto_cleanup: bool,
    was_occupied: bool,
    idle_unoccupied_secs: f32,
}

impl Default for InstanceEnvEntry {
    fn default() -> Self {
        Self {
            weather: None,
            time: None,
            freeze_clock: None,
            time_scale: 1.0,
            population_density: None,
            server_controls_population: None,
            enable_wanted_police: None,
            auto_cleanup: true,
            was_occupied: false,
            idle_unoccupied_secs: 0.0,
        }
    }
}

impl InstanceEnvEntry {
    /// Returns `true` when every field inherits from global and no custom policy is active.
    fn is_all_inherited(&self) -> bool {
        self.weather.is_none()
            && self.time.is_none()
            && self.freeze_clock.is_none()
            && (self.time_scale - 1.0).abs() <= f32::EPSILON
            && self.population_density.is_none()
            && self.server_controls_population.is_none()
            && self.enable_wanted_police.is_none()
    }
}

/// Read-only diagnostic snapshot of a routing bucket's effective environment and inheritance state.
#[derive(Clone, Debug, PartialEq)]
pub struct InstanceEnvInspection {
    pub routing_bucket: u32,
    pub generation: u64,
    pub effective_env: WorldEnvState,
    pub inherits_weather: bool,
    pub inherits_time: bool,
    pub inherits_freeze_clock: bool,
    pub time_scale: f32,
    pub has_active_transition: bool,
    pub auto_cleanup: bool,
}

/// Result of advancing global + per-instance environments by one server tick.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TickEnvChanges<'a> {
    /// Whether the global world environment changed (clock minute tick or weather transition step).
    pub global_changed: bool,
    /// Whether the global clock specifically ticked over a minute.
    pub global_clock_changed: bool,
    /// Whether the global weather specifically changed or stepped a transition.
    pub global_weather_changed: bool,
    /// Routing buckets with overrides whose effective environment changed this tick.
    pub dirty_override_buckets: &'a [u32],
}

impl TickEnvChanges<'_> {
    /// Returns `true` if either the global environment or any instance override changed.
    #[inline]
    pub const fn any_changed(&self) -> bool {
        self.global_changed || !self.dirty_override_buckets.is_empty()
    }
}

/// Output of [`InstanceEnvManager::on_player_bucket_transition`] /
/// [`InstanceEnvManager::on_player_moved_bucket`] instructing the server what environment to
/// synchronize to the moving player and whether the old bucket was cleaned.
#[derive(Clone, Debug, PartialEq)]
pub struct BucketTransitionEnvPlan {
    pub from_bucket: u32,
    pub to_bucket: u32,
    pub to_generation: u64,
    pub transition_epoch: u64,
    pub new_env: WorldEnvState,
    pub env_changed: bool,
    pub from_bucket_cleaned: bool,
}

impl BucketTransitionEnvPlan {
    /// Builds a capability-gated [`InstanceEnvSyncFrame`] advancing the client's fence.
    #[inline]
    pub fn to_sync_frame(&self) -> InstanceEnvSyncFrame {
        InstanceEnvSyncFrame {
            routing_bucket: self.to_bucket,
            generation: self.to_generation,
            transition_epoch: self.transition_epoch,
            env: self.new_env.clone(),
        }
    }
}

/// Targeted environment delivery item produced by broadcast planners.
#[derive(Clone, Debug, PartialEq)]
pub struct EnvBroadcastTarget {
    pub player_id: PlayerId,
    pub routing_bucket: u32,
    pub generation: u64,
    pub transition_epoch: u64,
    pub env: WorldEnvState,
}

impl EnvBroadcastTarget {
    /// Builds a capability-gated [`InstanceEnvSyncFrame`] for capable peers.
    #[inline]
    pub fn to_sync_frame(&self) -> InstanceEnvSyncFrame {
        InstanceEnvSyncFrame {
            routing_bucket: self.routing_bucket,
            generation: self.generation,
            transition_epoch: self.transition_epoch,
            env: self.env.clone(),
        }
    }
}

/// Errors returned by bounded instance environment operations.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum InstanceEnvError {
    /// Override table has reached [`MAX_INSTANCE_ENVS`].
    CapacityFull { limit: usize },
}

/// Authoritative server manager for global + per-routing-bucket independent environments.
#[derive(Clone, Debug)]
pub struct InstanceEnvManager {
    global_env: WorldEnvState,
    global_clock_accum_secs: f32,
    global_weather_transition: Option<WeatherTransition>,
    overrides: BTreeMap<u32, InstanceEnvEntry>,
    bucket_generations: BTreeMap<u32, u64>,
    player_transition_epochs: BTreeMap<PlayerId, u64>,
    /// Single-shot per-session `EVENT_LMP3_HELLO` guard (`M2-LMP3-01`), cleared on disconnect.
    lmp3_hello_synced: BTreeSet<PlayerId>,
    next_generation: u64,
    pre_join_grace_secs: f32,
    last_global_changed: bool,
    /// Pre-allocated scratch buffer (sorted ascending by bucket ID) so [`Self::tick`] performs
    /// zero per-frame allocations.
    dirty_buckets_scratch: Vec<u32>,
}

impl Default for InstanceEnvManager {
    fn default() -> Self {
        Self::new()
    }
}

impl InstanceEnvManager {
    /// Creates a new manager inheriting the default Leonida [`WorldEnvState`] on bucket `0`.
    pub fn new() -> Self {
        let mut bucket_generations = BTreeMap::new();
        bucket_generations.insert(DEFAULT_ROUTING_BUCKET, 1);
        Self {
            global_env: WorldEnvState::default(),
            global_clock_accum_secs: 0.0,
            global_weather_transition: None,
            overrides: BTreeMap::new(),
            bucket_generations,
            player_transition_epochs: BTreeMap::new(),
            lmp3_hello_synced: BTreeSet::new(),
            next_generation: 2,
            pre_join_grace_secs: DEFAULT_PRE_JOIN_GRACE_SECS,
            last_global_changed: false,
            dirty_buckets_scratch: Vec::with_capacity(64),
        }
    }

    /// Configures how long a script-preconfigured but never-occupied instance survives before
    /// housekeeping prunes it.
    pub fn set_pre_join_grace_secs(&mut self, secs: f32) {
        self.pre_join_grace_secs = if secs.is_finite() && secs >= 0.0 {
            secs
        } else {
            DEFAULT_PRE_JOIN_GRACE_SECS
        };
    }

    /// Returns the baseline global [`WorldEnvState`].
    #[inline]
    pub const fn global_env(&self) -> &WorldEnvState {
        &self.global_env
    }

    /// Number of routing buckets currently holding custom environment overrides.
    #[inline]
    pub fn override_count(&self) -> usize {
        self.overrides.len()
    }

    /// Returns `true` if `bucket` currently has an active custom environment override.
    #[inline]
    pub fn has_override(&self, bucket: u32) -> bool {
        self.overrides.contains_key(&bucket)
    }

    /// Returns the current lifecycle generation for `bucket` (`0` if inactive/unallocated).
    #[inline]
    pub fn bucket_generation(&self, bucket: u32) -> u64 {
        self.bucket_generations.get(&bucket).copied().unwrap_or(0)
    }

    /// Returns a connected player's current monotonic bucket-transition epoch (`0` if untracked).
    #[inline]
    pub fn player_transition_epoch(&self, player_id: PlayerId) -> u64 {
        self.player_transition_epochs
            .get(&player_id)
            .copied()
            .unwrap_or(0)
    }

    fn advance_player_epoch(&mut self, player_id: PlayerId) -> u64 {
        if let Some(epoch) = self.player_transition_epochs.get_mut(&player_id) {
            *epoch = epoch.wrapping_add(1).max(1);
            return *epoch;
        }
        if self.player_transition_epochs.len() >= MAX_TRACKED_PLAYER_EPOCHS
            && let Some(oldest) = self.player_transition_epochs.keys().next().copied()
        {
            self.player_transition_epochs.remove(&oldest);
        }
        self.player_transition_epochs.insert(player_id, 1);
        1
    }

    /// Ensures `bucket` has an active monotonic lifecycle generation and returns it.
    pub fn ensure_bucket_generation(&mut self, bucket: u32) -> u64 {
        if let Some(&generation) = self.bucket_generations.get(&bucket) {
            return generation;
        }
        if self.bucket_generations.len() >= MAX_TRACKED_GENERATIONS {
            // Evict the oldest non-default inactive bucket generation record if full.
            if let Some(evict_bucket) = self
                .bucket_generations
                .iter()
                .filter(|&(&b, _)| b != DEFAULT_ROUTING_BUCKET && !self.overrides.contains_key(&b))
                .min_by_key(|&(_, &g)| g)
                .map(|(&b, _)| b)
            {
                self.bucket_generations.remove(&evict_bucket);
            }
        }
        let generation = self.alloc_generation();
        self.bucket_generations.insert(bucket, generation);
        generation
    }

    #[inline]
    fn alloc_generation(&mut self) -> u64 {
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        generation
    }

    /// Replaces the baseline global [`WorldEnvState`] (clearing any active global weather
    /// transition unless `env.transition_pct > 0.0`).
    pub fn set_global_env(&mut self, env: WorldEnvState) -> WorldEnvState {
        let canonical = sanitize_world_env(env);
        self.global_clock_accum_secs =
            (f32::from(canonical.second) / 60.0) * BASE_SECONDS_PER_GAME_MINUTE;
        if canonical.weather_hash == canonical.next_weather_hash || canonical.transition_pct <= 0.0
        {
            self.global_weather_transition = None;
        }
        self.global_env = canonical.clone();
        canonical
    }

    /// Sets global weather with optional smooth linear transition duration (`0.0` = instant).
    pub fn set_global_weather(
        &mut self,
        target_weather_hash: u32,
        transition_secs: f32,
    ) -> WorldEnvState {
        let duration = sanitize_transition_secs(transition_secs);
        let current = current_visual_weather(
            self.global_env.weather_hash,
            self.global_env.next_weather_hash,
            self.global_env.transition_pct,
        );
        if duration <= 0.0 || current == target_weather_hash {
            self.global_env.weather_hash = target_weather_hash;
            self.global_env.next_weather_hash = target_weather_hash;
            self.global_env.transition_pct = 0.0;
            self.global_weather_transition = None;
        } else {
            self.global_env.weather_hash = current;
            self.global_env.next_weather_hash = target_weather_hash;
            self.global_env.transition_pct = 0.0;
            self.global_weather_transition = Some(WeatherTransition {
                elapsed_secs: 0.0,
                duration_secs: duration,
                last_synced_pct: 0.0,
            });
        }
        self.global_env.clone()
    }

    /// Sets global time of day (`hour`, `minute`, `second`).
    pub fn set_global_time(&mut self, hour: u8, minute: u8, second: u8) -> WorldEnvState {
        self.global_env.hour = hour % 24;
        self.global_env.minute = minute % 60;
        self.global_env.second = second % 60;
        self.global_clock_accum_secs =
            (f32::from(self.global_env.second) / 60.0) * BASE_SECONDS_PER_GAME_MINUTE;
        self.global_env.clone()
    }

    /// Sets whether the global world clock is frozen.
    pub fn set_global_freeze_clock(&mut self, frozen: bool) -> WorldEnvState {
        self.global_env.freeze_clock = frozen;
        self.global_env.clone()
    }

    /// Sets global opt-in population control.
    pub fn set_global_population_control(&mut self, enabled: bool, density: f32) -> WorldEnvState {
        self.global_env.server_controls_population = enabled;
        if density.is_finite() {
            self.global_env.population_density = density.clamp(0.0, 2.0);
        }
        self.global_env.clone()
    }

    fn get_or_insert_override(
        &mut self,
        bucket: u32,
    ) -> Result<&mut InstanceEnvEntry, InstanceEnvError> {
        if !self.overrides.contains_key(&bucket) && self.overrides.len() >= MAX_INSTANCE_ENVS {
            return Err(InstanceEnvError::CapacityFull {
                limit: MAX_INSTANCE_ENVS,
            });
        }
        self.ensure_bucket_generation(bucket);
        Ok(self.overrides.entry(bucket).or_default())
    }

    /// Sets per-instance weather for `bucket`, optionally transitioning smoothly over
    /// `transition_secs` (`0.0` = immediate switch).
    pub fn set_instance_weather(
        &mut self,
        bucket: u32,
        target_weather_hash: u32,
        transition_secs: f32,
    ) -> Result<WorldEnvState, InstanceEnvError> {
        let duration = sanitize_transition_secs(transition_secs);
        let current_env = self.resolve_env(bucket);
        let current = current_visual_weather(
            current_env.weather_hash,
            current_env.next_weather_hash,
            current_env.transition_pct,
        );
        let entry = self.get_or_insert_override(bucket)?;
        entry.idle_unoccupied_secs = 0.0;
        if duration <= 0.0 || current == target_weather_hash {
            entry.weather = Some(WeatherOverride {
                weather_hash: target_weather_hash,
                next_weather_hash: target_weather_hash,
                transition_pct: 0.0,
                transition: None,
            });
        } else {
            entry.weather = Some(WeatherOverride {
                weather_hash: current,
                next_weather_hash: target_weather_hash,
                transition_pct: 0.0,
                transition: Some(WeatherTransition {
                    elapsed_secs: 0.0,
                    duration_secs: duration,
                    last_synced_pct: 0.0,
                }),
            });
        }
        Ok(self.resolve_env(bucket))
    }

    /// Clears `bucket`'s weather override so it inherits global weather again.
    pub fn clear_instance_weather(&mut self, bucket: u32) -> WorldEnvState {
        if let Some(entry) = self.overrides.get_mut(&bucket) {
            entry.weather = None;
            if entry.is_all_inherited() {
                self.overrides.remove(&bucket);
            }
        }
        self.resolve_env(bucket)
    }

    /// Sets an independent time of day for `bucket`.
    pub fn set_instance_time(
        &mut self,
        bucket: u32,
        hour: u8,
        minute: u8,
        second: u8,
    ) -> Result<WorldEnvState, InstanceEnvError> {
        let h = hour % 24;
        let m = minute % 60;
        let s = second % 60;
        let entry = self.get_or_insert_override(bucket)?;
        entry.idle_unoccupied_secs = 0.0;
        entry.time = Some(TimeOverride {
            hour: h,
            minute: m,
            second: s,
            clock_accum_secs: (f32::from(s) / 60.0) * BASE_SECONDS_PER_GAME_MINUTE,
        });
        Ok(self.resolve_env(bucket))
    }

    /// Clears `bucket`'s time override (along with independent clock freeze/time-scale)
    /// so it cleanly inherits the global clock again with no contradictory frozen-global state.
    pub fn clear_instance_time(&mut self, bucket: u32) -> WorldEnvState {
        if let Some(entry) = self.overrides.get_mut(&bucket) {
            entry.time = None;
            entry.freeze_clock = None;
            entry.time_scale = 1.0;
            if entry.is_all_inherited() {
                self.overrides.remove(&bucket);
            }
        }
        self.resolve_env(bucket)
    }

    /// Sets whether `bucket`'s clock is frozen (`true`) or actively ticking (`false`).
    ///
    /// When freezing a bucket that currently inherits global time, snapshots the current global
    /// time into the bucket's clock override so the bucket genuinely freezes at that moment
    /// while the global clock continues advancing for other buckets!
    pub fn set_instance_freeze_clock(
        &mut self,
        bucket: u32,
        frozen: bool,
    ) -> Result<WorldEnvState, InstanceEnvError> {
        let snap_hour = self.global_env.hour;
        let snap_minute = self.global_env.minute;
        let snap_second = self.global_env.second;
        let snap_accum = self.global_clock_accum_secs;
        let entry = self.get_or_insert_override(bucket)?;
        entry.idle_unoccupied_secs = 0.0;
        entry.freeze_clock = Some(frozen);
        if entry.time.is_none() {
            // Snapshot global clock at the moment independent freeze/unfreeze policy is applied
            // so this instance diverges cleanly from global clock progression.
            entry.time = Some(TimeOverride {
                hour: snap_hour,
                minute: snap_minute,
                second: snap_second,
                clock_accum_secs: snap_accum,
            });
        }
        Ok(self.resolve_env(bucket))
    }

    /// Clears `bucket`'s freeze-clock override so it inherits global freeze state.
    pub fn clear_instance_freeze_clock(&mut self, bucket: u32) -> WorldEnvState {
        if let Some(entry) = self.overrides.get_mut(&bucket) {
            entry.freeze_clock = None;
            if entry.is_all_inherited() {
                self.overrides.remove(&bucket);
            }
        }
        self.resolve_env(bucket)
    }

    /// Sets an independent clock speed multiplier for `bucket` (`1.0` = normal, `0.0` = paused,
    /// `2.0` = 2x speed, clamped to `0.0..=MAX_TIME_SCALE`).
    ///
    /// If `bucket` does not yet have an independent clock, snapshots the global clock so the
    /// custom progression rate does not fight global clock ticks.
    pub fn set_instance_time_scale(
        &mut self,
        bucket: u32,
        scale: f32,
    ) -> Result<WorldEnvState, InstanceEnvError> {
        let clamped = if scale.is_finite() {
            scale.clamp(0.0, MAX_TIME_SCALE)
        } else {
            1.0
        };
        let snap_hour = self.global_env.hour;
        let snap_minute = self.global_env.minute;
        let snap_second = self.global_env.second;
        let snap_accum = self.global_clock_accum_secs;
        let entry = self.get_or_insert_override(bucket)?;
        entry.idle_unoccupied_secs = 0.0;
        entry.time_scale = clamped;
        if entry.time.is_none() && (clamped - 1.0).abs() > f32::EPSILON {
            entry.time = Some(TimeOverride {
                hour: snap_hour,
                minute: snap_minute,
                second: snap_second,
                clock_accum_secs: snap_accum,
            });
        }
        if entry.is_all_inherited() {
            self.overrides.remove(&bucket);
        }
        Ok(self.resolve_env(bucket))
    }

    /// Sets optional per-instance population density / control overrides.
    pub fn set_instance_population(
        &mut self,
        bucket: u32,
        server_controls_population: Option<bool>,
        population_density: Option<f32>,
    ) -> Result<WorldEnvState, InstanceEnvError> {
        let entry = self.get_or_insert_override(bucket)?;
        entry.idle_unoccupied_secs = 0.0;
        entry.server_controls_population = server_controls_population;
        entry.population_density = population_density
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 2.0));
        if entry.is_all_inherited() {
            self.overrides.remove(&bucket);
        }
        Ok(self.resolve_env(bucket))
    }

    /// Sets whether `bucket` is automatically cleaned up when its last occupant leaves.
    pub fn set_instance_auto_cleanup(
        &mut self,
        bucket: u32,
        auto_cleanup: bool,
    ) -> Result<(), InstanceEnvError> {
        let entry = self.get_or_insert_override(bucket)?;
        entry.auto_cleanup = auto_cleanup;
        Ok(())
    }

    /// Removes all environment overrides for `bucket`, restoring full global inheritance
    /// without destroying the bucket's active lifecycle generation.
    pub fn reset_instance_env(&mut self, bucket: u32) -> WorldEnvState {
        self.overrides.remove(&bucket);
        self.resolve_env(bucket)
    }

    /// Destroys `bucket`'s instance environment immediately and retires its lifecycle generation.
    ///
    /// When `bucket` is later reused, it starts with a clean slate inheriting global environment
    /// and receives a strictly greater monotonic generation ID.
    ///
    /// Returns `true` if `bucket` had an override or active non-default generation that was removed.
    pub fn destroy_instance(&mut self, bucket: u32) -> bool {
        let removed_override = self.overrides.remove(&bucket).is_some();
        let removed_gen = if bucket == DEFAULT_ROUTING_BUCKET {
            // Bucket 0 stays live, but bump its generation on explicit reset.
            let generation = self.alloc_generation();
            self.bucket_generations
                .insert(DEFAULT_ROUTING_BUCKET, generation);
            false
        } else {
            self.bucket_generations.remove(&bucket).is_some()
        };
        removed_override || removed_gen
    }

    /// Computes the effective [`WorldEnvState`] for `bucket`, applying any per-instance overrides
    /// on top of the global [`WorldEnvState`]. Zero heap allocations.
    #[inline]
    pub fn resolve_env(&self, bucket: u32) -> WorldEnvState {
        let mut env = self.global_env.clone();
        if let Some(entry) = self.overrides.get(&bucket) {
            if let Some(w) = &entry.weather {
                env.weather_hash = w.weather_hash;
                env.next_weather_hash = w.next_weather_hash;
                env.transition_pct = w.transition_pct;
            }
            if let Some(t) = &entry.time {
                env.hour = t.hour;
                env.minute = t.minute;
                env.second = t.second;
            }
            if let Some(frozen) = entry.freeze_clock {
                env.freeze_clock = frozen;
            }
            if let Some(density) = entry.population_density {
                env.population_density = density;
            }
            if let Some(ctrl) = entry.server_controls_population {
                env.server_controls_population = ctrl;
            }
            if let Some(police) = entry.enable_wanted_police {
                env.enable_wanted_police = police;
            }
        }
        env
    }

    /// Returns a complete inspection snapshot of `bucket` (effective env + inheritance flags).
    pub fn inspect_instance(&self, bucket: u32) -> InstanceEnvInspection {
        let entry = self.overrides.get(&bucket);
        InstanceEnvInspection {
            routing_bucket: bucket,
            generation: self.bucket_generation(bucket),
            effective_env: self.resolve_env(bucket),
            inherits_weather: entry.is_none_or(|e| e.weather.is_none()),
            inherits_time: entry.is_none_or(|e| e.time.is_none()),
            inherits_freeze_clock: entry.is_none_or(|e| e.freeze_clock.is_none()),
            time_scale: entry.map_or(1.0, |e| e.time_scale),
            has_active_transition: entry
                .and_then(|e| e.weather.as_ref())
                .is_some_and(|w| w.transition.is_some())
                || (entry.is_none_or(|e| e.weather.is_none())
                    && self.global_weather_transition.is_some()),
            auto_cleanup: entry.is_none_or(|e| e.auto_cleanup),
        }
    }

    /// Synchronizes a newly joined (or late-joining) player into `bucket`, marking `bucket`
    /// occupied and returning `(effective_env, generation)`.
    pub fn sync_for_join(&mut self, bucket: u32) -> (WorldEnvState, u64) {
        let generation = self.ensure_bucket_generation(bucket);
        if let Some(entry) = self.overrides.get_mut(&bucket) {
            entry.was_occupied = true;
            entry.idle_unoccupied_secs = 0.0;
        }
        (self.resolve_env(bucket), generation)
    }

    /// Single-shot post-handshake `EVENT_LMP3_HELLO` environment upgrade (`M2-LMP3-01`).
    ///
    /// Emits an initial fenced [`InstanceEnvSyncFrame`] strictly once per session when
    /// `negotiated_caps` includes `CAP_INSTANCE_STATE`. Replayed `EVENT_LMP3_HELLO` frames return
    /// `None` so peers cannot trigger repeated environment snapshot floods.
    pub fn on_lmp3_hello(
        &mut self,
        player_id: PlayerId,
        bucket: u32,
        negotiated_caps: americasm_proto::Lmp3Capabilities,
    ) -> Option<InstanceEnvSyncFrame> {
        if !player_id.is_valid() {
            return None;
        }
        if !self.lmp3_hello_synced.insert(player_id) {
            return None;
        }
        if !americasm_proto::instance_state::peer_supports_instance_state(negotiated_caps) {
            return None;
        }
        Some(self.sync_player_join(player_id, bucket))
    }

    /// Returns `true` if `player_id` has already completed single-shot `EVENT_LMP3_HELLO`.
    #[inline]
    pub fn has_completed_lmp3_hello(&self, player_id: PlayerId) -> bool {
        self.lmp3_hello_synced.contains(&player_id)
    }

    /// Synchronizes a specific connecting (or late-joining) `player_id` into `bucket`, advancing
    /// their per-player monotonic `transition_epoch` and returning a wire-ready
    /// [`InstanceEnvSyncFrame`].
    pub fn sync_player_join(&mut self, player_id: PlayerId, bucket: u32) -> InstanceEnvSyncFrame {
        let (env, generation) = self.sync_for_join(bucket);
        let transition_epoch = self.advance_player_epoch(player_id);
        InstanceEnvSyncFrame {
            routing_bucket: bucket,
            generation,
            transition_epoch,
            env,
        }
    }

    /// Handles a player moving from `from_bucket` to `to_bucket`.
    ///
    /// - When `from_bucket != to_bucket`, `from_bucket != 0`, and `from_remaining_occupants == 0`,
    ///   automatically destroys `from_bucket` (if `auto_cleanup` is enabled) so any future reuse
    ///   starts with a clean slate and a strictly newer generation.
    /// - Activates/marks `to_bucket` occupied and computes its exact effective [`WorldEnvState`].
    pub fn on_player_bucket_transition(
        &mut self,
        from_bucket: u32,
        to_bucket: u32,
        from_remaining_occupants: usize,
    ) -> BucketTransitionEnvPlan {
        let old_env = self.resolve_env(from_bucket);
        let mut from_bucket_cleaned = false;
        if from_bucket != to_bucket
            && from_bucket != DEFAULT_ROUTING_BUCKET
            && from_remaining_occupants == 0
        {
            let should_clean = self
                .overrides
                .get(&from_bucket)
                .is_none_or(|e| e.auto_cleanup);
            if should_clean {
                from_bucket_cleaned = self.destroy_instance(from_bucket);
            }
        }
        let (new_env, to_generation) = self.sync_for_join(to_bucket);
        let env_changed = old_env != new_env;
        BucketTransitionEnvPlan {
            from_bucket,
            to_bucket,
            to_generation,
            transition_epoch: 0,
            new_env,
            env_changed,
            from_bucket_cleaned,
        }
    }

    /// Player-attributed bucket transition that also advances `player_id`'s monotonic
    /// `transition_epoch` whenever `from_bucket != to_bucket` (or initializes it if untracked)
    /// so capable peers always advance their [`americasm_proto::instance_state::ClientInstanceEnvFence`]
    /// even when the destination bucket happens to share the same `WorldEnvState`.
    pub fn on_player_moved_bucket(
        &mut self,
        player_id: PlayerId,
        from_bucket: u32,
        to_bucket: u32,
        from_remaining_occupants: usize,
    ) -> BucketTransitionEnvPlan {
        let mut plan =
            self.on_player_bucket_transition(from_bucket, to_bucket, from_remaining_occupants);
        plan.transition_epoch =
            if from_bucket != to_bucket || self.player_transition_epoch(player_id) == 0 {
                self.advance_player_epoch(player_id)
            } else {
                self.player_transition_epoch(player_id)
            };
        plan
    }

    /// Handles a player disconnecting from `bucket`. If `bucket` is now empty
    /// (`remaining_occupants == 0`) and non-default with `auto_cleanup`, destroys the instance.
    pub fn on_player_disconnect(&mut self, bucket: u32, remaining_occupants: usize) -> bool {
        if bucket != DEFAULT_ROUTING_BUCKET && remaining_occupants == 0 {
            let should_clean = self.overrides.get(&bucket).is_none_or(|e| e.auto_cleanup);
            if should_clean {
                return self.destroy_instance(bucket);
            }
        }
        false
    }

    /// Handles `player_id` disconnecting from `bucket`: clears their transition epoch record
    /// and auto-cleans `bucket` if it is now empty and non-default.
    pub fn on_player_disconnected(
        &mut self,
        player_id: PlayerId,
        bucket: u32,
        remaining_occupants: usize,
    ) -> bool {
        self.player_transition_epochs.remove(&player_id);
        self.lmp3_hello_synced.remove(&player_id);
        self.on_player_disconnect(bucket, remaining_occupants)
    }

    /// Periodic housekeeping pass pruning empty non-default instances.
    ///
    /// - Any empty bucket that was previously occupied (`was_occupied == true`) with
    ///   `auto_cleanup == true` is pruned immediately.
    /// - Any script-preconfigured bucket never yet occupied (`was_occupied == false`) is pruned
    ///   once its `idle_unoccupied_secs >= pre_join_grace_secs`.
    /// - Returns the number of destroyed buckets.
    pub fn prune_empty_buckets(
        &mut self,
        live_buckets: &BTreeSet<u32>,
        elapsed_secs: f32,
    ) -> usize {
        let dt = if elapsed_secs.is_finite() && elapsed_secs > 0.0 {
            elapsed_secs
        } else {
            0.0
        };
        let mut to_destroy = Vec::new();
        for (&bucket, entry) in &mut self.overrides {
            if bucket == DEFAULT_ROUTING_BUCKET {
                continue;
            }
            if live_buckets.contains(&bucket) {
                entry.was_occupied = true;
                entry.idle_unoccupied_secs = 0.0;
                continue;
            }
            if !entry.auto_cleanup {
                continue;
            }
            if entry.was_occupied {
                to_destroy.push(bucket);
            } else {
                entry.idle_unoccupied_secs += dt;
                if entry.idle_unoccupied_secs >= self.pre_join_grace_secs {
                    to_destroy.push(bucket);
                }
            }
        }
        // Also prune generation-only entries for empty non-default buckets without overrides.
        for &bucket in self.bucket_generations.keys() {
            if bucket != DEFAULT_ROUTING_BUCKET
                && !live_buckets.contains(&bucket)
                && !self.overrides.contains_key(&bucket)
            {
                to_destroy.push(bucket);
            }
        }
        let mut pruned = 0usize;
        for bucket in to_destroy {
            if self.destroy_instance(bucket) {
                pruned += 1;
            }
        }
        pruned
    }

    /// Advances global and per-instance clocks and smooth weather transitions by `dt_secs`.
    ///
    /// Performs **zero heap allocations** once `dirty_buckets_scratch` has capacity for active
    /// overrides.
    pub fn tick(&mut self, dt_secs: f32) -> TickEnvChanges<'_> {
        self.dirty_buckets_scratch.clear();
        self.last_global_changed = false;
        if !dt_secs.is_finite() || dt_secs <= 0.0 {
            return TickEnvChanges {
                global_changed: false,
                global_clock_changed: false,
                global_weather_changed: false,
                dirty_override_buckets: &self.dirty_buckets_scratch,
            };
        }

        // 1. Advance global clock unless frozen.
        let global_clock_changed = if !self.global_env.freeze_clock {
            advance_clock_fields(
                &mut self.global_env.hour,
                &mut self.global_env.minute,
                &mut self.global_env.second,
                &mut self.global_clock_accum_secs,
                dt_secs,
            )
        } else {
            false
        };

        // 2. Advance global smooth weather transition, if active.
        let global_weather_changed = advance_weather_transition(
            &mut self.global_env.weather_hash,
            &mut self.global_env.next_weather_hash,
            &mut self.global_env.transition_pct,
            &mut self.global_weather_transition,
            dt_secs,
        );

        let global_changed = global_clock_changed || global_weather_changed;
        self.last_global_changed = global_changed;

        // 3. Advance every per-instance override cleanly in place (BTreeMap yields sorted bucket IDs).
        let global_frozen = self.global_env.freeze_clock;
        for (&bucket, entry) in &mut self.overrides {
            let mut bucket_dirty = false;

            // Independent clock progression (or global clock inheritance).
            if let Some(time) = &mut entry.time {
                let effective_frozen = entry.freeze_clock.unwrap_or(global_frozen);
                if !effective_frozen && entry.time_scale > 0.0 {
                    let scaled_dt = dt_secs * entry.time_scale;
                    if advance_clock_fields(
                        &mut time.hour,
                        &mut time.minute,
                        &mut time.second,
                        &mut time.clock_accum_secs,
                        scaled_dt,
                    ) {
                        bucket_dirty = true;
                    }
                }
            } else if global_clock_changed {
                // Inherits global clock.
                bucket_dirty = true;
            }

            // Independent smooth weather transition (or global weather inheritance).
            if let Some(weather) = &mut entry.weather {
                if advance_weather_transition(
                    &mut weather.weather_hash,
                    &mut weather.next_weather_hash,
                    &mut weather.transition_pct,
                    &mut weather.transition,
                    dt_secs,
                ) {
                    bucket_dirty = true;
                }
            } else if global_weather_changed {
                // Inherits global weather.
                bucket_dirty = true;
            }

            if bucket_dirty {
                self.dirty_buckets_scratch.push(bucket);
            }
        }

        TickEnvChanges {
            global_changed,
            global_clock_changed,
            global_weather_changed,
            dirty_override_buckets: &self.dirty_buckets_scratch,
        }
    }

    /// Advances global + per-instance environments by `dt_secs` and populates `out` with the exact
    /// per-player broadcasts required this tick, using zero steady-state heap allocations.
    pub fn tick_and_plan_broadcasts(
        &mut self,
        dt_secs: f32,
        players: &[(PlayerId, u32)],
        out: &mut Vec<EnvBroadcastTarget>,
    ) -> bool {
        let any_changed = self.tick(dt_secs).any_changed();
        if any_changed {
            self.plan_last_tick_broadcasts(players, out);
        } else {
            out.clear();
        }
        any_changed
    }

    /// Populates `out` with the exact `(player_id, bucket, generation, effective_env)` updates
    /// required after the most recent [`Self::tick`] call, using zero heap allocations when `out`
    /// has capacity.
    ///
    /// Players in buckets without overrides receive updates only when the global env changed;
    /// players in overridden buckets receive updates only when their bucket was marked dirty.
    pub fn plan_last_tick_broadcasts(
        &self,
        players: &[(PlayerId, u32)],
        out: &mut Vec<EnvBroadcastTarget>,
    ) {
        out.clear();
        if (!self.last_global_changed && self.dirty_buckets_scratch.is_empty())
            || players.is_empty()
        {
            return;
        }
        for &(player_id, bucket) in players {
            let needs_send = if self.overrides.contains_key(&bucket) {
                // `dirty_buckets_scratch` is filled by iterating `BTreeMap`, so it is sorted.
                self.dirty_buckets_scratch.binary_search(&bucket).is_ok()
            } else {
                self.last_global_changed
            };
            if needs_send {
                out.push(EnvBroadcastTarget {
                    player_id,
                    routing_bucket: bucket,
                    generation: self.bucket_generation(bucket),
                    transition_epoch: self.player_transition_epoch(player_id),
                    env: self.resolve_env(bucket),
                });
            }
        }
    }

    /// Populates `out` with every player currently in `bucket` who needs the updated environment
    /// after an immediate script/admin mutation to `bucket`.
    pub fn plan_bucket_broadcasts(
        &self,
        bucket: u32,
        players: &[(PlayerId, u32)],
        out: &mut Vec<EnvBroadcastTarget>,
    ) {
        out.clear();
        let env = self.resolve_env(bucket);
        let generation = self.bucket_generation(bucket);
        for &(player_id, p_bucket) in players {
            if p_bucket == bucket {
                out.push(EnvBroadcastTarget {
                    player_id,
                    routing_bucket: bucket,
                    generation,
                    transition_epoch: self.player_transition_epoch(player_id),
                    env: env.clone(),
                });
            }
        }
    }

    /// Applies a validated script [`InstanceEnvOp`], returning `Ok(Some((bucket, effective_env)))`
    /// when players in `bucket` should immediately receive an updated [`WorldEnvState`].
    pub fn apply_script_op(
        &mut self,
        op: &InstanceEnvOp,
    ) -> Result<Option<(u32, WorldEnvState)>, InstanceEnvError> {
        match *op {
            InstanceEnvOp::SetWeather {
                bucket,
                weather_hash,
                transition_secs,
            } => {
                let env = self.set_instance_weather(bucket, weather_hash, transition_secs)?;
                Ok(Some((bucket, env)))
            }
            InstanceEnvOp::ClearWeather { bucket } => {
                let env = self.clear_instance_weather(bucket);
                Ok(Some((bucket, env)))
            }
            InstanceEnvOp::SetTime {
                bucket,
                hour,
                minute,
                second,
            } => {
                let env = self.set_instance_time(bucket, hour, minute, second)?;
                Ok(Some((bucket, env)))
            }
            InstanceEnvOp::ClearTime { bucket } => {
                let env = self.clear_instance_time(bucket);
                Ok(Some((bucket, env)))
            }
            InstanceEnvOp::SetFreezeClock { bucket, frozen } => {
                let env = self.set_instance_freeze_clock(bucket, frozen)?;
                Ok(Some((bucket, env)))
            }
            InstanceEnvOp::ClearFreezeClock { bucket } => {
                let env = self.clear_instance_freeze_clock(bucket);
                Ok(Some((bucket, env)))
            }
            InstanceEnvOp::SetTimeScale { bucket, scale } => {
                let env = self.set_instance_time_scale(bucket, scale)?;
                Ok(Some((bucket, env)))
            }
            InstanceEnvOp::SetPopulation {
                bucket,
                server_controls_population,
                population_density,
            } => {
                let env = self.set_instance_population(
                    bucket,
                    server_controls_population,
                    population_density,
                )?;
                Ok(Some((bucket, env)))
            }
            InstanceEnvOp::SetAutoCleanup {
                bucket,
                auto_cleanup,
            } => {
                self.set_instance_auto_cleanup(bucket, auto_cleanup)?;
                Ok(None)
            }
            InstanceEnvOp::ResetEnvironment { bucket } => {
                let env = self.reset_instance_env(bucket);
                Ok(Some((bucket, env)))
            }
            InstanceEnvOp::DestroyInstance { bucket } => {
                let destroyed = self.destroy_instance(bucket);
                if destroyed {
                    Ok(Some((bucket, self.resolve_env(bucket))))
                } else {
                    Ok(None)
                }
            }
        }
    }

    /// Populates `out` with every player whose effective environment is affected by a global
    /// mutation (all players in non-overridden buckets, plus players in partially-overridden
    /// buckets that inherit the changed global field).
    pub fn plan_global_broadcasts(
        &self,
        weather_changed: bool,
        time_changed: bool,
        other_changed: bool,
        players: &[(PlayerId, u32)],
        out: &mut Vec<EnvBroadcastTarget>,
    ) {
        out.clear();
        for &(player_id, bucket) in players {
            let affected = match self.overrides.get(&bucket) {
                None => true,
                Some(entry) => {
                    (weather_changed && entry.weather.is_none())
                        || (time_changed && entry.time.is_none())
                        || other_changed
                }
            };
            if affected {
                out.push(EnvBroadcastTarget {
                    player_id,
                    routing_bucket: bucket,
                    generation: self.bucket_generation(bucket),
                    transition_epoch: self.player_transition_epoch(player_id),
                    env: self.resolve_env(bucket),
                });
            }
        }
    }
}

#[inline]
fn sanitize_transition_secs(secs: f32) -> f32 {
    if secs.is_finite() && secs > 0.0 {
        secs.min(MAX_WEATHER_TRANSITION_SECS)
    } else {
        0.0
    }
}

#[inline]
fn current_visual_weather(weather_hash: u32, next_weather_hash: u32, transition_pct: f32) -> u32 {
    if transition_pct >= 0.5 && next_weather_hash != 0 {
        next_weather_hash
    } else {
        weather_hash
    }
}

#[inline]
fn advance_clock_fields(
    hour: &mut u8,
    minute: &mut u8,
    second: &mut u8,
    accum_secs: &mut f32,
    dt_secs: f32,
) -> bool {
    if !dt_secs.is_finite() || dt_secs <= 0.0 {
        return false;
    }
    let step_secs = f64::from(dt_secs).min(MAX_CLOCK_STEP_SECS);
    let base_secs = if accum_secs.is_finite() && *accum_secs >= 0.0 {
        f64::from(*accum_secs)
    } else {
        0.0
    };
    let total_secs = base_secs + step_secs;
    let step = f64::from(BASE_SECONDS_PER_GAME_MINUTE);
    if total_secs < step {
        *accum_secs = total_secs as f32;
        return false;
    }
    let mins_elapsed = (total_secs / step).floor() as u64;
    let rem_secs = (total_secs - (mins_elapsed as f64) * step).clamp(0.0, step);
    *accum_secs = rem_secs as f32;
    if mins_elapsed == 0 {
        return false;
    }
    let cur_total_mins = u64::from(*hour % 24) * 60 + u64::from(*minute % 60);
    let new_total_mins = (cur_total_mins + (mins_elapsed % 1440)) % 1440;
    *hour = (new_total_mins / 60) as u8;
    *minute = (new_total_mins % 60) as u8;
    *second = 0;
    true
}

#[inline]
fn advance_weather_transition(
    weather_hash: &mut u32,
    next_weather_hash: &mut u32,
    transition_pct: &mut f32,
    transition: &mut Option<WeatherTransition>,
    dt_secs: f32,
) -> bool {
    let Some(tr) = transition.as_mut() else {
        return false;
    };
    tr.elapsed_secs += dt_secs;
    let pct = (tr.elapsed_secs / tr.duration_secs).clamp(0.0, 1.0);
    if pct >= 1.0 {
        *weather_hash = *next_weather_hash;
        *transition_pct = 0.0;
        *transition = None;
        true
    } else {
        *transition_pct = pct;
        if pct - tr.last_synced_pct >= WEATHER_TRANSITION_SYNC_STEP {
            tr.last_synced_pct = pct;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use americasm_proto::instance_state::weather_name_hash;

    #[test]
    fn partial_override_inherits_remaining_global_fields() {
        let mut mgr = InstanceEnvManager::new();
        mgr.set_global_time(10, 0, 0);
        mgr.set_global_weather(weather_name_hash("CLEAR"), 0.0);

        // Bucket 5 overrides weather only; bucket 6 overrides time+freeze only.
        mgr.set_instance_weather(5, weather_name_hash("THUNDER"), 0.0)
            .unwrap();
        mgr.set_instance_time(6, 2, 30, 0).unwrap();
        mgr.set_instance_freeze_clock(6, true).unwrap();

        let env5 = mgr.resolve_env(5);
        assert_eq!(env5.hour, 10);
        assert_eq!(env5.weather_hash, weather_name_hash("THUNDER"));

        let env6 = mgr.resolve_env(6);
        assert_eq!(env6.hour, 2);
        assert_eq!(env6.minute, 30);
        assert!(env6.freeze_clock);
        assert_eq!(env6.weather_hash, weather_name_hash("CLEAR"));

        // Global clock ticks +2s -> 10:01: bucket 5 inherits 10:01, bucket 6 stays frozen at 02:30.
        let changes = mgr.tick(2.0);
        assert!(changes.global_clock_changed);
        assert_eq!(changes.dirty_override_buckets, &[5]);
        assert_eq!(mgr.resolve_env(5).minute, 1);
        assert_eq!(mgr.resolve_env(6).minute, 30);

        // Global weather changes to RAIN -> bucket 6 inherits RAIN, bucket 5 keeps THUNDER.
        mgr.set_global_weather(weather_name_hash("RAIN"), 0.0);
        assert_eq!(mgr.resolve_env(6).weather_hash, weather_name_hash("RAIN"));
        assert_eq!(
            mgr.resolve_env(5).weather_hash,
            weather_name_hash("THUNDER")
        );
    }

    #[test]
    fn smooth_weather_transition_interpolates_and_completes() {
        let mut mgr = InstanceEnvManager::new();
        let clear = weather_name_hash("CLEAR");
        let thunder = weather_name_hash("THUNDER");
        mgr.set_global_weather(clear, 0.0);

        let started = mgr.set_instance_weather(12, thunder, 10.0).unwrap();
        assert_eq!(started.weather_hash, clear);
        assert_eq!(started.next_weather_hash, thunder);
        assert_eq!(started.transition_pct, 0.0);

        // Halfway through (5.0 s): transition_pct == 0.5 for late joiners.
        let ch = mgr.tick(5.0);
        assert!(ch.dirty_override_buckets.contains(&12));
        let (late_env, _gen) = mgr.sync_for_join(12);
        assert_eq!(late_env.weather_hash, clear);
        assert_eq!(late_env.next_weather_hash, thunder);
        assert!((late_env.transition_pct - 0.5).abs() < 1e-4);

        // Finish transition (+5.0 s): snaps cleanly to THUNDER with transition_pct = 0.0.
        let ch2 = mgr.tick(5.0);
        assert!(ch2.dirty_override_buckets.contains(&12));
        let done = mgr.resolve_env(12);
        assert_eq!(done.weather_hash, thunder);
        assert_eq!(done.next_weather_hash, thunder);
        assert_eq!(done.transition_pct, 0.0);
        assert!(!mgr.inspect_instance(12).has_active_transition);
    }
}
