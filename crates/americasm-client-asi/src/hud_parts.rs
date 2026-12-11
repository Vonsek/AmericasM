//! Keeps chosen native HUD parts hidden in multiplayer. Holding Tab (the weapon wheel) reveals
//! story HUD parts the MP mode has no use for, such as the $ wallet and the story stat bars.
//! Each HUD part has a default state (`+0x8`) and a count of reveal rules (u16 `+0x18`): a default
//! of 8 (hidden) with no rules keeps the part hidden. Both are re-applied every second, and the
//! original values come back when a part leaves the mask (the F8 `hudhide` command changes it).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::discovery::{ResolvedCombatVehicleSync, is_readable_range, is_writable_range};

/// How often the parts are checked again.
pub const REFRESH: Duration = Duration::from_secs(1);
/// What the weapon wheel reveals: parts 1, 2, 5, 7, 59, 60, 62 and 63.
pub const WHEEL_REVEAL_PARTS: u64 =
    (1 << 1) | (1 << 2) | (1 << 5) | (1 << 7) | (1 << 59) | (1 << 60) | (1 << 62) | (1 << 63);
/// The hidden HUD part state.
const STATE_HIDDEN: u32 = 8;
const PART_DEFAULT_OFF: usize = 0x8;
const PART_RULE_COUNT_OFF: usize = 0x18;
/// The manager's part pointer array starts at `+0x20`, one pointer per part id.
const PARTS_ARRAY_OFF: usize = 0x20;

static MASK: AtomicU64 = AtomicU64::new(WHEEL_REVEAL_PARTS);
/// The shown HUD part state.
const STATE_SHOWN: u32 = 4;
/// Highest part id the F8 `hudshow` test command accepts.
pub const MAX_FORCE_SHOW_ID: usize = 255;
/// Part id kept shown by the F8 `hudshow` test command, plus one (0 = none).
static FORCE_SHOW: AtomicU32 = AtomicU32::new(0);
/// That part's own (id, default, rule count) from before we changed it.
static FORCE_ORIGINAL: Mutex<Option<(usize, u32, u16)>> = Mutex::new(None);

/// Keeps one HUD part shown (`Some(id)`) or none; for checking what a part draws.
pub fn set_force_show(id: Option<usize>) {
    let v = id
        .filter(|&i| i <= MAX_FORCE_SHOW_ID)
        .map_or(0, |i| i as u32 + 1);
    FORCE_SHOW.store(v, Ordering::Relaxed);
}

/// The part kept shown, if any.
pub fn force_show() -> Option<usize> {
    match FORCE_SHOW.load(Ordering::Relaxed) {
        0 => None,
        v => Some(v as usize - 1),
    }
}

/// Parses the F8 `hudshow` argument: `off` or one part id up to [`MAX_FORCE_SHOW_ID`].
pub fn parse_force_show(arg: &str) -> Option<Option<usize>> {
    match arg.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "" => Some(None),
        id => id
            .parse::<usize>()
            .ok()
            .filter(|&i| i <= MAX_FORCE_SHOW_ID)
            .map(Some),
    }
}
/// Each part's own (default, rule count) from before we changed it.
static ORIGINAL: Mutex<[Option<(u32, u16)>; 64]> = Mutex::new([None; 64]);

/// The parts kept hidden.
pub fn mask() -> u64 {
    MASK.load(Ordering::Relaxed)
}

pub fn set_mask(mask: u64) {
    MASK.store(mask, Ordering::Relaxed);
}

/// Parses the F8 `hudhide` argument: `off`, `wheel` (the default) or part ids such as `1,2,59`.
pub fn parse_mask(arg: &str) -> Option<u64> {
    match arg.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "0" => Some(0),
        "" | "wheel" | "default" | "on" => Some(WHEEL_REVEAL_PARTS),
        list => list
            .split([',', ' '])
            .filter(|s| !s.is_empty())
            .try_fold(0u64, |m, s| {
                s.parse::<u8>()
                    .ok()
                    .filter(|&id| id < 64)
                    .map(|id| m | (1 << id))
            }),
    }
}

#[derive(Debug, Default)]
pub struct HudPartsHide {
    last: Option<Instant>,
}

