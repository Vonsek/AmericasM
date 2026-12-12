//! Verified R20 Pause Menu SP-tab & left Map Filter/Legend rail hiding for `americasm.asi`.
//!
//! Uses ONLY dynamically AOB-resolved RVAs from [`crate::discovery::ResolvedPauseUi`] and
//! self-contained [`americasm_hook`] detours/call-site hooks. Never touches `MapInputHandler::Update`
//! (`0x0232_2ea0`) so host emulator mouse hooks remain 100% conflict-free.
//!
//! Strictly opt-in via [`americasm_proto::SpDisableSwitches`] and 100% dormant in singleplayer.

use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use americasm_hook::{CallSiteHook, EntryDetour, HookRegs};
use americasm_proto::SpDisableSwitches;

use crate::discovery::{ResolvedPauseUi, is_readable_range, is_writable_range};

/// Minimum valid user-space pointer guard.
const MIN_USER_ADDR: usize = 0x1_0000;

/// Maximum `fwuiObject` nodes / depth visited per scene during a Pause UI sweep.
const MAX_FWUI_NODES: usize = 2048;
const MAX_FWUI_DEPTH: usize = 24;

/// Throttle interval between live UI-thread `fwuiScene` sweeps.
const PAUSE_UI_SWEEP_INTERVAL: Duration = Duration::from_millis(100);

/// Verified Pause Map top-bar bumper glyph node `m_NameHash`es (`LB` / `RB`).
pub const TOP_BAR_LB_HASH: u32 = 0xeac1_116f;
pub const TOP_BAR_RB_HASH: u32 = 0x5cec_01fd;
/// The story tab buttons in the pause map's top bar, by node name hash: JASON & LUCIA, BRIEF and
/// PROGRESS (MAP, `0xd156_a1b4`, stays). Read from the live map scene; their labels sit in a text
/// class the text matcher does not read.
pub const SP_TOP_BAR_TAB_HASHES: [u32; 3] = [0xd2a7_c3ca, 0xa31a_ca91, 0xe3d2_ac98];
/// The key hints next to the LB / RB glyphs (Tab / Q on a keyboard).
pub const TOP_BAR_HINT_HASHES: [u32; 2] = [0xa5ba_02cd, 0x1897_91ba];

/// Core Pause Menu / Map / Settings `fwuiApp` hashes.
pub const UI_APP_PAUSE_MENU: u32 = 0x01c4_6ad2;
pub const UI_APP_MAP: u32 = 0x8646_b488;
pub const UI_APP_SETTINGS_MENU: u32 = 0x7241_7e17;

/// `fwuiApp::IsActive` state offset (`*(u8*)(app + 0x3a) == 2`).
const UI_APP_STATE_OFF: usize = 0x3a;
const UI_APP_STATE_ACTIVE: u8 = 2;

/// SP-only Pause Menu / frontend apps blocked in multiplayer mode (`DispatchAppTransition`).
/// How many blocked app requests are logged (to see which app a key asks for).
const BLOCKED_APPS_LOG_MAX: u64 = 40;

pub const BLOCKED_PAUSE_APPS: &[u32] = &[
    0xb417_57a6, // brief
    0x40f5_7733, // progress
    0x0017_1652, // video_editor
    0x4400_59d3, // photo_mode
    0x8d41_e8ea, // home_menu
    0x9690_7bfc, // social_menu
    0x4ce0_2008, // shop_menu
];

/// Returns `true` when SP Pause Menu tab hiding / transition blocking is opted in.
#[inline]
pub const fn pause_sp_tabs_enabled(switches: &SpDisableSwitches) -> bool {
    switches.disable_story_missions || switches.disable_character_switch
}

/// Returns `true` when left-hand Map Filter/Legend rail hiding is opted in.
#[inline]
pub const fn map_filter_rail_enabled(switches: &SpDisableSwitches) -> bool {
    switches.disable_mission_markers_blips || switches.disable_story_missions
}

/// Returns `true` when SP Criminal Profile / Honor popup suppression is opted in.
#[inline]
pub const fn criminal_profile_purge_enabled(switches: &SpDisableSwitches) -> bool {
    switches.disable_sp_criminal_profile
}

/// Returns `true` when SP Story HUD suppression (help toasts, protagonist portrait/wheel,
/// dual SP wallets, SP phone/cutscenes) is opted in.
#[inline]
pub const fn story_hud_purge_enabled(switches: &SpDisableSwitches) -> bool {
    switches.disable_sp_story_hud
}

/// Returns `true` if ANY R20 Pause Menu / Map Filter hook should be installed.
#[inline]
pub const fn pause_ui_hooks_enabled(switches: &SpDisableSwitches) -> bool {
    pause_sp_tabs_enabled(switches) || map_filter_rail_enabled(switches)
}

/// Returns `true` if `app_hash` is an SP-only Pause Menu app blocked in MP mode.
#[inline]
pub fn is_blocked_pause_app(app_hash: u32) -> bool {
    BLOCKED_PAUSE_APPS.contains(&app_hash)
}

/// Returns `true` if `raw` is a protected Map / Settings / Header label that must never be hidden.
pub fn is_protected_map_or_header_label(raw: &str) -> bool {
    let up = raw.trim().to_ascii_uppercase();
    if up.is_empty() {
        return false;
    }
    matches!(
        up.as_str(),
        "MAP" | "SETTINGS" | "EXIT" | "BACK" | "RESUME" | "QUIT" | "ONLINE" | "MULTIPLAYER"
    ) || up.contains("SETT")
        || up.contains("RECENTER")
        || up.contains("2D VIEW")
        || up.contains("3D VIEW")
        || up.contains("ADD MARKER")
        || up.contains("SET DESTINATION")
        || up.contains("WAYPOINT")
        || up.contains("PM_PANE_MAP")
        || up.contains("PM_PANE_SET")
}

/// Returns `true` if `raw` matches an SP-only Pause Menu tab label (`STORY`, `BRIEF`, `PROGRESS`, etc.).
pub fn is_sp_pause_tab_label(raw: &str) -> bool {
    let up = raw.trim().to_ascii_uppercase();
    if up.is_empty() || is_protected_map_or_header_label(&up) {
        return false;
    }
    up.contains("STORY")
        || up.contains("BRIEF")
        || up.contains("PROGRESS")
        || up.contains("PM_PANE_BRI")
        || up.contains("PM_PANE_PRO")
        || up.contains("PM_PANE_STA")
        || up.contains("PM_PANE_CHA")
        || up.contains("VIDEO EDITOR")
        || up.contains("PHOTO MODE")
        || up.contains("PHOTO STUDIO")
}

/// Vtable RVA set needed by [`plan_pause_scene_hides`] to classify `fwuiObject` nodes & behaviors.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PauseUiVtables {
    pub fwui_text: u64,
    pub map_ui_obj: u64,
    pub pause_map_ui_obj: u64,
    pub current_tab: u64,
    pub filter_focus: u64,
    pub fwui_list: u64,
}

impl PauseUiVtables {
    pub const fn from_resolved(r: &ResolvedPauseUi) -> Self {
        Self {
            fwui_text: r.vtable_fwui_text as u64,
            map_ui_obj: r.vtable_map_ui_obj as u64,
            pause_map_ui_obj: r.vtable_pause_map_ui_obj as u64,
            current_tab: r.vtable_current_tab as u64,
            filter_focus: r.vtable_filter_focus as u64,
            fwui_list: r.vtable_fwui_list as u64,
        }
    }
}

