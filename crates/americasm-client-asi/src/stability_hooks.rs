//! AOB-resolved V2 playtest stability hooks for standalone `americasm.asi`:
//!
//! 1. **`PED_POOL` & `ENT2_POOL` stale-slot compaction (`prune_ped_slots_site` &
//!    `prune_ent2_slots_site`):** compacts dead/freed `u16` slot indices out of RAGE9's
//!    `atArray<u16>` (`data @ +0x00`, `count @ +0x08`) right before the engine's prune loop
//!    dereferences them, eliminating entity-despawn / teleport / death null-slot crashes.
//! 2. **`fwTimer` 1.0 timescale lock (`fwtimer_update_lock_site`):** locks all 7
//!    `fwTimer::sm_fTimeScale[0..7]` slots (`g_fwtimer_scales`) and `g_effective_timescale`
//!    to `1.0f` in MP mode so weapon wheel, death, and abilities never trigger slow-motion.
//!
//! Strictly MP-only (100% SP dormant), panic/VEH safe via `americasm_hook::ffi_guard`,
//! zero hardcoded RVAs (every site & global is AOB-resolved or dynamically decoded from the
//! callee's RIP-relative load), and graceful fallback if any AOB is absent.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use americasm_hook::{CallSiteHook, HookRegs, ffi_guard};

use crate::discovery::{
    ResolvedHostCore, ResolvedStabilityHooks, is_readable_range, is_writable_range,
};

const MIN_USER_ADDR: usize = 0x1_0000;
const MAX_USER_ADDR: usize = 0x0000_7fff_ffff_ffff;

/// Offset from `prune_*_slots_site` (`E8 0B 00 00 00`) to the `mov rbx, [rip + disp32]`
/// (`48 8B 1D ?? ?? ?? ??`) instruction inside the callee (`site + 0x10`) that loads the
/// target `fwPool*` global (`PED_POOL` or `ENT2_POOL`).
pub const PRUNE_CALLEE_POOL_LOAD_OFF: usize = 0x24;

/// Number of `f32` timescale slots in `fwTimer::sm_fTimeScale[0..7]`.
pub const FWTIMER_SCALE_SLOT_COUNT: usize = 7;

static STABILITY_MP_ACTIVE: AtomicBool = AtomicBool::new(false);
static PED_POOL_GLOBAL_ADDR: AtomicUsize = AtomicUsize::new(0);
static ENT2_POOL_GLOBAL_ADDR: AtomicUsize = AtomicUsize::new(0);
static FWTIMER_SCALES_ADDR: AtomicUsize = AtomicUsize::new(0);
static EFFECTIVE_TIMESCALE_ADDR: AtomicUsize = AtomicUsize::new(0);
static STALE_SLOTS_COMPACTED: AtomicU64 = AtomicU64::new(0);

#[inline]
fn is_plausible_user_ptr(addr: usize) -> bool {
    (MIN_USER_ADDR..=MAX_USER_ADDR).contains(&addr)
}

/// Cumulative stale pool slot indices compacted across `PED_POOL` & `ENT2_POOL`.
pub fn compacted_stale_slots_count() -> u64 {
    STALE_SLOTS_COMPACTED.load(Ordering::Relaxed)
}

/// Dynamically decodes the `mov rbx, [rip + disp32]` (`48 8B 1D disp32`) pool global address
/// inside the `prune_*_slots` callee at `site_addr + PRUNE_CALLEE_POOL_LOAD_OFF` (zero hardcoded RVAs!).
pub fn extract_callee_pool_global(site_addr: usize) -> Option<usize> {
    let instr_addr = site_addr.checked_add(PRUNE_CALLEE_POOL_LOAD_OFF)?;
    if !is_plausible_user_ptr(instr_addr) || !is_readable_range(instr_addr, 7) {
        return None;
    }
    // SAFETY: verified `[instr_addr, instr_addr + 7)` is committed & readable.
    let bytes = unsafe { std::slice::from_raw_parts(instr_addr as *const u8, 7) };
    if bytes[0] != 0x48 || bytes[1] != 0x8B || bytes[2] != 0x1D {
        return None;
    }
    let disp = i32::from_le_bytes([bytes[3], bytes[4], bytes[5], bytes[6]]) as isize;
    let target = instr_addr.checked_add(7)?.checked_add_signed(disp)?;
    is_plausible_user_ptr(target).then_some(target)
}

