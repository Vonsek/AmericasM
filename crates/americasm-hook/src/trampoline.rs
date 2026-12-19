//! ±2 GiB `VirtualAlloc` near-trampoline allocator and atomic x64 code patcher (Windows x64).

use std::ptr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use thiserror::Error;

/// Optional host-supplied ±2 GiB near trampoline memory allocator callback (`HostAbi::near_alloc`).
pub type NearAllocCallback = unsafe extern "C" fn(near_target: usize, size: usize) -> *mut u8;

static HOST_NEAR_ALLOC: AtomicUsize = AtomicUsize::new(0);
static PATCH_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static RETIRED_TRAMPOLINES: OnceLock<Mutex<Vec<RetiredTrampoline>>> = OnceLock::new();

#[allow(dead_code)]
struct RetiredTrampoline {
    addr: usize,
    cap: usize,
}

/// Registers (or clears when `None`) a host-provided ±2 GiB near trampoline allocator callback.
///
/// When registered, [`TrampolineMem::allocate_and_seal`] invokes this callback first and falls
/// back to the built-in `VirtualQuery`/`VirtualAlloc` scanner if the callback returns null or
/// an address outside ±2 GiB signed `rel32` range.
pub fn register_near_allocator(alloc_fn: Option<NearAllocCallback>) {
    let raw = alloc_fn.map_or(0, |f| f as usize);
    HOST_NEAR_ALLOC.store(raw, Ordering::Release);
}

/// Returns the number of retired trampoline pages currently kept mapped to prevent code-page UAF.
pub fn retired_trampoline_count() -> usize {
    RETIRED_TRAMPOLINES
        .get()
        .and_then(|m| m.lock().ok())
        .map_or(0, |g| g.len())
}

/// Errors returned while allocating trampolines or installing/restoring hooks.
#[derive(Debug, Error)]
pub enum HookError {
    #[error("americasm-hook requires Windows x86_64")]
    UnsupportedPlatform,
    #[error("failed to allocate trampoline memory within ±2 GiB of 0x{target:016x}")]
    AllocNearFailed { target: usize },
    #[error("target 0x{target:016x} is out of ±2 GiB rel32 range from 0x{from:016x}")]
    Rel32OutOfRange { from: usize, target: usize },
    #[error("expected 0xE8 CALL opcode at 0x{addr:016x}, found 0x{actual:02x}")]
    NotACallSite { addr: usize, actual: u8 },
    #[error("VirtualProtect failed at 0x{addr:016x} (os error {code})")]
    ProtectFailed { addr: usize, code: u32 },
    #[error("could not decode >= 5-byte instruction boundary at 0x{addr:016x}")]
    InvalidPrologue { addr: usize },
    #[error(
        "prologue at 0x{addr:016x} contains PC-relative instruction that cannot be trivially copied"
    )]
    PcRelativePrologue { addr: usize },
    #[error("unreadable or unmapped code range [0x{addr:016x}, +0x{len:x})")]
    UnreadableCode { addr: usize, len: usize },
    #[error("peer thread remained inside patch window at 0x{addr:016x} or thread snapshot failed")]
    PeerThreadInPatchWindow { addr: usize },
    #[error("process exceeded maximum suspendable peer thread table ({max})")]
    TooManyThreads { max: usize },
    #[error("another program already patched 0x{addr:016x} ({kind:?}); leaving it alone")]
    ForeignPatch {
        addr: usize,
        kind: crate::clash::ForeignPatchKind,
    },
}

/// Owned executable trampoline buffer allocated within ±2 GiB of a hook site.
///
/// On `Drop`, the executable page is **retired** (kept mapped RX for process lifetime) instead
/// of immediately calling `VirtualFree`, preventing code-page use-after-free if another thread
/// is still executing inside or returning through the trampoline concurrently with `unhook()`.
pub struct TrampolineMem {
    ptr: *mut u8,
    cap: usize,
}

