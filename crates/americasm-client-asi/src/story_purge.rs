//! AOB-resolved Singleplayer Story Purge & SP Currency Wallet Hide hooks for `americasm.asi`.
//!
//! Zero hardcoded RVAs: every hook site and vtable is resolved dynamically from
//! `americasm-signatures.toml` via [`ResolvedExtendedSync`] and [`ResolvedPauseUi`].
//! Any missing signature degrades gracefully so core multiplayer stays 100% functional
//! on future game builds.
//!
//! Preserves Minimap, Street Names, Wanted Stars, Health/Armor, Weapon Wheel, Ambient NPCs,
//! Traffic, and Police while cleanly suppressing:
//! - SP `$0 / $2,762` dual currency wallet HUD (`fwuiObject::SetPropertyFromBinding` capture)
//! - SP Criminal Profile / Honor / Trust badges & actions
//! - SP Jason <-> Lucia Protagonist Switch Wheel (`CPlayerSwitchMgr::StartSwitch`)
//! - SP Story Help/Tutorial/Objective UIFeed popups (`UIFeedManager::ProcessQueue`)
//! - SP Script-only story cutscenes (`CAnimScene::ScriptStart`)

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use americasm_hook::{CallSiteHook, EntryDetour, HookRegs, ffi_guard};
use americasm_proto::SpDisableSwitches;

use crate::discovery::{
    ResolvedExtendedSync, ResolvedPauseUi, is_readable_range, is_writable_range,
};

const MIN_USER_ADDR: usize = 0x1_0000;
const MAX_USER_ADDR: usize = 0x0000_7fff_ffff_ffff;

/// Offset from `HookRegs*` (`[rsp + 0x20]`) to callee-entry `RSP` inside `americasm_hook::asm::emit_callback_block`
/// (`sub rsp, 0xC8` -> `0xC8 - 0x20 = 0xA8`).
const HOOK_REGS_TO_ENTRY_RSP: usize = 0xA8;
/// Win64 stack offset of arg 7 (`fwuiBindingConverter*`) at entry to `fwuiObject::SetPropertyFromBinding`.
const BINDING_CONVERTER_ARG7_RSP_OFF: usize = 0x38;

const UI_FEED_MSG_COUNT_OFF: usize = 0x143c;
const UI_FEED_ENABLED_MASK_OFF: usize = 0x1454;
const FWUI_OBJ_VISIBLE_OFF: usize = 0x154;
const FWUI_OBJ_PARENT_OFF: usize = 0x70;
const MAX_CAPTURED_CURRENCY_OBJS: usize = 32;

static PURGE_ACTIVE: AtomicBool = AtomicBool::new(false);
static DISABLE_CRIM_PROFILE: AtomicBool = AtomicBool::new(false);
static DISABLE_STORY_HUD: AtomicBool = AtomicBool::new(false);

static TITLE_BASE: AtomicUsize = AtomicUsize::new(0);
static FWUI_SET_VISIBLE_RVA: AtomicUsize = AtomicUsize::new(0);
static CURRENCY_CONV_VT1_RVA: AtomicUsize = AtomicUsize::new(0);
static CURRENCY_CONV_VT2_RVA: AtomicUsize = AtomicUsize::new(0);
static PLAYER_SWITCH_DISABLED_RVA: AtomicUsize = AtomicUsize::new(0);

static CAPTURED_CURRENCY_DIRTY: AtomicBool = AtomicBool::new(false);
static CURRENCY_WIDGETS_HIDDEN: AtomicU64 = AtomicU64::new(0);
static CAPTURED_CURRENCY_OBJS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// Active AOB-resolved Story Purge & SP Wallet Hide hook guards (automatically unhooked on `Drop`).
pub struct StoryPurgeHooks {
    _crim_on_action: Option<CallSiteHook>,
    _crim_add_delta: Option<CallSiteHook>,
    _hud_vm_protag: Option<CallSiteHook>,
    _hud_vm_trust: Option<CallSiteHook>,
    _player_switch: Option<CallSiteHook>,
    _ui_feed: Option<CallSiteHook>,
    _anim_scene: Option<CallSiteHook>,
    _set_prop_binding: Option<EntryDetour>,
    installed_count: usize,
}