/// Compacts freed/stale `u16` pool slot indices out of RAGE9's `atArray<u16>`
/// (`data @ +0x00`, `count @ +0x08`) against the `fwPool` global at `pool_global_addr`.
///
/// Mirrors RAGE9's liveness predicate `((!flags[slot]) & alloc_mask) == 0`. Uses the 512-entry
/// `PageCache`-backed `is_readable_range` / `is_writable_range` guards for memory safety.
/// Returns the number of stale dead slots removed.
pub fn compact_entity_slot_list(list_ptr: usize, pool_global_addr: usize) -> usize {
    if !is_plausible_user_ptr(list_ptr)
        || !is_plausible_user_ptr(pool_global_addr)
        || !is_readable_range(list_ptr, 0x0c)
        || !is_readable_range(pool_global_addr, 8)
    {
        return 0;
    }
    // SAFETY: verified readable `atArray<u16>` header at `list_ptr` and `fwPool**` at `pool_global_addr`.
    unsafe {
        let count = ((list_ptr + 0x08) as *const u16).read_unaligned();
        if count == 0 {
            return 0;
        }
        let data = (list_ptr as *const usize).read_unaligned();
        if !is_plausible_user_ptr(data) {
            if is_writable_range(list_ptr + 0x08, 2) {
                ((list_ptr + 0x08) as *mut u16).write_unaligned(0);
            }
            return usize::from(count);
        }
        let pool = (pool_global_addr as *const usize).read_unaligned();
        if !is_plausible_user_ptr(pool) {
            if is_writable_range(list_ptr + 0x08, 2) {
                ((list_ptr + 0x08) as *mut u16).write_unaligned(0);
            }
            return usize::from(count);
        }
        if !is_readable_range(pool, 0x34) {
            return 0;
        }
        let storage = (pool as *const usize).read_unaligned();
        if !is_plausible_user_ptr(storage) {
            return 0;
        }
        let capacity = ((pool + 0x0c) as *const u32).read_unaligned();
        let flags_ptr = ((pool + 0x28) as *const usize).read_unaligned();
        if capacity == 0 || !is_plausible_user_ptr(flags_ptr) {
            return 0;
        }
        let alloc_mask = ((pool + 0x30) as *const u32).read_unaligned();
        let array_bytes = usize::from(count).saturating_mul(2);
        let flags_bytes = (capacity as usize).saturating_mul(4);
        if !is_readable_range(data, array_bytes)
            || !is_writable_range(data, array_bytes)
            || !is_readable_range(flags_ptr, flags_bytes)
        {
            return 0;
        }

        let mut write_idx = 0usize;
        for read_idx in 0..usize::from(count) {
            let slot = ((data + read_idx * 2) as *const u16).read_unaligned();
            if u32::from(slot) >= capacity {
                continue;
            }
            let flags = ((flags_ptr + usize::from(slot) * 4) as *const u32).read_unaligned();
            // Slot is ALIVE iff `(!flags) & alloc_mask == 0`.
            if ((!flags) & alloc_mask) == 0 {
                if write_idx != read_idx {
                    ((data + write_idx * 2) as *mut u16).write_unaligned(slot);
                }
                write_idx += 1;
            }
        }
        let removed = usize::from(count).saturating_sub(write_idx);
        if removed > 0 && is_writable_range(list_ptr + 0x08, 2) {
            ((list_ptr + 0x08) as *mut u16).write_unaligned(write_idx as u16);
        }
        removed
    }
}

/// Locks all 7 `fwTimer::sm_fTimeScale[0..7]` slots and `g_effective_timescale` to `1.0f` when
/// `active == true` (100% no-op when inactive / Singleplayer). Returns `true` when written.
#[inline]
pub fn enforce_mp_timescale_one(scales_addr: usize, eff_addr: usize, active: bool) -> bool {
    if !active
        || !is_plausible_user_ptr(scales_addr)
        || !is_plausible_user_ptr(eff_addr)
        || !is_writable_range(scales_addr, FWTIMER_SCALE_SLOT_COUNT * 4)
        || !is_writable_range(eff_addr, 4)
    {
        return false;
    }
    // SAFETY: verified writable `7 * f32` timescale array and `f32` effective timescale global.
    unsafe {
        for i in 0..FWTIMER_SCALE_SLOT_COUNT {
            std::ptr::write_volatile((scales_addr + i * 4) as *mut f32, 1.0f32);
        }
        std::ptr::write_volatile(eff_addr as *mut f32, 1.0f32);
    }
    true
}

