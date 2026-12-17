//! Server-authoritative instance-scoped shared variables (F10).
//!
//! Extends routing buckets with isolated shared key-value state:
//! - Server-authoritative writes by default (client writes rejected unless explicitly allowlisted).
//! - Strict bucket-scoped replication (capability-gated via `CAP_INSTANCE_STATE` for legacy peer
//!   wire compatibility).
//! - Monotonic revisions + monotonic instance lifecycle generations + per-player transition epochs
//!   to reject stale in-flight updates during bucket transfers and reused bucket lifetimes.
//! - Configurable payload size limits, per-bucket & per-player token-bucket update rate limits,
//!   and bounded storage caps.
//! - Late-join chunked snapshots, change handler dispatch, and automatic cleanup on destroy/empty.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use americasm_proto::instance_state::{
    INSTANCE_VAR_DELTA_HEADER_LEN, INSTANCE_VAR_SNAPSHOT_HEADER_LEN, InstanceVarClearFrame,
    InstanceVarDeltaBatch, InstanceVarEntry, InstanceVarSnapshotChunk, InstanceVarWriteRequest,
    MAX_INSTANCE_VAR_VALUE_BYTES, MAX_INSTANCE_VAR_WIRE_PAYLOAD, MAX_INSTANCE_VARS_PER_FRAME,
    bag_value_payload_bytes, peer_supports_instance_state,
};
use americasm_proto::{BagValue, Lmp3Capabilities, MAX_BAG_KEY_LEN, MAX_BAG_STR_LEN, PlayerId};
use americasm_scripting::instance_world_api::InstanceVarOp;

use crate::interest::DEFAULT_ROUTING_BUCKET;

/// Hard upper bound on concurrent routing buckets storing instance variables.
pub const MAX_INSTANCE_STATE_BUCKETS: usize = 1024;

/// Hard upper bound on keys stored within a single routing bucket.
pub const MAX_KEYS_PER_INSTANCE: usize = 256;

/// Hard upper bound on total instance variable entries across all buckets combined.
pub const MAX_TOTAL_INSTANCE_VARS: usize = 8192;

/// Maximum tracked generation entries (strictly larger than [`MAX_INSTANCE_STATE_BUCKETS`]).
pub const MAX_TRACKED_STATE_GENERATIONS: usize = 4096;

/// Maximum tracked connected player states (`> MAX_ALLOWED_PLAYERS`).
pub const MAX_TRACKED_STATE_PLAYERS: usize = 2048;

/// Maximum registered server-side instance variable change handlers.
pub const MAX_SERVER_INSTANCE_VAR_HANDLERS: usize = 256;

/// Maximum buffered change events per tick.
pub const MAX_PENDING_CHANGE_EVENTS: usize = 1024;

/// Default grace period (seconds) for script-populated buckets before first player entry.
pub const DEFAULT_STATE_PRE_JOIN_GRACE_SECS: f32 = 60.0;

/// Configurable bounds, rate limits, and write-authorization policy for [`InstanceStateManager`].
#[derive(Clone, Debug, PartialEq)]
pub struct InstanceStateConfig {
    pub max_buckets: usize,
    pub max_keys_per_bucket: usize,
    pub max_total_entries: usize,
    pub max_key_len: usize,
    pub max_value_bytes: usize,
    /// Sustained server/bucket write rate per routing bucket (writes/sec).
    pub bucket_writes_per_sec: f64,
    /// Burst capacity for per-bucket writes.
    pub bucket_write_burst: f64,
    /// Sustained client write rate per player (writes/sec) for allowlisted keys.
    pub client_writes_per_sec: f64,
    /// Burst capacity for per-player client writes.
    pub client_write_burst: f64,
    /// Server-authoritative by default (`false`): clients cannot mutate instance variables unless
    /// a key is explicitly present in `client_writable_keys` (or this flag is opted in).
    pub allow_client_writes_by_default: bool,
    /// Optional explicit allowlist of keys that clients in the same bucket may update.
    pub client_writable_keys: BTreeSet<String>,
    /// Grace period (seconds) before never-occupied script-populated buckets are auto-pruned.
    pub pre_join_grace_secs: f32,
}

impl Default for InstanceStateConfig {
    fn default() -> Self {
        Self {
            max_buckets: MAX_INSTANCE_STATE_BUCKETS,
            max_keys_per_bucket: 128,
            max_total_entries: 4096,
            max_key_len: MAX_BAG_KEY_LEN,
            max_value_bytes: 256,
            bucket_writes_per_sec: 60.0,
            bucket_write_burst: 120.0,
            client_writes_per_sec: 10.0,
            client_write_burst: 20.0,
            allow_client_writes_by_default: false,
            client_writable_keys: BTreeSet::new(),
            pre_join_grace_secs: DEFAULT_STATE_PRE_JOIN_GRACE_SECS,
        }
    }
}

impl InstanceStateConfig {
    /// Clamps every configured limit to safe protocol/memory hard ceilings.
    pub fn sanitized(mut self) -> Self {
        self.max_buckets = self.max_buckets.clamp(1, MAX_INSTANCE_STATE_BUCKETS);
        self.max_keys_per_bucket = self.max_keys_per_bucket.clamp(1, MAX_KEYS_PER_INSTANCE);
        self.max_total_entries = self.max_total_entries.clamp(1, MAX_TOTAL_INSTANCE_VARS);
        self.max_key_len = self.max_key_len.clamp(1, MAX_BAG_KEY_LEN);
        self.max_value_bytes = self.max_value_bytes.clamp(1, MAX_INSTANCE_VAR_VALUE_BYTES);
        if !self.bucket_writes_per_sec.is_finite() || self.bucket_writes_per_sec < 0.0 {
            self.bucket_writes_per_sec = 0.0;
        }
        if !self.bucket_write_burst.is_finite() || self.bucket_write_burst < 0.0 {
            self.bucket_write_burst = 0.0;
        }
        if !self.client_writes_per_sec.is_finite() || self.client_writes_per_sec < 0.0 {
            self.client_writes_per_sec = 0.0;
        }
        if !self.client_write_burst.is_finite() || self.client_write_burst < 0.0 {
            self.client_write_burst = 0.0;
        }
        if !self.pre_join_grace_secs.is_finite() || self.pre_join_grace_secs < 0.0 {
            self.pre_join_grace_secs = DEFAULT_STATE_PRE_JOIN_GRACE_SECS;
        }
        self
    }
}

