//! Off-tick crash-safe SQLite WAL persistence store for restart-safe persistent scheduled tasks
//! (F13) and high-level [`PersistentTaskService`].
//!
//! # Concurrency & Performance Guarantees
//! - All tick-thread mutations enqueue onto a bounded `mpsc::sync_channel`
//!   ([`TASK_STORE_QUEUE_CAPACITY`]) using non-blocking `try_send` — the 30 Hz simulation loop
//!   NEVER stalls on SQLite disk I/O.
//! - Consecutive write operations are coalesced into WAL transactions (`MAX_STORE_WRITE_BATCH`).
//! - Ephemeral scripting timers (`CreateThread`, `Wait`, `SetTimeout`) do NOT touch this store.
//!
//! # Delivery Semantics
//! Explicitly enforces **at-least-once delivery with stable deterministic idempotency keys**
//! (`DELIVERY_SEMANTICS`). Never falsely promises exactly-once execution.

use std::collections::{BTreeSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use americasm_scripting::{
    CleanupReport, DueJobDispatch, ExecutionOutcome, JobExecutionRecord, JobInspectionView, JobKey,
    JobState, MAX_DUE_DISPATCHES_PER_TICK, MissedExecutionPolicy, OrphanCleanupPolicy,
    PersistentJob, PersistentScheduler, PersistentTaskBridge, RecoveryReport, RetryPolicy,
    ScheduleJobRequest, SchedulerInspectionSnapshot, SchedulerPersistenceOp, ScriptError,
    ScriptValue, TaskSchedule, current_utc_ms, decode_script_value, encode_script_value,
};
use rusqlite::{Connection, TransactionBehavior, params};

use crate::resource_mgr::ResourceManager;

/// Bounded capacity of the off-tick SQLite persistence channel (backpressures instead of OOM).
pub const TASK_STORE_QUEUE_CAPACITY: usize = 1_024;

/// Maximum consecutive write operations coalesced into one SQLite WAL transaction.
const MAX_STORE_WRITE_BATCH: usize = 64;

/// Maximum retained audit history rows in `persistent_task_history`.
pub const MAX_PERSISTED_HISTORY_ROWS: usize = 1_024;

/// Timeout for explicit `flush()` / `shutdown()` WAL synchronization.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

enum StoreCmd {
    Op(SchedulerPersistenceOp),
    Flush(mpsc::SyncSender<Result<(), String>>),
    Shutdown(mpsc::SyncSender<Result<(), String>>),
}

/// Non-blocking persistence worker telemetry counters.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TaskStoreStats {
    pub ops_enqueued: u64,
    pub ops_committed: u64,
    pub queue_drops: u64,
    pub write_errors: u64,
}

/// Snapshot of persisted jobs and audit history loaded from SQLite on server startup.
#[derive(Clone, Debug, Default)]
pub struct LoadedTaskSnapshot {
    pub jobs: Vec<PersistentJob>,
    pub history: Vec<JobExecutionRecord>,
}

/// Crash-safe SQLite WAL persistence worker for persistent scheduled tasks.
pub struct TaskSchedulerStore {
    tx: mpsc::SyncSender<StoreCmd>,
    worker: Option<JoinHandle<()>>,
    ops_enqueued: Arc<AtomicU64>,
    ops_committed: Arc<AtomicU64>,
    queue_drops: Arc<AtomicU64>,
    write_errors: Arc<AtomicU64>,
}

impl TaskSchedulerStore {
    /// Opens (or creates) a SQLite WAL database at `path`, initializes the persistent task schema,
    /// loads all existing jobs & recent history, and spawns the bounded non-blocking write worker.
    pub fn open(path: &Path) -> Result<(Self, LoadedTaskSnapshot), String> {
        if path != Path::new(":memory:")
            && let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create task store dir: {e}"))?;
        }
        let conn = open_task_db_connection(path)?;
        init_task_schema(&conn)?;
        let snapshot = load_task_snapshot(&conn)?;

        let (tx, rx) = mpsc::sync_channel::<StoreCmd>(TASK_STORE_QUEUE_CAPACITY);
        let ops_enqueued = Arc::new(AtomicU64::new(0));
        let ops_committed = Arc::new(AtomicU64::new(0));
        let queue_drops = Arc::new(AtomicU64::new(0));
        let write_errors = Arc::new(AtomicU64::new(0));

        let committed_bg = Arc::clone(&ops_committed);
        let errors_bg = Arc::clone(&write_errors);

        let worker = thread::Builder::new()
            .name("am-task-scheduler-db".to_owned())
            .spawn(move || {
                run_worker_loop(conn, rx, committed_bg, errors_bg);
            })
            .map_err(|e| format!("failed to spawn task scheduler db worker: {e}"))?;

