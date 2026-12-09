//! Clean-room RAGE9 Script-VM Native Dispatch Hook & Bounded Script-Thread Native Invoker.
//!
//! Hooks the AOB-resolved `script_vm_native_dispatch_site` (`lea rcx, [rsp+0xa8]; vzeroupper;
//! call r15`) using `americasm_hook::EntryDetour::install_safe` (W^X trampoline, zero RWX,
//! `ffi_guard` panic-protected) to drain bounded native invocations on the game's live script
//! thread with handler-prologue hash verification.
//!
//! Strictly SP-dormant: installs zero hooks and rejects enqueues when `mp_enabled == false`.

#![deny(unsafe_op_in_unsafe_fn)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use americasm_hook::{EntryDetour, HookRegs, ffi_guard};

use crate::process_mem::{MAX_USER_ADDR, MIN_USER_ADDR, ProcessMemory, SelfProcessMemory};

/// Maximum queued native calls waiting for the next script-VM dispatch tick.
pub const MAX_QUEUED_NATIVES: usize = 64;

/// Maximum queued native calls executed per single script-VM dispatch callback
/// to keep frame time strictly bounded.
pub const MAX_DRAIN_PER_TICK: usize = 16;

/// Maximum 64-bit argument slots supported per native call.
pub const MAX_NATIVE_ARGS: usize = 16;

/// Number of prologue bytes inspected when extracting a RAGE9 native handler's 64-bit hash.
pub const NATIVE_PROLOGUE_SCAN_LEN: usize = 48;

/// RAGE9 `scrNativeCallContext` passed in `RCX` to every native handler.
#[repr(C, align(16))]
#[derive(Debug)]
pub struct NativeCallContext {
    pub return_value: *mut u64,
    pub arg_count: u32,
    pub _pad0: u32,
    pub args: *const u64,
    pub data_count: i32,
    pub _pad1: u32,
    pub scratch_ptrs: [usize; 4],
    pub scratch_vecs: [[f32; 4]; 4],
}

const _: () = assert!(std::mem::align_of::<NativeCallContext>() == 16);
const _: () = assert!(std::mem::offset_of!(NativeCallContext, return_value) == 0x00);
const _: () = assert!(std::mem::offset_of!(NativeCallContext, arg_count) == 0x08);
const _: () = assert!(std::mem::offset_of!(NativeCallContext, args) == 0x10);
const _: () = assert!(std::mem::offset_of!(NativeCallContext, data_count) == 0x18);

/// Outcome stored in a queued native call's completion slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NativeCallOutcome {
    /// Native handler executed cleanly; contains the 3-slot (24-byte) return buffer.
    Ok([u64; 3]),
    /// Handler prologue hash did not match `expected_hash`; handler was NOT called.
    HashMismatch {
        expected: u64,
        actual: Option<u64>,
    },
    /// Handler address failed pointer sanity validation.
    InvalidHandler,
    /// Bounded queue was at capacity (`MAX_QUEUED_NATIVES`).
    QueueFull,
    /// Native invoker is inactive (SP-dormant or detached).
    Inactive,
}

/// Shared completion handle returned by [`NativeCallQueue::enqueue_native`].
pub type NativeCallResultHandle = Arc<Mutex<Option<NativeCallOutcome>>>;

/// Single queued native invocation destined for execution on the game's script thread.
#[derive(Clone, Debug)]
pub struct QueuedNativeCall {
    pub handler_addr: usize,
    pub expected_hash: Option<u64>,
    pub args: [u64; MAX_NATIVE_ARGS],
    pub arg_count: usize,
    pub result_slot: NativeCallResultHandle,
}

