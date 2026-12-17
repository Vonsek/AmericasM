//! Restart-safe persistent scheduled tasks engine (F13).
//!
//! # Delivery Semantics (HONEST AT-LEAST-ONCE)
//!
//! This scheduler enforces **at-least-once delivery with stable deterministic idempotency keys**.
//! It intentionally does **NOT** promise exactly-once execution: if the server crashes after a
//! task handler commits an external side effect (database write, payout, webhook) but before the
//! scheduler records completion, restart recovery will re-deliver that occurrence with the **exact
//! same `idempotency_key`**. Handlers performing non-idempotent side effects MUST deduplicate on
//! `idempotency_key` (for example via a `PRIMARY KEY` / `UNIQUE` constraint or KVP marker).
//!
//! # Separation from Lightweight Timers
//!
//! Ephemeral scripting timers (`CreateThread`, `Wait`, `SetTimeout`, `OnTick`) remain purely
//! in-memory and tick-driven with zero persistence overhead. Use persistent scheduled tasks only
//! for durable, named, resource-owned jobs with UTC deadlines that must survive server restarts.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use americasm_resources::validate_resource_name;

use crate::{ScriptError, ScriptValue, validate_script_args};

/// Explicit machine-readable delivery guarantee surfaced in admin inspection.
pub const DELIVERY_SEMANTICS: &str = "at-least-once-with-idempotency-key";

/// Maximum persistent scheduled jobs owned by a single resource.
pub const MAX_JOBS_PER_RESOURCE: usize = 64;

/// Maximum total persistent scheduled jobs across the entire server.
pub const MAX_TOTAL_PERSISTENT_JOBS: usize = 1_024;

/// Maximum due persistent job dispatches released in a single tick (prevents catch-up storms).
pub const MAX_DUE_DISPATCHES_PER_TICK: usize = 8;

/// Maximum bounded audit history records retained in memory for admin inspection.
pub const MAX_HISTORY_ENTRIES: usize = 256;

/// Maximum serialized payload size per persistent job (8 KiB).
pub const MAX_JOB_PAYLOAD_BYTES: usize = 8 * 1024;

/// Maximum job name length in UTF-8 bytes.
pub const MAX_JOB_NAME_LEN: usize = 64;

/// Maximum handler event name length in UTF-8 bytes.
pub const MAX_HANDLER_EVENT_LEN: usize = 96;

/// Minimum interval for recurring persistent jobs (1 second — use `SetTimeout`/`OnTick` for sub-second work).
pub const MIN_RECURRING_INTERVAL_MS: u64 = 1_000;

/// Maximum interval for recurring persistent jobs (365 days).
pub const MAX_RECURRING_INTERVAL_MS: u64 = 365 * 86_400_000;

/// Hard ceiling on retry attempts per occurrence.
pub const MAX_JOB_RETRIES: u32 = 10;

/// Default retry base backoff (5 seconds).
pub const DEFAULT_RETRY_BASE_BACKOFF_MS: u64 = 5_000;

/// Default retry maximum backoff (5 minutes).
pub const DEFAULT_RETRY_MAX_BACKOFF_MS: u64 = 300_000;

/// Minimum allowed retry backoff (1 second).
pub const MIN_RETRY_BACKOFF_MS: u64 = 1_000;

/// Maximum allowed retry backoff (24 hours).
pub const MAX_RETRY_BACKOFF_MS: u64 = 86_400_000;

/// Default execution lease timeout before an unacknowledged in-flight run is considered failed (30 s).
pub const DEFAULT_EXECUTION_TIMEOUT_MS: u64 = 30_000;

/// Minimum execution lease timeout (1 second).
pub const MIN_EXECUTION_TIMEOUT_MS: u64 = 1_000;

/// Maximum execution lease timeout (10 minutes).
pub const MAX_EXECUTION_TIMEOUT_MS: u64 = 600_000;

/// Default grace window before an overdue deadline counts as a missed execution (5 seconds).
pub const DEFAULT_MISFIRE_GRACE_MS: u64 = 5_000;

/// Maximum bounded catch-up runs permitted for `MissedExecutionPolicy::CatchUpBounded`.
pub const MAX_CATCH_UP_RUNS: u32 = 16;

/// Default consecutive failed occurrences before a recurring job pauses in `Failed` state.
pub const DEFAULT_MAX_CONSECUTIVE_OCCURRENCE_FAILURES: u32 = 5;

/// Default grace period before jobs owned by a removed resource are permanently purged (7 days).
pub const DEFAULT_ORPHAN_GRACE_MS: u64 = 7 * 86_400_000;

/// Maximum error message length persisted on a job/history record.
pub const MAX_ERROR_LEN: usize = 256;

/// Unique composite key identifying a named persistent job (`(owner_resource, job_name)`).
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct JobKey {
    pub owner_resource: String,
    pub job_name: String,
}

impl JobKey {
    pub fn new(owner_resource: impl Into<String>, job_name: impl Into<String>) -> Self {
        Self {
            owner_resource: owner_resource.into(),
            job_name: job_name.into(),
        }
    }
}

impl fmt::Display for JobKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner_resource, self.job_name)
    }
}

/// Schedule type with persistent UTC deadlines (Unix epoch milliseconds).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TaskSchedule {
    /// Fires once at or after `run_at_utc_ms`, then completes.
    OneTime { run_at_utc_ms: u64 },
    /// Fires repeatedly every `interval_ms` starting at `first_run_utc_ms`.
    Recurring {
        interval_ms: u64,
        first_run_utc_ms: u64,
        /// Optional total execution limit; once reached, the job transitions to `Completed`.
        max_executions: Option<u64>,
    },
}

impl TaskSchedule {
    pub fn validate(&self) -> Result<(), ScriptError> {
        match *self {
            Self::OneTime { run_at_utc_ms } => {
                if run_at_utc_ms == 0 {
                    return Err(ScriptError::InvalidPayload(
                        "one-time task run_at_utc_ms must be > 0".to_owned(),
                    ));
                }
            }
            Self::Recurring {
                interval_ms,
                first_run_utc_ms,
                max_executions,
            } => {
                if first_run_utc_ms == 0 {
                    return Err(ScriptError::InvalidPayload(
                        "recurring task first_run_utc_ms must be > 0".to_owned(),
                    ));
                }
                if !(MIN_RECURRING_INTERVAL_MS..=MAX_RECURRING_INTERVAL_MS).contains(&interval_ms) {
                    return Err(ScriptError::InvalidPayload(format!(
                        "recurring task interval_ms ({interval_ms}) must be in {MIN_RECURRING_INTERVAL_MS}..={MAX_RECURRING_INTERVAL_MS}"
                    )));
                }
                if let Some(max_ex) = max_executions
                    && max_ex == 0
                {
                    return Err(ScriptError::InvalidPayload(
                        "recurring task max_executions must be >= 1 when specified".to_owned(),
                    ));
                }
            }
        }
        Ok(())
    }

    pub const fn initial_deadline_utc_ms(&self) -> u64 {
        match *self {
            Self::OneTime { run_at_utc_ms } => run_at_utc_ms,
            Self::Recurring {
                first_run_utc_ms, ..
            } => first_run_utc_ms,
        }
    }

    pub const fn is_recurring(&self) -> bool {
        matches!(self, Self::Recurring { .. })
    }
}

/// Behavior when one or more scheduled deadlines were missed (e.g. during server downtime).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum MissedExecutionPolicy {
    /// Collapse any number of missed deadlines into a single execution, then advance strictly
    /// into the future.
    #[default]
    RunOnce,
    /// Skip all missed deadlines past `misfire_grace_ms` and advance to the next future slot
    /// (or transition a one-time job to `MissedSkipped`).
    Skip,
    /// Replay at most `max_catch_up` (`1..=MAX_CATCH_UP_RUNS`) missed occurrences in order,
    /// dropping any older overflow beyond the bound.
    CatchUpBounded { max_catch_up: u32 },
}

impl MissedExecutionPolicy {
    pub fn validate(&self) -> Result<(), ScriptError> {
        if let Self::CatchUpBounded { max_catch_up } = *self
            && (max_catch_up == 0 || max_catch_up > MAX_CATCH_UP_RUNS)
        {
            return Err(ScriptError::InvalidPayload(format!(
                "catch_up_bounded max_catch_up ({max_catch_up}) must be in 1..={MAX_CATCH_UP_RUNS}"
            )));
        }
        Ok(())
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::RunOnce => "run_once",
            Self::Skip => "skip",
            Self::CatchUpBounded { .. } => "catch_up_bounded",
        }
    }
}

/// Bounded exponential retry policy for failed or interrupted job executions.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RetryPolicy {
    /// Maximum retries after the initial attempt (`0..=MAX_JOB_RETRIES`).
    pub max_retries: u32,
    /// Base backoff before retry #1 in milliseconds (`1_000..=86_400_000`).
    pub base_backoff_ms: u64,
    /// Upper bound on exponential backoff in milliseconds (`base_backoff_ms..=86_400_000`).
    pub max_backoff_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            base_backoff_ms: DEFAULT_RETRY_BASE_BACKOFF_MS,
            max_backoff_ms: DEFAULT_RETRY_MAX_BACKOFF_MS,
        }
    }
}

impl RetryPolicy {
    pub fn validate(&self) -> Result<(), ScriptError> {
        if self.max_retries > MAX_JOB_RETRIES {
            return Err(ScriptError::InvalidPayload(format!(
                "retry max_retries ({}) exceeds hard cap ({MAX_JOB_RETRIES})",
                self.max_retries
            )));
        }
        if !(MIN_RETRY_BACKOFF_MS..=MAX_RETRY_BACKOFF_MS).contains(&self.base_backoff_ms) {
            return Err(ScriptError::InvalidPayload(format!(
                "retry base_backoff_ms ({}) must be in {MIN_RETRY_BACKOFF_MS}..={MAX_RETRY_BACKOFF_MS}",
                self.base_backoff_ms
            )));
        }
        if self.max_backoff_ms < self.base_backoff_ms || self.max_backoff_ms > MAX_RETRY_BACKOFF_MS
        {
            return Err(ScriptError::InvalidPayload(format!(
                "retry max_backoff_ms ({}) must be in {}..={MAX_RETRY_BACKOFF_MS}",
                self.max_backoff_ms, self.base_backoff_ms
            )));
        }
        Ok(())
    }

    /// Computes capped exponential backoff for 1-based `retry_number` (`1..=max_retries`).
    pub fn backoff_for_retry(&self, retry_number: u32) -> u64 {
        let shift = retry_number.saturating_sub(1).min(30);
        let mult = 1u64.checked_shl(shift).unwrap_or(u64::MAX);
        self.base_backoff_ms
            .saturating_mul(mult)
            .min(self.max_backoff_ms)
    }
}

/// Lifecycle state of a persistent scheduled job.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum JobState {
    /// Waiting for `next_run_utc_ms` to arrive (or queued catch-up slots).
    Scheduled,
    /// Dispatched to the owning resource with an active lease; awaiting completion/failure.
    Running,
    /// Owning resource was removed from disk/catalog; held until grace period expires or restored.
    Orphaned,
    /// Finished all scheduled executions (`OneTime` or `Recurring` reached `max_executions`).
    Completed,
    /// Explicitly cancelled by the owning resource or administrator.
    Cancelled,
    /// Exhausted retry budget / consecutive failure cap (dead-lettered for admin inspection).
    Failed,
    /// `OneTime` job missed its deadline past `misfire_grace_ms` under `MissedExecutionPolicy::Skip`.
    MissedSkipped,
}

impl JobState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::Running => "running",
            Self::Orphaned => "orphaned",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
            Self::MissedSkipped => "missed_skipped",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, ScriptError> {
        match raw {
            "scheduled" => Ok(Self::Scheduled),
            "running" => Ok(Self::Running),
            "orphaned" => Ok(Self::Orphaned),
            "completed" => Ok(Self::Completed),
            "cancelled" => Ok(Self::Cancelled),
            "failed" => Ok(Self::Failed),
            "missed_skipped" => Ok(Self::MissedSkipped),
            other => Err(ScriptError::InvalidPayload(format!(
                "unknown persistent job state '{other}'"
            ))),
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Cancelled | Self::Failed | Self::MissedSkipped
        )
    }
}

/// Conflict behavior when scheduling a job whose `(owner_resource, job_name)` already exists.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum UpsertMode {
    /// Reject if an active (`Scheduled` / `Running` / `Orphaned`) job with the same key exists.
    RejectIfActive,
    /// Replace any existing job definition, bumping `generation` so new occurrences get fresh idempotency keys.
    #[default]
    Replace,
}

/// Cleanup rule applied when a resource is no longer present in the server catalog.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum OrphanCleanupPolicy {
    /// Immediately mark removed resources' jobs as `Cancelled` and remove them from storage.
    PurgeImmediately,
    /// Transition removed resources' jobs to `Orphaned`, halt execution, and purge after `grace_ms`.
    GracePeriodThenPurge { grace_ms: u64 },
}

impl Default for OrphanCleanupPolicy {
    fn default() -> Self {
        Self::GracePeriodThenPurge {
            grace_ms: DEFAULT_ORPHAN_GRACE_MS,
        }
    }
}