// SAFETY: Trampoline memory is process-wide RX code once sealed.
unsafe impl Send for TrampolineMem {}
unsafe impl Sync for TrampolineMem {}

impl TrampolineMem {
    /// Allocates readable+writable memory within ±1.8 GiB of `near_target`, writes `code`,
    /// seals it `PAGE_EXECUTE_READ` (W^X), and flushes the CPU instruction cache.
    pub fn allocate_and_seal(near_target: usize, code: &[u8]) -> Result<Self, HookError> {
        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            let size = code.len().max(1);
            let mem = alloc_near_rw(near_target, size)?;
            // SAFETY: `mem.ptr` is freshly committed RW memory of at least `size` bytes.
            unsafe {
                ptr::copy_nonoverlapping(code.as_ptr(), mem.ptr, code.len());
            }
            seal_rx(mem.ptr as usize, size)?;
            Ok(mem)
        }
        #[cfg(not(all(windows, target_arch = "x86_64")))]
        {
            let _ = (near_target, code);
            Err(HookError::UnsupportedPlatform)
        }
    }

    #[inline]
    pub fn addr(&self) -> usize {
        self.ptr as usize
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.cap
    }
}

impl Drop for TrampolineMem {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // Retain the RX page mapped for the remainder of process lifetime so any peer thread
            // concurrently returning from or executing inside the trampoline never hits a UAF.
            let cell = RETIRED_TRAMPOLINES.get_or_init(|| Mutex::new(Vec::new()));
            if let Ok(mut retired) = cell.lock() {
                retired.push(RetiredTrampoline {
                    addr: self.ptr as usize,
                    cap: self.cap,
                });
            }
            self.ptr = ptr::null_mut();
        }
    }
}

/// Computes a signed `i32` relative displacement from `next_rip` to `target`.
pub fn rel32(next_rip: usize, target: usize) -> Result<i32, HookError> {
    let diff = (target as isize).wrapping_sub(next_rip as isize);
    i32::try_from(diff).map_err(|_| HookError::Rel32OutOfRange {
        from: next_rip,
        target,
    })
}

/// True when `patch_code` must suspend peers and check their `RIP` before writing: always for a
/// window that spans several original instructions, otherwise only when the patch is not one
/// aligned 8-byte store.
#[cfg_attr(not(all(windows, target_arch = "x86_64")), allow(dead_code))]
fn needs_peer_suspension(addr: usize, len: usize, spans_multiple_instructions: bool) -> bool {
    spans_multiple_instructions || !(len <= 8 && (addr & 7) == 0)
}

/// Registers one x64 `RUNTIME_FUNCTION` stored inside a sealed trampoline at
/// `base + runtime_function_off` (its RVAs are relative to `base`), so the system unwinder can
/// walk through that trampoline frame (hook-03). Never deregistered: trampolines are retired,
/// not freed. Returns `false` when registration fails or off Windows x64.
pub(crate) fn register_trampoline_unwind(base: usize, runtime_function_off: usize) -> bool {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn RtlAddFunctionTable(
                function_table: *const u32,
                entry_count: u32,
                base_address: u64,
            ) -> u8;
        }
        // SAFETY: the RUNTIME_FUNCTION and UNWIND_INFO bytes live in the sealed trampoline,
        // which stays mapped for the life of the process.
        unsafe {
            RtlAddFunctionTable(
                base.wrapping_add(runtime_function_off) as *const u32,
                1,
                base as u64,
            ) != 0
        }
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    {
        let _ = (base, runtime_function_off);
        false
    }
}