/// Active AOB-resolved V2 stability hooks (MP-only; automatically unhooked & deactivated on `Drop`).
pub struct StabilityHooks {
    _prune_ped_hook: Option<CallSiteHook>,
    _prune_ent2_hook: Option<CallSiteHook>,
    _fwtimer_lock_hook: Option<CallSiteHook>,
    _pause_menu_live_hook: Option<CallSiteHook>,
    _sys_pause_bit1_hook: Option<CallSiteHook>,
    _focus_loss_pause_hook: Option<CallSiteHook>,
    _script_user_pause_hook: Option<CallSiteHook>,
    _controller_disconnected_hook: Option<CallSiteHook>,
    installed_count: usize,
}

impl StabilityHooks {
    /// Installs `PED_POOL` & `ENT2_POOL` stale-slot compaction hooks, `fwTimer` 1.0 timescale
    /// lock hook, and FiveM/GTA-Online non-freezing Pause Menu / Alt-Tab hooks when `mp_enabled`
    /// is true (100% SP dormant; graceful fallback when AOBs absent).
    ///
    /// # Safety
    /// `title_base`, `core`, and `stab` must come from a verified mapped title module.
    pub unsafe fn install(
        title_base: usize,
        core: &ResolvedHostCore,
        stab: &ResolvedStabilityHooks,
        mp_enabled: bool,
    ) -> Self {
        if !mp_enabled {
            deactivate();
            return Self {
                _prune_ped_hook: None,
                _prune_ent2_hook: None,
                _fwtimer_lock_hook: None,
                _pause_menu_live_hook: None,
                _sys_pause_bit1_hook: None,
                _focus_loss_pause_hook: None,
                _script_user_pause_hook: None,
                _controller_disconnected_hook: None,
                installed_count: 0,
            };
        }

        let ped_pool_addr = title_base.wrapping_add(core.ped_pool);
        PED_POOL_GLOBAL_ADDR.store(ped_pool_addr, Ordering::Release);

        let scales_addr = stab
            .g_fwtimer_scales
            .map_or(0, |rva| title_base.wrapping_add(rva));
        let eff_addr = stab
            .g_effective_timescale
            .map_or(0, |rva| title_base.wrapping_add(rva));
        FWTIMER_SCALES_ADDR.store(scales_addr, Ordering::Release);
        EFFECTIVE_TIMESCALE_ADDR.store(eff_addr, Ordering::Release);

        let mut installed = 0usize;

        let prune_ped_hook = stab.prune_ped_slots_site.and_then(|rva| {
            let site = title_base.wrapping_add(rva);
            match unsafe { CallSiteHook::install_before(site, on_before_prune_ped_slots, 0) } {
                Ok(h) => {
                    installed += 1;
                    Some(h)
                }
                Err(err) => {
                    crate::diag_log::log(
                        "stability_hooks",
                        &format!("prune_ped_slots_site hook skipped: {err}"),
                    );
                    None
                }
            }
        });

        let prune_ent2_hook = stab.prune_ent2_slots_site.and_then(|rva| {
            let site = title_base.wrapping_add(rva);
            let ent2_pool_addr = extract_callee_pool_global(site)?;
            ENT2_POOL_GLOBAL_ADDR.store(ent2_pool_addr, Ordering::Release);
            match unsafe { CallSiteHook::install_before(site, on_before_prune_ent2_slots, 0) } {
                Ok(h) => {
                    installed += 1;
                    Some(h)
                }
                Err(err) => {
                    crate::diag_log::log(
                        "stability_hooks",
                        &format!("prune_ent2_slots_site hook skipped: {err}"),
                    );
                    None
                }
            }
        });

        let fwtimer_lock_hook = if scales_addr != 0 && eff_addr != 0 {
            stab.fwtimer_update_lock_site.and_then(|rva| {
                let site = title_base.wrapping_add(rva);
                match unsafe {
                    CallSiteHook::install_before(site, on_before_fwtimer_update_lock, 0)
                } {
                    Ok(h) => {
                        installed += 1;
                        Some(h)
                    }
                    Err(err) => {
                        crate::diag_log::log(
                            "stability_hooks",
                            &format!("fwtimer_update_lock_site hook skipped: {err}"),
                        );
                        None
                    }
                }
            })
        } else {
            None
        };

        let pause_menu_live_hook = stab.pause_menu_freeze_check_site.and_then(|rva| {
            let site = title_base.wrapping_add(rva);
            unsafe {
                CallSiteHook::install_before_skippable(site, on_before_pause_menu_freeze_check, 0)
            }
            .ok()
            .inspect(|_| installed += 1)
        });

        let sys_pause_bit1_hook = stab.fwtimer_sys_pause_bit1_site.and_then(|rva| {
            let site = title_base.wrapping_add(rva);
            unsafe { CallSiteHook::install_before_skippable(site, on_before_skip_mp_pause, 0) }
                .ok()
                .inspect(|_| installed += 1)
        });

        let focus_loss_pause_hook = stab.focus_loss_pause_call_site.and_then(|rva| {
            let site = title_base.wrapping_add(rva);
            unsafe { CallSiteHook::install_before_skippable(site, on_before_skip_mp_pause, 0) }
                .ok()
                .inspect(|_| installed += 1)
        });

        let script_user_pause_hook = stab.script_user_pause_start_site.and_then(|rva| {
            let site = title_base.wrapping_add(rva);
            unsafe { CallSiteHook::install_before_skippable(site, on_before_skip_mp_pause, 0) }
                .ok()
                .inspect(|_| installed += 1)
        });

        let controller_disconnected_hook =
            stab.controller_disconnected_check_site.and_then(|rva| {
                let site = title_base.wrapping_add(rva);
                unsafe {
                    CallSiteHook::install_before_skippable(
                        site,
                        on_before_controller_disconnected_check,
                        0,
                    )
                }
                .ok()
                .inspect(|_| installed += 1)
            });

        // Clear any latched menu/user pause requests on MP attach so `fwTimer` runs live immediately.
        if let Some(rva) = stab.fn_fwtimer_end_menu_pause {
            type EndPauseFn = unsafe extern "C" fn();
            let f: EndPauseFn = unsafe { std::mem::transmute(title_base.wrapping_add(rva)) };
            unsafe { f() };
        }
        if let Some(rva) = stab.fn_fwtimer_end_user_pause {
            type EndPauseFn = unsafe extern "C" fn();
            let f: EndPauseFn = unsafe { std::mem::transmute(title_base.wrapping_add(rva)) };
            unsafe { f() };
        }

        STABILITY_MP_ACTIVE.store(true, Ordering::Release);
        crate::diag_log::log(
            "stability_hooks",
            &format!(
                "installed={installed} ped_prune={} ent2_prune={} fwtimer_lock={} pause_live={} sys_pause_live={} focus_live={} script_pause_live={} ctrl_popup_kill={}",
                prune_ped_hook.is_some(),
                prune_ent2_hook.is_some(),
                fwtimer_lock_hook.is_some(),
                pause_menu_live_hook.is_some(),
                sys_pause_bit1_hook.is_some(),
                focus_loss_pause_hook.is_some(),
                script_user_pause_hook.is_some(),
                controller_disconnected_hook.is_some(),
            ),
        );

        Self {
            _prune_ped_hook: prune_ped_hook,
            _prune_ent2_hook: prune_ent2_hook,
            _fwtimer_lock_hook: fwtimer_lock_hook,
            _pause_menu_live_hook: pause_menu_live_hook,
            _sys_pause_bit1_hook: sys_pause_bit1_hook,
            _focus_loss_pause_hook: focus_loss_pause_hook,
            _script_user_pause_hook: script_user_pause_hook,
            _controller_disconnected_hook: controller_disconnected_hook,
            installed_count: installed,
        }
    }