/// Extracts a RAGE9 native handler's 64-bit hash from its x86-64 prologue via [`ProcessMemory`].
///
/// Looks first for the canonical `mov rcx, imm64; mov [rax], rcx` (`48 B9 <imm64> 48 89 08`)
/// sequence, then falls back to any `mov rcx, imm64` (`48 B9 <imm64>`) within the first
/// [`NATIVE_PROLOGUE_SCAN_LEN`] bytes.
pub fn extract_handler_prologue_hash<M: ProcessMemory>(
    mem: &M,
    handler_addr: usize,
) -> Option<u64> {
    let bytes = mem.read_array::<NATIVE_PROLOGUE_SCAN_LEN>(handler_addr)?;

    // Pass 1: exact `mov rcx, imm64; mov [rax], rcx` (`48 B9 <8B> 48 89 08`).
    for win in bytes.windows(13) {
        if win[0] == 0x48
            && win[1] == 0xB9
            && win[10] == 0x48
            && win[11] == 0x89
            && win[12] == 0x08
        {
            let mut raw = [0u8; 8];
            raw.copy_from_slice(&win[2..10]);
            return Some(u64::from_le_bytes(raw));
        }
    }

    // Pass 2: general `mov rcx, imm64` (`48 B9 <8B>`).
    for win in bytes.windows(10) {
        if win[0] == 0x48 && win[1] == 0xB9 {
            let mut raw = [0u8; 8];
            raw.copy_from_slice(&win[2..10]);
            return Some(u64::from_le_bytes(raw));
        }
    }

    None
}

/// Verifies that `handler_addr`'s prologue embeds `expected_hash` via [`ProcessMemory`].
#[inline]
pub fn verify_handler_prologue_hash<M: ProcessMemory>(
    mem: &M,
    handler_addr: usize,
    expected_hash: u64,
) -> bool {
    extract_handler_prologue_hash(mem, handler_addr) == Some(expected_hash)
}

#[inline]
fn is_plausible_handler_addr(addr: usize) -> bool {
    (MIN_USER_ADDR..=MAX_USER_ADDR).contains(&addr)
}

/// Bounded FIFO queue for script-thread native invocations.
///
/// Separated from the global singleton so unit tests can exercise queuing, bounds,
/// prologue-hash verification, SP dormancy, and execution deterministically.
#[derive(Debug, Default)]
pub struct NativeCallQueue {
    queue: VecDeque<QueuedNativeCall>,
}

impl NativeCallQueue {
    /// Creates an empty native call queue.
    pub fn new() -> Self {
        Self {
            queue: VecDeque::with_capacity(MAX_QUEUED_NATIVES),
        }
    }

    /// Number of pending calls currently queued.
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// Returns `true` when no native calls are queued.
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Clears all pending calls, completing them with [`NativeCallOutcome::Inactive`].
    pub fn clear_with_inactive(&mut self) {
        while let Some(item) = self.queue.pop_front() {
            if let Ok(mut slot) = item.result_slot.lock() {
                *slot = Some(NativeCallOutcome::Inactive);
            }
        }
    }

    /// Enqueues a native call when `active == true` and capacity permits.
    pub fn enqueue_native(
        &mut self,
        active: bool,
        handler_addr: usize,
        expected_hash: Option<u64>,
        args: &[u64],
    ) -> Result<NativeCallResultHandle, NativeCallOutcome> {
        if !active {
            return Err(NativeCallOutcome::Inactive);
        }
        if !is_plausible_handler_addr(handler_addr) || args.len() > MAX_NATIVE_ARGS {
            return Err(NativeCallOutcome::InvalidHandler);
        }
        if self.queue.len() >= MAX_QUEUED_NATIVES {
            return Err(NativeCallOutcome::QueueFull);
        }

        let mut arg_buf = [0u64; MAX_NATIVE_ARGS];
        arg_buf[..args.len()].copy_from_slice(args);
        let result_slot = Arc::new(Mutex::new(None));
        self.queue.push_back(QueuedNativeCall {
            handler_addr,
            expected_hash,
            args: arg_buf,
            arg_count: args.len(),
            result_slot: Arc::clone(&result_slot),
        });
        Ok(result_slot)
    }

