//! A small crash dump when the game dies, kept on the player's PC.
//!
//! The final unhandled-exception filter (`crash.rs`) calls [`write_dump`] after the text report.
//! Only a player who starts the client with `AMERICASM_CRASH_DUMPS=1` enables the writer.
//! It writes `<data-mp>/last-crash.dmp` with:
//!
//! - the module list (file names only, never folder paths: `MiniDumpFilterModulePaths`),
//! - the faulting thread's registers and stack, with every stack value that is not a pointer
//!   zeroed (`MiniDumpFilterMemory`), so text such as names or chat on the stack is not kept,
//! - no other thread (their registers alone made the dump about 1.3 MB with ~190 threads; the
//!   `[americasm-stall]` snapshots in the crash log already show where they were),
//! - no heap or other process memory.
//!
//! The launcher moves the file into its own folder and sends it only when the player presses
//! "Send this crash" (`session_health.rs` and `bug_report.rs` in the installer). Automatic bug
//! reports never carry it.
//!
//! `dbghelp.dll` and the target path are prepared at install, so the crash path loads no
//! library and allocates nothing.

use std::path::Path;
#[cfg(all(windows, target_arch = "x86_64"))]
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};

/// File name inside `<data-mp>`.
pub const DUMP_FILENAME: &str = "last-crash.dmp";

/// Written when the process ends through a normal exit (for example the window's close button)
/// that no crash came before. The launcher reads it as a clean end of the session.
pub const EXIT_MARK_FILENAME: &str = "exit-clean.txt";

/// `MiniDumpNormal | MiniDumpFilterMemory | MiniDumpFilterModulePaths`.
pub const DUMP_TYPE: u32 = 0x0000_0008 | 0x0000_0080;

/// Thread write flags removed for every thread but the faulting one: all of them, so the thread
/// is left out (`ThreadWriteThread`, stack, context, backing store, instruction window, ...).
pub const OTHER_THREAD_DROP_FLAGS: u32 = u32::MAX;

/// `ThreadCallback` and `ThreadExCallback`.
pub fn is_thread_callback(callback_type: u32) -> bool {
    callback_type == 0 || callback_type == 1
}

