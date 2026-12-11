//! Engages the title's input device for user 0 after a save-free boot.
//!
//! The title keeps larp's keyboard/mouse pad on an "unassigned" list until a gamepad button is
//! tapped and released ("press A"); only then does it move the device to user 0. Until that
//! happens the player gets no stick input at all, so W/A/S/D do nothing. The save-free boot
//! skips the screen where that tap normally happens.
//!
//! [`tick`] moves the first unassigned device to user 0 with the title's own two calls, under
//! the manager's lock, exactly as the title does after the tap. If those calls are not resolved,
//! or user 0 still has no device a few seconds after an attach, it falls back to one tagged Space
//! tap per second (at most ten) while the game window is in front. Both stop as soon as user 0
//! has a device, so a real key press by the player ends them too.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use crate::discovery::{ResolvedSaveFreeBoot, is_readable_range};

/// User slot 0 object inside the manager (vtable at +0).
const MGR_USER0_SLOT_OFF: usize = 0x28;
/// Device count of user slot 0.
const MGR_USER0_DEVICE_COUNT_OFF: usize = 0x4c;
const MGR_UNASSIGNED_COUNT_OFF: usize = 0x564;
const MGR_UNASSIGNED_PTR_OFF: usize = 0x568;
const MGR_LOCK_OFF: usize = 0x5d0;
const ENTRY_SIZE: usize = 0x48;
const ENTRY_DEVICE_OFF: usize = 0x20;

const MIN_USER_ADDR: usize = 0x10000;
const MAX_USER_ADDR: usize = 0x7FFF_FFFF_FFFF;

/// After an attach (or the first deaf frame, when the attach never applies), how long to wait for user 0's device count before falling back to taps.
const ATTACH_SETTLE: Duration = Duration::from_secs(3);
const MAX_TAPS: u32 = 10;
const TAP_INTERVAL: Duration = Duration::from_secs(1);

/// Absolute addresses of everything the engage needs, in the running title.
#[derive(Debug, Clone, Copy)]
pub struct EngageFns {
    pub mgr: usize,
    pub entry_copy: usize,
    pub detach: usize,
    pub attach: usize,
    pub lock: usize,
    pub unlock: usize,
}

impl EngageFns {
    /// All six resolved, or `None`.
    pub fn from_resolved(base: usize, sfb: &ResolvedSaveFreeBoot) -> Option<Self> {
        Some(Self {
            mgr: base + sfb.g_input_device_mgr?,
            entry_copy: base + sfb.fn_input_device_entry_copy?,
            detach: base + sfb.fn_input_mgr_detach_device?,
            attach: base + sfb.fn_input_user_attach_device?,
            lock: base + sfb.fn_input_mgr_lock?,
            unlock: base + sfb.fn_input_mgr_unlock?,
        })
    }
}

/// Per-session state of the engage.
#[derive(Debug, Default)]
pub struct BootEngage {
    first_deaf_at: Option<Instant>,
    attached_at: Option<Instant>,
    last_tap: Option<Instant>,
    taps: u32,
    logged_engaged: bool,
    just_engaged: bool,
}

/// How long the character must walk with no move key held before a forward tap.
const PHANTOM_WALK_MIN: Duration = Duration::from_millis(600);
const PHANTOM_TAP_INTERVAL: Duration = Duration::from_millis(1500);
/// Taps per walk: a walk that taps do not stop is not ours to fix.
const PHANTOM_TAPS_PER_WALK: u32 = 3;
/// Our own 60 ms tap reads as a held move key for this long.
const OWN_TAP_ECHO: Duration = Duration::from_millis(450);

/// The keyboard pad that [`BootEngage`] hands over can feed a stale "forward": right after
/// joining, and again after some teleports and respawns, the character walks on its own until a
/// move key is held for a frame. This watches for such a walk (no move key held) and sends a
/// forward tap, at most [`PHANTOM_TAPS_PER_WALK`] per walk.
#[derive(Debug, Default)]
pub struct PadWatch {
    active: bool,
    walking_since: Option<Instant>,
    last_tap: Option<Instant>,
    walk_taps: u32,
    taps: u32,
}

/// What [`PadWatch::step`] asks the caller to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PadWatchAction {
    None,
    Tap,
    /// A walk the watch tapped has stopped.
    Stopped,
}

