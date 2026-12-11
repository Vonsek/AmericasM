//! Test probe: load and start one of the game's own scripts in multiplayer (2026-12-10).
//!
//! The weapon wheel and ammo counter belong to the game's free-roam HUD, and two resident
//! programs (`0xE435BF6C`, `0x48391B87`) carry `hud_quick_select` in their UI app lists. This
//! probe starts the one named in `AMERICASM_HUD_SCRIPT` (hex) once the player is in the world,
//! lets it past `JustNoScript`, and logs its thread state so a test can tell whether it runs or
//! dies at once. Off unless the variable is set.
//!
//! `AMERICASM_SCRIPT_LOAD` (hex hashes, comma separated) only loads programs, so their headers
//! can be read from outside. Every address comes from `americasm-signatures.toml`.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::discovery::{ResolvedCombatVehicleSync, is_readable_range};

/// Offsets from the program hash map global (`script_program_map`, the entries pointer).
const MAP_BUCKETS_OFF: usize = 0x10;
const MAP_BUCKET_COUNT_OFF: usize = 0x18;
/// The script module object sits this far before the map global.
const MAP_TO_MODULE: usize = 0x80;
const MODULE_STREAM_BASE_OFF: usize = 0x08;
const MODULE_ID_OFF: usize = 0x0C;
const MODULE_SLOTS_OFF: usize = 0x38;
const MODULE_SLOT_SIZE_OFF: usize = 0x40;
const THREAD_HASH_OFF: usize = 0x2B8;
const THREAD_STATE_OFF: usize = 0x344;
const THREAD_ID_OFF: usize = 0x348;
/// Flags the engine's own script request passes.
const STREAM_REQUEST_FLAGS: u32 = 0x28;

/// The resolved addresses this probe needs.
#[derive(Clone, Copy)]
struct ScriptAddrs {
    start: usize,
    stream_index: usize,
    stream_request: usize,
    map: usize,
    threads: usize,
}

impl ScriptAddrs {
    fn resolve(base: usize, cv: &ResolvedCombatVehicleSync) -> Option<Self> {
        Some(Self {
            start: base + cv.script_start_by_hash?,
            stream_index: base + cv.script_stream_index?,
            stream_request: base + cv.script_stream_request?,
            map: base + cv.script_program_map?,
            threads: base + cv.script_thread_array?,
        })
    }

    fn module(&self) -> usize {
        self.map - MAP_TO_MODULE
    }
}

/// Give up when the program has not loaded after this long.
const LOAD_TIMEOUT: Duration = Duration::from_secs(20);
/// Watch the started thread this long.
const WATCH_FOR: Duration = Duration::from_secs(120);
const WATCH_EVERY: Duration = Duration::from_millis(250);
/// Wait after the world is ready before starting.
const START_AFTER: Duration = Duration::from_secs(5);

type StartFn = unsafe extern "C" fn(u32, *mut u8) -> u32;
type StreamIndexFn = unsafe extern "C" fn(u32, *mut u32, u32);
type StreamRequestFn = unsafe extern "C" fn(u32, u32, u32) -> u64;

#[repr(C, align(16))]
struct StartInfo([u8; 0x20]);

#[derive(Debug)]
enum Phase {
    Wait(Option<Instant>),
    Loading(Instant),
    Watching {
        tid: u32,
        since: Instant,
        last: Instant,
        state: Option<u8>,
    },
    Done,
}

static PROBE: Mutex<Option<Phase>> = Mutex::new(None);

/// The script to start, from `AMERICASM_HUD_SCRIPT` (hex, with or without `0x`).
fn wanted_hash() -> Option<u32> {
    let raw = std::env::var("AMERICASM_HUD_SCRIPT").ok()?;
    parse_hash(&raw)
}

fn parse_hash(raw: &str) -> Option<u32> {
    let t = raw.trim();
    let t = t
        .strip_prefix("0x")
        .or_else(|| t.strip_prefix("0X"))
        .unwrap_or(t);
    u32::from_str_radix(t, 16).ok().filter(|h| *h != 0)
}

fn log(msg: &str) {
    crate::diag_log::log("hud_script_probe", msg);
}