/// Input specification to register/schedule a persistent task.
#[derive(Clone, Debug, PartialEq)]
pub struct ScheduleJobRequest {
    pub owner_resource: String,
    pub job_name: String,
    pub handler_event: String,
    pub schedule: TaskSchedule,
    pub missed_policy: MissedExecutionPolicy,
    pub retry_policy: RetryPolicy,
    pub execution_timeout_ms: u64,
    pub misfire_grace_ms: u64,
    pub max_consecutive_occurrence_failures: u32,
    pub payload: ScriptValue,
    pub upsert_mode: UpsertMode,
    /// When `true`, dispatching the handler leaves the job in `Running` until the owning resource
    /// explicitly calls `AckPersistentTask(dispatch_id)` (or the lease expires / server restarts).
    /// When `false` (default), a clean handler return auto-acknowledges unless it returns `"defer"`.
    pub manual_ack: bool,
}

impl ScheduleJobRequest {
    pub fn new(
        owner_resource: impl Into<String>,
        job_name: impl Into<String>,
        handler_event: impl Into<String>,
        schedule: TaskSchedule,
    ) -> Self {
        Self {
            owner_resource: owner_resource.into(),
            job_name: job_name.into(),
            handler_event: handler_event.into(),
            schedule,
            missed_policy: MissedExecutionPolicy::RunOnce,
            retry_policy: RetryPolicy::default(),
            execution_timeout_ms: DEFAULT_EXECUTION_TIMEOUT_MS,
            misfire_grace_ms: DEFAULT_MISFIRE_GRACE_MS,
            max_consecutive_occurrence_failures: DEFAULT_MAX_CONSECUTIVE_OCCURRENCE_FAILURES,
            payload: ScriptValue::Null,
            upsert_mode: UpsertMode::Replace,
            manual_ack: false,
        }
    }

    pub fn validate(&self) -> Result<(), ScriptError> {
        validate_resource_name(&self.owner_resource)?;
        validate_job_name(&self.job_name)?;
        validate_handler_event_name(&self.handler_event)?;
        self.schedule.validate()?;
        self.missed_policy.validate()?;
        self.retry_policy.validate()?;
        if !(MIN_EXECUTION_TIMEOUT_MS..=MAX_EXECUTION_TIMEOUT_MS)
            .contains(&self.execution_timeout_ms)
        {
            return Err(ScriptError::InvalidPayload(format!(
                "execution_timeout_ms ({}) must be in {MIN_EXECUTION_TIMEOUT_MS}..={MAX_EXECUTION_TIMEOUT_MS}",
                self.execution_timeout_ms
            )));
        }
        if self.max_consecutive_occurrence_failures == 0
            || self.max_consecutive_occurrence_failures > 100
        {
            return Err(ScriptError::InvalidPayload(format!(
                "max_consecutive_occurrence_failures ({}) must be in 1..=100",
                self.max_consecutive_occurrence_failures
            )));
        }
        let payload_bytes = validate_script_args(std::slice::from_ref(&self.payload))?;
        if payload_bytes > MAX_JOB_PAYLOAD_BYTES {
            return Err(ScriptError::PayloadTooLarge {
                got: payload_bytes,
                max: MAX_JOB_PAYLOAD_BYTES,
            });
        }
        Ok(())
    }
}

/// Complete persisted state of a single named scheduled task.
#[derive(Clone, Debug, PartialEq)]
pub struct PersistentJob {
    pub key: JobKey,
    pub handler_event: String,
    pub schedule: TaskSchedule,
    pub missed_policy: MissedExecutionPolicy,
    pub retry_policy: RetryPolicy,
    pub execution_timeout_ms: u64,
    pub misfire_grace_ms: u64,
    pub max_consecutive_occurrence_failures: u32,
    pub payload: ScriptValue,
    /// When `true`, the owning resource must explicitly call `AckPersistentTask(dispatch_id)`.
    pub manual_ack: bool,
    /// Monotonic definition generation (bumped when replaced via `UpsertMode::Replace`).
    pub generation: u64,
    /// Zero-based logical occurrence counter for deterministic idempotency keys.
    pub occurrence_index: u64,
    pub state: JobState,
    /// Authoritative UTC deadline for the next run or retry.
    pub next_run_utc_ms: u64,
    /// Logical scheduled slot time of the currently active/pending occurrence.
    pub current_slot_utc_ms: u64,
    /// Current attempt number (`0` before dispatch, `1` on first try, `2..=1+max_retries` on retries).
    pub current_attempt: u32,
    /// Remaining queued catch-up occurrences (bounded `<= MAX_CATCH_UP_RUNS`).
    pub pending_catch_up: VecDeque<u64>,
    /// Active execution token when `state == JobState::Running`.
    pub active_dispatch_id: Option<u64>,
    /// Active lease expiry UTC timestamp when `state == JobState::Running`.
    pub lease_expires_utc_ms: Option<u64>,
    /// Stable idempotency key of the current or most recently dispatched occurrence.
    pub active_idempotency_key: Option<String>,
    /// True if cancellation was requested while `state == JobState::Running`.
    pub cancel_requested: bool,
    pub total_executions: u64,
    pub total_failures: u64,
    pub consecutive_occurrence_failures: u32,
    pub total_missed_skipped: u64,
    pub created_at_utc_ms: u64,
    pub updated_at_utc_ms: u64,
    pub last_run_utc_ms: Option<u64>,
    pub last_completed_utc_ms: Option<u64>,
    pub orphaned_since_utc_ms: Option<u64>,
    pub last_error: Option<String>,
}

impl PersistentJob {
    /// Derives the deterministic, collision-free idempotency key for `(key, generation, occurrence_index)`.
    ///
    /// Because `owner_resource` (`[a-zA-Z0-9_-]`) and `job_name` (`[a-zA-Z0-9_.:-]`) can never
    /// contain `/`, this key is mathematically injective, human-debuggable, identical across
    /// retries & crash recovery of the same occurrence, and distinct across separate occurrences
    /// or replaced job definitions.
    pub fn idempotency_key_for(&self, occurrence_index: u64) -> String {
        format!(
            "am-task/v1/{}/{}/g{}/o{}",
            self.key.owner_resource, self.key.job_name, self.generation, occurrence_index
        )
    }

    pub fn inspection_view(&self) -> JobInspectionView {
        JobInspectionView {
            owner_resource: self.key.owner_resource.clone(),
            job_name: self.key.job_name.clone(),
            handler_event: self.handler_event.clone(),
            state: self.state,
            is_recurring: self.schedule.is_recurring(),
            missed_policy: self.missed_policy.as_str().to_owned(),
            manual_ack: self.manual_ack,
            generation: self.generation,
            occurrence_index: self.occurrence_index,
            next_run_utc_ms: self.next_run_utc_ms,
            current_attempt: self.current_attempt,
            max_retries: self.retry_policy.max_retries,
            pending_catch_up_count: self.pending_catch_up.len(),
            active_dispatch_id: self.active_dispatch_id,
            active_idempotency_key: self.active_idempotency_key.clone(),
            total_executions: self.total_executions,
            total_failures: self.total_failures,
            total_missed_skipped: self.total_missed_skipped,
            last_run_utc_ms: self.last_run_utc_ms,
            last_completed_utc_ms: self.last_completed_utc_ms,
            orphaned_since_utc_ms: self.orphaned_since_utc_ms,
            last_error: self.last_error.clone(),
        }
    }
}

/// Dispatch envelope delivered to the owning resource when a persistent job becomes due.
#[derive(Clone, Debug, PartialEq)]
pub struct DueJobDispatch {
    pub dispatch_id: u64,
    pub key: JobKey,
    pub handler_event: String,
    pub idempotency_key: String,
    pub generation: u64,
    pub occurrence_index: u64,
    pub attempt: u32,
    pub max_attempts: u32,
    pub scheduled_utc_ms: u64,
    pub dispatched_utc_ms: u64,
    pub lease_expires_utc_ms: u64,
    pub is_catch_up: bool,
    pub is_retry: bool,
    pub manual_ack: bool,
    pub payload: ScriptValue,
}

impl DueJobDispatch {
    /// Converts this dispatch envelope into a structured `ScriptValue::Map` for Lua/JS handlers.
    pub fn to_script_value(&self) -> ScriptValue {
        let mut map = BTreeMap::new();
        map.insert(
            "dispatch_id".to_owned(),
            ScriptValue::Int(self.dispatch_id as i64),
        );
        map.insert(
            "resource".to_owned(),
            ScriptValue::Str(self.key.owner_resource.clone()),
        );
        map.insert(
            "job_name".to_owned(),
            ScriptValue::Str(self.key.job_name.clone()),
        );
        map.insert(
            "idempotency_key".to_owned(),
            ScriptValue::Str(self.idempotency_key.clone()),
        );
        map.insert(
            "operation_id".to_owned(),
            ScriptValue::Str(self.idempotency_key.clone()),
        );
        map.insert(
            "delivery_semantics".to_owned(),
            ScriptValue::Str(DELIVERY_SEMANTICS.to_owned()),
        );
        map.insert(
            "generation".to_owned(),
            ScriptValue::Int(self.generation as i64),
        );
        map.insert(
            "occurrence_index".to_owned(),
            ScriptValue::Int(self.occurrence_index as i64),
        );
        map.insert(
            "attempt".to_owned(),
            ScriptValue::Int(i64::from(self.attempt)),
        );
        map.insert(
            "max_attempts".to_owned(),
            ScriptValue::Int(i64::from(self.max_attempts)),
        );
        map.insert(
            "scheduled_utc_ms".to_owned(),
            ScriptValue::Int(self.scheduled_utc_ms as i64),
        );
        map.insert(
            "dispatched_utc_ms".to_owned(),
            ScriptValue::Int(self.dispatched_utc_ms as i64),
        );
        map.insert(
            "lease_expires_utc_ms".to_owned(),
            ScriptValue::Int(self.lease_expires_utc_ms as i64),
        );
        map.insert(
            "is_catch_up".to_owned(),
            ScriptValue::Bool(self.is_catch_up),
        );
        map.insert("is_retry".to_owned(), ScriptValue::Bool(self.is_retry));
        map.insert("manual_ack".to_owned(), ScriptValue::Bool(self.manual_ack));
        map.insert("payload".to_owned(), self.payload.clone());
        ScriptValue::Map(map)
    }
}

/// Outcome recorded in the bounded execution audit history.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ExecutionOutcome {
    Completed,
    FailedWillRetry,
    FailedDeadLetter,
    LeaseExpiredRecovered,
    RestartRecovered,
    MissedSkipped,
    Cancelled,
    Orphaned,
    OrphanPurged,
}

impl ExecutionOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::FailedWillRetry => "failed_will_retry",
            Self::FailedDeadLetter => "failed_dead_letter",
            Self::LeaseExpiredRecovered => "lease_expired_recovered",
            Self::RestartRecovered => "restart_recovered",
            Self::MissedSkipped => "missed_skipped",
            Self::Cancelled => "cancelled",
            Self::Orphaned => "orphaned",
            Self::OrphanPurged => "orphan_purged",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, ScriptError> {
        match raw {
            "completed" => Ok(Self::Completed),
            "failed_will_retry" => Ok(Self::FailedWillRetry),
            "failed_dead_letter" => Ok(Self::FailedDeadLetter),
            "lease_expired_recovered" => Ok(Self::LeaseExpiredRecovered),
            "restart_recovered" => Ok(Self::RestartRecovered),
            "missed_skipped" => Ok(Self::MissedSkipped),
            "cancelled" => Ok(Self::Cancelled),
            "orphaned" => Ok(Self::Orphaned),
            "orphan_purged" => Ok(Self::OrphanPurged),
            other => Err(ScriptError::InvalidPayload(format!(
                "unknown execution outcome '{other}'"
            ))),
        }
    }
}

/// Audit record stored in the bounded history ring buffer and optional persistent store.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobExecutionRecord {
    pub timestamp_utc_ms: u64,
    pub owner_resource: String,
    pub job_name: String,
    pub idempotency_key: String,
    pub attempt: u32,
    pub outcome: ExecutionOutcome,
    pub detail: String,
}

/// Summary returned by [`PersistentScheduler::recover_after_restart`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RecoveryReport {
    pub loaded_jobs: usize,
    pub in_flight_requeued: usize,
    pub in_flight_dead_lettered: usize,
    pub missed_run_once_queued: usize,
    pub missed_skipped: usize,
    pub catch_up_slots_queued: usize,
    pub catch_up_overflow_dropped: u64,
}

/// Summary returned by [`PersistentScheduler::reconcile_installed_resources`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CleanupReport {
    pub newly_orphaned: Vec<JobKey>,
    pub restored: Vec<JobKey>,
    pub purged: Vec<JobKey>,
}

/// Counters for observability and administrative inspection.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SchedulerMetrics {
    pub total_scheduled: u64,
    pub total_dispatched: u64,
    pub total_completed: u64,
    pub total_failed: u64,
    pub total_retries: u64,
    pub total_missed_skipped: u64,
    pub total_catch_up_runs: u64,
    pub total_recovered_in_flight: u64,
    pub total_orphans_purged: u64,
}