/// Flattened snapshot of a single `fwuiObject` node inside an `fwuiScene`, decoupled from raw
/// memory reads so the `TOP_BAR_LCA` + rail-hiding planner is 100% unit-testable.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FwuiNodeSnapshot {
    pub ptr: u64,
    pub parent: u64,
    pub vt_rva: u64,
    pub name_hash: u32,
    pub text: Option<String>,
    /// `(behavior_vtable_rva, orientation_byte_if_current_tab)`.
    pub behaviors: Vec<(u64, Option<u8>)>,
    /// Direct tab-button pointers discovered via `CurrentTab::GetTabButtonAt` for horizontal tabs.
    pub horiz_tab_buttons: Vec<u64>,
}

/// Pure output of [`plan_pause_scene_hides`]: exact `fwuiObject` pointers to hide/disable.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PauseSceneHidePlan {
    pub tab_targets: Vec<u64>,
    pub rail_targets: Vec<u64>,
}

/// Pure R20 Pause Menu / Map scene planner implementing:
/// - **Target A1 (`TOP_BAR_LCA`):** locates `LB` (`0xeac1_116f`) & `RB` (`0x5cec_01fd`)
///   Lowest Common Ancestor, hides bumper branches, finds the horizontal tab strip under LCA,
///   preserves the `MAP` tab subtree, and hides all SP sibling tabs.
/// - **Target A2:** text-label fallback hiding any remaining SP tab labels.
/// - **Target B:** hides & disables left-hand Map Filter/Legend rail roots (`FilterFocus`,
///   vertical `CurrentTab`, or `fwuiList` in map scenes) without touching protected ancestors.
pub fn plan_pause_scene_hides(
    root_obj: u64,
    nodes: &[FwuiNodeSnapshot],
    vt: PauseUiVtables,
    hide_tabs: bool,
    hide_rails: bool,
) -> PauseSceneHidePlan {
    let mut plan = PauseSceneHidePlan::default();
    if nodes.is_empty() || (!hide_tabs && !hide_rails) {
        return plan;
    }

    // The map's top bar: hide the story tabs by their fixed name hashes, and the tab-switch
    // glyphs and hints with them, since only MAP is left. Nothing else in that scene changes.
    if hide_tabs
        && nodes
            .iter()
            .any(|n| SP_TOP_BAR_TAB_HASHES.contains(&n.name_hash))
    {
        plan.tab_targets = nodes
            .iter()
            .filter(|n| {
                SP_TOP_BAR_TAB_HASHES.contains(&n.name_hash)
                    || TOP_BAR_HINT_HASHES.contains(&n.name_hash)
                    || n.name_hash == TOP_BAR_LB_HASH
                    || n.name_hash == TOP_BAR_RB_HASH
            })
            .map(|n| n.ptr)
            .collect();
        return plan;
    }

    let parent_map: HashMap<u64, u64> = nodes.iter().map(|n| (n.ptr, n.parent)).collect();
    let mark_ancestors = |start: u64, set: &mut HashSet<u64>| {
        let mut cur = start;
        for _ in 0..=MAX_FWUI_DEPTH {
            if cur == 0 || !set.insert(cur) {
                break;
            }
            cur = parent_map.get(&cur).copied().unwrap_or(0);
        }
    };

    let mut protected: HashSet<u64> = HashSet::new();
    protected.insert(root_obj);
    let mut has_map_obj = false;
    let mut horiz_tab_containers: HashSet<u64> = HashSet::new();
    let mut horiz_tab_buttons: HashSet<u64> = HashSet::new();

    for n in nodes {
        if n.vt_rva == vt.map_ui_obj || n.vt_rva == vt.pause_map_ui_obj {
            has_map_obj = true;
            mark_ancestors(n.ptr, &mut protected);
        }
        if let Some(ref txt) = n.text
            && is_protected_map_or_header_label(txt)
        {
            mark_ancestors(n.ptr, &mut protected);
        }
        if n.behaviors
            .iter()
            .any(|&(bvt, orient)| bvt == vt.current_tab && orient == Some(0))
        {
            horiz_tab_containers.insert(n.ptr);
            mark_ancestors(n.ptr, &mut protected);
            for &btn in &n.horiz_tab_buttons {
                horiz_tab_buttons.insert(btn);
            }
        }
    }

    let mut children_map: HashMap<u64, Vec<u64>> = HashMap::new();
    let mut info_map: HashMap<u64, &FwuiNodeSnapshot> = HashMap::with_capacity(nodes.len());
    for n in nodes {
        info_map.insert(n.ptr, n);
        if n.parent != 0 {
            children_map.entry(n.parent).or_default().push(n.ptr);
        }
    }

    let mut tab_set: HashSet<u64> = HashSet::new();

    // Target A1: Structural Pause Menu top-bar hiding via `LB` & `RB` Lowest Common Ancestor.
    let lb_node = nodes
        .iter()
        .find(|n| {
            n.name_hash == TOP_BAR_LB_HASH
                || n.text
                    .as_deref()
                    .is_some_and(|t| t.contains("INPUT_FRONTEND_LB"))
        })
        .map(|n| n.ptr);
    let rb_node = nodes
        .iter()
        .find(|n| {
            n.name_hash == TOP_BAR_RB_HASH
                || n.text
                    .as_deref()
                    .is_some_and(|t| t.contains("INPUT_FRONTEND_RB"))
        })
        .map(|n| n.ptr);

    if let (Some(lb), Some(rb)) = (lb_node, rb_node) {
        let mut lb_chain: Vec<u64> = Vec::new();
        let mut cur = lb;
        for _ in 0..=MAX_FWUI_DEPTH {
            if cur == 0 || lb_chain.contains(&cur) {
                break;
            }
            lb_chain.push(cur);
            cur = parent_map.get(&cur).copied().unwrap_or(0);
        }

        let mut rb_chain: Vec<u64> = Vec::new();
        let mut lca: u64 = 0;
        cur = rb;
        for _ in 0..=MAX_FWUI_DEPTH {
            if cur == 0 || rb_chain.contains(&cur) {
                break;
            }
            if lb_chain.contains(&cur) {
                lca = cur;
                break;
            }
            rb_chain.push(cur);
            cur = parent_map.get(&cur).copied().unwrap_or(0);
        }

        if lca != 0 {
            let lb_branch = lb_chain
                .iter()
                .position(|&p| p == lca)
                .and_then(|pos| pos.checked_sub(1))
                .map(|idx| lb_chain[idx]);
            let rb_branch = rb_chain.last().copied();

            // Protect `lca` itself and its ancestors so Target B cannot wipe the top header.
            mark_ancestors(lca, &mut protected);

            if hide_tabs {
                for branch in [lb_branch, rb_branch].into_iter().flatten() {
                    if !protected.contains(&branch) && tab_set.insert(branch) {
                        plan.tab_targets.push(branch);
                    }
                }
            }

            // Locate the horizontal tab strip under `lca` (excluding LB/RB branches).
            let mut strip_container: Option<u64> = None;
            let mut best_score = 0u32;
            let mut q: VecDeque<(u64, usize)> = VecDeque::new();
            let mut seen_s: HashSet<u64> = HashSet::new();
            if let Some(lca_kids) = children_map.get(&lca) {
                for &k in lca_kids {
                    if Some(k) == lb_branch || Some(k) == rb_branch || protected.contains(&k) {
                        continue;
                    }
                    if seen_s.insert(k) {
                        q.push_back((k, 1));
                    }
                }
            }
            while let Some((p, d)) = q.pop_front() {
                if d > 5 {
                    continue;
                }
                if let Some(kids) = children_map.get(&p) {
                    let unprotected_kids = kids.iter().filter(|k| !protected.contains(k)).count();
                    let has_tab_beh = info_map.get(&p).is_some_and(|ni| {
                        ni.behaviors
                            .iter()
                            .any(|&(bvt, _)| bvt == vt.current_tab || bvt == vt.fwui_list)
                    });
                    let score = if unprotected_kids == 4 && has_tab_beh {
                        40
                    } else if unprotected_kids == 4 {
                        30
                    } else if (2..=6).contains(&unprotected_kids) && has_tab_beh {
                        20
                    } else {
                        0
                    };
                    if score > best_score {
                        best_score = score;
                        strip_container = Some(p);
                    }
                    for &k in kids {
                        if !protected.contains(&k) && seen_s.insert(k) {
                            q.push_back((k, d + 1));
                        }
                    }
                }
            }

            if let Some(strip) = strip_container
                && let Some(strip_kids) = children_map.get(&strip)
                && strip_kids.len() >= 2
            {
                let subtree_matches_map = |root: u64| -> bool {
                    let mut sq = VecDeque::new();
                    let mut sv = HashSet::new();
                    sq.push_back((root, 0usize));
                    sv.insert(root);
                    while let Some((np, nd)) = sq.pop_front() {
                        if nd > 4 {
                            continue;
                        }
                        if let Some(ni) = info_map.get(&np)
                            && (ni.name_hash == UI_APP_MAP
                                || ni.text.as_deref().is_some_and(|t| {
                                    let u = t.trim().to_ascii_uppercase();
                                    u == "MAP" || u.contains("PM_PANE_MAP")
                                }))
                        {
                            return true;
                        }
                        if let Some(ck) = children_map.get(&np) {
                            for &c in ck {
                                if sv.insert(c) {
                                    sq.push_back((c, nd + 1));
                                }
                            }
                        }
                    }
                    false
                };

                let keep_idx = strip_kids
                    .iter()
                    .position(|&k| subtree_matches_map(k))
                    .unwrap_or(if strip_kids.len() == 4 { 1 } else { 0 });

                // Protect strip container + kept `MAP` tab subtree from Target B!
                mark_ancestors(strip, &mut protected);
                if let Some(&map_tab) = strip_kids.get(keep_idx) {
                    let mut pq = VecDeque::new();
                    pq.push_back(map_tab);
                    while let Some(np) = pq.pop_front() {
                        if protected.insert(np)
                            && let Some(ck) = children_map.get(&np)
                        {
                            for &c in ck {
                                pq.push_back(c);
                            }
                        }
                    }
                }

                if hide_tabs {
                    for (idx, &tab_obj) in strip_kids.iter().enumerate() {
                        if idx != keep_idx
                            && !protected.contains(&tab_obj)
                            && tab_set.insert(tab_obj)
                        {
                            plan.tab_targets.push(tab_obj);
                        }
                    }
                }
            }
        }
    }

    // Target A2: Text-label fallback for any remaining SP tab labels.
    if hide_tabs {
        for n in nodes {
            if let Some(ref txt) = n.text
                && is_sp_pause_tab_label(txt)
            {
                let mut target = n.ptr;
                for _ in 0..MAX_FWUI_DEPTH {
                    if horiz_tab_buttons.contains(&target) {
                        break;
                    }
                    let p = parent_map.get(&target).copied().unwrap_or(0);
                    if p == 0 || protected.contains(&p) || horiz_tab_containers.contains(&p) {
                        break;
                    }
                    target = p;
                }
                if !protected.contains(&target) && tab_set.insert(target) {
                    plan.tab_targets.push(target);
                }
            }
        }
    }

    // Target B: Hide & disable left-hand Map Filter/Legend rail roots.
    if hide_rails {
        let mut rail_set: HashSet<u64> = HashSet::new();
        for n in nodes {
            let is_rail_member = n.behaviors.iter().any(|&(bvt, orient)| {
                bvt == vt.filter_focus
                    || (has_map_obj
                        && ((bvt == vt.current_tab && orient == Some(1)) || bvt == vt.fwui_list))
            });
            if !is_rail_member || protected.contains(&n.ptr) {
                continue;
            }
            let mut cur = n.ptr;
            for _ in 0..MAX_FWUI_DEPTH {
                let p = parent_map.get(&cur).copied().unwrap_or(0);
                if p == 0 || protected.contains(&p) {
                    break;
                }
                cur = p;
            }
            if !protected.contains(&cur) && rail_set.insert(cur) {
                plan.rail_targets.push(cur);
            }
        }
    }

    plan
}