    /// Drains up to `max_calls` queued entries, verifying each handler's prologue hash via `mem`
    /// (when `expected_hash` is `Some`) before invoking `exec_fn`.
    ///
    /// Returns the number of calls actually executed (excluding hash mismatches / invalid entries).
    pub fn drain_with<M, F>(
        &mut self,
        active: bool,
        max_calls: usize,
        mem: &M,
        mut exec_fn: F,
    ) -> usize
    where
        M: ProcessMemory,
        F: FnMut(usize, &mut NativeCallContext),
    {
        if !active || max_calls == 0 {
            return 0;
        }
        let mut executed = 0usize;
        let limit = max_calls.min(MAX_DRAIN_PER_TICK);
        for _ in 0..limit {
            let Some(item) = self.queue.pop_front() else {
                break;
            };
            if !is_plausible_handler_addr(item.handler_addr) {
                if let Ok(mut slot) = item.result_slot.lock() {
                    *slot = Some(NativeCallOutcome::InvalidHandler);
                }
                continue;
            }
            if let Some(expected) = item.expected_hash {
                let actual = extract_handler_prologue_hash(mem, item.handler_addr);
                if actual != Some(expected) {
                    if let Ok(mut slot) = item.result_slot.lock() {
                        *slot = Some(NativeCallOutcome::HashMismatch { expected, actual });
                    }
                    continue;
                }
            }

            let mut ret_buf = [0u64; 3];
            let mut ctx = NativeCallContext {
                return_value: ret_buf.as_mut_ptr(),
                arg_count: item.arg_count as u32,
                _pad0: 0,
                args: item.args.as_ptr(),
                data_count: 0,
                _pad1: 0,
                scratch_ptrs: [0; 4],
                scratch_vecs: [[0.0; 4]; 4],
            };
            exec_fn(item.handler_addr, &mut ctx);
            executed += 1;
            if let Ok(mut slot) = item.result_slot.lock() {
                *slot = Some(NativeCallOutcome::Ok(ret_buf));
            }
        }
        executed
    }
}

static NATIVE_INVOKER_ACTIVE: AtomicBool = AtomicBool::new(false);
static NATIVE_DISPATCH_HITS: AtomicU64 = AtomicU64::new(0);
static NATIVE_EXECUTED_COUNT: AtomicU64 = AtomicU64::new(0);
static GLOBAL_NATIVE_QUEUE: OnceLock<Mutex<NativeCallQueue>> = OnceLock::new();

fn global_queue() -> &'static Mutex<NativeCallQueue> {
    GLOBAL_NATIVE_QUEUE.get_or_init(|| Mutex::new(NativeCallQueue::new()))
}

/// Returns `true` when the MP script-VM native invoker hook is actively installed.
#[inline]
pub fn is_active() -> bool {
    NATIVE_INVOKER_ACTIVE.load(Ordering::Acquire)
}

/// Lock-free deactivation signal safe to call from `DllMain(DLL_PROCESS_DETACH)`.
pub fn deactivate_lockfree() {
    NATIVE_INVOKER_ACTIVE.store(false, Ordering::Release);
}

/// Total times the hooked RAGE9 script-VM native dispatch site has fired in this session.
pub fn dispatched_count() -> u64 {
    NATIVE_DISPATCH_HITS.load(Ordering::Relaxed)
}

/// Total queued native calls executed on the script thread in this session.
pub fn executed_count() -> u64 {
    NATIVE_EXECUTED_COUNT.load(Ordering::Relaxed)
}

/// Enqueues a native call onto the global script-thread native invoker queue.
///
/// Rejects immediately with [`NativeCallOutcome::Inactive`] in Singleplayer or after detach.
pub fn enqueue_native(
    handler_addr: usize,
    expected_hash: Option<u64>,
    args: &[u64],
) -> Result<NativeCallResultHandle, NativeCallOutcome> {
    if !is_active() {
        return Err(NativeCallOutcome::Inactive);
    }
    let Ok(mut q) = global_queue().lock() else {
        return Err(NativeCallOutcome::Inactive);
    };
    q.enqueue_native(is_active(), handler_addr, expected_hash, args)
}

/// Drains up to [`MAX_DRAIN_PER_TICK`] queued native calls on the current (script) thread.
///
/// # Safety
/// Must only be invoked on a live RAGE9 script VM thread (e.g., from the native dispatch hook)
/// where queued `handler_addr` pointers are valid Win64 `extern "C" fn(*mut NativeCallContext)`
/// entry points.
pub unsafe fn drain_on_script_thread() -> usize {
    if !is_active() {
        return 0;
    }
    // Use `try_lock` so we NEVER block the game's script VM thread if another thread holds the queue.
    let Ok(mut q) = global_queue().try_lock() else {
        return 0;
    };
    if q.is_empty() {
        return 0;
    }
    let mem = SelfProcessMemory::new();
    let count = q.drain_with(true, MAX_DRAIN_PER_TICK, &mem, |handler_addr, ctx| {
        type NativeHandlerFn = unsafe extern "C" fn(*mut NativeCallContext);
        // SAFETY: caller guarantees `handler_addr` is a verified RAGE9 native handler entry point
        // and we are executing on the live RAGE9 script VM thread.
        let handler: NativeHandlerFn = unsafe { std::mem::transmute(handler_addr) };
        unsafe { handler(ctx as *mut NativeCallContext) };
    });
    if count > 0 {
        NATIVE_EXECUTED_COUNT.fetch_add(count as u64, Ordering::Relaxed);
    }
    count
}