/// Read-only inspection view of one persistent job for admin HTTP / CLI / logs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobInspectionView {
    pub owner_resource: String,
    pub job_name: String,
    pub handler_event: String,
    pub state: JobState,
    pub is_recurring: bool,
    pub missed_policy: String,
    pub manual_ack: bool,
    pub generation: u64,
    pub occurrence_index: u64,
    pub next_run_utc_ms: u64,
    pub current_attempt: u32,
    pub max_retries: u32,
    pub pending_catch_up_count: usize,
    pub active_dispatch_id: Option<u64>,
    pub active_idempotency_key: Option<String>,
    pub total_executions: u64,
    pub total_failures: u64,
    pub total_missed_skipped: u64,
    pub last_run_utc_ms: Option<u64>,
    pub last_completed_utc_ms: Option<u64>,
    pub orphaned_since_utc_ms: Option<u64>,
    pub last_error: Option<String>,
}

impl JobInspectionView {
    /// Converts this job status snapshot into a structured `ScriptValue::Map` for Lua/JS scripts.
    pub fn to_script_value(&self) -> ScriptValue {
        let mut jm = BTreeMap::new();
        jm.insert(
            "owner_resource".to_owned(),
            ScriptValue::Str(self.owner_resource.clone()),
        );
        jm.insert(
            "job_name".to_owned(),
            ScriptValue::Str(self.job_name.clone()),
        );
        jm.insert(
            "handler_event".to_owned(),
            ScriptValue::Str(self.handler_event.clone()),
        );
        jm.insert(
            "state".to_owned(),
            ScriptValue::Str(self.state.as_str().to_owned()),
        );
        jm.insert(
            "is_recurring".to_owned(),
            ScriptValue::Bool(self.is_recurring),
        );
        jm.insert(
            "missed_policy".to_owned(),
            ScriptValue::Str(self.missed_policy.clone()),
        );
        jm.insert("manual_ack".to_owned(), ScriptValue::Bool(self.manual_ack));
        jm.insert(
            "delivery_semantics".to_owned(),
            ScriptValue::Str(DELIVERY_SEMANTICS.to_owned()),
        );
        jm.insert(
            "generation".to_owned(),
            ScriptValue::Int(self.generation as i64),
        );
        jm.insert(
            "occurrence_index".to_owned(),
            ScriptValue::Int(self.occurrence_index as i64),
        );
        jm.insert(
            "next_run_utc_ms".to_owned(),
            ScriptValue::Int(self.next_run_utc_ms as i64),
        );
        jm.insert(
            "current_attempt".to_owned(),
            ScriptValue::Int(i64::from(self.current_attempt)),
        );
        jm.insert(
            "max_retries".to_owned(),
            ScriptValue::Int(i64::from(self.max_retries)),
        );
        jm.insert(
            "pending_catch_up_count".to_owned(),
            ScriptValue::Int(self.pending_catch_up_count as i64),
        );
        if let Some(did) = self.active_dispatch_id {
            jm.insert(
                "active_dispatch_id".to_owned(),
                ScriptValue::Int(did as i64),
            );
        }
        let next_idem = self.active_idempotency_key.clone().unwrap_or_else(|| {
            format!(
                "am-task/v1/{}/{}/g{}/o{}",
                self.owner_resource, self.job_name, self.generation, self.occurrence_index
            )
        });
        jm.insert(
            "operation_id".to_owned(),
            ScriptValue::Str(next_idem.clone()),
        );
        jm.insert("idempotency_key".to_owned(), ScriptValue::Str(next_idem));
        if let Some(ref key) = self.active_idempotency_key {
            jm.insert(
                "active_idempotency_key".to_owned(),
                ScriptValue::Str(key.clone()),
            );
        }
        jm.insert(
            "total_executions".to_owned(),
            ScriptValue::Int(self.total_executions as i64),
        );
        jm.insert(
            "total_failures".to_owned(),
            ScriptValue::Int(self.total_failures as i64),
        );
        jm.insert(
            "total_missed_skipped".to_owned(),
            ScriptValue::Int(self.total_missed_skipped as i64),
        );
        if let Some(ts) = self.last_run_utc_ms {
            jm.insert("last_run_utc_ms".to_owned(), ScriptValue::Int(ts as i64));
        }
        if let Some(ts) = self.last_completed_utc_ms {
            jm.insert(
                "last_completed_utc_ms".to_owned(),
                ScriptValue::Int(ts as i64),
            );
        }
        if let Some(ts) = self.orphaned_since_utc_ms {
            jm.insert(
                "orphaned_since_utc_ms".to_owned(),
                ScriptValue::Int(ts as i64),
            );
        }
        if let Some(ref err) = self.last_error {
            jm.insert("last_error".to_owned(), ScriptValue::Str(err.clone()));
        }
        ScriptValue::Map(jm)
    }
}

/// Administrative inspection snapshot of the persistent scheduler.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchedulerInspectionSnapshot {
    pub delivery_semantics: &'static str,
    pub total_jobs: usize,
    pub scheduled_jobs: usize,
    pub running_jobs: usize,
    pub orphaned_jobs: usize,
    pub failed_jobs: usize,
    pub cancelled_jobs: usize,
    pub completed_jobs: usize,
    pub missed_skipped_jobs: usize,
    pub metrics: SchedulerMetrics,
    pub jobs: Vec<JobInspectionView>,
    pub recent_history: Vec<JobExecutionRecord>,
}

impl SchedulerInspectionSnapshot {
    /// Renders a bounded deterministic JSON document for admin HTTP / CLI inspection.
    pub fn to_json(&self) -> Result<String, ScriptError> {
        let mut root = BTreeMap::new();
        root.insert(
            "delivery_semantics".to_owned(),
            ScriptValue::Str(self.delivery_semantics.to_owned()),
        );
        root.insert(
            "total_jobs".to_owned(),
            ScriptValue::Int(self.total_jobs as i64),
        );
        root.insert(
            "scheduled_jobs".to_owned(),
            ScriptValue::Int(self.scheduled_jobs as i64),
        );
        root.insert(
            "running_jobs".to_owned(),
            ScriptValue::Int(self.running_jobs as i64),
        );
        root.insert(
            "orphaned_jobs".to_owned(),
            ScriptValue::Int(self.orphaned_jobs as i64),
        );
        root.insert(
            "failed_jobs".to_owned(),
            ScriptValue::Int(self.failed_jobs as i64),
        );
        root.insert(
            "cancelled_jobs".to_owned(),
            ScriptValue::Int(self.cancelled_jobs as i64),
        );
        root.insert(
            "completed_jobs".to_owned(),
            ScriptValue::Int(self.completed_jobs as i64),
        );
        root.insert(
            "missed_skipped_jobs".to_owned(),
            ScriptValue::Int(self.missed_skipped_jobs as i64),
        );

        let mut jobs_arr = Vec::with_capacity(self.jobs.len());
        for j in &self.jobs {
            let mut jm = BTreeMap::new();
            jm.insert(
                "owner_resource".to_owned(),
                ScriptValue::Str(j.owner_resource.clone()),
            );
            jm.insert("job_name".to_owned(), ScriptValue::Str(j.job_name.clone()));
            jm.insert(
                "handler_event".to_owned(),
                ScriptValue::Str(j.handler_event.clone()),
            );
            jm.insert(
                "state".to_owned(),
                ScriptValue::Str(j.state.as_str().to_owned()),
            );
            jm.insert("is_recurring".to_owned(), ScriptValue::Bool(j.is_recurring));
            jm.insert(
                "missed_policy".to_owned(),
                ScriptValue::Str(j.missed_policy.clone()),
            );
            jm.insert(
                "next_run_utc_ms".to_owned(),
                ScriptValue::Int(j.next_run_utc_ms as i64),
            );
            jm.insert(
                "current_attempt".to_owned(),
                ScriptValue::Int(i64::from(j.current_attempt)),
            );
            jm.insert(
                "max_retries".to_owned(),
                ScriptValue::Int(i64::from(j.max_retries)),
            );
            jm.insert(
                "total_executions".to_owned(),
                ScriptValue::Int(j.total_executions as i64),
            );
            jm.insert(
                "total_failures".to_owned(),
                ScriptValue::Int(j.total_failures as i64),
            );
            if let Some(ref key) = j.active_idempotency_key {
                jm.insert(
                    "active_idempotency_key".to_owned(),
                    ScriptValue::Str(key.clone()),
                );
            }
            if let Some(ref err) = j.last_error {
                jm.insert("last_error".to_owned(), ScriptValue::Str(err.clone()));
            }
            jobs_arr.push(ScriptValue::Map(jm));
        }
        root.insert("jobs".to_owned(), ScriptValue::Array(jobs_arr));
        ScriptValue::Map(root).to_json()
    }
}

/// Mutation emitted by [`PersistentScheduler`] for non-blocking off-tick persistence stores.
#[derive(Clone, Debug, PartialEq)]
pub enum SchedulerPersistenceOp {
    UpsertJob(Box<PersistentJob>),
    DeleteJob(JobKey),
    AppendHistory(JobExecutionRecord),
}

/// Core restart-safe persistent task scheduler state machine.
///
/// Produces bounded [`SchedulerPersistenceOp`] records that callers flush asynchronously to
/// SQLite WAL (`TaskSchedulerStore`), keeping the simulation tick thread completely non-blocking.
pub struct PersistentScheduler {
    jobs: BTreeMap<JobKey, PersistentJob>,
    history: VecDeque<JobExecutionRecord>,
    metrics: SchedulerMetrics,
    next_dispatch_id: u64,
    pending_ops: Vec<SchedulerPersistenceOp>,
}

impl Default for PersistentScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl PersistentScheduler {
    pub fn new() -> Self {
        Self {
            jobs: BTreeMap::new(),
            history: VecDeque::with_capacity(MAX_HISTORY_ENTRIES),
            metrics: SchedulerMetrics::default(),
            next_dispatch_id: 1,
            pending_ops: Vec::new(),
        }
    }

    /// Rehydrates a scheduler from previously persisted jobs & history, then runs restart recovery.
    pub fn from_persisted(
        jobs: Vec<PersistentJob>,
        history: Vec<JobExecutionRecord>,
        now_utc_ms: u64,
    ) -> (Self, RecoveryReport) {
        let mut sched = Self::new();
        let mut max_dispatch = 0u64;
        for job in jobs {
            if let Some(did) = job.active_dispatch_id {
                max_dispatch = max_dispatch.max(did);
            }
            if sched.jobs.len() < MAX_TOTAL_PERSISTENT_JOBS {
                sched.jobs.insert(job.key.clone(), job);
            }
        }
        sched.next_dispatch_id = max_dispatch.saturating_add(1);
        for rec in history.into_iter().take(MAX_HISTORY_ENTRIES) {
            sched.history.push_back(rec);
        }
        let report = sched.recover_after_restart(now_utc_ms);
        (sched, report)
    }

    /// Drains all state-change operations to enqueue onto the non-blocking persistence worker.
    pub fn drain_persistence_ops(&mut self) -> Vec<SchedulerPersistenceOp> {
        std::mem::take(&mut self.pending_ops)
    }

    pub fn metrics(&self) -> &SchedulerMetrics {
        &self.metrics
    }

    pub fn get(&self, key: &JobKey) -> Option<&PersistentJob> {
        self.jobs.get(key)
    }

    pub fn get_job_view(&self, owner_resource: &str, job_name: &str) -> Option<JobInspectionView> {
        let key = JobKey::new(owner_resource, job_name);
        self.jobs.get(&key).map(PersistentJob::inspection_view)
    }

    pub fn list_jobs_for_resource(&self, owner_resource: &str) -> Vec<JobInspectionView> {
        self.jobs
            .iter()
            .filter(|(k, _)| k.owner_resource == owner_resource)
            .map(|(_, j)| j.inspection_view())
            .collect()
    }

    pub fn is_dispatch_active(&self, dispatch_id: u64) -> bool {
        self.jobs
            .values()
            .any(|j| j.active_dispatch_id == Some(dispatch_id))
    }

    /// Resource-scoped acknowledgement of an in-flight dispatch (rejects cross-resource acks).
    pub fn report_success_for_resource(
        &mut self,
        owner_resource: &str,
        dispatch_id: u64,
        now_utc_ms: u64,
    ) -> Result<bool, ScriptError> {
        let Some(owner) = self.jobs.iter().find_map(|(k, j)| {
            (j.active_dispatch_id == Some(dispatch_id)).then_some(k.owner_resource.clone())
        }) else {
            return Ok(false);
        };
        if owner != owner_resource {
            return Err(ScriptError::PermissionDenied(format!(
                "resource '{owner_resource}' cannot acknowledge persistent task dispatch {dispatch_id} owned by '{owner}'"
            )));
        }
        self.report_success(dispatch_id, now_utc_ms)?;
        Ok(true)
    }