fn read_u64(addr: usize) -> Option<u64> {
    if !is_readable_range(addr, 8) {
        return None;
    }
    // SAFETY: 8 readable bytes checked above.
    Some(unsafe { std::ptr::read_unaligned(addr as *const u64) })
}

fn read_u32(addr: usize) -> Option<u32> {
    if !is_readable_range(addr, 4) {
        return None;
    }
    // SAFETY: 4 readable bytes checked above.
    Some(unsafe { std::ptr::read_unaligned(addr as *const u32) })
}

fn read_u8(addr: usize) -> Option<u8> {
    if !is_readable_range(addr, 1) {
        return None;
    }
    // SAFETY: 1 readable byte checked above.
    Some(unsafe { std::ptr::read_unaligned(addr as *const u8) })
}

/// The program's index in the script module, from the engine's hash map.
fn program_index(a: &ScriptAddrs, hash: u32) -> Option<u32> {
    let entries = read_u64(a.map)? as usize;
    let buckets = read_u64(a.map + MAP_BUCKETS_OFF)? as usize;
    let count = read_u32(a.map + MAP_BUCKET_COUNT_OFF)?;
    if count == 0 {
        return None;
    }
    let mut e = read_u32(buckets + (hash % count) as usize * 4)?;
    for _ in 0..4096 {
        if e == u32::MAX {
            return None;
        }
        let p = entries + e as usize * 12;
        if read_u32(p)? == hash {
            let idx = read_u32(p + 4)? & 0x3F_FFFF;
            return (idx != 0x3F_FFFF).then_some(idx);
        }
        e = read_u32(p + 8)?;
    }
    None
}

/// The loaded program for `idx`, 0 when it is not loaded.
fn loaded_program(a: &ScriptAddrs, idx: u32) -> Option<u64> {
    let module = a.module();
    let slots = read_u64(module + MODULE_SLOTS_OFF)? as usize;
    let size = read_u32(module + MODULE_SLOT_SIZE_OFF)? as usize;
    if slots == 0 || size == 0 {
        return None;
    }
    read_u64(slots + idx as usize * size)
}

/// The thread with id `tid`: its program hash and state.
fn thread_state(a: &ScriptAddrs, tid: u32) -> Option<(u32, u8)> {
    let arr = read_u64(a.threads)? as usize;
    let n = read_u32(a.threads + 8)? & 0xFFFF;
    for k in 0..n as usize {
        let t = read_u64(arr + k * 8)? as usize;
        if t != 0 && read_u32(t + THREAD_ID_OFF) == Some(tid) {
            return Some((
                read_u32(t + THREAD_HASH_OFF)?,
                read_u8(t + THREAD_STATE_OFF)?,
            ));
        }
    }
    None
}

/// Asks the streaming system for the program, as the engine's own script start path does.
///
/// # Safety
/// Main thread only, inside the script tick.
unsafe fn request_program(a: &ScriptAddrs, idx: u32) -> bool {
    let module = a.module();
    let (Some(stream_base), Some(module_id)) = (
        read_u32(module + MODULE_STREAM_BASE_OFF),
        read_u32(module + MODULE_ID_OFF),
    ) else {
        return false;
    };
    let composite = ((module_id & 0x3F) << 22) | idx;
    // SAFETY: both resolved from unique signatures in the running image.
    let to_index: StreamIndexFn = unsafe { std::mem::transmute(a.stream_index) };
    let request: StreamRequestFn = unsafe { std::mem::transmute(a.stream_request) };
    let mut global = u32::MAX;
    unsafe { to_index(stream_base, &mut global, composite) };
    if global == u32::MAX {
        return false;
    }
    let rc = unsafe { request(global, STREAM_REQUEST_FLAGS, 1) };
    log(&format!(
        "request idx=0x{idx:x} composite=0x{composite:x} stream=0x{global:x} rc=0x{rc:x}"
    ));
    true
}

