//! Sandboxed Lua 5.4 VM creation, `LUA_MASKCOUNT` CPU watchdog, memory limit, and
//! generational/incremental GC configuration.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use mlua::{
    Function, HookTriggers, Lua, LuaOptions, MultiValue, StdLib, Table, Thread, Value, VmState,
};

/// Default per-resource Lua VM memory limit (16 MiB).
pub const DEFAULT_MEMORY_LIMIT_BYTES: usize = 16 * 1024 * 1024;

/// Default tick CPU warning threshold in microseconds (0.5 ms per `performance design guidelines` §3.3).
pub const DEFAULT_WARN_BUDGET_US: u64 = 500;

/// Default hard tick CPU watchdog abort threshold in microseconds (2.0 ms).
pub const DEFAULT_HARD_BUDGET_US: u64 = 2_000;

/// Instruction count interval for `LUA_MASKCOUNT` watchdog checks.
pub const WATCHDOG_INSTRUCTION_INTERVAL: u32 = 10_000;

/// Maximum input byte length permitted in non-plain `string.find`/`match`/`gmatch`/`gsub`.
pub const MAX_STRING_PATTERN_INPUT_LEN: usize = 4_096;

/// Maximum input byte length permitted in plain (`plain = true`) `string.find`.
pub const MAX_STRING_PLAIN_INPUT_LEN: usize = 65_536;

/// Maximum Lua pattern byte length permitted when `plain != true`.
pub const MAX_STRING_PATTERN_LEN: usize = 128;

/// Maximum unescaped unbounded repetition quantifiers (`*`, `+`, `-`) allowed per Lua pattern
/// to prevent exponential C-level catastrophic backtracking bypassing `LUA_MASKCOUNT`.
pub const MAX_STRING_PATTERN_QUANTIFIERS: usize = 3;

/// Maximum total quantifiers (including optional `?`, which can still cause `2^N` backtracking
/// in patterns like `a?a?a?...`) allowed per Lua pattern.
pub const MAX_STRING_PATTERN_TOTAL_QUANTIFIERS: usize = 4;

/// Maximum wildcard repetition quantifiers (`.*`, `.+`, `.-`) allowed per Lua pattern.
pub const MAX_STRING_WILDCARD_QUANTIFIERS: usize = 1;

/// Upper bound on Lua matcher steps for one non-plain pattern call: `starts * (n+1)^k * 2^q`,
/// where `k` counts unbounded quantifiers, `%b` and back-references (each can scan/backtrack over
/// the whole input) and `q` counts `?`. The budget is one unbounded item over the largest
/// allowed input (`(4096+1)^2`), so `%s+$` on 4 KiB stays legal but `a*.a*b` is only allowed on
/// inputs below ~256 bytes. The C matcher never hits `LUA_MASKCOUNT`, so this is its only bound.
pub const MAX_STRING_PATTERN_STEPS: u64 =
    (MAX_STRING_PATTERN_INPUT_LEN as u64 + 1) * (MAX_STRING_PATTERN_INPUT_LEN as u64 + 1);

/// Maximum capture groups `(...)` allowed per Lua pattern.
pub const MAX_STRING_PATTERN_CAPTURES: usize = 4;

/// Maximum output byte length permitted by `string.rep` and `string.gsub`.
pub const MAX_STRING_REP_BYTES: usize = 1_048_576;

/// Maximum replacement string byte length permitted by `string.gsub`.
pub const MAX_STRING_GSUB_REPL_BYTES: usize = 4_096;

/// Per-resource Lua sandbox configuration.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LuaSandboxConfig {
    pub memory_limit_bytes: usize,
    pub warn_budget_us: u64,
    pub hard_budget_us: u64,
    pub gc_step_kb: i32,
}

impl Default for LuaSandboxConfig {
    fn default() -> Self {
        Self {
            memory_limit_bytes: DEFAULT_MEMORY_LIMIT_BYTES,
            warn_budget_us: DEFAULT_WARN_BUDGET_US,
            hard_budget_us: DEFAULT_HARD_BUDGET_US,
            gc_step_kb: 16,
        }
    }
}

/// Most blocking host I/O (database) time one call may take off the CPU watchdog. Calls are already
/// limited per tick, so a script cannot loop on I/O to escape the watchdog.
pub const MAX_NATIVE_IO_CREDIT_PER_CALL_US: u64 = 100_000;