impl StoryPurgeHooks {
    /// Installs all available AOB-resolved Story Purge hooks for `title_base`.
    ///
    /// # Safety
    /// `title_base`, `ext`, and `pause_ui` must come from a verified mapped title module.
    pub unsafe fn install(
        title_base: usize,
        ext: &ResolvedExtendedSync,
        pause_ui: Option<&ResolvedPauseUi>,
        switches: &SpDisableSwitches,
    ) -> Self {
        TITLE_BASE.store(title_base, Ordering::Release);
        FWUI_SET_VISIBLE_RVA.store(
            pause_ui.map_or(0, |ui| ui.fwui_set_visible),
            Ordering::Release,
        );
        CURRENCY_CONV_VT1_RVA.store(
            ext.vtable_currency_converter_1.unwrap_or(0),
            Ordering::Release,
        );
        CURRENCY_CONV_VT2_RVA.store(
            ext.vtable_currency_converter_2.unwrap_or(0),
            Ordering::Release,
        );
        PLAYER_SWITCH_DISABLED_RVA
            .store(ext.player_switch_disabled.unwrap_or(0), Ordering::Release);
        sync_switches(false, switches);

        let mut count = 0usize;

        let crim_on_action = ext.crim_profile_on_action_site.and_then(|rva| {
            unsafe { CallSiteHook::install_before(title_base + rva, on_crim_profile_before, 0) }
                .ok()
                .inspect(|_| count += 1)
        });
        let crim_add_delta = ext.crim_profile_add_delta_site.and_then(|rva| {
            unsafe { CallSiteHook::install_before(title_base + rva, on_crim_profile_before, 0) }
                .ok()
                .inspect(|_| count += 1)
        });
        let hud_vm_protag = ext.hud_vm_get_protag_site.and_then(|rva| {
            unsafe { CallSiteHook::install_after(title_base + rva, on_hud_vm_protag_after, 0) }
                .ok()
                .inspect(|_| count += 1)
        });
        let hud_vm_trust = ext.hud_vm_map_trust_site.and_then(|rva| {
            unsafe { CallSiteHook::install_before(title_base + rva, on_hud_vm_trust_before, 0) }
                .ok()
                .inspect(|_| count += 1)
        });
        let player_switch = ext.player_switch_start_site.and_then(|rva| {
            unsafe { CallSiteHook::install_before(title_base + rva, on_player_switch_before, 0) }
                .ok()
                .inspect(|_| count += 1)
        });
        let ui_feed = ext.ui_feed_process_queue_site.and_then(|rva| {
            unsafe { CallSiteHook::install_before(title_base + rva, on_ui_feed_before, 0) }
                .ok()
                .inspect(|_| count += 1)
        });
        let anim_scene = ext.anim_scene_script_start_site.and_then(|rva| {
            unsafe { CallSiteHook::install_before(title_base + rva, on_anim_scene_before, 0) }
                .ok()
                .inspect(|_| count += 1)
        });
        let set_prop_binding = if pause_ui.is_some()
            && ext.vtable_currency_converter_1.is_some()
            && let Some(rva) = ext.fwui_set_prop_from_binding
        {
            unsafe { EntryDetour::install(title_base + rva, on_set_prop_from_binding, 0) }
                .ok()
                .inspect(|_| count += 1)
        } else {
            None
        };

        Self {
            _crim_on_action: crim_on_action,
            _crim_add_delta: crim_add_delta,
            _hud_vm_protag: hud_vm_protag,
            _hud_vm_trust: hud_vm_trust,
            _player_switch: player_switch,
            _ui_feed: ui_feed,
            _anim_scene: anim_scene,
            _set_prop_binding: set_prop_binding,
            installed_count: count,
        }
    }

    pub fn installed_count(&self) -> usize {
        self.installed_count
    }
}

impl Drop for StoryPurgeHooks {
    fn drop(&mut self) {
        deactivate();
    }
}

/// Synchronizes Story Purge runtime enablement with `world_ready` and `SpDisableSwitches`.
pub fn sync_switches(world_ready: bool, switches: &SpDisableSwitches) {
    DISABLE_CRIM_PROFILE.store(switches.disable_sp_criminal_profile, Ordering::Relaxed);
    DISABLE_STORY_HUD.store(switches.disable_sp_story_hud, Ordering::Relaxed);
    PURGE_ACTIVE.store(world_ready, Ordering::Release);
    if world_ready && switches.disable_sp_story_hud {
        assert_player_switch_disabled();
    }
}