impl PadWatch {
    pub fn start(&mut self) {
        *self = Self {
            active: true,
            ..Self::default()
        };
    }

    pub fn taps(&self) -> u32 {
        self.taps
    }

    /// `walking`: on foot, on the ground, moving faster than a slow shuffle. `can_tap`: the
    /// game window is in front, gameplay has the keys and only the keyboard pad drives user 0.
    pub fn step(
        &mut self,
        move_key_down: bool,
        walking: bool,
        can_tap: bool,
        now: Instant,
    ) -> PadWatchAction {
        if !self.active {
            return PadWatchAction::None;
        }
        // Our own tap shows as a held W for its first frames.
        let own_tap = self
            .last_tap
            .is_some_and(|t| now.saturating_duration_since(t) < OWN_TAP_ECHO);
        if !walking || (move_key_down && !own_tap) {
            self.walking_since = None;
            let tapped = std::mem::take(&mut self.walk_taps) > 0;
            return if tapped && !walking {
                PadWatchAction::Stopped
            } else {
                PadWatchAction::None
            };
        }
        let since = *self.walking_since.get_or_insert(now);
        if can_tap
            && self.walk_taps < PHANTOM_TAPS_PER_WALK
            && now.saturating_duration_since(since) >= PHANTOM_WALK_MIN
            && self
                .last_tap
                .is_none_or(|t| now.saturating_duration_since(t) >= PHANTOM_TAP_INTERVAL)
        {
            self.last_tap = Some(now);
            self.walk_taps += 1;
            self.taps += 1;
            return PadWatchAction::Tap;
        }
        PadWatchAction::None
    }
}
static FALLBACK_LOGGED: AtomicBool = AtomicBool::new(false);
static TAPS_SENT: AtomicU32 = AtomicU32::new(0);

fn is_plausible_user_ptr(addr: usize) -> bool {
    (MIN_USER_ADDR..=MAX_USER_ADDR).contains(&addr)
}

fn read_u32(addr: usize) -> Option<u32> {
    // SAFETY: range checked as committed and readable.
    is_readable_range(addr, 4).then(|| unsafe { std::ptr::read_unaligned(addr as *const u32) })
}

fn read_u64(addr: usize) -> Option<u64> {
    // SAFETY: range checked as committed and readable.
    is_readable_range(addr, 8).then(|| unsafe { std::ptr::read_unaligned(addr as *const u64) })
}

/// User 0's device count, when readable and sane.
pub fn user0_device_count(mgr: usize) -> Option<u32> {
    read_u32(mgr + MGR_USER0_DEVICE_COUNT_OFF).filter(|&n| n < 16)
}

/// Pure decision: whether a fallback Space tap is due.
pub fn tap_due(
    user0_devices: Option<u32>,
    clean_available: bool,
    attached_at: Option<Instant>,
    last_tap: Option<Instant>,
    taps: u32,
    foreground: bool,
    now: Instant,
) -> bool {
    if user0_devices != Some(0) || taps >= MAX_TAPS || !foreground {
        return false;
    }
    if clean_available
        && attached_at.is_none_or(|t| now.saturating_duration_since(t) < ATTACH_SETTLE)
    {
        return false;
    }
    last_tap.is_none_or(|t| now.saturating_duration_since(t) >= TAP_INTERVAL)
}

impl BootEngage {
    /// True once, on the frame user 0 first has a device after this module engaged it.
    pub fn take_just_engaged(&mut self) -> bool {
        std::mem::take(&mut self.just_engaged)
    }