thread_local! {
    /// Blocking host I/O time on this thread (monotonic), excluded from every armed watchdog.
    static NATIVE_IO_US: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn native_io_total_us() -> u64 {
    NATIVE_IO_US.with(std::cell::Cell::get)
}

/// Excludes a blocking host I/O call that began at `started` (e.g. a synchronous SQLite write)
/// from the CPU watchdogs armed on this thread, including those of cross-resource export callers.
/// The watchdog bounds Lua CPU, and a slow disk must not abort a script mid-transaction.
pub(crate) fn credit_native_io(started: Instant) {
    let us = (started.elapsed().as_micros() as u64).min(MAX_NATIVE_IO_CREDIT_PER_CALL_US);
    NATIVE_IO_US.with(|c| c.set(c.get().saturating_add(us)));
}

/// Lock-free atomic watchdog shared between the VM owner and the `LUA_MASKCOUNT` hook.
pub struct WatchdogState {
    epoch: Instant,
    active: AtomicBool,
    start_us: AtomicU64,
    /// [`native_io_total_us`] when armed; I/O credited since then is not counted.
    io_at_arm_us: AtomicU64,
    warn_us: AtomicU64,
    hard_us: AtomicU64,
    warned: AtomicBool,
    tripped: AtomicBool,
    last_elapsed_us: AtomicU64,
}

impl WatchdogState {
    pub fn new(warn_us: u64, hard_us: u64) -> Self {
        Self {
            epoch: Instant::now(),
            active: AtomicBool::new(false),
            start_us: AtomicU64::new(0),
            io_at_arm_us: AtomicU64::new(0),
            warn_us: AtomicU64::new(warn_us),
            hard_us: AtomicU64::new(hard_us),
            warned: AtomicBool::new(false),
            tripped: AtomicBool::new(false),
            last_elapsed_us: AtomicU64::new(0),
        }
    }

    pub fn arm(&self, hard_override_us: Option<u64>) -> WatchdogGuard<'_> {
        let prev_hard = self.hard_us.load(Ordering::Relaxed);
        if let Some(h) = hard_override_us {
            self.hard_us.store(h, Ordering::Relaxed);
        }
        let now_us = self.epoch.elapsed().as_micros() as u64;
        self.start_us.store(now_us, Ordering::Relaxed);
        self.io_at_arm_us
            .store(native_io_total_us(), Ordering::Relaxed);
        self.warned.store(false, Ordering::Relaxed);
        self.tripped.store(false, Ordering::Relaxed);
        self.last_elapsed_us.store(0, Ordering::Relaxed);
        self.active.store(true, Ordering::Release);
        WatchdogGuard {
            state: self,
            prev_hard,
        }
    }

    pub fn elapsed_us(&self) -> u64 {
        let now_us = self.epoch.elapsed().as_micros() as u64;
        let io_us = native_io_total_us().saturating_sub(self.io_at_arm_us.load(Ordering::Relaxed));
        now_us
            .saturating_sub(self.start_us.load(Ordering::Relaxed))
            .saturating_sub(io_us)
    }

    pub fn warned(&self) -> bool {
        self.warned.load(Ordering::Relaxed)
    }

    pub fn tripped(&self) -> bool {
        self.tripped.load(Ordering::Relaxed)
    }

    pub fn hard_us(&self) -> u64 {
        self.hard_us.load(Ordering::Relaxed)
    }

    pub fn last_elapsed_us(&self) -> u64 {
        self.last_elapsed_us.load(Ordering::Relaxed)
    }

    /// Explicitly checks the armed CPU budget from native Rust callbacks (such as cross-resource
    /// `exports` loops that could otherwise spin across FFI boundaries between `LUA_MASKCOUNT` ticks).
    pub(crate) fn check_budget(&self) -> mlua::Result<()> {
        if !self.active.load(Ordering::Acquire) {
            return Ok(());
        }
        if self.tripped.load(Ordering::Acquire) {
            return Err(mlua::Error::RuntimeError(
                "watchdog aborted runaway script".to_owned(),
            ));
        }
        let elapsed = self.elapsed_us();
        if elapsed >= self.warn_us.load(Ordering::Relaxed) {
            self.warned.store(true, Ordering::Relaxed);
        }
        let hard = self.hard_us.load(Ordering::Relaxed);
        if elapsed >= hard {
            self.tripped.store(true, Ordering::Release);
            self.last_elapsed_us.store(elapsed, Ordering::Relaxed);
            return Err(mlua::Error::RuntimeError(format!(
                "watchdog aborted runaway script ({elapsed} us > {hard} us)"
            )));
        }
        Ok(())
    }
}

/// RAII guard disarming the watchdog even on panic or Lua error.
pub struct WatchdogGuard<'a> {
    state: &'a WatchdogState,
    prev_hard: u64,
}

impl Drop for WatchdogGuard<'_> {
    fn drop(&mut self) {
        let elapsed = self.state.elapsed_us();
        self.state.last_elapsed_us.store(elapsed, Ordering::Relaxed);
        if elapsed >= self.state.warn_us.load(Ordering::Relaxed) {
            self.state.warned.store(true, Ordering::Relaxed);
        }
        self.state.active.store(false, Ordering::Release);
        self.state.hard_us.store(self.prev_hard, Ordering::Relaxed);
    }
}