// ---------------------------------------------------------------------------
// Lock-free UI-thread runtime state & RAII `americasm-hook` installer
// ---------------------------------------------------------------------------

static TITLE_BASE: AtomicUsize = AtomicUsize::new(0);
static WORLD_READY: AtomicBool = AtomicBool::new(false);
static HIDE_SP_TABS: AtomicBool = AtomicBool::new(false);
static HIDE_FILTER_RAIL: AtomicBool = AtomicBool::new(false);
static HIDE_CRIMINAL_PROFILE: AtomicBool = AtomicBool::new(false);
static HIDE_STORY_HUD: AtomicBool = AtomicBool::new(false);

static RVA_FWUI_SET_VISIBLE: AtomicUsize = AtomicUsize::new(0);
static RVA_FWUI_SET_ENABLED: AtomicUsize = AtomicUsize::new(0);
static RVA_FWUI_CAST_TO_CONTAINER: AtomicUsize = AtomicUsize::new(0);
static RVA_CURRENT_TAB_GET_BUTTON: AtomicUsize = AtomicUsize::new(0);
static RVA_G_FWUI_SCENE_MGR: AtomicUsize = AtomicUsize::new(0);
static RVA_G_UI_HUD_MGR: AtomicUsize = AtomicUsize::new(0);
static RVA_G_MAP_MGR: AtomicUsize = AtomicUsize::new(0);
static RVA_VT_FWUI_TEXT: AtomicUsize = AtomicUsize::new(0);
static RVA_VT_MAP_UI_OBJ: AtomicUsize = AtomicUsize::new(0);
static RVA_VT_PAUSE_MAP_UI_OBJ: AtomicUsize = AtomicUsize::new(0);
static RVA_VT_CURRENT_TAB: AtomicUsize = AtomicUsize::new(0);
static RVA_VT_FILTER_FOCUS: AtomicUsize = AtomicUsize::new(0);
static RVA_VT_FWUI_LIST: AtomicUsize = AtomicUsize::new(0);

static PAUSE_TABS_HIDDEN: AtomicU64 = AtomicU64::new(0);
static MAP_RAILS_HIDDEN: AtomicU64 = AtomicU64::new(0);
static APPS_BLOCKED: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static PAUSE_UPDATE_INNER: Cell<usize> = const { Cell::new(0) };
    static CURRENT_TAB_HASH_OUT: Cell<usize> = const { Cell::new(0) };
    static LAST_PAUSE_UI_SWEEP: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Active R20 Pause Menu & Map Filter Rail `americasm_hook` handles.
/// Automatically restores every hooked site on [`Drop`].
pub struct PauseUiHooks {
    _dispatch_detour: Option<EntryDetour>,
    _update_flags_hook: Option<CallSiteHook>,
    _tab_hash_hook: Option<CallSiteHook>,
    _filter_focus_detour: Option<EntryDetour>,
    installed_count: usize,
}

// SAFETY: `PauseUiHooks` is synchronized exclusively behind `runtime::RUNTIME`.
unsafe impl Send for PauseUiHooks {}