/// Errors returned by validated instance variable writes and handler registrations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InstanceStateError {
    InvalidKey {
        limit: usize,
    },
    NonFiniteFloat,
    ValueTooLarge {
        got_bytes: usize,
        limit_bytes: usize,
    },
    BucketCapacityFull {
        limit: usize,
    },
    BucketKeyLimitExceeded {
        bucket: u32,
        limit: usize,
    },
    TotalEntryLimitExceeded {
        limit: usize,
    },
    RateLimited {
        scope: &'static str,
    },
    UnauthorizedClientWrite {
        key: String,
    },
    StaleFence {
        expected_bucket: u32,
        expected_generation: u64,
        expected_epoch: u64,
        got_bucket: u32,
        got_generation: u64,
        got_epoch: u64,
    },
    UnknownPlayer {
        player_id: PlayerId,
    },
    HandlerLimitExceeded {
        limit: usize,
    },
}

impl fmt::Display for InstanceStateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKey { limit } => {
                write!(f, "instance variable key is empty or exceeds {limit} bytes")
            }
            Self::NonFiniteFloat => f.write_str("instance variable value is a non-finite float"),
            Self::ValueTooLarge {
                got_bytes,
                limit_bytes,
            } => write!(
                f,
                "instance variable value ({got_bytes} B) exceeds configured limit ({limit_bytes} B)"
            ),
            Self::BucketCapacityFull { limit } => {
                write!(
                    f,
                    "instance variable bucket capacity reached ({limit} buckets)"
                )
            }
            Self::BucketKeyLimitExceeded { bucket, limit } => write!(
                f,
                "bucket {bucket} reached per-instance key limit ({limit} keys)"
            ),
            Self::TotalEntryLimitExceeded { limit } => {
                write!(
                    f,
                    "global instance variable entry cap reached ({limit} entries)"
                )
            }
            Self::RateLimited { scope } => {
                write!(
                    f,
                    "instance variable update rate limit exceeded for {scope}"
                )
            }
            Self::UnauthorizedClientWrite { key } => write!(
                f,
                "client write denied for server-authoritative instance variable '{key}'"
            ),
            Self::StaleFence {
                expected_bucket,
                expected_generation,
                expected_epoch,
                got_bucket,
                got_generation,
                got_epoch,
            } => write!(
                f,
                "stale or cross-bucket client write rejected (expected bucket={expected_bucket}, gen={expected_generation}, epoch={expected_epoch}; got bucket={got_bucket}, gen={got_generation}, epoch={got_epoch})"
            ),
            Self::UnknownPlayer { player_id } => {
                write!(
                    f,
                    "player {player_id:?} is not tracked in an active routing bucket"
                )
            }
            Self::HandlerLimitExceeded { limit } => {
                write!(
                    f,
                    "maximum server instance variable change handlers ({limit}) exceeded"
                )
            }
        }
    }
}

impl std::error::Error for InstanceStateError {}

/// Deterministic millisecond token bucket for rate-limiting instance variable writes.
#[derive(Clone, Debug)]
struct TokenRateLimiter {
    tokens: f64,
    last_ms: u64,
    initialized: bool,
}

impl Default for TokenRateLimiter {
    fn default() -> Self {
        Self {
            tokens: 0.0,
            last_ms: 0,
            initialized: false,
        }
    }
}

impl TokenRateLimiter {
    fn try_consume(&mut self, now_ms: u64, refill_per_sec: f64, capacity: f64) -> bool {
        if capacity < 1.0 {
            return false;
        }
        if !self.initialized {
            self.tokens = capacity;
            self.last_ms = now_ms;
            self.initialized = true;
        } else if now_ms > self.last_ms {
            let dt_ms = now_ms - self.last_ms;
            self.last_ms = now_ms;
            if refill_per_sec > 0.0 {
                let refill = (dt_ms as f64 / 1000.0) * refill_per_sec;
                self.tokens = (self.tokens + refill).min(capacity);
            }
        }
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct StoredInstanceVar {
    value: BagValue,
    revision: u64,
}

#[derive(Clone, Debug)]
struct BucketVarState {
    entries: BTreeMap<String, StoredInstanceVar>,
    rate_limiter: TokenRateLimiter,
    auto_cleanup: bool,
    was_occupied: bool,
    idle_unoccupied_secs: f32,
}

impl Default for BucketVarState {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            rate_limiter: TokenRateLimiter::default(),
            auto_cleanup: true,
            was_occupied: false,
            idle_unoccupied_secs: 0.0,
        }
    }
}

/// Single-shot per-session `EVENT_LMP3_HELLO` guard (`M2-LMP3-01`).
///
/// Prevents a connected peer from replaying `EVENT_LMP3_HELLO` to reset F10 write rate limiters
/// or force repeated multi-chunk F09/F10/F11 snapshot floods. Call [`Self::on_player_disconnected`]
/// when a session closes so a later occupant of the same numeric `PlayerId` slot negotiates cleanly.
#[derive(Clone, Debug, Default)]
pub struct Lmp3HelloGuard {
    completed: BTreeSet<PlayerId>,
}

impl Lmp3HelloGuard {
    /// Creates an empty single-shot guard.
    pub fn new() -> Self {
        Self::default()
    }

    /// Accepts `player_id` strictly once per connected session.
    /// Returns `true` on the first valid `EVENT_LMP3_HELLO` and `false` on any replay or invalid ID.
    #[inline]
    pub fn try_accept_once(&mut self, player_id: PlayerId) -> bool {
        if !player_id.is_valid() {
            return false;
        }
        self.completed.insert(player_id)
    }

    /// Returns `true` if `player_id` has already completed `EVENT_LMP3_HELLO`.
    #[inline]
    pub fn has_completed(&self, player_id: PlayerId) -> bool {
        self.completed.contains(&player_id)
    }

    /// Clears `player_id` on disconnect so future sessions reusing this slot can negotiate LMP3.
    #[inline]
    pub fn on_player_disconnected(&mut self, player_id: PlayerId) {
        self.completed.remove(&player_id);
    }

    /// Clears all tracked sessions.
    #[inline]
    pub fn clear(&mut self) {
        self.completed.clear();
    }
}

#[derive(Clone, Debug)]
struct TrackedPlayerState {
    routing_bucket: u32,
    transition_epoch: u64,
    client_limiter: TokenRateLimiter,
    lmp3_hello_completed: bool,
}

/// Registered server-side instance variable change handler metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServerInstanceVarHandler {
    pub id: u64,
    pub resource: Arc<str>,
    pub key_filter: Option<String>,
    pub bucket_filter: Option<u32>,
}

