//! Host-independent load path for `americasm.asi`.
//!
//! Some programs that run the title have no mod loader, or one that reads a folder nobody knows.
//! Windows itself offers a way in that does not depend on the host at all: a program that imports
//! `xinput1_4.dll` or `version.dll` takes the file of that name beside itself before the one in
//! `System32`. This library is that file. Copied beside the host program under one of the names
//! in [`PROXY_FILE_NAMES`] it
//!
//! 1. passes every call through to the real system library of the same name, and
//! 2. loads `americasm.asi` once, when multiplayer is switched on for this launch
//!    (`AMERICASM_MP=1` / `CTA_MP=1`). In singleplayer it is a pure pass-through.
//!
//! Nothing is injected into another process and no code of the host is touched.

use std::path::{Path, PathBuf};

/// File names this library may be installed under: the system libraries it stands in for.
pub const PROXY_FILE_NAMES: [&str; 2] = ["xinput1_4.dll", "version.dll"];

/// Text kept in the binary so the installer can tell its own stand-in from a foreign file.
pub const PROXY_MARKER: &str = "AMERICASM-LOAD-PROXY-V1";

/// Variable naming the mod file to load, when the default places do not fit.
pub const MOD_PATH_ENV: &str = "AMERICASM_ASI";

/// `1`, `true`, `on`, `yes` (any case, surrounding space ignored).
pub fn is_truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "on" | "yes"
    )
}

/// Whether this launch asked for multiplayer: the first of `AMERICASM_MP`, `CTA_MP` that is set
/// decides.
pub fn mp_requested(americasm_mp: Option<&str>, cta_mp: Option<&str>) -> bool {
    americasm_mp.or(cta_mp).is_some_and(is_truthy)
}

/// Where the mod is looked for, in order: the explicit path, then `mods` beside the stand-in,
/// `mods` one folder up (host program in `bin\`), then beside the stand-in itself.
pub fn mod_candidates(proxy_dir: &Path, explicit: Option<&str>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(path) = explicit.map(str::trim).filter(|p| !p.is_empty()) {
        out.push(PathBuf::from(path));
    }
    out.push(proxy_dir.join("mods").join("americasm.asi"));
    if let Some(parent) = proxy_dir.parent() {
        out.push(parent.join("mods").join("americasm.asi"));
    }
    out.push(proxy_dir.join("americasm.asi"));
    out
}

/// The system library a stand-in file name forwards to, or `None` for any other name (then
/// nothing is forwarded and every call reports failure).
pub fn forward_target(own_file_name: &str) -> Option<&'static str> {
    PROXY_FILE_NAMES
        .into_iter()
        .find(|name| name.eq_ignore_ascii_case(own_file_name.trim()))
}

#[cfg(all(windows, target_arch = "x86_64"))]
mod win {
    use super::{MOD_PATH_ENV, PROXY_MARKER, forward_target, mod_candidates, mp_requested};
    use core::ffi::c_void;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::PathBuf;
    use std::sync::Once;
    use std::sync::atomic::{AtomicPtr, AtomicU8, AtomicU32, AtomicUsize, Ordering};

