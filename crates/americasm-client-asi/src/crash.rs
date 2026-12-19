//! Crash-log recorder for `americasm.asi`: a Windows Vectored Exception Handler (VEH), a final
//! unhandled-exception filter and a Rust panic hook.
//!
//! - Installed ONLY when multiplayer is enabled (100% dormant in singleplayer — NEVER touches SP `data\`).
//! - Writes diagnostics exclusively to `<data_mp_dir>/asi-crash.log` (plus the copy beside
//!   `americasm.log` under `%LOCALAPPDATA%\AmericasM\logs`).
//! - The VEH sees first-chance exceptions. Each `(code, rip)` pair is reported once, and at most
//!   [`MAX_VEH_REPORTS`] distinct pairs per install, so benign faults cannot hide the real crash.
//! - The final filter reports the exception that ends the process, with no budget.
//! - The panic hook reports every Rust panic, also those `ffi_guard` catches, with its source location.
//! - Exception reports are formatted into a static buffer: no Rust heap allocation, no Rust lock,
//!   and almost no stack, so a `STACK_OVERFLOW` report still fits.
//! - Ignores benign C++ / debugger exceptions (`0xE06D7363`, `0x406D1388`, breakpoints) in the VEH.
//! - Always returns `EXCEPTION_CONTINUE_SEARCH` so OS/emulator/debugger crash handling stays intact.

use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, Once, OnceLock};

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
/// Distinct first-chance exception sites one VEH install may report. The VEH sees first-chance
/// exceptions, many of which a later `__try`/`catch` handles, so one benign event must not use up
/// the log (hook-06). A site already reported is skipped without using budget.
pub const MAX_VEH_REPORTS: u32 = 16;
static VEH_REPORTS_LOGGED: AtomicU32 = AtomicU32::new(0);
/// Re-entrancy guard for the shared report buffer: an exception raised while formatting a report
/// is not logged again, and only one thread formats at a time.
static VEH_IN_HANDLER: AtomicBool = AtomicBool::new(false);
/// OS thread id that holds [`VEH_IN_HANDLER`] (0 when free), so the final filter never waits on
/// its own thread after a fault inside the reporter.
#[cfg(all(windows, target_arch = "x86_64"))]
static REPORT_OWNER_TID: AtomicU32 = AtomicU32::new(0);

/// Number of recent exception or panic sites remembered for de-duplication.
pub const EXCEPTION_SITE_SLOTS: usize = 16;
static VEH_SEEN_SITES: [AtomicU64; EXCEPTION_SITE_SLOTS] =
    [const { AtomicU64::new(0) }; EXCEPTION_SITE_SLOTS];
static VEH_SEEN_NEXT: AtomicUsize = AtomicUsize::new(0);

/// Distinct panic sites one install may report (a hook that panics every frame logs once).
const MAX_PANIC_REPORTS: u32 = 32;
/// Longest panic message kept in a report, in bytes.
const MAX_PANIC_MESSAGE_BYTES: usize = 480;
static PANIC_REPORTS_LOGGED: AtomicU32 = AtomicU32::new(0);
static PANIC_SEEN_SITES: [AtomicU64; EXCEPTION_SITE_SLOTS] =
    [const { AtomicU64::new(0) }; EXCEPTION_SITE_SLOTS];
static PANIC_SEEN_NEXT: AtomicUsize = AtomicUsize::new(0);
static PANIC_HOOK_ONCE: Once = Once::new();

/// `true` while our final unhandled-exception filter is registered.
#[cfg(all(windows, target_arch = "x86_64"))]
static UEF_INSTALLED: AtomicBool = AtomicBool::new(false);
/// Filter that was registered before ours (0 = none); ours forwards to it.
#[cfg(all(windows, target_arch = "x86_64"))]
static UEF_PREVIOUS: AtomicUsize = AtomicUsize::new(0);
/// Set while our final filter runs, so a filter that chains back to ours can't loop.
#[cfg(all(windows, target_arch = "x86_64"))]
static UEF_IN_FILTER: AtomicBool = AtomicBool::new(false);
/// Set once an exception reached the final filter: the process is ending because of it.
static PROCESS_CRASHED: AtomicBool = AtomicBool::new(false);
/// `GetTickCount64` of the last fatal-class exception the VEH saw (0 = none).
static LAST_FATAL_EXCEPTION_MS: AtomicU64 = AtomicU64::new(0);

/// `GetTickCount64`, or 0 off Windows.
pub fn tick_ms() -> u64 {
    #[cfg(windows)]
    // SAFETY: plain tick query.
    return unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() };
    #[cfg(not(windows))]
    0
}

/// Whether a process exit now is a normal one: nothing reached the final filter and no
/// fatal-class exception was seen in the last 5 s (another crash handler may have ended the
/// process first). `now_ms` is `GetTickCount64`.
pub fn exit_looks_clean(now_ms: u64) -> bool {
    let last = LAST_FATAL_EXCEPTION_MS.load(Ordering::Acquire);
    !PROCESS_CRASHED.load(Ordering::Acquire) && (last == 0 || now_ms.saturating_sub(last) > 5_000)
}

/// Size of the static exception report buffer.
#[cfg(all(windows, target_arch = "x86_64"))]
const REPORT_BUF_LEN: usize = 16 * 1024;

/// Report text and file-path scratch shared by the VEH and the final filter. Kept off the faulting
/// thread's stack, so a `STACK_OVERFLOW` report fits in the little stack the OS leaves the handler.
#[cfg(all(windows, target_arch = "x86_64"))]
struct ReportScratch {
    report: std::cell::UnsafeCell<[u8; REPORT_BUF_LEN]>,
    path: std::cell::UnsafeCell<[u16; MAX_CRASH_PATH_U16]>,
}

// SAFETY: both buffers are only touched by the one thread that holds `VEH_IN_HANDLER`
// (see `enter_report_section` / `leave_report_section`).
#[cfg(all(windows, target_arch = "x86_64"))]
unsafe impl Sync for ReportScratch {}

#[cfg(all(windows, target_arch = "x86_64"))]
static REPORT_SCRATCH: ReportScratch = ReportScratch {
    report: std::cell::UnsafeCell::new([0; REPORT_BUF_LEN]),
    path: std::cell::UnsafeCell::new([0; MAX_CRASH_PATH_U16]),
};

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
        0xC000_0374 => "HEAP_CORRUPTION",
        0xC000_0025 => "NONCONTINUABLE_EXCEPTION",
        0xC000_0602 => "FAIL_FAST",
        0xE06D_7363 => "CPP_EXCEPTION",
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

/// De-duplication key for a first-chance exception site. Never 0, because 0 marks an empty slot.
pub const fn exception_site_key(code: u32, rip: u64) -> u64 {
    let key = rip ^ (code as u64).rotate_left(40);
    if key == 0 { 1 } else { key }
}

/// De-duplication key for a panic site (FNV-1a over file, line and column). Never 0.
pub fn panic_site_key(file: &str, line: u32, column: u32) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = FNV_OFFSET;
    let tail = [line.to_le_bytes(), column.to_le_bytes()];
    for &b in file.as_bytes().iter().chain(tail.iter().flatten()) {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    if hash == 0 { 1 } else { hash }
}

/// Records `key` in a small ring of recent sites. Returns `false` when the site is already in the
/// ring (the caller then skips the report and spends no budget). Lock-free and allocation-free.
pub fn remember_exception_site(ring: &[AtomicU64], next: &AtomicUsize, key: u64) -> bool {
    if ring.is_empty() {
        return true;
    }
    if ring.iter().any(|slot| slot.load(Ordering::Acquire) == key) {
        return false;
    }
    let idx = next.fetch_add(1, Ordering::AcqRel) % ring.len();
    ring[idx].store(key, Ordering::Release);
    true
}

/// Length in bytes of an `FF /2` (`call r/m64`) instruction for its ModRM and optional SIB byte.
/// `None` when the SIB byte is needed but not given.
const fn indirect_call_len(modrm: u8, sib: Option<u8>) -> Option<usize> {
    let md = modrm >> 6;
    let rm = modrm & 7;
    match md {
        3 => Some(2),
        0 => {
            if rm == 5 {
                Some(6) // [rip + disp32]
            } else if rm == 4 {
                match sib {
                    Some(s) if s & 7 == 5 => Some(7), // SIB with disp32 and no base
                    Some(_) => Some(3),
                    None => None,
                }
            } else {
                Some(2)
            }
        }
        1 => {
            if rm == 4 {
                Some(4)
            } else {
                Some(3)
            }
        }
        _ => {
            if rm == 4 {
                Some(7)
            } else {
                Some(6)
            }
        }
    }
}

/// Returns `true` when the 8 bytes before a candidate return address end with a `call`:
/// `E8 rel32`, or `FF /2` (`call r/m64`) in any register or memory form, with or without a REX
/// prefix. `before[7]` is the byte right before the candidate address.
pub fn looks_like_return_address(before: &[u8; 8]) -> bool {
    if before[3] == 0xE8 {
        return true;
    }
    for len in [2usize, 3, 4, 6, 7] {
        let at = 8 - len;
        if before[at] != 0xFF {
            continue;
        }
        let modrm = before[at + 1];
        if (modrm >> 3) & 7 != 2 {
            continue;
        }
        let sib = if at + 2 < before.len() {
            Some(before[at + 2])
        } else {
            None
        };
        if indirect_call_len(modrm, sib) == Some(len) {
            return true;
        }
    }
    false
}

