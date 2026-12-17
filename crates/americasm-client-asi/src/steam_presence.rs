//! Steam "in-game" status while the client runs.
//!
//! Steam shows a user as playing an app while a process holds a Steam pipe opened with that app's
//! id. This module opens one for Source SDK Base 2006 (app [`STEAM_APP_ID`]), a free tool every
//! Steam account has, so friends see the player is in a game.
//!
//! Nothing is shipped: the Steam client's own `steamclient64.dll` is loaded from the Steam folder
//! named in the registry (`HKCU\Software\Valve\Steam`). The work runs on its own background thread,
//! never on the game thread. When Steam is not installed or not running, or anything fails, one line
//! goes to the diag log and the client carries on; the thread looks again every [`RETRY_EVERY`]
//! while Steam is closed, and connects again when Steam restarts.
//!
//! The process keeps its own Steam integration: when a Steam module is already loaded or
//! `SteamAppId` or `SteamGameId` already names an app (Steam started the process, also as a
//! non-Steam shortcut), this stays off. `AMERICASM_STEAM_PRESENCE=0` (or `off`,
//! `false`, `no`) turns it off. [`stop`] closes the Steam pipe when the client quits; when the
//! process ends Steam drops the status by itself.
//!
//! Steam takes the app id from the process environment (`SteamAppId`, `SteamGameId`). Both are
//! set to [`STEAM_APP_ID`] before `steamclient64.dll` is loaded and stay set while the presence
//! runs: the library may read them when it loads, when it connects and again when it reconnects
//! to a restarted Steam, so putting the old values back right after connecting could drop or
//! mislabel the status. [`stop`] puts the previous values back after closing the pipe.

use std::path::PathBuf;
use std::time::Duration;

/// Source SDK Base 2006.
pub const STEAM_APP_ID: u32 = 215;

/// The switch: `AMERICASM_STEAM_PRESENCE=0` turns the Steam status off.
pub const ENV_SWITCH: &str = "AMERICASM_STEAM_PRESENCE";

/// How often the thread looks at Steam again (closed, started or restarted).
pub const RETRY_EVERY: Duration = Duration::from_secs(30);

/// Whether the switch's value leaves the presence on. Unset or anything else than `0`, `off`,
/// `false` or `no` means on.
#[must_use]
pub fn presence_enabled(switch: Option<&str>) -> bool {
    switch.is_none_or(|v| {
        !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        )
    })
}

/// Whether `SteamAppId` already names a real Steam app for this process (the process is a Steam
/// title, or Steam started it): then its own Steam integration is left alone.
#[must_use]
pub fn process_has_steam_app(steam_app_id: Option<&str>) -> bool {
    steam_app_id.is_some_and(|v| {
        let v = v.trim();
        !v.is_empty() && v != "0"
    })
}

/// Whether the registry's `ActiveProcess\pid` names a running Steam client. Steam writes 0 when
/// it exits; `alive` catches a stale pid left by a crash.
#[must_use]
pub fn steam_running(pid: Option<u32>, alive: impl Fn(u32) -> bool) -> bool {
    pid.is_some_and(|p| p != 0 && alive(p))
}

/// Where `steamclient64.dll` may be, best first: the path the running Steam client registered
/// (`ActiveProcess\SteamClientDll64`), then in the Steam folder from `SteamPath` (written with
/// forward slashes) and the machine-wide `InstallPath`. Empty values are skipped, duplicates
/// (case and slash insensitive) dropped.
#[must_use]
pub fn steamclient_candidates(
    active_dll: Option<&str>,
    steam_path: Option<&str>,
    install_path: Option<&str>,
) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    let mut push = |p: String| {
        let p = p.replace('/', "\\");
        let key = p.to_ascii_lowercase();
        if !keys.contains(&key) {
            keys.push(key);
            out.push(PathBuf::from(p));
        }
    };
    if let Some(dll) = active_dll.map(str::trim).filter(|s| !s.is_empty()) {
        push(dll.to_owned());
    }
    for dir in [steam_path, install_path].into_iter().flatten() {
        let dir = dir.trim().trim_end_matches(['/', '\\']);
        if !dir.is_empty() {
            push(format!("{dir}\\steamclient64.dll"));
        }
    }
    out
}