/// # Safety
/// Main thread only, inside the script tick.
unsafe fn start(a: &ScriptAddrs, hash: u32) -> u32 {
    crate::boot_spawn::allow_extra_script(hash);
    let mut info = StartInfo([0; 0x20]);
    // Zero start info, as the engine's own callers pass. The thread reset then needs a start
    // entry with no arguments in the program; 0xE435BF6C and 0x48391B87 list none, and forcing
    // past that check (first word not 0) crashed the game in the program registration (live
    // 2026-12-10), so they are not startable as threads.
    // SAFETY: resolved from a unique signature; StartInfo is the zeroed 0x20-byte block it expects.
    let start: StartFn = unsafe { std::mem::transmute(a.start) };
    unsafe { start(hash, info.0.as_mut_ptr()) }
}

/// Programs to load without starting, from `AMERICASM_SCRIPT_LOAD` (hex hashes, comma separated),
/// so their headers can be read from outside.
fn load_only_hashes() -> Vec<u32> {
    std::env::var("AMERICASM_SCRIPT_LOAD")
        .map(|v| v.split(',').filter_map(parse_hash).collect())
        .unwrap_or_default()
}

static LOAD_ONLY: Mutex<Option<(Instant, Vec<(u32, bool)>)>> = Mutex::new(None);

/// Requests each load-only program once, and logs each program's address once it is loaded.
///
/// # Safety
/// Main thread only, inside the script tick.
unsafe fn tick_load_only(a: &ScriptAddrs, now: Instant) {
    let Ok(mut slot) = LOAD_ONLY.try_lock() else {
        return;
    };
    let (since, list) = slot.get_or_insert_with(|| {
        (
            now,
            load_only_hashes().into_iter().map(|h| (h, false)).collect(),
        )
    });
    if list.iter().all(|(_, done)| *done) {
        return;
    }
    let age = now.saturating_duration_since(*since);
    if age < START_AFTER {
        return;
    }
    let first = age < START_AFTER + Duration::from_millis(100);
    for (hash, done) in list.iter_mut().filter(|(_, d)| !*d) {
        let Some(idx) = program_index(a, *hash) else {
            log(&format!("load_only hash=0x{hash:08x} not_registered"));
            *done = true;
            continue;
        };
        match loaded_program(a, idx) {
            Some(p) if p != 0 => {
                log(&format!(
                    "load_only hash=0x{hash:08x} idx=0x{idx:x} program=0x{p:x} loaded"
                ));
                *done = true;
            }
            Some(_) if first => {
                // SAFETY: main thread, script tick.
                if !unsafe { request_program(a, idx) } {
                    *done = true;
                }
            }
            Some(_) if age > START_AFTER + LOAD_TIMEOUT => {
                log(&format!("load_only hash=0x{hash:08x} load_timeout"));
                *done = true;
            }
            Some(_) => {}
            None => *done = true,
        }
    }
}

/// The weapon wheel UI app (`hud_quick_select`).
const WHEEL_APP: u32 = 0x2C79_0E9C;
/// Its screens: `idle` (hidden) and the shown wheel.
const WHEEL_IDLE: u32 = 0x71C2_1326;
const WHEEL_SHOWN: u32 = 0x4265_787F;
const VK_TAB: i32 = 0x09;

fn wheel_launch_wanted() -> bool {
    std::env::var("AMERICASM_WHEEL_LAUNCH").is_ok_and(|v| v.trim() == "1")
}

/// (first tick, launched, Tab was down)
static WHEEL_LAUNCH: Mutex<Option<(Instant, bool, bool)>> = Mutex::new(None);

#[cfg(windows)]
fn tab_down() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    // SAFETY: Win32 `GetAsyncKeyState` is safe to poll; our own import, never gated.
    unsafe { (GetAsyncKeyState(VK_TAB) as u16 & 0x8000) != 0 }
}

#[cfg(not(windows))]
fn tab_down() -> bool {
    false
}

/// What the wheel step does with Tab: `Some(true)` show, `Some(false)` hide, `None` nothing.
pub fn wheel_key_step(was_down: bool, down: bool, ui_owns_keys: bool) -> Option<bool> {
    match (was_down, down && !ui_owns_keys) {
        (false, true) => Some(true),
        (true, false) => Some(false),
        _ => None,
    }
}