/// Returns `true` if a Win32 `MEMORY_BASIC_INFORMATION.Protect` mask permits executing.
pub const fn is_executable_protect(prot: u32) -> bool {
    const PAGE_NOACCESS: u32 = 0x01;
    const PAGE_EXECUTE: u32 = 0x10;
    const PAGE_EXECUTE_READ: u32 = 0x20;
    const PAGE_EXECUTE_READWRITE: u32 = 0x40;
    const PAGE_EXECUTE_WRITECOPY: u32 = 0x80;
    const PAGE_GUARD: u32 = 0x100;
    if (prot & (PAGE_GUARD | PAGE_NOACCESS)) != 0 {
        return false;
    }
    (prot & (PAGE_EXECUTE | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY))
        != 0
}

/// Shortens an absolute source path to its last four components, so a dependency path under the
/// user's profile (`C:\Users\<name>\.cargo\...`) never reaches the log. Relative paths are kept.
pub fn trim_source_path(file: &str) -> &str {
    let bytes = file.as_bytes();
    let absolute = bytes.first().is_some_and(|&b| b == b'/' || b == b'\\')
        || (bytes.len() >= 2 && bytes[1] == b':');
    if !absolute {
        return file;
    }
    let mut seps = 0usize;
    for (idx, &b) in bytes.iter().enumerate().rev() {
        if b == b'/' || b == b'\\' {
            seps += 1;
            if seps == 4 {
                return &file[idx + 1..];
            }
        }
    }
    file
}

/// Zero-allocation buffer writer used inside the crash handlers so fatal crashes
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

    fn push_dec(&mut self, mut val: u64) {
        let mut tmp = [0u8; 20];
        let mut start = tmp.len();
        loop {
            start -= 1;
            tmp[start] = b'0' + (val % 10) as u8;
            val /= 10;
            if val == 0 {
                break;
            }
        }
        self.push_bytes(&tmp[start..]);
    }

    /// Pushes at most `max_bytes` of `s`, whole characters only, with control characters and
    /// Unicode line separators turned into spaces (no line injection into the log). A cut string
    /// ends in `...`.
    fn push_sanitized_str(&mut self, s: &str, max_bytes: usize) {
        let limit = self.pos.saturating_add(max_bytes).min(self.buf.len());
        let mut truncated = false;
        for ch in s.chars() {
            let ch = if ch.is_control() || ch == '\u{2028}' || ch == '\u{2029}' {
                ' '
            } else {
                ch
            };
            let mut tmp = [0u8; 4];
            let enc = ch.encode_utf8(&mut tmp).as_bytes();
            if self.pos + enc.len() > limit {
                truncated = true;
                break;
            }
            self.push_bytes(enc);
        }
        if truncated {
            self.push_bytes(b"...");
        }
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

/// Environment switch that enables the `crashtest` F8 console command. Off unless set to `1`.
pub const CRASH_TEST_ENV: &str = "AMERICASM_CRASH_TEST";

/// Parsed `crashtest` argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrashTestKind {
    /// A Rust panic (checks the panic hook).
    Panic,
    /// A write through a null pointer (checks the VEH and the final filter; ends the process).
    NullWrite,
}

impl CrashTestKind {
    pub fn parse(arg: &str) -> Option<Self> {
        match arg.trim().to_ascii_lowercase().as_str() {
            "panic" => Some(Self::Panic),
            "null" => Some(Self::NullWrite),
            _ => None,
        }
    }
}

/// `true` when [`CRASH_TEST_ENV`] is `1`.
pub fn crash_test_enabled() -> bool {
    std::env::var(CRASH_TEST_ENV).is_ok_and(|v| v.trim() == "1")
}

/// Deliberately crashes, to read the crash reports in a live run. Refused (with the console line
/// to show) unless [`crash_test_enabled`].
pub fn run_crash_test(arg: &str) -> Result<(), &'static str> {
    if !crash_test_enabled() {
        return Err("CRASHTEST IS OFF (START THE GAME WITH AMERICASM_CRASH_TEST=1)");
    }
    match CrashTestKind::parse(arg) {
        Some(CrashTestKind::Panic) => panic!("americasm crashtest: forced panic"),
        Some(CrashTestKind::NullWrite) => {
            let target = std::hint::black_box(0usize) as *mut u32;
            // SAFETY: none. This faults on purpose; it only runs when the tester opted in.
            unsafe { core::ptr::write_volatile(target, 0xDEAD) };
            Ok(())
        }
        None => Err("USAGE: CRASHTEST PANIC|NULL"),
    }
}

/// Formats the first line of a panic report into `buf`:
/// `[americasm-panic] sha=<sha> thread=<thread> at <file>:<line>:<col>: <message>`.
/// The line always ends in exactly one `\n` (when `buf` is not empty), the message is capped and
/// cleaned of control characters, and a dependency path is shortened by [`trim_source_path`].
/// Returns the number of bytes written. Zero heap allocations.
pub fn format_panic_report_buf(
    buf: &mut [u8],
    thread: &str,
    location: Option<(&str, u32, u32)>,
    message: &str,
) -> usize {
    let Some(body_len) = buf.len().checked_sub(1) else {
        return 0;
    };
    let n = {
        let mut w = StackBufWriter::new(&mut buf[..body_len]);
        w.push_bytes(b"[americasm-panic] sha=");
        w.push_sanitized_str(crate::diag_log::BUILD_GIT_SHA, 40);
        w.push_bytes(b" thread=");
        w.push_sanitized_str(thread, 64);
        w.push_bytes(b" at ");
        match location {
            Some((file, line, column)) => {
                w.push_sanitized_str(trim_source_path(file), 192);
                w.push_bytes(b":");
                w.push_dec(u64::from(line));
                w.push_bytes(b":");
                w.push_dec(u64::from(column));
            }
            None => w.push_bytes(b"<unknown location>"),
        }
        w.push_bytes(b": ");
        w.push_sanitized_str(message, MAX_PANIC_MESSAGE_BYTES);
        w.pos
    };
    buf[n] = b'\n';
    n + 1
}

/// Appends a formatted crash report cleanly into `path` (creating parent MP directory if needed).
pub fn write_crash_log_to(path: &Path, report: &str) -> std::io::Result<()> {
    let safe_path = crate::sp_isolation::guard_mp_write_path_io(path)?;
    if let Some(parent) = safe_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&safe_path)?;
    file.write_all(report.as_bytes())?;
    file.flush()
}

/// Updates the active title image span so VEH crash reports include exact module-relative RVAs.
pub fn set_title_span(base: usize, size: usize) {
    TITLE_BASE_FOR_CRASH.store(base, Ordering::Release);
    TITLE_SIZE_FOR_CRASH.store(size, Ordering::Release);
}

/// The title image span set by [`set_title_span`] as `(base, size)`, if any.
pub fn title_span() -> Option<(usize, usize)> {
    let base = TITLE_BASE_FOR_CRASH.load(Ordering::Acquire);
    let size = TITLE_SIZE_FOR_CRASH.load(Ordering::Acquire);
    (base != 0 && size != 0).then_some((base, size))
}

/// Formats a [`crate::stall_watch::StallSnapshot`], records it as a crash breadcrumb, and appends
/// it to a specific MP-guarded crash log path (e.g. `<data_mp_dir>/asi-crash.log`).
pub fn record_stall_snapshot_to(
    path: &Path,
    snapshot: &crate::stall_watch::StallSnapshot,
) -> std::io::Result<String> {
    let line = snapshot.to_crash_log_line();
    crate::diag_log::record_crash_breadcrumb(line.trim_end());
    write_crash_log_to(path, &line)?;
    Ok(line)
}

static LAST_STALL_SNAPSHOT: std::sync::OnceLock<
    std::sync::Mutex<Option<crate::stall_watch::StallSnapshot>>,
> = std::sync::OnceLock::new();

/// Returns a clone of the most recent [`crate::stall_watch::StallSnapshot`] captured during this
/// process session (if any), for inclusion in symbolized diagnostic crash bundles.
pub fn last_stall_snapshot() -> Option<crate::stall_watch::StallSnapshot> {
    LAST_STALL_SNAPSHOT
        .get()
        .and_then(|m| m.lock().ok())
        .and_then(|g| g.clone())
}