impl PauseUiHooks {
    /// Installs the AOB-resolved R20 Pause Menu SP-tab & Map Filter Rail hooks when opted in
    /// via `switches`. Returns `None` without touching any code bytes if `switches` disables
    /// both features.
    ///
    /// # Safety
    /// `base` and `resolved` must point into a validated mapped host engine `.text` image whose
    /// code pages remain valid until this struct is dropped.
    pub unsafe fn install(
        base: usize,
        resolved: &ResolvedPauseUi,
        switches: &SpDisableSwitches,
    ) -> Option<Self> {
        let want_tabs = pause_sp_tabs_enabled(switches);
        let want_rails = map_filter_rail_enabled(switches);
        if !want_tabs && !want_rails {
            return None;
        }

        // Publish AOB-resolved RVAs atomically before activating any hook.
        RVA_FWUI_SET_VISIBLE.store(resolved.fwui_set_visible, Ordering::Release);
        RVA_FWUI_SET_ENABLED.store(resolved.fwui_set_enabled, Ordering::Release);
        RVA_FWUI_CAST_TO_CONTAINER.store(resolved.fwui_cast_to_container, Ordering::Release);
        RVA_CURRENT_TAB_GET_BUTTON.store(resolved.current_tab_get_button, Ordering::Release);
        RVA_G_FWUI_SCENE_MGR.store(resolved.g_fwui_scene_manager, Ordering::Release);
        RVA_G_UI_HUD_MGR.store(resolved.g_ui_hud_mgr, Ordering::Release);
        RVA_G_MAP_MGR.store(resolved.g_map_mgr, Ordering::Release);
        RVA_VT_FWUI_TEXT.store(resolved.vtable_fwui_text, Ordering::Release);
        RVA_VT_MAP_UI_OBJ.store(resolved.vtable_map_ui_obj, Ordering::Release);
        RVA_VT_PAUSE_MAP_UI_OBJ.store(resolved.vtable_pause_map_ui_obj, Ordering::Release);
        RVA_VT_CURRENT_TAB.store(resolved.vtable_current_tab, Ordering::Release);
        RVA_VT_FILTER_FOCUS.store(resolved.vtable_filter_focus, Ordering::Release);
        RVA_VT_FWUI_LIST.store(resolved.vtable_fwui_list, Ordering::Release);
        TITLE_BASE.store(base, Ordering::Release);

        // Stay dormant until `world_ready` flips true on the script tick thread!
        WORLD_READY.store(false, Ordering::Release);
        HIDE_SP_TABS.store(want_tabs, Ordering::Release);
        HIDE_FILTER_RAIL.store(want_rails && !map_rail_test_off(), Ordering::Release);

        let mut installed_count = 0usize;

        let dispatch_detour = if want_tabs {
            match unsafe {
                EntryDetour::install(
                    base + resolved.dispatch_app_transition,
                    on_dispatch_app_transition,
                    0,
                )
            } {
                Ok(h) => {
                    installed_count += 1;
                    Some(h)
                }
                Err(err) => {
                    tracing::warn!(%err, "cta-mp: DispatchAppTransition detour skipped");
                    None
                }
            }
        } else {
            None
        };

        let update_flags_hook = match unsafe {
            CallSiteHook::install_before_after(
                base + resolved.pause_update_flags_site,
                on_pause_update_flags_before,
                on_pause_update_flags_after,
                0,
            )
        } {
            Ok(h) => {
                installed_count += 1;
                Some(h)
            }
            Err(err) => {
                tracing::warn!(%err, "cta-mp: PauseUpdateFlags hook skipped");
                None
            }
        };

        let tab_hash_hook = if want_tabs {
            match unsafe {
                CallSiteHook::install_before_after(
                    base + resolved.current_tab_hash_site,
                    on_current_tab_hash_before,
                    on_current_tab_hash_after,
                    0,
                )
            } {
                Ok(h) => {
                    installed_count += 1;
                    Some(h)
                }
                Err(err) => {
                    tracing::warn!(%err, "cta-mp: CurrentTab::OnInput hook skipped");
                    None
                }
            }
        } else {
            None
        };

        let filter_focus_detour = if want_rails {
            match unsafe {
                EntryDetour::install(
                    base + resolved.filter_focus_on_msg,
                    on_filter_focus_on_msg,
                    0,
                )
            } {
                Ok(h) => {
                    installed_count += 1;
                    Some(h)
                }
                Err(err) => {
                    tracing::warn!(%err, "cta-mp: FilterFocus::OnMessage detour skipped");
                    None
                }
            }
        } else {
            None
        };

        if installed_count == 0 {
            deactivate();
            return None;
        }

        Some(Self {
            _dispatch_detour: dispatch_detour,
            _update_flags_hook: update_flags_hook,
            _tab_hash_hook: tab_hash_hook,
            _filter_focus_detour: filter_focus_detour,
            installed_count,
        })
    }

    pub fn installed_count(&self) -> usize {
        self.installed_count
    }
}

impl Drop for PauseUiHooks {
    fn drop(&mut self) {
        deactivate();
    }
}

/// Enables or updates runtime Pause UI & Story HUD purge switches once `world_ready` becomes true.
pub fn sync_switches(world_ready: bool, switches: &SpDisableSwitches) {
    HIDE_SP_TABS.store(pause_sp_tabs_enabled(switches), Ordering::Release);
    HIDE_FILTER_RAIL.store(
        map_filter_rail_enabled(switches) && !map_rail_test_off(),
        Ordering::Release,
    );
    HIDE_CRIMINAL_PROFILE.store(criminal_profile_purge_enabled(switches), Ordering::Release);
    HIDE_STORY_HUD.store(story_hud_purge_enabled(switches), Ordering::Release);
    WORLD_READY.store(world_ready, Ordering::Release);
}

/// Test switch for the map cursor A/B: `AMERICASM_MAP_RAIL_OFF=1` leaves the map's filter rail
/// and its hover id alone.
fn map_rail_test_off() -> bool {
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OFF.get_or_init(|| std::env::var("AMERICASM_MAP_RAIL_OFF").is_ok_and(|v| v.trim() == "1"))
}

/// Lock-free emergency disable used on `DLL_PROCESS_DETACH` / `Drop`.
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

pub fn tabs_hidden_count() -> u64 {
    PAUSE_TABS_HIDDEN.load(Ordering::Relaxed)
}

pub fn rails_hidden_count() -> u64 {
    MAP_RAILS_HIDDEN.load(Ordering::Relaxed)
}