/// Origin of a server-side instance variable mutation.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum InstanceVarSource {
    Server,
    Client(PlayerId),
    Cleanup,
}

/// Change notification emitted for registered instance variable change handlers.
#[derive(Clone, Debug, PartialEq)]
pub struct InstanceVarChangeEvent {
    pub routing_bucket: u32,
    pub generation: u64,
    pub key: String,
    pub old_value: Option<BagValue>,
    pub new_value: BagValue,
    pub revision: u64,
    pub source: InstanceVarSource,
    /// IDs of registered handlers whose `(key_filter, bucket_filter)` matched this mutation.
    pub matched_handler_ids: Vec<u64>,
}

/// Outbound network payload produced by [`InstanceStateManager::flush_pending_deltas`].
#[derive(Clone, Debug, PartialEq)]
pub enum InstanceVarOutbound {
    Delta(InstanceVarDeltaBatch),
    Clear(InstanceVarClearFrame),
}

/// Targeted bucket-scoped delivery produced for one capable player.
#[derive(Clone, Debug, PartialEq)]
pub struct InstanceVarDelivery {
    pub player_id: PlayerId,
    pub payload: InstanceVarOutbound,
}

/// Authoritative server manager for F10 instance-scoped shared variables.
#[derive(Clone, Debug)]
pub struct InstanceStateManager {
    config: InstanceStateConfig,
    buckets: BTreeMap<u32, BucketVarState>,
    bucket_generations: BTreeMap<u32, u64>,
    next_generation: u64,
    next_revision: u64,
    total_entries: usize,
    players: BTreeMap<PlayerId, TrackedPlayerState>,
    /// Coalesced pending deltas keyed by `(bucket, key)` so rapid same-tick writes emit once.
    pending_deltas: BTreeMap<(u32, String), InstanceVarEntry>,
    /// Pending explicit bucket clears (`bucket -> clear_revision`).
    pending_clears: BTreeMap<u32, u64>,
    handlers: Vec<ServerInstanceVarHandler>,
    next_handler_id: u64,
    pending_change_events: Vec<InstanceVarChangeEvent>,
}

impl Default for InstanceStateManager {
    fn default() -> Self {
        Self::new(InstanceStateConfig::default())
    }
}

impl InstanceStateManager {
    /// Creates a new manager with sanitized configuration limits.
    pub fn new(config: InstanceStateConfig) -> Self {
        let mut bucket_generations = BTreeMap::new();
        bucket_generations.insert(DEFAULT_ROUTING_BUCKET, 1);
        Self {
            config: config.sanitized(),
            buckets: BTreeMap::new(),
            bucket_generations,
            next_generation: 2,
            next_revision: 1,
            total_entries: 0,
            players: BTreeMap::new(),
            pending_deltas: BTreeMap::new(),
            pending_clears: BTreeMap::new(),
            handlers: Vec::new(),
            next_handler_id: 1,
            pending_change_events: Vec::new(),
        }
    }

    #[inline]
    pub const fn config(&self) -> &InstanceStateConfig {
        &self.config
    }

    /// Updates configuration (sanitized to hard safety ceilings).
    pub fn set_config(&mut self, config: InstanceStateConfig) {
        self.config = config.sanitized();
    }

    /// Explicitly opts a key into client-writable mode (still subject to generation/epoch
    /// fencing, payload size limit, and per-player rate limit).
    pub fn allow_client_writable_key(&mut self, key: impl Into<String>) {
        self.config.client_writable_keys.insert(key.into());
    }

    /// Revokes client write permission for `key`.
    pub fn disallow_client_writable_key(&mut self, key: &str) {
        self.config.client_writable_keys.remove(key);
    }

    #[inline]
    pub fn total_entries(&self) -> usize {
        self.total_entries
    }

    #[inline]
    pub fn bucket_count(&self) -> usize {
        self.buckets.len()
    }

    #[inline]
    pub fn bucket_key_count(&self, bucket: u32) -> usize {
        self.buckets.get(&bucket).map_or(0, |b| b.entries.len())
    }

    #[inline]
    pub fn bucket_generation(&self, bucket: u32) -> u64 {
        self.bucket_generations.get(&bucket).copied().unwrap_or(0)
    }

    #[inline]
    pub fn player_transition_epoch(&self, player_id: PlayerId) -> u64 {
        self.players
            .get(&player_id)
            .map_or(0, |p| p.transition_epoch)
    }

    /// Reads an instance variable from `bucket`. Zero heap allocations.
    #[inline]
    pub fn get(&self, bucket: u32, key: &str) -> Option<&BagValue> {
        self.buckets
            .get(&bucket)?
            .entries
            .get(key)
            .map(|e| &e.value)
    }

    /// Reads `(value, revision)` for `(bucket, key)`. Zero heap allocations.
    #[inline]
    pub fn get_with_revision(&self, bucket: u32, key: &str) -> Option<(&BagValue, u64)> {
        let e = self.buckets.get(&bucket)?.entries.get(key)?;
        Some((&e.value, e.revision))
    }

    /// Iterates live variable keys in `bucket`.
    pub fn bucket_keys(&self, bucket: u32) -> Vec<&str> {
        self.buckets
            .get(&bucket)
            .map(|b| b.entries.keys().map(String::as_str).collect())
            .unwrap_or_default()
    }