/// The environment variables Steam reads the app id from.
pub const APP_ENV: [&str; 2] = ["SteamAppId", "SteamGameId"];

/// Sets [`APP_ENV`] to [`STEAM_APP_ID`] through `set` and returns the previous values (read with
/// `get`), for [`restore_app_env`].
pub fn pin_app_env(
    get: impl Fn(&str) -> Option<String>,
    mut set: impl FnMut(&str, Option<&str>),
) -> [Option<String>; 2] {
    let app = STEAM_APP_ID.to_string();
    APP_ENV.map(|name| {
        let previous = get(name);
        set(name, Some(&app));
        previous
    })
}

/// Puts back the values [`pin_app_env`] returned; `None` removes the variable.
pub fn restore_app_env(saved: [Option<String>; 2], mut set: impl FnMut(&str, Option<&str>)) {
    for (name, value) in APP_ENV.iter().zip(saved) {
        set(name, value.as_deref());
    }
}

/// Starts the Steam status thread once (no-op when switched off or not on Windows x64).
pub fn start() {
    #[cfg(all(windows, target_arch = "x86_64", not(test)))]
    imp::start();
}

/// Closes the Steam pipe (the status goes away) and ends the thread. Never blocks: if the thread
/// is busy connecting, it closes the pipe itself as soon as it sees the stop.
pub fn stop() {
    #[cfg(all(windows, target_arch = "x86_64", not(test)))]
    imp::stop();
}

// Hook for `crate::steam_identity` (player identifiers): the only addition to this module.
/// Runs `f` with the open connection's ISteamClient, pipe and user, holding the connection so
/// it cannot be closed meanwhile. `None` while no connection is open.
#[cfg(all(windows, target_arch = "x86_64", not(test)))]
pub(crate) fn with_connection<R>(f: impl FnOnce(usize, i32, i32) -> R) -> Option<R> {
    imp::with_connection(f)
}

#[cfg(all(windows, target_arch = "x86_64", not(test)))]
mod imp {
    use super::{
        ENV_SWITCH, RETRY_EVERY, STEAM_APP_ID, pin_app_env, presence_enabled,
        process_has_steam_app, restore_app_env, steam_running, steamclient_candidates,
    };
    use core::ffi::c_void;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    const HKEY_CURRENT_USER: isize = 0x8000_0001_u32 as i32 as isize;
    const HKEY_LOCAL_MACHINE: isize = 0x8000_0002_u32 as i32 as isize;
    const RRF_RT_REG_SZ: u32 = 0x0000_0002;
    const RRF_RT_REG_DWORD: u32 = 0x0000_0010;
    const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x0000_0008;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegGetValueW(
            hkey: isize,
            sub_key: *const u16,
            value: *const u16,
            flags: u32,
            kind: *mut u32,
            data: *mut c_void,
            data_len: *mut u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn GetExitCodeProcess(process: *mut c_void, code: *mut u32) -> i32;
        // Same signature as the crate's other declaration (`stall_watch`).
        fn CloseHandle(handle: isize) -> i32;
        fn GetEnvironmentVariableW(name: *const u16, buf: *mut u16, size: u32) -> u32;
        fn SetEnvironmentVariableW(name: *const u16, value: *const u16) -> i32;
    }

    type CreateInterfaceFn = unsafe extern "system" fn(*const u8, *mut i32) -> *mut c_void;
    // ISteamClient's first five slots have kept their order in every version.
    type CreateSteamPipeFn = unsafe extern "system" fn(*mut c_void) -> i32;
    type BReleaseSteamPipeFn = unsafe extern "system" fn(*mut c_void, i32) -> bool;
    type ConnectToGlobalUserFn = unsafe extern "system" fn(*mut c_void, i32) -> i32;
    type ReleaseUserFn = unsafe extern "system" fn(*mut c_void, i32, i32);

    /// Interface versions asked for, newest first; each has the slots used here.
    const CLIENT_VERSIONS: [&[u8]; 6] = [
        b"SteamClient021\0",
        b"SteamClient020\0",
        b"SteamClient019\0",
        b"SteamClient018\0",
        b"SteamClient017\0",
        b"SteamClient016\0",
    ];

