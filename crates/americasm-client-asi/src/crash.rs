//! Windows Vectored Exception Handler (VEH) crash-log recorder for `americasm.asi`.
//!
//! - Installed ONLY when multiplayer is enabled (100% dormant in singleplayer — NEVER touches SP `data\`).
//! - Writes fatal exception diagnostics exclusively to `<data_mp_dir>/asi-crash.log`.
//! - Ignores benign C++ / debugger exceptions (`0xE06D7363`, `0x406D1388`, breakpoints).
//! - Always returns `EXCEPTION_CONTINUE_SEARCH` so OS/emulator/debugger crash handling stays intact.

use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

/// Filename inside `<data_mp_dir>` where fatal VEH diagnostics are appended.
pub const CRASH_LOG_FILENAME: &str = "asi-crash.log";

/// Maximum UTF-16 code units stored for the pre-encoded lock-free VEH crash log path.
const MAX_CRASH_PATH_U16: usize = 520;

static CRASH_LOG_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static CRASH_LOG_UTF16: [AtomicU16; MAX_CRASH_PATH_U16] =
    [const { AtomicU16::new(0) }; MAX_CRASH_PATH_U16];
static CRASH_LOG_UTF16_READY: AtomicBool = AtomicBool::new(false);
static CRASH_LOG_APPDATA_UTF16: [AtomicU16; MAX_CRASH_PATH_U16] =
    [const { AtomicU16::new(0) }; MAX_CRASH_PATH_U16];
static CRASH_LOG_APPDATA_UTF16_READY: AtomicBool = AtomicBool::new(false);
static TITLE_BASE_FOR_CRASH: AtomicUsize = AtomicUsize::new(0);
static TITLE_SIZE_FOR_CRASH: AtomicUsize = AtomicUsize::new(0);
static VEH_HANDLE: AtomicUsize = AtomicUsize::new(0);
/// Reports one VEH install may write. The VEH sees first-chance exceptions, many of which a later
/// `__try`/`catch` handles, so one benign event must not use up the log (hook-06).
const MAX_VEH_REPORTS: u32 = 16;
static VEH_REPORTS_LOGGED: AtomicU32 = AtomicU32::new(0);
/// Re-entrancy guard: an exception raised while formatting a report is not logged again.
static VEH_IN_HANDLER: AtomicBool = AtomicBool::new(false);

/// Returns a short human-readable label for a fatal NTSTATUS exception code.
pub const fn exception_code_name(code: u32) -> &'static str {
    match code {
        0xC000_0005 => "ACCESS_VIOLATION",
        0xC000_00FD => "STACK_OVERFLOW",
        0xC000_001D => "ILLEGAL_INSTRUCTION",
        0xC000_0096 => "PRIVILEGED_INSTRUCTION",
        0xC000_0006 => "IN_PAGE_ERROR",
        0xC000_0094 => "INT_DIVIDE_BY_ZERO",
        0xC000_008C => "ARRAY_BOUNDS_EXCEEDED",
        0xC000_0409 => "STACK_BUFFER_OVERRUN",
        0x8000_0003 => "BREAKPOINT_ASSERT",
        _ => "UNKNOWN",
    }
}

/// Returns `true` ONLY for genuinely fatal hardware/memory exceptions that should be recorded
/// in `data-mp/asi-crash.log` (filters out C++ EH `0xE06D7363`, thread-naming `0x406D1388`, etc.).
pub const fn is_fatal_exception_code(code: u32) -> bool {
    matches!(
        code,
        0xC000_0005 // STATUS_ACCESS_VIOLATION
            | 0xC000_00FD // STATUS_STACK_OVERFLOW
            | 0xC000_001D // STATUS_ILLEGAL_INSTRUCTION
            | 0xC000_0096 // STATUS_PRIVILEGED_INSTRUCTION
            | 0xC000_0006 // STATUS_IN_PAGE_ERROR
            | 0xC000_0094 // STATUS_INTEGER_DIVIDE_BY_ZERO
            | 0xC000_008C // STATUS_ARRAY_BOUNDS_EXCEEDED
            | 0xC000_0409 // STATUS_STACK_BUFFER_OVERRUN
    )
}