/// Deactivates all Story Purge callbacks cleanly (used on detach / disconnect).
pub fn deactivate() {
    PURGE_ACTIVE.store(false, Ordering::SeqCst);
    DISABLE_CRIM_PROFILE.store(false, Ordering::SeqCst);
    DISABLE_STORY_HUD.store(false, Ordering::SeqCst);
    CAPTURED_CURRENCY_DIRTY.store(false, Ordering::SeqCst);
    if let Ok(mut list) = CAPTURED_CURRENCY_OBJS.try_lock() {
        list.clear();
    }
}

pub fn hidden_currency_widgets_count() -> u64 {
    CURRENCY_WIDGETS_HIDDEN.load(Ordering::Relaxed)
}

#[inline]
fn assert_player_switch_disabled() {
    let base = TITLE_BASE.load(Ordering::Acquire);
    let rva = PLAYER_SWITCH_DISABLED_RVA.load(Ordering::Acquire);
    if base < MIN_USER_ADDR || rva == 0 {
        return;
    }
    let addr = base + rva;
    if is_writable_range(addr, 1) {
        // SAFETY: verified writable byte at AOB-resolved `g_PlayerSwitchDisabled`.
        unsafe {
            let p = addr as *mut u8;
            *p |= 1;
        }
    }
}

extern "C" fn on_crim_profile_before(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_crim_profile_before", (), || {
        if !PURGE_ACTIVE.load(Ordering::Relaxed)
            || !DISABLE_CRIM_PROFILE.load(Ordering::Relaxed)
            || regs.is_null()
        {
            return;
        }
        // `protag_hash = 0` -> native early exit.
        unsafe { (*regs).rcx = 0 };
    });
}

extern "C" fn on_hud_vm_protag_after(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_hud_vm_protag_after", (), || {
        if !PURGE_ACTIVE.load(Ordering::Relaxed)
            || !DISABLE_CRIM_PROFILE.load(Ordering::Relaxed)
            || regs.is_null()
        {
            return;
        }
        // Returning NULL makes caller jump directly to native `NONE/HIDDEN` (`mov eax, 4`) branch.
        unsafe { (*regs).rax = 0 };
    });
}

extern "C" fn on_hud_vm_trust_before(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_hud_vm_trust_before", (), || {
        if !PURGE_ACTIVE.load(Ordering::Relaxed)
            || !DISABLE_CRIM_PROFILE.load(Ordering::Relaxed)
            || regs.is_null()
        {
            return;
        }
        // Pin trust tier to neutral default (`1`).
        unsafe { (*regs).rcx = 1 };
    });
}

extern "C" fn on_player_switch_before(_regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_player_switch_before", (), || {
        if !PURGE_ACTIVE.load(Ordering::Relaxed) || !DISABLE_STORY_HUD.load(Ordering::Relaxed) {
            return;
        }
        assert_player_switch_disabled();
    });
}

extern "C" fn on_anim_scene_before(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_anim_scene_before", (), || {
        if !PURGE_ACTIVE.load(Ordering::Relaxed)
            || !DISABLE_STORY_HUD.load(Ordering::Relaxed)
            || regs.is_null()
        {
            return;
        }
        let rcx = unsafe { (*regs).rcx } as usize;
        if (MIN_USER_ADDR..=MAX_USER_ADDR).contains(&rcx) && is_writable_range(rcx + 8, 4) {
            // Zero AnimScene handle -> native null-handle early exit.
            unsafe { std::ptr::write_unaligned((rcx + 8) as *mut u32, 0) };
        }
    });
}