    /// An open pipe and user: Steam shows the status while it is open.
    struct Connection {
        client: usize,
        pipe: i32,
        user: i32,
        steam_pid: u32,
    }

    impl Connection {
        /// Closes the pipe. Call only while the Steam client it was opened with still runs.
        fn release(self) {
            // SAFETY: `client` is the live ISteamClient of steamclient64.dll, which stays loaded;
            // `pipe`/`user` came from it; slots 1 and 4 are BReleaseSteamPipe and ReleaseUser.
            unsafe {
                let this = self.client as *mut c_void;
                let vtable = *(this as *const *const usize);
                let release_user: ReleaseUserFn = core::mem::transmute(*vtable.add(4));
                let release_pipe: BReleaseSteamPipeFn = core::mem::transmute(*vtable.add(1));
                release_user(this, self.pipe, self.user);
                let _ = release_pipe(this, self.pipe);
            }
        }
    }

    static STARTED: AtomicBool = AtomicBool::new(false);
    static STOP: AtomicBool = AtomicBool::new(false);
    static CONNECTION: Mutex<Option<Connection>> = Mutex::new(None);
    /// `SteamAppId`/`SteamGameId` as they were before [`pin_app_env`]; taken once on stop.
    static SAVED_ENV: Mutex<Option<[Option<String>; 2]>> = Mutex::new(None);

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(core::iter::once(0)).collect()
    }

    fn log(detail: &str) {
        crate::diag_log::log("steam_presence", detail);
    }

    pub(super) fn start() {
        if STARTED.swap(true, Ordering::AcqRel) {
            return;
        }
        if !presence_enabled(std::env::var(ENV_SWITCH).ok().as_deref()) {
            log(&format!("off ({ENV_SWITCH})"));
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("am-steam-presence".to_owned())
            .spawn(|| americasm_hook::ffi_guard("steam_presence::run", (), run));
        if spawned.is_err() {
            log("off: could not start its thread");
        }
    }

    pub(super) fn stop() {
        STOP.store(true, Ordering::Release);
        // `try_lock`: never wait on the thread while it is connecting; it then closes the pipe and
        // restores the environment itself.
        if let Ok(mut slot) = CONNECTION.try_lock() {
            if let Some(conn) = slot.take() {
                if steam_pid() == Some(conn.steam_pid) {
                    conn.release();
                }
                log("closed");
            }
            restore_env(SAVED_ENV.try_lock().ok());
        }
    }

    // Hook for `crate::steam_identity` (see `super::with_connection`).
    pub(super) fn with_connection<R>(f: impl FnOnce(usize, i32, i32) -> R) -> Option<R> {
        let slot = CONNECTION.lock().ok()?;
        let conn = slot.as_ref()?;
        Some(f(conn.client, conn.pipe, conn.user))
    }

    /// Puts back the environment saved by [`pin_app_env`], once (after the pipe is closed).
    fn restore_env(slot: Option<std::sync::MutexGuard<'_, Option<[Option<String>; 2]>>>) {
        if let Some(saved) = slot.and_then(|mut s| s.take()) {
            restore_app_env(saved, env_set);
        }
    }

    fn stopping() -> bool {
        STOP.load(Ordering::Acquire) || crate::runtime::is_detaching()
    }

    fn run() {
        if let Some(why) = owned_by_process() {
            log(&format!("off: {why}"));
            return;
        }
        // Before the library loads and for as long as the presence runs (see the module docs).
        // `SteamAppId` and `SteamGameId` were unset or 0 here (`owned_by_process`).
        let saved = pin_app_env(env_get, env_set);
        if let Ok(mut slot) = SAVED_ENV.lock() {
            *slot = Some(saved);
        }
        let mut client: Option<usize> = None;
        let mut last_note = String::new();
        while !stopping() {
            let note = tick(&mut client);
            // One line per change, not one per retry.
            if !note.is_empty() && note != last_note {
                log(&note);
            }
            if !note.is_empty() {
                last_note = note;
            }
            let until = Instant::now() + RETRY_EVERY;
            while Instant::now() < until && !stopping() {
                std::thread::sleep(Duration::from_millis(250));
            }
        }
        if let Ok(mut slot) = CONNECTION.lock()
            && let Some(conn) = slot.take()
        {
            if steam_pid() == Some(conn.steam_pid) {
                conn.release();
            }
            log("closed");
        }
        restore_env(SAVED_ENV.lock().ok());
    }

    /// Why this process's own Steam integration must be left alone, if it has one.
    fn owned_by_process() -> Option<&'static str> {
        for name in super::APP_ENV {
            if process_has_steam_app(std::env::var(name).ok().as_deref()) {
                return Some("the process already runs as a Steam app (SteamAppId/SteamGameId)");
            }
        }
        for module in ["steam_api64.dll", "steamclient64.dll"] {
            let name = wide(module);
            // SAFETY: NUL-terminated name; no reference is taken on the module.
            if !unsafe { GetModuleHandleW(name.as_ptr()) }.is_null() {
                return Some("the process already loaded Steam");
            }
        }
        None
    }

    /// One look at Steam: connects when it runs and no pipe is open, forgets a pipe of a Steam
    /// that exited. Returns the line to log (empty: nothing new).
    fn tick(client: &mut Option<usize>) -> String {
        let pid = steam_pid();
        let Ok(mut slot) = CONNECTION.lock() else {
            return String::new();
        };
        if stopping() {
            return String::new();
        }
        if let Some(conn) = slot.as_ref() {
            if pid == Some(conn.steam_pid) {
                return String::new();
            }
            // Steam exited or restarted: its end of the pipe is gone, nothing to release.
            *slot = None;
        }
        let Some(pid) = pid else {
            return "Steam is not running; looking again every 30 s".to_owned();
        };
        let iface = match *client {
            Some(c) => c,
            None => match load_client() {
                Ok(c) => {
                    *client = Some(c);
                    c
                }
                Err(e) => return format!("not shown: {e}"),
            },
        };
        match connect(iface) {
            Ok((pipe, user)) => {
                let conn = Connection {
                    client: iface,
                    pipe,
                    user,
                    steam_pid: pid,
                };
                if stopping() {
                    conn.release();
                    return String::new();
                }
                *slot = Some(conn);
                format!("on: Steam shows app {STEAM_APP_ID} (Source SDK Base 2006)")
            }
            Err(e) => format!("not shown: {e}"),
        }
    }

    /// The running Steam client's pid, from the registry, checked against the live processes.
    fn steam_pid() -> Option<u32> {
        let pid = reg_dword(
            HKEY_CURRENT_USER,
            r"Software\Valve\Steam\ActiveProcess",
            "pid",
        );
        steam_running(pid, process_alive).then(|| pid.unwrap_or(0))
    }

    fn process_alive(pid: u32) -> bool {
        // SAFETY: plain kernel32 calls on a handle this function owns and closes.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return false;
            }
            let mut code = 0u32;
            let alive = GetExitCodeProcess(h, &mut code) != 0 && code == STILL_ACTIVE;
            CloseHandle(h as isize);
            alive
        }
    }

    /// Loads the Steam client library and returns its ISteamClient.
    fn load_client() -> Result<usize, String> {
        let active = reg_string(
            HKEY_CURRENT_USER,
            r"Software\Valve\Steam\ActiveProcess",
            "SteamClientDll64",
        );
        let steam_path = reg_string(HKEY_CURRENT_USER, r"Software\Valve\Steam", "SteamPath");
        let install = reg_string(
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\WOW6432Node\Valve\Steam",
            "InstallPath",
        );
        let candidates =
            steamclient_candidates(active.as_deref(), steam_path.as_deref(), install.as_deref());
        let Some(dll) = candidates.iter().find(|p| p.is_file()) else {
            return Err("Steam is not installed (no steamclient64.dll)".to_owned());
        };
        // Its own dependencies sit beside it; load them from there first.
        if let Some(dir) = dll.parent() {
            for dep in ["tier0_s64.dll", "vstdlib_s64.dll"] {
                let _ = load_library(&dir.join(dep));
            }
        }
        let module = load_library(dll).ok_or("could not load steamclient64.dll")?;
        // SAFETY: `module` is loaded; the name is NUL-terminated.
        let proc = unsafe { GetProcAddress(module, c"CreateInterface".as_ptr().cast()) };
        if proc.is_null() {
            return Err("steamclient64.dll has no CreateInterface".to_owned());
        }
        // SAFETY: CreateInterface has this signature in every Steam client library.
        let create: CreateInterfaceFn = unsafe { core::mem::transmute(proc) };
        for version in CLIENT_VERSIONS {
            let mut rc = 0i32;
            // SAFETY: NUL-terminated version string; `rc` is a valid out pointer.
            let iface = unsafe { create(version.as_ptr(), &mut rc) };
            if !iface.is_null() {
                return Ok(iface as usize);
            }
        }
        Err("steamclient64.dll offers no known ISteamClient".to_owned())
    }

    fn load_library(path: &Path) -> Option<*mut c_void> {
        let name = wide(&path.to_string_lossy());
        // SAFETY: absolute NUL-terminated path; the module stays loaded for the process's life
        // (Steam's threads run in it).
        let h = unsafe {
            LoadLibraryExW(
                name.as_ptr(),
                core::ptr::null_mut(),
                LOAD_WITH_ALTERED_SEARCH_PATH,
            )
        };
        (!h.is_null()).then_some(h)
    }

    /// Opens a pipe and logs on as the Steam user; `run` has set `SteamAppId`/`SteamGameId` to the
    /// app already and keeps them set.
    fn connect(iface: usize) -> Result<(i32, i32), String> {
        // SAFETY: `iface` is a live ISteamClient; slots 0, 1 and 2 are CreateSteamPipe,
        // BReleaseSteamPipe and ConnectToGlobalUser in every version (see `CLIENT_VERSIONS`).
        unsafe {
            let this = iface as *mut c_void;
            let vtable = *(this as *const *const usize);
            let create_pipe: CreateSteamPipeFn = core::mem::transmute(*vtable.add(0));
            let release_pipe: BReleaseSteamPipeFn = core::mem::transmute(*vtable.add(1));
            let connect_user: ConnectToGlobalUserFn = core::mem::transmute(*vtable.add(2));
            let pipe = create_pipe(this);
            if pipe == 0 {
                Err("Steam refused a pipe".to_owned())
            } else {
                let user = connect_user(this, pipe);
                if user == 0 {
                    let _ = release_pipe(this, pipe);
                    Err("Steam refused the user (not logged in?)".to_owned())
                } else {
                    Ok((pipe, user))
                }
            }
        }
    }

    fn env_get(name: &str) -> Option<String> {
        let n = wide(name);
        let mut buf = vec![0u16; 64];
        loop {
            // SAFETY: `buf` holds `buf.len()` u16s; the name is NUL-terminated.
            let len =
                unsafe { GetEnvironmentVariableW(n.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) }
                    as usize;
            if len == 0 {
                return None;
            }
            if len < buf.len() {
                return Some(String::from_utf16_lossy(&buf[..len]));
            }
            buf.resize(len, 0);
        }
    }

    /// Sets (or with `None` removes) a variable in the Win32 environment, which has its own lock;
    /// steamclient reads it from there.
    fn env_set(name: &str, value: Option<&str>) {
        let n = wide(name);
        let v = value.map(wide);
        // SAFETY: NUL-terminated strings, or null to remove the variable.
        unsafe {
            SetEnvironmentVariableW(
                n.as_ptr(),
                v.as_ref().map_or(core::ptr::null(), |v| v.as_ptr()),
            );
        }
    }

    fn reg_raw(root: isize, key: &str, value: &str, flags: u32, buf: &mut [u8]) -> Option<usize> {
        let k = wide(key);
        let v = wide(value);
        let mut len = buf.len() as u32;
        // SAFETY: `buf` is writable for `len` bytes; key and value names are NUL-terminated.
        let rc = unsafe {
            RegGetValueW(
                root,
                k.as_ptr(),
                v.as_ptr(),
                flags,
                core::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut len,
            )
        };
        (rc == 0).then_some(len as usize)
    }

    fn reg_dword(root: isize, key: &str, value: &str) -> Option<u32> {
        let mut buf = [0u8; 4];
        reg_raw(root, key, value, RRF_RT_REG_DWORD, &mut buf).map(|_| u32::from_le_bytes(buf))
    }

    fn reg_string(root: isize, key: &str, value: &str) -> Option<String> {
        let mut buf = vec![0u8; 2048];
        let len = reg_raw(root, key, value, RRF_RT_REG_SZ, &mut buf)?;
        let units: Vec<u16> = buf[..len.min(buf.len())]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&u| u != 0)
            .collect();
        let s = String::from_utf16_lossy(&units);
        (!s.trim().is_empty()).then_some(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_turns_presence_off_only_for_off_values() {
        assert!(presence_enabled(None));
        assert!(presence_enabled(Some("1")));
        assert!(presence_enabled(Some("")));
        assert!(presence_enabled(Some("yes")));
        for off in ["0", "off", "OFF", " false ", "No"] {
            assert!(!presence_enabled(Some(off)), "{off}");
        }
    }

    #[test]
    fn an_existing_steam_app_id_is_left_alone() {
        assert!(!process_has_steam_app(None));
        assert!(!process_has_steam_app(Some("")));
        assert!(!process_has_steam_app(Some("0")));
        assert!(process_has_steam_app(Some("271590")));
        assert!(process_has_steam_app(Some(" 215 ")));
        // `SteamGameId` of a non-Steam shortcut started from Steam: a 64-bit game id.
        assert!(process_has_steam_app(Some("12763064412633104384")));
    }

    #[test]
    fn steam_counts_as_running_only_with_a_live_nonzero_pid() {
        assert!(!steam_running(None, |_| true));
        assert!(!steam_running(Some(0), |_| true));
        assert!(!steam_running(Some(4242), |_| false));
        assert!(steam_running(Some(4242), |p| p == 4242));
    }

    #[test]
    fn steamclient_path_prefers_the_running_clients_dll_then_the_steam_folders() {
        let c = steamclient_candidates(
            Some(r"C:\Program Files (x86)\Steam\steamclient64.dll"),
            Some("c:/program files (x86)/steam"),
            Some(r"D:\Steam\"),
        );
        assert_eq!(
            c,
            vec![
                PathBuf::from(r"C:\Program Files (x86)\Steam\steamclient64.dll"),
                PathBuf::from(r"D:\Steam\steamclient64.dll"),
            ]
        );
    }

    #[test]
    fn steamclient_path_from_steam_path_alone_uses_backslashes() {
        let c = steamclient_candidates(None, Some("e:/games/steam/"), None);
        assert_eq!(c, vec![PathBuf::from(r"e:\games\steam\steamclient64.dll")]);
    }

    #[test]
    fn app_env_is_pinned_to_the_app_and_restored_to_the_previous_values() {
        use std::cell::RefCell;
        use std::collections::HashMap;
        let env = RefCell::new(HashMap::from([("SteamGameId".to_owned(), "0".to_owned())]));
        let set = |k: &str, v: Option<&str>| {
            let mut e = env.borrow_mut();
            match v {
                Some(v) => e.insert(k.to_owned(), v.to_owned()),
                None => e.remove(k),
            };
        };
        let saved = pin_app_env(|k| env.borrow().get(k).cloned(), set);
        assert_eq!(saved, [None, Some("0".to_owned())]);
        assert_eq!(env.borrow().get("SteamAppId").map(String::as_str), Some("215"));
        assert_eq!(env.borrow().get("SteamGameId").map(String::as_str), Some("215"));
        restore_app_env(saved, set);
        assert_eq!(env.borrow().get("SteamAppId"), None);
        assert_eq!(env.borrow().get("SteamGameId").map(String::as_str), Some("0"));
    }

    #[test]
    fn no_registry_values_means_no_candidates() {
        assert!(steamclient_candidates(None, None, None).is_empty());
        assert!(steamclient_candidates(Some("  "), Some(""), Some("/")).is_empty());
    }
}