/// Claims one report slot out of `max`. Lock-free and allocation-free, so it is safe inside the VEH.
pub fn claim_veh_report_slot(counter: &AtomicU32, max: u32) -> bool {
    let mut cur = counter.load(Ordering::Acquire);
    while cur < max {
        match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(next) => cur = next,
        }
    }
    false
}

/// Zero-allocation stack-buffer writer used inside the VEH handler so fatal crashes
/// (including `STATUS_STACK_OVERFLOW` and heap-lock faults) never allocate or lock `stderr`.
struct StackBufWriter<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> StackBufWriter<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn push_bytes(&mut self, src: &[u8]) {
        let avail = self.buf.len().saturating_sub(self.pos);
        let n = src.len().min(avail);
        if n > 0 {
            self.buf[self.pos..self.pos + n].copy_from_slice(&src[..n]);
            self.pos += n;
        }
    }

    fn push_hex(&mut self, val: u64, digits: usize) {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut tmp = [b'0'; 16];
        let d = digits.min(16);
        for i in 0..d {
            let shift = (d - 1 - i) * 4;
            tmp[i] = HEX[((val >> shift) & 0x0f) as usize];
        }
        self.push_bytes(&tmp[..d]);
    }
}

/// Formats a concise, single-block English crash diagnostic report directly into a
/// caller-owned stack buffer with **zero** heap allocations and **zero** locks.
/// Returns the number of ASCII bytes written into `buf`.
pub fn format_crash_report_buf(
    buf: &mut [u8],
    exception_code: u32,
    rip: u64,
    rsp: u64,
    fault_addr: Option<u64>,
    title_base: usize,
    title_size: usize,
) -> usize {
    let mut w = StackBufWriter::new(buf);
    w.push_bytes(b"[americasm-veh] first-chance exception=0x");
    w.push_hex(u64::from(exception_code), 8);
    w.push_bytes(b" rip=0x");
    w.push_hex(rip, 16);
    w.push_bytes(b" (");
    if title_base != 0
        && (rip as usize) >= title_base
        && (rip as usize) < title_base.saturating_add(title_size)
    {
        w.push_bytes(b"title+0x");
        w.push_hex(((rip as usize) - title_base) as u64, 8);
    } else {
        w.push_bytes(b"outside-title");
    }
    w.push_bytes(b") rsp=0x");
    w.push_hex(rsp, 16);
    w.push_bytes(b" fault_addr=");
    match fault_addr {
        Some(a) => {
            w.push_bytes(b"0x");
            w.push_hex(a, 16);
        }
        None => w.push_bytes(b"n/a"),
    }
    w.push_bytes(b" title_base=0x");
    w.push_hex(title_base as u64, 16);
    w.push_bytes(b"\n");
    w.pos
}