    /// Ensures `bucket` has an active monotonic generation and returns it.
    pub fn ensure_bucket_generation(&mut self, bucket: u32) -> u64 {
        if let Some(&generation) = self.bucket_generations.get(&bucket) {
            return generation;
        }
        if self.bucket_generations.len() >= MAX_TRACKED_STATE_GENERATIONS
            && let Some(evict) = self
                .bucket_generations
                .iter()
                .filter(|&(&b, _)| b != DEFAULT_ROUTING_BUCKET && !self.buckets.contains_key(&b))
                .min_by_key(|&(_, &g)| g)
                .map(|(&b, _)| b)
        {
            self.bucket_generations.remove(&evict);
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

    #[inline]
    fn alloc_revision(&mut self) -> u64 {
        let rev = self.next_revision;
        self.next_revision = self.next_revision.wrapping_add(1).max(1);
        rev
    }

    /// Registers a server-side change handler with optional `key_filter` and `bucket_filter`.
    pub fn add_change_handler(
        &mut self,
        resource: Arc<str>,
        key_filter: Option<String>,
        bucket_filter: Option<u32>,
    ) -> Result<u64, InstanceStateError> {
        if self.handlers.len() >= MAX_SERVER_INSTANCE_VAR_HANDLERS {
            return Err(InstanceStateError::HandlerLimitExceeded {
                limit: MAX_SERVER_INSTANCE_VAR_HANDLERS,
            });
        }
        let id = self.next_handler_id;
        self.next_handler_id = self.next_handler_id.wrapping_add(1).max(1);
        self.handlers.push(ServerInstanceVarHandler {
            id,
            resource,
            key_filter: key_filter.filter(|s| !s.is_empty()),
            bucket_filter,
        });
        Ok(id)
    }

    /// Removes a change handler by ID.
    pub fn remove_change_handler(&mut self, id: u64) -> bool {
        if let Some(pos) = self.handlers.iter().position(|h| h.id == id) {
            self.handlers.swap_remove(pos);
            true
        } else {
            false
        }
    }

    /// Removes all change handlers registered by a stopped/reloaded resource.
    pub fn remove_resource_handlers(&mut self, resource: &str) -> usize {
        let before = self.handlers.len();
        self.handlers.retain(|h| h.resource.as_ref() != resource);
        before - self.handlers.len()
    }

    /// Drains pending change events into `out` (zero steady-state allocs when `out` has capacity).
    pub fn drain_change_events(&mut self, out: &mut Vec<InstanceVarChangeEvent>) {
        out.clear();
        out.append(&mut self.pending_change_events);
    }

    fn validate_key_and_value(
        &self,
        key: &str,
        value: &BagValue,
    ) -> Result<(), InstanceStateError> {
        if key.is_empty() || key.len() > self.config.max_key_len {
            return Err(InstanceStateError::InvalidKey {
                limit: self.config.max_key_len,
            });
        }
        let Some(payload_bytes) = bag_value_payload_bytes(value) else {
            return Err(InstanceStateError::NonFiniteFloat);
        };
        if let BagValue::Str(s) = value
            && s.len() > MAX_BAG_STR_LEN
        {
            return Err(InstanceStateError::ValueTooLarge {
                got_bytes: s.len(),
                limit_bytes: MAX_BAG_STR_LEN.min(self.config.max_value_bytes),
            });
        }
        if payload_bytes > self.config.max_value_bytes {
            return Err(InstanceStateError::ValueTooLarge {
                got_bytes: payload_bytes,
                limit_bytes: self.config.max_value_bytes,
            });
        }
        Ok(())
    }

    /// Server-authoritative write (or removal when `value` is `BagValue::Null`).
    ///
    /// - Enforces key/value payload size limits, per-bucket & global entry caps, and per-bucket
    ///   rate limits (removals bypass capacity & rate limits so cleanup never fails).
    /// - Skips no-op identical writes (returning `Ok(None)` without bumping revision or queuing
    ///   network deltas).
    /// - Queues a coalesced bucket-scoped delta and emits matching change handler events.
    pub fn set_server_var(
        &mut self,
        bucket: u32,
        key: impl Into<String>,
        value: BagValue,
        now_ms: u64,
    ) -> Result<Option<InstanceVarEntry>, InstanceStateError> {
        self.apply_mutation(bucket, key.into(), value, now_ms, InstanceVarSource::Server)
    }

    /// Server-authoritative removal of a single key in `bucket`.
    pub fn remove_server_var(
        &mut self,
        bucket: u32,
        key: &str,
        now_ms: u64,
    ) -> Result<Option<InstanceVarEntry>, InstanceStateError> {
        self.apply_mutation(
            bucket,
            key.to_owned(),
            BagValue::Null,
            now_ms,
            InstanceVarSource::Server,
        )
    }

    /// Validates and applies a client-initiated write request.
    ///
    /// Rejected unless:
    /// 1. `player_id` is currently tracked in `req.routing_bucket`,
    /// 2. `req.transition_epoch == player.transition_epoch` and
    ///    `req.generation == current_bucket_generation` (generation/epoch fencing!),
    /// 3. `allow_client_writes_by_default || client_writable_keys.contains(&req.key)`
    ///    (server-authoritative by default!),
    /// 4. Per-player client write rate limit, key/value size limits, and storage caps pass.
    pub fn handle_client_write(
        &mut self,
        player_id: PlayerId,
        req: &InstanceVarWriteRequest,
        now_ms: u64,
    ) -> Result<Option<InstanceVarEntry>, InstanceStateError> {
        let Some(player_snapshot) = self.players.get(&player_id) else {
            return Err(InstanceStateError::UnknownPlayer { player_id });
        };
        let expected_bucket = player_snapshot.routing_bucket;
        let expected_epoch = player_snapshot.transition_epoch;
        let expected_generation = self.bucket_generation(expected_bucket);

        if req.routing_bucket != expected_bucket
            || req.generation != expected_generation
            || req.transition_epoch != expected_epoch
        {
            return Err(InstanceStateError::StaleFence {
                expected_bucket,
                expected_generation,
                expected_epoch,
                got_bucket: req.routing_bucket,
                got_generation: req.generation,
                got_epoch: req.transition_epoch,
            });
        }

        if !self.config.allow_client_writes_by_default
            && !self.config.client_writable_keys.contains(req.key.as_str())
        {
            return Err(InstanceStateError::UnauthorizedClientWrite {
                key: req.key.clone(),
            });
        }

        self.validate_key_and_value(&req.key, &req.value)?;

        // Per-player client write rate limit.
        let allowed = self.players.get_mut(&player_id).is_some_and(|p| {
            p.client_limiter.try_consume(
                now_ms,
                self.config.client_writes_per_sec,
                self.config.client_write_burst,
            )
        });
        if !allowed {
            return Err(InstanceStateError::RateLimited { scope: "client" });
        }

        self.apply_mutation(
            expected_bucket,
            req.key.clone(),
            req.value.clone(),
            now_ms,
            InstanceVarSource::Client(player_id),
        )
    }

    fn apply_mutation(
        &mut self,
        bucket: u32,
        key: String,
        value: BagValue,
        now_ms: u64,
        source: InstanceVarSource,
    ) -> Result<Option<InstanceVarEntry>, InstanceStateError> {
        self.validate_key_and_value(&key, &value)?;

        // Deletion path: never blocked by capacity or rate limit.
        if matches!(value, BagValue::Null) {
            let Some(old_val) = self
                .buckets
                .get_mut(&bucket)
                .and_then(|b| b.entries.remove(key.as_str()))
                .map(|s| s.value)
            else {
                return Ok(None);
            };
            self.total_entries = self.total_entries.saturating_sub(1);
            let generation = self.ensure_bucket_generation(bucket);
            let revision = self.alloc_revision();
            let entry = InstanceVarEntry {
                key: key.clone(),
                value: BagValue::Null,
                revision,
            };
            self.pending_deltas
                .insert((bucket, key.clone()), entry.clone());
            self.emit_change_event(
                bucket,
                generation,
                key,
                Some(old_val),
                BagValue::Null,
                revision,
                source,
            );
            return Ok(Some(entry));
        }

        // Check unchanged no-op before consuming rate-limit tokens or bumping revisions.
        if let Some(existing) = self
            .buckets
            .get(&bucket)
            .and_then(|b| b.entries.get(key.as_str()))
            && existing.value == value
        {
            return Ok(None);
        }

        // Capacity checks before creating new bucket or key.
        let bucket_exists = self.buckets.contains_key(&bucket);
        if !bucket_exists && self.buckets.len() >= self.config.max_buckets {
            return Err(InstanceStateError::BucketCapacityFull {
                limit: self.config.max_buckets,
            });
        }
        let key_exists = self
            .buckets
            .get(&bucket)
            .is_some_and(|b| b.entries.contains_key(key.as_str()));
        if !key_exists {
            if self.bucket_key_count(bucket) >= self.config.max_keys_per_bucket {
                return Err(InstanceStateError::BucketKeyLimitExceeded {
                    bucket,
                    limit: self.config.max_keys_per_bucket,
                });
            }
            if self.total_entries >= self.config.max_total_entries {
                return Err(InstanceStateError::TotalEntryLimitExceeded {
                    limit: self.config.max_total_entries,
                });
            }
        }

        // Per-bucket rate limit check.
        let generation = self.ensure_bucket_generation(bucket);
        let b_state = self.buckets.entry(bucket).or_default();
        b_state.idle_unoccupied_secs = 0.0;
        if !b_state.rate_limiter.try_consume(
            now_ms,
            self.config.bucket_writes_per_sec,
            self.config.bucket_write_burst,
        ) {
            return Err(InstanceStateError::RateLimited { scope: "bucket" });
        }

        let revision = self.alloc_revision();
        let old_val = self
            .buckets
            .get_mut(&bucket)
            .and_then(|b| {
                b.entries.insert(
                    key.clone(),
                    StoredInstanceVar {
                        value: value.clone(),
                        revision,
                    },
                )
            })
            .map(|s| s.value);
        if old_val.is_none() {
            self.total_entries += 1;
        }

        let entry = InstanceVarEntry {
            key: key.clone(),
            value: value.clone(),
            revision,
        };
        self.pending_deltas
            .insert((bucket, key.clone()), entry.clone());
        self.emit_change_event(bucket, generation, key, old_val, value, revision, source);
        Ok(Some(entry))
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_change_event(
        &mut self,
        routing_bucket: u32,
        generation: u64,
        key: String,
        old_value: Option<BagValue>,
        new_value: BagValue,
        revision: u64,
        source: InstanceVarSource,
    ) {
        if self.handlers.is_empty() || self.pending_change_events.len() >= MAX_PENDING_CHANGE_EVENTS
        {
            return;
        }
        let mut matched = Vec::new();
        for h in &self.handlers {
            let key_ok = h.key_filter.as_deref().is_none_or(|f| f == key);
            let bucket_ok = h.bucket_filter.is_none_or(|b| b == routing_bucket);
            if key_ok && bucket_ok {
                matched.push(h.id);
            }
        }
        if !matched.is_empty() {
            self.pending_change_events.push(InstanceVarChangeEvent {
                routing_bucket,
                generation,
                key,
                old_value,
                new_value,
                revision,
                source,
                matched_handler_ids: matched,
            });
        }
    }

    /// Clears all variables inside `bucket` without retiring `bucket`'s active generation,
    /// queuing an [`InstanceVarClearFrame`] with a monotonic `clear_revision` for players in
    /// `bucket`.
    pub fn clear_bucket_vars(&mut self, bucket: u32) -> usize {
        let Some(b_state) = self.buckets.get_mut(&bucket) else {
            return 0;
        };
        let removed_map = std::mem::take(&mut b_state.entries);
        let removed = removed_map.len();
        if removed == 0 {
            return 0;
        }
        self.total_entries = self.total_entries.saturating_sub(removed);
        self.pending_deltas.retain(|(b, _), _| *b != bucket);
        let clear_rev = self.alloc_revision();
        self.pending_clears.insert(bucket, clear_rev);
        let generation = self.ensure_bucket_generation(bucket);
        for (key, stored) in removed_map {
            self.emit_change_event(
                bucket,
                generation,
                key,
                Some(stored.value),
                BagValue::Null,
                clear_rev,
                InstanceVarSource::Cleanup,
            );
        }
        removed
    }

    /// Destroys `bucket`'s instance variable store immediately and retires its lifecycle
    /// generation. Any future reuse of `bucket` starts completely empty with a strictly greater
    /// generation ID.
    pub fn destroy_instance(&mut self, bucket: u32) -> bool {
        let removed_bucket = self.buckets.remove(&bucket);
        let removed_vars = removed_bucket.as_ref().map_or(0, |b| b.entries.len());
        self.total_entries = self.total_entries.saturating_sub(removed_vars);
        self.pending_deltas.retain(|(b, _), _| *b != bucket);
        self.pending_clears.remove(&bucket);

        let old_gen = self.bucket_generation(bucket);
        if let Some(b_state) = removed_bucket
            && !b_state.entries.is_empty()
        {
            let clear_rev = self.alloc_revision();
            for (key, stored) in b_state.entries {
                self.emit_change_event(
                    bucket,
                    old_gen,
                    key,
                    Some(stored.value),
                    BagValue::Null,
                    clear_rev,
                    InstanceVarSource::Cleanup,
                );
            }
        }

        let had_occupants = self.players.values().any(|p| p.routing_bucket == bucket);
        let had_gen = if bucket == DEFAULT_ROUTING_BUCKET || had_occupants {
            // Keep bucket 0 live (or any still-occupied bucket) on a strictly newer generation
            // and emit a clear frame so remaining occupants wipe cached variables immediately.
            let next_gen = self.alloc_generation();
            self.bucket_generations.insert(bucket, next_gen);
            if had_occupants {
                let clear_rev = self.alloc_revision();
                self.pending_clears.insert(bucket, clear_rev);
            }
            bucket != DEFAULT_ROUTING_BUCKET
        } else {
            self.bucket_generations.remove(&bucket).is_some()
        };
        removed_vars > 0 || had_gen
    }

    /// Configures whether `bucket` auto-cleans when its last occupant leaves.
    pub fn set_bucket_auto_cleanup(
        &mut self,
        bucket: u32,
        auto_cleanup: bool,
    ) -> Result<(), InstanceStateError> {
        if !self.buckets.contains_key(&bucket) && self.buckets.len() >= self.config.max_buckets {
            return Err(InstanceStateError::BucketCapacityFull {
                limit: self.config.max_buckets,
            });
        }
        self.ensure_bucket_generation(bucket);
        let b_state = self.buckets.entry(bucket).or_default();
        b_state.auto_cleanup = auto_cleanup;
        Ok(())
    }

    /// Applies a validated script [`InstanceVarOp`].
    pub fn apply_script_op(
        &mut self,
        op: &InstanceVarOp,
        now_ms: u64,
    ) -> Result<bool, InstanceStateError> {
        match op {
            InstanceVarOp::Set { bucket, key, value } => Ok(self
                .set_server_var(*bucket, key.clone(), value.clone(), now_ms)?
                .is_some()),
            InstanceVarOp::Remove { bucket, key } => {
                Ok(self.remove_server_var(*bucket, key, now_ms)?.is_some())
            }
            InstanceVarOp::ClearBucket { bucket } => Ok(self.clear_bucket_vars(*bucket) > 0),
        }
    }

    /// Registers a joining (or late-joining) player into `bucket`, advancing their monotonic
    /// `transition_epoch` and populating `out_chunks` with MTU-safe [`InstanceVarSnapshotChunk`]s
    /// (zero chunks for legacy peers lacking `CAP_INSTANCE_STATE`).
    ///
    /// Preserves any existing `TokenRateLimiter` state if `player_id` is already tracked so a
    /// duplicate join/upgrade call can never reset a drained per-player write limiter (`M2-LMP3-01`).
    pub fn on_player_join(
        &mut self,
        player_id: PlayerId,
        bucket: u32,
        caps: Lmp3Capabilities,
        out_chunks: &mut Vec<InstanceVarSnapshotChunk>,
    ) -> u64 {
        out_chunks.clear();
        let generation = self.ensure_bucket_generation(bucket);
        if let Some(b_state) = self.buckets.get_mut(&bucket) {
            b_state.was_occupied = true;
            b_state.idle_unoccupied_secs = 0.0;
        }
        let is_new_player = !self.players.contains_key(&player_id);
        let epoch = self.advance_player_bucket_epoch(player_id, bucket);
        if is_new_player && let Some(p) = self.players.get_mut(&player_id) {
            p.client_limiter = TokenRateLimiter::default();
        }
        if peer_supports_instance_state(caps) {
            self.pack_bucket_snapshot(bucket, generation, epoch, out_chunks);
        }
        epoch
    }

    /// Single-shot post-handshake `EVENT_LMP3_HELLO` handler (`M2-LMP3-01`).
    ///
    /// Upgrades a connected peer after LMP3 capability negotiation completes:
    /// - Rejects any replayed `EVENT_LMP3_HELLO` (`returns None`, empties `out_chunks`) so a peer
    ///   cannot reset its F10 `TokenRateLimiter` or trigger repeated multi-chunk snapshot floods.
    /// - Preserves existing `TokenRateLimiter` tokens if the player was registered at `Welcome`.
    /// - Emits initial MTU-safe F10 snapshot chunks when `CAP_INSTANCE_STATE` was negotiated.
    pub fn on_lmp3_hello(
        &mut self,
        player_id: PlayerId,
        bucket: u32,
        negotiated_caps: Lmp3Capabilities,
        out_chunks: &mut Vec<InstanceVarSnapshotChunk>,
    ) -> Option<u64> {
        out_chunks.clear();
        if !player_id.is_valid() {
            return None;
        }
        if self
            .players
            .get(&player_id)
            .is_some_and(|p| p.lmp3_hello_completed)
        {
            return None;
        }
        let generation = self.ensure_bucket_generation(bucket);
        if let Some(b_state) = self.buckets.get_mut(&bucket) {
            b_state.was_occupied = true;
            b_state.idle_unoccupied_secs = 0.0;
        }
        let epoch = self.advance_player_bucket_epoch(player_id, bucket);
        if let Some(p) = self.players.get_mut(&player_id) {
            p.lmp3_hello_completed = true;
        }
        if peer_supports_instance_state(negotiated_caps) {
            self.pack_bucket_snapshot(bucket, generation, epoch, out_chunks);
        }
        Some(epoch)
    }

    /// Returns `true` if `player_id` has already completed single-shot `EVENT_LMP3_HELLO`.
    #[inline]
    pub fn has_completed_lmp3_hello(&self, player_id: PlayerId) -> bool {
        self.players
            .get(&player_id)
            .is_some_and(|p| p.lmp3_hello_completed)
    }

    /// Handles a player moving from `from_bucket` to `to_bucket`:
    /// - Immediately updates `player_id`'s tracked `(routing_bucket, transition_epoch)` so any
    ///   in-flight client write from `from_bucket` is rejected at once.
    /// - Auto-cleans `from_bucket` when `from_bucket != to_bucket`, `from_bucket != 0`, and
    ///   `from_remaining_occupants == 0` (when `auto_cleanup == true`).
    /// - Populates `out_chunks` with MTU-safe snapshot chunks of `to_bucket` (including an empty
    ///   snapshot chunk when `to_bucket` has 0 variables so the client advances its fence and
    ///   clears `from_bucket`'s variables!).
    ///
    /// Returns `(to_generation, transition_epoch, from_bucket_cleaned)`.
    pub fn on_player_moved_bucket(
        &mut self,
        player_id: PlayerId,
        from_bucket: u32,
        to_bucket: u32,
        from_remaining_occupants: usize,
        caps: Lmp3Capabilities,
        out_chunks: &mut Vec<InstanceVarSnapshotChunk>,
    ) -> (u64, u64, bool) {
        out_chunks.clear();
        // Update `player_id`'s tracked bucket and monotonic epoch BEFORE destroying an emptied
        // `from_bucket`, so `destroy_instance(from_bucket)` sees zero remaining occupants and
        // retires its generation cleanly without queuing a spurious `Clear` frame.
        let epoch = if from_bucket != to_bucket || !self.players.contains_key(&player_id) {
            self.advance_player_bucket_epoch(player_id, to_bucket)
        } else {
            self.player_transition_epoch(player_id)
        };
        let mut from_cleaned = false;
        if from_bucket != to_bucket
            && from_bucket != DEFAULT_ROUTING_BUCKET
            && from_remaining_occupants == 0
        {
            let should_clean = self
                .buckets
                .get(&from_bucket)
                .is_none_or(|b| b.auto_cleanup);
            if should_clean {
                from_cleaned = self.destroy_instance(from_bucket);
            }
        }
        let to_generation = self.ensure_bucket_generation(to_bucket);
        if let Some(b_state) = self.buckets.get_mut(&to_bucket) {
            b_state.was_occupied = true;
            b_state.idle_unoccupied_secs = 0.0;
        }
        if peer_supports_instance_state(caps) {
            self.pack_bucket_snapshot(to_bucket, to_generation, epoch, out_chunks);
        }
        (to_generation, epoch, from_cleaned)
    }

    /// Cleans up a disconnecting player's tracking record and auto-destroys `bucket` if it is
    /// now empty and non-default.
    pub fn on_player_disconnected(
        &mut self,
        player_id: PlayerId,
        bucket: u32,
        remaining_occupants: usize,
    ) -> bool {
        self.players.remove(&player_id);
        if bucket != DEFAULT_ROUTING_BUCKET && remaining_occupants == 0 {
            let should_clean = self.buckets.get(&bucket).is_none_or(|b| b.auto_cleanup);
            if should_clean {
                return self.destroy_instance(bucket);
            }
        }
        false
    }

    /// Periodic housekeeping pruning empty non-default buckets (respecting `pre_join_grace_secs`
    /// for script-initialized buckets not yet visited by a player).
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
        for (&bucket, b_state) in &mut self.buckets {
            if bucket == DEFAULT_ROUTING_BUCKET {
                continue;
            }
            if live_buckets.contains(&bucket) {
                b_state.was_occupied = true;
                b_state.idle_unoccupied_secs = 0.0;
                continue;
            }
            if !b_state.auto_cleanup {
                continue;
            }
            if b_state.was_occupied {
                to_destroy.push(bucket);
            } else {
                b_state.idle_unoccupied_secs += dt;
                if b_state.idle_unoccupied_secs >= self.config.pre_join_grace_secs {
                    to_destroy.push(bucket);
                }
            }
        }
        for &bucket in self.bucket_generations.keys() {
            if bucket != DEFAULT_ROUTING_BUCKET
                && !live_buckets.contains(&bucket)
                && !self.buckets.contains_key(&bucket)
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

    /// Flushes all coalesced pending deltas and explicit clears, routing each bucket's updates
    /// strictly to players currently inside that bucket who advertise `CAP_INSTANCE_STATE`.
    ///
    /// Performs zero work and zero allocations when no deltas or clears are pending.
    pub fn flush_pending_deltas(
        &mut self,
        players: &[(PlayerId, u32, Lmp3Capabilities)],
        out: &mut Vec<InstanceVarDelivery>,
    ) {
        out.clear();
        if self.pending_deltas.is_empty() && self.pending_clears.is_empty() {
            return;
        }
        let pending_clears = std::mem::take(&mut self.pending_clears);
        let pending_deltas = std::mem::take(&mut self.pending_deltas);

        // 1. Emit explicit bucket clears first (before any subsequent writes in the same tick).
        for (bucket, clear_revision) in pending_clears {
            let generation = self.bucket_generation(bucket);
            for &(player_id, p_bucket, caps) in players {
                if p_bucket != bucket || !peer_supports_instance_state(caps) {
                    continue;
                }
                let transition_epoch = self.player_transition_epoch(player_id);
                out.push(InstanceVarDelivery {
                    player_id,
                    payload: InstanceVarOutbound::Clear(InstanceVarClearFrame {
                        routing_bucket: bucket,
                        generation,
                        transition_epoch,
                        clear_revision,
                    }),
                });
            }
        }

        if pending_deltas.is_empty() {
            return;
        }

        // 2. Group deltas by routing bucket and pack MTU-safe batches strictly for same-bucket peers.
        let mut by_bucket: BTreeMap<u32, Vec<InstanceVarEntry>> = BTreeMap::new();
        for ((bucket, _key), entry) in pending_deltas {
            by_bucket.entry(bucket).or_default().push(entry);
        }

        for (bucket, entries) in by_bucket {
            let generation = self.bucket_generation(bucket);
            let chunks = pack_delta_entries_mtu(entries);
            for &(player_id, p_bucket, caps) in players {
                if p_bucket != bucket || !peer_supports_instance_state(caps) {
                    continue;
                }
                let transition_epoch = self.player_transition_epoch(player_id);
                for chunk_entries in &chunks {
                    out.push(InstanceVarDelivery {
                        player_id,
                        payload: InstanceVarOutbound::Delta(InstanceVarDeltaBatch {
                            routing_bucket: bucket,
                            generation,
                            transition_epoch,
                            entries: chunk_entries.clone(),
                        }),
                    });
                }
            }
        }
    }

    fn advance_player_bucket_epoch(&mut self, player_id: PlayerId, bucket: u32) -> u64 {
        if let Some(p) = self.players.get_mut(&player_id) {
            p.routing_bucket = bucket;
            p.transition_epoch = p.transition_epoch.wrapping_add(1).max(1);
            return p.transition_epoch;
        }
        if self.players.len() >= MAX_TRACKED_STATE_PLAYERS
            && let Some(oldest) = self.players.keys().next().copied()
        {
            self.players.remove(&oldest);
        }
        self.players.insert(
            player_id,
            TrackedPlayerState {
                routing_bucket: bucket,
                transition_epoch: 1,
                client_limiter: TokenRateLimiter::default(),
                lmp3_hello_completed: false,
            },
        );
        1
    }

    fn pack_bucket_snapshot(
        &self,
        bucket: u32,
        generation: u64,
        transition_epoch: u64,
        out_chunks: &mut Vec<InstanceVarSnapshotChunk>,
    ) {
        let Some(b_state) = self.buckets.get(&bucket) else {
            out_chunks.push(InstanceVarSnapshotChunk {
                routing_bucket: bucket,
                generation,
                transition_epoch,
                chunk_index: 0,
                total_chunks: 1,
                entries: Vec::new(),
            });
            return;
        };
        if b_state.entries.is_empty() {
            out_chunks.push(InstanceVarSnapshotChunk {
                routing_bucket: bucket,
                generation,
                transition_epoch,
                chunk_index: 0,
                total_chunks: 1,
                entries: Vec::new(),
            });
            return;
        }

        let mut packed_batches: Vec<Vec<InstanceVarEntry>> = Vec::new();
        let mut current: Vec<InstanceVarEntry> = Vec::new();
        let mut cur_bytes = INSTANCE_VAR_SNAPSHOT_HEADER_LEN;

        for (key, stored) in &b_state.entries {
            let entry = InstanceVarEntry {
                key: key.clone(),
                value: stored.value.clone(),
                revision: stored.revision,
            };
            let item_bytes = entry.wire_len();
            if !current.is_empty()
                && (current.len() >= MAX_INSTANCE_VARS_PER_FRAME
                    || cur_bytes + item_bytes > MAX_INSTANCE_VAR_WIRE_PAYLOAD)
            {
                packed_batches.push(std::mem::take(&mut current));
                cur_bytes = INSTANCE_VAR_SNAPSHOT_HEADER_LEN;
            }
            cur_bytes += item_bytes;
            current.push(entry);
        }
        if !current.is_empty() {
            packed_batches.push(current);
        }

        let total_chunks = u16::try_from(packed_batches.len()).unwrap_or(u16::MAX);
        for (idx, entries) in packed_batches.into_iter().enumerate() {
            out_chunks.push(InstanceVarSnapshotChunk {
                routing_bucket: bucket,
                generation,
                transition_epoch,
                chunk_index: idx as u16,
                total_chunks,
                entries,
            });
        }
    }
}

fn pack_delta_entries_mtu(entries: Vec<InstanceVarEntry>) -> Vec<Vec<InstanceVarEntry>> {
    let mut batches = Vec::new();
    let mut current = Vec::new();
    let mut cur_bytes = INSTANCE_VAR_DELTA_HEADER_LEN;
    for entry in entries {
        let item_bytes = entry.wire_len();
        if !current.is_empty()
            && (current.len() >= MAX_INSTANCE_VARS_PER_FRAME
                || cur_bytes + item_bytes > MAX_INSTANCE_VAR_WIRE_PAYLOAD)
        {
            batches.push(std::mem::take(&mut current));
            cur_bytes = INSTANCE_VAR_DELTA_HEADER_LEN;
        }
        cur_bytes += item_bytes;
        current.push(entry);
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

#[cfg(test)]
mod tests {
    use super::*;
    use americasm_proto::instance_state::CAP_INSTANCE_STATE;

    #[test]
    fn identical_keys_in_separate_instances_remain_strictly_isolated() {
        let mut mgr = InstanceStateManager::default();
        mgr.set_server_var(10, "stage", BagValue::Str("stealth".into()), 1000)
            .unwrap();
        mgr.set_server_var(20, "stage", BagValue::Str("loud".into()), 1000)
            .unwrap();

        assert_eq!(mgr.get(10, "stage"), Some(&BagValue::Str("stealth".into())));
        assert_eq!(mgr.get(20, "stage"), Some(&BagValue::Str("loud".into())));
        assert_eq!(mgr.get(0, "stage"), None);

        let mut snaps = Vec::new();
        mgr.on_player_join(PlayerId(1), 10, CAP_INSTANCE_STATE, &mut snaps);
        mgr.on_player_join(PlayerId(2), 20, CAP_INSTANCE_STATE, &mut snaps);

        let mut deliveries = Vec::new();
        mgr.flush_pending_deltas(
            &[
                (PlayerId(1), 10, CAP_INSTANCE_STATE),
                (PlayerId(2), 20, CAP_INSTANCE_STATE),
                (PlayerId(3), 0, CAP_INSTANCE_STATE),
            ],
            &mut deliveries,
        );
        assert_eq!(deliveries.len(), 2);
        for d in &deliveries {
            match &d.payload {
                InstanceVarOutbound::Delta(batch) => {
                    if d.player_id == PlayerId(1) {
                        assert_eq!(batch.routing_bucket, 10);
                        assert_eq!(batch.entries[0].value, BagValue::Str("stealth".into()));
                    } else {
                        assert_eq!(d.player_id, PlayerId(2));
                        assert_eq!(batch.routing_bucket, 20);
                        assert_eq!(batch.entries[0].value, BagValue::Str("loud".into()));
                    }
                }
                other => panic!("unexpected payload: {other:?}"),
            }
        }
    }

    #[test]
    fn server_authoritative_by_default_and_rate_limit_enforced() {
        let cfg = InstanceStateConfig {
            max_value_bytes: 32,
            client_writes_per_sec: 1.0,
            client_write_burst: 2.0,
            ..InstanceStateConfig::default()
        };
        let mut mgr = InstanceStateManager::new(cfg);
        let mut snaps = Vec::new();
        let epoch = mgr.on_player_join(PlayerId(5), 7, CAP_INSTANCE_STATE, &mut snaps);
        let generation = mgr.bucket_generation(7);

        // Unauthorized client write rejected by default.
        let req = InstanceVarWriteRequest {
            routing_bucket: 7,
            generation,
            transition_epoch: epoch,
            key: "boss_hp".into(),
            value: BagValue::Int(0),
        };
        assert!(matches!(
            mgr.handle_client_write(PlayerId(5), &req, 100),
            Err(InstanceStateError::UnauthorizedClientWrite { .. })
        ));

        // Explicitly allowlist "ready_vote": size limit & rate limit still enforced.
        mgr.allow_client_writable_key("ready_vote");
        let oversized = InstanceVarWriteRequest {
            routing_bucket: 7,
            generation,
            transition_epoch: epoch,
            key: "ready_vote".into(),
            value: BagValue::Str("x".repeat(64)),
        };
        assert!(matches!(
            mgr.handle_client_write(PlayerId(5), &oversized, 100),
            Err(InstanceStateError::ValueTooLarge { .. })
        ));

        let ok1 = InstanceVarWriteRequest {
            routing_bucket: 7,
            generation,
            transition_epoch: epoch,
            key: "ready_vote".into(),
            value: BagValue::Int(1),
        };
        let ok2 = InstanceVarWriteRequest {
            value: BagValue::Int(2),
            ..ok1.clone()
        };
        let ok3 = InstanceVarWriteRequest {
            value: BagValue::Int(3),
            ..ok1.clone()
        };
        assert!(mgr.handle_client_write(PlayerId(5), &ok1, 100).is_ok());
        assert!(mgr.handle_client_write(PlayerId(5), &ok2, 100).is_ok());
        assert!(matches!(
            mgr.handle_client_write(PlayerId(5), &ok3, 100),
            Err(InstanceStateError::RateLimited { scope: "client" })
        ));
        // After 1000ms refill, 1 more write succeeds.
        assert!(mgr.handle_client_write(PlayerId(5), &ok3, 1100).is_ok());
    }
}