/// With `AMERICASM_WHEEL_LAUNCH=1`: launches the weapon wheel app on its `idle` screen 5 s into
/// play (and sends the `idle` transition if it still has no screen), then shows it while Tab is
/// held, the way the engine moves the app between `idle` and the shown screen.
///
/// # Safety
/// Main thread only, inside the script tick.
unsafe fn tick_wheel_launch(base: usize, cv: &ResolvedCombatVehicleSync, now: Instant) {
    let Ok(mut slot) = WHEEL_LAUNCH.try_lock() else {
        return;
    };
    if !wheel_launch_wanted() {
        return;
    }
    let (since, launched, was_down) = slot.get_or_insert_with(|| (now, false, false));
    if now.saturating_duration_since(*since) < START_AFTER {
        return;
    }
    let (Some(launch_rva), Some(send_rva)) = (cv.ui_app_launch, cv.ui_app_send_transition) else {
        if !*launched {
            *launched = true;
            log("wheel_launch no_signature");
        }
        return;
    };
    type LaunchFn = unsafe extern "C" fn(u32, u32) -> u32;
    type SendFn = unsafe extern "C" fn(u32, u32) -> u8;
    // SAFETY: resolved from unique signatures; (app hash, screen hash) as the engine calls them.
    let launch: LaunchFn = unsafe { std::mem::transmute(base + launch_rva) };
    let send: SendFn = unsafe { std::mem::transmute(base + send_rva) };
    let screen = || crate::pause_ui::ui_app_screen_hash(base, WHEEL_APP);
    if !*launched {
        *launched = true;
        crate::pause_ui::log_app_requests(WHEEL_APP);
        // SAFETY: main thread, script tick.
        let rc = unsafe { launch(WHEEL_APP, WHEEL_IDLE) };
        let first = screen();
        let mut fallback = None;
        if first.is_none_or(|h| h == 0) {
            // SAFETY: as above.
            let rc0 = unsafe { launch(WHEEL_APP, 0) };
            // SAFETY: as above.
            let sent = unsafe { send(WHEEL_APP, WHEEL_IDLE) };
            fallback = Some((rc0, sent, screen()));
        }
        log(&format!(
            "wheel_launch app=0x{WHEEL_APP:08x} rc={rc} screen={first:x?} fallback={fallback:x?}"
        ));
        return;
    }
    let down = tab_down();
    if let Some(show) = wheel_key_step(*was_down, down, crate::input_gate::ui_owns_keyboard()) {
        let target = if show { WHEEL_SHOWN } else { WHEEL_IDLE };
        // SAFETY: main thread, script tick.
        let ok = unsafe { send(WHEEL_APP, target) };
        log(&format!(
            "wheel_transition show={show} ok={ok} screen={:x?}",
            screen()
        ));
    }
    *was_down = down && !crate::input_gate::ui_owns_keyboard();
}