/// Verifies via `VirtualQuery` that every byte in `[addr, addr + len)` resides in committed,
/// readable (non-guard, non-noaccess) pages before any raw slice read or patch occurs.
pub fn is_code_readable(addr: usize, len: usize) -> bool {
    if addr == 0 || len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
            PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE,
            PAGE_WRITECOPY, VirtualQuery,
        };
        const READABLE_MASK: u32 = PAGE_READONLY
            | PAGE_READWRITE
            | PAGE_WRITECOPY
            | PAGE_EXECUTE_READ
            | PAGE_EXECUTE_READWRITE
            | PAGE_EXECUTE_WRITECOPY;

        let mut cursor = addr;
        while cursor < end {
            let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            let queried = unsafe {
                VirtualQuery(
                    cursor as *const _,
                    &mut mbi,
                    std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            };
            if queried == 0 || mbi.State != MEM_COMMIT {
                return false;
            }
            if (mbi.Protect & (PAGE_GUARD | PAGE_NOACCESS)) != 0
                || (mbi.Protect & READABLE_MASK) == 0
            {
                return false;
            }
            let region_end = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
            if region_end <= cursor {
                return false;
            }
            cursor = region_end;
        }
        true
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    {
        let _ = end;
        false
    }
}

/// Patches executable code at `addr` with `new_bytes`, returning the original bytes.
///
/// Serializes patches behind a process-wide mutex, suspends peer threads (verifying no thread's
/// `RIP` is parked inside `[addr, addr + new_bytes.len())`) with zero heap allocations while
/// threads are paused, writes via aligned atomic 8-byte store or fenced copy, restores page
/// protection, flushes the CPU instruction cache, and resumes all suspended threads.
///
/// # Safety
/// Caller must guarantee `addr..addr+new_bytes.len()` points to valid mapped code memory.
pub unsafe fn patch_code(addr: usize, new_bytes: &[u8]) -> Result<Vec<u8>, HookError> {
    unsafe { patch_code_inner(addr, new_bytes, false) }
}

/// Like [`patch_code`], but always suspends peer threads and rejects any thread whose `RIP` is
/// inside `[addr, addr + len)`, even when the patch fits one aligned 8-byte store. Use it when the
/// window covers more than one original instruction (entry-detour prologues): the atomic store
/// keeps the write untorn but cannot help a thread parked on an inner instruction boundary.
///
/// # Safety
/// Same as [`patch_code`].
pub(crate) unsafe fn patch_code_multi_insn(
    addr: usize,
    new_bytes: &[u8],
) -> Result<Vec<u8>, HookError> {
    unsafe { patch_code_inner(addr, new_bytes, true) }
}