pub fn blocked_apps_count() -> u64 {
    APPS_BLOCKED.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Hook callbacks (UI thread, strictly lock-free)
// ---------------------------------------------------------------------------

/// App whose transition requests are logged (0 = none), set by the weapon wheel probe.
static LOG_APP_REQUESTS: AtomicU32 = AtomicU32::new(0);
static APP_REQUESTS_LOGGED: AtomicU32 = AtomicU32::new(0);
const APP_REQUESTS_LOG_MAX: u32 = 60;

/// Logs the first [`APP_REQUESTS_LOG_MAX`] transition requests the engine dispatches to `app_hash`.
pub fn log_app_requests(app_hash: u32) {
    LOG_APP_REQUESTS.store(app_hash, Ordering::Relaxed);
}

fn log_app_request(app_hash: u32, req: usize) {
    let wanted = LOG_APP_REQUESTS.load(Ordering::Relaxed);
    if wanted == 0 || app_hash != wanted {
        return;
    }
    let n = APP_REQUESTS_LOGGED.fetch_add(1, Ordering::Relaxed);
    if n >= APP_REQUESTS_LOG_MAX {
        return;
    }
    let words: Vec<String> = (0..4)
        .map(|i| read_u64_safe(req + i * 8).map_or_else(|| "?".to_owned(), |w| format!("{w:016x}")))
        .collect();
    crate::diag_log::log(
        "app_request",
        &format!("n={n} app=0x{app_hash:08x} req=[{}]", words.join(" ")),
    );
}

extern "C" fn on_dispatch_app_transition(regs: *mut HookRegs, _user: usize) {
    americasm_hook::ffi_guard("asi::on_dispatch_app_transition", (), || {
        if crate::runtime::is_detaching() || regs.is_null() {
            return;
        }
        // SAFETY: `regs` is a valid 16-byte aligned `HookRegs` frame constructed by `americasm_hook`.
        let r = unsafe { &mut *regs };
        let req = r.rdx as usize;
        if req < MIN_USER_ADDR {
            return;
        }
        let Some(app_hash) = read_u32_safe(req + 8) else {
            return;
        };
        log_app_request(app_hash, req);
        if !WORLD_READY.load(Ordering::Relaxed) || !HIDE_SP_TABS.load(Ordering::Relaxed) {
            return;
        }
        if is_blocked_pause_app(app_hash) {
            // Zero `req + 0x08` so `DispatchAppTransition` misses the sorted UIApp registry
            // binary search and returns `0` cleanly without opening SP-only Pause Menu apps.
            if write_u32_safe(req + 8, 0) {
                let n = APPS_BLOCKED.fetch_add(1, Ordering::Relaxed);
                if n < BLOCKED_APPS_LOG_MAX {
                    crate::diag_log::log("pause_app_blocked", &format!("app=0x{app_hash:08x}"));
                }
            }
        }
    });
}

extern "C" fn on_pause_update_flags_before(regs: *mut HookRegs, _user: usize) {
    americasm_hook::ffi_guard("asi::on_pause_update_flags_before", (), || {
        if crate::runtime::is_detaching() || !WORLD_READY.load(Ordering::Relaxed) || regs.is_null()
        {
            PAUSE_UPDATE_INNER.with(|c| c.set(0));
            return;
        }
        // SAFETY: `regs` is our valid `HookRegs` frame.
        let r = unsafe { &*regs };
        PAUSE_UPDATE_INNER.with(|c| c.set(r.rcx as usize));
    });
}

extern "C" fn on_pause_update_flags_after(_regs: *mut HookRegs, _user: usize) {
    americasm_hook::ffi_guard("asi::on_pause_update_flags_after", (), || {
        let inner = PAUSE_UPDATE_INNER.with(|c| c.replace(0));
        if crate::runtime::is_detaching() || !WORLD_READY.load(Ordering::Relaxed) {
            return;
        }
        let hide_tabs = HIDE_SP_TABS.load(Ordering::Relaxed);
        let hide_rails = HIDE_FILTER_RAIL.load(Ordering::Relaxed);
        if !hide_tabs && !hide_rails {
            return;
        }
        let base = TITLE_BASE.load(Ordering::Acquire);
        if base == 0 {
            return;
        }

        if hide_tabs && inner >= MIN_USER_ADDR {
            // Clear SP-only `CPauseMenuApp` story/photo flags while keeping `MapAvailable = 1`.
            let _ = write_u8_safe(inner + 0x89, 0); // PhotoModeAvailable
            let _ = write_u8_safe(inner + 0x8a, 0); // Story-only flag
        }
        if hide_rails {
            clear_map_filter_state(base);
        }

        if !is_pause_or_map_ui_context(base) {
            return;
        }

        // SAFETY: executing on the game's UI thread inside `CPauseMenuApp::UpdateFlags`.
        unsafe { sweep_if_due(base, hide_tabs, hide_rails) };
    });
}

/// Sweeps at most every `PAUSE_UI_SWEEP_INTERVAL` on this thread.
///
/// # Safety
/// Game main thread, with the pause menu or map on screen.
unsafe fn sweep_if_due(base: usize, hide_tabs: bool, hide_rails: bool) {
    let now = Instant::now();
    let should_sweep = LAST_PAUSE_UI_SWEEP.with(|c| {
        if c.get()
            .is_none_or(|last| now.duration_since(last) >= PAUSE_UI_SWEEP_INTERVAL)
        {
            c.set(Some(now));
            true
        } else {
            false
        }
    });
    if should_sweep {
        unsafe { sweep_pause_menu_ui(base, hide_tabs, hide_rails) };
    }
}

/// Hides the story tabs from the script tick as well: the pause flag update hooked above runs as
/// the pause menu opens, before the map scene and its top bar exist, so it never saw them.
/// Tabs only; the map filter rail is left to the hook.
pub fn sweep_from_tick() {
    if crate::runtime::is_detaching()
        || !WORLD_READY.load(Ordering::Relaxed)
        || !HIDE_SP_TABS.load(Ordering::Relaxed)
    {
        return;
    }
    let base = TITLE_BASE.load(Ordering::Acquire);
    if base == 0 || !is_pause_or_map_ui_context(base) {
        return;
    }
    // SAFETY: the script tick runs on the game's main thread, as the UI update does.
    unsafe { sweep_if_due(base, true, false) };
}

extern "C" fn on_current_tab_hash_before(regs: *mut HookRegs, _user: usize) {
    americasm_hook::ffi_guard("asi::on_current_tab_hash_before", (), || {
        CURRENT_TAB_HASH_OUT.with(|c| c.set(0));
        if crate::runtime::is_detaching()
            || !WORLD_READY.load(Ordering::Relaxed)
            || !HIDE_SP_TABS.load(Ordering::Relaxed)
            || regs.is_null()
        {
            return;
        }
        let base = TITLE_BASE.load(Ordering::Acquire);
        if !is_pause_or_map_ui_context(base) {
            return;
        }
        // SAFETY: `regs` is our valid `HookRegs` frame.
        let r = unsafe { &*regs };
        let orient = (r.rcx & 0xff) as u8;
        let hash_out = r.rdx as usize;
        if (orient == 0 || orient == 1) && hash_out >= MIN_USER_ADDR {
            CURRENT_TAB_HASH_OUT.with(|c| c.set(hash_out));
        }
    });
}

extern "C" fn on_current_tab_hash_after(_regs: *mut HookRegs, _user: usize) {
    americasm_hook::ffi_guard("asi::on_current_tab_hash_after", (), || {
        let hash_out = CURRENT_TAB_HASH_OUT.with(|c| c.replace(0));
        if hash_out >= MIN_USER_ADDR && !crate::runtime::is_detaching() {
            // Overwrite the returned input-event hash with `0` so `ev->CheckInput(ev, &0)` returns
            // false and LB/RB stay cleanly locked on `MAP`.
            let _ = write_u32_safe(hash_out, 0);
        }
    });
}

extern "C" fn on_filter_focus_on_msg(regs: *mut HookRegs, _user: usize) {
    americasm_hook::ffi_guard("asi::on_filter_focus_on_msg", (), || {
        if crate::runtime::is_detaching()
            || !WORLD_READY.load(Ordering::Relaxed)
            || !HIDE_FILTER_RAIL.load(Ordering::Relaxed)
            || regs.is_null()
        {
            return;
        }
        let base = TITLE_BASE.load(Ordering::Acquire);
        if !is_pause_or_map_ui_context(base) {
            return;
        }
        // SAFETY: `regs` is our valid `HookRegs` frame.
        let r = unsafe { &*regs };
        let self_ptr = r.rcx as usize;
        if self_ptr >= MIN_USER_ADDR
            && let Some(owner_ref) = read_u64_safe(self_ptr + 0x30)
                .map(|p| p as usize)
                .filter(|&p| p >= MIN_USER_ADDR)
            && let Some(owner) = read_u64_safe(owner_ref + 0x10)
                .map(|p| p as usize)
                .filter(|&p| p >= MIN_USER_ADDR)
        {
            // SAFETY: executing on UI thread; disabling `owner` clears `[owner + 0x153]` so
            // `FilterFocus::OnMessage` bails cleanly without activating hovered map filters.
            unsafe {
                engine_fwui_set_enabled(base, owner as u64, false);
                engine_fwui_set_visible(base, owner as u64, false);
            }
        }
        clear_map_filter_state(base);
    });
}

// ---------------------------------------------------------------------------
// Live UI-thread `fwuiScene` walker & `CUIAppManager` helpers
// ---------------------------------------------------------------------------

fn clear_map_filter_state(base: usize) {
    let map_mgr_rva = RVA_G_MAP_MGR.load(Ordering::Acquire);
    if map_mgr_rva == 0 {
        return;
    }
    if let Some(map_mgr) = read_u64_safe(base + map_mgr_rva)
        .map(|p| p as usize)
        .filter(|&p| p >= MIN_USER_ADDR)
    {
        let _ = write_u32_safe(map_mgr + 0x4c0, 0);
    }
}

/// The UI app object registered under `app_hash` in the HUD app table.
pub fn ui_app_object(base: usize, app_hash: u32) -> Option<usize> {
    let hud_rva = RVA_G_UI_HUD_MGR.load(Ordering::Acquire);
    if hud_rva == 0 {
        return None;
    }
    let mgr = read_u64_safe(base + hud_rva)
        .map(|p| p as usize)
        .filter(|&p| p >= MIN_USER_ADDR)?;
    let entries = read_u64_safe(mgr + 0x20)
        .map(|p| p as usize)
        .filter(|&p| p >= MIN_USER_ADDR)?;
    let count = usize::from(read_u16_safe(mgr + 0x28).unwrap_or(0)).min(256);
    if count == 0 {
        return None;
    }
    let mut lo = 0usize;
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let entry_addr = entries + mid * 16;
        let key = read_u32_safe(entry_addr)?;
        match key.cmp(&app_hash) {
            std::cmp::Ordering::Equal => {
                return read_u64_safe(entry_addr + 8)
                    .map(|p| p as usize)
                    .filter(|&p| p >= MIN_USER_ADDR);
            }
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
        }
    }
    None
}