/// Formats a [`crate::stall_watch::StallSnapshot`], records it in the crash breadcrumb ring, and
/// appends it to the active MP crash log files (`<data_mp_dir>/asi-crash.log` and secondary
/// `%LOCALAPPDATA%\AmericasM\logs\asi-crash.log`).
pub fn record_stall_snapshot(snapshot: &crate::stall_watch::StallSnapshot) -> String {
    if let Ok(mut slot) = LAST_STALL_SNAPSHOT
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
    {
        *slot = Some(snapshot.clone());
    }
    let line = snapshot.to_crash_log_line();
    crate::diag_log::record_crash_breadcrumb(line.trim_end());
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        let mut path_scratch = [0u16; MAX_CRASH_PATH_U16];
        // SAFETY: plain Win32 append to the pre-validated MP crash log paths.
        unsafe { write_crash_report_files(line.as_bytes(), &mut path_scratch) };
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    {
        if let Some(cell) = CRASH_LOG_PATH.get()
            && let Ok(guard) = cell.lock()
            && let Some(path) = guard.as_ref()
        {
            let _ = write_crash_log_to(path, &line);
        }
    }
    line
}

/// Captures a live lock-free thread-stall snapshot against the active [`title_span`] and appends
/// the deduplicated title-RVA summary into `asi-crash.log` and crash breadcrumbs.
///
/// Returns `None` if no title image span has been registered yet.
pub fn capture_and_log_stall_snapshot(mark_tid: u32) -> Option<String> {
    let (base, size) = title_span()?;
    let snapshot = crate::stall_watch::sample_stalled_threads(base, size, mark_tid);
    Some(record_stall_snapshot(&snapshot))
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
/// best-effort `%LOCALAPPDATA%\AmericasM\logs\asi-crash.log` right beside `americasm.log`,
/// plus the final unhandled-exception filter and the panic hook (both once per process).
/// Safe to call multiple times (updates target path without registering duplicate handlers).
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
    PANIC_REPORTS_LOGGED.store(0, Ordering::Release);
    for slot in VEH_SEEN_SITES.iter().chain(PANIC_SEEN_SITES.iter()) {
        slot.store(0, Ordering::Release);
    }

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
        install_unhandled_filter();
    }
    install_panic_hook();
    crate::crash_dump::prepare(data_mp_dir);

    log_path
}

/// Removes the installed Windows VEH crash-log handler and the final filter (called from
/// `runtime::detach`). The panic hook stays: it only writes while a crash log path is set.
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
        uninstall_unhandled_filter();
    }
}

/// Installs the panic hook once per process. It runs before unwinding, so it also records panics
/// that `ffi_guard` catches at hook boundaries (those otherwise only reach the invisible `stderr`).
fn install_panic_hook() {
    if cfg!(test) {
        return;
    }
    PANIC_HOOK_ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            record_panic(info);
            previous(info);
        }));
    });
}

/// Writes `tid:<os thread id>` into `buf`. Never panics, unlike asking `std::thread` for a name
/// while the thread may be tearing down.
fn current_thread_label(buf: &mut [u8; 24]) -> &str {
    #[cfg(windows)]
    let tid = u64::from(unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() });
    #[cfg(not(windows))]
    let tid = 0u64;
    let n = {
        let mut w = StackBufWriter::new(&mut buf[..]);
        w.push_bytes(b"tid:");
        w.push_dec(tid);
        w.pos
    };
    std::str::from_utf8(&buf[..n]).unwrap_or("tid:?")
}

