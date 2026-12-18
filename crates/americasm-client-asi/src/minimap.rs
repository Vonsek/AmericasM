//! Keeps the minimap on in multiplayer. The game hides it (HUD part 34) while its minimap setting
//! is 1 ("dynamic") and nothing reveals it, so the setting is written to 0 (always on) once the
//! world is ready and checked again every second, in case the settings menu or a profile load
//! puts it back. A server owner keeps the game's own choice with the `minimap_dynamic` convar.

use std::time::{Duration, Instant};

use crate::discovery::{ResolvedCombatVehicleSync, is_readable_range, is_writable_range};

/// How often the setting is checked again.
pub const REFRESH: Duration = Duration::from_secs(1);
/// The minimap setting in the settings block (1 dynamic, 2 off, 0 always on).
const MINIMAP_SETTING_OFF: usize = 0x330;
/// The settings object sits at `+8` of the global; its vtable slot 9 returns the settings block.
const SETTINGS_OBJ_OFF: usize = 8;
const SETTINGS_BLOCK_VFUNC_OFF: usize = 0x48;
/// The value that keeps the minimap shown.
pub const MINIMAP_ALWAYS_ON: u32 = 0;
/// The value that keeps the minimap hidden.
pub const MINIMAP_OFF: u32 = 2;

static SCRIPT_RADAR_OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `DisplayRadar(show)` from a client script: hides the minimap (the game's "off" setting) until
/// a script shows it again or the session ends.
pub fn set_script_radar(show: bool) {
    SCRIPT_RADAR_OFF.store(!show, std::sync::atomic::Ordering::Relaxed);
}

/// Whether a script hid the minimap.
pub fn script_radar_off() -> bool {
    SCRIPT_RADAR_OFF.load(std::sync::atomic::Ordering::Relaxed)
}

/// The setting the minimap had before a script hid it (`u32::MAX` while none is kept).
static SAVED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);

/// Whether a setting saved by a script hide still has to be written back.
pub fn restore_pending() -> bool {
    SAVED.load(std::sync::atomic::Ordering::Relaxed) != u32::MAX
}

/// What to write over the setting `old`: `(value to write, setting to keep saved)`. A script hide
/// writes off and keeps the old setting; showing again writes the kept one back once. Without
/// either, the minimap is kept always on unless the server keeps the game's choice (`dynamic`).
pub fn decide(
    old: u32,
    script_off: bool,
    saved: Option<u32>,
    dynamic: bool,
) -> (Option<u32>, Option<u32>) {
    if script_off {
        let keep = saved.or((old != MINIMAP_OFF).then_some(old));
        return ((old != MINIMAP_OFF).then_some(MINIMAP_OFF), keep);
    }
    let want = match saved {
        Some(v) if dynamic => v,
        _ if dynamic => return (None, None),
        _ => MINIMAP_ALWAYS_ON,
    };
    ((old != want).then_some(want), None)
}

#[derive(Debug, Default)]
pub struct MinimapForce {
    last: Option<Instant>,
}

impl MinimapForce {
    /// Whether the setting is due for a check this tick.
    pub fn due(&mut self, now: Instant) -> bool {
        if self
            .last
            .is_some_and(|t| now.saturating_duration_since(t) < REFRESH)
        {
            return false;
        }
        self.last = Some(now);
        true
    }
}

fn read_ptr(addr: usize) -> Option<usize> {
    if !is_readable_range(addr, 8) {
        return None;
    }
    // SAFETY: the 8 bytes were checked readable just above.
    let v = unsafe { (addr as *const usize).read_unaligned() };
    (v >= 0x10000).then_some(v)
}

/// Writes the minimap setting as [`decide`] says. Returns the old value when it changed it.
///
/// # Safety
/// Main thread only, inside the script tick.
pub unsafe fn force_on(base: usize, cv: &ResolvedCombatVehicleSync, dynamic: bool) -> Option<u32> {
    let global = read_ptr(base + cv.game_settings_global?)?;
    let obj = read_ptr(global + SETTINGS_OBJ_OFF)?;
    let get = read_ptr(read_ptr(obj)? + SETTINGS_BLOCK_VFUNC_OFF)?;
    if get < base {
        return None;
    }
    type GetBlockFn = unsafe extern "C" fn(usize) -> usize;
    // SAFETY: the settings object's own getter, called the way the game calls it.
    let get_block: GetBlockFn = unsafe { std::mem::transmute(get) };
    // SAFETY: main thread; `obj` is the live settings object read just above.
    let block = unsafe { get_block(obj) };
    let at = block.checked_add(MINIMAP_SETTING_OFF)?;
    if block < 0x10000 || !is_writable_range(at, 4) {
        return None;
    }
    // SAFETY: a u32 field of the live settings block, checked writable just above.
    let old = unsafe { (at as *const u32).read_volatile() };
    let saved = SAVED.load(std::sync::atomic::Ordering::Relaxed);
    let (write, keep) = decide(
        old,
        script_radar_off(),
        (saved != u32::MAX).then_some(saved),
        dynamic,
    );
    SAVED.store(
        keep.unwrap_or(u32::MAX),
        std::sync::atomic::Ordering::Relaxed,
    );
    let want = write?;
    // SAFETY: same field as the read above.
    unsafe { (at as *mut u32).write_volatile(want) };
    Some(old)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_once_a_second() {
        let t0 = Instant::now();
        let mut m = MinimapForce::default();
        assert!(m.due(t0));
        assert!(!m.due(t0 + Duration::from_millis(500)));
        assert!(m.due(t0 + REFRESH));
        assert_eq!(MINIMAP_SETTING_OFF, 0x330);
    }

    #[test]
    fn a_script_hides_the_minimap_with_the_off_setting() {
        // Always-on server: hide writes off and keeps 0; showing writes 0 back.
        assert_eq!(decide(0, true, None, false), (Some(MINIMAP_OFF), Some(0)));
        assert_eq!(decide(MINIMAP_OFF, true, Some(0), false), (None, Some(0)));
        assert_eq!(decide(MINIMAP_OFF, false, Some(0), false), (Some(0), None));
        // Dynamic server: the game's own 1 comes back once, then is left alone.
        assert_eq!(decide(1, true, None, true), (Some(MINIMAP_OFF), Some(1)));
        assert_eq!(decide(MINIMAP_OFF, false, Some(1), true), (Some(1), None));
        assert_eq!(decide(1, false, None, true), (None, None));
        assert_eq!(decide(2, false, None, true), (None, None));
        // Always-on server with no script: a menu change is put back.
        assert_eq!(decide(1, false, None, false), (Some(0), None));
    }
}