fn ui_app_state(base: usize, app_hash: u32) -> Option<u8> {
    read_u8_safe(ui_app_object(base, app_hash)? + UI_APP_STATE_OFF)
}

/// The app's current screen hash (`[app+0x68]+0x148`; `+0x140` holds its default), e.g. `idle`,
/// 0 when it has no screen.
pub fn ui_app_screen_hash(base: usize, app_hash: u32) -> Option<u32> {
    let app = ui_app_object(base, app_hash)?;
    let screens = read_u64_safe(app + 0x68)
        .map(|p| p as usize)
        .filter(|&p| p >= MIN_USER_ADDR)?;
    read_u32_safe(screens + 0x148)
}

#[inline]
fn is_ui_app_active(base: usize, app_hash: u32) -> bool {
    ui_app_state(base, app_hash) == Some(UI_APP_STATE_ACTIVE)
}

#[inline]
/// Whether the game's pause menu, its map or its settings are on screen. In MP the game keeps
/// running under them, so its own pause flags stay off; our overlay uses this to step aside.
pub fn pause_menu_visible(base: usize) -> bool {
    is_pause_or_map_ui_context(base) || is_ui_app_active(base, UI_APP_SETTINGS_MENU)
}

/// `map_mgr + 0x4BC`: handle (`CBlip + 0x140`) of the blip the pause map cursor rests on, `0`
/// when none (live read 2026-12-12: set while the ring sits on a blip, cleared off it).
const MAP_MGR_HOVERED_BLIP_HANDLE: usize = 0x4bc;
/// `fwPool<CBlip>` slot stride; a blip handle's slot index is `handle >> 8`.
const BLIP_SLOT_STRIDE: usize = 0x150;
/// `CBlip + 0xD0`: the blip's world `x, y` (the player's arrow follows the player).
const BLIP_WORLD_POS_OFF: usize = 0xd0;
const BLIP_HANDLE_OFF: usize = 0x140;
/// How far (metres, on the map plane) a hovered blip may sit from the local player and still be
/// the player's own arrow.
const OWN_ARROW_RADIUS_M: f32 = 3.0;

/// Whether the pause map is open with its cursor on the local player's own arrow: the hovered
/// blip (`map_mgr + 0x4BC`) is a live blip standing where the local player stands.
/// `blip_pool_global` is the address of the `g_BlipPool` pointer.
pub fn map_hovers_own_arrow(base: usize, blip_pool_global: usize, local_pos: [f32; 3]) -> bool {
    if base == 0 || !is_ui_app_active(base, UI_APP_MAP) {
        return false;
    }
    let map_mgr_rva = RVA_G_MAP_MGR.load(Ordering::Acquire);
    if map_mgr_rva == 0 {
        return false;
    }
    let Some(map_mgr) = read_u64_safe(base + map_mgr_rva)
        .map(|p| p as usize)
        .filter(|&p| p >= MIN_USER_ADDR)
    else {
        return false;
    };
    let handle = read_u32_safe(map_mgr + MAP_MGR_HOVERED_BLIP_HANDLE).unwrap_or(0);
    if handle == 0 {
        return false;
    }
    let untag = |p: u64| (p & !0x0f) as usize;
    let Some(pool) = read_u64_safe(blip_pool_global)
        .map(untag)
        .filter(|&p| p >= MIN_USER_ADDR)
    else {
        return false;
    };
    let storage = read_u64_safe(pool).map(untag).unwrap_or(0);
    let stride = read_u32_safe(pool + 0x08).unwrap_or(0) as usize;
    let cap = read_u32_safe(pool + 0x0c).unwrap_or(0) as usize;
    let idx = (handle >> 8) as usize;
    if storage < MIN_USER_ADDR || stride != BLIP_SLOT_STRIDE || idx >= cap.min(8192) {
        return false;
    }
    let blip = storage + idx * BLIP_SLOT_STRIDE;
    if read_u32_safe(blip + BLIP_HANDLE_OFF) != Some(handle) {
        return false;
    }
    let (Some(x), Some(y)) = (
        read_u32_safe(blip + BLIP_WORLD_POS_OFF).map(f32::from_bits),
        read_u32_safe(blip + BLIP_WORLD_POS_OFF + 4).map(f32::from_bits),
    ) else {
        return false;
    };
    own_arrow_at([x, y], local_pos)
}

/// Whether a blip at map position `blip_xy` is the local player's own arrow (`local_pos`).
pub fn own_arrow_at(blip_xy: [f32; 2], local_pos: [f32; 3]) -> bool {
    let (dx, dy) = (blip_xy[0] - local_pos[0], blip_xy[1] - local_pos[1]);
    let d2 = dx * dx + dy * dy;
    d2.is_finite() && d2 <= OWN_ARROW_RADIUS_M * OWN_ARROW_RADIUS_M
}

fn is_pause_or_map_ui_context(base: usize) -> bool {
    base != 0
        && !is_ui_app_active(base, UI_APP_SETTINGS_MENU)
        && (is_ui_app_active(base, UI_APP_PAUSE_MENU) || is_ui_app_active(base, UI_APP_MAP))
}

