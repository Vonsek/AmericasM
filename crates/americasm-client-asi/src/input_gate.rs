//! Keeps keyboard input that belongs to our UI (chat, `F8` console, Character Creator, startup
//! browser, focused NUI) away from the game.
//!
//! The title does not read keys from window messages: its input layer in the host executable
//! polls `GetAsyncKeyState` for every key, every frame (live trace: tens of thousands of calls a
//! second, no Raw Input reads), so swallowing `WM_KEYDOWN` in the window procedure is not enough
//! and typed chat text walks the ped or opens the pause menu. This module points the host
//! executable's `GetAsyncKeyState` import at a filter that reports keyboard keys up while UI owns
//! the keyboard, and for a short grace after, so the Esc or Enter that closes chat does not also
//! reach the game. Mouse buttons always pass. Keys of controls client scripts disable with
//! `DisableControlAction` are reported up too, mouse buttons included ([`set_script_blocked`]).

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};

/// Set by the runtime tick: UI owns the keyboard (overlay capture or focused NUI).
static GATED: AtomicBool = AtomicBool::new(false);
/// When UI last gave the keyboard back (ms on [`now_ms`]'s clock), `0` before the first time.
static RELEASED_AT_MS: AtomicU64 = AtomicU64::new(0);
static ORIG_GET_ASYNC_KEY_STATE: AtomicUsize = AtomicUsize::new(0);
/// `GetAsyncKeyState` keyboard polls answered "up" since install (diagnostics).
pub static ASYNC_KEYS_GATED: AtomicU64 = AtomicU64::new(0);

/// Keys stay hidden this long after UI gives the keyboard back, covering the key that closed it.
pub const RELEASE_GRACE_MS: u64 = 400;

type GetAsyncKeyStateFn = unsafe extern "system" fn(i32) -> i16;

fn now_ms() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    // +1 so a release at the very first instant is still distinguishable from "never".
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

/// Runtime tick: whether UI currently owns the keyboard.
pub fn set_gated(gated: bool) {
    if gated {
        GATED.store(true, Ordering::Release);
    } else if GATED.swap(false, Ordering::AcqRel) {
        RELEASED_AT_MS.store(now_ms(), Ordering::Release);
    }
}

/// Set while the settings screen's Key Binds page waits for a key (and until the keys pressed
/// are let go): the key goes to the bind, not to the game.
static CAPTURE_GATED: AtomicBool = AtomicBool::new(false);

/// Settings Key Binds page: whether a key capture owns the keyboard.
pub fn set_capture_gated(gated: bool) {
    if gated {
        CAPTURE_GATED.store(true, Ordering::Release);
    } else if CAPTURE_GATED.swap(false, Ordering::AcqRel) {
        RELEASED_AT_MS.store(now_ms(), Ordering::Release);
    }
}

/// Whether our UI owns the keyboard now (or gave it back under [`RELEASE_GRACE_MS`] ago).
pub fn ui_owns_keyboard() -> bool {
    keys_hidden(
        GATED.load(Ordering::Acquire) || CAPTURE_GATED.load(Ordering::Acquire),
        RELEASED_AT_MS.load(Ordering::Acquire),
        now_ms(),
    )
}

/// Whether keyboard keys are hidden from the game: UI owns them, or gave them back under
/// [`RELEASE_GRACE_MS`] ago.
pub fn keys_hidden(gated: bool, released_at_ms: u64, now_ms: u64) -> bool {
    gated || (released_at_ms != 0 && now_ms.saturating_sub(released_at_ms) < RELEASE_GRACE_MS)
}

/// `true` for virtual keys that are mouse buttons (left, right, middle, X1, X2).
pub const fn is_mouse_vk(vk: i32) -> bool {
    matches!(vk, 0x01 | 0x02 | 0x04 | 0x05 | 0x06)
}

/// Keys (mouse buttons included) client scripts disable with `DisableControlAction`, bit `vk`,
/// hidden from the game until [`SCRIPT_BLOCK_UNTIL_MS`].
static SCRIPT_BLOCKED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static SCRIPT_BLOCK_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
/// `GetAsyncKeyState` polls answered "up" for a script-disabled control (diagnostics).
pub static ASYNC_KEYS_SCRIPT_BLOCKED: AtomicU64 = AtomicU64::new(0);
/// How long a published set holds without being published again.
const SCRIPT_BLOCK_HOLD_MS: u64 = 500;

/// Runtime tick: the keys client scripts disabled this script tick (bit `vk`). Our own polls go
/// through our own import, so scripts still read them (`IsDisabledControlPressed`).
pub fn set_script_blocked(vks: [u64; 4]) {
    for (slot, v) in SCRIPT_BLOCKED.iter().zip(vks) {
        slot.store(v, Ordering::Relaxed);
    }
    let until = if vks.iter().all(|v| *v == 0) {
        0
    } else {
        now_ms() + SCRIPT_BLOCK_HOLD_MS
    };
    SCRIPT_BLOCK_UNTIL_MS.store(until, Ordering::Release);
}