        Ok((
            Self {
                tx,
                worker: Some(worker),
                ops_enqueued,
                ops_committed,
                queue_drops,
                write_errors,
            },
            snapshot,
        ))
    }

    /// Enqueues persistence operations **without blocking** the caller.
    ///
    /// If the bounded channel is full, increments `queue_drops` instead of stalling the tick loop.
    pub fn enqueue_ops(&self, ops: Vec<SchedulerPersistenceOp>) {
        for op in ops {
            match self.tx.try_send(StoreCmd::Op(op)) {
                Ok(()) => {
                    self.ops_enqueued.fetch_add(1, Ordering::Relaxed);
                }
                Err(_) => {
                    self.queue_drops.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    /// Enqueues persistence operations synchronously with bounded backpressure (used during
    /// server startup recovery where dropping recovery mutations is unacceptable).
    pub fn enqueue_ops_blocking(&self, ops: Vec<SchedulerPersistenceOp>) -> Result<(), String> {
        for op in ops {
            send_with_timeout(&self.tx, StoreCmd::Op(op), FLUSH_TIMEOUT)
                .map_err(|e| format!("task store blocking enqueue failed: {e}"))?;
            self.ops_enqueued.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Waits for all previously enqueued operations to commit to SQLite WAL.
    pub fn flush(&self) -> Result<(), String> {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        send_with_timeout(&self.tx, StoreCmd::Flush(ack_tx), FLUSH_TIMEOUT)
            .map_err(|e| format!("task store flush enqueue failed: {e}"))?;
        ack_rx
            .recv_timeout(FLUSH_TIMEOUT)
            .map_err(|e| format!("task store flush timed out: {e}"))?
    }

    pub fn stats(&self) -> TaskStoreStats {
        TaskStoreStats {
            ops_enqueued: self.ops_enqueued.load(Ordering::Relaxed),
            ops_committed: self.ops_committed.load(Ordering::Relaxed),
            queue_drops: self.queue_drops.load(Ordering::Relaxed),
            write_errors: self.write_errors.load(Ordering::Relaxed),
        }
    }

    /// Flushes pending writes, checkpoints SQLite WAL, and joins the worker thread cleanly.
    pub fn shutdown(mut self) -> Result<(), String> {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let send_res = send_with_timeout(&self.tx, StoreCmd::Shutdown(ack_tx), FLUSH_TIMEOUT);
        let flush_res = if send_res.is_ok() {
            ack_rx
                .recv_timeout(FLUSH_TIMEOUT)
                .unwrap_or_else(|e| Err(format!("task store shutdown timed out: {e}")))
        } else {
            Ok(())
        };
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        flush_res
    }
}

impl Drop for TaskSchedulerStore {
    fn drop(&mut self) {
        if let Some(handle) = self.worker.take() {
            let (ack_tx, ack_rx) = mpsc::sync_channel(1);
            if send_with_timeout(&self.tx, StoreCmd::Shutdown(ack_tx), Duration::from_secs(2))
                .is_ok()
            {
                let _ = ack_rx.recv_timeout(Duration::from_secs(2));
            }
            let _ = handle.join();
        }
    }
}

fn send_with_timeout(
    tx: &mpsc::SyncSender<StoreCmd>,
    mut cmd: StoreCmd,
    timeout: Duration,
) -> Result<(), &'static str> {
    let deadline = Instant::now() + timeout;
    loop {
        match tx.try_send(cmd) {
            Ok(()) => return Ok(()),
            Err(mpsc::TrySendError::Disconnected(_)) => return Err("worker disconnected"),
            Err(mpsc::TrySendError::Full(returned)) => {
                if Instant::now() >= deadline {
                    return Err("channel full timeout");
                }
                cmd = returned;
                thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

/// Outcome of executing one due persistent job against a [`ResourceManager`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskExecutionResult {
    pub dispatch_id: u64,
    pub key: JobKey,
    pub idempotency_key: String,
    pub attempt: u32,
    pub succeeded: bool,
    pub error: Option<String>,
}

/// Integrated server service pairing [`PersistentScheduler`] with optional crash-safe
/// [`TaskSchedulerStore`] persistence and [`ResourceManager`] dispatch.
pub struct PersistentTaskService {
    scheduler: PersistentScheduler,
    store: Option<TaskSchedulerStore>,
}

impl PersistentTaskService {
    /// Creates an in-memory service (useful for isolated unit tests).
    pub fn new_in_memory() -> Self {
        Self {
            scheduler: PersistentScheduler::new(),
            store: None,
        }
    }

    /// Opens a SQLite WAL-backed persistent task service, loads persisted tasks, and runs
    /// restart recovery immediately (re-queuing any interrupted `Running` jobs with their exact
    /// original idempotency keys and applying missed-execution policies).
    pub fn open(db_path: &Path, now_utc_ms: u64) -> Result<(Self, RecoveryReport), String> {
        let (store, snapshot) = TaskSchedulerStore::open(db_path)?;
        let (mut scheduler, report) =
            PersistentScheduler::from_persisted(snapshot.jobs, snapshot.history, now_utc_ms);
        let recovery_ops = scheduler.drain_persistence_ops();
        store.enqueue_ops_blocking(recovery_ops)?;
        store.flush()?;
        Ok((
            Self {
                scheduler,
                store: Some(store),
            },
            report,
        ))
    }

    pub fn scheduler(&self) -> &PersistentScheduler {
        &self.scheduler
    }

    pub fn store_stats(&self) -> Option<TaskStoreStats> {
        self.store.as_ref().map(TaskSchedulerStore::stats)
    }

    fn flush_ops_async(&mut self) {
        let ops = self.scheduler.drain_persistence_ops();
        if !ops.is_empty()
            && let Some(store) = &self.store
        {
            store.enqueue_ops(ops);
        }
    }

    /// Schedules a named persistent job and enqueues a non-blocking persistence write.
    pub fn schedule_job(
        &mut self,
        req: ScheduleJobRequest,
        now_utc_ms: u64,
    ) -> Result<PersistentJob, ScriptError> {
        let job = self.scheduler.schedule_job(req, now_utc_ms)?;
        self.flush_ops_async();
        Ok(job)
    }

    /// Cancels a named persistent job and enqueues a non-blocking persistence write.
    pub fn cancel_job(
        &mut self,
        owner_resource: &str,
        job_name: &str,
        reason: &str,
        now_utc_ms: u64,
    ) -> Result<bool, ScriptError> {
        let cancelled = self
            .scheduler
            .cancel_job(owner_resource, job_name, reason, now_utc_ms)?;
        self.flush_ops_async();
        Ok(cancelled)
    }

    /// Permanently deletes all persistent jobs owned by `owner_resource`.
    pub fn purge_resource_jobs(&mut self, owner_resource: &str, now_utc_ms: u64) -> usize {
        let purged = self
            .scheduler
            .purge_resource_jobs(owner_resource, now_utc_ms);
        self.flush_ops_async();
        purged
    }

    /// Reconciles persisted jobs against currently installed resources (orphaning/purging removed
    /// resources and restoring resources that reappeared before grace expiration).
    pub fn reconcile_installed_resources(
        &mut self,
        installed_resources: &BTreeSet<String>,
        policy: OrphanCleanupPolicy,
        now_utc_ms: u64,
    ) -> CleanupReport {
        let report =
            self.scheduler
                .reconcile_installed_resources(installed_resources, policy, now_utc_ms);
        self.flush_ops_async();
        report
    }

    /// Polls due jobs for currently running resources (capped at [`MAX_DUE_DISPATCHES_PER_TICK`]).
    pub fn poll_due(
        &mut self,
        now_utc_ms: u64,
        running_resources: &BTreeSet<String>,
        max_dispatches: usize,
    ) -> Vec<DueJobDispatch> {
        let dispatches = self
            .scheduler
            .poll_due(now_utc_ms, running_resources, max_dispatches);
        self.flush_ops_async();
        dispatches
    }

    pub fn report_success(&mut self, dispatch_id: u64, now_utc_ms: u64) -> Result<(), ScriptError> {
        self.scheduler.report_success(dispatch_id, now_utc_ms)?;
        self.flush_ops_async();
        Ok(())
    }

    pub fn report_failure(
        &mut self,
        dispatch_id: u64,
        error_msg: &str,
        now_utc_ms: u64,
    ) -> Result<(), ScriptError> {
        self.scheduler
            .report_failure(dispatch_id, error_msg, now_utc_ms)?;
        self.flush_ops_async();
        Ok(())
    }

    pub fn report_success_for_resource(
        &mut self,
        owner_resource: &str,
        dispatch_id: u64,
        now_utc_ms: u64,
    ) -> Result<bool, ScriptError> {
        let acked =
            self.scheduler
                .report_success_for_resource(owner_resource, dispatch_id, now_utc_ms)?;
        self.flush_ops_async();
        Ok(acked)
    }

    pub fn report_failure_for_resource(
        &mut self,
        owner_resource: &str,
        dispatch_id: u64,
        error_msg: &str,
        now_utc_ms: u64,
    ) -> Result<bool, ScriptError> {
        let nacked = self.scheduler.report_failure_for_resource(
            owner_resource,
            dispatch_id,
            error_msg,
            now_utc_ms,
        )?;
        self.flush_ops_async();
        Ok(nacked)
    }

    pub fn get_job_view(&self, owner_resource: &str, job_name: &str) -> Option<JobInspectionView> {
        self.scheduler.get_job_view(owner_resource, job_name)
    }

    pub fn list_jobs_for_resource(&self, owner_resource: &str) -> Vec<JobInspectionView> {
        self.scheduler.list_jobs_for_resource(owner_resource)
    }

    pub fn is_dispatch_active(&self, dispatch_id: u64) -> bool {
        self.scheduler.is_dispatch_active(dispatch_id)
    }

    /// Polls up to [`MAX_DUE_DISPATCHES_PER_TICK`] due persistent jobs for resources currently
    /// running inside `resource_mgr`, executes each job's handler export (or local handler) on
    /// its owning resource, and records completion or bounded retry automatically.
    ///
    /// If a job has `manual_ack == true` or its handler returns `"defer"` / `{ defer = true }`,
    /// the job stays `Running` with its active lease until the resource calls `AckPersistentTask`
    /// (or the lease expires / server restarts).
    ///
    /// Does NOT touch or interfere with lightweight `CreateThread`/`Wait`/`SetTimeout` timers.
    pub fn step_with_resource_manager(
        &mut self,
        resource_mgr: &mut ResourceManager,
        now_utc_ms: u64,
    ) -> Vec<TaskExecutionResult> {
        let running: BTreeSet<String> = resource_mgr.catalog().running().keys().cloned().collect();
        if running.is_empty() {
            return Vec::new();
        }
        let due = self.poll_due(now_utc_ms, &running, MAX_DUE_DISPATCHES_PER_TICK);
        let mut results = Vec::with_capacity(due.len());

        for dispatch in due {
            let ctx = dispatch.to_script_value();
            // Strictly dispatch ONLY to `dispatch.key.owner_resource` via its named export so one
            // resource's persistent task can NEVER invoke another resource's `AddEventHandler` or
            // spoof server-wide lifecycle hooks.
            let exec_res = resource_mgr.call_export(
                &dispatch.key.owner_resource,
                &dispatch.handler_event,
                vec![ctx],
            );

            match exec_res {
                Ok(ret_val) => {
                    let deferred = dispatch.manual_ack || is_deferred_return(&ret_val);
                    if !deferred && self.is_dispatch_active(dispatch.dispatch_id) {
                        let _ = self.report_success(dispatch.dispatch_id, now_utc_ms);
                    }
                    results.push(TaskExecutionResult {
                        dispatch_id: dispatch.dispatch_id,
                        key: dispatch.key,
                        idempotency_key: dispatch.idempotency_key,
                        attempt: dispatch.attempt,
                        succeeded: true,
                        error: None,
                    });
                }
                Err(err) => {
                    let msg = err.to_string();
                    if self.is_dispatch_active(dispatch.dispatch_id) {
                        let _ = self.report_failure(dispatch.dispatch_id, &msg, now_utc_ms);
                    }
                    results.push(TaskExecutionResult {
                        dispatch_id: dispatch.dispatch_id,
                        key: dispatch.key,
                        idempotency_key: dispatch.idempotency_key,
                        attempt: dispatch.attempt,
                        succeeded: false,
                        error: Some(msg),
                    });
                }
            }
        }
        results
    }

    pub fn inspect(&self) -> SchedulerInspectionSnapshot {
        self.scheduler.inspect()
    }

    /// Synchronously flushes all queued persistence mutations to SQLite WAL.
    pub fn flush(&self) -> Result<(), String> {
        if let Some(store) = &self.store {
            store.flush()?;
        }
        Ok(())
    }

    /// Gracefully flushes and shuts down the background persistence worker in place.
    pub fn shutdown_in_place(&mut self) -> Result<(), String> {
        self.flush_ops_async();
        if let Some(store) = self.store.take() {
            store.shutdown()?;
        }
        Ok(())
    }

    /// Gracefully flushes and shuts down the background persistence worker.
    pub fn shutdown(mut self) -> Result<(), String> {
        self.shutdown_in_place()
    }
}

fn is_deferred_return(val: &ScriptValue) -> bool {
    match val {
        ScriptValue::Str(s) => s.eq_ignore_ascii_case("defer"),
        ScriptValue::Map(m) => matches!(m.get("defer"), Some(ScriptValue::Bool(true))),
        _ => false,
    }
}

/// Thread-safe, shareable wrapper around [`PersistentTaskService`] implementing
/// [`PersistentTaskBridge`] for Lua & JS scripting runtimes (`M2-F13-01`).
///
/// Crucially, [`Self::step_with_resource_manager`] NEVER holds the internal mutex while executing
/// Lua/JS handler exports so scripts may freely invoke `AckPersistentTask`, `SchedulePersistentTask`,
/// `CancelPersistentTask`, `GetPersistentTask`, or `ListPersistentTasks` re-entrantly without deadlock.
#[derive(Clone)]
pub struct SharedPersistentTaskService {
    inner: Arc<Mutex<PersistentTaskService>>,
    /// Optional deterministic UTC clock override (`0` = use wall clock `current_utc_ms()`).
    clock_override_utc_ms: Arc<AtomicU64>,
}

impl SharedPersistentTaskService {
    /// Creates an in-memory shared persistent task service (useful for unit tests).
    pub fn new_in_memory() -> Self {
        Self {
            inner: Arc::new(Mutex::new(PersistentTaskService::new_in_memory())),
            clock_override_utc_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Opens a SQLite WAL-backed shared persistent task service and runs startup recovery.
    pub fn open(db_path: &Path, now_utc_ms: u64) -> Result<(Self, RecoveryReport), String> {
        let (svc, report) = PersistentTaskService::open(db_path, now_utc_ms)?;
        Ok((
            Self {
                inner: Arc::new(Mutex::new(svc)),
                clock_override_utc_ms: Arc::new(AtomicU64::new(0)),
            },
            report,
        ))
    }

    /// Returns a trait-object handle ready to pass to `ResourceManager::set_persistent_task_bridge`.
    pub fn as_bridge(&self) -> Arc<dyn PersistentTaskBridge> {
        Arc::new(self.clone())
    }

    /// Overrides the UTC epoch millisecond clock used by bridge calls (`None` restores wall clock).
    pub fn set_clock_override(&self, now_utc_ms: Option<u64>) {
        self.clock_override_utc_ms
            .store(now_utc_ms.unwrap_or(0), Ordering::Relaxed);
    }

    /// Returns the authoritative UTC epoch milliseconds (override if set, else wall clock).
    pub fn now_utc_ms(&self) -> u64 {
        let ov = self.clock_override_utc_ms.load(Ordering::Relaxed);
        if ov > 0 { ov } else { current_utc_ms() }
    }

    fn lock_svc(&self) -> std::sync::MutexGuard<'_, PersistentTaskService> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn schedule_job(
        &self,
        req: ScheduleJobRequest,
        now_utc_ms: u64,
    ) -> Result<PersistentJob, ScriptError> {
        self.lock_svc().schedule_job(req, now_utc_ms)
    }

    pub fn cancel_job(
        &self,
        owner_resource: &str,
        job_name: &str,
        reason: &str,
        now_utc_ms: u64,
    ) -> Result<bool, ScriptError> {
        self.lock_svc()
            .cancel_job(owner_resource, job_name, reason, now_utc_ms)
    }

    pub fn purge_resource_jobs(&self, owner_resource: &str, now_utc_ms: u64) -> usize {
        self.lock_svc()
            .purge_resource_jobs(owner_resource, now_utc_ms)
    }

    pub fn reconcile_installed_resources(
        &self,
        installed_resources: &BTreeSet<String>,
        policy: OrphanCleanupPolicy,
        now_utc_ms: u64,
    ) -> CleanupReport {
        self.lock_svc()
            .reconcile_installed_resources(installed_resources, policy, now_utc_ms)
    }

    pub fn inspect(&self) -> SchedulerInspectionSnapshot {
        self.lock_svc().inspect()
    }

    pub fn store_stats(&self) -> Option<TaskStoreStats> {
        self.lock_svc().store_stats()
    }

    pub fn flush(&self) -> Result<(), String> {
        self.lock_svc().flush()
    }

    /// Flushes pending writes, checkpoints SQLite WAL, and shuts down the background worker.
    pub fn shutdown(&self) -> Result<(), String> {
        self.lock_svc().shutdown_in_place()
    }

    /// Polls due persistent jobs and executes each owning resource's handler export **without**
    /// holding the scheduler lock across script execution (allowing scripts to call
    /// `AckPersistentTask`, `SchedulePersistentTask`, `GetPersistentTask`, etc. inside handlers).
    pub fn step_with_resource_manager(
        &self,
        resource_mgr: &mut ResourceManager,
        now_utc_ms: u64,
    ) -> Vec<TaskExecutionResult> {
        let running: BTreeSet<String> = resource_mgr.catalog().running().keys().cloned().collect();
        if running.is_empty() {
            return Vec::new();
        }
        let due = {
            let mut svc = self.lock_svc();
            svc.poll_due(now_utc_ms, &running, MAX_DUE_DISPATCHES_PER_TICK)
        };
        let mut results = Vec::with_capacity(due.len());

        for dispatch in due {
            let ctx = dispatch.to_script_value();
            // Mutex is NOT held here: Lua/JS handlers may freely call AckPersistentTask / etc.
            let exec_res = resource_mgr.call_export(
                &dispatch.key.owner_resource,
                &dispatch.handler_event,
                vec![ctx],
            );

            let mut svc = self.lock_svc();
            match exec_res {
                Ok(ret_val) => {
                    let deferred = dispatch.manual_ack || is_deferred_return(&ret_val);
                    if !deferred && svc.is_dispatch_active(dispatch.dispatch_id) {
                        let _ = svc.report_success(dispatch.dispatch_id, now_utc_ms);
                    }
                    results.push(TaskExecutionResult {
                        dispatch_id: dispatch.dispatch_id,
                        key: dispatch.key,
                        idempotency_key: dispatch.idempotency_key,
                        attempt: dispatch.attempt,
                        succeeded: true,
                        error: None,
                    });
                }
                Err(err) => {
                    let msg = err.to_string();
                    if svc.is_dispatch_active(dispatch.dispatch_id) {
                        let _ = svc.report_failure(dispatch.dispatch_id, &msg, now_utc_ms);
                    }
                    results.push(TaskExecutionResult {
                        dispatch_id: dispatch.dispatch_id,
                        key: dispatch.key,
                        idempotency_key: dispatch.idempotency_key,
                        attempt: dispatch.attempt,
                        succeeded: false,
                        error: Some(msg),
                    });
                }
            }
        }
        results
    }
}

impl PersistentTaskBridge for SharedPersistentTaskService {
    fn now_utc_ms(&self) -> u64 {
        SharedPersistentTaskService::now_utc_ms(self)
    }

    fn schedule_job(&self, req: ScheduleJobRequest) -> Result<PersistentJob, ScriptError> {
        let now = self.now_utc_ms();
        self.lock_svc().schedule_job(req, now)
    }

    fn ack_job(
        &self,
        owner_resource: &str,
        dispatch_id: u64,
        ok: bool,
        error_msg: Option<&str>,
    ) -> Result<bool, ScriptError> {
        let now = self.now_utc_ms();
        let mut svc = self.lock_svc();
        if ok {
            svc.report_success_for_resource(owner_resource, dispatch_id, now)
        } else {
            svc.report_failure_for_resource(
                owner_resource,
                dispatch_id,
                error_msg.unwrap_or("rejected by script"),
                now,
            )
        }
    }

    fn cancel_job(
        &self,
        owner_resource: &str,
        job_name: &str,
        reason: &str,
    ) -> Result<bool, ScriptError> {
        let now = self.now_utc_ms();
        self.lock_svc()
            .cancel_job(owner_resource, job_name, reason, now)
    }

    fn get_job(
        &self,
        owner_resource: &str,
        job_name: &str,
    ) -> Result<Option<JobInspectionView>, ScriptError> {
        Ok(self.lock_svc().get_job_view(owner_resource, job_name))
    }

    fn list_jobs(&self, owner_resource: &str) -> Result<Vec<JobInspectionView>, ScriptError> {
        Ok(self.lock_svc().list_jobs_for_resource(owner_resource))
    }

    fn purge_resource_jobs(&self, owner_resource: &str) -> usize {
        let now = self.now_utc_ms();
        self.lock_svc().purge_resource_jobs(owner_resource, now)
    }
}

fn open_task_db_connection(path: &Path) -> Result<Connection, String> {
    crate::config::precreate_private_db_file(path);
    let conn = Connection::open(path).map_err(|e| format!("failed to open task sqlite db: {e}"))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;
         PRAGMA foreign_keys = ON;",
    )
    .map_err(|e| format!("failed to configure task sqlite pragmas: {e}"))?;
    Ok(conn)
}

fn init_task_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS persistent_scheduled_tasks (
            owner_resource TEXT NOT NULL,
            job_name TEXT NOT NULL,
            handler_event TEXT NOT NULL,
            schedule_kind TEXT NOT NULL,
            schedule_anchor_utc_ms INTEGER NOT NULL,
            interval_ms INTEGER,
            max_executions INTEGER,
            missed_policy TEXT NOT NULL,
            missed_max_catch_up INTEGER NOT NULL,
            retry_max_retries INTEGER NOT NULL,
            retry_base_backoff_ms INTEGER NOT NULL,
            retry_max_backoff_ms INTEGER NOT NULL,
            execution_timeout_ms INTEGER NOT NULL,
            misfire_grace_ms INTEGER NOT NULL,
            max_consecutive_failures INTEGER NOT NULL,
            payload_blob BLOB NOT NULL,
            manual_ack INTEGER NOT NULL DEFAULT 0,
            generation INTEGER NOT NULL,
            occurrence_index INTEGER NOT NULL,
            state TEXT NOT NULL,
            next_run_utc_ms INTEGER NOT NULL,
            current_slot_utc_ms INTEGER NOT NULL,
            current_attempt INTEGER NOT NULL,
            pending_catch_up_csv TEXT NOT NULL,
            active_dispatch_id INTEGER,
            lease_expires_utc_ms INTEGER,
            active_idempotency_key TEXT,
            cancel_requested INTEGER NOT NULL,
            total_executions INTEGER NOT NULL,
            total_failures INTEGER NOT NULL,
            consecutive_occurrence_failures INTEGER NOT NULL,
            total_missed_skipped INTEGER NOT NULL,
            created_at_utc_ms INTEGER NOT NULL,
            updated_at_utc_ms INTEGER NOT NULL,
            last_run_utc_ms INTEGER,
            last_completed_utc_ms INTEGER,
            orphaned_since_utc_ms INTEGER,
            last_error TEXT,
            PRIMARY KEY (owner_resource, job_name)
        );
        CREATE INDEX IF NOT EXISTS idx_persistent_tasks_state_next
            ON persistent_scheduled_tasks (state, next_run_utc_ms);
        CREATE TABLE IF NOT EXISTS persistent_task_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            timestamp_utc_ms INTEGER NOT NULL,
            owner_resource TEXT NOT NULL,
            job_name TEXT NOT NULL,
            idempotency_key TEXT NOT NULL,
            attempt INTEGER NOT NULL,
            outcome TEXT NOT NULL,
            detail TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_persistent_task_history_ts
            ON persistent_task_history (id DESC);",
    )
    .map_err(|e| format!("failed to initialize persistent task schema: {e}"))?;
    // Backward-compatible online migration if an existing pre-manual_ack database is opened.
    let mut has_manual_ack = false;
    {
        let mut stmt = conn
            .prepare("PRAGMA table_info(persistent_scheduled_tasks)")
            .map_err(|e| format!("failed to inspect persistent_scheduled_tasks schema: {e}"))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| format!("failed to query table_info: {e}"))?;
        while let Some(row) = rows
            .next()
            .map_err(|e| format!("failed to read table_info row: {e}"))?
        {
            let col_name: String = row.get(1).unwrap_or_default();
            if col_name == "manual_ack" {
                has_manual_ack = true;
                break;
            }
        }
    }
    if !has_manual_ack {
        conn.execute(
            "ALTER TABLE persistent_scheduled_tasks ADD COLUMN manual_ack INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .map_err(|e| format!("failed to migrate manual_ack column: {e}"))?;
    }
    Ok(())
}

fn load_task_snapshot(conn: &Connection) -> Result<LoadedTaskSnapshot, String> {
    let mut jobs = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT
                    owner_resource, job_name, handler_event,
                    schedule_kind, schedule_anchor_utc_ms, interval_ms, max_executions,
                    missed_policy, missed_max_catch_up,
                    retry_max_retries, retry_base_backoff_ms, retry_max_backoff_ms,
                    execution_timeout_ms, misfire_grace_ms, max_consecutive_failures,
                    payload_blob, generation, occurrence_index, state,
                    next_run_utc_ms, current_slot_utc_ms, current_attempt,
                    pending_catch_up_csv, active_dispatch_id, lease_expires_utc_ms,
                    active_idempotency_key, cancel_requested,
                    total_executions, total_failures, consecutive_occurrence_failures,
                    total_missed_skipped, created_at_utc_ms, updated_at_utc_ms,
                    last_run_utc_ms, last_completed_utc_ms, orphaned_since_utc_ms, last_error,
                    manual_ack
                 FROM persistent_scheduled_tasks
                 ORDER BY owner_resource ASC, job_name ASC",
            )
            .map_err(|e| format!("failed to prepare task load query: {e}"))?;

        let rows = stmt
            .query_map([], |row| {
                let owner_resource: String = row.get(0)?;
                let job_name: String = row.get(1)?;
                let handler_event: String = row.get(2)?;
                let schedule_kind: String = row.get(3)?;
                let anchor_ms: i64 = row.get(4)?;
                let interval_ms: Option<i64> = row.get(5)?;
                let max_executions: Option<i64> = row.get(6)?;
                let missed_policy_str: String = row.get(7)?;
                let missed_max_catch_up: i64 = row.get(8)?;
                let retry_max: i64 = row.get(9)?;
                let retry_base: i64 = row.get(10)?;
                let retry_max_backoff: i64 = row.get(11)?;
                let exec_timeout: i64 = row.get(12)?;
                let misfire_grace: i64 = row.get(13)?;
                let max_consec_fail: i64 = row.get(14)?;
                let payload_blob: Vec<u8> = row.get(15)?;
                let generation: i64 = row.get(16)?;
                let occurrence_index: i64 = row.get(17)?;
                let state_str: String = row.get(18)?;
                let next_run: i64 = row.get(19)?;
                let current_slot: i64 = row.get(20)?;
                let current_attempt: i64 = row.get(21)?;
                let pending_csv: String = row.get(22)?;
                let active_dispatch_id: Option<i64> = row.get(23)?;
                let lease_expires: Option<i64> = row.get(24)?;
                let active_idem: Option<String> = row.get(25)?;
                let cancel_requested: i64 = row.get(26)?;
                let total_executions: i64 = row.get(27)?;
                let total_failures: i64 = row.get(28)?;
                let consec_fail: i64 = row.get(29)?;
                let total_missed_skipped: i64 = row.get(30)?;
                let created_at: i64 = row.get(31)?;
                let updated_at: i64 = row.get(32)?;
                let last_run: Option<i64> = row.get(33)?;
                let last_completed: Option<i64> = row.get(34)?;
                let orphaned_since: Option<i64> = row.get(35)?;
                let last_error: Option<String> = row.get(36)?;
                let manual_ack: i64 = row.get(37)?;

                let schedule = match schedule_kind.as_str() {
                    "recurring" => TaskSchedule::Recurring {
                        interval_ms: interval_ms.unwrap_or(60_000).max(1_000) as u64,
                        first_run_utc_ms: anchor_ms.max(1) as u64,
                        max_executions: max_executions.map(|v| v.max(1) as u64),
                    },
                    _ => TaskSchedule::OneTime {
                        run_at_utc_ms: anchor_ms.max(1) as u64,
                    },
                };
                let missed_policy = match missed_policy_str.as_str() {
                    "skip" => MissedExecutionPolicy::Skip,
                    "catch_up_bounded" => MissedExecutionPolicy::CatchUpBounded {
                        max_catch_up: (missed_max_catch_up.clamp(1, 16)) as u32,
                    },
                    _ => MissedExecutionPolicy::RunOnce,
                };
                let payload = decode_script_value(&payload_blob).unwrap_or(ScriptValue::Null);
                let state = JobState::parse(&state_str).unwrap_or(JobState::Failed);
                let mut pending_catch_up = VecDeque::new();
                if !pending_csv.is_empty() {
                    for tok in pending_csv.split(',') {
                        if let Ok(ts) = tok.trim().parse::<u64>() {
                            pending_catch_up.push_back(ts);
                        }
                    }
                }

                Ok(PersistentJob {
                    key: JobKey::new(owner_resource, job_name),
                    handler_event,
                    schedule,
                    missed_policy,
                    retry_policy: RetryPolicy {
                        max_retries: retry_max.clamp(0, 10) as u32,
                        base_backoff_ms: retry_base.max(1_000) as u64,
                        max_backoff_ms: retry_max_backoff.max(1_000) as u64,
                    },
                    execution_timeout_ms: exec_timeout.max(1_000) as u64,
                    misfire_grace_ms: misfire_grace.max(0) as u64,
                    max_consecutive_occurrence_failures: max_consec_fail.clamp(1, 100) as u32,
                    payload,
                    manual_ack: manual_ack != 0,
                    generation: generation.max(1) as u64,
                    occurrence_index: occurrence_index.max(0) as u64,
                    state,
                    next_run_utc_ms: next_run.max(0) as u64,
                    current_slot_utc_ms: current_slot.max(0) as u64,
                    current_attempt: current_attempt.max(0) as u32,
                    pending_catch_up,
                    active_dispatch_id: active_dispatch_id.map(|v| v.max(0) as u64),
                    lease_expires_utc_ms: lease_expires.map(|v| v.max(0) as u64),
                    active_idempotency_key: active_idem,
                    cancel_requested: cancel_requested != 0,
                    total_executions: total_executions.max(0) as u64,
                    total_failures: total_failures.max(0) as u64,
                    consecutive_occurrence_failures: consec_fail.max(0) as u32,
                    total_missed_skipped: total_missed_skipped.max(0) as u64,
                    created_at_utc_ms: created_at.max(0) as u64,
                    updated_at_utc_ms: updated_at.max(0) as u64,
                    last_run_utc_ms: last_run.map(|v| v.max(0) as u64),
                    last_completed_utc_ms: last_completed.map(|v| v.max(0) as u64),
                    orphaned_since_utc_ms: orphaned_since.map(|v| v.max(0) as u64),
                    last_error,
                })
            })
            .map_err(|e| format!("failed to map task rows: {e}"))?;

        for row in rows {
            jobs.push(row.map_err(|e| format!("failed to read task row: {e}"))?);
        }
    }

    let mut history = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT timestamp_utc_ms, owner_resource, job_name, idempotency_key, attempt, outcome, detail
                 FROM persistent_task_history
                 ORDER BY id DESC
                 LIMIT 256",
            )
            .map_err(|e| format!("failed to prepare history load query: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                let ts: i64 = row.get(0)?;
                let owner_resource: String = row.get(1)?;
                let job_name: String = row.get(2)?;
                let idempotency_key: String = row.get(3)?;
                let attempt: i64 = row.get(4)?;
                let outcome_str: String = row.get(5)?;
                let detail: String = row.get(6)?;
                Ok(JobExecutionRecord {
                    timestamp_utc_ms: ts.max(0) as u64,
                    owner_resource,
                    job_name,
                    idempotency_key,
                    attempt: attempt.max(0) as u32,
                    outcome: ExecutionOutcome::parse(&outcome_str)
                        .unwrap_or(ExecutionOutcome::Completed),
                    detail,
                })
            })
            .map_err(|e| format!("failed to map history rows: {e}"))?;
        for row in rows {
            history.push(row.map_err(|e| format!("failed to read history row: {e}"))?);
        }
        history.reverse();
    }

    Ok(LoadedTaskSnapshot { jobs, history })
}

fn run_worker_loop(
    mut conn: Connection,
    rx: mpsc::Receiver<StoreCmd>,
    ops_committed: Arc<AtomicU64>,
    write_errors: Arc<AtomicU64>,
) {
    let mut batch: Vec<SchedulerPersistenceOp> = Vec::with_capacity(MAX_STORE_WRITE_BATCH);
    while let Ok(cmd) = rx.recv() {
        match cmd {
            StoreCmd::Op(op) => {
                batch.push(op);
                let mut pending_flush: Option<mpsc::SyncSender<Result<(), String>>> = None;
                let mut pending_shutdown: Option<mpsc::SyncSender<Result<(), String>>> = None;

                while batch.len() < MAX_STORE_WRITE_BATCH {
                    match rx.try_recv() {
                        Ok(StoreCmd::Op(next)) => batch.push(next),
                        Ok(StoreCmd::Flush(ack)) => {
                            pending_flush = Some(ack);
                            break;
                        }
                        Ok(StoreCmd::Shutdown(ack)) => {
                            pending_shutdown = Some(ack);
                            break;
                        }
                        Err(_) => break,
                    }
                }

                let res = apply_batch(&mut conn, &batch);
                match &res {
                    Ok(n) => {
                        ops_committed.fetch_add(*n, Ordering::Relaxed);
                    }
                    Err(_) => {
                        write_errors.fetch_add(1, Ordering::Relaxed);
                    }
                }
                batch.clear();

                if let Some(ack) = pending_flush {
                    let _ = ack.send(res.map(|_| ()));
                } else if let Some(ack) = pending_shutdown {
                    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
                    let _ = ack.send(res.map(|_| ()));
                    return;
                }
            }
            StoreCmd::Flush(ack) => {
                let _ = ack.send(Ok(()));
            }
            StoreCmd::Shutdown(ack) => {
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
                let _ = ack.send(Ok(()));
                return;
            }
        }
    }
}

fn apply_batch(conn: &mut Connection, ops: &[SchedulerPersistenceOp]) -> Result<u64, String> {
    if ops.is_empty() {
        return Ok(0);
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("failed to begin task store tx: {e}"))?;
    let mut history_inserted = false;

    for op in ops {
        match op {
            SchedulerPersistenceOp::UpsertJob(job) => {
                let (sched_kind, anchor, interval_ms, max_exec) = match job.schedule {
                    TaskSchedule::OneTime { run_at_utc_ms } => {
                        ("one_time", run_at_utc_ms as i64, None, None)
                    }
                    TaskSchedule::Recurring {
                        interval_ms,
                        first_run_utc_ms,
                        max_executions,
                    } => (
                        "recurring",
                        first_run_utc_ms as i64,
                        Some(interval_ms as i64),
                        max_executions.map(|v| v as i64),
                    ),
                };
                let (missed_kind, missed_cap) = match job.missed_policy {
                    MissedExecutionPolicy::RunOnce => ("run_once", 0i64),
                    MissedExecutionPolicy::Skip => ("skip", 0i64),
                    MissedExecutionPolicy::CatchUpBounded { max_catch_up } => {
                        ("catch_up_bounded", i64::from(max_catch_up))
                    }
                };
                let payload_blob = encode_script_value(&job.payload).unwrap_or_else(|_| vec![0u8]);
                let pending_csv = job
                    .pending_catch_up
                    .iter()
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(",");

                tx.execute(
                    "INSERT INTO persistent_scheduled_tasks (
                        owner_resource, job_name, handler_event,
                        schedule_kind, schedule_anchor_utc_ms, interval_ms, max_executions,
                        missed_policy, missed_max_catch_up,
                        retry_max_retries, retry_base_backoff_ms, retry_max_backoff_ms,
                        execution_timeout_ms, misfire_grace_ms, max_consecutive_failures,
                        payload_blob, generation, occurrence_index, state,
                        next_run_utc_ms, current_slot_utc_ms, current_attempt,
                        pending_catch_up_csv, active_dispatch_id, lease_expires_utc_ms,
                        active_idempotency_key, cancel_requested,
                        total_executions, total_failures, consecutive_occurrence_failures,
                        total_missed_skipped, created_at_utc_ms, updated_at_utc_ms,
                        last_run_utc_ms, last_completed_utc_ms, orphaned_since_utc_ms, last_error,
                        manual_ack
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                        ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28,
                        ?29, ?30, ?31, ?32, ?33, ?34, ?35, ?36, ?37, ?38
                     )
                     ON CONFLICT(owner_resource, job_name) DO UPDATE SET
                        handler_event = excluded.handler_event,
                        schedule_kind = excluded.schedule_kind,
                        schedule_anchor_utc_ms = excluded.schedule_anchor_utc_ms,
                        interval_ms = excluded.interval_ms,
                        max_executions = excluded.max_executions,
                        missed_policy = excluded.missed_policy,
                        missed_max_catch_up = excluded.missed_max_catch_up,
                        retry_max_retries = excluded.retry_max_retries,
                        retry_base_backoff_ms = excluded.retry_base_backoff_ms,
                        retry_max_backoff_ms = excluded.retry_max_backoff_ms,
                        execution_timeout_ms = excluded.execution_timeout_ms,
                        misfire_grace_ms = excluded.misfire_grace_ms,
                        max_consecutive_failures = excluded.max_consecutive_failures,
                        payload_blob = excluded.payload_blob,
                        generation = excluded.generation,
                        occurrence_index = excluded.occurrence_index,
                        state = excluded.state,
                        next_run_utc_ms = excluded.next_run_utc_ms,
                        current_slot_utc_ms = excluded.current_slot_utc_ms,
                        current_attempt = excluded.current_attempt,
                        pending_catch_up_csv = excluded.pending_catch_up_csv,
                        active_dispatch_id = excluded.active_dispatch_id,
                        lease_expires_utc_ms = excluded.lease_expires_utc_ms,
                        active_idempotency_key = excluded.active_idempotency_key,
                        cancel_requested = excluded.cancel_requested,
                        total_executions = excluded.total_executions,
                        total_failures = excluded.total_failures,
                        consecutive_occurrence_failures = excluded.consecutive_occurrence_failures,
                        total_missed_skipped = excluded.total_missed_skipped,
                        created_at_utc_ms = excluded.created_at_utc_ms,
                        updated_at_utc_ms = excluded.updated_at_utc_ms,
                        last_run_utc_ms = excluded.last_run_utc_ms,
                        last_completed_utc_ms = excluded.last_completed_utc_ms,
                        orphaned_since_utc_ms = excluded.orphaned_since_utc_ms,
                        last_error = excluded.last_error,
                        manual_ack = excluded.manual_ack",
                    params![
                        job.key.owner_resource,
                        job.key.job_name,
                        job.handler_event,
                        sched_kind,
                        anchor,
                        interval_ms,
                        max_exec,
                        missed_kind,
                        missed_cap,
                        i64::from(job.retry_policy.max_retries),
                        job.retry_policy.base_backoff_ms as i64,
                        job.retry_policy.max_backoff_ms as i64,
                        job.execution_timeout_ms as i64,
                        job.misfire_grace_ms as i64,
                        i64::from(job.max_consecutive_occurrence_failures),
                        payload_blob,
                        job.generation as i64,
                        job.occurrence_index as i64,
                        job.state.as_str(),
                        job.next_run_utc_ms as i64,
                        job.current_slot_utc_ms as i64,
                        i64::from(job.current_attempt),
                        pending_csv,
                        job.active_dispatch_id.map(|v| v as i64),
                        job.lease_expires_utc_ms.map(|v| v as i64),
                        job.active_idempotency_key,
                        i64::from(job.cancel_requested),
                        job.total_executions as i64,
                        job.total_failures as i64,
                        i64::from(job.consecutive_occurrence_failures),
                        job.total_missed_skipped as i64,
                        job.created_at_utc_ms as i64,
                        job.updated_at_utc_ms as i64,
                        job.last_run_utc_ms.map(|v| v as i64),
                        job.last_completed_utc_ms.map(|v| v as i64),
                        job.orphaned_since_utc_ms.map(|v| v as i64),
                        job.last_error,
                        i64::from(job.manual_ack),
                    ],
                )
                .map_err(|e| format!("failed to upsert persistent task: {e}"))?;
            }
            SchedulerPersistenceOp::DeleteJob(key) => {
                tx.execute(
                    "DELETE FROM persistent_scheduled_tasks WHERE owner_resource = ?1 AND job_name = ?2",
                    params![key.owner_resource, key.job_name],
                )
                .map_err(|e| format!("failed to delete persistent task: {e}"))?;
            }
            SchedulerPersistenceOp::AppendHistory(rec) => {
                history_inserted = true;
                tx.execute(
                    "INSERT INTO persistent_task_history (
                        timestamp_utc_ms, owner_resource, job_name, idempotency_key,
                        attempt, outcome, detail
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        rec.timestamp_utc_ms as i64,
                        rec.owner_resource,
                        rec.job_name,
                        rec.idempotency_key,
                        i64::from(rec.attempt),
                        rec.outcome.as_str(),
                        rec.detail,
                    ],
                )
                .map_err(|e| format!("failed to insert persistent task history: {e}"))?;
            }
        }
    }

    if history_inserted {
        tx.execute(
            "DELETE FROM persistent_task_history
             WHERE id NOT IN (
                SELECT id FROM persistent_task_history ORDER BY id DESC LIMIT ?1
             )",
            params![MAX_PERSISTED_HISTORY_ROWS as i64],
        )
        .map_err(|e| format!("failed to prune persistent task history: {e}"))?;
    }

    tx.commit()
        .map_err(|e| format!("failed to commit task store batch: {e}"))?;
    Ok(ops.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_db(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "americasm_task_store_{tag}_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("tasks.db")
    }

    #[test]
    fn sqlite_wal_persists_and_recovers_in_flight_job_across_restart() {
        let db_path = temp_db("restart");
        let active: BTreeSet<String> = ["economy".to_owned()].into_iter().collect();

        let original_key = {
            let (mut svc, rep) = PersistentTaskService::open(&db_path, 1_000).expect("open 1");
            assert_eq!(rep.loaded_jobs, 0);

            let mut req = ScheduleJobRequest::new(
                "economy",
                "tax_collect",
                "collectTaxes",
                TaskSchedule::OneTime {
                    run_at_utc_ms: 10_000,
                },
            );
            req.payload = ScriptValue::Str("district_1".to_owned());
            svc.schedule_job(req, 1_000).expect("schedule");

            let due = svc.poll_due(10_000, &active, 8);
            assert_eq!(due.len(), 1);
            let k = due[0].idempotency_key.clone();
            // Flush Running state to SQLite, then drop WITHOUT calling report_success -> simulates crash!
            svc.flush().expect("flush running state");
            svc.shutdown().expect("shutdown");
            k
        };

        // Reopen DB after crash at t=12_000 -> interrupted job re-queued with SAME idempotency key!
        let (mut svc2, rep2) = PersistentTaskService::open(&db_path, 12_000).expect("open 2");
        assert_eq!(rep2.loaded_jobs, 1);
        assert_eq!(rep2.in_flight_requeued, 1);

        // Retry backoff for attempt 1 is default 5_000ms -> due at 17_000.
        assert!(svc2.poll_due(16_999, &active, 8).is_empty());
        let recovered = svc2.poll_due(17_000, &active, 8);
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].idempotency_key, original_key);
        assert_eq!(
            recovered[0].payload,
            ScriptValue::Str("district_1".to_owned())
        );

        svc2.report_success(recovered[0].dispatch_id, 17_050)
            .expect("complete");
        let snap = svc2.inspect();
        assert_eq!(snap.completed_jobs, 1);
        assert_eq!(
            snap.delivery_semantics,
            americasm_scripting::DELIVERY_SEMANTICS
        );
        svc2.shutdown().expect("shutdown 2");
        let _ = std::fs::remove_dir_all(db_path.parent().unwrap());
    }

    #[test]
    fn startup_recovery_exceeding_channel_capacity_commits_all_ops_without_drops() {
        let db_path = temp_db("recovery_over_cap");
        // Schedule 600 one-time Skip jobs across 10 resources -> on restart recovery each job
        // emits 2 ops (UpsertJob + AppendHistory) = 1,200 ops > TASK_STORE_QUEUE_CAPACITY (1,024).
        {
            let (mut svc, _) = PersistentTaskService::open(&db_path, 1_000).expect("open 1");
            for r_idx in 0..10 {
                let res = format!("res_{r_idx}");
                for j_idx in 0..60 {
                    let mut req = ScheduleJobRequest::new(
                        res.clone(),
                        format!("job_{j_idx}"),
                        "runTask",
                        TaskSchedule::OneTime {
                            run_at_utc_ms: 5_000,
                        },
                    );
                    req.missed_policy = MissedExecutionPolicy::Skip;
                    svc.schedule_job(req, 1_000).unwrap();
                }
                svc.flush().unwrap();
            }
            svc.shutdown().unwrap();
        }

        // Reopen past grace window -> 1,200 recovery ops must all persist with ZERO drops!
        let (svc2, rep2) = PersistentTaskService::open(&db_path, 50_000).expect("open 2");
        assert_eq!(rep2.loaded_jobs, 600);
        assert_eq!(rep2.missed_skipped, 600);
        let stats = svc2.store_stats().unwrap();
        assert_eq!(stats.queue_drops, 0, "startup recovery must never drop ops");
        assert_eq!(stats.ops_committed, 1_200);
        let snap = svc2.inspect();
        assert_eq!(snap.missed_skipped_jobs, 600);
        assert_eq!(snap.completed_jobs, 0);
        svc2.shutdown().unwrap();

        // Reopen a third time to prove all 600 MissedSkipped states survived in SQLite!
        let (svc3, rep3) = PersistentTaskService::open(&db_path, 60_000).expect("open 3");
        assert_eq!(rep3.loaded_jobs, 600);
        assert_eq!(rep3.missed_skipped, 0);
        assert_eq!(svc3.inspect().missed_skipped_jobs, 600);
        svc3.shutdown().unwrap();
        let _ = std::fs::remove_dir_all(db_path.parent().unwrap());
    }
}