    pub fn installed_count(&self) -> usize {
        self.installed_count
    }
}

impl Drop for StabilityHooks {
    fn drop(&mut self) {
        deactivate();
    }
}

/// Lock-free deactivation signal for V2 stability hooks (called on detach / drop).
pub fn deactivate() {
    STABILITY_MP_ACTIVE.store(false, Ordering::SeqCst);
}

extern "C" fn on_before_prune_ped_slots(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_before_prune_ped_slots", (), || {
        if !STABILITY_MP_ACTIVE.load(Ordering::Relaxed) || regs.is_null() {
            return;
        }
        let pool_global = PED_POOL_GLOBAL_ADDR.load(Ordering::Acquire);
        if pool_global == 0 {
            return;
        }
        let list_ptr = unsafe { (*regs).rcx as usize };
        let removed = compact_entity_slot_list(list_ptr, pool_global);
        if removed > 0 {
            STALE_SLOTS_COMPACTED.fetch_add(removed as u64, Ordering::Relaxed);
        }
    });
}

extern "C" fn on_before_prune_ent2_slots(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_before_prune_ent2_slots", (), || {
        if !STABILITY_MP_ACTIVE.load(Ordering::Relaxed) || regs.is_null() {
            return;
        }
        let pool_global = ENT2_POOL_GLOBAL_ADDR.load(Ordering::Acquire);
        if pool_global == 0 {
            return;
        }
        let list_ptr = unsafe { (*regs).rcx as usize };
        let removed = compact_entity_slot_list(list_ptr, pool_global);
        if removed > 0 {
            STALE_SLOTS_COMPACTED.fetch_add(removed as u64, Ordering::Relaxed);
        }
    });
}