unsafe fn sweep_pause_menu_ui(base: usize, hide_tabs: bool, hide_rails: bool) {
    let scene_mgr_rva = RVA_G_FWUI_SCENE_MGR.load(Ordering::Acquire);
    if scene_mgr_rva == 0 {
        return;
    }
    let Some(scene_mgr) = read_u64_safe(base + scene_mgr_rva)
        .map(|p| p as usize)
        .filter(|&p| p >= MIN_USER_ADDR)
    else {
        return;
    };
    let group_count = (read_u32_safe(scene_mgr + 0x08).unwrap_or(0) as usize).min(256);
    let Some(groups) = read_u64_safe(scene_mgr + 0x10)
        .map(|p| p as usize)
        .filter(|&p| p >= MIN_USER_ADDR)
    else {
        return;
    };
    if group_count == 0 {
        return;
    }

    let vt = PauseUiVtables {
        fwui_text: RVA_VT_FWUI_TEXT.load(Ordering::Acquire) as u64,
        map_ui_obj: RVA_VT_MAP_UI_OBJ.load(Ordering::Acquire) as u64,
        pause_map_ui_obj: RVA_VT_PAUSE_MAP_UI_OBJ.load(Ordering::Acquire) as u64,
        current_tab: RVA_VT_CURRENT_TAB.load(Ordering::Acquire) as u64,
        filter_focus: RVA_VT_FILTER_FOCUS.load(Ordering::Acquire) as u64,
        fwui_list: RVA_VT_FWUI_LIST.load(Ordering::Acquire) as u64,
    };

    let mut hidden_tabs = 0u64;
    let mut hidden_rails = 0u64;

    for g in 0..group_count {
        let grp = groups + g * 0x110;
        if !is_readable_range(grp, 16) {
            break;
        }
        // SAFETY: verified 16-byte control header is committed & readable.
        let ctrl = unsafe { std::slice::from_raw_parts(grp as *const u8, 16) };
        for (s, &cbyte) in ctrl.iter().enumerate() {
            if (cbyte & 0x80) != 0 {
                continue;
            }
            let entry = grp + 0x10 + s * 0x10;
            let Some(scene_ptr) = read_u64_safe(entry + 8)
                .map(|p| p as usize)
                .filter(|&p| p >= MIN_USER_ADDR)
            else {
                continue;
            };
            let root_obj = (scene_ptr + 0x18) as u64;

            let mut nodes: Vec<FwuiNodeSnapshot> = Vec::with_capacity(128);
            let mut queue: VecDeque<(u64, usize)> = VecDeque::new();
            let mut seen: HashSet<u64> = HashSet::new();
            queue.push_back((root_obj, 0));
            seen.insert(root_obj);

            while let Some((obj, depth)) = queue.pop_front() {
                if nodes.len() >= MAX_FWUI_NODES || depth > MAX_FWUI_DEPTH {
                    break;
                }
                let obj_addr = obj as usize;
                let Some(vtable) = read_u64_safe(obj_addr) else {
                    continue;
                };
                let vt_rva = vtable.wrapping_sub(base as u64);
                let parent = read_u64_safe(obj_addr + 0x70)
                    .filter(|&p| (p as usize) >= MIN_USER_ADDR)
                    .unwrap_or(0);
                let name_hash = read_u32_safe(obj_addr + 0x134).unwrap_or(0);
                let text = if vt_rva == vt.fwui_text {
                    read_u64_safe(obj_addr + 0x160).and_then(|p| read_cstr_safe(p as usize))
                } else {
                    None
                };

                let mut behaviors = Vec::new();
                let mut horiz_tab_buttons = Vec::new();
                for (beh, bvt) in read_obj_behaviors(base, obj_addr) {
                    let orient = if bvt == vt.current_tab {
                        read_u8_safe(beh + 0x2d1)
                    } else {
                        None
                    };
                    if bvt == vt.current_tab && orient == Some(0) {
                        let btn_count = read_u32_safe(beh + 0x2c4).unwrap_or(0).min(16);
                        for idx in 0..btn_count {
                            if let Some(btn) =
                                unsafe { engine_current_tab_get_button(base, beh as u64, idx) }
                            {
                                horiz_tab_buttons.push(btn);
                            }
                        }
                    }
                    behaviors.push((bvt, orient));
                }

                nodes.push(FwuiNodeSnapshot {
                    ptr: obj,
                    parent,
                    vt_rva,
                    name_hash,
                    text,
                    behaviors,
                    horiz_tab_buttons,
                });

                if depth < MAX_FWUI_DEPTH
                    && let Some(cont) = unsafe { engine_fwui_cast_to_container(base, obj) }
                {
                    let cont_addr = cont as usize;
                    let ccount = (read_u32_safe(cont_addr + 0x16c).unwrap_or(0) as usize).min(256);
                    if ccount > 0
                        && let Some(carr) = read_u64_safe(cont_addr + 0x170)
                            .map(|p| p as usize)
                            .filter(|&p| p >= MIN_USER_ADDR)
                    {
                        for ci in 0..ccount {
                            if let Some(child) = read_u64_safe(carr + ci * 8)
                                .filter(|&p| (p as usize) >= MIN_USER_ADDR)
                                && seen.insert(child)
                            {
                                queue.push_back((child, depth + 1));
                            }
                        }
                    }
                }
            }

            let plan = plan_pause_scene_hides(root_obj, &nodes, vt, hide_tabs, hide_rails);
            log_sweep_once(&nodes, plan.tab_targets.len(), plan.rail_targets.len());
            for target in plan.tab_targets {
                let was_vis = read_u8_safe(target as usize + 0x154).unwrap_or(0) != 0;
                unsafe {
                    engine_fwui_set_enabled(base, target, false);
                    engine_fwui_set_visible(base, target, false);
                }
                if was_vis {
                    hidden_tabs += 1;
                }
            }
            for rail in plan.rail_targets {
                let was_vis = read_u8_safe(rail as usize + 0x154).unwrap_or(0) != 0;
                unsafe {
                    engine_fwui_set_enabled(base, rail, false);
                    engine_fwui_set_visible(base, rail, false);
                }
                if was_vis {
                    hidden_rails += 1;
                }
            }
        }
    }

    if hidden_tabs > 0 {
        PAUSE_TABS_HIDDEN.fetch_add(hidden_tabs, Ordering::Relaxed);
    }
    if hidden_rails > 0 {
        MAP_RAILS_HIDDEN.fetch_add(hidden_rails, Ordering::Relaxed);
    }
}

/// How many pause sweeps are logged with the labels they saw (diagnostics).
const SWEEP_LOG_MAX: u32 = 6;
static SWEEPS_LOGGED: AtomicU32 = AtomicU32::new(0);
const TOP_BAR_SWEEP_LOG_MAX: u32 = 12;
static TOP_BAR_SWEEPS_LOGGED: AtomicU32 = AtomicU32::new(0);

/// Logs the first few sweeps: node count, the labels seen and how many tabs and rails are hidden.
fn log_sweep_once(nodes: &[FwuiNodeSnapshot], tabs: usize, rails: usize) {
    // Scenes with the top bar (the LB / RB glyphs around the tabs) get their own, larger budget:
    // they are the ones whose tabs should be hidden.
    let top_bar: Vec<String> = nodes
        .iter()
        .filter(|n| n.name_hash == TOP_BAR_LB_HASH || n.name_hash == TOP_BAR_RB_HASH)
        .map(|n| format!("{:08x}@{:x}", n.name_hash, n.ptr))
        .collect();
    if !top_bar.is_empty() {
        if TOP_BAR_SWEEPS_LOGGED.fetch_add(1, Ordering::Relaxed) < TOP_BAR_SWEEP_LOG_MAX {
            crate::diag_log::log(
                "pause_sweep_top_bar",
                &format!(
                    "nodes={} tabs={tabs} rails={rails} glyphs={top_bar:?}",
                    nodes.len()
                ),
            );
        }
        return;
    }
    if SWEEPS_LOGGED.fetch_add(1, Ordering::Relaxed) >= SWEEP_LOG_MAX {
        return;
    }
    let labels: Vec<&str> = nodes
        .iter()
        .filter_map(|n| n.text.as_deref())
        .filter(|t| !t.trim().is_empty())
        .take(40)
        .collect();
    crate::diag_log::log(
        "pause_sweep",
        &format!(
            "nodes={} tabs={tabs} rails={rails} labels={labels:?}",
            nodes.len()
        ),
    );
}