/// Runs once per script tick while the player is in the world.
///
/// # Safety
/// Main thread only, inside the script tick.
pub unsafe fn tick(base: usize, cv: &ResolvedCombatVehicleSync, now: Instant) {
    // SAFETY: same contract as this function.
    unsafe { tick_wheel_launch(base, cv, now) };
    let Some(a) = ScriptAddrs::resolve(base, cv) else {
        return;
    };
    let a = &a;
    // SAFETY: same contract as this function.
    unsafe { tick_load_only(a, now) };
    let Ok(mut slot) = PROBE.try_lock() else {
        return;
    };
    let phase = slot.get_or_insert_with(|| {
        if wanted_hash().is_some() {
            Phase::Wait(None)
        } else {
            Phase::Done
        }
    });
    let Some(hash) = wanted_hash() else {
        *phase = Phase::Done;
        return;
    };
    match phase {
        Phase::Done => {}
        Phase::Wait(since) => {
            let since = *since.get_or_insert(now);
            if now.saturating_duration_since(since) < START_AFTER {
                return;
            }
            let Some(idx) = program_index(a, hash) else {
                log(&format!("hash=0x{hash:08x} not_registered"));
                *phase = Phase::Done;
                return;
            };
            match loaded_program(a, idx) {
                Some(p) if p != 0 => {
                    log(&format!("hash=0x{hash:08x} idx=0x{idx:x} already_loaded"));
                    *phase = begin_watch(a, hash, now);
                }
                Some(_) => {
                    // SAFETY: main thread, script tick.
                    if unsafe { request_program(a, idx) } {
                        *phase = Phase::Loading(now);
                    } else {
                        log("request_failed");
                        *phase = Phase::Done;
                    }
                }
                None => {
                    log("module_unreadable");
                    *phase = Phase::Done;
                }
            }
        }
        Phase::Loading(since) => {
            let idx = program_index(a, hash).unwrap_or(0);
            if loaded_program(a, idx).is_some_and(|p| p != 0) {
                log(&format!(
                    "loaded after {} ms",
                    now.saturating_duration_since(*since).as_millis()
                ));
                *phase = begin_watch(a, hash, now);
            } else if now.saturating_duration_since(*since) >= LOAD_TIMEOUT {
                log("load_timeout");
                *phase = Phase::Done;
            }
        }
        Phase::Watching {
            tid,
            since,
            last,
            state,
        } => {
            if now.saturating_duration_since(*last) < WATCH_EVERY {
                return;
            }
            *last = now;
            let age = now.saturating_duration_since(*since);
            let read = thread_state(a, *tid);
            let st = read.map(|(_, s)| s);
            if st != *state {
                log(&format!(
                    "tid={tid} t={}ms state={}",
                    age.as_millis(),
                    st.map_or_else(|| "gone".to_string(), |s| s.to_string())
                ));
                *state = st;
            }
            if age >= WATCH_FOR || st.is_none() {
                log("watch_end");
                *phase = Phase::Done;
            }
        }
    }
}

/// Every used thread slot: id, program hash, state.
fn log_threads(a: &ScriptAddrs) {
    let Some(arr) = read_u64(a.threads) else {
        return;
    };
    let n = read_u32(a.threads + 8).unwrap_or(0) & 0xFFFF;
    let mut out = String::new();
    for k in 0..n as usize {
        let Some(t) = read_u64(arr as usize + k * 8).map(|t| t as usize) else {
            break;
        };
        let (Some(id), Some(h), Some(s)) = (
            read_u32(t + THREAD_ID_OFF),
            read_u32(t + THREAD_HASH_OFF),
            read_u8(t + THREAD_STATE_OFF),
        ) else {
            continue;
        };
        if id != 0 || h != 0 {
            out.push_str(&format!(" [{k}: id={id} hash=0x{h:08x} state={s}]"));
        }
    }
    log(&format!("threads{out}"));
}

fn begin_watch(a: &ScriptAddrs, hash: u32, now: Instant) -> Phase {
    // SAFETY: called from `tick` on the main thread.
    let tid = unsafe { start(a, hash) };
    log(&format!("start hash=0x{hash:08x} tid={tid}"));
    log_threads(a);
    if tid == 0 {
        return Phase::Done;
    }
    Phase::Watching {
        tid,
        since: now,
        last: now.checked_sub(WATCH_EVERY).unwrap_or(now),
        state: None,
    }
}

#[cfg(test)]
mod tests {
    use super::parse_hash;

    #[test]
    fn script_hashes_parse_with_or_without_prefix() {
        assert_eq!(parse_hash("0xE435BF6C"), Some(0xE435_BF6C));
        assert_eq!(parse_hash(" 48391b87 "), Some(0x4839_1B87));
        assert_eq!(parse_hash("0"), None);
        assert_eq!(parse_hash("wheel"), None);
    }
}

#[cfg(test)]
mod wheel_tests {
    use super::wheel_key_step;

    #[test]
    fn tab_shows_on_press_and_hides_on_release_unless_ui_has_the_keys() {
        assert_eq!(wheel_key_step(false, true, false), Some(true));
        assert_eq!(wheel_key_step(true, true, false), None);
        assert_eq!(wheel_key_step(true, false, false), Some(false));
        assert_eq!(wheel_key_step(false, true, true), None, "chat open");
        assert_eq!(
            wheel_key_step(true, true, true),
            Some(false),
            "chat opened while held"
        );
    }
}