/// Panic hook body: one report per distinct panic site, budgeted. Never calls `diag_log::log`,
/// because the panic may have happened while that mutex was held.
fn record_panic(info: &std::panic::PanicHookInfo<'_>) {
    let location = info.location().map(|l| (l.file(), l.line(), l.column()));
    let (file, line, column) = location.unwrap_or(("<unknown>", 0, 0));
    if !remember_exception_site(
        &PANIC_SEEN_SITES,
        &PANIC_SEEN_NEXT,
        panic_site_key(file, line, column),
    ) {
        return;
    }
    if !claim_veh_report_slot(&PANIC_REPORTS_LOGGED, MAX_PANIC_REPORTS) {
        return;
    }
    let payload = info.payload();
    let message = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("<non-string panic payload>");
    let mut thread_buf = [0u8; 24];
    let thread = current_thread_label(&mut thread_buf);
    let mut buf = [0u8; 2048];
    let header_len = format_panic_report_buf(&mut buf, thread, location, message);
    if let Ok(header) = std::str::from_utf8(&buf[..header_len.saturating_sub(1)]) {
        crate::diag_log::record_crash_breadcrumb(header);
    }
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        let base = TITLE_BASE_FOR_CRASH.load(Ordering::Acquire);
        let size = TITLE_SIZE_FOR_CRASH.load(Ordering::Acquire);
        let n = {
            let mut w = StackBufWriter {
                buf: &mut buf,
                pos: header_len,
            };
            // The first frames are the std panic machinery, so capture more than are useful.
            // SAFETY: only queries module and stack information of the current thread.
            unsafe { write_backtrace_frames(&mut w, b"  stack:\n", 1, 24, base, size) };
            let at = w.pos;
            w.pos = at + crate::crash_context::write_context_line(&mut w.buf[at..]);
            w.pos
        };
        let mut path_scratch = [0u16; MAX_CRASH_PATH_U16];
        // SAFETY: plain Win32 file writes to the pre-validated MP crash log paths.
        unsafe { write_crash_report_files(&buf[..n], &mut path_scratch) };
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
unsafe fn append_crash_bytes_to_slot(
    slot: &[AtomicU16; MAX_CRASH_PATH_U16],
    ready: &AtomicBool,
    bytes: &[u8],
    path_buf: &mut [u16; MAX_CRASH_PATH_U16],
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
    path_buf.fill(0);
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

/// Appends `bytes` to both crash log files. `path_scratch` holds the UTF-16 path while opening.
#[cfg(all(windows, target_arch = "x86_64"))]
unsafe fn write_crash_report_files(bytes: &[u8], path_scratch: &mut [u16; MAX_CRASH_PATH_U16]) {
    unsafe {
        append_crash_bytes_to_slot(
            &CRASH_LOG_UTF16,
            &CRASH_LOG_UTF16_READY,
            bytes,
            path_scratch,
        );
        append_crash_bytes_to_slot(
            &CRASH_LOG_APPDATA_UTF16,
            &CRASH_LOG_APPDATA_UTF16_READY,
            bytes,
            path_scratch,
        );
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
unsafe fn write_crash_report_raw_win32(bytes: &[u8], path_scratch: &mut [u16; MAX_CRASH_PATH_U16]) {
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

    unsafe { write_crash_report_files(bytes, path_scratch) };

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
        let len =
            unsafe { GetModuleFileNameW(hmod, name_w.as_mut_ptr(), name_w.len() as u32) } as usize;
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

const fn in_span(addr: usize, base: usize, size: usize) -> bool {
    base != 0 && addr >= base && addr < base.saturating_add(size)
}

/// Safe non-PII classification of a faulting memory address for crash diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultAddrClass {
    /// Address inside the 64 KiB null guard page (`0x0000..0x10000`), safe small offset.
    NullPage(u64),
    /// Low unmapped offset (`0x10000..0x1000000`, < 16 MiB), safe small offset.
    LowOffset(u64),
    /// Address inside the loaded title image (`title+0x<rva>`).
    ModuleRelative(usize),
    /// Non-canonical x86_64 address hole (`0x0000_8000_0000_0000..=0xFFFF_7FFF_FFFF_FFFF`).
    NonCanonical,
    /// Kernel-space canonical address (`>= 0xFFFF_8000_0000_0000`).
    KernelSpace,
    /// Canonical user-space address outside the title image (raw pointer never logged in `vm_ctx`).
    UserSpace,
}

/// Classifies `addr` without exposing raw user-mode heap/stack pointers or PII.
pub fn classify_fault_addr(addr: u64, title_base: usize, title_size: usize) -> FaultAddrClass {
    if usize::try_from(addr).is_ok_and(|u| in_span(u, title_base, title_size)) {
        return FaultAddrClass::ModuleRelative((addr as usize).saturating_sub(title_base));
    }
    if addr < 0x1_0000 {
        FaultAddrClass::NullPage(addr)
    } else if addr < 0x100_0000 {
        FaultAddrClass::LowOffset(addr)
    } else if addr >= 0xFFFF_8000_0000_0000 {
        FaultAddrClass::KernelSpace
    } else if addr >= 0x0000_8000_0000_0000 {
        FaultAddrClass::NonCanonical
    } else {
        FaultAddrClass::UserSpace
    }
}

fn push_fault_class_fields(
    w: &mut StackBufWriter<'_>,
    fault_addr: Option<u64>,
    title_base: usize,
    title_size: usize,
) {
    w.push_bytes(b" fault_class=");
    let Some(addr) = fault_addr else {
        w.push_bytes(b"n/a");
        return;
    };
    match classify_fault_addr(addr, title_base, title_size) {
        FaultAddrClass::NullPage(off) => {
            w.push_bytes(b"null-page fault_offset=0x");
            w.push_hex(off, 4);
        }
        FaultAddrClass::LowOffset(off) => {
            w.push_bytes(b"low-offset fault_offset=0x");
            w.push_hex(off, 8);
        }
        FaultAddrClass::ModuleRelative(rva) => {
            w.push_bytes(b"module-relative fault_offset=title+0x");
            w.push_hex(rva as u64, 8);
        }
        FaultAddrClass::NonCanonical => w.push_bytes(b"non-canonical"),
        FaultAddrClass::KernelSpace => w.push_bytes(b"kernel-space"),
        FaultAddrClass::UserSpace => w.push_bytes(b"user-space"),
    }
}

/// Formats the lock-free `  vm_ctx: ...` diagnostic line into `buf` with zero heap allocations
/// and zero PII / raw user heap pointers.
pub fn format_vm_context_line_buf(
    buf: &mut [u8],
    rip: u64,
    fault_addr: Option<u64>,
    title_base: usize,
    title_size: usize,
    vm: crate::crash_context::ScriptVmSnapshot,
) -> usize {
    let mut w = StackBufWriter::new(buf);
    w.push_bytes(b"  vm_ctx:");
    let mut sid = [0u8; 32];
    let sid_n = crate::diag_log::copy_session_id_lockfree(&mut sid);
    if sid_n > 0 {
        w.push_bytes(b" session_id=");
        w.push_bytes(&sid[..sid_n]);
    }
    w.push_bytes(b" script_prog_hash=0x");
    w.push_hex(u64::from(vm.active_prog_hash), 8);
    w.push_bytes(b" script_tid=");
    w.push_dec(u64::from(vm.active_thread_id));
    w.push_bytes(b" vm_active=");
    w.push_bytes(if vm.vm_active { b"1" } else { b"0" });
    w.push_bytes(b" last_script_prog=0x");
    w.push_hex(u64::from(vm.last_prog_hash), 8);
    w.push_bytes(b" exception_rva=");
    if usize::try_from(rip).is_ok_and(|u| in_span(u, title_base, title_size)) {
        w.push_bytes(b"0x");
        w.push_hex(((rip as usize) - title_base) as u64, 8);
    } else {
        w.push_bytes(b"outside-title");
    }
    push_fault_class_fields(&mut w, fault_addr, title_base, title_size);
    w.push_bytes(b"\n");
    w.pos
}

/// Formats safe, non-PII register classifications (`null`, `null-page`, `low-offset`, `title+0x...`,
/// `stack`, `non-canonical`, `kernel`) into `buf`. Normal user-space heap addresses are omitted so
/// raw pointers and PII are never exposed even in redacted crash reports.
pub fn format_reg_classes_line_buf(
    buf: &mut [u8],
    regs: &[(&[u8], u64)],
    rsp: u64,
    title_base: usize,
    title_size: usize,
) -> usize {
    let mut w = StackBufWriter::new(buf);
    let mut any = false;
    for &(name, val) in regs {
        let is_stack = (0x1_0000..0x0000_8000_0000_0000).contains(&rsp)
            && val >= rsp
            && val.saturating_sub(rsp) < 64 * 1024;
        enum RegClass {
            Null,
            NullPage(u64),
            LowOffset(u64),
            Title(usize),
            Stack(u64),
            NonCanonical,
            Kernel,
        }
        let cls = if val == 0 {
            RegClass::Null
        } else if usize::try_from(val).is_ok_and(|u| in_span(u, title_base, title_size)) {
            RegClass::Title((val as usize).saturating_sub(title_base))
        } else if is_stack {
            RegClass::Stack(val.saturating_sub(rsp))
        } else if val < 0x1_0000 {
            RegClass::NullPage(val)
        } else if val < 0x100_0000 {
            RegClass::LowOffset(val)
        } else if val >= 0xFFFF_8000_0000_0000 {
            RegClass::Kernel
        } else if val >= 0x0000_8000_0000_0000 {
            RegClass::NonCanonical
        } else {
            continue;
        };
        if !any {
            w.push_bytes(b"  reg_classes:");
            any = true;
        }
        w.push_bytes(b" ");
        w.push_bytes(name);
        w.push_bytes(b"=");
        match cls {
            RegClass::Null => w.push_bytes(b"null"),
            RegClass::NullPage(off) => {
                w.push_bytes(b"null-page(0x");
                w.push_hex(off, 4);
                w.push_bytes(b")");
            }
            RegClass::LowOffset(off) => {
                w.push_bytes(b"low-offset(0x");
                w.push_hex(off, 8);
                w.push_bytes(b")");
            }
            RegClass::Title(rva) => {
                w.push_bytes(b"title+0x");
                w.push_hex(rva as u64, 8);
            }
            RegClass::Stack(off) => {
                w.push_bytes(b"stack(+0x");
                w.push_hex(off, 4);
                w.push_bytes(b")");
            }
            RegClass::NonCanonical => w.push_bytes(b"non-canonical"),
            RegClass::Kernel => w.push_bytes(b"kernel"),
        }
    }
    if any {
        w.push_bytes(b"\n");
    }
    w.pos
}

/// Lowest and highest user-mode addresses worth a `VirtualQuery`.
#[cfg(all(windows, target_arch = "x86_64"))]
const fn is_candidate_user_addr(addr: usize) -> bool {
    addr >= 0x1_0000 && addr < 0x7FFF_FFFF_0000
}

/// True when the 11 bytes at `addr` are inside the title image and in one readable region.
#[cfg(all(windows, target_arch = "x86_64"))]
fn is_title_code_readable(addr: usize, base: usize, size: usize) -> bool {
    let len = crate::crash_context::HANG_KILL_BYTES.len();
    in_span(addr, base, size)
        && in_span(addr + len - 1, base, size)
        && query_region(addr).is_some_and(|r| {
            r.committed
                && crate::discovery::is_readable_protect(r.protect)
                && addr + len <= r.end
        })
}

/// One `VirtualQuery` answer.
#[cfg(all(windows, target_arch = "x86_64"))]
#[derive(Clone, Copy)]
struct RegionInfo {
    base: usize,
    end: usize,
    protect: u32,
    committed: bool,
}

/// `VirtualQuery` without the shared page cache (which is not safe to use inside a handler).
#[cfg(all(windows, target_arch = "x86_64"))]
fn query_region(addr: usize) -> Option<RegionInfo> {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, VirtualQuery};
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: `VirtualQuery` never faults on any address; it only fills `mbi`.
    let n = unsafe {
        VirtualQuery(
            addr as *const core::ffi::c_void,
            &mut mbi,
            core::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if n == 0 {
        return None;
    }
    let base = mbi.BaseAddress as usize;
    let end = base.saturating_add(mbi.RegionSize);
    if addr < base || addr >= end {
        return None;
    }
    Some(RegionInfo {
        base,
        end,
        protect: mbi.Protect,
        committed: mbi.State == MEM_COMMIT,
    })
}

/// Tiny round-robin cache of `VirtualQuery` answers: return addresses cluster in a few modules.
#[cfg(all(windows, target_arch = "x86_64"))]
struct RegionCache {
    slots: [Option<RegionInfo>; 4],
    next: usize,
}

#[cfg(all(windows, target_arch = "x86_64"))]
impl RegionCache {
    const fn new() -> Self {
        Self {
            slots: [None; 4],
            next: 0,
        }
    }

    fn lookup(&mut self, addr: usize) -> Option<RegionInfo> {
        for r in self.slots.iter().flatten() {
            if addr >= r.base && addr < r.end {
                return Some(*r);
            }
        }
        let r = query_region(addr)?;
        self.slots[self.next % self.slots.len()] = Some(r);
        self.next = self.next.wrapping_add(1);
        Some(r)
    }
}

/// Reads 8 bytes at `addr` when they lie in committed readable memory.
#[cfg(all(windows, target_arch = "x86_64"))]
fn read_u64_checked(addr: usize) -> Option<u64> {
    if !is_candidate_user_addr(addr) {
        return None;
    }
    let r = query_region(addr)?;
    if !r.committed
        || !crate::discovery::is_readable_protect(r.protect)
        || addr.checked_add(8)? > r.end
    {
        return None;
    }
    // SAFETY: `[addr, addr + 8)` lies inside one committed readable region.
    Some(unsafe { core::ptr::read_unaligned(addr as *const u64) })
}

/// Executable memory whose preceding bytes decode as a `call` (see [`looks_like_return_address`]).
/// When those bytes cannot be read (region start, execute-only page), executable alone is enough.
#[cfg(all(windows, target_arch = "x86_64"))]
fn is_plausible_return_address(addr: usize, cache: &mut RegionCache) -> bool {
    let Some(r) = cache.lookup(addr) else {
        return false;
    };
    if !r.committed || !is_executable_protect(r.protect) {
        return false;
    }
    if addr - r.base < 8 || !crate::discovery::is_readable_protect(r.protect) {
        return true;
    }
    let mut before = [0u8; 8];
    for (i, b) in before.iter_mut().enumerate() {
        // SAFETY: `[addr - 8, addr)` lies inside the committed readable region `r`.
        *b = unsafe { core::ptr::read_volatile((addr - 8 + i) as *const u8) };
    }
    looks_like_return_address(&before)
}

/// Scans the faulting thread's stack from `rsp` upwards for return addresses. The OS unwinder
/// stops at the manually mapped title image (no unwind data), this does not. The read is bounded by
/// the committed readable region around `rsp` (not the TEB limits: guest threads may run on stacks
/// the host allocated itself) and by 16 KiB.
#[cfg(all(windows, target_arch = "x86_64"))]
fn write_stack_scan(w: &mut StackBufWriter<'_>, rsp: u64, title_base: usize, title_size: usize) {
    const MAX_SCAN_BYTES: usize = 16 * 1024;
    const MAX_RETURNS: usize = 24;
    let rsp = rsp as usize;
    let Some(start) = rsp.checked_add(7).map(|v| v & !7) else {
        return;
    };
    if !is_candidate_user_addr(start) {
        return;
    }
    let Some(stack) = query_region(start) else {
        return;
    };
    if !stack.committed || !crate::discovery::is_readable_protect(stack.protect) {
        return;
    }
    let end = stack.end.min(start.saturating_add(MAX_SCAN_BYTES));
    let mut cache = RegionCache::new();
    let mut found = 0usize;
    let mut slot = start;
    while slot + 8 <= end && found < MAX_RETURNS {
        // SAFETY: `[slot, slot + 8)` lies inside the committed readable stack region.
        let value = unsafe { core::ptr::read_volatile(slot as *const usize) };
        if is_candidate_user_addr(value) && is_plausible_return_address(value, &mut cache) {
            if found == 0 {
                w.push_bytes(b"  stack scan from rsp (newest first):\n");
            }
            w.push_bytes(b"    ret [rsp+0x");
            w.push_hex((slot - rsp) as u64, 4);
            w.push_bytes(b"] 0x");
            w.push_hex(value as u64, 16);
            w.push_bytes(b" (");
            // SAFETY: only module lookups by address.
            unsafe { write_addr_module_label(w, value as u64, title_base, title_size) };
            w.push_bytes(b")\n");
            found += 1;
        }
        slot += 8;
    }
}

/// One line naming what the general registers point at: `title+0x<rva>` for a value inside the
/// title image, or `-> object vt=title+0x<rva>` for a pointer to memory whose first 8 bytes point
/// into the title (a C++ object; the vtable names the class in the IDA database). Registers that
/// match neither are left out; nothing is written when none match.
#[cfg(all(windows, target_arch = "x86_64"))]
fn write_register_targets(
    w: &mut StackBufWriter<'_>,
    c: &windows_sys::Win32::System::Diagnostics::Debug::CONTEXT,
    title_base: usize,
    title_size: usize,
) {
    if title_base == 0 || title_size == 0 {
        return;
    }
    let regs: [(&[u8], u64); 15] = [
        (b"RAX", c.Rax),
        (b"RBX", c.Rbx),
        (b"RCX", c.Rcx),
        (b"RDX", c.Rdx),
        (b"RSI", c.Rsi),
        (b"RDI", c.Rdi),
        (b"RBP", c.Rbp),
        (b"R8", c.R8),
        (b"R9", c.R9),
        (b"R10", c.R10),
        (b"R11", c.R11),
        (b"R12", c.R12),
        (b"R13", c.R13),
        (b"R14", c.R14),
        (b"R15", c.R15),
    ];
    let mut any = false;
    for (name, val) in regs {
        let v = val as usize;
        let (direct, target) = if in_span(v, title_base, title_size) {
            (true, v)
        } else if let Some(first) = read_u64_checked(v)
            && in_span(first as usize, title_base, title_size)
        {
            (false, first as usize)
        } else {
            continue;
        };
        if !any {
            w.push_bytes(b"  reg targets:");
            any = true;
        }
        w.push_bytes(b" ");
        w.push_bytes(name);
        w.push_bytes(if direct {
            b"=title+0x".as_slice()
        } else {
            b"-> object vt=title+0x".as_slice()
        });
        w.push_hex((target - title_base) as u64, 8);
    }
    if any {
        w.push_bytes(b"\n");
    }
}

/// `RtlCaptureStackBackTrace` of the calling thread, one labelled line per frame.
#[cfg(all(windows, target_arch = "x86_64"))]
unsafe fn write_backtrace_frames(
    w: &mut StackBufWriter<'_>,
    heading: &[u8],
    skip: u32,
    max_frames: usize,
    title_base: usize,
    title_size: usize,
) {
    use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
    let mut frames = [core::ptr::null_mut::<core::ffi::c_void>(); 32];
    let want = max_frames.min(frames.len());
    let captured = unsafe {
        RtlCaptureStackBackTrace(
            skip,
            want as u32,
            frames.as_mut_ptr(),
            core::ptr::null_mut(),
        )
    } as usize;
    if captured == 0 {
        return;
    }
    w.push_bytes(heading);
    for (idx, &f_ptr) in frames[..captured.min(want)].iter().enumerate() {
        let f_addr = f_ptr as u64;
        w.push_bytes(b"    #");
        w.push_dec(idx as u64);
        w.push_bytes(b" 0x");
        w.push_hex(f_addr, 16);
        w.push_bytes(b" (");
        unsafe { write_addr_module_label(w, f_addr, title_base, title_size) };
        w.push_bytes(b")\n");
    }
}

/// Formats one full exception report. Shared by the VEH (`kind` = `first-chance`) and the final
/// filter (`kind` = `UNHANDLED process terminating`).
#[cfg(all(windows, target_arch = "x86_64"))]
unsafe fn build_report(
    w: &mut StackBufWriter<'_>,
    rec: &windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_RECORD,
    ctx: Option<&windows_sys::Win32::System::Diagnostics::Debug::CONTEXT>,
    kind: &[u8],
) {
    let code = rec.ExceptionCode as u32;
    let rip = ctx.map_or(rec.ExceptionAddress as u64, |c| c.Rip);
    let rsp = ctx.map_or(0, |c| c.Rsp);
    let is_memory_fault = code == 0xC000_0005 || code == 0xC000_0006;
    let fault = if is_memory_fault && rec.NumberParameters >= 2 {
        Some((
            rec.ExceptionInformation[0],
            rec.ExceptionInformation[1] as u64,
        ))
    } else {
        None
    };
    let base = TITLE_BASE_FOR_CRASH.load(Ordering::Acquire);
    let size = TITLE_SIZE_FOR_CRASH.load(Ordering::Acquire);

    w.push_bytes(b"[americasm-veh] ");
    w.push_bytes(kind);
    w.push_bytes(b" exception=0x");
    w.push_hex(u64::from(code), 8);
    w.push_bytes(b" (");
    w.push_bytes(exception_code_name(code).as_bytes());
    w.push_bytes(b") sha=");
    w.push_bytes(crate::diag_log::BUILD_GIT_SHA.as_bytes());
    w.push_bytes(b" rip=0x");
    w.push_hex(rip, 16);
    w.push_bytes(b" (");
    unsafe { write_addr_module_label(w, rip, base, size) };
    w.push_bytes(b") rsp=0x");
    w.push_hex(rsp, 16);
    w.push_bytes(b" fault_addr=");
    match fault {
        Some((access, addr)) => {
            w.push_bytes(b"0x");
            w.push_hex(addr, 16);
            w.push_bytes(match access {
                0 => b" access=read".as_slice(),
                1 => b" access=write".as_slice(),
                8 => b" access=execute".as_slice(),
                _ => b" access=?".as_slice(),
            });
        }
        None => w.push_bytes(b"n/a"),
    }
    w.push_bytes(b" title_base=0x");
    w.push_hex(base as u64, 16);
    let at = w.pos;
    w.pos = at + crate::crash_context::write_title_build_field(&mut w.buf[at..]);
    w.push_bytes(b"\n");
    if matches!(fault, Some((1, 0))) && is_title_code_readable(rip as usize, base, size) {
        // SAFETY: the 11 bytes at rip lie inside a committed, readable region of the title.
        let code = unsafe {
            core::slice::from_raw_parts(
                rip as usize as *const u8,
                crate::crash_context::HANG_KILL_BYTES.len(),
            )
        };
        if crate::crash_context::is_hang_kill(code, true) {
            w.push_bytes(crate::crash_context::HANG_KILL_VERDICT);
        }
    }

    if let Some(c) = ctx {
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
        let reg_pairs: [(&[u8], u64); 15] = [
            (b"RAX", c.Rax),
            (b"RBX", c.Rbx),
            (b"RCX", c.Rcx),
            (b"RDX", c.Rdx),
            (b"RSI", c.Rsi),
            (b"RDI", c.Rdi),
            (b"RBP", c.Rbp),
            (b"R8", c.R8),
            (b"R9", c.R9),
            (b"R10", c.R10),
            (b"R11", c.R11),
            (b"R12", c.R12),
            (b"R13", c.R13),
            (b"R14", c.R14),
            (b"R15", c.R15),
        ];
        let at = w.pos;
        w.pos = at + format_reg_classes_line_buf(&mut w.buf[at..], &reg_pairs, c.Rsp, base, size);
        write_register_targets(w, c, base, size);
        write_stack_scan(w, c.Rsp, base, size);
    }

    // Frames of the reporting thread itself: handler and dispatcher, then the faulting code
    // when the OS unwinder can walk it.
    unsafe { write_backtrace_frames(w, b"  stack (handler):\n", 1, 12, base, size) };

    let heading = b"  breadcrumbs:\n";
    let mark = w.pos;
    w.push_bytes(heading);
    let spare_start = w.pos;
    let n = crate::diag_log::copy_crash_breadcrumbs_lockfree(&mut w.buf[spare_start..]);
    if n == 0 {
        w.pos = mark;
    } else {
        w.pos = spare_start + n;
    }
    let vm = crate::crash_context::script_vm_snapshot();
    let at = w.pos;
    w.pos = at
        + format_vm_context_line_buf(
            &mut w.buf[at..],
            rip,
            fault.map(|(_, a)| a),
            base,
            size,
            vm,
        );
    // Last line: build, last resource and last native (read by the launcher's crash ID).
    let at = w.pos;
    w.pos = at + crate::crash_context::write_context_line(&mut w.buf[at..]);
}

/// Takes the shared report buffer. Waits up to `wait_ms` for another thread, never for its own.
#[cfg(all(windows, target_arch = "x86_64"))]
fn enter_report_section(wait_ms: u32) -> bool {
    use windows_sys::Win32::System::Threading::{GetCurrentThreadId, Sleep};
    // SAFETY: plain thread-id query.
    let tid = unsafe { GetCurrentThreadId() };
    let mut waited = 0u32;
    loop {
        if !VEH_IN_HANDLER.swap(true, Ordering::AcqRel) {
            REPORT_OWNER_TID.store(tid, Ordering::Release);
            return true;
        }
        if REPORT_OWNER_TID.load(Ordering::Acquire) == tid || waited >= wait_ms {
            return false;
        }
        // SAFETY: plain sleep; only reached from the final filter, never from the VEH.
        unsafe { Sleep(2) };
        waited += 2;
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn leave_report_section() {
    REPORT_OWNER_TID.store(0, Ordering::Release);
    VEH_IN_HANDLER.store(false, Ordering::Release);
}

/// Formats a full report into the static buffer and writes it. Caller holds the report section.
#[cfg(all(windows, target_arch = "x86_64"))]
unsafe fn write_full_report(
    rec: &windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_RECORD,
    ctx: Option<&windows_sys::Win32::System::Diagnostics::Debug::CONTEXT>,
    kind: &[u8],
) {
    // SAFETY: the caller holds `VEH_IN_HANDLER`, so this thread has the scratch to itself.
    let buf = unsafe { &mut *REPORT_SCRATCH.report.get() };
    let path = unsafe { &mut *REPORT_SCRATCH.path.get() };
    let n = {
        let mut w = StackBufWriter::new(&mut buf[..]);
        unsafe { build_report(&mut w, rec, ctx, kind) };
        w.pos
    };
    unsafe { write_crash_report_raw_win32(&buf[..n], path) };
}

/// Releases the report section if the calling thread owns it (after a panic inside a report).
#[cfg(all(windows, target_arch = "x86_64"))]
fn release_report_section_if_owner() {
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    // SAFETY: plain thread-id query.
    let tid = unsafe { GetCurrentThreadId() };
    if REPORT_OWNER_TID.load(Ordering::Acquire) == tid {
        leave_report_section();
    }
}

/// The vectored handler. A panic inside it must never unwind into the OS exception dispatcher
/// (that would abort the process on top of the original fault), so any panic is swallowed, the
/// report section is released and the exception search simply continues.
#[cfg(all(windows, target_arch = "x86_64"))]
unsafe extern "system" fn veh_handler(
    info: *mut windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS,
) -> i32 {
    // SAFETY: forwards the OS-provided pointer unchanged.
    match std::panic::catch_unwind(|| unsafe { veh_handler_impl(info) }) {
        Ok(v) => v,
        Err(_) => {
            release_report_section_if_owner();
            0
        }
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
unsafe fn veh_handler_impl(
    info: *mut windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS,
) -> i32 {
    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn IsDebuggerPresent() -> i32;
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
    let rec = unsafe { &*rec_ptr };
    let ctx = unsafe { ctx_ptr.as_ref() };
    let code = rec.ExceptionCode as u32;
    let is_unhandled_assert = code == 0x8000_0003 && unsafe { IsDebuggerPresent() } == 0;
    if !is_fatal_exception_code(code) && !is_unhandled_assert {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    // SAFETY: plain tick query.
    let now = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() };
    LAST_FATAL_EXCEPTION_MS.store(now.max(1), Ordering::Release);
    // Re-entrancy guard plus a per-install report budget instead of a one-shot latch: this runs
    // before frame-based handlers, so the exception may still be handled further down.
    if !enter_report_section(0) {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let rip = ctx.map_or(rec.ExceptionAddress as u64, |c| c.Rip);
    let new_site = remember_exception_site(
        &VEH_SEEN_SITES,
        &VEH_SEEN_NEXT,
        exception_site_key(code, rip),
    );
    if new_site && claim_veh_report_slot(&VEH_REPORTS_LOGGED, MAX_VEH_REPORTS) {
        unsafe { write_full_report(rec, ctx, b"first-chance") };
    }
    leave_report_section();
    EXCEPTION_CONTINUE_SEARCH
}

/// ABI of a top-level (unhandled) exception filter.
#[cfg(all(windows, target_arch = "x86_64"))]
type TopLevelFilter = unsafe extern "system" fn(
    *const windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS,
) -> i32;

/// Final unhandled-exception filter: the exception that reaches it ends the process, so it is
/// always reported (no budget, no de-duplication, any exception code), then the previous filter
/// runs.
#[cfg(all(windows, target_arch = "x86_64"))]
unsafe extern "system" fn unhandled_filter(
    info: *const windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS,
) -> i32 {
    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
    // A filter that wrapped ours and chains back to it: report once, don't loop.
    if UEF_IN_FILTER.swap(true, Ordering::AcqRel) {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    PROCESS_CRASHED.store(true, Ordering::Release);
    // A panic while reporting must not replace the original fault with an abort: swallow it,
    // release the report section and still chain to the previous filter.
    // SAFETY: forwards the OS-provided pointer unchanged.
    if std::panic::catch_unwind(|| unsafe { report_unhandled(info) }).is_err() {
        release_report_section_if_owner();
    }
    let prev = UEF_PREVIOUS.load(Ordering::Acquire);
    if prev == 0 {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    // SAFETY: `prev` is the non-null filter `SetUnhandledExceptionFilter` returned at install.
    let prev_fn = unsafe { core::mem::transmute::<usize, TopLevelFilter>(prev) };
    unsafe { prev_fn(info) }
}

/// Writes the final report and dump for an unhandled exception (no chaining).
#[cfg(all(windows, target_arch = "x86_64"))]
unsafe fn report_unhandled(
    info: *const windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS,
) {
    if UEF_INSTALLED.load(Ordering::Acquire) && !info.is_null() {
        // SAFETY: the OS passes valid `EXCEPTION_POINTERS` to the top-level filter.
        let rec_ptr = unsafe { (*info).ExceptionRecord };
        let ctx_ptr = unsafe { (*info).ContextRecord };
        if !rec_ptr.is_null() && enter_report_section(250) {
            let rec = unsafe { &*rec_ptr };
            let ctx = unsafe { ctx_ptr.as_ref() };
            unsafe { write_full_report(rec, ctx, b"UNHANDLED process terminating") };
            // Flush terminating crash attribution into americasm.log and boot-state.txt before
            // the dump / Breakpad / OS terminates the process (zero allocations, zero locks).
            let code = rec.ExceptionCode as u32;
            let rip = ctx.map_or(rec.ExceptionAddress as u64, |c| c.Rip);
            let base = TITLE_BASE_FOR_CRASH.load(Ordering::Acquire);
            let size = TITLE_SIZE_FOR_CRASH.load(Ordering::Acquire);
            let title_rva = usize::try_from(rip)
                .ok()
                .filter(|&u| in_span(u, base, size))
                .map(|u| u.saturating_sub(base));
            crate::boot_guard::record_crash_exit_lockfree(code, title_rva);
            let fault_addr = ((code == 0xC000_0005 || code == 0xC000_0006)
                && rec.NumberParameters >= 2)
                .then_some(rec.ExceptionInformation[1] as u64);
            let vm = crate::crash_context::script_vm_snapshot();
            let mut line = [0u8; 512];
            let ln = {
                let mut w = StackBufWriter::new(&mut line);
                w.push_bytes(b"[americasm-veh] UNHANDLED exception=0x");
                w.push_hex(u64::from(code), 8);
                w.push_bytes(b" (");
                w.push_bytes(exception_code_name(code).as_bytes());
                w.push_bytes(b") rip=");
                if let Some(rva) = title_rva {
                    w.push_bytes(b"title+0x");
                    w.push_hex(rva as u64, 8);
                } else {
                    w.push_bytes(b"outside-title");
                }
                w.push_bytes(b" script_prog_hash=0x");
                w.push_hex(u64::from(vm.active_prog_hash), 8);
                w.push_bytes(b" script_tid=");
                w.push_dec(u64::from(vm.active_thread_id));
                w.push_bytes(b" vm_active=");
                w.push_bytes(if vm.vm_active { b"1" } else { b"0" });
                push_fault_class_fields(&mut w, fault_addr, base, size);
                w.pos
            };
            crate::diag_log::write_crash_line_lockfree(b"crash", &line[..ln]);
            // A small local dump the player can choose to send (see `crash_dump`).
            unsafe { crate::crash_dump::write_dump(info.cast()) };
            leave_report_section();
        }
    }
}

/// Puts our final filter back on top when the game registered its own after ours (its
/// Breakpad handler does, and ends the process without calling ours). Ours then reports and
/// writes the dump first, and still hands the crash to the game's handler. Cheap; call it
/// now and then from the runtime thread.
pub fn reassert_unhandled_filter() {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        use windows_sys::Win32::System::Diagnostics::Debug::SetUnhandledExceptionFilter;
        if !UEF_INSTALLED.load(Ordering::Acquire) {
            return;
        }
        let ours = unhandled_filter as *const () as usize;
        // SAFETY: same filter ABI as at install.
        let current = unsafe { SetUnhandledExceptionFilter(Some(unhandled_filter)) };
        let current = current.map_or(0, |f| f as *const () as usize);
        if current != ours && current != 0 {
            UEF_PREVIOUS.store(current, Ordering::Release);
            crate::diag_log::log(
                "crash_filter_reasserted",
                &format!("previous=0x{current:x}"),
            );
        }
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn install_unhandled_filter() {
    use windows_sys::Win32::System::Diagnostics::Debug::SetUnhandledExceptionFilter;
    if UEF_INSTALLED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    // SAFETY: `unhandled_filter` has the exact `LPTOP_LEVEL_EXCEPTION_FILTER` ABI and lives as long
    // as the (pinned) module.
    let prev = unsafe { SetUnhandledExceptionFilter(Some(unhandled_filter)) };
    let ours = unhandled_filter as *const () as usize;
    let prev = prev.map_or(0, |f| f as *const () as usize);
    // Never chain to ourselves (a reinstall after another filter wrapped ours).
    UEF_PREVIOUS.store(if prev == ours { 0 } else { prev }, Ordering::Release);
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn uninstall_unhandled_filter() {
    use windows_sys::Win32::System::Diagnostics::Debug::SetUnhandledExceptionFilter;
    if !UEF_INSTALLED.swap(false, Ordering::AcqRel) {
        return;
    }
    let prev = UEF_PREVIOUS.load(Ordering::Acquire);
    let prev_fn: Option<TopLevelFilter> = if prev == 0 {
        None
    } else {
        // SAFETY: `prev` came from `SetUnhandledExceptionFilter` at install.
        Some(unsafe { core::mem::transmute::<usize, TopLevelFilter>(prev) })
    };
    // SAFETY: restores the filter that was registered before ours.
    let current = unsafe { SetUnhandledExceptionFilter(prev_fn) };
    if current.map_or(0, |f| f as *const () as usize) != unhandled_filter as *const () as usize {
        // Someone registered a filter after ours: put theirs back. Ours may stay in their chain,
        // where it only forwards now that `UEF_INSTALLED` is false.
        // SAFETY: re-registers the filter that was current a moment ago.
        unsafe { SetUnhandledExceptionFilter(current) };
    }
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

#[cfg(test)]
mod report_format_tests {
    use super::*;

    fn panic_line(
        buf_len: usize,
        thread: &str,
        loc: Option<(&str, u32, u32)>,
        msg: &str,
    ) -> String {
        let mut buf = vec![0u8; buf_len];
        let n = format_panic_report_buf(&mut buf, thread, loc, msg);
        String::from_utf8(buf[..n].to_vec()).expect("panic report must stay valid UTF-8")
    }

    #[test]
    fn panic_report_has_sha_thread_location_and_message() {
        let line = panic_line(
            1024,
            "tid:4242",
            Some(("crates/americasm-client-asi/src/runtime.rs", 120, 9)),
            "index out of bounds",
        );
        assert!(line.starts_with("[americasm-panic] sha="));
        assert!(line.contains(crate::diag_log::BUILD_GIT_SHA));
        assert!(line.contains(
            " thread=tid:4242 at crates/americasm-client-asi/src/runtime.rs:120:9: index out of bounds\n"
        ));
        assert!(line.ends_with('\n'));
        assert_eq!(line.matches('\n').count(), 1);
    }

    #[test]
    fn panic_report_message_cannot_inject_lines() {
        let line = panic_line(
            1024,
            "tid:1\nfake",
            Some(("a.rs", 1, 1)),
            "bad\r\n[americasm-veh] UNHANDLED forged\u{2028}x\0y",
        );
        assert_eq!(line.matches('\n').count(), 1, "{line:?}");
        assert!(line.ends_with('\n'));
        assert!(!line.contains('\r') && !line.contains('\0') && !line.contains('\u{2028}'));
        assert!(line.contains("bad  [americasm-veh] UNHANDLED forged x y"));
        assert!(line.contains("thread=tid:1 fake"));
    }

    #[test]
    fn panic_report_caps_long_messages_on_char_boundaries() {
        let long = "é".repeat(2000); // 2 bytes per char
        let line = panic_line(4096, "tid:7", None, &long);
        assert!(line.contains("<unknown location>"));
        assert!(line.ends_with("...\n"));
        assert!(line.len() < 4096);
        let msg_bytes = line.split(": ").last().unwrap().len();
        assert!(msg_bytes <= MAX_PANIC_MESSAGE_BYTES + "...\n".len());

        // A tiny buffer still ends in a newline and stays valid UTF-8.
        let short = panic_line(48, "tid:7", None, &long);
        assert_eq!(short.len(), 48);
        assert!(short.ends_with('\n'));
        assert!(panic_line(1, "t", None, "m") == "\n");
        assert_eq!(format_panic_report_buf(&mut [], "t", None, "m"), 0);
    }

    #[test]
    fn absolute_dependency_paths_lose_the_user_profile() {
        assert_eq!(
            trim_source_path(
                r"C:\Users\someone\.cargo\registry\src\index.crates.io-1949\tokio-1.0\src\rt\mod.rs"
            ),
            r"tokio-1.0\src\rt\mod.rs"
        );
        assert_eq!(
            trim_source_path("/home/someone/.cargo/registry/src/idx/serde-1/src/de/mod.rs"),
            "serde-1/src/de/mod.rs"
        );
        assert_eq!(
            trim_source_path("crates/americasm-client-asi/src/runtime.rs"),
            "crates/americasm-client-asi/src/runtime.rs"
        );
        assert_eq!(trim_source_path(r"C:\a.rs"), r"C:\a.rs");
    }

    #[test]
    fn return_address_decoder_accepts_call_forms() {
        // call rel32: E8 xx xx xx xx
        assert!(looks_like_return_address(&[
            0x90, 0x90, 0x90, 0xE8, 1, 2, 3, 4
        ]));
        // call rax: FF D0
        assert!(looks_like_return_address(&[0, 0, 0, 0, 0, 0, 0xFF, 0xD0]));
        // call r11 with REX: 41 FF D3
        assert!(looks_like_return_address(&[
            0, 0, 0, 0, 0, 0x41, 0xFF, 0xD3
        ]));
        // call [rip+disp32]: FF 15 xx xx xx xx
        assert!(looks_like_return_address(&[0, 0, 0xFF, 0x15, 1, 2, 3, 4]));
        // call [rsp+disp8]: FF 54 24 08
        assert!(looks_like_return_address(&[
            0, 0, 0, 0, 0xFF, 0x54, 0x24, 0x08
        ]));
        // call [rax+disp8]: FF 50 08
        assert!(looks_like_return_address(&[
            0, 0, 0, 0, 0, 0xFF, 0x50, 0x08
        ]));
        // call [rsp+disp32]: FF 94 24 xx xx xx xx
        assert!(looks_like_return_address(&[
            0, 0xFF, 0x94, 0x24, 1, 2, 3, 4
        ]));
        // call [rax]: FF 10
        assert!(looks_like_return_address(&[0, 0, 0, 0, 0, 0, 0xFF, 0x10]));
    }

    #[test]
    fn return_address_decoder_rejects_data_and_other_opcodes() {
        assert!(!looks_like_return_address(&[0; 8]));
        assert!(!looks_like_return_address(&[0xFF; 8]));
        assert!(!looks_like_return_address(&[0x41; 8]));
        // jmp rax (FF /4) is not a call.
        assert!(!looks_like_return_address(&[0, 0, 0, 0, 0, 0, 0xFF, 0xE0]));
        // FF 15 needs six bytes; at the end of the window it is too short.
        assert!(!looks_like_return_address(&[0, 0, 0, 0, 0, 0, 0xFF, 0x15]));
        // FF 54 (needs SIB + disp8, 4 bytes) placed as a 3-byte instruction.
        assert!(!looks_like_return_address(&[
            0, 0, 0, 0, 0, 0xFF, 0x54, 0x24
        ]));
        // E8 at the wrong distance.
        assert!(!looks_like_return_address(&[0xE8, 0, 0, 0, 0, 0, 0, 0]));
    }

    #[test]
    fn executable_protect_masks() {
        assert!(is_executable_protect(0x10));
        assert!(is_executable_protect(0x20));
        assert!(is_executable_protect(0x40));
        assert!(is_executable_protect(0x80));
        assert!(!is_executable_protect(0x04));
        assert!(!is_executable_protect(0x02));
        assert!(!is_executable_protect(0x100 | 0x20));
        assert!(!is_executable_protect(0x01));
    }

    #[test]
    fn exception_sites_are_reported_once() {
        let ring = [const { AtomicU64::new(0) }; 4];
        let next = AtomicUsize::new(0);
        let a = exception_site_key(0xC000_0005, 0x1000);
        let b = exception_site_key(0xC000_0005, 0x2000);
        let c = exception_site_key(0xC000_0094, 0x1000);
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert!(remember_exception_site(&ring, &next, a));
        assert!(!remember_exception_site(&ring, &next, a));
        assert!(remember_exception_site(&ring, &next, b));
        assert!(remember_exception_site(&ring, &next, c));
        assert!(!remember_exception_site(&ring, &next, b));
        // The ring forgets the oldest site once full.
        for rip in 0..4u64 {
            assert!(remember_exception_site(
                &ring,
                &next,
                exception_site_key(1, 0x9000 + rip)
            ));
        }
        assert!(remember_exception_site(&ring, &next, a));
        assert_ne!(exception_site_key(0, 0), 0);
    }

    #[test]
    fn panic_site_keys_distinguish_location() {
        let k = panic_site_key("src/a.rs", 10, 5);
        assert_eq!(k, panic_site_key("src/a.rs", 10, 5));
        assert_ne!(k, panic_site_key("src/a.rs", 11, 5));
        assert_ne!(k, panic_site_key("src/a.rs", 10, 6));
        assert_ne!(k, panic_site_key("src/b.rs", 10, 5));
        assert_ne!(k, 0);
    }

    #[test]
    fn crash_test_needs_opt_in_and_a_known_kind() {
        assert_eq!(CrashTestKind::parse(" PANIC "), Some(CrashTestKind::Panic));
        assert_eq!(CrashTestKind::parse("null"), Some(CrashTestKind::NullWrite));
        assert_eq!(CrashTestKind::parse("segv"), None);
        if !crash_test_enabled() {
            assert!(run_crash_test("null").is_err());
            assert!(run_crash_test("panic").is_err());
        }
    }

    #[test]
    fn new_exception_names() {
        assert_eq!(exception_code_name(0xC000_0374), "HEAP_CORRUPTION");
        assert_eq!(exception_code_name(0xE06D_7363), "CPP_EXCEPTION");
        assert!(!is_fatal_exception_code(0xE06D_7363));
    }

    #[test]
    fn stall_snapshot_records_into_mp_crash_log() {
        let base = 0x0000_7FF7_1000_0000usize;
        let size = 0x0800_0000usize;
        let captured = vec![
            crate::stall_watch::CapturedThreadStack {
                tid: 100,
                frames: vec![
                    0x0000_7FFD_AAAA_0010,
                    (base + 0x0020_1000) as u64,
                    (base + 0x0020_2000) as u64,
                ],
            },
            crate::stall_watch::CapturedThreadStack {
                tid: 101,
                frames: vec![0x0000_7FFD_BBBB_0020],
            },
        ];
        let snap = crate::stall_watch::format_stall_snapshot(&captured, 2, base, size, 100);
        let dir = std::env::temp_dir().join(format!(
            "americasm-stall-crash-test-{}",
            std::process::id()
        ));
        let log_path = dir.join("data-mp").join(CRASH_LOG_FILENAME);
        let _ = std::fs::remove_file(&log_path);

        let line = record_stall_snapshot_to(&log_path, &snap)
            .expect("writing stall snapshot to data-mp/asi-crash.log must succeed");
        assert!(line.starts_with("[americasm-stall] sha="));
        assert!(line.contains("threads=2 no_title_frames=1"));
        assert!(line.contains("1x*[wait>201000,202000]"));

        let on_disk = std::fs::read_to_string(&log_path).expect("crash log should exist");
        assert!(on_disk.contains("[americasm-stall]"));
        assert!(on_disk.contains("1x*[wait>201000,202000]"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fault_addr_classification_covers_null_low_module_noncanonical_and_hides_user_ptrs() {
        let base = 0x0000_7FF7_1000_0000usize;
        let size = 0x0800_0000usize;
        assert_eq!(
            classify_fault_addr(0x0, base, size),
            FaultAddrClass::NullPage(0x0)
        );
        assert_eq!(
            classify_fault_addr(0x3e, base, size),
            FaultAddrClass::NullPage(0x3e)
        );
        assert_eq!(
            classify_fault_addr(0x2_0040, base, size),
            FaultAddrClass::LowOffset(0x2_0040)
        );
        assert_eq!(
            classify_fault_addr((base + 0x03DE_5770) as u64, base, size),
            FaultAddrClass::ModuleRelative(0x03DE_5770)
        );
        assert_eq!(
            classify_fault_addr(0x8000_0000_0000_0000, base, size),
            FaultAddrClass::NonCanonical
        );
        assert_eq!(
            classify_fault_addr(0xFFFF_8000_1234_5678, base, size),
            FaultAddrClass::KernelSpace
        );
        assert_eq!(
            classify_fault_addr(0x0000_01E4_AABB_CCDD, base, size),
            FaultAddrClass::UserSpace
        );
    }

    #[test]
    fn vm_context_and_reg_classes_attribute_rva_03de5770_without_leaking_heap_ptrs() {
        let sid = crate::diag_log::ensure_session_id();
        let base = 0x0000_7FF7_1000_0000usize;
        let size = 0x0800_0000usize;
        let rip = (base + 0x03DE_5770) as u64;
        let vm = crate::crash_context::ScriptVmSnapshot {
            active_prog_hash: 0x5b5e_effe,
            active_thread_id: 19,
            vm_active: true,
            last_prog_hash: 0x5b5e_effe,
            last_thread_id: 19,
        };

        let mut vm_buf = [0u8; 512];
        let n = format_vm_context_line_buf(&mut vm_buf, rip, Some(0x0000_01E4_AABB_CCDD), base, size, vm);
        let vm_line = std::str::from_utf8(&vm_buf[..n]).unwrap();
        assert!(vm_line.contains(&format!("session_id={sid}")));
        assert!(vm_line.contains("script_prog_hash=0x5b5eeffe"));
        assert!(vm_line.contains("script_tid=19"));
        assert!(vm_line.contains("vm_active=1"));
        assert!(vm_line.contains("exception_rva=0x03de5770"));
        assert!(vm_line.contains("fault_class=user-space"));
        assert!(!vm_line.contains("aabbccdd"), "raw user heap pointer must never appear in vm_ctx");

        let mut low_buf = [0u8; 512];
        let n_low = format_vm_context_line_buf(&mut low_buf, rip, Some(0x0000_0000_0000_003e), base, size, vm);
        let low_line = std::str::from_utf8(&low_buf[..n_low]).unwrap();
        assert!(low_line.contains("fault_class=null-page fault_offset=0x003e"));

        let rsp = 0x0000_0080_1000_0000u64;
        let regs: [(&[u8], u64); 6] = [
            (b"RAX", 0x0000_0000_0000_003e),
            (b"RBX", 0x0000_01E4_AABB_CCDD),
            (b"RCX", (base + 0x03DE_2550) as u64),
            (b"RDX", 0xDEAD_BEEF_0000_0000),
            (b"RSI", 0x0000_0000_0002_0010),
            (b"RDI", rsp + 0x48),
        ];
        let mut reg_buf = [0u8; 512];
        let nr = format_reg_classes_line_buf(&mut reg_buf, &regs, rsp, base, size);
        let reg_line = std::str::from_utf8(&reg_buf[..nr]).unwrap();
        assert!(reg_line.contains("RAX=null-page(0x003e)"));
        assert!(reg_line.contains("RCX=title+0x03de2550"));
        assert!(reg_line.contains("RDX=non-canonical"));
        assert!(reg_line.contains("RSI=low-offset(0x00020010)"));
        assert!(reg_line.contains("RDI=stack(+0x0048)"));
        assert!(!reg_line.contains("RBX="), "normal user-space heap pointer must be omitted");
        assert!(!reg_line.contains("aabbccdd"));

        // Corrupted kernel RSP must not classify nearby registers as stack.
        let kernel_rsp = 0xFFFF_F800_1000_0000u64;
        let kregs: [(&[u8], u64); 1] = [(b"RAX", kernel_rsp + 0x20)];
        let kn = format_reg_classes_line_buf(&mut reg_buf, &kregs, kernel_rsp, base, size);
        let kline = std::str::from_utf8(&reg_buf[..kn]).unwrap();
        assert!(kline.contains("RAX=kernel"), "kernel RSP must classify as kernel: {kline}");
    }
}