/// Creates a strictly sandboxed Lua 5.4 VM with memory cap, `LUA_MASKCOUNT` watchdog,
/// and Lua 5.4 generational GC configured.
pub fn create_sandboxed_vm(
    config: LuaSandboxConfig,
) -> Result<(Lua, Arc<WatchdogState>), mlua::Error> {
    // Allow ONLY pure safe standard libraries — NEVER load OS, IO, PACKAGE, or DEBUG!
    let safe_libs =
        StdLib::COROUTINE | StdLib::TABLE | StdLib::STRING | StdLib::UTF8 | StdLib::MATH;
    let lua = Lua::new_with(safe_libs, LuaOptions::default())?;

    // Explicitly strip any dangerous or non-deterministic globals (defense in depth).
    let globals = lua.globals();
    for forbidden in [
        "os",
        "io",
        "package",
        "debug",
        "dofile",
        "loadfile",
        "load",
        "require",
        "collectgarbage",
    ] {
        globals.set(forbidden, Value::Nil)?;
    }

    // Provide a tiny read-only `os` table exposing ONLY `os.time()` and `os.clock()`
    // (zero filesystem, process, or environment access!).
    let start_instant = Instant::now();
    let safe_os = lua.create_table()?;
    safe_os.set(
        "time",
        lua.create_function(|_, ()| {
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            Ok(secs as i64)
        })?,
    )?;
    safe_os.set(
        "clock",
        lua.create_function(move |_, ()| Ok(start_instant.elapsed().as_secs_f64()))?,
    )?;
    globals.set("os", safe_os)?;

    // Configure Lua 5.4 generational GC (low pause latency per performance design guidelines §3.3).
    lua.gc_gen(20, 100);

    // Enforce hard per-VM memory cap.
    lua.set_memory_limit(config.memory_limit_bytes)?;

    // Install LUA_MASKCOUNT watchdog checking elapsed wall time every 10,000 instructions.
    let watchdog = Arc::new(WatchdogState::new(
        config.warn_budget_us,
        config.hard_budget_us,
    ));
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(WATCHDOG_INSTRUCTION_INTERVAL),
        make_watchdog_hook(watchdog.clone()),
    );

    // Harden `coroutine.create`, `coroutine.wrap`, `coroutine.resume`, `pcall`, `xpcall`,
    // `setmetatable`, `string` metatable, and `string.{find,match,gmatch,gsub,rep}` so scripts
    // can NEVER bypass/catch the watchdog or hang the host inside unguarded `__gc` finalizers!
    install_uncatchable_coroutine_and_pcall_guards(&lua, &watchdog)?;
    install_metatable_and_finalizer_guards(&lua, &watchdog)?;
    install_bounded_string_pattern_guards(&lua, &watchdog)?;

    Ok((lua, watchdog))
}

/// Attaches the uncatchable `LUA_MASKCOUNT` CPU watchdog hook to an individual Lua coroutine thread.
///
/// mlua keeps ONE hooked thread per Lua state: hooking a thread silently unhooks every other
/// one the next time its count hook fires. The hook therefore has to follow execution: hook a
/// coroutine right before it is resumed and re-hook the resumer (`hook_current_thread`) as
/// soon as control comes back. Never hook a thread that is not about to run.
pub(crate) fn attach_watchdog_hook(thread: &Thread, watchdog: &Arc<WatchdogState>) {
    thread.set_hook(
        HookTriggers::new().every_nth_instruction(WATCHDOG_INSTRUCTION_INTERVAL),
        make_watchdog_hook(watchdog.clone()),
    );
}

/// Puts the watchdog hook back on the thread that is running now (the main thread when called
/// from host code, the calling coroutine when called from inside a Lua callback).
pub(crate) fn hook_current_thread(lua: &Lua, watchdog: &Arc<WatchdogState>) {
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(WATCHDOG_INSTRUCTION_INTERVAL),
        make_watchdog_hook(watchdog.clone()),
    );
}

/// Rejects the `<close>` local attribute. A to-be-closed variable's `__close` handler runs
/// inside the watchdog hook's own error path, where Lua has hooks switched off, so a handler
/// that loops can never be interrupted. `setmetatable` already refuses `__close`, but the field
/// can be added to the metatable afterwards; refusing the syntax closes that for good (`load`
/// is stripped, so resource source files are the only way to compile code).
pub(crate) fn reject_to_be_closed_syntax(src: &str) -> Result<(), String> {
    #[derive(Clone, Copy, PartialEq)]
    enum Tok {
        Lt,
        Close,
        Other,
    }
    // Length of a long-bracket opener `[`, `=`*, `[` at `i`, as the number of `=` signs.
    fn long_open(b: &[u8], i: usize) -> Option<usize> {
        if b.get(i) != Some(&b'[') {
            return None;
        }
        let eqs = b[i + 1..].iter().take_while(|&&c| c == b'=').count();
        (b.get(i + 1 + eqs) == Some(&b'[')).then_some(eqs)
    }
    // Index just past the matching `]`, `=`*, `]`, or the end of input.
    fn long_end(b: &[u8], mut i: usize, eqs: usize) -> usize {
        while i < b.len() {
            if b[i] == b']'
                && b[i + 1..].iter().take_while(|&&c| c == b'=').count() == eqs
                && b.get(i + 1 + eqs) == Some(&b']')
            {
                return i + eqs + 2;
            }
            i += 1;
        }
        b.len()
    }
    let b = src.as_bytes();
    let (mut prev2, mut prev1) = (Tok::Other, Tok::Other);
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let tok = if c.is_ascii_whitespace() {
            i += 1;
            continue;
        } else if c == b'-' && b.get(i + 1) == Some(&b'-') {
            i = match long_open(b, i + 2) {
                Some(eqs) => long_end(b, i + 4 + eqs, eqs),
                None => b[i..]
                    .iter()
                    .position(|&c| c == b'\n')
                    .map_or(b.len(), |n| i + n),
            };
            continue;
        } else if let Some(eqs) = long_open(b, i) {
            i = long_end(b, i + 2 + eqs, eqs);
            Tok::Other
        } else if c == b'"' || c == b'\'' {
            i += 1;
            while i < b.len() && b[i] != c && b[i] != b'\n' {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i += 1;
            Tok::Other
        } else if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            if &b[start..i] == b"close" {
                Tok::Close
            } else {
                Tok::Other
            }
        } else if c == b'<' && !matches!(b.get(i + 1), Some(b'<' | b'=')) {
            i += 1;
            Tok::Lt
        } else if c == b'>' && prev2 == Tok::Lt && prev1 == Tok::Close {
            return Err(
                "to-be-closed variables (`<close>`) are forbidden by the Lua sandbox".to_owned(),
            );
        } else {
            // `<<` and `<=` are one token each, so skip both characters.
            i += if c == b'<' { 2 } else { 1 };
            Tok::Other
        };
        prev2 = prev1;
        prev1 = tok;
    }
    Ok(())
}