#[inline]
unsafe fn engine_fwui_set_visible(base: usize, obj: u64, visible: bool) {
    let rva = RVA_FWUI_SET_VISIBLE.load(Ordering::Acquire);
    if rva == 0 || (obj as usize) < MIN_USER_ADDR {
        return;
    }
    if read_u8_safe(obj as usize + 0x154) == Some(u8::from(visible)) {
        return;
    }
    type SetVisFn = unsafe extern "C" fn(*mut u8, u8);
    // SAFETY: AOB-verified `fwuiObject::SetVisible`, invoked on the UI thread.
    let f: SetVisFn = unsafe { std::mem::transmute(base + rva) };
    unsafe { f(obj as *mut u8, u8::from(visible)) };
}

#[inline]
unsafe fn engine_fwui_set_enabled(base: usize, obj: u64, enabled: bool) {
    let rva = RVA_FWUI_SET_ENABLED.load(Ordering::Acquire);
    if rva == 0 || (obj as usize) < MIN_USER_ADDR {
        return;
    }
    if read_u8_safe(obj as usize + 0x153) == Some(u8::from(enabled)) {
        return;
    }
    type SetEnFn = unsafe extern "C" fn(*mut u8, u8);
    // SAFETY: AOB-verified `fwuiObject::SetEnabled`, invoked on the UI thread.
    let f: SetEnFn = unsafe { std::mem::transmute(base + rva) };
    unsafe { f(obj as *mut u8, u8::from(enabled)) };
}

#[inline]
unsafe fn engine_fwui_cast_to_container(base: usize, obj: u64) -> Option<u64> {
    let rva = RVA_FWUI_CAST_TO_CONTAINER.load(Ordering::Acquire);
    if rva == 0 || (obj as usize) < MIN_USER_ADDR {
        return None;
    }
    type CastFn = unsafe extern "C" fn(*mut u8) -> u64;
    // SAFETY: AOB-verified `fwuiObject::CastToContainer`, invoked on the UI thread.
    let f: CastFn = unsafe { std::mem::transmute(base + rva) };
    let res = unsafe { f(obj as *mut u8) };
    ((res as usize) >= MIN_USER_ADDR).then_some(res)
}

#[inline]
unsafe fn engine_current_tab_get_button(base: usize, ct: u64, idx: u32) -> Option<u64> {
    let rva = RVA_CURRENT_TAB_GET_BUTTON.load(Ordering::Acquire);
    if rva == 0 || (ct as usize) < MIN_USER_ADDR {
        return None;
    }
    let count = read_u32_safe(ct as usize + 0x2c4)?;
    if idx >= count {
        return None;
    }
    let entries = read_u64_safe(ct as usize + 0x2c8).filter(|&p| (p as usize) >= MIN_USER_ADDR)?;
    type GetBtnFn = unsafe extern "C" fn(u32, *const u8, u32) -> u64;
    // SAFETY: AOB-verified `CurrentTab::GetTabButtonAt`, 3-arg ABI `(count, entries, idx)`.
    let f: GetBtnFn = unsafe { std::mem::transmute(base + rva) };
    let res = unsafe { f(count, entries as *const u8, idx) };
    ((res as usize) >= MIN_USER_ADDR).then_some(res)
}

fn read_obj_behaviors(base: usize, obj: usize) -> Vec<(usize, u64)> {
    let mut out = Vec::new();
    let Some(blist) = read_u64_safe(obj + 0x78)
        .map(|p| p as usize)
        .filter(|&p| p >= MIN_USER_ADDR)
    else {
        return out;
    };
    let Some(data) = read_u64_safe(blist)
        .map(|p| p as usize)
        .filter(|&p| p >= MIN_USER_ADDR)
    else {
        return out;
    };
    let count = usize::from(read_u16_safe(blist + 0x08).unwrap_or(0)).min(32);
    for i in 0..count {
        if let Some(beh) = read_u64_safe(data + i * 8)
            .map(|p| p as usize)
            .filter(|&p| p >= MIN_USER_ADDR)
            && let Some(vt) = read_u64_safe(beh)
        {
            out.push((beh, vt.wrapping_sub(base as u64)));
        }
    }
    out
}

fn read_cstr_safe(ptr: usize) -> Option<String> {
    if ptr < MIN_USER_ADDR {
        return None;
    }
    let mut out = Vec::with_capacity(32);
    for i in 0..96 {
        let b = read_u8_safe(ptr + i)?;
        if b == 0 {
            break;
        }
        out.push(b);
    }
    if out.is_empty() {
        return None;
    }
    String::from_utf8(out).ok()
}

fn read_u8_safe(addr: usize) -> Option<u8> {
    if !is_readable_range(addr, 1) {
        return None;
    }
    // SAFETY: verified 1 byte committed & readable.
    Some(unsafe { *(addr as *const u8) })
}

fn read_u16_safe(addr: usize) -> Option<u16> {
    if !is_readable_range(addr, 2) {
        return None;
    }
    // SAFETY: verified 2 bytes committed & readable.
    Some(unsafe { std::ptr::read_unaligned(addr as *const u16) })
}

fn read_u32_safe(addr: usize) -> Option<u32> {
    if !is_readable_range(addr, 4) {
        return None;
    }
    // SAFETY: verified 4 bytes committed & readable.
    Some(unsafe { std::ptr::read_unaligned(addr as *const u32) })
}

fn read_u64_safe(addr: usize) -> Option<u64> {
    if !is_readable_range(addr, 8) {
        return None;
    }
    // SAFETY: verified 8 bytes committed & readable.
    Some(unsafe { std::ptr::read_unaligned(addr as *const u64) })
}

fn write_u8_safe(addr: usize, val: u8) -> bool {
    if !is_writable_range(addr, 1) {
        return false;
    }
    // SAFETY: verified 1 byte committed & writable.
    unsafe {
        *(addr as *mut u8) = val;
    }
    true
}

fn write_u32_safe(addr: usize, val: u32) -> bool {
    if !is_writable_range(addr, 4) {
        return false;
    }
    // SAFETY: verified 4 bytes committed & writable.
    unsafe {
        std::ptr::write_unaligned(addr as *mut u32, val);
    }
    true
}

#[cfg(test)]
mod top_bar_tests {
    use super::*;

    fn node(ptr: u64, parent: u64, name_hash: u32) -> FwuiNodeSnapshot {
        FwuiNodeSnapshot {
            ptr,
            parent,
            vt_rva: 0x100,
            name_hash,
            text: None,
            behaviors: vec![],
            horiz_tab_buttons: vec![],
        }
    }

    #[test]
    fn hides_story_tabs_and_glyphs_but_keeps_map() {
        let vt = PauseUiVtables {
            fwui_text: 1,
            map_ui_obj: 2,
            pause_map_ui_obj: 3,
            current_tab: 4,
            filter_focus: 5,
            fwui_list: 6,
        };
        let nodes = vec![
            node(0x10, 0, 1),
            node(0x20, 0x10, 0xd2a7_c3ca),
            node(0x30, 0x10, 0xd156_a1b4),
            node(0x40, 0x10, 0xa31a_ca91),
            node(0x50, 0x10, 0xe3d2_ac98),
            node(0x60, 0x10, TOP_BAR_LB_HASH),
            node(0x70, 0x10, 0xa5ba_02cd),
            node(0x80, 0x10, TOP_BAR_RB_HASH),
            node(0x90, 0x10, 0x1897_91ba),
        ];
        let plan = plan_pause_scene_hides(0x10, &nodes, vt, true, true);
        assert_eq!(
            plan.tab_targets,
            vec![0x20, 0x40, 0x50, 0x60, 0x70, 0x80, 0x90]
        );
        assert!(plan.rail_targets.is_empty());
        let off = plan_pause_scene_hides(0x10, &nodes, vt, false, true);
        assert!(!off.tab_targets.contains(&0x20));
    }
}