/// Formats a concise, single-block English crash diagnostic report suitable for `asi-crash.log`.
pub fn format_crash_report(
    exception_code: u32,
    rip: u64,
    rsp: u64,
    fault_addr: Option<u64>,
    title_base: usize,
    title_size: usize,
) -> String {
    let mut buf = [0u8; 256];
    let n = format_crash_report_buf(
        &mut buf,
        exception_code,
        rip,
        rsp,
        fault_addr,
        title_base,
        title_size,
    );
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

/// Appends a formatted crash report cleanly into `path` (creating parent MP directory if needed).
pub fn write_crash_log_to(path: &Path, report: &str) -> std::io::Result<()> {
    let safe_path = crate::sp_isolation::guard_mp_write_path_io(path)?;
    if let Some(parent) = safe_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(&safe_path)?;
    file.write_all(report.as_bytes())?;
    file.flush()
}

/// Updates the active title image span so VEH crash reports include exact module-relative RVAs.
pub fn set_title_span(base: usize, size: usize) {
    TITLE_BASE_FOR_CRASH.store(base, Ordering::Release);
    TITLE_SIZE_FOR_CRASH.store(size, Ordering::Release);
}

#[cfg(windows)]
fn store_utf16_path_slot(
    slot: &[AtomicU16; MAX_CRASH_PATH_U16],
    ready: &AtomicBool,
    log_path: &Path,
) {
    use std::os::windows::ffi::OsStrExt;
    ready.store(false, Ordering::Release);
    let mut idx = 0usize;
    for unit in log_path.as_os_str().encode_wide() {
        if idx + 1 >= MAX_CRASH_PATH_U16 {
            return;
        }
        slot[idx].store(unit, Ordering::Relaxed);
        idx += 1;
    }
    slot[idx].store(0, Ordering::Relaxed);
    ready.store(idx > 0, Ordering::Release);
}

#[cfg(windows)]
fn store_utf16_crash_path(log_path: &Path) {
    store_utf16_path_slot(&CRASH_LOG_UTF16, &CRASH_LOG_UTF16_READY, log_path);
}

/// Installs the Windows VEH crash-log handler targeting `<data_mp_dir>/asi-crash.log` AND
/// best-effort `%LOCALAPPDATA%\AmericasM\logs\asi-crash.log` right beside `americasm.log`.
/// Safe to call multiple times (updates target path without registering duplicate VEH handlers).
pub fn install_veh_crash_handler(data_mp_dir: &Path) -> PathBuf {
    let raw_log_path = data_mp_dir.join(CRASH_LOG_FILENAME);
    let Ok(log_path) = crate::sp_isolation::guard_mp_write_path(&raw_log_path) else {
        return raw_log_path;
    };
    if let Some(parent) = log_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let cell = CRASH_LOG_PATH.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = cell.lock() {
        *guard = Some(log_path.clone());
    }
    #[cfg(windows)]
    {
        store_utf16_crash_path(&log_path);
        let appdata_override = std::env::var_os("AMERICASM_APPDATA_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let secondary = appdata_override
            .or_else(|| {
                if cfg!(test) {
                    None
                } else {
                    std::env::var_os("LOCALAPPDATA")
                        .filter(|v| !v.is_empty())
                        .map(|lad| PathBuf::from(lad).join("AmericasM"))
                }
            })
            .map(|root| root.join("logs").join(CRASH_LOG_FILENAME));
        if let Some(sec) = secondary
            && sec != log_path
            && let Ok(safe_sec) = crate::sp_isolation::guard_mp_write_path(&sec)
        {
            if let Some(p) = safe_sec.parent() {
                let _ = std::fs::create_dir_all(p);
            }
            store_utf16_path_slot(
                &CRASH_LOG_APPDATA_UTF16,
                &CRASH_LOG_APPDATA_UTF16_READY,
                &safe_sec,
            );
        }
    }
    VEH_REPORTS_LOGGED.store(0, Ordering::Release);

    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        if VEH_HANDLE.load(Ordering::Acquire) == 0 {
            // SAFETY: `veh_handler` has exact `PVECTORED_EXCEPTION_HANDLER` ABI, performs zero
            // heap allocations / zero Rust locks, and always returns `EXCEPTION_CONTINUE_SEARCH`.
            let handle = unsafe {
                windows_sys::Win32::System::Diagnostics::Debug::AddVectoredExceptionHandler(
                    0,
                    Some(veh_handler),
                )
            };
            if !handle.is_null() {
                let prev = VEH_HANDLE.swap(handle as usize, Ordering::AcqRel);
                if prev != 0 {
                    unsafe {
                        windows_sys::Win32::System::Diagnostics::Debug::RemoveVectoredExceptionHandler(
                            prev as *mut core::ffi::c_void,
                        );
                    }
                }
            }
        }
    }

    log_path
}

/// Removes the installed Windows VEH crash-log handler (called from `runtime::detach`).
pub fn uninstall_veh_crash_handler() {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        let handle = VEH_HANDLE.swap(0, Ordering::AcqRel);
        if handle != 0 {
            // SAFETY: `handle` was returned by `AddVectoredExceptionHandler` and swapped atomically.
            unsafe {
                windows_sys::Win32::System::Diagnostics::Debug::RemoveVectoredExceptionHandler(
                    handle as *mut core::ffi::c_void,
                );
            }
        }
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
unsafe fn append_crash_bytes_to_slot(
    slot: &[AtomicU16; MAX_CRASH_PATH_U16],
    ready: &AtomicBool,
    bytes: &[u8],
) {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    const FILE_APPEND_DATA: u32 = 0x0004;
    const FILE_SHARE_READ: u32 = 0x0001;
    const FILE_SHARE_WRITE: u32 = 0x0002;
    const OPEN_ALWAYS: u32 = 4;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x0080;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const core::ffi::c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut core::ffi::c_void,
        ) -> *mut core::ffi::c_void;
        fn WriteFile(
            h_file: *mut core::ffi::c_void,
            lp_buffer: *const u8,
            n_number_of_bytes_to_write: u32,
            lp_number_of_bytes_written: *mut u32,
            lp_overlapped: *mut core::ffi::c_void,
        ) -> i32;
    }

    if !ready.load(Ordering::Acquire) {
        return;
    }
    let mut path_buf = [0u16; MAX_CRASH_PATH_U16];
    for (dst, src) in path_buf.iter_mut().zip(slot.iter()) {
        let v = src.load(Ordering::Relaxed);
        *dst = v;
        if v == 0 {
            break;
        }
    }
    path_buf[MAX_CRASH_PATH_U16 - 1] = 0;
    let h = unsafe {
        CreateFileW(
            path_buf.as_ptr(),
            FILE_APPEND_DATA,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            core::ptr::null(),
            OPEN_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            core::ptr::null_mut(),
        )
    };
    if !h.is_null() && h != INVALID_HANDLE_VALUE {
        let mut written = 0u32;
        unsafe {
            let _ = WriteFile(
                h,
                bytes.as_ptr(),
                bytes.len() as u32,
                &mut written,
                core::ptr::null_mut(),
            );
            let _ = CloseHandle(h);
        }
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
unsafe fn write_crash_report_raw_win32(bytes: &[u8]) {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    const STD_ERROR_HANDLE: u32 = (-12i32) as u32;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn WriteFile(
            h_file: *mut core::ffi::c_void,
            lp_buffer: *const u8,
            n_number_of_bytes_to_write: u32,
            lp_number_of_bytes_written: *mut u32,
            lp_overlapped: *mut core::ffi::c_void,
        ) -> i32;
        fn GetStdHandle(n_std_handle: u32) -> *mut core::ffi::c_void;
    }

    unsafe {
        append_crash_bytes_to_slot(&CRASH_LOG_UTF16, &CRASH_LOG_UTF16_READY, bytes);
        append_crash_bytes_to_slot(
            &CRASH_LOG_APPDATA_UTF16,
            &CRASH_LOG_APPDATA_UTF16_READY,
            bytes,
        );
    }

    // Best-effort lock-free write to raw Win32 STD_ERROR_HANDLE (bypasses Rust stderr Mutex).
    let stderr_h = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    if !stderr_h.is_null() && stderr_h != INVALID_HANDLE_VALUE {
        let mut written = 0u32;
        unsafe {
            let _ = WriteFile(
                stderr_h,
                bytes.as_ptr(),
                bytes.len() as u32,
                &mut written,
                core::ptr::null_mut(),
            );
        }
    }
}

/// Resolves an instruction address to `<basename>+0x<rva>` (zero heap, basename-only to avoid
/// leaking local usernames in paths). Falls back to `title+0x...` or `trampoline-or-jit`.
#[cfg(all(windows, target_arch = "x86_64"))]
unsafe fn write_addr_module_label(
    w: &mut StackBufWriter<'_>,
    addr: u64,
    title_base: usize,
    title_size: usize,
) {
    const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u32 = 0x0000_0002;
    const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x0000_0004;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleExW(
            dw_flags: u32,
            lp_module_name: *const u16,
            ph_module: *mut *mut core::ffi::c_void,
        ) -> i32;
        fn GetModuleFileNameW(
            h_module: *mut core::ffi::c_void,
            lp_filename: *mut u16,
            n_size: u32,
        ) -> u32;
    }

    let addr_usize = addr as usize;
    if title_base != 0
        && addr_usize >= title_base
        && addr_usize < title_base.saturating_add(title_size)
    {
        w.push_bytes(b"title+0x");
        w.push_hex((addr_usize - title_base) as u64, 8);
        return;
    }

    let mut hmod: *mut core::ffi::c_void = core::ptr::null_mut();
    let ok = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            addr_usize as *const u16,
            &mut hmod,
        )
    };
    if ok != 0 && !hmod.is_null() {
        let mod_base = hmod as usize;
        let mut name_w = [0u16; 260];
        let len = unsafe { GetModuleFileNameW(hmod, name_w.as_mut_ptr(), name_w.len() as u32) }
            as usize;
        let slice = &name_w[..len.min(name_w.len())];
        let start = slice
            .iter()
            .rposition(|&c| c == b'\\' as u16 || c == b'/' as u16)
            .map_or(0, |i| i + 1);
        for &u in &slice[start..] {
            let b = if (0x20..=0x7e).contains(&u) {
                u as u8
            } else {
                b'?'
            };
            w.push_bytes(&[b]);
        }
        w.push_bytes(b"+0x");
        w.push_hex(addr_usize.saturating_sub(mod_base) as u64, 8);
    } else {
        w.push_bytes(b"trampoline-or-jit");
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
unsafe extern "system" fn veh_handler(
    info: *mut windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS,
) -> i32 {
    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn IsDebuggerPresent() -> i32;
        fn RtlCaptureStackBackTrace(
            frames_to_skip: u32,
            frames_to_capture: u32,
            back_trace: *mut *mut core::ffi::c_void,
            back_trace_hash: *mut u32,
        ) -> u16;
    }

    if info.is_null() {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    // SAFETY: Windows OS provides valid `EXCEPTION_POINTERS` to VEH callbacks. No Rust heap
    // allocations or Rust locks run here; the Win32 calls below may still allocate internally.
    let rec_ptr = unsafe { (*info).ExceptionRecord };
    let ctx_ptr = unsafe { (*info).ContextRecord };
    if rec_ptr.is_null() {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let code = unsafe { (*rec_ptr).ExceptionCode as u32 };
    let is_unhandled_assert = code == 0x8000_0003 && unsafe { IsDebuggerPresent() } == 0;
    if !is_fatal_exception_code(code) && !is_unhandled_assert {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    // Re-entrancy guard plus a per-install report budget instead of a one-shot latch: this runs
    // before frame-based handlers, so the exception may still be handled further down.
    if VEH_IN_HANDLER.swap(true, Ordering::AcqRel) {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    if !claim_veh_report_slot(&VEH_REPORTS_LOGGED, MAX_VEH_REPORTS) {
        VEH_IN_HANDLER.store(false, Ordering::Release);
        return EXCEPTION_CONTINUE_SEARCH;
    }

    let rip = if !ctx_ptr.is_null() {
        unsafe { (*ctx_ptr).Rip }
    } else {
        unsafe { (*rec_ptr).ExceptionAddress as u64 }
    };
    let rsp = if !ctx_ptr.is_null() {
        unsafe { (*ctx_ptr).Rsp }
    } else {
        0
    };
    let num_params = unsafe { (*rec_ptr).NumberParameters };
    let fault_addr = if (code == 0xC000_0005 || code == 0xC000_0006) && num_params >= 2 {
        Some(unsafe { (*rec_ptr).ExceptionInformation[1] as u64 })
    } else {
        None
    };

    let base = TITLE_BASE_FOR_CRASH.load(Ordering::Acquire);
    let size = TITLE_SIZE_FOR_CRASH.load(Ordering::Acquire);
    let mut stack_buf = [0u8; 4096];
    let mut w = StackBufWriter::new(&mut stack_buf);

    w.push_bytes(b"[americasm-veh] first-chance exception=0x");
    w.push_hex(u64::from(code), 8);
    w.push_bytes(b" (");
    w.push_bytes(exception_code_name(code).as_bytes());
    w.push_bytes(b") sha=");
    w.push_bytes(crate::diag_log::BUILD_GIT_SHA.as_bytes());
    w.push_bytes(b" rip=0x");
    w.push_hex(rip, 16);
    w.push_bytes(b" (");
    unsafe { write_addr_module_label(&mut w, rip, base, size) };
    w.push_bytes(b") rsp=0x");
    w.push_hex(rsp, 16);
    w.push_bytes(b" fault_addr=");
    match fault_addr {
        Some(a) => {
            w.push_bytes(b"0x");
            w.push_hex(a, 16);
        }
        None => w.push_bytes(b"n/a"),
    }
    w.push_bytes(b" title_base=0x");
    w.push_hex(base as u64, 16);
    w.push_bytes(b"\n");

    if !ctx_ptr.is_null() {
        let c = unsafe { &*ctx_ptr };
        let regs: [(&[u8], u64); 16] = [
            (b"RAX=", c.Rax),
            (b" RBX=", c.Rbx),
            (b" RCX=", c.Rcx),
            (b" RDX=", c.Rdx),
            (b"\n  RSI=", c.Rsi),
            (b" RDI=", c.Rdi),
            (b" RBP=", c.Rbp),
            (b" RSP=", c.Rsp),
            (b"\n  R8 =", c.R8),
            (b" R9 =", c.R9),
            (b" R10=", c.R10),
            (b" R11=", c.R11),
            (b"\n  R12=", c.R12),
            (b" R13=", c.R13),
            (b" R14=", c.R14),
            (b" R15=", c.R15),
        ];
        w.push_bytes(b"  ");
        for (lbl, val) in regs {
            w.push_bytes(lbl);
            w.push_bytes(b"0x");
            w.push_hex(val, 16);
        }
        w.push_bytes(b"\n");
    }

    let mut frames = [core::ptr::null_mut::<core::ffi::c_void>(); 8];
    let captured = unsafe {
        RtlCaptureStackBackTrace(1, frames.len() as u32, frames.as_mut_ptr(), core::ptr::null_mut())
    } as usize;
    if captured > 0 {
        w.push_bytes(b"  stack:\n");
        for (idx, &f_ptr) in frames[..captured.min(frames.len())].iter().enumerate() {
            let f_addr = f_ptr as u64;
            w.push_bytes(b"    #");
            w.push_hex(idx as u64, 1);
            w.push_bytes(b" 0x");
            w.push_hex(f_addr, 16);
            w.push_bytes(b" (");
            unsafe { write_addr_module_label(&mut w, f_addr, base, size) };
            w.push_bytes(b")\n");
        }
    }

    let mut bc_buf = [0u8; 2048];
    let bc_len = crate::diag_log::copy_crash_breadcrumbs_lockfree(&mut bc_buf);
    if bc_len > 0 {
        w.push_bytes(b"  breadcrumbs:\n");
        w.push_bytes(&bc_buf[..bc_len]);
    }

    let n = w.pos;
    unsafe { write_crash_report_raw_win32(&stack_buf[..n]) };
    VEH_IN_HANDLER.store(false, Ordering::Release);
    EXCEPTION_CONTINUE_SEARCH
}

#[cfg(test)]
mod veh_budget_tests {
    use super::claim_veh_report_slot;
    use std::sync::atomic::AtomicU32;

    #[test]
    fn veh_report_budget_allows_several_reports_then_stops() {
        let counter = AtomicU32::new(0);
        for _ in 0..3 {
            assert!(claim_veh_report_slot(&counter, 3));
        }
        assert!(!claim_veh_report_slot(&counter, 3));
        assert!(!claim_veh_report_slot(&counter, 3));
    }
}