fn script_blocks(vk: i32) -> bool {
    let Ok(vk) = usize::try_from(vk) else {
        return false;
    };
    vk < 256
        && now_ms() < SCRIPT_BLOCK_UNTIL_MS.load(Ordering::Acquire)
        && SCRIPT_BLOCKED[vk / 64].load(Ordering::Relaxed) & (1 << (vk % 64)) != 0
}

/// Test only (`ability_probe` `key` steps): one key reported down to the host until a time on
/// [`now_ms`]'s clock, `0` for none.
static TEST_KEY_VK: AtomicI32 = AtomicI32::new(0);
static TEST_KEY_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
/// Longest a test key is held.
const TEST_KEY_MAX_MS: u64 = 10_000;

/// Test only: reports `vk` down to the host's key polls for `ms`, as if held on the keyboard.
pub fn hold_key_for_test(vk: i32, ms: u64) {
    TEST_KEY_VK.store(vk, Ordering::Relaxed);
    TEST_KEY_UNTIL_MS.store(now_ms() + ms.min(TEST_KEY_MAX_MS), Ordering::Release);
}

/// Whether a poll of `vk` at `now_ms` falls inside a test hold of `held_vk` ending at `until_ms`.
pub fn test_key_held(vk: i32, held_vk: i32, until_ms: u64, now_ms: u64) -> bool {
    until_ms != 0 && vk == held_vk && now_ms < until_ms
}

unsafe extern "system" fn get_async_key_state_hook(vk: i32) -> i16 {
    let orig = ORIG_GET_ASYNC_KEY_STATE.load(Ordering::Acquire);
    if orig == 0 {
        return 0;
    }
    // A panic must never unwind into the game's input polling: fall back to the real answer.
    americasm_hook::ffi_guard_else(
        "asi::get_async_key_state",
        // SAFETY: `orig` is the import-table target this hook replaced, same signature.
        || unsafe { std::mem::transmute::<usize, GetAsyncKeyStateFn>(orig)(vk) },
        || get_async_key_state_gated(orig, vk),
    )
}

fn get_async_key_state_gated(orig: usize, vk: i32) -> i16 {
    if !is_mouse_vk(vk)
        && keys_hidden(
            GATED.load(Ordering::Acquire) || CAPTURE_GATED.load(Ordering::Acquire),
            RELEASED_AT_MS.load(Ordering::Acquire),
            now_ms(),
        )
    {
        ASYNC_KEYS_GATED.fetch_add(1, Ordering::Relaxed);
        return 0;
    }
    if script_blocks(vk) {
        ASYNC_KEYS_SCRIPT_BLOCKED.fetch_add(1, Ordering::Relaxed);
        return 0;
    }
    // SAFETY: `orig` is the import-table target this hook replaced, same signature.
    let f: GetAsyncKeyStateFn = unsafe { std::mem::transmute::<usize, GetAsyncKeyStateFn>(orig) };
    // SAFETY: plain Win32 call.
    let mut state = unsafe { f(vk) };
    let test_until = TEST_KEY_UNTIL_MS.load(Ordering::Acquire);
    if test_until != 0
        && test_key_held(vk, TEST_KEY_VK.load(Ordering::Relaxed), test_until, now_ms())
    {
        // The high bit is "down now".
        state |= i16::MIN;
    }
    let alias = VIEW_ALIAS_VK.load(Ordering::Relaxed);
    if should_apply_view_alias(
        vk,
        alias,
        crate::overlay_d3d12::is_game_paused(),
        script_blocks(alias),
    ) {
        // SAFETY: as above.
        return state | unsafe { f(alias) };
    }
    state
}

/// Returns `true` when `GetAsyncKeyState(HOST_VIEW_TOGGLE_VK)` should OR in `alias` (e.g. `V` -> `F7`).
/// Suppressed while the Pause Menu / Map / frontend is open (`game_paused == true`, P2-6 / #82)
/// or when a script has blocked the alias key.
#[inline]
pub fn should_apply_view_alias(
    vk: i32,
    alias: i32,
    game_paused: bool,
    alias_blocked: bool,
) -> bool {
    vk == HOST_VIEW_TOGGLE_VK && alias != 0 && !game_paused && !alias_blocked
}

/// The key the larp host polls to switch its first-person view on and off.
pub const HOST_VIEW_TOGGLE_VK: i32 = 0x76; // F7
/// `V`: the view key players know from other games.
pub const DEFAULT_VIEW_VK: i32 = 0x56;
/// Picks the view key: `AMERICASM_VIEW_KEY` (a letter or digit, `F1`..`F24`, or `none`), else `V`.
pub const VIEW_KEY_ENV: &str = "AMERICASM_VIEW_KEY";