extern "C" fn on_set_prop_from_binding(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_set_prop_from_binding", (), || {
        if regs.is_null() {
            return;
        }
        let base = TITLE_BASE.load(Ordering::Acquire);
        let vt1 = CURRENCY_CONV_VT1_RVA.load(Ordering::Acquire);
        let vt2 = CURRENCY_CONV_VT2_RVA.load(Ordering::Acquire);
        if base < MIN_USER_ADDR || (vt1 == 0 && vt2 == 0) {
            return;
        }
        let obj = unsafe { (*regs).rcx } as usize;
        let entry_rsp = (regs as usize).wrapping_add(HOOK_REGS_TO_ENTRY_RSP);
        let arg7_addr = entry_rsp.wrapping_add(BINDING_CONVERTER_ARG7_RSP_OFF);
        if !(MIN_USER_ADDR..=MAX_USER_ADDR).contains(&obj) || !is_readable_range(arg7_addr, 8) {
            return;
        }
        let converter = unsafe { std::ptr::read_unaligned(arg7_addr as *const usize) };
        if !(MIN_USER_ADDR..=MAX_USER_ADDR).contains(&converter) || !is_readable_range(converter, 8)
        {
            return;
        }
        let conv_vt_rva =
            unsafe { std::ptr::read_unaligned(converter as *const usize) }.wrapping_sub(base);
        if conv_vt_rva != vt1 && (vt2 == 0 || conv_vt_rva != vt2) {
            return;
        }
        if let Ok(mut list) = CAPTURED_CURRENCY_OBJS.try_lock() {
            if !list.contains(&obj) && list.len() < MAX_CAPTURED_CURRENCY_OBJS {
                list.push(obj);
            }
            CAPTURED_CURRENCY_DIRTY.store(true, Ordering::Release);
        }
    });
}

extern "C" fn on_ui_feed_before(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_ui_feed_before", (), || {
        if !PURGE_ACTIVE.load(Ordering::Relaxed)
            || !DISABLE_STORY_HUD.load(Ordering::Relaxed)
            || regs.is_null()
        {
            return;
        }
        let feed_mgr = unsafe { (*regs).rcx } as usize;
        if (MIN_USER_ADDR..=MAX_USER_ADDR).contains(&feed_mgr) {
            let count_addr = feed_mgr + UI_FEED_MSG_COUNT_OFF;
            if is_writable_range(count_addr, 4) {
                unsafe { std::ptr::write_unaligned(count_addr as *mut u32, 0) };
            }
            let mask_addr = feed_mgr + UI_FEED_ENABLED_MASK_OFF;
            if is_writable_range(mask_addr, 4) {
                unsafe { std::ptr::write_unaligned(mask_addr as *mut u32, 0) };
            }
        }
        // Hide any captured SP currency wallet widgets directly on the UI thread!
        if CAPTURED_CURRENCY_DIRTY.swap(false, Ordering::AcqRel) {
            unsafe { hide_captured_currency_widgets() };
        }
    });
}

unsafe fn hide_captured_currency_widgets() {
    let base = TITLE_BASE.load(Ordering::Acquire);
    let set_vis_rva = FWUI_SET_VISIBLE_RVA.load(Ordering::Acquire);
    if base < MIN_USER_ADDR || set_vis_rva == 0 {
        return;
    }
    let objs: Vec<usize> = match CAPTURED_CURRENCY_OBJS.try_lock() {
        Ok(list) => list.clone(),
        Err(_) => return,
    };
    type SetVisFn = unsafe extern "C" fn(*mut u8, u8);
    let set_vis: SetVisFn = unsafe { std::mem::transmute(base + set_vis_rva) };

    for obj in objs {
        if !(MIN_USER_ADDR..=MAX_USER_ADDR).contains(&obj) || !is_readable_range(obj, 0x158) {
            continue;
        }
        // Hide the currency text node and its immediate parent wallet container (up to 2 levels).
        let mut cur = obj;
        for _ in 0..2 {
            if !(MIN_USER_ADDR..=MAX_USER_ADDR).contains(&cur) || !is_readable_range(cur, 0x158) {
                break;
            }
            let vis = unsafe { *((cur + FWUI_OBJ_VISIBLE_OFF) as *const u8) };
            if vis != 0 {
                unsafe { set_vis(cur as *mut u8, 0) };
                CURRENCY_WIDGETS_HIDDEN.fetch_add(1, Ordering::Relaxed);
            }
            cur = unsafe { std::ptr::read_unaligned((cur + FWUI_OBJ_PARENT_OFF) as *const usize) };
        }
    }
}