    /// Call once per frame from the script tick, after the local player exists. Never call it
    /// from a hook inside the title's own update: the title holds the manager lock there.
    ///
    /// # Safety
    /// `base` must be the title's image base and `sfb` resolved against that image.
    pub unsafe fn tick(
        &mut self,
        base: usize,
        sfb: &ResolvedSaveFreeBoot,
        foreground: bool,
        now: Instant,
    ) {
        let Some(mgr_rva) = sfb.g_input_device_mgr else {
            return;
        };
        let mgr = base + mgr_rva;
        let count = user0_device_count(mgr);
        if count.is_some_and(|n| n > 0) {
            if !self.logged_engaged && (self.attached_at.is_some() || self.taps > 0) {
                self.logged_engaged = true;
                self.just_engaged = true;
                crate::diag_log::log(
                    "boot_engage",
                    &format!(
                        "user 0 engaged devices={} via={} taps={}",
                        count.unwrap_or(0),
                        if self.taps > 0 { "space_tap" } else { "attach" },
                        self.taps
                    ),
                );
            }
            return;
        }
        let first_deaf_at = *self.first_deaf_at.get_or_insert(now);
        let fns = EngageFns::from_resolved(base, sfb);
        if self.attached_at.is_none()
            && let Some(f) = fns
        {
            // SAFETY: AOB-resolved addresses in the running title, called on the script tick.
            let attached = unsafe { engage_user0(&f) };
            if attached {
                self.attached_at = Some(now);
                crate::diag_log::log(
                    "boot_engage",
                    &format!(
                        "attached unassigned device to user 0 (count now {:?})",
                        user0_device_count(mgr)
                    ),
                );
            }
        }
        if tap_due(
            count,
            fns.is_some(),
            Some(self.attached_at.unwrap_or(first_deaf_at)),
            self.last_tap,
            self.taps,
            foreground,
            now,
        ) {
            if !FALLBACK_LOGGED.swap(true, Ordering::Relaxed) {
                crate::diag_log::log(
                    "boot_engage",
                    &format!("fallback to Space taps (clean_fns={})", fns.is_some()),
                );
            }
            self.last_tap = Some(now);
            self.taps += 1;
            TAPS_SENT.fetch_add(1, Ordering::Relaxed);
            crate::sprint_assist::tap_space_once();
        }
    }
}

