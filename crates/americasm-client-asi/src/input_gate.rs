//! Keeps keyboard input that belongs to our UI (chat, `F8` console, Character Creator, startup
//! browser, focused NUI) away from the game.
//!
//! The title does not read keys from window messages: its input layer in the host executable
//! polls `GetAsyncKeyState` for every key, every frame (live trace: tens of thousands of calls a
//! second, no Raw Input reads), so swallowing `WM_KEYDOWN` in the window procedure is not enough
//! and typed chat text walks the ped or opens the pause menu. This module points the host
//! executable's `GetAsyncKeyState` import at a filter that reports keyboard keys up while UI owns
//! the keyboard, and for a short grace after, so the Esc or Enter that closes chat does not also
//! reach the game. Mouse buttons always pass.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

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

/// Whether our UI owns the keyboard now (or gave it back under [`RELEASE_GRACE_MS`] ago).
pub fn ui_owns_keyboard() -> bool {
    keys_hidden(
        GATED.load(Ordering::Acquire),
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

unsafe extern "system" fn get_async_key_state_hook(vk: i32) -> i16 {
    let orig = ORIG_GET_ASYNC_KEY_STATE.load(Ordering::Acquire);
    if orig == 0 {
        return 0;
    }
    if !is_mouse_vk(vk)
        && keys_hidden(
            GATED.load(Ordering::Acquire),
            RELEASED_AT_MS.load(Ordering::Acquire),
            now_ms(),
        )
    {
        ASYNC_KEYS_GATED.fetch_add(1, Ordering::Relaxed);
        return 0;
    }
    // SAFETY: `orig` is the import-table target this hook replaced, same signature.
    let f: GetAsyncKeyStateFn = unsafe { std::mem::transmute::<usize, GetAsyncKeyStateFn>(orig) };
    // SAFETY: plain Win32 call.
    unsafe { f(vk) }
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
    fn mouse_buttons_are_never_gated() {
        for vk in [0x01, 0x02, 0x04, 0x05, 0x06] {
            assert!(is_mouse_vk(vk));
        }
        for vk in [0x03, 0x1B, 0x20, 0x50, 0x57] {
            assert!(!is_mouse_vk(vk));
        }
    }
}
