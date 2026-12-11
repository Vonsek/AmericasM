//! Hold-to-run on keyboard.
//!
//! The title only keeps a ped running while the sprint key (Space in the host's controls) is
//! tapped; holding it runs for under a second and then drops back to a walk. Live reads on both
//! the MP bases and the protagonist give a 1.6 to 1.9 m/s walk and a 3.0 to 3.4 m/s run that
//! stays on only with roughly 6 Hz taps. While the player physically holds Space together with a
//! move key, on foot and with gameplay input focused, a background thread turns that hold into a
//! tap train (100 ms up, 60 ms down). Short taps, jumps, climbs and every other key are untouched.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// `dwExtraInfo` tag on the events this module injects, so they are never read as real presses.
pub const INJECTED_TAG: usize = 0x414D_5350;

/// How long Space must be held before the tap train starts, so a single tap behaves as before.
pub const HOLD_DELAY_MS: u64 = 300;
/// Key-up phase of one tap. Live reads: 100 ms up / 60 ms down keeps the run flag on; 190 ms up
/// drops it about half the time.
pub const TAP_UP_MS: u64 = 100;
/// Key-down phase of one tap.
pub const TAP_DOWN_MS: u64 = 60;

const VK_SPACE: u16 = 0x20;
const SCAN_SPACE: u16 = 0x39;
/// W, A, S, D.
const MOVE_KEYS: [i32; 4] = [0x57, 0x41, 0x53, 0x44];

/// Set by the runtime tick: on foot, alive, in the world, gameplay input not taken by UI.
static ALLOWED: AtomicBool = AtomicBool::new(false);
/// Space as the player holds it (real events only), and since when (ms on [`now_ms`]'s clock).
static SPACE_HELD: AtomicBool = AtomicBool::new(false);
static SPACE_HELD_SINCE_MS: AtomicU64 = AtomicU64::new(0);
static THREAD_STARTED: AtomicBool = AtomicBool::new(false);
/// When [`tap_forward_once`] last pressed W (ms on [`now_ms`]'s clock, 0 = never).
static FORWARD_TAP_MS: AtomicU64 = AtomicU64::new(0);
/// Our own forward tap reads as a held W for this long.
const FORWARD_TAP_ECHO_MS: u64 = 450;
/// The forward tap is held this long: the title reads keys once a frame, so at 10 fps a 60 ms
/// press falls between two frames and the stale forward stays.
const FORWARD_TAP_DOWN_MS: u64 = 250;

fn now_ms() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Runtime tick: whether the tap train may run at all. Starts the worker on first use.
pub fn set_allowed(allowed: bool) {
    ALLOWED.store(allowed, Ordering::Release);
    if allowed && !THREAD_STARTED.swap(true, Ordering::AcqRel) {
        let spawned = std::thread::Builder::new()
            .name("americasm-sprint-assist".to_owned())
            .spawn(worker);
        if spawned.is_err() {
            THREAD_STARTED.store(false, Ordering::Release);
        }
    }
}

/// True when the message being dispatched was injected by this module.
pub fn is_injected(extra_info: usize) -> bool {
    extra_info == INJECTED_TAG
}

/// Window procedure: tracks the real state of Space. Call only for events not injected here.
pub fn on_real_key_message(key_down: bool, vk: usize) {
    if vk != usize::from(VK_SPACE) {
        return;
    }
    if key_down {
        // Auto-repeat keeps sending key-downs; only the first one starts the hold.
        if !SPACE_HELD.swap(true, Ordering::AcqRel) {
            SPACE_HELD_SINCE_MS.store(now_ms(), Ordering::Release);
        }
    } else {
        SPACE_HELD.store(false, Ordering::Release);
    }
}

/// Window lost focus: the key-up may never arrive.
pub fn on_focus_lost() {
    SPACE_HELD.store(false, Ordering::Release);
}

/// Pure decision for one step of the worker.
pub fn should_tap(allowed: bool, space_held: bool, held_for_ms: u64, moving: bool) -> bool {
    allowed && space_held && moving && held_for_ms >= HOLD_DELAY_MS
}

fn active() -> bool {
    let held_for = now_ms().saturating_sub(SPACE_HELD_SINCE_MS.load(Ordering::Acquire));
    should_tap(
        ALLOWED.load(Ordering::Acquire),
        SPACE_HELD.load(Ordering::Acquire),
        held_for,
        move_key_down(),
    ) && game_foreground()
}

#[cfg(windows)]
fn game_foreground() -> bool {
    crate::runtime::game_window_is_foreground()
}

#[cfg(not(windows))]
fn game_foreground() -> bool {
    false
}