    unsafe extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
        fn GetModuleFileNameW(module: *mut c_void, buf: *mut u16, len: u32) -> u32;
        fn GetSystemDirectoryW(buf: *mut u16, len: u32) -> u32;
        fn GetCurrentThreadId() -> u32;
        #[cfg(not(test))]
        fn DisableThreadLibraryCalls(module: *mut c_void) -> i32;
        #[cfg(not(test))]
        fn TrySubmitThreadpoolCallback(
            callback: unsafe extern "system" fn(*mut c_void, *mut c_void),
            context: *mut c_void,
            environ: *const c_void,
        ) -> i32;
    }

    static OWN_MODULE: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());
    static REAL_MODULE: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());
    static REAL_ONCE: Once = Once::new();
    /// Mod load state: [`MOD_IDLE`], [`MOD_LOADING`] or [`MOD_DONE`].
    static MOD_STATE: AtomicU8 = AtomicU8::new(MOD_IDLE);
    /// Thread running the mod load while [`MOD_STATE`] is [`MOD_LOADING`].
    static MOD_LOADER_THREAD: AtomicU32 = AtomicU32::new(0);
    const MOD_IDLE: u8 = 0;
    const MOD_LOADING: u8 = 1;
    const MOD_DONE: u8 = 2;
    /// Keeps [`PROXY_MARKER`] in the binary.
    #[used]
    static MARKER: &str = PROXY_MARKER;

    fn wide(path: &std::ffi::OsStr) -> Vec<u16> {
        path.encode_wide().chain(core::iter::once(0)).collect()
    }

    /// Full path of this library, as Windows loaded it.
    fn own_path() -> Option<PathBuf> {
        let module = OWN_MODULE.load(Ordering::Acquire);
        if module.is_null() {
            return None;
        }
        let mut buf = vec![0u16; 1024];
        // SAFETY: `buf` is writable for `buf.len()` UTF-16 units.
        let len = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) };
        if len == 0 || len as usize >= buf.len() {
            return None;
        }
        Some(PathBuf::from(std::ffi::OsString::from_wide(
            &buf[..len as usize],
        )))
    }

    /// The real system library of the same name, from the system folder by full path (so the
    /// search can never come back to this file).
    fn real_module() -> *mut c_void {
        REAL_ONCE.call_once(|| {
            let Some(name) = own_path()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .and_then(|n| forward_target(&n))
            else {
                return;
            };
            let mut buf = vec![0u16; 512];
            // SAFETY: `buf` is writable for `buf.len()` UTF-16 units.
            let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) };
            if len == 0 || len as usize >= buf.len() {
                return;
            }
            let system = PathBuf::from(std::ffi::OsString::from_wide(&buf[..len as usize]));
            let path = wide(system.join(name).as_os_str());
            // SAFETY: NUL-terminated path; called outside the loader lock (first forwarded call
            // or the deferred start).
            let module = unsafe { LoadLibraryW(path.as_ptr()) };
            REAL_MODULE.store(module, Ordering::Release);
        });
        REAL_MODULE.load(Ordering::Acquire)
    }

    /// Loads the mod once, only when this launch asked for multiplayer.
    ///
    /// Not a `std::sync::Once`: while the mod loads, its own start-up (or a library it pulls
    /// in) can call one of this proxy's forwarded exports on the same thread. A `Once` would
    /// wait on itself there forever. That nested call returns at once and is forwarded; calls
    /// from other threads still wait, so the host does not run ahead of the mod.
    fn load_mod_once() {
        // SAFETY: plain kernel32 call.
        let me = unsafe { GetCurrentThreadId() };
        match MOD_STATE.compare_exchange(MOD_IDLE, MOD_LOADING, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => {
                MOD_LOADER_THREAD.store(me, Ordering::Release);
                load_mod();
                MOD_STATE.store(MOD_DONE, Ordering::Release);
            }
            Err(MOD_DONE) => {}
            Err(_) => {
                if MOD_LOADER_THREAD.load(Ordering::Acquire) == me {
                    return;
                }
                while MOD_STATE.load(Ordering::Acquire) != MOD_DONE {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn begin_test_load_on_this_thread() {
        MOD_STATE.store(MOD_LOADING, Ordering::Release);
        // SAFETY: plain kernel32 call.
        MOD_LOADER_THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::Release);
    }

    #[cfg(test)]
    pub(super) fn load_mod_once_for_test() {
        load_mod_once();
    }

    #[cfg(test)]
    pub(super) fn finish_test_load() {
        MOD_STATE.store(MOD_DONE, Ordering::Release);
    }

    fn load_mod() {
        let var = |name: &str| std::env::var(name).ok();
        if !mp_requested(var("AMERICASM_MP").as_deref(), var("CTA_MP").as_deref()) {
            return;
        }
        let Some(dir) = own_path().and_then(|p| p.parent().map(PathBuf::from)) else {
            return;
        };
        for candidate in mod_candidates(&dir, var(MOD_PATH_ENV).as_deref()) {
            if !candidate.is_file() {
                continue;
            }
            let path = wide(candidate.as_os_str());
            // SAFETY: NUL-terminated path, outside the loader lock. The mod guards against
            // a second copy itself, so a host that also loads it is harmless.
            if !unsafe { LoadLibraryW(path.as_ptr()) }.is_null() {
                return;
            }
        }
    }

    /// An export of the real library, by name (NUL-terminated) or by ordinal.
    #[derive(Clone, Copy)]
    pub(super) enum Symbol {
        Name(&'static [u8]),
        Ordinal(u16),
    }

    /// Address of `symbol` in the real library, cached in `slot`; 0 when it cannot be found.
    pub(super) fn resolve(slot: &AtomicUsize, symbol: Symbol) -> usize {
        let cached = slot.load(Ordering::Relaxed);
        if cached != 0 {
            return cached;
        }
        load_mod_once();
        let module = real_module();
        if module.is_null() {
            return 0;
        }
        let name = match symbol {
            Symbol::Name(name) => name.as_ptr(),
            // `GetProcAddress` takes an ordinal as a pointer whose value is the ordinal.
            Symbol::Ordinal(ordinal) => usize::from(ordinal) as *const u8,
        };
        // SAFETY: `module` is a loaded library; `name` is NUL-terminated or an ordinal.
        let address = unsafe { GetProcAddress(module, name) } as usize;
        slot.store(address, Ordering::Relaxed);
        address
    }

    #[cfg(not(test))]
    unsafe extern "system" fn deferred_start(_instance: *mut c_void, _context: *mut c_void) {
        load_mod_once();
        let _ = real_module();
    }

    /// Entry point: remembers the module and defers everything else to the thread pool, so
    /// nothing is loaded under the loader lock.
    ///
    /// # Safety
    /// Called only by the Windows loader.
    #[cfg(not(test))]
    #[unsafe(no_mangle)]
    pub unsafe extern "system" fn DllMain(
        module: *mut c_void,
        reason: u32,
        _reserved: *mut c_void,
    ) -> i32 {
        const DLL_PROCESS_ATTACH: u32 = 1;
        if reason == DLL_PROCESS_ATTACH {
            OWN_MODULE.store(module, Ordering::Release);
            // SAFETY: plain kernel32 calls that are allowed under the loader lock.
            unsafe {
                let _ = DisableThreadLibraryCalls(module);
                let _ = TrySubmitThreadpoolCallback(
                    deferred_start,
                    core::ptr::null_mut(),
                    core::ptr::null(),
                );
            }
        }
        1
    }
}

/// Defines one pass-through export. Every argument of these interfaces is an integer or a
/// pointer; on x64 Windows the first four travel in registers and the rest on the stack, so
/// taking and passing on eight machine words carries any of them unchanged. `$fail` is returned
/// when the real library is missing.
#[cfg(all(windows, target_arch = "x86_64"))]
macro_rules! forward {
    ($($export:ident => $symbol:expr, $fail:expr;)*) => {$(
        /// Pass-through to the export of the same name (or ordinal) in the real library.
        ///
        /// # Safety
        /// Same contract as the real export.
        #[unsafe(no_mangle)]
        #[allow(non_snake_case, clippy::too_many_arguments)]
        pub unsafe extern "system" fn $export(
            a: usize, b: usize, c: usize, d: usize, e: usize, f: usize, g: usize, h: usize,
        ) -> usize {
            static SLOT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
            let address = win::resolve(&SLOT, $symbol);
            if address == 0 {
                return $fail;
            }
            // SAFETY: `address` is the real export; see the macro docs for the signature.
            let real: unsafe extern "system" fn(
                usize, usize, usize, usize, usize, usize, usize, usize,
            ) -> usize = unsafe { core::mem::transmute(address) };
            unsafe { real(a, b, c, d, e, f, g, h) }
        }
    )*};
}

/// `ERROR_DEVICE_NOT_CONNECTED`: what XInput reports for an empty controller slot.
#[cfg(all(windows, target_arch = "x86_64"))]
const NOT_CONNECTED: usize = 1167;

#[cfg(all(windows, target_arch = "x86_64"))]
forward! {
    XInputGetState => win::Symbol::Name(b"XInputGetState\0"), NOT_CONNECTED;
    XInputSetState => win::Symbol::Name(b"XInputSetState\0"), NOT_CONNECTED;
    XInputGetCapabilities => win::Symbol::Name(b"XInputGetCapabilities\0"), NOT_CONNECTED;
    XInputEnable => win::Symbol::Name(b"XInputEnable\0"), 0;
    XInputGetBatteryInformation => win::Symbol::Name(b"XInputGetBatteryInformation\0"), NOT_CONNECTED;
    XInputGetKeystroke => win::Symbol::Name(b"XInputGetKeystroke\0"), NOT_CONNECTED;
    XInputGetAudioDeviceIds => win::Symbol::Name(b"XInputGetAudioDeviceIds\0"), NOT_CONNECTED;
    AmericasmXInputOrd100 => win::Symbol::Ordinal(100), NOT_CONNECTED;
    AmericasmXInputOrd101 => win::Symbol::Ordinal(101), NOT_CONNECTED;
    AmericasmXInputOrd102 => win::Symbol::Ordinal(102), NOT_CONNECTED;
    AmericasmXInputOrd103 => win::Symbol::Ordinal(103), NOT_CONNECTED;
    AmericasmXInputOrd104 => win::Symbol::Ordinal(104), NOT_CONNECTED;
    AmericasmXInputOrd108 => win::Symbol::Ordinal(108), NOT_CONNECTED;
    AmericasmXInputOrd109 => win::Symbol::Ordinal(109), NOT_CONNECTED;
    GetFileVersionInfoA => win::Symbol::Name(b"GetFileVersionInfoA\0"), 0;
    GetFileVersionInfoByHandle => win::Symbol::Name(b"GetFileVersionInfoByHandle\0"), 0;
    GetFileVersionInfoExA => win::Symbol::Name(b"GetFileVersionInfoExA\0"), 0;
    GetFileVersionInfoExW => win::Symbol::Name(b"GetFileVersionInfoExW\0"), 0;
    GetFileVersionInfoSizeA => win::Symbol::Name(b"GetFileVersionInfoSizeA\0"), 0;
    GetFileVersionInfoSizeExA => win::Symbol::Name(b"GetFileVersionInfoSizeExA\0"), 0;
    GetFileVersionInfoSizeExW => win::Symbol::Name(b"GetFileVersionInfoSizeExW\0"), 0;
    GetFileVersionInfoSizeW => win::Symbol::Name(b"GetFileVersionInfoSizeW\0"), 0;
    GetFileVersionInfoW => win::Symbol::Name(b"GetFileVersionInfoW\0"), 0;
    VerFindFileA => win::Symbol::Name(b"VerFindFileA\0"), 0;
    VerFindFileW => win::Symbol::Name(b"VerFindFileW\0"), 0;
    VerInstallFileA => win::Symbol::Name(b"VerInstallFileA\0"), 0;
    VerInstallFileW => win::Symbol::Name(b"VerInstallFileW\0"), 0;
    VerLanguageNameA => win::Symbol::Name(b"VerLanguageNameA\0"), 0;
    VerLanguageNameW => win::Symbol::Name(b"VerLanguageNameW\0"), 0;
    VerQueryValueA => win::Symbol::Name(b"VerQueryValueA\0"), 0;
    VerQueryValueW => win::Symbol::Name(b"VerQueryValueW\0"), 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiplayer_is_asked_for_by_the_first_variable_that_is_set() {
        assert!(mp_requested(Some("1"), None));
        assert!(mp_requested(None, Some(" TRUE ")));
        assert!(!mp_requested(Some("0"), Some("1")));
        assert!(!mp_requested(None, None));
        assert!(!mp_requested(Some(""), None));
    }

    #[test]
    fn the_mod_is_looked_for_beside_the_host_and_one_folder_up() {
        let dir = Path::new("root").join("bin");
        assert_eq!(
            mod_candidates(&dir, Some(" custom.asi ")),
            [
                PathBuf::from("custom.asi"),
                dir.join("mods").join("americasm.asi"),
                Path::new("root").join("mods").join("americasm.asi"),
                dir.join("americasm.asi"),
            ]
        );
        assert_eq!(mod_candidates(&dir, Some("  ")).len(), 3);
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn a_forwarded_call_made_while_the_mod_loads_on_the_same_thread_does_not_wait() {
        // Pretend this thread is inside the mod load, as when the mod's start-up calls one of
        // our exports. A `std::sync::Once` deadlocked here.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            win::begin_test_load_on_this_thread();
            win::load_mod_once_for_test();
            tx.send(()).unwrap();
            win::finish_test_load();
        });
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("nested load_mod_once call waited on itself");
    }

    #[test]
    fn only_the_known_names_are_forwarded() {
        assert_eq!(forward_target("XINPUT1_4.dll"), Some("xinput1_4.dll"));
        assert_eq!(forward_target("version.dll"), Some("version.dll"));
        assert_eq!(forward_target("dxgi.dll"), None);
    }
}
