//! #229: synchronous natives refused after the script tick moved to another worker thread.
//!
//! The game runs the script tick on whichever worker of its job pool is free. The client kept
//! the first tick's thread id, so later ticks on other workers failed most synchronous native
//! calls (`WrongThread`) and the stall watcher looked at the wrong thread. The fix records the
//! thread id on every script tick.

use super::CrashFix;

pub const FIX: CrashFix = CrashFix {
    id: "script-tick-thread",
    issue: "#229",
    signature: "no crash signature: SyncInvokeError::WrongThread on ~80% of native calls, stall watcher on a wrong thread",
    summary: "The script tick runs on several worker threads, but only the first one was allowed to call natives.",
    reproduce: "Play for a few minutes: synchronous native calls start failing as soon as the tick moves to another worker.",
    engine_site: "script tick call site (script_tick_call_site, after hook on_script_tick_after)",
    fix: "runtime::record_script_tick_heartbeat and native_invoker::drain_on_script_thread",
    test: "runtime::tests::record_script_tick_heartbeat_updates_registered_tid_across_worker_threads",
};