fn native_dispatch_hook_cb(_regs: &mut HookRegs, _user_data: usize) {
    ffi_guard("asi::script_vm_native_dispatch", (), || {
        if !NATIVE_INVOKER_ACTIVE.load(Ordering::Acquire) {
            return;
        }
        NATIVE_DISPATCH_HITS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: invoked directly inside the RAGE9 script VM native dispatch loop on the script thread.
        let _ = unsafe { drain_on_script_thread() };
    });
}

/// Owned handle to the AOB-resolved RAGE9 script-VM native dispatch hook.
///
/// Automatically restores original bytes and deactivates on [`Self::uninstall`] or [`Drop`].
pub struct NativeInvoker {
    detour: Option<EntryDetour>,
    dispatch_site: usize,
}

impl NativeInvoker {
    /// Installs the panic-safe, W^X `EntryDetour` on `script_vm_native_dispatch_site`
    /// when `mp_enabled == true`.
    ///
    /// Strictly SP-dormant (`mp_enabled == false` installs zero hooks and returns `None`).
    /// Non-fatal when `dispatch_site_rva` is absent or hooking fails.
    ///
    /// # Safety
    /// `title_base` and `dispatch_site_rva` must refer to a verified mapped RAGE9 title image.
    pub unsafe fn install(
        title_base: usize,
        dispatch_site_rva: Option<usize>,
        mp_enabled: bool,
    ) -> Option<Self> {
        if !mp_enabled {
            NATIVE_INVOKER_ACTIVE.store(false, Ordering::Release);
            return None;
        }
        let rva = dispatch_site_rva?;
        let site = title_base.wrapping_add(rva);
        if !is_plausible_handler_addr(site) {
            return None;
        }

        NATIVE_DISPATCH_HITS.store(0, Ordering::Relaxed);
        NATIVE_EXECUTED_COUNT.store(0, Ordering::Relaxed);
        NATIVE_INVOKER_ACTIVE.store(true, Ordering::Release);

        // SAFETY: `site` is the AOB-verified `lea rcx, [rsp+0xa8]` (8-byte position-independent
        // instruction) immediately preceding `vzeroupper; call r15` in the RAGE9 script VM.
        match unsafe {
            EntryDetour::install_safe(
                site,
                "asi::script_vm_native_dispatch",
                native_dispatch_hook_cb,
                0,
            )
        } {
            Ok(detour) => {
                crate::diag_log::log(
                    "native_invoker",
                    &format!("installed=true site=0x{site:x} rva=0x{rva:x}"),
                );
                Some(Self {
                    detour: Some(detour),
                    dispatch_site: site,
                })
            }
            Err(err) => {
                NATIVE_INVOKER_ACTIVE.store(false, Ordering::Release);
                crate::diag_log::log(
                    "native_invoker",
                    &format!("installed=false site=0x{site:x} err={err:?}"),
                );
                None
            }
        }
    }

    /// Returns the absolute address of the hooked native dispatch site.
    pub fn dispatch_site(&self) -> usize {
        self.dispatch_site
    }

    /// Cleanly disables the invoker, unhooks the detour (restoring original bytes),
    /// and flushes any pending queued calls with [`NativeCallOutcome::Inactive`].
    pub fn uninstall(&mut self) {
        NATIVE_INVOKER_ACTIVE.store(false, Ordering::Release);
        if let Some(mut detour) = self.detour.take() {
            let _ = detour.unhook();
        }
        if let Ok(mut q) = global_queue().lock() {
            q.clear_with_inactive();
        }
    }
}

impl Drop for NativeInvoker {
    fn drop(&mut self) {
        self.uninstall();
    }
}