extern "C" fn on_before_fwtimer_update_lock(_regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_before_fwtimer_update_lock", (), || {
        if !STABILITY_MP_ACTIVE.load(Ordering::Relaxed) {
            return;
        }
        let scales = FWTIMER_SCALES_ADDR.load(Ordering::Acquire);
        let eff = EFFECTIVE_TIMESCALE_ADDR.load(Ordering::Acquire);
        let _ = enforce_mp_timescale_one(scales, eff, true);
    });
}

/// Skippable call-site callback for `CPauseMenu::UpdateMenuPause` (`pause_menu_freeze_check_site`):
/// returning `rax = 1` + `skip_call = 1` keeps Pause Menu / Map UI 100% interactive and keeps
/// gameplay controls blocked (`0x008788b9..e5`), while preventing `menu_pause` from freezing
/// `fwTimer`, world physics, remote players, vehicles, world audio, or the server clock.
extern "C" fn on_before_pause_menu_freeze_check(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_before_pause_menu_freeze_check", (), || {
        if !STABILITY_MP_ACTIVE.load(Ordering::Relaxed) || regs.is_null() {
            return;
        }
        // SAFETY: `regs` is our valid 16-byte aligned `HookRegs` frame.
        let r = unsafe { &mut *regs };
        r.rax = 1;
        r.skip_call = 1;
    });
}

/// Skippable call-site callback suppressing Alt-Tab `sys_pause |= 1`, focus-loss pause, and
/// stock script `SET_GAME_PAUSED` in MP mode so `fwTimer` & UDP heartbeats never freeze.
extern "C" fn on_before_skip_mp_pause(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_before_skip_mp_pause", (), || {
        if !STABILITY_MP_ACTIVE.load(Ordering::Relaxed) || regs.is_null() {
            return;
        }
        // SAFETY: `regs` is our valid 16-byte aligned `HookRegs` frame.
        let r = unsafe { &mut *regs };
        r.skip_call = 1;
    });
}

/// Skippable call-site callback for `controller_disconnected_check_site` inside
/// `GetControllerDisconnectedWarningHash(u32* out_hash)`:
/// returning `rax = 0` + `skip_call = 1` tells ALL 4 engine callers (warning popup, Pause Menu
/// gameplay-input lockout, and UI audio transitions) that no controller-disconnected warning is
/// active — auto-dismissing any existing Xbox Scarlett "Controller Disconnected" popup and
/// preventing keyboard/mouse players in MP mode from ever being interrupted, while leaving
/// Pause Menu and real KBM/gamepad input 100% intact.
extern "C" fn on_before_controller_disconnected_check(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_before_controller_disconnected_check", (), || {
        if !STABILITY_MP_ACTIVE.load(Ordering::Relaxed) || regs.is_null() {
            return;
        }
        // SAFETY: `regs` is our valid 16-byte aligned `HookRegs` frame.
        let r = unsafe { &mut *regs };
        r.rax = 0;
        r.skip_call = 1;
    });
}

#[cfg(test)]
mod controller_popup_tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn resolved_stability_hooks_parses_controller_disconnected_check_site() {
        let mut map = HashMap::new();
        map.insert("controller_disconnected_check_site".to_owned(), 0x0223_480e);
        map.insert("pause_menu_freeze_check_site".to_owned(), 0x0087_8897);
        let stab = ResolvedStabilityHooks::from_symbol_map(&map);
        assert_eq!(stab.controller_disconnected_check_site, Some(0x0223_480e));
        assert_eq!(stab.pause_menu_freeze_check_site, Some(0x0087_8897));
        assert_eq!(stab.resolved_count(), 2);
    }

    #[test]
    fn controller_disconnected_callback_is_sp_dormant_and_skips_in_mp() {
        let mut regs = HookRegs {
            rax: 1,
            skip_call: 0,
            ..Default::default()
        };

        // SP dormant (`STABILITY_MP_ACTIVE == false`): must leave regs untouched.
        STABILITY_MP_ACTIVE.store(false, Ordering::SeqCst);
        on_before_controller_disconnected_check(&raw mut regs, 0);
        assert_eq!(regs.rax, 1);
        assert_eq!(regs.skip_call, 0);

        // MP active (`STABILITY_MP_ACTIVE == true`): must return rax = 0 & skip_call = 1.
        STABILITY_MP_ACTIVE.store(true, Ordering::SeqCst);
        on_before_controller_disconnected_check(&raw mut regs, 0);
        assert_eq!(regs.rax, 0);
        assert_eq!(regs.skip_call, 1);

        STABILITY_MP_ACTIVE.store(false, Ordering::SeqCst);
    }
}