/// The key that also reports as the host's view toggle, `0` for none.
static VIEW_ALIAS_VK: AtomicI32 = AtomicI32::new(0);

/// Parses [`VIEW_KEY_ENV`]: `None` when unset or not a key, `Some(0)` for `none`, else the
/// virtual key.
pub fn parse_view_key(value: Option<&str>) -> Option<i32> {
    let v = value?.trim();
    if v.is_empty() {
        return None;
    }
    if v.eq_ignore_ascii_case("none") || v.eq_ignore_ascii_case("off") {
        return Some(0);
    }
    let upper = v.to_ascii_uppercase();
    let bytes = upper.as_bytes();
    if bytes.len() == 1 && (bytes[0].is_ascii_uppercase() || bytes[0].is_ascii_digit()) {
        return Some(i32::from(bytes[0]));
    }
    let n: i32 = upper.strip_prefix('F')?.parse().ok()?;
    // F7 is the host's own key and needs no alias.
    ((1..=24).contains(&n) && n != 7).then_some(0x70 + n - 1)
}

/// Whether the host executable (file stem) is larp, whose `F7` switches first person.
pub fn host_has_view_toggle(exe_stem: &str) -> bool {
    exe_stem.eq_ignore_ascii_case("larp")
}

/// Makes the view key (default `V`) also switch the host's first-person view: when the host
/// polls `F7`, the filter answers with `F7` or the view key. Only on larp; returns the key, `0`
/// for none.
pub fn enable_view_key(exe_stem: &str) -> i32 {
    let vk = if host_has_view_toggle(exe_stem) {
        parse_view_key(std::env::var(VIEW_KEY_ENV).ok().as_deref()).unwrap_or(DEFAULT_VIEW_VK)
    } else {
        0
    };
    VIEW_ALIAS_VK.store(vk, Ordering::Relaxed);
    vk
}

/// Points the host executable's `user32!GetAsyncKeyState` import at the filter. Idempotent;
/// returns whether the import is hooked.
#[cfg(windows)]
pub fn install() -> bool {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    // SAFETY: a null name returns the host executable's own module handle.
    let host = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
    if host == 0 {
        return false;
    }
    // SAFETY: `host` is the mapped host image; the walk reads its own PE headers.
    unsafe {
        patch_import(
            host,
            b"GetAsyncKeyState",
            get_async_key_state_hook as GetAsyncKeyStateFn as usize,
            &ORIG_GET_ASYNC_KEY_STATE,
        )
    }
}

#[cfg(not(windows))]
pub fn install() -> bool {
    false
}