/// The thread write flags to keep for `thread_id` when `crash_tid` faulted.
pub fn thread_write_flags(flags: u32, thread_id: u32, crash_tid: u32) -> u32 {
    if thread_id == crash_tid {
        flags
    } else {
        flags & !OTHER_THREAD_DROP_FLAGS
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
mod win {
    use super::*;

    const MAX_PATH_U16: usize = 520;
    static PATH: [AtomicU16; MAX_PATH_U16] = [const { AtomicU16::new(0) }; MAX_PATH_U16];
    static READY: AtomicBool = AtomicBool::new(false);
    static WRITE_DUMP: AtomicUsize = AtomicUsize::new(0);
    static WRITTEN: AtomicBool = AtomicBool::new(false);
    static CRASH_TID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    static EXIT_PATH: [AtomicU16; MAX_PATH_U16] = [const { AtomicU16::new(0) }; MAX_PATH_U16];
    static EXIT_READY: AtomicBool = AtomicBool::new(false);

    fn store_path(slot: &[AtomicU16; MAX_PATH_U16], path: &Path) -> bool {
        use std::os::windows::ffi::OsStrExt;
        let mut i = 0usize;
        for u in path.as_os_str().encode_wide() {
            if i + 1 >= MAX_PATH_U16 {
                return false;
            }
            slot[i].store(u, Ordering::Relaxed);
            i += 1;
        }
        slot[i].store(0, Ordering::Relaxed);
        i > 0
    }

    fn load_path(slot: &[AtomicU16; MAX_PATH_U16]) -> [u16; MAX_PATH_U16] {
        let mut path = [0u16; MAX_PATH_U16];
        for (d, s) in path.iter_mut().zip(slot.iter()) {
            *d = s.load(Ordering::Relaxed);
            if *d == 0 {
                break;
            }
        }
        path
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *const core::ffi::c_void,
            disposition: u32,
            flags: u32,
            template: *mut core::ffi::c_void,
        ) -> *mut core::ffi::c_void;
        fn WriteFile(
            file: *mut core::ffi::c_void,
            buf: *const u8,
            len: u32,
            written: *mut u32,
            overlapped: *mut core::ffi::c_void,
        ) -> i32;
    }
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const CREATE_ALWAYS: u32 = 2;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    const INVALID_HANDLE: isize = -1;

    /// No allocation and no Rust lock: runs in `DllMain(DLL_PROCESS_DETACH)`.
    pub fn write_exit_mark() {
        if !EXIT_READY.load(Ordering::Acquire) {
            return;
        }
        let path = load_path(&EXIT_PATH);
        // SAFETY: Win32 calls with a NUL-terminated path and a static buffer.
        unsafe {
            let file = CreateFileW(
                path.as_ptr(),
                GENERIC_WRITE,
                0,
                core::ptr::null(),
                CREATE_ALWAYS,
                FILE_ATTRIBUTE_NORMAL,
                core::ptr::null_mut(),
            );
            if file.is_null() || file as isize == INVALID_HANDLE {
                return;
            }
            let text = b"clean\n";
            let mut n = 0u32;
            WriteFile(file, text.as_ptr(), text.len() as u32, &mut n, core::ptr::null_mut());
            windows_sys::Win32::Foundation::CloseHandle(file);
        }
    }

    type MiniDumpWriteDumpFn = unsafe extern "system" fn(
        process: *mut core::ffi::c_void,
        pid: u32,
        file: *mut core::ffi::c_void,
        dump_type: u32,
        exception: *const ExceptionInfo,
        user_stream: *const core::ffi::c_void,
        callback: *const CallbackInfo,
    ) -> i32;

    /// `MINIDUMP_EXCEPTION_INFORMATION` (dbghelp packs its structs to 4).
    #[repr(C, packed(4))]
    pub struct ExceptionInfo {
        thread_id: u32,
        pointers: *const core::ffi::c_void,
        client_pointers: i32,
    }

    /// `MINIDUMP_CALLBACK_INFORMATION`.
    #[repr(C, packed(4))]
    pub struct CallbackInfo {
        routine: unsafe extern "system" fn(*mut core::ffi::c_void, *const u8, *mut u32) -> i32,
        param: *mut core::ffi::c_void,
    }

    const _: () = assert!(core::mem::size_of::<ExceptionInfo>() == 16);
    const _: () = assert!(core::mem::size_of::<CallbackInfo>() == 16);

    /// `MINIDUMP_CALLBACK_INPUT`: `ProcessId` u32 @0, `ProcessHandle` @4, `CallbackType` u32 @12,
    /// then the union, whose thread variants start with `ThreadId` u32 @16.
    const CALLBACK_TYPE_OFF: usize = 12;
    const THREAD_ID_OFF: usize = 16;

    unsafe extern "system" fn callback(
        _param: *mut core::ffi::c_void,
        input: *const u8,
        output: *mut u32,
    ) -> i32 {
        // dbghelp calls this from native code: a panic must not unwind through it (and no
        // logging or allocation here, the process is already dying). 1 = carry on dumping.
        std::panic::catch_unwind(|| {
            // SAFETY: dbghelp passes a valid MINIDUMP_CALLBACK_INPUT / OUTPUT for the call.
            unsafe { filter_thread_flags(input, output) }
        })
        .unwrap_or(1)
    }

    /// # Safety
    /// `input` / `output` are null or the `MINIDUMP_CALLBACK_INPUT` / `OUTPUT` dbghelp passed.
    unsafe fn filter_thread_flags(input: *const u8, output: *mut u32) -> i32 {
        if input.is_null() || output.is_null() {
            return 1;
        }
        // SAFETY: per this function's contract.
        unsafe {
            let kind = core::ptr::read_unaligned(input.add(CALLBACK_TYPE_OFF) as *const u32);
            if is_thread_callback(kind) {
                let tid = core::ptr::read_unaligned(input.add(THREAD_ID_OFF) as *const u32);
                let flags = core::ptr::read_unaligned(output);
                core::ptr::write_unaligned(
                    output,
                    thread_write_flags(flags, tid, CRASH_TID.load(Ordering::Relaxed)),
                );
            }
        }
        1
    }

    // Run each case in a fresh process. The crash filter keeps process-wide
    // state, and changing the parent's environment would race parallel tests.
    #[test]
    fn local_dumps_require_opt_in() {
        use std::{env, fs, process::Command};

        const CASE: &str = "AMERICASM_DUMP_TEST_CASE";
        const FLAG: &str = "AMERICASM_CRASH_DUMPS";
        if let Ok(case) = env::var(CASE) {
            let dir = env::temp_dir().join(format!("am-dump-{}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            super::prepare(&dir);
            super::write_exit_mark();
            let marker = fs::read(dir.join(EXIT_MARK_FILENAME)).unwrap();
            fs::remove_file(dir.join(EXIT_MARK_FILENAME)).unwrap();
            fs::remove_dir(&dir).unwrap();
            assert_eq!(marker, b"clean\n");
            let enabled = case == "1";
            assert_eq!(READY.load(Ordering::Acquire), enabled, "case {case}");
            assert_eq!(WRITE_DUMP.load(Ordering::Acquire) != 0, enabled);
            return;
        }
        for case in ["unset", "0", "true", "1"] {
            let mut probe = Command::new(env::current_exe().unwrap());
            probe.args(["--exact", "crash_dump::win::local_dumps_require_opt_in"])
                .env(CASE, case)
                .env_remove(FLAG);
            if case != "unset" {
                probe.env(FLAG, case);
            }
            let result = probe.output().unwrap();
            let stdout = String::from_utf8_lossy(&result.stdout);
            assert!(
                result.status.success() && stdout.contains("1 passed"),
                "case {case}: {stdout} {}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
    }

    pub fn prepare(data_mp_dir: &Path) {
        if let Ok(p) =
            crate::sp_isolation::guard_mp_write_path(&data_mp_dir.join(EXIT_MARK_FILENAME))
        {
            EXIT_READY.store(false, Ordering::Release);
            EXIT_READY.store(store_path(&EXIT_PATH, &p), Ordering::Release);
        }
        // Decide before the handler runs. A normal exit still needs its marker
        // even when dump collection is off or the dump path cannot be used.
        READY.store(false, Ordering::Release);
        if std::env::var("AMERICASM_CRASH_DUMPS").as_deref() != Ok("1") {
            return;
        }
        let Ok(path) =
            crate::sp_isolation::guard_mp_write_path(&data_mp_dir.join(DUMP_FILENAME))
        else {
            return;
        };
        let stored = store_path(&PATH, &path);
        if WRITE_DUMP.load(Ordering::Acquire) == 0 {
            let name: Vec<u16> = "dbghelp.dll\0".encode_utf16().collect();
            // SAFETY: plain library load and symbol lookup at install time.
            unsafe {
                let module =
                    windows_sys::Win32::System::LibraryLoader::LoadLibraryW(name.as_ptr());
                if !module.is_null()
                    && let Some(f) = windows_sys::Win32::System::LibraryLoader::GetProcAddress(
                        module,
                        c"MiniDumpWriteDump".as_ptr().cast(),
                    )
                {
                    WRITE_DUMP.store(f as usize, Ordering::Release);
                }
            }
        }
        READY.store(stored, Ordering::Release);
    }

    /// # Safety
    /// Only from the final unhandled-exception filter, with the pointers the OS passed it.
    pub unsafe fn write(pointers: *const core::ffi::c_void) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId,
        };

        if !READY.load(Ordering::Acquire) || WRITTEN.swap(true, Ordering::AcqRel) {
            return;
        }
        let f = WRITE_DUMP.load(Ordering::Acquire);
        if f == 0 {
            return;
        }
        let path = load_path(&PATH);
        // SAFETY: Win32 calls with a NUL-terminated path; `f` is MiniDumpWriteDump.
        unsafe {
            let file = CreateFileW(
                path.as_ptr(),
                GENERIC_WRITE,
                0,
                core::ptr::null(),
                CREATE_ALWAYS,
                FILE_ATTRIBUTE_NORMAL,
                core::ptr::null_mut(),
            );
            if file.is_null() || file as isize == INVALID_HANDLE {
                return;
            }
            let tid = GetCurrentThreadId();
            CRASH_TID.store(tid, Ordering::Relaxed);
            let exc = ExceptionInfo {
                thread_id: tid,
                pointers,
                client_pointers: 0,
            };
            let cb = CallbackInfo {
                routine: callback,
                param: core::ptr::null_mut(),
            };
            let write = core::mem::transmute::<usize, MiniDumpWriteDumpFn>(f);
            let _ = write(
                GetCurrentProcess(),
                GetCurrentProcessId(),
                file,
                DUMP_TYPE,
                if pointers.is_null() { core::ptr::null() } else { &exc },
                core::ptr::null(),
                &cb,
            );
            CloseHandle(file);
        }
    }
}

/// Prepares the exit marker and, with local consent, the dump path and `dbghelp.dll`.
pub fn prepare(data_mp_dir: &Path) {
    #[cfg(all(windows, target_arch = "x86_64"))]
    win::prepare(data_mp_dir);
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    let _ = data_mp_dir;
}

/// Writes the dump once per process.
///
/// # Safety
/// Only from the final unhandled-exception filter, with the `EXCEPTION_POINTERS` it was given.
#[cfg(all(windows, target_arch = "x86_64"))]
pub unsafe fn write_dump(pointers: *const core::ffi::c_void) {
    unsafe { win::write(pointers) }
}

/// Marks a normal process exit for the launcher, unless a crash came before it (see
/// `crash::exit_looks_clean`). Called from `DllMain(DLL_PROCESS_DETACH)` at process exit.
pub fn write_exit_mark() {
    #[cfg(all(windows, target_arch = "x86_64"))]
    win::write_exit_mark();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_faulting_thread_is_in_the_dump() {
        let all = 0x7f;
        assert_eq!(thread_write_flags(all, 5, 5), all);
        // Every other thread is left out entirely (no ThreadWriteThread flag).
        assert_eq!(thread_write_flags(all, 6, 5), 0);
        assert!(is_thread_callback(0) && is_thread_callback(1) && !is_thread_callback(2));
        // Filtered memory and no module paths, nothing beyond a normal dump.
        assert_eq!(DUMP_TYPE, 0x88);
    }
}