#[cfg(windows)]
fn move_key_down() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    // SAFETY: plain Win32 key-state query.
    MOVE_KEYS
        .iter()
        .any(|&vk| (unsafe { GetAsyncKeyState(vk) } as u16 & 0x8000) != 0)
}

#[cfg(not(windows))]
fn move_key_down() -> bool {
    false
}

#[cfg(windows)]
fn inject_key(vk: u16, scan: u16, down: bool) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, SendInput,
    };
    let flags = KEYEVENTF_SCANCODE | if down { 0 } else { KEYEVENTF_KEYUP };
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INJECTED_TAG,
            },
        },
    };
    // SAFETY: one well-formed keyboard INPUT.
    unsafe { SendInput(1, &input, std::mem::size_of::<INPUT>() as i32) };
}

#[cfg(not(windows))]
fn inject_key(_vk: u16, _scan: u16, _down: bool) {}

fn inject_space(down: bool) {
    inject_key(VK_SPACE, SCAN_SPACE, down);
}

/// One tagged tap (down now, up 60 ms later on a short-lived thread).
fn tap_key_once(vk: u16, scan: u16) {
    tap_key_for(vk, scan, TAP_DOWN_MS);
}

fn tap_key_for(vk: u16, scan: u16, down_ms: u64) {
    inject_key(vk, scan, true);
    let up = std::thread::Builder::new()
        .name("americasm-engage-tap".to_owned())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(down_ms));
            inject_key(vk, scan, false);
        });
    if up.is_err() {
        inject_key(vk, scan, false);
    }
}

/// One tagged Space tap. Used by `boot_engage` when the title still waits for its "press A"
/// engage.
pub fn tap_space_once() {
    tap_key_once(VK_SPACE, SCAN_SPACE);
}

/// One tagged W tap. The keyboard pad handed over by `boot_engage` keeps a stale "forward" until
/// it sees a move key held for a frame; tapping forward clears it without a visible step.
pub fn tap_forward_once() {
    FORWARD_TAP_MS.store(now_ms(), Ordering::Release);
    tap_key_for(0x57, 0x11, FORWARD_TAP_DOWN_MS);
}

/// A move key the player holds, not our own forward tap.
pub fn player_real_move_key_down() -> bool {
    let tap = FORWARD_TAP_MS.load(Ordering::Acquire);
    let echo = tap != 0 && now_ms().saturating_sub(tap) < FORWARD_TAP_ECHO_MS;
    !echo && move_key_down()
}

/// Whether the player holds a move key right now.
pub fn player_move_key_down() -> bool {
    move_key_down()
}

fn worker() {
    loop {
        if !active() {
            std::thread::sleep(Duration::from_millis(15));
            continue;
        }
        inject_space(false);
        std::thread::sleep(Duration::from_millis(TAP_UP_MS));
        // Press again only while the hold is still on. When the train stops, Space is left up,
        // which is what the title sees from a long hold anyway.
        if !active() {
            continue;
        }
        inject_space(true);
        if !SPACE_HELD.load(Ordering::Acquire) {
            // Released between the check and the press: never leave the key down.
            inject_space(false);
            continue;
        }
        std::thread::sleep(Duration::from_millis(TAP_DOWN_MS));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taps_only_for_a_held_move_on_foot() {
        assert!(should_tap(true, true, HOLD_DELAY_MS, true));
        // Short tap: unchanged behaviour.
        assert!(!should_tap(true, true, HOLD_DELAY_MS - 1, true));
        // Standing still, released, or in a vehicle / chat / downed.
        assert!(!should_tap(true, true, 5_000, false));
        assert!(!should_tap(true, false, 5_000, true));
        assert!(!should_tap(false, true, 5_000, true));
    }

    #[test]
    fn real_space_hold_is_tracked_and_auto_repeat_keeps_its_start() {
        on_real_key_message(true, usize::from(VK_SPACE));
        let since = SPACE_HELD_SINCE_MS.load(Ordering::Acquire);
        std::thread::sleep(Duration::from_millis(5));
        on_real_key_message(true, usize::from(VK_SPACE));
        assert_eq!(SPACE_HELD_SINCE_MS.load(Ordering::Acquire), since);
        assert!(SPACE_HELD.load(Ordering::Acquire));
        on_real_key_message(false, 0x41);
        assert!(
            SPACE_HELD.load(Ordering::Acquire),
            "other keys do not end the hold"
        );
        on_real_key_message(false, usize::from(VK_SPACE));
        assert!(!SPACE_HELD.load(Ordering::Acquire));
        assert!(is_injected(INJECTED_TAG) && !is_injected(0));
    }
}