fn make_watchdog_hook(
    hook_wd: Arc<WatchdogState>,
) -> impl Fn(&Lua, mlua::Debug<'_>) -> mlua::Result<VmState> + Send + 'static {
    move |_lua, _debug| {
        if !hook_wd.active.load(Ordering::Acquire) {
            return Ok(VmState::Continue);
        }
        if hook_wd.tripped.load(Ordering::Acquire) {
            return Err(mlua::Error::RuntimeError(
                "watchdog aborted runaway script".to_owned(),
            ));
        }
        let elapsed = hook_wd.elapsed_us();
        if elapsed >= hook_wd.warn_us.load(Ordering::Relaxed) {
            hook_wd.warned.store(true, Ordering::Relaxed);
        }
        let hard = hook_wd.hard_us.load(Ordering::Relaxed);
        if elapsed >= hard {
            hook_wd.tripped.store(true, Ordering::Release);
            hook_wd.last_elapsed_us.store(elapsed, Ordering::Relaxed);
            return Err(mlua::Error::RuntimeError(format!(
                "watchdog aborted runaway script ({elapsed} us > {hard} us)"
            )));
        }
        Ok(VmState::Continue)
    }
}

fn check_watchdog_not_tripped(wd: &WatchdogState) -> mlua::Result<()> {
    if wd.tripped.load(Ordering::Acquire) {
        return Err(mlua::Error::RuntimeError(
            "watchdog aborted runaway script".to_owned(),
        ));
    }
    Ok(())
}

/// Wraps `coroutine.{create,wrap,resume}` and `pcall`/`xpcall` so:
/// 1. Every created coroutine inherits `LUA_MASKCOUNT` on its own `lua_State`.
/// 2. Neither `pcall`, `xpcall`, nor `coroutine.resume` can catch/swallow a watchdog abort!
fn install_uncatchable_coroutine_and_pcall_guards(
    lua: &Lua,
    watchdog: &Arc<WatchdogState>,
) -> mlua::Result<()> {
    let globals = lua.globals();

    // 1. Wrap `pcall`
    let orig_pcall: Function = globals.get("pcall")?;
    {
        let wd = watchdog.clone();
        globals.set(
            "pcall",
            lua.create_function(move |_, args: MultiValue| {
                check_watchdog_not_tripped(&wd)?;
                let res: MultiValue = orig_pcall.call(args)?;
                check_watchdog_not_tripped(&wd)?;
                Ok(res)
            })?,
        )?;
    }

    // 2. Wrap `xpcall` (also guards the error handler so a hostile `msgh` cannot spin after abort)
    let orig_xpcall: Function = globals.get("xpcall")?;
    {
        let wd = watchdog.clone();
        globals.set(
            "xpcall",
            lua.create_function(move |lua, mut args: MultiValue| {
                check_watchdog_not_tripped(&wd)?;
                let target = args.pop_front().ok_or_else(|| {
                    mlua::Error::RuntimeError("bad argument #1 to 'xpcall' (value expected)".into())
                })?;
                let msgh = args.pop_front().ok_or_else(|| {
                    mlua::Error::RuntimeError(
                        "bad argument #2 to 'xpcall' (function expected)".into(),
                    )
                })?;
                let msgh_fn = match msgh {
                    Value::Function(f) => f,
                    _ => {
                        return Err(mlua::Error::RuntimeError(
                            "bad argument #2 to 'xpcall' (function expected)".into(),
                        ));
                    }
                };
                let wd_msgh = wd.clone();
                let guarded_msgh = lua.create_function(move |_, err_val: Value| {
                    check_watchdog_not_tripped(&wd_msgh)?;
                    msgh_fn.call::<Value>(err_val)
                })?;
                let mut call_args = MultiValue::new();
                call_args.push_back(target);
                call_args.push_back(Value::Function(guarded_msgh));
                for rest in args {
                    call_args.push_back(rest);
                }
                let res: MultiValue = orig_xpcall.call(call_args)?;
                check_watchdog_not_tripped(&wd)?;
                Ok(res)
            })?,
        )?;
    }

    // 3. Wrap `coroutine.create`, `coroutine.resume`, and `coroutine.wrap`
    let coro_tbl: Table = globals.get("coroutine")?;
    let orig_create: Function = coro_tbl.get("create")?;
    let orig_resume: Function = coro_tbl.get("resume")?;

    {
        let wd = watchdog.clone();
        let orig_create_c = orig_create.clone();
        coro_tbl.set(
            "create",
            lua.create_function(move |_, func: Function| {
                check_watchdog_not_tripped(&wd)?;
                // Hooked when it is resumed, not here: see `attach_watchdog_hook`.
                orig_create_c.call::<Thread>(func)
            })?,
        )?;
    }

    {
        let wd = watchdog.clone();
        let orig_resume_c = orig_resume.clone();
        coro_tbl.set(
            "resume",
            lua.create_function(move |lua, args: MultiValue| {
                check_watchdog_not_tripped(&wd)?;
                if let Some(Value::Thread(target)) = args.front() {
                    attach_watchdog_hook(target, &wd);
                }
                let res = orig_resume_c.call::<MultiValue>(args);
                hook_current_thread(lua, &wd);
                let res = res?;
                check_watchdog_not_tripped(&wd)?;
                Ok(res)
            })?,
        )?;
    }

    {
        let wd = watchdog.clone();
        coro_tbl.set(
            "wrap",
            lua.create_function(move |lua, func: Function| {
                check_watchdog_not_tripped(&wd)?;
                let thread: Thread = orig_create.call(func)?;
                let wd_inner = wd.clone();
                let orig_resume_inner = orig_resume.clone();
                lua.create_function(move |lua, args: MultiValue| {
                    check_watchdog_not_tripped(&wd_inner)?;
                    let mut resume_args = MultiValue::new();
                    resume_args.push_back(Value::Thread(thread.clone()));
                    for a in args {
                        resume_args.push_back(a);
                    }
                    attach_watchdog_hook(&thread, &wd_inner);
                    let out = orig_resume_inner.call::<MultiValue>(resume_args);
                    hook_current_thread(lua, &wd_inner);
                    let mut out = out?;
                    check_watchdog_not_tripped(&wd_inner)?;
                    let ok = matches!(out.pop_front(), Some(Value::Boolean(true)));
                    if !ok {
                        let msg = match out.pop_front() {
                            Some(Value::String(s)) => s.to_string_lossy().to_string(),
                            Some(other) => format!("{other:?}"),
                            None => "coroutine error".to_owned(),
                        };
                        return Err(mlua::Error::RuntimeError(msg));
                    }
                    Ok(out)
                })
            })?,
        )?;
    }

    Ok(())
}

/// Blocks `__gc` / `__close` metamethod registration in `setmetatable` and freezes the shared
/// `string` metatable so untrusted scripts cannot hang `gc_step_kbytes` / VM drop or tamper with
/// string method dispatch (`SEC-04`).
fn install_metatable_and_finalizer_guards(
    lua: &Lua,
    watchdog: &Arc<WatchdogState>,
) -> mlua::Result<()> {
    // 1. Freeze the shared string metatable so scripts cannot overwrite `getmetatable("").__index`
    //    or attach `__gc` to strings.
    lua.load(
        r#"
        local mt = getmetatable("")
        if type(mt) == "table" then
            mt.__metatable = "protected"
        end
        "#,
    )
    .set_name("=@cta_freeze_string_mt")
    .set_mode(mlua::ChunkMode::Text)
    .exec()?;

    // 2. Wrap `setmetatable(t, mt)` to reject `__gc` and `__close` keys.
    let globals = lua.globals();
    let orig_setmt: Function = globals.get("setmetatable")?;
    let wd = watchdog.clone();
    globals.set(
        "setmetatable",
        lua.create_function(move |_, (tbl, mt): (Table, Value)| {
            check_watchdog_not_tripped(&wd)?;
            if let Value::Table(ref mt_tbl) = mt {
                let has_gc = !matches!(mt_tbl.raw_get::<Value>("__gc")?, Value::Nil);
                let has_close = !matches!(mt_tbl.raw_get::<Value>("__close")?, Value::Nil);
                if has_gc || has_close {
                    return Err(mlua::Error::RuntimeError(
                        "__gc and __close metamethods are forbidden by the Lua sandbox".to_owned(),
                    ));
                }
            }
            orig_setmt.call::<Table>((tbl, mt))
        })?,
    )?;

    Ok(())
}

/// Validates haystack length, pattern length, capture count, wildcard quantifiers, and
/// adjacent/total repetition quantifiers to prevent exponential C-level Lua pattern backtracking
/// from starving the server tick without hitting `LUA_MASKCOUNT`.
fn validate_pattern_call(
    haystack_len: usize,
    pattern: &[u8],
    plain: bool,
    op_name: &str,
) -> mlua::Result<()> {
    if plain {
        if haystack_len > MAX_STRING_PLAIN_INPUT_LEN {
            return Err(mlua::Error::RuntimeError(format!(
                "{op_name} plain input length {haystack_len} exceeds sandbox limit {MAX_STRING_PLAIN_INPUT_LEN}"
            )));
        }
        if pattern.len() > MAX_STRING_PLAIN_INPUT_LEN {
            return Err(mlua::Error::RuntimeError(format!(
                "{op_name} plain needle length exceeds sandbox limit"
            )));
        }
        return Ok(());
    }
    if haystack_len > MAX_STRING_PATTERN_INPUT_LEN {
        return Err(mlua::Error::RuntimeError(format!(
            "{op_name} input length {haystack_len} exceeds sandbox limit {MAX_STRING_PATTERN_INPUT_LEN}"
        )));
    }
    if pattern.len() > MAX_STRING_PATTERN_LEN {
        return Err(mlua::Error::RuntimeError(format!(
            "{op_name} pattern length {} exceeds sandbox limit {MAX_STRING_PATTERN_LEN}",
            pattern.len()
        )));
    }

    let mut unbounded_quantifiers = 0usize;
    let mut total_quantifiers = 0usize;
    let mut wildcard_quantifiers = 0usize;
    let mut captures = 0usize;
    // `%bxy` and back-references `%1`..`%9` scan up to the whole input per attempt.
    let mut linear_items = 0u32;
    let mut in_char_class = false;
    let mut prev_was_quantified = false;
    let mut prev_was_optional = false;
    let mut prev_atom_can_quantify = false;
    let mut prev_atom_is_wildcard = false;
    let mut i = 0usize;

    while i < pattern.len() {
        let b = pattern[i];
        if in_char_class {
            if b == b'%' {
                i = i.saturating_add(2);
                continue;
            }
            if b == b']' {
                in_char_class = false;
                prev_atom_can_quantify = true;
                prev_atom_is_wildcard = false;
            }
            i += 1;
            continue;
        }

        if b == b'%' {
            // Escaped literal or character class (`%s`, `%d`, `%w`, etc.) — single pattern atom.
            if prev_was_quantified {
                if pattern
                    .get(i + 2)
                    .is_some_and(|&next| matches!(next, b'*' | b'+' | b'-'))
                {
                    return Err(mlua::Error::RuntimeError(format!(
                        "{op_name} pattern rejects consecutive repetition quantifiers"
                    )));
                }
                prev_was_quantified = false;
            }
            prev_was_optional = false;
            prev_atom_can_quantify = true;
            prev_atom_is_wildcard = false;
            match pattern.get(i + 1) {
                Some(b'b') => {
                    linear_items += 1;
                    prev_atom_can_quantify = false;
                    i = i.saturating_add(4);
                    continue;
                }
                Some(b'1'..=b'9') => {
                    linear_items += 1;
                    prev_atom_can_quantify = false;
                }
                _ => {}
            }
            i = i.saturating_add(2);
            continue;
        }
        if b == b'[' {
            in_char_class = true;
            prev_was_optional = false;
            prev_atom_can_quantify = false;
            prev_atom_is_wildcard = false;
            // Leading `^` or `]` right after `[` is part of the class definition.
            i += 1;
            if pattern.get(i) == Some(&b'^') {
                i += 1;
            }
            if pattern.get(i) == Some(&b']') {
                i += 1;
            }
            continue;
        }
        if b == b'(' {
            captures += 1;
            if captures > MAX_STRING_PATTERN_CAPTURES {
                return Err(mlua::Error::RuntimeError(format!(
                    "{op_name} pattern exceeds max capture limit ({MAX_STRING_PATTERN_CAPTURES})"
                )));
            }
            prev_was_optional = false;
            prev_atom_can_quantify = false;
            prev_atom_is_wildcard = false;
            i += 1;
            continue;
        }
        if b == b')' {
            prev_was_optional = false;
            prev_atom_can_quantify = false;
            prev_atom_is_wildcard = false;
            i += 1;
            continue;
        }
        if matches!(b, b'*' | b'+' | b'-') && prev_atom_can_quantify {
            if prev_was_quantified {
                return Err(mlua::Error::RuntimeError(format!(
                    "{op_name} pattern rejects consecutive repetition quantifiers"
                )));
            }
            unbounded_quantifiers += 1;
            total_quantifiers += 1;
            if unbounded_quantifiers > MAX_STRING_PATTERN_QUANTIFIERS
                || total_quantifiers > MAX_STRING_PATTERN_TOTAL_QUANTIFIERS
            {
                return Err(mlua::Error::RuntimeError(format!(
                    "{op_name} pattern exceeds max quantifier limit ({MAX_STRING_PATTERN_QUANTIFIERS})"
                )));
            }
            if prev_atom_is_wildcard {
                wildcard_quantifiers += 1;
                if wildcard_quantifiers > MAX_STRING_WILDCARD_QUANTIFIERS {
                    return Err(mlua::Error::RuntimeError(format!(
                        "{op_name} pattern exceeds max wildcard quantifier limit ({MAX_STRING_WILDCARD_QUANTIFIERS})"
                    )));
                }
            }
            prev_was_quantified = true;
            prev_was_optional = false;
            prev_atom_can_quantify = false;
            prev_atom_is_wildcard = false;
            i += 1;
            continue;
        }
        if b == b'?' && prev_atom_can_quantify {
            if prev_was_optional {
                return Err(mlua::Error::RuntimeError(format!(
                    "{op_name} pattern rejects consecutive optional quantifiers"
                )));
            }
            total_quantifiers += 1;
            if total_quantifiers > MAX_STRING_PATTERN_TOTAL_QUANTIFIERS {
                return Err(mlua::Error::RuntimeError(format!(
                    "{op_name} pattern exceeds max quantifier limit ({MAX_STRING_PATTERN_TOTAL_QUANTIFIERS})"
                )));
            }
            prev_was_optional = true;
            prev_atom_can_quantify = false;
            prev_atom_is_wildcard = false;
            i += 1;
            continue;
        }

        // Literal character or `.` wildcard atom.
        if prev_was_quantified
            && pattern
                .get(i + 1)
                .is_some_and(|&next| matches!(next, b'*' | b'+' | b'-'))
        {
            return Err(mlua::Error::RuntimeError(format!(
                "{op_name} pattern rejects consecutive repetition quantifiers"
            )));
        }
        if prev_was_optional && pattern.get(i + 1) == Some(&b'?') {
            return Err(mlua::Error::RuntimeError(format!(
                "{op_name} pattern rejects consecutive optional quantifiers"
            )));
        }
        prev_was_quantified = false;
        prev_was_optional = false;
        prev_atom_can_quantify = !matches!(b, b'^' | b'$');
        prev_atom_is_wildcard = b == b'.';
        i += 1;
    }

    // Worst-case backtracking bound (`gmatch` ignores `^`, so it always tries every start).
    let n = haystack_len as u64 + 1;
    let anchored = pattern.first() == Some(&b'^') && op_name != "string.gmatch";
    let heavy = (unbounded_quantifiers as u32).saturating_add(linear_items);
    let optional = (total_quantifiers - unbounded_quantifiers) as u32;
    let steps = n
        .saturating_pow(heavy)
        .saturating_mul(if anchored { 1 } else { n })
        .saturating_mul(1u64.checked_shl(optional).unwrap_or(u64::MAX));
    if steps > MAX_STRING_PATTERN_STEPS {
        return Err(mlua::Error::RuntimeError(format!(
            "{op_name} pattern is too expensive for a {haystack_len}-byte input (worst case {steps} steps > sandbox limit {MAX_STRING_PATTERN_STEPS}); shorten the input or simplify the pattern"
        )));
    }
    Ok(())
}

/// Wraps `string.{find,match,gmatch,gsub,rep}` in place (protecting both `string.find(s, p)`
/// and `s:find(p)` via the shared string metatable `__index`!) and strips `string.dump`.
fn install_bounded_string_pattern_guards(
    lua: &Lua,
    watchdog: &Arc<WatchdogState>,
) -> mlua::Result<()> {
    let string_tbl: Table = lua.globals().get("string")?;
    // Strip `string.dump` so bytecode dumping is unavailable inside the sandbox (`SEC-04`).
    string_tbl.set("dump", Value::Nil)?;

    // Guard `string.find(s, pattern [, init [, plain]])`
    {
        let orig: Function = string_tbl.get("find")?;
        let wd = watchdog.clone();
        string_tbl.set(
            "find",
            lua.create_function(move |_, args: MultiValue| {
                wd.check_budget()?;
                let mut iter = args.iter();
                let s_len = match iter.next() {
                    Some(Value::String(s)) => s.as_bytes().len(),
                    Some(Value::Integer(_)) | Some(Value::Number(_)) => 32,
                    _ => 0,
                };
                let pat_bytes = match iter.next() {
                    Some(Value::String(p)) => p.as_bytes().to_vec(),
                    _ => Vec::new(),
                };
                let _init = iter.next();
                let plain = matches!(iter.next(), Some(Value::Boolean(true)));
                validate_pattern_call(s_len, &pat_bytes, plain, "string.find")?;
                orig.call::<MultiValue>(args)
            })?,
        )?;
    }

    // Guard `string.match(s, pattern [, init])`
    {
        let orig: Function = string_tbl.get("match")?;
        let wd = watchdog.clone();
        string_tbl.set(
            "match",
            lua.create_function(move |_, args: MultiValue| {
                wd.check_budget()?;
                let mut iter = args.iter();
                let s_len = match iter.next() {
                    Some(Value::String(s)) => s.as_bytes().len(),
                    Some(Value::Integer(_)) | Some(Value::Number(_)) => 32,
                    _ => 0,
                };
                let pat_bytes = match iter.next() {
                    Some(Value::String(p)) => p.as_bytes().to_vec(),
                    _ => Vec::new(),
                };
                validate_pattern_call(s_len, &pat_bytes, false, "string.match")?;
                orig.call::<MultiValue>(args)
            })?,
        )?;
    }

    // Guard `string.gmatch(s, pattern [, init])`
    {
        let orig: Function = string_tbl.get("gmatch")?;
        let wd = watchdog.clone();
        string_tbl.set(
            "gmatch",
            lua.create_function(move |_, args: MultiValue| {
                wd.check_budget()?;
                let mut iter = args.iter();
                let s_len = match iter.next() {
                    Some(Value::String(s)) => s.as_bytes().len(),
                    Some(Value::Integer(_)) | Some(Value::Number(_)) => 32,
                    _ => 0,
                };
                let pat_bytes = match iter.next() {
                    Some(Value::String(p)) => p.as_bytes().to_vec(),
                    _ => Vec::new(),
                };
                validate_pattern_call(s_len, &pat_bytes, false, "string.gmatch")?;
                orig.call::<MultiValue>(args)
            })?,
        )?;
    }

    // Guard `string.gsub(s, pattern, repl [, n])` — bounds string, table, AND function replacements!
    {
        let orig: Function = string_tbl.get("gsub")?;
        let wd = watchdog.clone();
        string_tbl.set(
            "gsub",
            lua.create_function(move |lua, mut args: MultiValue| {
                wd.check_budget()?;
                let Some(s_val) = args.pop_front() else {
                    return orig.call::<MultiValue>(args);
                };
                let Some(pat_val) = args.pop_front() else {
                    let mut fwd = MultiValue::new();
                    fwd.push_back(s_val);
                    return orig.call::<MultiValue>(fwd);
                };
                let Some(repl_val) = args.pop_front() else {
                    let mut fwd = MultiValue::new();
                    fwd.push_back(s_val);
                    fwd.push_back(pat_val);
                    return orig.call::<MultiValue>(fwd);
                };

                let s_len = match &s_val {
                    Value::String(s) => s.as_bytes().len(),
                    Value::Integer(i) => i.to_string().len(),
                    Value::Number(_) => 32,
                    _ => 0,
                };
                let pat_bytes = match &pat_val {
                    Value::String(p) => p.as_bytes().to_vec(),
                    _ => Vec::new(),
                };
                validate_pattern_call(s_len, &pat_bytes, false, "string.gsub")?;

                let guarded_repl = match repl_val {
                    Value::String(_) | Value::Integer(_) | Value::Number(_) => {
                        let rlen = match &repl_val {
                            Value::String(r) => r.as_bytes().len(),
                            Value::Integer(i) => i.to_string().len(),
                            Value::Number(_) => 32,
                            _ => 0,
                        };
                        if rlen > MAX_STRING_GSUB_REPL_BYTES {
                            return Err(mlua::Error::RuntimeError(format!(
                                "string.gsub replacement length {rlen} exceeds sandbox limit {MAX_STRING_GSUB_REPL_BYTES}"
                            )));
                        }
                        let max_growth = s_len.saturating_add(1).saturating_mul(rlen);
                        if max_growth > MAX_STRING_REP_BYTES {
                            return Err(mlua::Error::RuntimeError(format!(
                                "string.gsub potential output size {max_growth} exceeds sandbox limit {MAX_STRING_REP_BYTES}"
                            )));
                        }
                        repl_val
                    }
                    Value::Function(cb) => {
                        let acc = Arc::new(AtomicUsize::new(s_len));
                        let wd_cb = wd.clone();
                        Value::Function(lua.create_function(move |_, cb_args: MultiValue| {
                            wd_cb.check_budget()?;
                            let out: Value = cb.call(cb_args)?;
                            wd_cb.check_budget()?;
                            let add = match &out {
                                Value::String(s) => s.as_bytes().len(),
                                Value::Integer(i) => i.to_string().len(),
                                Value::Number(_) => 32,
                                _ => 0,
                            };
                            let total = acc.fetch_add(add, Ordering::Relaxed).saturating_add(add);
                            if total > MAX_STRING_REP_BYTES {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "string.gsub callback output size {total} exceeds sandbox limit {MAX_STRING_REP_BYTES}"
                                )));
                            }
                            Ok(out)
                        })?)
                    }
                    Value::Table(tbl) => {
                        let acc = Arc::new(AtomicUsize::new(s_len));
                        let wd_tbl = wd.clone();
                        Value::Function(lua.create_function(move |_, cb_args: MultiValue| {
                            wd_tbl.check_budget()?;
                            let key = cb_args.front().cloned().unwrap_or(Value::Nil);
                            let out: Value = tbl.get(key)?;
                            let add = match &out {
                                Value::String(s) => s.as_bytes().len(),
                                Value::Integer(i) => i.to_string().len(),
                                Value::Number(_) => 32,
                                _ => 0,
                            };
                            let total = acc.fetch_add(add, Ordering::Relaxed).saturating_add(add);
                            if total > MAX_STRING_REP_BYTES {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "string.gsub table output size {total} exceeds sandbox limit {MAX_STRING_REP_BYTES}"
                                )));
                            }
                            Ok(out)
                        })?)
                    }
                    other => other,
                };

                let mut fwd = MultiValue::new();
                fwd.push_back(s_val);
                fwd.push_back(pat_val);
                fwd.push_back(guarded_repl);
                for rest in args {
                    fwd.push_back(rest);
                }
                let res = orig.call::<MultiValue>(fwd)?;
                check_watchdog_not_tripped(&wd)?;
                Ok(res)
            })?,
        )?;
    }

    // Guard `string.rep(s, n [, sep])` — reject string coercion on `n` (e.g. `"0x200000"`)!
    {
        let orig: Function = string_tbl.get("rep")?;
        let wd = watchdog.clone();
        string_tbl.set(
            "rep",
            lua.create_function(move |_, args: MultiValue| {
                check_watchdog_not_tripped(&wd)?;
                let mut iter = args.iter();
                let s_len = match iter.next() {
                    Some(Value::String(s)) => s.as_bytes().len(),
                    Some(Value::Integer(i)) => i.to_string().len(),
                    Some(Value::Number(_)) => 32,
                    _ => 0,
                };
                let n = match iter.next() {
                    Some(Value::Integer(i)) => {
                        if *i <= 0 {
                            0
                        } else {
                            *i as usize
                        }
                    }
                    Some(Value::Number(f)) => {
                        if !f.is_finite() {
                            return Err(mlua::Error::RuntimeError(
                                "string.rep count must be a finite number".to_owned(),
                            ));
                        }
                        if *f <= 0.0 {
                            0
                        } else if *f > (MAX_STRING_REP_BYTES as f64) {
                            MAX_STRING_REP_BYTES.saturating_add(1)
                        } else {
                            *f as usize
                        }
                    }
                    _ => {
                        return Err(mlua::Error::RuntimeError(
                            "string.rep count must be an integer or finite number (string coercion is forbidden)".to_owned(),
                        ));
                    }
                };
                let sep_len = match iter.next() {
                    Some(Value::String(sep)) => sep.as_bytes().len(),
                    Some(Value::Integer(i)) => i.to_string().len(),
                    Some(Value::Number(_)) => 32,
                    _ => 0,
                };
                let total = s_len
                    .saturating_mul(n)
                    .saturating_add(sep_len.saturating_mul(n.saturating_sub(1)));
                if total > MAX_STRING_REP_BYTES {
                    return Err(mlua::Error::RuntimeError(format!(
                        "string.rep output size {total} exceeds sandbox limit {MAX_STRING_REP_BYTES}"
                    )));
                }
                orig.call::<MultiValue>(args)
            })?,
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod io_credit_tests {
    use super::*;

    #[test]
    fn blocking_db_time_does_not_count_against_the_cpu_watchdog() {
        let wd = WatchdogState::new(500, 2_000);
        let _guard = wd.arm(None);
        // A 5 ms synchronous database write (slow disk) inside a 2 ms budget.
        let started = Instant::now();
        std::thread::sleep(std::time::Duration::from_millis(5));
        credit_native_io(started);
        assert!(wd.check_budget().is_ok(), "I/O time tripped the watchdog");
        // Uncredited time still counts.
        std::thread::sleep(std::time::Duration::from_millis(3));
        assert!(
            wd.check_budget().is_err(),
            "CPU time must still trip the watchdog"
        );
    }
}
