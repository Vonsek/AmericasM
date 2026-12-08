//! Generic opt-in UI policy helpers for `cta_mp.asi`.
//!
//! Contains no host-specific hashes, memory offsets, or proprietary labels; switch
//! gating is driven strictly by [`larp_mp_proto::SpDisableSwitches`].

use std::sync::atomic::{AtomicBool, Ordering};

use larp_mp_proto::SpDisableSwitches;

/// Returns `true` when singleplayer pause-tab suppression is opted in.
#[inline]
pub const fn pause_sp_tabs_enabled(switches: &SpDisableSwitches) -> bool {
    switches.disable_story_missions || switches.disable_character_switch
}

/// Returns `true` when map filter-rail suppression is opted in.
#[inline]
pub const fn map_filter_rail_enabled(switches: &SpDisableSwitches) -> bool {
    switches.disable_mission_markers_blips || switches.disable_story_missions
}

/// Returns `true` when singleplayer profile popup suppression is opted in.
#[inline]
pub const fn criminal_profile_purge_enabled(switches: &SpDisableSwitches) -> bool {
    switches.disable_sp_criminal_profile
}

/// Returns `true` when singleplayer story HUD suppression is opted in.
#[inline]
pub const fn story_hud_purge_enabled(switches: &SpDisableSwitches) -> bool {
    switches.disable_sp_story_hud
}

/// Returns `true` if any pause-menu suppression policy is active.
#[inline]
pub const fn pause_ui_hooks_enabled(switches: &SpDisableSwitches) -> bool {
    pause_sp_tabs_enabled(switches) || map_filter_rail_enabled(switches)
}

/// Returns `true` if `raw` is a core navigation label that should remain visible.
pub fn is_protected_header_label(raw: &str) -> bool {
    let up = raw.trim().to_ascii_uppercase();
    if up.is_empty() {
        return false;
    }
    matches!(
        up.as_str(),
        "MAP" | "SETTINGS" | "EXIT" | "BACK" | "RESUME" | "QUIT" | "ONLINE" | "MULTIPLAYER"
    )
}

static WORLD_READY: AtomicBool = AtomicBool::new(false);
static HIDE_SP_TABS: AtomicBool = AtomicBool::new(false);
static HIDE_FILTER_RAIL: AtomicBool = AtomicBool::new(false);
static HIDE_CRIMINAL_PROFILE: AtomicBool = AtomicBool::new(false);
static HIDE_STORY_HUD: AtomicBool = AtomicBool::new(false);

/// Updates runtime UI policy flags once the session is active.
pub fn sync_switches(world_ready: bool, switches: &SpDisableSwitches) {
    HIDE_SP_TABS.store(pause_sp_tabs_enabled(switches), Ordering::Release);
    HIDE_FILTER_RAIL.store(map_filter_rail_enabled(switches), Ordering::Release);
    HIDE_CRIMINAL_PROFILE.store(criminal_profile_purge_enabled(switches), Ordering::Release);
    HIDE_STORY_HUD.store(story_hud_purge_enabled(switches), Ordering::Release);
    WORLD_READY.store(world_ready, Ordering::Release);
}

/// Lock-free reset used on `DLL_PROCESS_DETACH`.
pub fn deactivate() {
    WORLD_READY.store(false, Ordering::SeqCst);
    HIDE_SP_TABS.store(false, Ordering::SeqCst);
    HIDE_FILTER_RAIL.store(false, Ordering::SeqCst);
    HIDE_CRIMINAL_PROFILE.store(false, Ordering::SeqCst);
    HIDE_STORY_HUD.store(false, Ordering::SeqCst);
}

pub fn criminal_profile_purge_active() -> bool {
    WORLD_READY.load(Ordering::Acquire) && HIDE_CRIMINAL_PROFILE.load(Ordering::Acquire)
}

pub fn story_hud_purge_active() -> bool {
    WORLD_READY.load(Ordering::Acquire) && HIDE_STORY_HUD.load(Ordering::Acquire)
}