impl HudPartsHide {
    /// Whether the parts are due for a check this tick.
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

/// Hides the masked parts and restores the others we changed. Returns how many parts it wrote.
///
/// # Safety
/// Main thread only, inside the script tick.
pub unsafe fn apply(base: usize, cv: &ResolvedCombatVehicleSync, mask: u64) -> u32 {
    let Some(mgr) = cv
        .hud_component_manager
        .and_then(|rva| read_ptr(base + rva))
    else {
        return 0;
    };
    let Ok(mut original) = ORIGINAL.lock() else {
        return 0;
    };
    let mut wrote = 0;
    for id in 0..64usize {
        let hide = mask & (1 << id) != 0;
        if !hide && original[id].is_none() {
            continue;
        }
        let Some(part) = read_ptr(mgr + PARTS_ARRAY_OFF + id * 8) else {
            continue;
        };
        let (def_at, rules_at) = (part + PART_DEFAULT_OFF, part + PART_RULE_COUNT_OFF);
        if !is_writable_range(def_at, 4) || !is_writable_range(rules_at, 2) {
            continue;
        }
        // SAFETY: two fields of the live HUD part, checked writable just above.
        let (def, rules) = unsafe {
            (
                (def_at as *const u32).read_volatile(),
                (rules_at as *const u16).read_volatile(),
            )
        };
        let want = if hide {
            original[id].get_or_insert((def, rules));
            (STATE_HIDDEN, 0)
        } else {
            original[id].take().unwrap_or((def, rules))
        };
        if (def, rules) != want {
            // SAFETY: same fields as the reads above.
            unsafe {
                (def_at as *mut u32).write_volatile(want.0);
                (rules_at as *mut u16).write_volatile(want.1);
            }
            wrote += 1;
        }
    }
    wrote
}

/// Writes a part's default state and rule count when they differ. Returns the old pair.
///
/// # Safety
/// Main thread only, inside the script tick.
unsafe fn write_part(mgr: usize, id: usize, want: Option<(u32, u16)>) -> Option<(u32, u16)> {
    let part = read_ptr(mgr + PARTS_ARRAY_OFF + id * 8)?;
    let (def_at, rules_at) = (part + PART_DEFAULT_OFF, part + PART_RULE_COUNT_OFF);
    if !is_writable_range(def_at, 4) || !is_writable_range(rules_at, 2) {
        return None;
    }
    // SAFETY: two fields of the live HUD part, checked writable just above.
    unsafe {
        let old = (
            (def_at as *const u32).read_volatile(),
            (rules_at as *const u16).read_volatile(),
        );
        if let Some(w) = want
            && w != old
        {
            (def_at as *mut u32).write_volatile(w.0);
            (rules_at as *mut u16).write_volatile(w.1);
        }
        Some(old)
    }
}

/// Keeps the F8 `hudshow` part shown and gives a part it no longer names its own values back.
/// Returns the part and its own (default, rule count) when it starts being forced.
///
/// # Safety
/// Main thread only, inside the script tick.
pub unsafe fn apply_force_show(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
) -> Option<(usize, u32, u16)> {
    let mgr = cv
        .hud_component_manager
        .and_then(|rva| read_ptr(base + rva))?;
    let mut original = FORCE_ORIGINAL.lock().ok()?;
    let want = force_show();
    if let Some((id, def, rules)) = *original
        && Some(id) != want
    {
        // SAFETY: forwarded from the caller.
        unsafe { write_part(mgr, id, Some((def, rules))) };
        *original = None;
    }
    let id = want?;
    let started = original.is_none();
    // SAFETY: forwarded from the caller.
    let old = unsafe { write_part(mgr, id, Some((STATE_SHOWN, 0))) }?;
    if started {
        *original = Some((id, old.0, old.1));
        return Some((id, old.0, old.1));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hudhide_arguments() {
        assert_eq!(parse_mask("off"), Some(0));
        assert_eq!(parse_mask(""), Some(WHEEL_REVEAL_PARTS));
        assert_eq!(parse_mask("1,2 59"), Some((1 << 1) | (1 << 2) | (1 << 59)));
        assert_eq!(parse_mask("64"), None);
        assert_eq!(parse_mask("x"), None);
        assert_eq!(WHEEL_REVEAL_PARTS.count_ones(), 8);
    }

    #[test]
    fn parses_hudshow_arguments() {
        assert_eq!(parse_force_show("off"), Some(None));
        assert_eq!(parse_force_show("103"), Some(Some(103)));
        assert_eq!(parse_force_show("256"), None);
        assert_eq!(parse_force_show("x"), None);
        set_force_show(Some(103));
        assert_eq!(force_show(), Some(103));
        set_force_show(None);
        assert_eq!(force_show(), None);
    }

    #[test]
    fn checks_once_a_second() {
        let mut h = HudPartsHide::default();
        let t = Instant::now();
        assert!(h.due(t));
        assert!(!h.due(t + Duration::from_millis(500)));
        assert!(h.due(t + REFRESH));
    }
}