unsafe fn patch_code_inner(
    addr: usize,
    new_bytes: &[u8],
    spans_multiple_instructions: bool,
) -> Result<Vec<u8>, HookError> {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        use windows_sys::Win32::Foundation::GetLastError;
        use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
        use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        let len = new_bytes.len();
        if !is_code_readable(addr, len) {
            return Err(HookError::UnreadableCode { addr, len });
        }
        // Pre-allocate return buffer BEFORE acquiring thread suspension so we NEVER touch the
        // process heap while peer threads are suspended (prevents Win32 HeapLock deadlock).
        let mut original = vec![0u8; len];

        let _patch_guard = PATCH_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        // Suspend peer threads when the patch cannot be one aligned 8-byte atomic store, or when
        // it covers several original instructions (hook-02).
        let need_suspend = needs_peer_suspension(addr, len, spans_multiple_instructions);
        let _suspended = if need_suspend {
            Some(SuspendedPeerThreads::suspend_for_patch(addr, len)?)
        } else {
            None
        };

        let mut old_prot = 0u32;
        // SAFETY: `addr` is validated by caller; `VirtualProtect` adjusts page permissions.
        let ok =
            unsafe { VirtualProtect(addr as *const _, len, PAGE_EXECUTE_READWRITE, &mut old_prot) };
        if ok == 0 {
            let code = unsafe { GetLastError() };
            drop(_suspended);
            return Err(HookError::ProtectFailed { addr, code });
        }

        // SAFETY: page is now RWX; copy original bytes into pre-allocated buffer.
        unsafe {
            ptr::copy_nonoverlapping(addr as *const u8, original.as_mut_ptr(), len);
        }

        if len <= 8 && (addr & 7) == 0 {
            // Single aligned atomic 64-bit store.
            let mut word = [0u8; 8];
            // SAFETY: aligned 8-byte read on mapped RWX page.
            unsafe {
                ptr::copy_nonoverlapping(addr as *const u8, word.as_mut_ptr(), 8);
                word[..len].copy_from_slice(new_bytes);
                (*(addr as *const AtomicU64)).store(u64::from_le_bytes(word), Ordering::SeqCst);
            }
        } else {
            // SAFETY: peer threads are suspended outside `[addr, addr + len)` and page is RWX.
            unsafe {
                ptr::copy_nonoverlapping(new_bytes.as_ptr(), addr as *mut u8, len);
            }
            std::sync::atomic::fence(Ordering::SeqCst);
        }

        let mut dummy = 0u32;
        // SAFETY: restore original page protection and flush icache before resuming peers.
        unsafe {
            let _ = VirtualProtect(addr as *const _, len, old_prot, &mut dummy);
            let _ = FlushInstructionCache(GetCurrentProcess(), addr as *const _, len);
        }
        drop(_suspended);
        Ok(original)
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    {
        let _ = (addr, new_bytes, spans_multiple_instructions);
        Err(HookError::UnsupportedPlatform)
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
struct SuspendedPeerThreads {
    handles: [*mut core::ffi::c_void; 256],
    count: usize,
}

#[cfg(all(windows, target_arch = "x86_64"))]
impl SuspendedPeerThreads {
    fn suspend_for_patch(patch_addr: usize, patch_len: usize) -> Result<Self, HookError> {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::Debug::CONTEXT;
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcessId, GetCurrentThreadId, OpenThread, ResumeThread, Sleep,
            SuspendThread, THREAD_GET_CONTEXT, THREAD_SUSPEND_RESUME,
        };

        const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
        const CONTEXT_CONTROL_X64: u32 = 0x0010_0001;

        #[repr(C)]
        struct ThreadEntry32 {
            dw_size: u32,
            cnt_usage: u32,
            th32_thread_id: u32,
            th32_owner_process_id: u32,
            tp_base_pri: i32,
            tp_delta_pri: i32,
            dw_flags: u32,
        }

        #[repr(C, align(16))]
        struct AlignedContext(CONTEXT);

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetThreadContext(h_thread: *mut core::ffi::c_void, lp_context: *mut CONTEXT) -> i32;
            fn CreateToolhelp32Snapshot(
                dw_flags: u32,
                th32_process_id: u32,
            ) -> *mut core::ffi::c_void;
            fn Thread32First(h_snapshot: *mut core::ffi::c_void, lpte: *mut ThreadEntry32) -> i32;
            fn Thread32Next(h_snapshot: *mut core::ffi::c_void, lpte: *mut ThreadEntry32) -> i32;
        }

        let mut guard = Self {
            handles: [ptr::null_mut(); 256],
            count: 0,
        };

        let cur_pid = unsafe { GetCurrentProcessId() };
        let cur_tid = unsafe { GetCurrentThreadId() };
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snap.is_null() || snap == INVALID_HANDLE_VALUE {
            return Err(HookError::PeerThreadInPatchWindow { addr: patch_addr });
        }

        let mut entry = ThreadEntry32 {
            dw_size: std::mem::size_of::<ThreadEntry32>() as u32,
            cnt_usage: 0,
            th32_thread_id: 0,
            th32_owner_process_id: 0,
            tp_base_pri: 0,
            tp_delta_pri: 0,
            dw_flags: 0,
        };

        let patch_end = patch_addr.saturating_add(patch_len);
        let mut ok = unsafe { Thread32First(snap, &mut entry) };
        while ok != 0 {
            if entry.th32_owner_process_id == cur_pid && entry.th32_thread_id != cur_tid {
                if guard.count >= guard.handles.len() {
                    unsafe {
                        let _ = CloseHandle(snap);
                    }
                    drop(guard);
                    return Err(HookError::TooManyThreads { max: 256 });
                }
                let h = unsafe {
                    OpenThread(
                        THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT,
                        0,
                        entry.th32_thread_id,
                    )
                };
                if !h.is_null() {
                    let mut suspended_safely = false;
                    let mut stuck_in_window = false;
                    for _attempt in 0..8 {
                        let prev = unsafe { SuspendThread(h) };
                        if prev == u32::MAX {
                            break;
                        }
                        let mut ctx: AlignedContext = unsafe { std::mem::zeroed() };
                        ctx.0.ContextFlags = CONTEXT_CONTROL_X64;
                        let got_ctx = unsafe { GetThreadContext(h, &mut ctx.0) };
                        if got_ctx == 0 {
                            // Cannot verify peer RIP safely: resume and retry.
                            stuck_in_window = true;
                            unsafe {
                                let _ = ResumeThread(h);
                                Sleep(0);
                            }
                            continue;
                        }
                        let rip = ctx.0.Rip as usize;
                        if rip >= patch_addr && rip < patch_end {
                            // Thread is parked mid-instruction inside the patch window: resume briefly and retry.
                            stuck_in_window = true;
                            unsafe {
                                let _ = ResumeThread(h);
                                Sleep(0);
                            }
                            continue;
                        }
                        stuck_in_window = false;
                        suspended_safely = true;
                        break;
                    }
                    if suspended_safely {
                        guard.handles[guard.count] = h;
                        guard.count += 1;
                    } else {
                        unsafe {
                            let _ = CloseHandle(h);
                        }
                        if stuck_in_window {
                            unsafe {
                                let _ = CloseHandle(snap);
                            }
                            drop(guard);
                            return Err(HookError::PeerThreadInPatchWindow { addr: patch_addr });
                        }
                    }
                }
            }
            entry.dw_size = std::mem::size_of::<ThreadEntry32>() as u32;
            ok = unsafe { Thread32Next(snap, &mut entry) };
        }

        unsafe {
            let _ = CloseHandle(snap);
        }
        Ok(guard)
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
impl Drop for SuspendedPeerThreads {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::ResumeThread;

        for i in 0..self.count {
            let h = self.handles[i];
            if !h.is_null() {
                unsafe {
                    let _ = ResumeThread(h);
                    let _ = CloseHandle(h);
                }
                self.handles[i] = ptr::null_mut();
            }
        }
        self.count = 0;
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn seal_rx(addr: usize, len: usize) -> Result<(), HookError> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READ, VirtualProtect};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut old_prot = 0u32;
    // SAFETY: `addr` was allocated by `VirtualAlloc` for `len` bytes.
    let ok = unsafe { VirtualProtect(addr as *const _, len, PAGE_EXECUTE_READ, &mut old_prot) };
    if ok == 0 {
        return Err(HookError::ProtectFailed {
            addr,
            code: unsafe { GetLastError() },
        });
    }
    // SAFETY: flush instruction cache for newly emitted trampoline code.
    unsafe {
        let _ = FlushInstructionCache(GetCurrentProcess(), addr as *const _, len);
    }
    Ok(())
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn alloc_near_rw(target: usize, size: usize) -> Result<TrampolineMem, HookError> {
    // Prefer host-supplied near allocator (`HostAbi::near_alloc`) when registered and within ±2 GiB.
    let host_fn_raw = HOST_NEAR_ALLOC.load(Ordering::Acquire);
    if host_fn_raw != 0 {
        // SAFETY: `HOST_NEAR_ALLOC` stores a valid `NearAllocCallback` function pointer.
        let host_alloc: NearAllocCallback = unsafe { std::mem::transmute(host_fn_raw) };
        let ptr = unsafe { host_alloc(target, size) };
        if !ptr.is_null() && rel32(target.saturating_add(5), ptr as usize).is_ok() {
            return Ok(TrampolineMem { ptr, cap: size });
        }
    }

    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_FREE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_READWRITE, VirtualAlloc,
        VirtualQuery,
    };
    use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};

    let mut sys_info: SYSTEM_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: `GetSystemInfo` populates `sys_info`.
    unsafe {
        GetSystemInfo(&mut sys_info);
    }
    let gran = (sys_info.dwAllocationGranularity as usize).max(0x10000);
    let min_app = sys_info.lpMinimumApplicationAddress as usize;
    let max_app = sys_info.lpMaximumApplicationAddress as usize;

    // Stay comfortably inside signed rel32 (±1.8 GiB) so every instruction in the trampoline
    // is reachable via 5-byte E8/E9 from `target`.
    let max_dist: usize = 0x7000_0000;
    let lo = target.saturating_sub(max_dist).max(min_app);
    let hi = target.saturating_add(max_dist).min(max_app);

    // Search outward from `target` (above first, then below) to find a free 64 KiB region.
    let try_region = |start: usize, end: usize, upward: bool| -> Option<TrampolineMem> {
        let mut cursor = if upward {
            align_up(start, gran)
        } else {
            align_down(end, gran)
        };
        let mut steps = 0usize;
        while steps < 65_536 {
            steps += 1;
            if upward && cursor >= end {
                break;
            }
            if !upward && cursor <= start {
                break;
            }
            let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: `VirtualQuery` inspects address space layout without dereferencing `cursor`.
            let queried = unsafe {
                VirtualQuery(
                    cursor as *const _,
                    &mut mbi,
                    std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            };
            if queried == 0 {
                break;
            }
            if mbi.State == MEM_FREE {
                let candidate = if upward {
                    align_up(mbi.BaseAddress as usize, gran)
                } else {
                    let region_end = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
                    align_down(region_end.min(end).saturating_sub(size), gran)
                };
                if candidate >= start
                    && candidate.saturating_add(size) <= end
                    && candidate >= mbi.BaseAddress as usize
                    && candidate.saturating_add(size)
                        <= (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize)
                {
                    // SAFETY: requesting fresh committed RW pages at `candidate`.
                    let p = unsafe {
                        VirtualAlloc(
                            candidate as *const _,
                            size,
                            MEM_RESERVE | MEM_COMMIT,
                            PAGE_READWRITE,
                        )
                    };
                    if !p.is_null() {
                        return Some(TrampolineMem {
                            ptr: p.cast(),
                            cap: size,
                        });
                    }
                }
            }
            if upward {
                let next = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
                if next <= cursor {
                    break;
                }
                cursor = align_up(next, gran);
            } else {
                let base = mbi.BaseAddress as usize;
                if base == 0 || base <= start {
                    break;
                }
                cursor = base.saturating_sub(gran);
            }
        }
        None
    };

    try_region(target, hi, true)
        .or_else(|| try_region(lo, target, false))
        .ok_or(HookError::AllocNearFailed { target })
}

#[inline]
fn align_up(v: usize, align: usize) -> usize {
    (v.saturating_add(align - 1)) & !(align - 1)
}

#[inline]
fn align_down(v: usize, align: usize) -> usize {
    v & !(align - 1)
}

#[cfg(test)]
mod tests {
    use super::needs_peer_suspension;

    #[test]
    fn multi_instruction_patch_always_suspends_even_when_aligned_and_short() {
        // 6-byte prologue at a 16-byte aligned entry: one atomic store, but two instructions.
        assert!(needs_peer_suspension(0x1400_1000, 6, true));
        assert!(needs_peer_suspension(0x1400_1000, 5, true));
        // A single 5-byte E8 call-site rewrite at an aligned address keeps the atomic path.
        assert!(!needs_peer_suspension(0x1400_1000, 5, false));
        // Unaligned, or longer than 8 bytes, always suspends.
        assert!(needs_peer_suspension(0x1400_1004, 5, false));
        assert!(needs_peer_suspension(0x1400_1000, 9, false));
    }
}