    /// Resource-scoped negative acknowledgement of an in-flight dispatch (rejects cross-resource nacks).
    pub fn report_failure_for_resource(
        &mut self,
        owner_resource: &str,
        dispatch_id: u64,
        error_msg: &str,
        now_utc_ms: u64,
    ) -> Result<bool, ScriptError> {
        let Some(owner) = self.jobs.iter().find_map(|(k, j)| {
            (j.active_dispatch_id == Some(dispatch_id)).then_some(k.owner_resource.clone())
        }) else {
            return Ok(false);
        };
        if owner != owner_resource {
            return Err(ScriptError::PermissionDenied(format!(
                "resource '{owner_resource}' cannot reject persistent task dispatch {dispatch_id} owned by '{owner}'"
            )));
        }
        self.report_failure(dispatch_id, error_msg, now_utc_ms)?;
        Ok(true)
    }

    pub fn len(&self) -> usize {
        self.jobs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    /// Schedules a named persistent job owned by `req.owner_resource`.
    pub fn schedule_job(
        &mut self,
        req: ScheduleJobRequest,
        now_utc_ms: u64,
    ) -> Result<PersistentJob, ScriptError> {
        req.validate()?;
        let key = JobKey::new(req.owner_resource.clone(), req.job_name.clone());

        let next_gen = if let Some(existing) = self.jobs.get(&key) {
            if req.upsert_mode == UpsertMode::RejectIfActive && !existing.state.is_terminal() {
                return Err(ScriptError::Runtime {
                    resource: req.owner_resource,
                    message: format!(
                        "persistent job '{}' is already active (state={})",
                        req.job_name,
                        existing.state.as_str()
                    ),
                });
            }
            existing.generation.saturating_add(1)
        } else {
            if self.jobs.len() >= MAX_TOTAL_PERSISTENT_JOBS {
                return Err(ScriptError::SandboxViolation(format!(
                    "global persistent job limit ({MAX_TOTAL_PERSISTENT_JOBS}) reached"
                )));
            }
            let owned_count = self
                .jobs
                .keys()
                .filter(|k| k.owner_resource == req.owner_resource)
                .count();
            if owned_count >= MAX_JOBS_PER_RESOURCE {
                return Err(ScriptError::SandboxViolation(format!(
                    "resource '{}' reached persistent job cap ({MAX_JOBS_PER_RESOURCE})",
                    req.owner_resource
                )));
            }
            1
        };

        let initial_deadline = req.schedule.initial_deadline_utc_ms();
        let job = PersistentJob {
            key: key.clone(),
            handler_event: req.handler_event,
            schedule: req.schedule,
            missed_policy: req.missed_policy,
            retry_policy: req.retry_policy,
            execution_timeout_ms: req.execution_timeout_ms,
            misfire_grace_ms: req.misfire_grace_ms,
            max_consecutive_occurrence_failures: req.max_consecutive_occurrence_failures,
            payload: req.payload,
            manual_ack: req.manual_ack,
            generation: next_gen,
            occurrence_index: 0,
            state: JobState::Scheduled,
            next_run_utc_ms: initial_deadline,
            current_slot_utc_ms: initial_deadline,
            current_attempt: 0,
            pending_catch_up: VecDeque::new(),
            active_dispatch_id: None,
            lease_expires_utc_ms: None,
            active_idempotency_key: None,
            cancel_requested: false,
            total_executions: 0,
            total_failures: 0,
            consecutive_occurrence_failures: 0,
            total_missed_skipped: 0,
            created_at_utc_ms: now_utc_ms,
            updated_at_utc_ms: now_utc_ms,
            last_run_utc_ms: None,
            last_completed_utc_ms: None,
            orphaned_since_utc_ms: None,
            last_error: None,
        };

        self.metrics.total_scheduled = self.metrics.total_scheduled.saturating_add(1);
        self.jobs.insert(key, job.clone());
        self.pending_ops
            .push(SchedulerPersistenceOp::UpsertJob(Box::new(job.clone())));
        Ok(job)
    }

    /// Cancels a named persistent job owned by `owner_resource`.
    pub fn cancel_job(
        &mut self,
        owner_resource: &str,
        job_name: &str,
        reason: &str,
        now_utc_ms: u64,
    ) -> Result<bool, ScriptError> {
        let key = JobKey::new(owner_resource, job_name);
        let Some(job) = self.jobs.get_mut(&key) else {
            return Ok(false);
        };
        if job.state == JobState::Cancelled {
            return Ok(false);
        }
        let idem = job
            .active_idempotency_key
            .clone()
            .unwrap_or_else(|| job.idempotency_key_for(job.occurrence_index));
        let attempt = job.current_attempt;
        job.cancel_requested = true;
        job.pending_catch_up.clear();
        job.state = JobState::Cancelled;
        job.active_dispatch_id = None;
        job.lease_expires_utc_ms = None;
        job.updated_at_utc_ms = now_utc_ms;
        job.last_error = Some(truncate_detail(reason));
        let snapshot = job.clone();

        self.pending_ops
            .push(SchedulerPersistenceOp::UpsertJob(Box::new(snapshot)));
        self.push_history(JobExecutionRecord {
            timestamp_utc_ms: now_utc_ms,
            owner_resource: owner_resource.to_owned(),
            job_name: job_name.to_owned(),
            idempotency_key: idem,
            attempt,
            outcome: ExecutionOutcome::Cancelled,
            detail: truncate_detail(reason),
        });
        Ok(true)
    }

    /// Permanently deletes all jobs owned by `owner_resource` (administrative purge).
    pub fn purge_resource_jobs(&mut self, owner_resource: &str, now_utc_ms: u64) -> usize {
        let keys: Vec<JobKey> = self
            .jobs
            .keys()
            .filter(|k| k.owner_resource == owner_resource)
            .cloned()
            .collect();
        let count = keys.len();
        for key in keys {
            if let Some(job) = self.jobs.remove(&key) {
                let idem = job
                    .active_idempotency_key
                    .clone()
                    .unwrap_or_else(|| job.idempotency_key_for(job.occurrence_index));
                self.pending_ops
                    .push(SchedulerPersistenceOp::DeleteJob(key.clone()));
                self.push_history(JobExecutionRecord {
                    timestamp_utc_ms: now_utc_ms,
                    owner_resource: key.owner_resource,
                    job_name: key.job_name,
                    idempotency_key: idem,
                    attempt: job.current_attempt,
                    outcome: ExecutionOutcome::OrphanPurged,
                    detail: "administrative resource purge".to_owned(),
                });
            }
        }
        count
    }

    /// Reconciles persisted jobs against currently installed resources on disk/catalog.
    ///
    /// - Jobs owned by resources absent from `installed_resources` are transitioned to `Orphaned`
    ///   (or purged immediately under `OrphanCleanupPolicy::PurgeImmediately`).
    /// - Jobs that remain `Orphaned` beyond `grace_ms` are permanently purged.
    /// - Jobs whose owning resource reappeared before grace expiry are restored to `Scheduled`.
    pub fn reconcile_installed_resources(
        &mut self,
        installed_resources: &BTreeSet<String>,
        policy: OrphanCleanupPolicy,
        now_utc_ms: u64,
    ) -> CleanupReport {
        let mut report = CleanupReport::default();
        let all_keys: Vec<JobKey> = self.jobs.keys().cloned().collect();

        for key in all_keys {
            let is_installed = installed_resources.contains(&key.owner_resource);
            if !is_installed {
                match policy {
                    OrphanCleanupPolicy::PurgeImmediately => {
                        if let Some(job) = self.jobs.remove(&key) {
                            let idem = job
                                .active_idempotency_key
                                .clone()
                                .unwrap_or_else(|| job.idempotency_key_for(job.occurrence_index));
                            self.metrics.total_orphans_purged =
                                self.metrics.total_orphans_purged.saturating_add(1);
                            self.pending_ops
                                .push(SchedulerPersistenceOp::DeleteJob(key.clone()));
                            self.push_history(JobExecutionRecord {
                                timestamp_utc_ms: now_utc_ms,
                                owner_resource: key.owner_resource.clone(),
                                job_name: key.job_name.clone(),
                                idempotency_key: idem,
                                attempt: job.current_attempt,
                                outcome: ExecutionOutcome::OrphanPurged,
                                detail: "owning resource removed (immediate purge)".to_owned(),
                            });
                            report.purged.push(key);
                        }
                    }
                    OrphanCleanupPolicy::GracePeriodThenPurge { grace_ms } => {
                        let should_purge = match self.jobs.get(&key) {
                            Some(j) if j.state == JobState::Orphaned => j
                                .orphaned_since_utc_ms
                                .is_some_and(|since| now_utc_ms >= since.saturating_add(grace_ms)),
                            Some(j) if j.state.is_terminal() => {
                                now_utc_ms >= j.updated_at_utc_ms.saturating_add(grace_ms)
                            }
                            _ => false,
                        };
                        if should_purge {
                            if let Some(job) = self.jobs.remove(&key) {
                                let idem =
                                    job.active_idempotency_key.clone().unwrap_or_else(|| {
                                        job.idempotency_key_for(job.occurrence_index)
                                    });
                                self.metrics.total_orphans_purged =
                                    self.metrics.total_orphans_purged.saturating_add(1);
                                self.pending_ops
                                    .push(SchedulerPersistenceOp::DeleteJob(key.clone()));
                                self.push_history(JobExecutionRecord {
                                    timestamp_utc_ms: now_utc_ms,
                                    owner_resource: key.owner_resource.clone(),
                                    job_name: key.job_name.clone(),
                                    idempotency_key: idem,
                                    attempt: job.current_attempt,
                                    outcome: ExecutionOutcome::OrphanPurged,
                                    detail: "owning resource removed past grace period".to_owned(),
                                });
                                report.purged.push(key);
                            }
                        } else if let Some(job) = self.jobs.get_mut(&key)
                            && !job.state.is_terminal()
                            && job.state != JobState::Orphaned
                        {
                            let idem = job
                                .active_idempotency_key
                                .clone()
                                .unwrap_or_else(|| job.idempotency_key_for(job.occurrence_index));
                            let attempt = job.current_attempt;
                            job.state = JobState::Orphaned;
                            job.active_dispatch_id = None;
                            job.lease_expires_utc_ms = None;
                            job.orphaned_since_utc_ms = Some(now_utc_ms);
                            job.updated_at_utc_ms = now_utc_ms;
                            let snapshot = job.clone();
                            self.pending_ops
                                .push(SchedulerPersistenceOp::UpsertJob(Box::new(snapshot)));
                            self.push_history(JobExecutionRecord {
                                timestamp_utc_ms: now_utc_ms,
                                owner_resource: key.owner_resource.clone(),
                                job_name: key.job_name.clone(),
                                idempotency_key: idem,
                                attempt,
                                outcome: ExecutionOutcome::Orphaned,
                                detail: "owning resource missing from catalog".to_owned(),
                            });
                            report.newly_orphaned.push(key);
                        }
                    }
                }
            } else if let Some(job) = self.jobs.get_mut(&key)
                && job.state == JobState::Orphaned
            {
                job.state = JobState::Scheduled;
                job.orphaned_since_utc_ms = None;
                job.updated_at_utc_ms = now_utc_ms;
                let snapshot = job.clone();
                self.pending_ops
                    .push(SchedulerPersistenceOp::UpsertJob(Box::new(snapshot)));
                report.restored.push(key);
            }
        }

        report
    }

    /// Recovers persisted jobs after a server restart:
    /// 1. Any job persisted as `Running` was interrupted mid-execution and is re-queued (within
    ///    its retry policy, preserving the **exact same `idempotency_key`**!) or dead-lettered.
    /// 2. Any `Scheduled` job whose deadline passed beyond `misfire_grace_ms` has its
    ///    `MissedExecutionPolicy` (`RunOnce`, `Skip`, or `CatchUpBounded`) applied deterministically.
    pub fn recover_after_restart(&mut self, now_utc_ms: u64) -> RecoveryReport {
        let mut report = RecoveryReport {
            loaded_jobs: self.jobs.len(),
            ..RecoveryReport::default()
        };
        let keys: Vec<JobKey> = self.jobs.keys().cloned().collect();

        for key in keys {
            let mut history_to_add: Vec<JobExecutionRecord> = Vec::new();
            let mut mutated = false;
            if let Some(job) = self.jobs.get_mut(&key) {
                match job.state {
                    JobState::Running => {
                        mutated = true;
                        let idem = job
                            .active_idempotency_key
                            .clone()
                            .unwrap_or_else(|| job.idempotency_key_for(job.occurrence_index));
                        let attempt = job.current_attempt;
                        job.active_dispatch_id = None;
                        job.lease_expires_utc_ms = None;
                        job.updated_at_utc_ms = now_utc_ms;
                        self.metrics.total_recovered_in_flight =
                            self.metrics.total_recovered_in_flight.saturating_add(1);

                        if job.cancel_requested {
                            job.state = JobState::Cancelled;
                            history_to_add.push(JobExecutionRecord {
                                timestamp_utc_ms: now_utc_ms,
                                owner_resource: key.owner_resource.clone(),
                                job_name: key.job_name.clone(),
                                idempotency_key: idem,
                                attempt,
                                outcome: ExecutionOutcome::Cancelled,
                                detail: "cancelled prior to restart".to_owned(),
                            });
                        } else if attempt <= job.retry_policy.max_retries {
                            let backoff = job.retry_policy.backoff_for_retry(attempt.max(1));
                            job.state = JobState::Scheduled;
                            job.next_run_utc_ms = now_utc_ms.saturating_add(backoff);
                            job.last_error = Some(
                                "interrupted by server restart; re-queued with same idempotency key"
                                    .to_owned(),
                            );
                            report.in_flight_requeued += 1;
                            self.metrics.total_retries =
                                self.metrics.total_retries.saturating_add(1);
                            history_to_add.push(JobExecutionRecord {
                                timestamp_utc_ms: now_utc_ms,
                                owner_resource: key.owner_resource.clone(),
                                job_name: key.job_name.clone(),
                                idempotency_key: idem,
                                attempt,
                                outcome: ExecutionOutcome::RestartRecovered,
                                detail: format!("re-queued with {backoff}ms backoff"),
                            });
                        } else {
                            job.total_failures = job.total_failures.saturating_add(1);
                            job.last_error = Some(
                                "interrupted by server restart and retry budget exhausted"
                                    .to_owned(),
                            );
                            report.in_flight_dead_lettered += 1;
                            self.metrics.total_failed = self.metrics.total_failed.saturating_add(1);
                            advance_after_exhausted_occurrence(job, now_utc_ms);
                            history_to_add.push(JobExecutionRecord {
                                timestamp_utc_ms: now_utc_ms,
                                owner_resource: key.owner_resource.clone(),
                                job_name: key.job_name.clone(),
                                idempotency_key: idem,
                                attempt,
                                outcome: ExecutionOutcome::FailedDeadLetter,
                                detail: "interrupted on restart; retry budget exhausted".to_owned(),
                            });
                        }
                    }
                    JobState::Scheduled if job.current_attempt == 0 => {
                        if let Some(missed) = apply_missed_policy_if_overdue(job, now_utc_ms) {
                            mutated = true;
                            report.missed_run_once_queued += missed.run_once_queued;
                            report.missed_skipped += missed.skipped_jobs;
                            report.catch_up_slots_queued += missed.catch_up_queued;
                            report.catch_up_overflow_dropped = report
                                .catch_up_overflow_dropped
                                .saturating_add(missed.overflow_dropped);
                            self.metrics.total_missed_skipped = self
                                .metrics
                                .total_missed_skipped
                                .saturating_add(missed.skipped_occurrences);
                            if let Some(rec) = missed.history_record {
                                history_to_add.push(rec);
                            }
                        }
                    }
                    _ => {}
                }
                if mutated {
                    let snapshot = job.clone();
                    self.pending_ops
                        .push(SchedulerPersistenceOp::UpsertJob(Box::new(snapshot)));
                }
            }
            for rec in history_to_add {
                self.push_history(rec);
            }
        }

        report
    }

    /// Evaluates expired leases and returns up to `max_dispatches` (capped at
    /// [`MAX_DUE_DISPATCHES_PER_TICK`]) due jobs whose owning resource is currently running.
    pub fn poll_due(
        &mut self,
        now_utc_ms: u64,
        running_resources: &BTreeSet<String>,
        max_dispatches: usize,
    ) -> Vec<DueJobDispatch> {
        let cap = max_dispatches.min(MAX_DUE_DISPATCHES_PER_TICK);
        if cap == 0 {
            return Vec::new();
        }

        // 1. Reclaim any timed-out in-flight leases first.
        let expired_keys: Vec<JobKey> = self
            .jobs
            .iter()
            .filter_map(|(k, j)| {
                (j.state == JobState::Running
                    && j.lease_expires_utc_ms.is_some_and(|exp| now_utc_ms >= exp))
                .then_some(k.clone())
            })
            .collect();
        for key in expired_keys {
            if let Some(did) = self.jobs.get(&key).and_then(|j| j.active_dispatch_id) {
                let _ = self.report_failure_internal(
                    did,
                    "execution lease timed out",
                    now_utc_ms,
                    true,
                );
            }
        }

        // 2. Collect due candidate keys sorted deterministically by (effective_due_ms, JobKey).
        //    Only treat `pending_catch_up` as immediately due when NOT awaiting a retry backoff
        //    (`current_attempt == 0`).
        let mut candidates: Vec<(u64, JobKey)> = self
            .jobs
            .iter()
            .filter_map(|(k, j)| {
                if j.state != JobState::Scheduled {
                    return None;
                }
                if !running_resources.contains(&k.owner_resource) {
                    return None;
                }
                let has_ready_catch_up = j.current_attempt == 0 && !j.pending_catch_up.is_empty();
                let due_now = has_ready_catch_up || j.next_run_utc_ms <= now_utc_ms;
                let sort_ts = if has_ready_catch_up {
                    j.pending_catch_up
                        .front()
                        .copied()
                        .unwrap_or(j.next_run_utc_ms)
                } else {
                    j.next_run_utc_ms
                };
                due_now.then_some((sort_ts, k.clone()))
            })
            .collect();
        candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        let mut dispatches = Vec::with_capacity(cap.min(candidates.len()));
        for (_, key) in candidates {
            if dispatches.len() >= cap {
                break;
            }
            let mut history_to_add = Vec::new();
            let mut produced: Option<DueJobDispatch> = None;
            let mut mutated = false;

            if let Some(job) = self.jobs.get_mut(&key) {
                // Apply missed-execution policy if a fresh (non-retry) job fell behind while stopped/paused.
                if job.current_attempt == 0
                    && job.pending_catch_up.is_empty()
                    && let Some(missed) = apply_missed_policy_if_overdue(job, now_utc_ms)
                {
                    mutated = true;
                    self.metrics.total_missed_skipped = self
                        .metrics
                        .total_missed_skipped
                        .saturating_add(missed.skipped_occurrences);
                    if let Some(rec) = missed.history_record {
                        history_to_add.push(rec);
                    }
                }

                // After applying missed-execution policy, the job might now be Skip-advanced into the future
                // or transitioned to MissedSkipped. Retries (`current_attempt > 0`) MUST strictly honor
                // `next_run_utc_ms` retry backoff even when `pending_catch_up` has remaining slots.
                let ready_catch_up = job.current_attempt == 0 && !job.pending_catch_up.is_empty();
                if job.state == JobState::Scheduled
                    && (ready_catch_up || job.next_run_utc_ms <= now_utc_ms)
                {
                    let is_retry = job.current_attempt > 0;
                    let is_catch_up = if is_retry {
                        false
                    } else if let Some(slot) = job.pending_catch_up.pop_front() {
                        job.current_slot_utc_ms = slot;
                        true
                    } else {
                        job.current_slot_utc_ms = job.next_run_utc_ms;
                        false
                    };

                    let dispatch_id = self.next_dispatch_id;
                    self.next_dispatch_id = self.next_dispatch_id.saturating_add(1);
                    let attempt = job.current_attempt.saturating_add(1);
                    let idempotency_key = if is_retry {
                        job.active_idempotency_key
                            .clone()
                            .unwrap_or_else(|| job.idempotency_key_for(job.occurrence_index))
                    } else {
                        job.idempotency_key_for(job.occurrence_index)
                    };
                    let lease_expires_utc_ms = now_utc_ms.saturating_add(job.execution_timeout_ms);

                    job.state = JobState::Running;
                    job.current_attempt = attempt;
                    job.active_dispatch_id = Some(dispatch_id);
                    job.lease_expires_utc_ms = Some(lease_expires_utc_ms);
                    job.active_idempotency_key = Some(idempotency_key.clone());
                    job.last_run_utc_ms = Some(now_utc_ms);
                    job.updated_at_utc_ms = now_utc_ms;
                    mutated = true;

                    self.metrics.total_dispatched = self.metrics.total_dispatched.saturating_add(1);
                    if is_catch_up {
                        self.metrics.total_catch_up_runs =
                            self.metrics.total_catch_up_runs.saturating_add(1);
                    }

                    produced = Some(DueJobDispatch {
                        dispatch_id,
                        key: job.key.clone(),
                        handler_event: job.handler_event.clone(),
                        idempotency_key,
                        generation: job.generation,
                        occurrence_index: job.occurrence_index,
                        attempt,
                        max_attempts: job.retry_policy.max_retries.saturating_add(1),
                        scheduled_utc_ms: job.current_slot_utc_ms,
                        dispatched_utc_ms: now_utc_ms,
                        lease_expires_utc_ms,
                        is_catch_up,
                        is_retry,
                        manual_ack: job.manual_ack,
                        payload: job.payload.clone(),
                    });
                }

                if mutated {
                    let snapshot = job.clone();
                    self.pending_ops
                        .push(SchedulerPersistenceOp::UpsertJob(Box::new(snapshot)));
                }
            }

            for rec in history_to_add {
                self.push_history(rec);
            }
            if let Some(d) = produced {
                dispatches.push(d);
            }
        }

        dispatches
    }

    /// Acknowledges successful completion of an in-flight dispatch.
    pub fn report_success(&mut self, dispatch_id: u64, now_utc_ms: u64) -> Result<(), ScriptError> {
        let Some(key) = self
            .jobs
            .iter()
            .find_map(|(k, j)| (j.active_dispatch_id == Some(dispatch_id)).then_some(k.clone()))
        else {
            return Err(ScriptError::InvalidPayload(format!(
                "unknown or stale persistent job dispatch_id {dispatch_id}"
            )));
        };

        let record = {
            let job = self.jobs.get_mut(&key).expect("key exists");
            let idem = job
                .active_idempotency_key
                .clone()
                .unwrap_or_else(|| job.idempotency_key_for(job.occurrence_index));
            let attempt = job.current_attempt;
            job.active_dispatch_id = None;
            job.lease_expires_utc_ms = None;
            job.current_attempt = 0;
            job.consecutive_occurrence_failures = 0;
            job.total_executions = job.total_executions.saturating_add(1);
            job.occurrence_index = job.occurrence_index.saturating_add(1);
            job.last_completed_utc_ms = Some(now_utc_ms);
            job.updated_at_utc_ms = now_utc_ms;
            job.last_error = None;

            if job.cancel_requested {
                job.state = JobState::Cancelled;
            } else {
                advance_after_completed_occurrence(job, now_utc_ms);
            }
            let snapshot = job.clone();
            self.pending_ops
                .push(SchedulerPersistenceOp::UpsertJob(Box::new(snapshot)));
            self.metrics.total_completed = self.metrics.total_completed.saturating_add(1);
            JobExecutionRecord {
                timestamp_utc_ms: now_utc_ms,
                owner_resource: key.owner_resource,
                job_name: key.job_name,
                idempotency_key: idem,
                attempt,
                outcome: ExecutionOutcome::Completed,
                detail: "ok".to_owned(),
            }
        };
        self.push_history(record);
        Ok(())
    }

    /// Reports a handler failure for an in-flight dispatch, scheduling a bounded retry with
    /// the **same `idempotency_key`** or dead-lettering once retries are exhausted.
    pub fn report_failure(
        &mut self,
        dispatch_id: u64,
        error_msg: &str,
        now_utc_ms: u64,
    ) -> Result<(), ScriptError> {
        self.report_failure_internal(dispatch_id, error_msg, now_utc_ms, false)
    }

    fn report_failure_internal(
        &mut self,
        dispatch_id: u64,
        error_msg: &str,
        now_utc_ms: u64,
        is_lease_timeout: bool,
    ) -> Result<(), ScriptError> {
        let Some(key) = self
            .jobs
            .iter()
            .find_map(|(k, j)| (j.active_dispatch_id == Some(dispatch_id)).then_some(k.clone()))
        else {
            return Err(ScriptError::InvalidPayload(format!(
                "unknown or stale persistent job dispatch_id {dispatch_id}"
            )));
        };

        let record = {
            let job = self.jobs.get_mut(&key).expect("key exists");
            let idem = job
                .active_idempotency_key
                .clone()
                .unwrap_or_else(|| job.idempotency_key_for(job.occurrence_index));
            let attempt = job.current_attempt;
            job.active_dispatch_id = None;
            job.lease_expires_utc_ms = None;
            job.total_failures = job.total_failures.saturating_add(1);
            job.updated_at_utc_ms = now_utc_ms;
            job.last_error = Some(truncate_detail(error_msg));
            self.metrics.total_failed = self.metrics.total_failed.saturating_add(1);

            let outcome = if job.cancel_requested {
                job.state = JobState::Cancelled;
                ExecutionOutcome::Cancelled
            } else if attempt <= job.retry_policy.max_retries {
                let backoff = job.retry_policy.backoff_for_retry(attempt);
                job.state = JobState::Scheduled;
                job.next_run_utc_ms = now_utc_ms.saturating_add(backoff);
                self.metrics.total_retries = self.metrics.total_retries.saturating_add(1);
                if is_lease_timeout {
                    ExecutionOutcome::LeaseExpiredRecovered
                } else {
                    ExecutionOutcome::FailedWillRetry
                }
            } else {
                advance_after_exhausted_occurrence(job, now_utc_ms);
                ExecutionOutcome::FailedDeadLetter
            };

            let snapshot = job.clone();
            self.pending_ops
                .push(SchedulerPersistenceOp::UpsertJob(Box::new(snapshot)));
            JobExecutionRecord {
                timestamp_utc_ms: now_utc_ms,
                owner_resource: key.owner_resource,
                job_name: key.job_name,
                idempotency_key: idem,
                attempt,
                outcome,
                detail: truncate_detail(error_msg),
            }
        };
        self.push_history(record);
        Ok(())
    }

    /// Produces a complete administrative inspection snapshot of all jobs, metrics, and history.
    pub fn inspect(&self) -> SchedulerInspectionSnapshot {
        let mut scheduled_jobs = 0usize;
        let mut running_jobs = 0usize;
        let mut orphaned_jobs = 0usize;
        let mut failed_jobs = 0usize;
        let mut cancelled_jobs = 0usize;
        let mut completed_jobs = 0usize;
        let mut missed_skipped_jobs = 0usize;
        let mut jobs = Vec::with_capacity(self.jobs.len());

        for job in self.jobs.values() {
            match job.state {
                JobState::Scheduled => scheduled_jobs += 1,
                JobState::Running => running_jobs += 1,
                JobState::Orphaned => orphaned_jobs += 1,
                JobState::Failed => failed_jobs += 1,
                JobState::Cancelled => cancelled_jobs += 1,
                JobState::Completed => completed_jobs += 1,
                JobState::MissedSkipped => missed_skipped_jobs += 1,
            }
            jobs.push(job.inspection_view());
        }

        SchedulerInspectionSnapshot {
            delivery_semantics: DELIVERY_SEMANTICS,
            total_jobs: self.jobs.len(),
            scheduled_jobs,
            running_jobs,
            orphaned_jobs,
            failed_jobs,
            cancelled_jobs,
            completed_jobs,
            missed_skipped_jobs,
            metrics: self.metrics.clone(),
            jobs,
            recent_history: self.history.iter().cloned().collect(),
        }
    }

    fn push_history(&mut self, record: JobExecutionRecord) {
        if self.history.len() >= MAX_HISTORY_ENTRIES {
            self.history.pop_front();
        }
        self.history.push_back(record.clone());
        self.pending_ops
            .push(SchedulerPersistenceOp::AppendHistory(record));
    }
}

struct MissedApplyResult {
    run_once_queued: usize,
    skipped_jobs: usize,
    catch_up_queued: usize,
    skipped_occurrences: u64,
    overflow_dropped: u64,
    history_record: Option<JobExecutionRecord>,
}

fn apply_missed_policy_if_overdue(
    job: &mut PersistentJob,
    now_utc_ms: u64,
) -> Option<MissedApplyResult> {
    if job.state != JobState::Scheduled {
        return None;
    }
    let grace_deadline = job.next_run_utc_ms.saturating_add(job.misfire_grace_ms);
    if now_utc_ms <= grace_deadline {
        return None;
    }

    match job.schedule {
        TaskSchedule::OneTime { .. } => match job.missed_policy {
            MissedExecutionPolicy::RunOnce | MissedExecutionPolicy::CatchUpBounded { .. } => {
                // Keep Scheduled with next_run_utc_ms <= now_utc_ms so it executes once immediately.
                job.updated_at_utc_ms = now_utc_ms;
                Some(MissedApplyResult {
                    run_once_queued: 1,
                    skipped_jobs: 0,
                    catch_up_queued: 0,
                    skipped_occurrences: 0,
                    overflow_dropped: 0,
                    history_record: None,
                })
            }
            MissedExecutionPolicy::Skip => {
                let idem = job.idempotency_key_for(job.occurrence_index);
                job.state = JobState::MissedSkipped;
                job.total_missed_skipped = job.total_missed_skipped.saturating_add(1);
                job.updated_at_utc_ms = now_utc_ms;
                Some(MissedApplyResult {
                    run_once_queued: 0,
                    skipped_jobs: 1,
                    catch_up_queued: 0,
                    skipped_occurrences: 1,
                    overflow_dropped: 0,
                    history_record: Some(JobExecutionRecord {
                        timestamp_utc_ms: now_utc_ms,
                        owner_resource: job.key.owner_resource.clone(),
                        job_name: job.key.job_name.clone(),
                        idempotency_key: idem,
                        attempt: 0,
                        outcome: ExecutionOutcome::MissedSkipped,
                        detail: "one-time deadline missed beyond grace window".to_owned(),
                    }),
                })
            }
        },
        TaskSchedule::Recurring {
            interval_ms,
            max_executions,
            ..
        } => {
            // Compute how many interval slots fell at or before `now_utc_ms`.
            let elapsed = now_utc_ms.saturating_sub(job.next_run_utc_ms);
            let total_overdue_slots = (elapsed / interval_ms).saturating_add(1);
            let next_future_slot = job
                .next_run_utc_ms
                .saturating_add(total_overdue_slots.saturating_mul(interval_ms));

            match job.missed_policy {
                MissedExecutionPolicy::Skip => {
                    let idem = job.idempotency_key_for(job.occurrence_index);
                    job.next_run_utc_ms = next_future_slot;
                    job.current_slot_utc_ms = next_future_slot;
                    job.total_missed_skipped =
                        job.total_missed_skipped.saturating_add(total_overdue_slots);
                    job.updated_at_utc_ms = now_utc_ms;
                    Some(MissedApplyResult {
                        run_once_queued: 0,
                        skipped_jobs: 1,
                        catch_up_queued: 0,
                        skipped_occurrences: total_overdue_slots,
                        overflow_dropped: 0,
                        history_record: Some(JobExecutionRecord {
                            timestamp_utc_ms: now_utc_ms,
                            owner_resource: job.key.owner_resource.clone(),
                            job_name: job.key.job_name.clone(),
                            idempotency_key: idem,
                            attempt: 0,
                            outcome: ExecutionOutcome::MissedSkipped,
                            detail: format!(
                                "skipped {total_overdue_slots} missed recurring occurrence(s)"
                            ),
                        }),
                    })
                }
                MissedExecutionPolicy::RunOnce => {
                    // Collapse N missed slots into 1 catch-up run (for the latest missed slot)
                    // and advance `next_run_utc_ms` strictly into the future.
                    let latest_missed_slot = next_future_slot.saturating_sub(interval_ms);
                    let skipped = total_overdue_slots.saturating_sub(1);
                    job.pending_catch_up.clear();
                    job.pending_catch_up.push_back(latest_missed_slot);
                    job.next_run_utc_ms = next_future_slot;
                    job.total_missed_skipped = job.total_missed_skipped.saturating_add(skipped);
                    job.updated_at_utc_ms = now_utc_ms;
                    Some(MissedApplyResult {
                        run_once_queued: 1,
                        skipped_jobs: 0,
                        catch_up_queued: 1,
                        skipped_occurrences: skipped,
                        overflow_dropped: 0,
                        history_record: None,
                    })
                }
                MissedExecutionPolicy::CatchUpBounded { max_catch_up } => {
                    let remaining_budget = max_executions
                        .map(|m| m.saturating_sub(job.total_executions))
                        .unwrap_or(u64::MAX);
                    let allowed = u64::from(max_catch_up)
                        .min(u64::from(MAX_CATCH_UP_RUNS))
                        .min(remaining_budget);
                    let to_run = total_overdue_slots.min(allowed);
                    let dropped = total_overdue_slots.saturating_sub(to_run);
                    // Replay the most recent `to_run` missed slots in chronological order.
                    job.pending_catch_up.clear();
                    let first_replayed = job
                        .next_run_utc_ms
                        .saturating_add(dropped.saturating_mul(interval_ms));
                    for i in 0..to_run {
                        job.pending_catch_up.push_back(
                            first_replayed.saturating_add(i.saturating_mul(interval_ms)),
                        );
                    }
                    job.next_run_utc_ms = next_future_slot;
                    job.total_missed_skipped = job.total_missed_skipped.saturating_add(dropped);
                    job.updated_at_utc_ms = now_utc_ms;
                    Some(MissedApplyResult {
                        run_once_queued: 0,
                        skipped_jobs: 0,
                        catch_up_queued: to_run as usize,
                        skipped_occurrences: dropped,
                        overflow_dropped: dropped,
                        history_record: if dropped > 0 {
                            Some(JobExecutionRecord {
                                timestamp_utc_ms: now_utc_ms,
                                owner_resource: job.key.owner_resource.clone(),
                                job_name: job.key.job_name.clone(),
                                idempotency_key: job.idempotency_key_for(job.occurrence_index),
                                attempt: 0,
                                outcome: ExecutionOutcome::MissedSkipped,
                                detail: format!(
                                    "catch_up_bounded queued {to_run} run(s) and dropped {dropped} excess missed slot(s)"
                                ),
                            })
                        } else {
                            None
                        },
                    })
                }
            }
        }
    }
}

fn next_recurring_slot_after(anchor_utc_ms: u64, interval_ms: u64, now_utc_ms: u64) -> u64 {
    if anchor_utc_ms > now_utc_ms {
        return anchor_utc_ms;
    }
    let steps = (now_utc_ms - anchor_utc_ms) / interval_ms + 1;
    anchor_utc_ms.saturating_add(steps.saturating_mul(interval_ms))
}

fn advance_after_completed_occurrence(job: &mut PersistentJob, now_utc_ms: u64) {
    match job.schedule {
        TaskSchedule::OneTime { .. } => {
            job.pending_catch_up.clear();
            job.state = JobState::Completed;
        }
        TaskSchedule::Recurring {
            interval_ms,
            first_run_utc_ms,
            max_executions,
        } => {
            if max_executions.is_some_and(|cap| job.total_executions >= cap) {
                job.pending_catch_up.clear();
                job.state = JobState::Completed;
                return;
            }
            job.state = JobState::Scheduled;
            // Always recompute the aligned recurring cadence slot once catch-up drains so any
            // earlier retry backoff never clobbers or delays regular recurring ticks.
            if job.pending_catch_up.is_empty() {
                let next = next_recurring_slot_after(first_run_utc_ms, interval_ms, now_utc_ms);
                job.next_run_utc_ms = next;
                job.current_slot_utc_ms = next;
            }
        }
    }
}

fn advance_after_exhausted_occurrence(job: &mut PersistentJob, now_utc_ms: u64) {
    job.current_attempt = 0;
    job.occurrence_index = job.occurrence_index.saturating_add(1);
    job.consecutive_occurrence_failures = job.consecutive_occurrence_failures.saturating_add(1);
    match job.schedule {
        TaskSchedule::OneTime { .. } => {
            job.pending_catch_up.clear();
            job.state = JobState::Failed;
        }
        TaskSchedule::Recurring {
            interval_ms,
            first_run_utc_ms,
            ..
        } => {
            if job.consecutive_occurrence_failures >= job.max_consecutive_occurrence_failures {
                job.pending_catch_up.clear();
                job.state = JobState::Failed;
            } else {
                job.state = JobState::Scheduled;
                if job.pending_catch_up.is_empty() {
                    let next = next_recurring_slot_after(first_run_utc_ms, interval_ms, now_utc_ms);
                    job.next_run_utc_ms = next;
                    job.current_slot_utc_ms = next;
                }
            }
        }
    }
}

/// Validates a persistent job identifier (`1..=64` ASCII `[a-zA-Z0-9_.:-]`, no `/`).
pub fn validate_job_name(name: &str) -> Result<(), ScriptError> {
    if name.is_empty() || name.len() > MAX_JOB_NAME_LEN {
        return Err(ScriptError::InvalidPayload(format!(
            "persistent job name '{name}' must be 1..={MAX_JOB_NAME_LEN} bytes"
        )));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
    {
        return Err(ScriptError::InvalidPayload(format!(
            "persistent job name '{name}' contains invalid characters (allowed: A-Z, a-z, 0-9, '_', '-', '.', ':')"
        )));
    }
    Ok(())
}

/// Reserved engine lifecycle and security hook names forbidden as persistent job handlers.
const RESERVED_LIFECYCLE_HOOKS: [&str; 14] = [
    "playerconnecting",
    "playerjoining",
    "playerdropped",
    "onresourcestart",
    "onresourcestop",
    "onclientresourcestart",
    "onclientresourcestop",
    "onentitycreating",
    "onweapondamage",
    "onsuspiciousaction",
    "entityenteredscope",
    "entityleftscope",
    "cta:resource_hot_reload",
    "cta:resource_stopped",
];

/// Validates the handler export/event name invoked when a persistent job fires.
pub fn validate_handler_event_name(name: &str) -> Result<(), ScriptError> {
    if name.is_empty() || name.len() > MAX_HANDLER_EVENT_LEN {
        return Err(ScriptError::InvalidPayload(format!(
            "persistent job handler_event '{name}' must be 1..={MAX_HANDLER_EVENT_LEN} bytes"
        )));
    }
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("__am:") || lower.starts_with("__americasm:") {
        return Err(ScriptError::SandboxViolation(format!(
            "persistent job handler_event '{name}' cannot target reserved system prefix"
        )));
    }
    if RESERVED_LIFECYCLE_HOOKS.contains(&lower.as_str()) {
        return Err(ScriptError::SandboxViolation(format!(
            "persistent job handler_event '{name}' cannot target reserved engine lifecycle hook"
        )));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-' | b'.' | b'/'))
    {
        return Err(ScriptError::InvalidPayload(format!(
            "persistent job handler_event '{name}' contains invalid characters"
        )));
    }
    Ok(())
}

fn truncate_detail(s: &str) -> String {
    if s.len() <= MAX_ERROR_LEN {
        return s.to_owned();
    }
    let mut end = MAX_ERROR_LEN;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

/// Returns current wall-clock UTC epoch milliseconds (never returns 0 on valid system clocks).
pub fn current_utc_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.as_millis() as u64).max(1))
        .unwrap_or(1)
}

/// Host-supplied bridge connecting server-side Lua/JS scripting runtimes to the restart-safe
/// persistent scheduled task service (`PersistentTaskService` / `SharedPersistentTaskService`).
///
/// Every method takes `owner_resource` from the calling VM's immutable identity so resources can
/// NEVER schedule, acknowledge, inspect, or cancel another resource's persistent tasks.
pub trait PersistentTaskBridge: Send + Sync {
    /// Authoritative UTC epoch milliseconds used by the scheduler (wall clock in production,
    /// deterministic clock in tests).
    fn now_utc_ms(&self) -> u64 {
        current_utc_ms()
    }