/// Moves the first unassigned input device to user 0, as the title does after an "A" tap.
/// Returns true when it attached one. Does nothing once user 0 has a device.
///
/// # Safety
/// All addresses must be AOB-resolved in the running title. Call on the script tick thread,
/// outside the title's own input update (it takes the same lock).
pub unsafe fn engage_user0(f: &EngageFns) -> bool {
    type LockFn = unsafe extern "C" fn(*mut u8);
    type CopyFn = unsafe extern "C" fn(*mut u8, *const u8) -> *mut u8;
    type DetachFn = unsafe extern "C" fn(*mut u8, *const u8);
    type AttachFn = unsafe extern "C" fn(*mut u8, *const u8);
    type ReleaseFn = unsafe extern "C" fn(*mut u8) -> u32;

    // Cheap unlocked pre-check, so the common case costs two reads.
    if read_u32(f.mgr + MGR_USER0_DEVICE_COUNT_OFF) != Some(0)
        || !matches!(read_u32(f.mgr + MGR_UNASSIGNED_COUNT_OFF), Some(1..=8))
    {
        return false;
    }
    // SAFETY: resolved function addresses with the documented signatures.
    let (lock, unlock, copy, detach, attach) = unsafe {
        (
            std::mem::transmute::<usize, LockFn>(f.lock),
            std::mem::transmute::<usize, LockFn>(f.unlock),
            std::mem::transmute::<usize, CopyFn>(f.entry_copy),
            std::mem::transmute::<usize, DetachFn>(f.detach),
            std::mem::transmute::<usize, AttachFn>(f.attach),
        )
    };
    let lock_obj = (f.mgr + MGR_LOCK_OFF) as *mut u8;

    #[repr(C, align(16))]
    struct Entry([u8; ENTRY_SIZE]);

    let mut attached = false;
    // SAFETY: the manager's own lock object.
    unsafe { lock(lock_obj) };
    // Re-check under the lock.
    let user_count = read_u32(f.mgr + MGR_USER0_DEVICE_COUNT_OFF);
    let free_count = read_u32(f.mgr + MGR_UNASSIGNED_COUNT_OFF);
    let src = read_u64(f.mgr + MGR_UNASSIGNED_PTR_OFF).unwrap_or(0) as usize;
    if user_count == Some(0)
        && matches!(free_count, Some(1..=8))
        && is_plausible_user_ptr(src)
        && read_u64(src + ENTRY_DEVICE_OFF).is_some_and(|d| is_plausible_user_ptr(d as usize))
    {
        let mut e = Entry([0; ENTRY_SIZE]);
        // SAFETY: the title's own entry copy (AddRef), detach and attach, in its order.
        unsafe {
            copy(e.0.as_mut_ptr(), src as *const u8);
            detach(f.mgr as *mut u8, e.0.as_ptr());
            attach((f.mgr + MGR_USER0_SLOT_OFF) as *mut u8, e.0.as_ptr());
        }
        // Drop our own reference (device vtable slot 2, Release), as the title does.
        let mut dev_bytes = [0u8; 8];
        dev_bytes.copy_from_slice(&e.0[ENTRY_DEVICE_OFF..ENTRY_DEVICE_OFF + 8]);
        let dev = u64::from_le_bytes(dev_bytes) as usize;
        if is_plausible_user_ptr(dev)
            && let Some(vt) = read_u64(dev)
            && let Some(release) = read_u64(vt as usize + 0x10)
            && is_plausible_user_ptr(release as usize)
        {
            // SAFETY: COM-style Release on the device we AddRef'd through `copy`.
            let release: ReleaseFn = unsafe { std::mem::transmute(release as usize) };
            unsafe { release(dev as *mut u8) };
        }
        attached = true;
    }
    // SAFETY: matches the lock above.
    unsafe { unlock(lock_obj) };
    attached
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pad_watch_taps_a_phantom_walk() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut w = PadWatch::default();
        // Not started: nothing.
        assert_eq!(w.step(false, true, true, t0), PadWatchAction::None);
        w.start();
        // Walking, but not long enough yet.
        assert_eq!(w.step(false, true, true, t0), PadWatchAction::None);
        assert_eq!(w.step(false, true, true, ms(300)), PadWatchAction::None);
        // Window in the back: wait.
        assert_eq!(w.step(false, true, false, ms(700)), PadWatchAction::None);
        assert_eq!(w.step(false, true, true, ms(700)), PadWatchAction::Tap);
        // Our own tap reads as a held W at first: not the player's key.
        assert_eq!(w.step(true, true, true, ms(750)), PadWatchAction::None);
        // Still walking right after: no second tap inside the interval.
        assert_eq!(w.step(false, true, true, ms(1000)), PadWatchAction::None);
        // The walk stops.
        assert_eq!(
            w.step(false, false, true, ms(1200)),
            PadWatchAction::Stopped
        );
        // A later phantom walk (after a teleport) is tapped again.
        assert_eq!(w.step(false, true, true, ms(5000)), PadWatchAction::None);
        assert_eq!(w.step(false, true, true, ms(5700)), PadWatchAction::Tap);
        assert_eq!(w.taps(), 2);
    }

    #[test]
    fn pad_watch_leaves_real_walks_and_stubborn_ones_alone() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut w = PadWatch::default();
        w.start();
        // The player holds W: never a tap.
        for n in (0..5000).step_by(100) {
            assert_eq!(w.step(true, true, true, ms(n)), PadWatchAction::None);
        }
        // Moving with no key (pushed, on a platform) and taps do not help: three taps, then quiet.
        let mut taps = 0;
        for n in (5000..20_000).step_by(100) {
            if w.step(false, true, true, ms(n)) == PadWatchAction::Tap {
                taps += 1;
            }
        }
        assert_eq!(taps, PHANTOM_TAPS_PER_WALK);
    }
    #[test]
    fn fallback_taps_only_when_needed() {
        let t0 = Instant::now();
        let later = t0 + Duration::from_secs(5);
        // Engaged or unreadable: never.
        assert!(!tap_due(Some(1), false, None, None, 0, true, t0));
        assert!(!tap_due(None, false, None, None, 0, true, t0));
        // No clean path: tap at once, in front only, capped.
        assert!(tap_due(Some(0), false, None, None, 0, true, t0));
        assert!(!tap_due(Some(0), false, None, None, 0, false, t0));
        assert!(!tap_due(Some(0), false, None, None, MAX_TAPS, true, t0));
        // One per second.
        assert!(!tap_due(
            Some(0),
            false,
            None,
            Some(t0),
            1,
            true,
            t0 + Duration::from_millis(500)
        ));
        assert!(tap_due(
            Some(0),
            false,
            None,
            Some(t0),
            1,
            true,
            t0 + TAP_INTERVAL
        ));
        // Clean path: wait for the attach to settle before any tap.
        assert!(!tap_due(Some(0), true, None, None, 0, true, later));
        assert!(!tap_due(
            Some(0),
            true,
            Some(t0),
            None,
            0,
            true,
            t0 + Duration::from_secs(1)
        ));
        assert!(tap_due(
            Some(0),
            true,
            Some(t0),
            None,
            0,
            true,
            t0 + ATTACH_SETTLE
        ));
    }
}