/// Finds `name` in the `user32.dll` import descriptor of the image at `module` and points its
/// import-address slot at `hook`, saving the old target in `orig`.
///
/// # Safety
/// `module` must be the base of a mapped PE32+ image.
#[cfg(windows)]
pub(crate) unsafe fn patch_import(
    module: usize,
    name: &[u8],
    hook: usize,
    orig: &AtomicUsize,
) -> bool {
    use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};
    let rd32 = |addr: usize| unsafe { std::ptr::read_unaligned(addr as *const u32) };
    let rd64 = |addr: usize| unsafe { std::ptr::read_unaligned(addr as *const u64) };
    let c_str_eq = |addr: usize, want: &[u8]| -> bool {
        let got = unsafe { std::slice::from_raw_parts(addr as *const u8, want.len() + 1) };
        got[..want.len()].eq_ignore_ascii_case(want) && got[want.len()] == 0
    };
    if unsafe { std::ptr::read_unaligned(module as *const u16) } != 0x5A4D {
        return false;
    }
    let nt = module + rd32(module + 0x3C) as usize;
    if rd32(nt) != 0x0000_4550 {
        return false;
    }
    // Optional header (PE32+) starts at nt + 24; import directory is data directory 1 at +120.
    let opt = nt + 24;
    if unsafe { std::ptr::read_unaligned(opt as *const u16) } != 0x20B {
        return false;
    }
    let import_rva = rd32(opt + 120) as usize;
    if import_rva == 0 {
        return false;
    }
    let mut desc = module + import_rva;
    loop {
        let original_first_thunk = rd32(desc) as usize;
        let name_rva = rd32(desc + 12) as usize;
        let first_thunk = rd32(desc + 16) as usize;
        if name_rva == 0 && first_thunk == 0 {
            return false;
        }
        if name_rva != 0 && c_str_eq(module + name_rva, b"user32.dll") && original_first_thunk != 0
        {
            let mut i = 0usize;
            loop {
                let lookup = rd64(module + original_first_thunk + i * 8);
                if lookup == 0 {
                    break;
                }
                // High bit set: import by ordinal, no name to compare.
                if lookup & (1 << 63) == 0 && c_str_eq(module + lookup as usize + 2, name) {
                    let slot = module + first_thunk + i * 8;
                    // SAFETY: aligned 8-byte IAT slot inside the image.
                    let current =
                        unsafe { (*(slot as *const AtomicUsize)).load(Ordering::Acquire) };
                    if current == hook {
                        return true;
                    }
                    let mut old_protect = 0u32;
                    // SAFETY: `slot` is an 8-byte import-address entry inside the image.
                    if unsafe {
                        VirtualProtect(slot as *const c_void, 8, PAGE_READWRITE, &mut old_protect)
                    } == 0
                    {
                        return false;
                    }
                    let _ = orig.compare_exchange(0, current, Ordering::AcqRel, Ordering::Acquire);
                    // SAFETY: aligned 8-byte IAT slot; a single store is atomic on x64.
                    unsafe { (*(slot as *const AtomicUsize)).store(hook, Ordering::Release) };
                    let mut ignored = 0u32;
                    // SAFETY: restores the slot's original protection.
                    unsafe { VirtualProtect(slot as *const c_void, 8, old_protect, &mut ignored) };
                    return true;
                }
                i += 1;
            }
        }
        desc += 20;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_stay_hidden_briefly_after_ui_lets_go() {
        assert!(!keys_hidden(false, 0, 5));
        assert!(keys_hidden(true, 0, 5));
        assert!(keys_hidden(false, 1_000, 1_000));
        assert!(keys_hidden(false, 1_000, 1_000 + RELEASE_GRACE_MS - 1));
        assert!(!keys_hidden(false, 1_000, 1_000 + RELEASE_GRACE_MS));
    }

    #[test]
    fn script_blocked_keys_hold_until_published_empty() {
        set_script_blocked([0, 1 << (0x51 - 64), 0, 0]);
        assert!(script_blocks(0x51));
        assert!(!script_blocks(0x45) && !script_blocks(-1) && !script_blocks(300));
        set_script_blocked([0; 4]);
        assert!(!script_blocks(0x51));
    }

    #[test]
    fn a_test_key_is_down_only_for_its_key_and_its_time() {
        assert!(test_key_held(0x48, 0x48, 500, 499));
        assert!(!test_key_held(0x48, 0x48, 500, 500));
        assert!(!test_key_held(0x51, 0x48, 500, 100));
        assert!(!test_key_held(0x48, 0x48, 0, 0));
    }

    #[test]
    fn view_key_parses_letters_function_keys_and_none() {
        assert_eq!(parse_view_key(None), None);
        assert_eq!(parse_view_key(Some(" ")), None);
        assert_eq!(parse_view_key(Some("v")), Some(0x56));
        assert_eq!(parse_view_key(Some("B")), Some(0x42));
        assert_eq!(parse_view_key(Some("f6")), Some(0x75));
        assert_eq!(parse_view_key(Some("F7")), None);
        assert_eq!(parse_view_key(Some("F25")), None);
        assert_eq!(parse_view_key(Some("none")), Some(0));
        assert_eq!(parse_view_key(Some("Ctrl")), None);
    }

    #[test]
    fn view_key_is_only_for_larp() {
        assert!(host_has_view_toggle("larp") && host_has_view_toggle("LARP"));
        assert!(!host_has_view_toggle("vodka") && !host_has_view_toggle("OceanDrive"));
    }

    #[test]
    fn mouse_buttons_are_never_gated() {
        for vk in [0x01, 0x02, 0x04, 0x05, 0x06] {
            assert!(is_mouse_vk(vk));
        }
        for vk in [0x03, 0x1B, 0x20, 0x50, 0x57] {
            assert!(!is_mouse_vk(vk));
        }
    }

    #[test]
    fn p2_6_view_alias_suppressed_while_game_paused_or_blocked() {
        assert!(should_apply_view_alias(
            HOST_VIEW_TOGGLE_VK,
            DEFAULT_VIEW_VK,
            false,
            false
        ));
        assert!(
            !should_apply_view_alias(HOST_VIEW_TOGGLE_VK, DEFAULT_VIEW_VK, true, false),
            "V -> F7 alias must not fire while Pause Menu / Map is open"
        );
        assert!(!should_apply_view_alias(
            HOST_VIEW_TOGGLE_VK,
            DEFAULT_VIEW_VK,
            false,
            true
        ));
        assert!(!should_apply_view_alias(
            HOST_VIEW_TOGGLE_VK,
            0,
            false,
            false
        ));
        assert!(!should_apply_view_alias(
            DEFAULT_VIEW_VK,
            DEFAULT_VIEW_VK,
            false,
            false
        ));
    }
}