    /// Schedules or upserts a named persistent task owned by `req.owner_resource`.
    fn schedule_job(&self, req: ScheduleJobRequest) -> Result<PersistentJob, ScriptError>;

    /// Acknowledges (`ok == true`) or negatively acknowledges (`ok == false`) an active in-flight
    /// dispatch owned by `owner_resource`. Rejects cross-resource dispatch IDs with
    /// `ScriptError::PermissionDenied`.
    fn ack_job(
        &self,
        owner_resource: &str,
        dispatch_id: u64,
        ok: bool,
        error_msg: Option<&str>,
    ) -> Result<bool, ScriptError>;

    /// Cancels a named persistent job owned by `owner_resource`.
    fn cancel_job(
        &self,
        owner_resource: &str,
        job_name: &str,
        reason: &str,
    ) -> Result<bool, ScriptError>;

    /// Returns the inspection status view for a named persistent job owned by `owner_resource`.
    fn get_job(
        &self,
        owner_resource: &str,
        job_name: &str,
    ) -> Result<Option<JobInspectionView>, ScriptError>;

    /// Lists all persistent jobs owned by `owner_resource`.
    fn list_jobs(&self, owner_resource: &str) -> Result<Vec<JobInspectionView>, ScriptError>;

    /// Permanently removes all persistent jobs owned by `owner_resource` (used on transactional
    /// startup rollback so failed-to-start resources never leak persisted jobs).
    fn purge_resource_jobs(&self, owner_resource: &str) -> usize;
}

fn sv_as_u64(v: &ScriptValue, field: &str) -> Result<u64, ScriptError> {
    match v {
        ScriptValue::Int(n) if *n >= 0 => Ok(*n as u64),
        ScriptValue::Float(f) if f.is_finite() && *f >= 0.0 && f.fract() == 0.0 => Ok(*f as u64),
        _ => Err(ScriptError::InvalidPayload(format!(
            "persistent task field '{field}' must be a non-negative integer"
        ))),
    }
}

fn sv_as_u32(v: &ScriptValue, field: &str) -> Result<u32, ScriptError> {
    let raw = sv_as_u64(v, field)?;
    u32::try_from(raw).map_err(|_| {
        ScriptError::InvalidPayload(format!(
            "persistent task field '{field}' ({raw}) exceeds u32 range"
        ))
    })
}

fn sv_as_bool(v: &ScriptValue, field: &str) -> Result<bool, ScriptError> {
    match v {
        ScriptValue::Bool(b) => Ok(*b),
        _ => Err(ScriptError::InvalidPayload(format!(
            "persistent task field '{field}' must be a boolean"
        ))),
    }
}

fn parse_missed_policy_value(
    v: &ScriptValue,
    fallback_max_catch_up: Option<u32>,
) -> Result<MissedExecutionPolicy, ScriptError> {
    match v {
        ScriptValue::Str(s) => match s.trim().to_ascii_lowercase().as_str() {
            "run_once" | "runonce" => Ok(MissedExecutionPolicy::RunOnce),
            "skip" => Ok(MissedExecutionPolicy::Skip),
            "catch_up_bounded" | "catchup_bounded" | "catch_up" => {
                Ok(MissedExecutionPolicy::CatchUpBounded {
                    max_catch_up: fallback_max_catch_up.unwrap_or(4),
                })
            }
            other => Err(ScriptError::InvalidPayload(format!(
                "unknown missed_policy '{other}' (expected 'run_once', 'skip', or 'catch_up_bounded')"
            ))),
        },
        ScriptValue::Map(m) => {
            let kind = m
                .get("policy")
                .or_else(|| m.get("kind"))
                .and_then(|x| match x {
                    ScriptValue::Str(s) => Some(s.as_str()),
                    _ => None,
                })
                .ok_or_else(|| {
                    ScriptError::InvalidPayload(
                        "missed_policy table must contain string field 'policy' or 'kind'"
                            .to_owned(),
                    )
                })?;
            let max_cu = match m.get("max_catch_up") {
                Some(v) => Some(sv_as_u32(v, "missed_policy.max_catch_up")?),
                None => fallback_max_catch_up,
            };
            parse_missed_policy_value(&ScriptValue::Str(kind.to_owned()), max_cu)
        }
        _ => Err(ScriptError::InvalidPayload(
            "missed_policy must be a string ('run_once'|'skip'|'catch_up_bounded') or table"
                .to_owned(),
        )),
    }
}

/// Parses Lua/JS script arguments for `SchedulePersistentTask(job_name, schedule_spec, handler_export, payload, options)`
/// into a validated [`ScheduleJobRequest`] strictly scoped to `owner_resource`.
pub fn parse_schedule_job_request(
    owner_resource: &str,
    job_name: &str,
    schedule_spec: &ScriptValue,
    handler_export: &str,
    payload: ScriptValue,
    options: Option<&ScriptValue>,
    now_utc_ms: u64,
) -> Result<ScheduleJobRequest, ScriptError> {
    let ScriptValue::Map(sched_map) = schedule_spec else {
        return Err(ScriptError::InvalidPayload(
            "SchedulePersistentTask schedule_spec must be a table/object".to_owned(),
        ));
    };

    let explicit_kind = match sched_map.get("kind").or_else(|| sched_map.get("type")) {
        Some(ScriptValue::Str(s)) => Some(s.trim().to_ascii_lowercase()),
        Some(_) => {
            return Err(ScriptError::InvalidPayload(
                "schedule_spec.kind must be a string ('one_time' or 'recurring')".to_owned(),
            ));
        }
        None => None,
    };

    let has_interval = sched_map.contains_key("interval_ms");
    let schedule = match explicit_kind.as_deref() {
        Some("recurring") | Some("interval") => {
            let interval_ms = sched_map
                .get("interval_ms")
                .ok_or_else(|| {
                    ScriptError::InvalidPayload(
                        "recurring schedule_spec requires integer 'interval_ms'".to_owned(),
                    )
                })
                .and_then(|v| sv_as_u64(v, "schedule.interval_ms"))?;
            let first_run_utc_ms = if let Some(v) = sched_map
                .get("first_run_utc_ms")
                .or_else(|| sched_map.get("run_at_utc_ms"))
            {
                sv_as_u64(v, "schedule.first_run_utc_ms")?
            } else if let Some(v) = sched_map.get("delay_ms") {
                now_utc_ms.saturating_add(sv_as_u64(v, "schedule.delay_ms")?)
            } else {
                now_utc_ms.saturating_add(interval_ms)
            };
            let max_executions = match sched_map.get("max_executions") {
                Some(ScriptValue::Null) | None => None,
                Some(v) => Some(sv_as_u64(v, "schedule.max_executions")?),
            };
            TaskSchedule::Recurring {
                interval_ms,
                first_run_utc_ms,
                max_executions,
            }
        }
        Some("one_time") | Some("onetime") | Some("once") => {
            let run_at_utc_ms = if let Some(v) = sched_map.get("run_at_utc_ms") {
                sv_as_u64(v, "schedule.run_at_utc_ms")?
            } else if let Some(v) = sched_map.get("delay_ms") {
                now_utc_ms.saturating_add(sv_as_u64(v, "schedule.delay_ms")?)
            } else {
                return Err(ScriptError::InvalidPayload(
                    "one_time schedule_spec requires 'run_at_utc_ms' or 'delay_ms'".to_owned(),
                ));
            };
            TaskSchedule::OneTime { run_at_utc_ms }
        }
        Some(other) => {
            return Err(ScriptError::InvalidPayload(format!(
                "unknown schedule_spec.kind '{other}' (expected 'one_time' or 'recurring')"
            )));
        }
        None if has_interval => {
            let interval_ms = sv_as_u64(
                sched_map.get("interval_ms").expect("checked"),
                "schedule.interval_ms",
            )?;
            let first_run_utc_ms = if let Some(v) = sched_map
                .get("first_run_utc_ms")
                .or_else(|| sched_map.get("run_at_utc_ms"))
            {
                sv_as_u64(v, "schedule.first_run_utc_ms")?
            } else if let Some(v) = sched_map.get("delay_ms") {
                now_utc_ms.saturating_add(sv_as_u64(v, "schedule.delay_ms")?)
            } else {
                now_utc_ms.saturating_add(interval_ms)
            };
            let max_executions = match sched_map.get("max_executions") {
                Some(ScriptValue::Null) | None => None,
                Some(v) => Some(sv_as_u64(v, "schedule.max_executions")?),
            };
            TaskSchedule::Recurring {
                interval_ms,
                first_run_utc_ms,
                max_executions,
            }
        }
        None => {
            let run_at_utc_ms = if let Some(v) = sched_map.get("run_at_utc_ms") {
                sv_as_u64(v, "schedule.run_at_utc_ms")?
            } else if let Some(v) = sched_map.get("delay_ms") {
                now_utc_ms.saturating_add(sv_as_u64(v, "schedule.delay_ms")?)
            } else {
                return Err(ScriptError::InvalidPayload(
                    "schedule_spec must specify 'run_at_utc_ms', 'delay_ms', or 'interval_ms'"
                        .to_owned(),
                ));
            };
            TaskSchedule::OneTime { run_at_utc_ms }
        }
    };

    let mut req = ScheduleJobRequest::new(owner_resource, job_name, handler_export, schedule);
    req.payload = payload;

    let opts_map = match options {
        None | Some(ScriptValue::Null) => None,
        Some(ScriptValue::Map(m)) => Some(m),
        Some(_) => {
            return Err(ScriptError::InvalidPayload(
                "SchedulePersistentTask options must be a table/object or nil".to_owned(),
            ));
        }
    };

    // Allow common policy fields either inside `options` or directly on `schedule_spec`.
    let lookup = |k: &str| opts_map.and_then(|m| m.get(k)).or_else(|| sched_map.get(k));

    let max_catch_up_opt = match lookup("max_catch_up") {
        Some(v) if !matches!(v, ScriptValue::Null) => Some(sv_as_u32(v, "max_catch_up")?),
        _ => None,
    };
    if let Some(mp) = lookup("missed_policy").filter(|v| !matches!(v, ScriptValue::Null)) {
        req.missed_policy = parse_missed_policy_value(mp, max_catch_up_opt)?;
    }

    if let Some(v) = lookup("max_retries").filter(|v| !matches!(v, ScriptValue::Null)) {
        req.retry_policy.max_retries = sv_as_u32(v, "max_retries")?;
    }
    if let Some(v) = lookup("base_backoff_ms").filter(|v| !matches!(v, ScriptValue::Null)) {
        req.retry_policy.base_backoff_ms = sv_as_u64(v, "base_backoff_ms")?;
    }
    if let Some(v) = lookup("max_backoff_ms").filter(|v| !matches!(v, ScriptValue::Null)) {
        req.retry_policy.max_backoff_ms = sv_as_u64(v, "max_backoff_ms")?;
    }
    if let Some(ScriptValue::Map(rm)) = lookup("retry_policy") {
        if let Some(v) = rm.get("max_retries") {
            req.retry_policy.max_retries = sv_as_u32(v, "retry_policy.max_retries")?;
        }
        if let Some(v) = rm.get("base_backoff_ms") {
            req.retry_policy.base_backoff_ms = sv_as_u64(v, "retry_policy.base_backoff_ms")?;
        }
        if let Some(v) = rm.get("max_backoff_ms") {
            req.retry_policy.max_backoff_ms = sv_as_u64(v, "retry_policy.max_backoff_ms")?;
        }
    }
    if req.retry_policy.max_backoff_ms < req.retry_policy.base_backoff_ms {
        req.retry_policy.max_backoff_ms = req.retry_policy.base_backoff_ms;
    }

    if let Some(v) = lookup("execution_timeout_ms").filter(|v| !matches!(v, ScriptValue::Null)) {
        req.execution_timeout_ms = sv_as_u64(v, "execution_timeout_ms")?;
    }
    if let Some(v) = lookup("misfire_grace_ms").filter(|v| !matches!(v, ScriptValue::Null)) {
        req.misfire_grace_ms = sv_as_u64(v, "misfire_grace_ms")?;
    }
    if let Some(v) =
        lookup("max_consecutive_occurrence_failures").filter(|v| !matches!(v, ScriptValue::Null))
    {
        req.max_consecutive_occurrence_failures =
            sv_as_u32(v, "max_consecutive_occurrence_failures")?;
    }
    if let Some(v) = lookup("manual_ack").filter(|v| !matches!(v, ScriptValue::Null)) {
        req.manual_ack = sv_as_bool(v, "manual_ack")?;
    }
    if let Some(v) = lookup("upsert_mode").filter(|v| !matches!(v, ScriptValue::Null)) {
        match v {
            ScriptValue::Str(s) => match s.trim().to_ascii_lowercase().as_str() {
                "replace" => req.upsert_mode = UpsertMode::Replace,
                "reject_if_active" | "rejectifactive" => {
                    req.upsert_mode = UpsertMode::RejectIfActive;
                }
                other => {
                    return Err(ScriptError::InvalidPayload(format!(
                        "unknown upsert_mode '{other}' (expected 'replace' or 'reject_if_active')"
                    )));
                }
            },
            _ => {
                return Err(ScriptError::InvalidPayload(
                    "upsert_mode must be a string ('replace' or 'reject_if_active')".to_owned(),
                ));
            }
        }
    }

    req.validate()?;
    Ok(req)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn one_time_job_preserves_stable_idempotency_key_across_retries_and_restart() {
        let mut sched = PersistentScheduler::new();
        let mut req = ScheduleJobRequest::new(
            "economy",
            "auction.close.42",
            "economy:close_auction",
            TaskSchedule::OneTime {
                run_at_utc_ms: 100_000,
            },
        );
        req.retry_policy = RetryPolicy {
            max_retries: 2,
            base_backoff_ms: 5_000,
            max_backoff_ms: 20_000,
        };
        sched.schedule_job(req, 90_000).expect("schedule");

        let active = running(&["economy"]);
        assert!(sched.poll_due(99_999, &active, 8).is_empty());

        let due = sched.poll_due(100_000, &active, 8);
        assert_eq!(due.len(), 1);
        let first_key = due[0].idempotency_key.clone();
        assert_eq!(due[0].attempt, 1);
        assert!(!due[0].is_retry);

        // Fail attempt #1 -> schedules retry with 5_000ms backoff & SAME idempotency key.
        sched
            .report_failure(due[0].dispatch_id, "transient db lock", 100_100)
            .expect("report failure");
        assert!(sched.poll_due(105_099, &active, 8).is_empty());

        let retry = sched.poll_due(105_100, &active, 8);
        assert_eq!(retry.len(), 1);
        assert_eq!(retry[0].attempt, 2);
        assert!(retry[0].is_retry);
        assert_eq!(retry[0].idempotency_key, first_key);

        // Simulate crash WHILE attempt #2 is Running!
        let persisted_jobs: Vec<PersistentJob> = sched.jobs.values().cloned().collect();
        let (mut recovered, report) =
            PersistentScheduler::from_persisted(persisted_jobs, vec![], 110_000);
        assert_eq!(report.in_flight_requeued, 1);

        // Backoff for attempt #2 is 5_000 * 2 = 10_000ms -> due at 120_000 with SAME idempotency key!
        assert!(recovered.poll_due(119_999, &active, 8).is_empty());
        let after_crash = recovered.poll_due(120_000, &active, 8);
        assert_eq!(after_crash.len(), 1);
        assert_eq!(after_crash[0].attempt, 3);
        assert_eq!(after_crash[0].idempotency_key, first_key);

        recovered
            .report_success(after_crash[0].dispatch_id, 120_050)
            .expect("complete");
        assert_eq!(
            recovered
                .get(&JobKey::new("economy", "auction.close.42"))
                .unwrap()
                .state,
            JobState::Completed
        );
    }

    #[test]
    fn missed_execution_policies_run_once_skip_and_catch_up_bounded() {
        let active = running(&["jobs"]);

        // 1. RunOnce: 10 missed slots collapse to 1 run, then advance to future.
        let mut s1 = PersistentScheduler::new();
        let mut r1 = ScheduleJobRequest::new(
            "jobs",
            "payday",
            "jobs:payday",
            TaskSchedule::Recurring {
                interval_ms: 60_000,
                first_run_utc_ms: 60_000,
                max_executions: None,
            },
        );
        r1.missed_policy = MissedExecutionPolicy::RunOnce;
        s1.schedule_job(r1, 0).unwrap();
        let persisted: Vec<_> = s1.jobs.values().cloned().collect();
        let (mut s1_rec, rep1) = PersistentScheduler::from_persisted(persisted, vec![], 660_000);
        assert_eq!(rep1.missed_run_once_queued, 1);
        let d1 = s1_rec.poll_due(660_000, &active, 8);
        assert_eq!(d1.len(), 1);
        assert!(d1[0].is_catch_up);
        s1_rec.report_success(d1[0].dispatch_id, 660_050).unwrap();
        assert!(s1_rec.poll_due(660_100, &active, 8).is_empty());
        assert_eq!(
            s1_rec
                .get(&JobKey::new("jobs", "payday"))
                .unwrap()
                .next_run_utc_ms,
            720_000
        );

        // 2. Skip: 10 missed slots are skipped entirely, advancing next run strictly into future.
        let mut s2 = PersistentScheduler::new();
        let mut r2 = ScheduleJobRequest::new(
            "jobs",
            "weather_sync",
            "jobs:weather",
            TaskSchedule::Recurring {
                interval_ms: 60_000,
                first_run_utc_ms: 60_000,
                max_executions: None,
            },
        );
        r2.missed_policy = MissedExecutionPolicy::Skip;
        s2.schedule_job(r2, 0).unwrap();
        let persisted2: Vec<_> = s2.jobs.values().cloned().collect();
        let (mut s2_rec, rep2) = PersistentScheduler::from_persisted(persisted2, vec![], 660_000);
        assert_eq!(rep2.missed_skipped, 1);
        assert!(s2_rec.poll_due(660_000, &active, 8).is_empty());
        assert_eq!(
            s2_rec
                .get(&JobKey::new("jobs", "weather_sync"))
                .unwrap()
                .next_run_utc_ms,
            720_000
        );

        // 3. CatchUpBounded { max_catch_up: 3 }: 10 missed slots replay only 3 with unique keys!
        let mut s3 = PersistentScheduler::new();
        let mut r3 = ScheduleJobRequest::new(
            "jobs",
            "interest",
            "jobs:interest",
            TaskSchedule::Recurring {
                interval_ms: 60_000,
                first_run_utc_ms: 60_000,
                max_executions: None,
            },
        );
        r3.missed_policy = MissedExecutionPolicy::CatchUpBounded { max_catch_up: 3 };
        s3.schedule_job(r3, 0).unwrap();
        let persisted3: Vec<_> = s3.jobs.values().cloned().collect();
        let (mut s3_rec, rep3) = PersistentScheduler::from_persisted(persisted3, vec![], 660_000);
        assert_eq!(rep3.catch_up_slots_queued, 3);
        assert_eq!(rep3.catch_up_overflow_dropped, 8);
        let mut keys = BTreeSet::new();
        for step in 0..3 {
            let d = s3_rec.poll_due(660_000 + step * 10, &active, 8);
            assert_eq!(d.len(), 1);
            assert!(keys.insert(d[0].idempotency_key.clone()));
            s3_rec
                .report_success(d[0].dispatch_id, 660_005 + step * 10)
                .unwrap();
        }
        assert_eq!(keys.len(), 3);
        assert!(s3_rec.poll_due(660_100, &active, 8).is_empty());
    }

    #[test]
    fn orphan_cleanup_and_restoration_for_removed_resources() {
        let mut sched = PersistentScheduler::new();
        sched
            .schedule_job(
                ScheduleJobRequest::new(
                    "old-mod",
                    "daily",
                    "old:daily",
                    TaskSchedule::Recurring {
                        interval_ms: 60_000,
                        first_run_utc_ms: 60_000,
                        max_executions: None,
                    },
                ),
                1_000,
            )
            .unwrap();

        let policy = OrphanCleanupPolicy::GracePeriodThenPurge { grace_ms: 10_000 };
        let rep = sched.reconcile_installed_resources(&BTreeSet::new(), policy, 2_000);
        assert_eq!(rep.newly_orphaned.len(), 1);
        assert_eq!(
            sched.get(&JobKey::new("old-mod", "daily")).unwrap().state,
            JobState::Orphaned
        );

        // Resource returns before grace period expires -> automatically restored!
        let rep2 = sched.reconcile_installed_resources(&running(&["old-mod"]), policy, 8_000);
        assert_eq!(rep2.restored.len(), 1);
        assert_eq!(
            sched.get(&JobKey::new("old-mod", "daily")).unwrap().state,
            JobState::Scheduled
        );

        // Removed again and grace period expires -> permanently purged!
        let _ = sched.reconcile_installed_resources(&BTreeSet::new(), policy, 10_000);
        let rep3 = sched.reconcile_installed_resources(&BTreeSet::new(), policy, 20_000);
        assert_eq!(rep3.purged.len(), 1);
        assert!(sched.is_empty());
    }

    #[test]
    fn catch_up_retry_honors_backoff_and_preserves_recurring_cadence_and_missed_skipped_inspect() {
        let active = running(&["jobs"]);

        // 1. CatchUpBounded(3) with 10s interval and 25s retry backoff:
        //    When catch-up slot 1 of 3 fails, attempt 2 MUST wait the full 25s backoff,
        //    and once all 3 catch-up slots finish, next_run_utc_ms aligns cleanly to the 10s cadence!
        let mut sched = PersistentScheduler::new();
        let mut req = ScheduleJobRequest::new(
            "jobs",
            "billing",
            "runBilling",
            TaskSchedule::Recurring {
                interval_ms: 10_000,
                first_run_utc_ms: 10_000,
                max_executions: None,
            },
        );
        req.missed_policy = MissedExecutionPolicy::CatchUpBounded { max_catch_up: 3 };
        req.retry_policy = RetryPolicy {
            max_retries: 2,
            base_backoff_ms: 25_000,
            max_backoff_ms: 60_000,
        };
        sched.schedule_job(req, 0).unwrap();

        let persisted: Vec<_> = sched.jobs.values().cloned().collect();
        let (mut rec, rep) = PersistentScheduler::from_persisted(persisted, vec![], 105_000);
        assert_eq!(rep.catch_up_slots_queued, 3);

        // Slot 1 dispatches at t=105_000 and fails at t=105_050 -> backoff until 130_050.
        let d1 = rec.poll_due(105_000, &active, 8);
        assert_eq!(d1.len(), 1);
        let slot1_key = d1[0].idempotency_key.clone();
        rec.report_failure(d1[0].dispatch_id, "transient error", 105_050)
            .unwrap();

        // Must NOT fire immediately on subsequent ticks even though 2 catch-up slots remain queued!
        assert!(rec.poll_due(105_100, &active, 8).is_empty());
        assert!(rec.poll_due(130_049, &active, 8).is_empty());

        // Fires strictly at t=130_050 with SAME idempotency key and attempt=2.
        let d1_retry = rec.poll_due(130_050, &active, 8);
        assert_eq!(d1_retry.len(), 1);
        assert_eq!(d1_retry[0].attempt, 2);
        assert!(d1_retry[0].is_retry);
        assert_eq!(d1_retry[0].idempotency_key, slot1_key);
        rec.report_success(d1_retry[0].dispatch_id, 130_060)
            .unwrap();

        // Remaining 2 catch-up slots execute cleanly at t=130_100 and t=130_200.
        let d2 = rec.poll_due(130_100, &active, 8);
        assert_eq!(d2.len(), 1);
        assert!(d2[0].is_catch_up);
        rec.report_success(d2[0].dispatch_id, 130_110).unwrap();

        let d3 = rec.poll_due(130_200, &active, 8);
        assert_eq!(d3.len(), 1);
        assert!(d3[0].is_catch_up);
        rec.report_success(d3[0].dispatch_id, 130_210).unwrap();

        // Next regular recurring slot is aligned strictly to anchor=10_000 + k*10_000 = 140_000!
        let job = rec.get(&JobKey::new("jobs", "billing")).unwrap();
        assert_eq!(job.next_run_utc_ms, 140_000);
        assert!(rec.poll_due(139_999, &active, 8).is_empty());

        // 2. Verify OneTime MissedSkipped is reported in `missed_skipped_jobs`, NOT `completed_jobs`!
        let mut s_skip = PersistentScheduler::new();
        let mut r_skip = ScheduleJobRequest::new(
            "jobs",
            "expired_once",
            "runOnce",
            TaskSchedule::OneTime {
                run_at_utc_ms: 10_000,
            },
        );
        r_skip.missed_policy = MissedExecutionPolicy::Skip;
        s_skip.schedule_job(r_skip, 0).unwrap();
        let p_skip: Vec<_> = s_skip.jobs.values().cloned().collect();
        let (rec_skip, _) = PersistentScheduler::from_persisted(p_skip, vec![], 50_000);
        let snap = rec_skip.inspect();
        assert_eq!(snap.missed_skipped_jobs, 1);
        assert_eq!(snap.completed_jobs, 0);
        let json = snap.to_json().unwrap();
        assert!(json.contains("\"missed_skipped_jobs\":1"));
    }
}
