//! 3-layer host-agnostic PE title discovery:
//! - Layer 1: Explicit host export `cta_mp_attach(base, size)`
//! - Layer 2: PEB / `EnumProcessModules` + `GetModuleInformation` scan (`SizeOfImage > 64 MiB`)
//! - Layer 3: VAD `VirtualQuery` scan for manually-mapped `MZ`/`PE` images (`> 64 MiB`)

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use americasm_aob::{Pattern, extract_call_rel32, extract_rip_rel32};
use americasm_proto::DEFAULT_PUBLIC_MASTERLIST_URL;

/// Default filename for runtime AOB signature profiles placed beside `americasm.asi`.
pub const SIGNATURES_TOML_FILENAME: &str = "americasm-signatures.toml";

/// Legacy filename fallback supported so existing deployments keep working.
pub const LEGACY_SIGNATURES_TOML_FILENAME: &str = "cta-signatures.toml";

/// Maximum accepted byte size for an external signature profile file (prevents OOM).
pub const MAX_SIGNATURES_TOML_BYTES: usize = 256 * 1024;

/// Returns the default masterlist URL for standalone `americasm.asi`, honoring an optional
/// `AMERICASM_MASTERLIST_URL` (or legacy `CTA_MASTERLIST_URL`) override and defaulting to
/// [`DEFAULT_PUBLIC_MASTERLIST_URL`].
pub fn default_masterlist_url() -> String {
    let env_override = std::env::var("AMERICASM_MASTERLIST_URL")
        .ok()
        .or_else(|| std::env::var("CTA_MASTERLIST_URL").ok());
    default_masterlist_url_with_env(env_override.as_deref())
}

/// Pure testable helper for [`default_masterlist_url`].
pub fn default_masterlist_url_with_env(env_override: Option<&str>) -> String {
    if let Some(raw) = env_override {
        let trimmed = raw.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    DEFAULT_PUBLIC_MASTERLIST_URL.to_owned()
}

/// Minimum virtual image size to classify a mapped PE module as a host title image.
pub const MIN_TITLE_IMAGE_SIZE: usize = 64 * 1024 * 1024;

/// Which discovery layer located the title image.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum DiscoverySource {
    HostExport,
    PebModuleScan,
    VadManualMap,
}

impl DiscoverySource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HostExport => "host_export",
            Self::PebModuleScan => "peb_module_scan",
            Self::VadManualMap => "vad_manual_map",
        }
    }
}

/// Parsed in-memory PE64 header metadata for a mapped module.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MappedPeInfo {
    pub size_of_image: usize,
    pub text_rva: usize,
    pub text_virtual_size: usize,
}

/// All 13 core host RVAs resolved dynamically from `americasm-signatures.toml`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ResolvedHostCore {
    pub script_tick_call_site: usize,
    pub scr_create_thread: usize,
    pub create_ped: usize,
    pub ped_creation_params_ctor: usize,
    pub create_player: usize,
    pub create_vehicle: usize,
    pub veh_creation_params_ctor: usize,
    pub ped_teleport: usize,
    pub g_blip_pool: usize,
    pub local_player: usize,
    pub ped_pool: usize,
    pub veh_pool: usize,
    pub sm_threads: usize,
}

/// All 17 Pause Menu & Map Filter Rail RVAs resolved dynamically from `americasm-signatures.toml`.
/// Optional/non-fatal so core MP keeps working even if a future host build alters UI internals.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ResolvedPauseUi {
    pub dispatch_app_transition: usize,
    pub pause_update_flags_site: usize,
    pub current_tab_hash_site: usize,
    pub filter_focus_on_msg: usize,
    pub fwui_set_visible: usize,
    pub fwui_set_enabled: usize,
    pub fwui_cast_to_container: usize,
    pub current_tab_get_button: usize,
    pub g_fwui_scene_manager: usize,
    pub g_ui_hud_mgr: usize,
    pub g_map_mgr: usize,
    pub vtable_fwui_text: usize,
    pub vtable_map_ui_obj: usize,
    pub vtable_pause_map_ui_obj: usize,
    pub vtable_current_tab: usize,
    pub vtable_filter_focus: usize,
    pub vtable_fwui_list: usize,
}

impl ResolvedPauseUi {
    /// Resolves Pause UI symbols from a resolved `americasm-signatures.toml` symbol map.
    pub fn from_symbol_map(map: &HashMap<String, usize>) -> Option<Self> {
        let get = |names: &[&str]| names.iter().find_map(|&n| map.get(n).copied());
        Some(Self {
            dispatch_app_transition: get(&[
                "ui_dispatch_transition",
                "CUIAppManager::DispatchAppTransition",
            ])?,
            pause_update_flags_site: get(&[
                "pause_menu_update_flags_site",
                "CPauseMenuApp::UpdateFlagsCallSite",
            ])?,
            current_tab_hash_site: get(&[
                "tab_input_hash_site",
                "CurrentTab::OnInputHashCallSite",
            ])?,
            filter_focus_on_msg: get(&["filter_focus_on_message", "FilterFocus::OnMessage"])?,
            fwui_set_visible: get(&["ui_object_set_visible", "fwuiObject::SetVisible"])?,
            fwui_set_enabled: get(&["ui_object_set_enabled", "fwuiObject::SetEnabled"])?,
            fwui_cast_to_container: get(&[
                "ui_object_cast_container",
                "fwuiObject::CastToContainer",
            ])?,
            current_tab_get_button: get(&["tab_get_button_at", "CurrentTab::GetTabButtonAt"])?,
            g_fwui_scene_manager: get(&["ui_scene_manager", "g_FwuiSceneManager"])?,
            g_ui_hud_mgr: get(&["ui_hud_manager", "g_UIHudMgr"])?,
            g_map_mgr: get(&["map_manager", "g_MapMgr"])?,
            vtable_fwui_text: get(&["vtable_ui_text", "vtable_fwuiText"])?,
            vtable_map_ui_obj: get(&["vtable_map_ui_object", "vtable_CMapUIObject"])?,
            vtable_pause_map_ui_obj: get(&[
                "vtable_pause_map_ui_object",
                "vtable_CPauseMapUIObject",
            ])?,
            vtable_current_tab: get(&["vtable_current_tab", "vtable_CurrentTab"])?,
            vtable_filter_focus: get(&["vtable_filter_focus", "vtable_FilterFocus"])?,
            vtable_fwui_list: get(&["vtable_ui_list", "vtable_fwuiList"])?,
        })
    }
}

/// All 26 standalone remote-ped, remote-vehicle 6-DOF, and clock/weather sync RVAs
/// resolved dynamically from `americasm-signatures.toml`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ResolvedWorldSync {
    pub get_base_model_info_from_hash: usize,
    pub gen_default_ped_variation: usize,
    pub stream_push_prio: usize,
    pub stream_pop_prio: usize,
    pub ped_model_req_async: usize,
    pub ped_model_req_is_loaded: usize,
    pub ped_model_req_resolve_var12: usize,
    pub ped_model_req_release: usize,
    pub ped_post_create: usize,
    pub ped_destroy_wrapper: usize,
    pub entity_set_position: usize,
    pub ped_set_heading: usize,
    pub request_vehicle_model: usize,
    pub have_assets_loaded: usize,
    pub veh_post_create_finalize: usize,
    pub game_world_queue_add: usize,
    pub veh_destroy: usize,
    pub veh_set_position: usize,
    pub veh_set_matrix: usize,
    pub clock_set_time: usize,
    pub weather_find_index: usize,
    pub weather_force_now: usize,
    pub weather_set_over_time: usize,
    pub g_clock_datetime: usize,
    pub g_clock_script_paused: usize,
    pub g_weather: usize,
}

/// Optional extended AOB-resolved symbols loaded dynamically from `americasm-signatures.toml`
/// (punchable remote ped config flags, event-group AI suppression, Priority 0/1 hit-reaction
/// yield, and 100% Map FOW reveal). Zero hardcoded RVAs: every field is `Option<usize>` and
/// activates cleanly when resolved via AOB or degrades gracefully when absent.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ResolvedExtendedSync {
    pub ped_comp_config_flags: Option<usize>,
    pub ped_comp_event_group: Option<usize>,
    pub ped_comp_intelligence: Option<usize>,
    pub set_blocking_non_temp_events: Option<usize>,
    pub flush_all_events: Option<usize>,
    pub clear_task_at_priority: Option<usize>,
    pub vtable_task_tree_ped: Option<usize>,
    pub map_fow_hide: Option<usize>,
    pub map_fow_hide_render: Option<usize>,
    // Local vehicle ECS globals (`PED_COMP_VEHICLE = 0x47`).
    pub ped_comp_stride: Option<usize>,
    pub ped_comp_map: Option<usize>,
    pub ped_comp_pools: Option<usize>,
    // Optional SP Story Purge & SP currency wallet hide hooks (all AOB-resolved, graceful when absent).
    pub fwui_set_prop_from_binding: Option<usize>,
    pub vtable_currency_converter_1: Option<usize>,
    pub vtable_currency_converter_2: Option<usize>,
    pub crim_profile_on_action_site: Option<usize>,
    pub crim_profile_add_delta_site: Option<usize>,
    pub hud_vm_get_protag_site: Option<usize>,
    pub hud_vm_crim_profile_none_ret: Option<usize>,
    pub hud_vm_map_trust_site: Option<usize>,
    pub player_switch_start_site: Option<usize>,
    pub player_switch_disabled: Option<usize>,
    pub ui_feed_process_queue_site: Option<usize>,
    pub anim_scene_script_start_site: Option<usize>,
    // Frontend / loading-screen & pause state flags (keeps `world_ready` dormant until loading finishes).
    pub ui_frontend_active: Option<usize>,
    pub user_pause: Option<usize>,
    pub menu_pause: Option<usize>,
    pub sys_pause: Option<usize>,
    // Boot Account Picker auto-confirm + intro skip (MP-only, AOB-resolved).
    pub account_picker_refresh_site: Option<usize>,
    pub fn_get_active_signed_in_user: Option<usize>,
    pub g_user_mgr: Option<usize>,
    pub fn_get_default_pad_index: Option<usize>,
    pub g_skip_to_iis: Option<usize>,
    // Native RAGE9 ped locomotion tasks & motion-data heading control (all AOB-resolved).
    pub ped_comp_motion_data: Option<usize>,
    pub task_operator_new: Option<usize>,
    pub event_operator_new: Option<usize>,
    pub event_give_ped_task_ctor: Option<usize>,
    pub ped_intel_add_event: Option<usize>,
    pub task_goto_point_ctor: Option<usize>,
    pub task_control_movement_ctor: Option<usize>,
    pub task_achieve_heading_ctor: Option<usize>,
    pub build_heading_packet: Option<usize>,
    pub motion_set_desired_heading: Option<usize>,
    // RAGE9 Script-VM native dispatch call site (AOB-resolved, panic-safe NativeInvoker).
    pub script_vm_native_dispatch_site: Option<usize>,
    // Local player model-swap sync-streaming bypass (`world_create_player` -> `0x05bafa20` call site
    // and random outfit fallback `0x0075f0e0` for generic citizens without a fixed default outfit).
    pub world_create_player_sync_req_site: Option<usize>,
    pub ped_gen_random_variation: Option<usize>,
}

impl ResolvedExtendedSync {
    /// Populates optional extended sync RVAs from a resolved `americasm-signatures.toml` symbol map.
    pub fn from_symbol_map(map: &HashMap<String, usize>) -> Self {
        let get = |names: &[&str]| names.iter().find_map(|&n| map.get(n).copied());
        Self {
            ped_comp_config_flags: get(&["ped_comp_config_flags", "GetPedConfigFlags"]),
            ped_comp_event_group: get(&["ped_comp_event_group", "GetPedEventGroup"]),
            ped_comp_intelligence: get(&[
                "ped_comp_intelligence",
                "ped_comp_intelligence_get",
                "GetPedIntelligence",
            ]),
            set_blocking_non_temp_events: get(&[
                "ped_set_blocking_non_temp_events",
                "SetBlockingOfNonTemporaryEvents",
            ]),
            flush_all_events: get(&["ped_flush_all_events", "FlushAllEvents"]),
            clear_task_at_priority: get(&[
                "task_tree_clear_at_priority",
                "task_tree_clear_priority",
                "ClearTaskAtPriority",
            ]),
            vtable_task_tree_ped: get(&["vtable_task_tree_ped", "vtable_CTaskTreePed"]),
            map_fow_hide: get(&["map_fow_hide", "g_MapFogOfWar_Hide"]),
            map_fow_hide_render: get(&["map_fow_hide_render", "g_MapFogOfWar_HideRender"]),
            ped_comp_stride: get(&["ped_comp_stride"]),
            ped_comp_map: get(&["ped_comp_map"]),
            ped_comp_pools: get(&["ped_comp_pools"]),
            fwui_set_prop_from_binding: get(&["fwui_set_prop_from_binding"]),
            vtable_currency_converter_1: get(&["vtable_currency_converter_1"]),
            vtable_currency_converter_2: get(&["vtable_currency_converter_2"]),
            crim_profile_on_action_site: get(&["crim_profile_on_action_site"]),
            crim_profile_add_delta_site: get(&["crim_profile_add_delta_site"]),
            hud_vm_get_protag_site: get(&["hud_vm_get_protag_site"]),
            hud_vm_crim_profile_none_ret: get(&["hud_vm_crim_profile_none_ret"]),
            hud_vm_map_trust_site: get(&["hud_vm_map_trust_site"]),
            player_switch_start_site: get(&["player_switch_start_site"]),
            player_switch_disabled: get(&["player_switch_disabled"]),
            ui_feed_process_queue_site: get(&["ui_feed_process_queue_site"]),
            anim_scene_script_start_site: get(&["anim_scene_script_start_site"]),
            ui_frontend_active: get(&["ui_frontend_active"]),
            user_pause: get(&["user_pause"]),
            menu_pause: get(&["menu_pause"]),
            sys_pause: get(&["sys_pause"]),
            account_picker_refresh_site: get(&["account_picker_refresh_site"]),
            fn_get_active_signed_in_user: get(&["fn_get_active_signed_in_user"]),
            g_user_mgr: get(&["g_user_mgr"]),
            fn_get_default_pad_index: get(&["fn_get_default_pad_index"]),
            g_skip_to_iis: get(&["g_skip_to_iis"]),
            ped_comp_motion_data: get(&["ped_comp_motion_data", "GetPedMotionData"]),
            task_operator_new: get(&["task_operator_new"]),
            event_operator_new: get(&["event_operator_new"]),
            event_give_ped_task_ctor: get(&["event_give_ped_task_ctor"]),
            ped_intel_add_event: get(&["ped_intel_add_event"]),
            task_goto_point_ctor: get(&["task_goto_point_ctor"]),
            task_control_movement_ctor: get(&["task_control_movement_ctor"]),
            task_achieve_heading_ctor: get(&["task_achieve_heading_ctor"]),
            build_heading_packet: get(&["build_heading_packet"]),
            motion_set_desired_heading: get(&["motion_set_desired_heading"]),
            script_vm_native_dispatch_site: get(&["script_vm_native_dispatch_site"]),
            world_create_player_sync_req_site: get(&["world_create_player_sync_req_site"]),
            ped_gen_random_variation: get(&["ped_gen_random_variation"]),
        }
    }

    /// Resolves optional extended symbols from a `americasm-signatures.toml` document against `text`.
    pub fn resolve_from_toml(toml_text: &str, text: &[u8], text_rva: usize) -> Self {
        let map = resolve_symbol_map_from_toml(toml_text, text, text_rva);
        Self::from_symbol_map(&map)
    }
}

/// Optional V2.2 combat, weapon, health, multi-passenger seat, vehicle door/damage/RGB,
/// and world-door RVAs resolved dynamically from `americasm-signatures.toml`.
///
/// Every field is `Option<usize>` (zero hardcoded RVAs) so standalone `americasm.asi` degrades
/// gracefully on any alternate build where an optional hook or engine helper is unavailable.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ResolvedCombatVehicleSync {
    // Group 2: Combat, weapons, health, and downed state.
    pub ped_comp_weapon_get: Option<usize>,
    pub ped_get_equipped_weapon_in_slot: Option<usize>,
    pub weapon_info_get: Option<usize>,
    pub item_info_get: Option<usize>,
    pub weapon_set_equipped_info: Option<usize>,
    pub weapon_ensure_unarmed: Option<usize>,
    pub unarmed_weapon_info: Option<usize>,
    pub entity_get_health: Option<usize>,
    pub entity_get_dead_threshold: Option<usize>,
    pub ped_set_health: Option<usize>,
    pub entity_set_invincible: Option<usize>,
    pub entity_clear_armor: Option<usize>,
    pub entity_add_armor: Option<usize>,
    pub entity_is_dead_or_fatal: Option<usize>,
    // Optional extended combat hooks (gracefully degraded when absent from TOML).
    pub weapon_fire_event_site: Option<usize>,
    pub ped_set_ragdoll: Option<usize>,
    // Group 3: Multi-passenger seats, vehicle doors, damage, and RGB colors.
    pub global_comp_registry: Option<usize>,
    pub veh_comp_seats_get: Option<usize>,
    pub ped_warp_into_vehicle_seat: Option<usize>,
    pub veh_set_heading: Option<usize>,
    pub veh_comp_stride: Option<usize>,
    pub veh_comp_map: Option<usize>,
    pub veh_comp_pools: Option<usize>,
    pub veh_comp_doors_get: Option<usize>,
    pub veh_door_find_by_id: Option<usize>,
    pub veh_set_door_open: Option<usize>,
    pub veh_set_door_shut: Option<usize>,
    pub veh_door_set_open_ratio: Option<usize>,
    pub veh_set_tyre_burst: Option<usize>,
    pub veh_set_window_state: Option<usize>,
    pub veh_comp_lights_get: Option<usize>,
    pub veh_comp_siren_get: Option<usize>,
    pub veh_set_light_flags_by_handle: Option<usize>,
    pub veh_set_siren_active: Option<usize>,
    pub veh_comp_damage_get: Option<usize>,
    pub veh_get_part_damage: Option<usize>,
    pub veh_part_get_health: Option<usize>,
    pub veh_get_custom_shader_effect: Option<usize>,
    pub veh_cse_apply_color: Option<usize>,
    pub veh_set_custom_rgb_color: Option<usize>,
    // Optional extended vehicle/door hooks (gracefully degraded when absent from TOML).
    pub veh_set_lights_state: Option<usize>,
    pub veh_set_siren_state: Option<usize>,
    pub veh_set_door_locked: Option<usize>,
    pub veh_set_plate_text: Option<usize>,
    pub door_system_find_by_hash: Option<usize>,
    pub door_system_set_state: Option<usize>,
}

impl ResolvedCombatVehicleSync {
    /// Populates optional V2.2 combat/vehicle RVAs from a resolved `americasm-signatures.toml` symbol map.
    pub fn from_symbol_map(map: &HashMap<String, usize>) -> Self {
        let get = |names: &[&str]| names.iter().find_map(|&n| map.get(n).copied());
        Self {
            ped_comp_weapon_get: get(&["ped_comp_weapon_get", "ped_weapon_mgr_get"]),
            ped_get_equipped_weapon_in_slot: get(&["ped_get_equipped_weapon_in_slot"]),
            weapon_info_get: get(&["weapon_info_get"]),
            item_info_get: get(&["item_info_get"]),
            weapon_set_equipped_info: get(&["weapon_set_equipped_info", "ped_select_weapon"]),
            weapon_ensure_unarmed: get(&["weapon_ensure_unarmed"]),
            unarmed_weapon_info: get(&["unarmed_weapon_info"]),
            entity_get_health: get(&["entity_get_health"]),
            entity_get_dead_threshold: get(&["entity_get_dead_threshold"]),
            ped_set_health: get(&["ped_set_health"]),
            entity_set_invincible: get(&["entity_set_invincible"]),
            entity_clear_armor: get(&["entity_clear_armor"]),
            entity_add_armor: get(&["entity_add_armor"]),
            entity_is_dead_or_fatal: get(&["entity_is_dead_or_fatal"]),
            weapon_fire_event_site: get(&["weapon_fire_event_site"]),
            ped_set_ragdoll: get(&["ped_set_ragdoll"]),
            global_comp_registry: get(&["global_comp_registry"]),
            veh_comp_seats_get: get(&["veh_comp_seats_get", "veh_seat_mgr"]),
            ped_warp_into_vehicle_seat: get(&["ped_warp_into_vehicle_seat"]),
            veh_set_heading: get(&["veh_set_heading"]),
            veh_comp_stride: get(&["veh_comp_stride"]),
            veh_comp_map: get(&["veh_comp_map"]),
            veh_comp_pools: get(&["veh_comp_pools"]),
            veh_comp_doors_get: get(&["veh_comp_doors_get"]),
            veh_door_find_by_id: get(&["veh_door_find_by_id"]),
            veh_set_door_open: get(&["veh_set_door_open"]),
            veh_set_door_shut: get(&["veh_set_door_shut"]),
            veh_door_set_open_ratio: get(&["veh_door_set_open_ratio"]),
            veh_set_tyre_burst: get(&["veh_set_tyre_burst"]),
            veh_set_window_state: get(&["veh_set_window_state"]),
            veh_comp_lights_get: get(&["veh_comp_lights_get"]),
            veh_comp_siren_get: get(&["veh_comp_siren_get"]),
            veh_set_light_flags_by_handle: get(&["veh_set_light_flags_by_handle"]),
            veh_set_siren_active: get(&["veh_set_siren_active"]),
            veh_comp_damage_get: get(&["veh_comp_damage_get"]),
            veh_get_part_damage: get(&["veh_get_part_damage"]),
            veh_part_get_health: get(&["veh_part_get_health"]),
            veh_get_custom_shader_effect: get(&["veh_get_custom_shader_effect"]),
            veh_cse_apply_color: get(&["veh_cse_apply_color"]),
            veh_set_custom_rgb_color: get(&["veh_set_custom_rgb_color", "veh_set_colors"]),
            veh_set_lights_state: get(&["veh_set_lights_state"]),
            veh_set_siren_state: get(&["veh_set_siren_state"]),
            veh_set_door_locked: get(&["veh_set_door_locked"]),
            veh_set_plate_text: get(&["veh_set_plate_text"]),
            door_system_find_by_hash: get(&["door_system_find_by_hash"]),
            door_system_set_state: get(&["door_system_set_state"]),
        }
    }

    /// Resolves optional V2.2 combat/vehicle symbols from a `americasm-signatures.toml` document against `text`.
    pub fn resolve_from_toml(toml_text: &str, text: &[u8], text_rva: usize) -> Self {
        let map = resolve_symbol_map_from_toml(toml_text, text, text_rva);
        Self::from_symbol_map(&map)
    }

    /// Counts how many Group 2 & Group 3 + V3.2 vehicle symbols resolved cleanly.
    pub const fn resolved_count(&self) -> usize {
        let opts: [Option<usize>; 46] = [
            self.ped_comp_weapon_get,
            self.ped_get_equipped_weapon_in_slot,
            self.weapon_info_get,
            self.item_info_get,
            self.weapon_set_equipped_info,
            self.weapon_ensure_unarmed,
            self.unarmed_weapon_info,
            self.entity_get_health,
            self.entity_get_dead_threshold,
            self.ped_set_health,
            self.entity_set_invincible,
            self.entity_clear_armor,
            self.entity_add_armor,
            self.entity_is_dead_or_fatal,
            self.weapon_fire_event_site,
            self.ped_set_ragdoll,
            self.global_comp_registry,
            self.veh_comp_seats_get,
            self.ped_warp_into_vehicle_seat,
            self.veh_set_heading,
            self.veh_comp_stride,
            self.veh_comp_map,
            self.veh_comp_pools,
            self.veh_comp_doors_get,
            self.veh_door_find_by_id,
            self.veh_set_door_open,
            self.veh_set_door_shut,
            self.veh_door_set_open_ratio,
            self.veh_set_tyre_burst,
            self.veh_set_window_state,
            self.veh_comp_lights_get,
            self.veh_comp_siren_get,
            self.veh_set_light_flags_by_handle,
            self.veh_set_siren_active,
            self.veh_comp_damage_get,
            self.veh_get_part_damage,
            self.veh_part_get_health,
            self.veh_get_custom_shader_effect,
            self.veh_cse_apply_color,
            self.veh_set_custom_rgb_color,
            self.veh_set_lights_state,
            self.veh_set_siren_state,
            self.veh_set_door_locked,
            self.veh_set_plate_text,
            self.door_system_find_by_hash,
            self.door_system_set_state,
        ];
        let mut n = 0usize;
        let mut i = 0usize;
        while i < opts.len() {
            if opts[i].is_some() {
                n += 1;
            }
            i += 1;
        }
        n
    }
}

/// Optional V2.3 3D camera projection, MetaPed clothing/variation, native blip, and emote/anim
/// RVAs resolved dynamically from `americasm-signatures.toml`.
///
/// Every field is `Option<usize>` (zero hardcoded RVAs) so standalone `americasm.asi` degrades
/// gracefully on any alternate build where an optional subsystem is unavailable.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ResolvedWorld3dSync {
    // Group 1: Camera 3D Projection (`grcViewport` View/Proj/CameraMtx & `camFrame`).
    pub primary_game_viewport: Option<usize>,
    pub render_thread_viewports: Option<usize>,
    pub render_thread_buf_idx: Option<usize>,
    pub rendered_cam_frame: Option<usize>,
    pub active_rendered_camera: Option<usize>,
    pub cam_commit_site: Option<usize>,
    pub cam_commit_rendered_frame: Option<usize>,
    pub viewport_get_grc: Option<usize>,
    pub viewport_regenerate_matrices: Option<usize>,
    // Group 4.1: MetaPed Clothing & Variations.
    pub metaped_build_var12_item: Option<usize>,
    pub metaped_build_var12_outfit: Option<usize>,
    pub ped_stream_and_apply_var12: Option<usize>,
    pub metaped_get_variants: Option<usize>,
    pub metaped_find_item: Option<usize>,
    pub g_metaped_item_tables: Option<usize>,
    pub metaped_find_outfit: Option<usize>,
    pub metaped_get_item_category: Option<usize>,
    pub metaped_remove_category: Option<usize>,
    pub ped_strip_headgear: Option<usize>,
    pub metaped_catalog_b: Option<usize>,
    pub ped_comp_variation_get: Option<usize>,
    pub ped_meta_set_anim_expr_float: Option<usize>,
    // Group 4.2: Native Blips.
    pub rage_alloc: Option<usize>,
    pub blip_target_entity_ctor: Option<usize>,
    pub blip_mgr_alloc_and_create: Option<usize>,
    pub blip_mgr_remove_by_handle: Option<usize>,
    pub blip_manager: Option<usize>,
    pub default_ped_blip_style_hash: Option<usize>,
    pub vtable_blip_target_coord: Option<usize>,
    pub blip_style_table_ptr: Option<usize>,
    pub blip_style_lookup: Option<usize>,
    // Group 4.3: Emotes / Anim & Task Dispatch Primitives.
    pub anim_manager: Option<usize>,
    pub anim_dict_lookup: Option<usize>,
    pub ped_script_task_give: Option<usize>,
    pub task_operator_new: Option<usize>,
    pub event_operator_new: Option<usize>,
    pub event_give_ped_task_ctor: Option<usize>,
    pub ped_intel_add_event: Option<usize>,
    pub task_tree_clear_priority: Option<usize>,
    pub ped_comp_intelligence_get: Option<usize>,
    // Optional high-level overrides (gracefully `None` when absent from TOML).
    pub ped_set_component_variation: Option<usize>,
    pub ped_play_anim_clip: Option<usize>,
    pub ped_stop_anim: Option<usize>,
    /// MetaPed wardrobe direct-equip, look, body-shape, and face-morph RVAs.
    pub metaped_wardrobe: ResolvedMetaPedWardrobe,
}

/// All 29 MetaPed wardrobe direct-equip, removal, look-inventory, body-shape, and skeleton
/// face-morph RVAs resolved dynamically from `americasm-signatures.toml` (4 reused core/metaped
/// symbols + 25 dedicated wardrobe/body/skeleton symbols; zero hardcoded RVAs).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ResolvedMetaPedWardrobe {
    // Reused core / MetaPed symbols (4).
    pub model_info_from_hash: Option<usize>,
    pub ped_pool: Option<usize>,
    pub ped_comp_variation_get: Option<usize>,
    pub metaped_build_var12_item: Option<usize>,
    // MetaPed equip / remove / clear / look symbols (9).
    pub resolve_ped_from_ref: Option<usize>,
    pub metaped_remove_categories: Option<usize>,
    pub metaped_remove_item: Option<usize>,
    pub metaped_is_asset_resident: Option<usize>,
    pub metaped_request_asset: Option<usize>,
    pub metaped_direct_equip_item: Option<usize>,
    pub metaped_stream_and_equip_item: Option<usize>,
    pub metaped_outfit_record: Option<usize>,
    pub metaped_default_look: Option<usize>,
    // Story-character look inventory rebuild symbols (6).
    pub look_inv_new: Option<usize>,
    pub look_inv_attach: Option<usize>,
    pub look_inv_fill: Option<usize>,
    pub look_inv_build_async: Option<usize>,
    pub look_inv_on_built: Option<usize>,
    pub look_inv_on_failed: Option<usize>,
    // Body-shape parameter store symbols (5).
    pub body_entity_from_ecs_id: Option<usize>,
    pub body_set_control_param: Option<usize>,
    pub g_body_comp_type1: Option<usize>,
    pub g_body_comp_type2: Option<usize>,
    pub g_body_comp_type3: Option<usize>,
    // Skeleton face-morph symbols (5).
    pub skel_get_bone_index: Option<usize>,
    pub skel_update_object_matrices: Option<usize>,
    pub skel_pose_from_anim_frame: Option<usize>,
    pub skel_get_bone_world_pos: Option<usize>,
    pub skel_get_bone_world_rot: Option<usize>,
}

impl ResolvedMetaPedWardrobe {
    /// Populates MetaPed wardrobe, look, body-shape, and skeleton RVAs from a resolved
    /// `americasm-signatures.toml` symbol map.
    pub fn from_symbol_map(map: &HashMap<String, usize>) -> Self {
        let get = |name: &str| map.get(name).copied();
        Self {
            model_info_from_hash: get("model_info_from_hash"),
            ped_pool: get("ped_pool"),
            ped_comp_variation_get: get("ped_comp_variation_get"),
            metaped_build_var12_item: get("metaped_build_var12_item"),
            resolve_ped_from_ref: get("resolve_ped_from_ref"),
            metaped_remove_categories: get("metaped_remove_categories"),
            metaped_remove_item: get("metaped_remove_item"),
            metaped_is_asset_resident: get("metaped_is_asset_resident"),
            metaped_request_asset: get("metaped_request_asset"),
            metaped_direct_equip_item: get("metaped_direct_equip_item"),
            metaped_stream_and_equip_item: get("metaped_stream_and_equip_item"),
            metaped_outfit_record: get("metaped_outfit_record"),
            metaped_default_look: get("metaped_default_look"),
            look_inv_new: get("look_inv_new"),
            look_inv_attach: get("look_inv_attach"),
            look_inv_fill: get("look_inv_fill"),
            look_inv_build_async: get("look_inv_build_async"),
            look_inv_on_built: get("look_inv_on_built"),
            look_inv_on_failed: get("look_inv_on_failed"),
            body_entity_from_ecs_id: get("body_entity_from_ecs_id"),
            body_set_control_param: get("body_set_control_param"),
            g_body_comp_type1: get("g_body_comp_type1"),
            g_body_comp_type2: get("g_body_comp_type2"),
            g_body_comp_type3: get("g_body_comp_type3"),
            skel_get_bone_index: get("skel_get_bone_index"),
            skel_update_object_matrices: get("skel_update_object_matrices"),
            skel_pose_from_anim_frame: get("skel_pose_from_anim_frame"),
            skel_get_bone_world_pos: get("skel_get_bone_world_pos"),
            skel_get_bone_world_rot: get("skel_get_bone_world_rot"),
        }
    }

    /// Resolves MetaPed wardrobe symbols from a `americasm-signatures.toml` document against `text`.
    pub fn resolve_from_toml(toml_text: &str, text: &[u8], text_rva: usize) -> Self {
        let map = resolve_symbol_map_from_toml(toml_text, text, text_rva);
        Self::from_symbol_map(&map)
    }

    /// Returns `true` when the non-blocking async streaming & direct-equip pipeline has all
    /// required AOB-resolved entry points.
    pub const fn has_direct_equip_pipeline(&self) -> bool {
        self.metaped_build_var12_item.is_some()
            && self.metaped_is_asset_resident.is_some()
            && self.metaped_request_asset.is_some()
            && self.metaped_direct_equip_item.is_some()
    }

    /// Returns `true` when safe body-layer-guarded removal/clearing has all required symbols.
    pub const fn has_remove_pipeline(&self) -> bool {
        self.ped_comp_variation_get.is_some()
            && self.metaped_remove_item.is_some()
            && self.metaped_remove_categories.is_some()
    }

    /// Returns `true` when the body-shape parameter store pipeline has all required symbols.
    pub const fn has_body_shape_pipeline(&self) -> bool {
        self.body_entity_from_ecs_id.is_some()
            && self.body_set_control_param.is_some()
            && self.g_body_comp_type1.is_some()
            && self.g_body_comp_type2.is_some()
            && self.g_body_comp_type3.is_some()
    }

    /// Counts how many of the 29 MetaPed wardrobe, look, body-shape, and skeleton symbols resolved.
    pub const fn resolved_count(&self) -> usize {
        let opts: [Option<usize>; 29] = [
            self.model_info_from_hash,
            self.ped_pool,
            self.ped_comp_variation_get,
            self.metaped_build_var12_item,
            self.resolve_ped_from_ref,
            self.metaped_remove_categories,
            self.metaped_remove_item,
            self.metaped_is_asset_resident,
            self.metaped_request_asset,
            self.metaped_direct_equip_item,
            self.metaped_stream_and_equip_item,
            self.metaped_outfit_record,
            self.metaped_default_look,
            self.look_inv_new,
            self.look_inv_attach,
            self.look_inv_fill,
            self.look_inv_build_async,
            self.look_inv_on_built,
            self.look_inv_on_failed,
            self.body_entity_from_ecs_id,
            self.body_set_control_param,
            self.g_body_comp_type1,
            self.g_body_comp_type2,
            self.g_body_comp_type3,
            self.skel_get_bone_index,
            self.skel_update_object_matrices,
            self.skel_pose_from_anim_frame,
            self.skel_get_bone_world_pos,
            self.skel_get_bone_world_rot,
        ];
        let mut n = 0usize;
        let mut i = 0usize;
        while i < opts.len() {
            if opts[i].is_some() {
                n += 1;
            }
            i += 1;
        }
        n
    }
}

impl ResolvedWorld3dSync {
    /// Populates optional V2.3 3D camera, clothing, blip, and emote RVAs from a resolved
    /// `americasm-signatures.toml` symbol map.
    pub fn from_symbol_map(map: &HashMap<String, usize>) -> Self {
        let get = |names: &[&str]| names.iter().find_map(|&n| map.get(n).copied());
        Self {
            primary_game_viewport: get(&["primary_game_viewport", "camera_view_proj"]),
            render_thread_viewports: get(&["render_thread_viewports"]),
            render_thread_buf_idx: get(&["render_thread_buf_idx"]),
            rendered_cam_frame: get(&["rendered_cam_frame"]),
            active_rendered_camera: get(&["active_rendered_camera"]),
            cam_commit_site: get(&["cam_commit_site"]),
            cam_commit_rendered_frame: get(&["cam_commit_rendered_frame"]),
            viewport_get_grc: get(&["viewport_get_grc"]),
            viewport_regenerate_matrices: get(&["viewport_regenerate_matrices"]),
            metaped_build_var12_item: get(&["metaped_build_var12_item"]),
            metaped_build_var12_outfit: get(&["metaped_build_var12_outfit"]),
            ped_stream_and_apply_var12: get(&["ped_stream_and_apply_var12"]),
            metaped_get_variants: get(&["metaped_get_variants"]),
            metaped_find_item: get(&["metaped_find_item"]),
            g_metaped_item_tables: get(&["g_metaped_item_tables"]),
            metaped_find_outfit: get(&["metaped_find_outfit"]),
            metaped_get_item_category: get(&["metaped_get_item_category"]),
            metaped_remove_category: get(&["metaped_remove_category"]),
            ped_strip_headgear: get(&["ped_strip_headgear"]),
            metaped_catalog_b: get(&["metaped_catalog_b"]),
            ped_comp_variation_get: get(&["ped_comp_variation_get"]),
            ped_meta_set_anim_expr_float: get(&["ped_meta_set_anim_expr_float"]),
            rage_alloc: get(&["rage_alloc"]),
            blip_target_entity_ctor: get(&["blip_target_entity_ctor"]),
            blip_mgr_alloc_and_create: get(&["blip_mgr_alloc_and_create", "blip_create_for_coord"]),
            blip_mgr_remove_by_handle: get(&["blip_mgr_remove_by_handle", "blip_remove"]),
            blip_manager: get(&["blip_manager"]),
            default_ped_blip_style_hash: get(&["default_ped_blip_style_hash"]),
            vtable_blip_target_coord: get(&["vtable_blip_target_coord"]),
            blip_style_table_ptr: get(&["blip_style_table_ptr"]),
            blip_style_lookup: get(&["blip_style_lookup"]),
            anim_manager: get(&["anim_manager"]),
            anim_dict_lookup: get(&["anim_dict_lookup"]),
            ped_script_task_give: get(&["ped_script_task_give"]),
            task_operator_new: get(&["task_operator_new"]),
            event_operator_new: get(&["event_operator_new"]),
            event_give_ped_task_ctor: get(&["event_give_ped_task_ctor"]),
            ped_intel_add_event: get(&["ped_intel_add_event"]),
            task_tree_clear_priority: get(&["task_tree_clear_priority"]),
            ped_comp_intelligence_get: get(&["ped_comp_intelligence_get"]),
            ped_set_component_variation: get(&["ped_set_component_variation"]),
            ped_play_anim_clip: get(&["ped_play_anim_clip"]),
            ped_stop_anim: get(&["ped_stop_anim"]),
            metaped_wardrobe: ResolvedMetaPedWardrobe::from_symbol_map(map),
        }
    }

    /// Resolves optional V2.3 symbols from a `americasm-signatures.toml` document against `text`.
    pub fn resolve_from_toml(toml_text: &str, text: &[u8], text_rva: usize) -> Self {
        let map = resolve_symbol_map_from_toml(toml_text, text, text_rva);
        Self::from_symbol_map(&map)
    }

    /// Counts how many Group 1 & Group 4 symbols resolved cleanly.
    pub const fn resolved_count(&self) -> usize {
        let opts: [Option<usize>; 43] = [
            self.primary_game_viewport,
            self.render_thread_viewports,
            self.render_thread_buf_idx,
            self.rendered_cam_frame,
            self.active_rendered_camera,
            self.cam_commit_site,
            self.cam_commit_rendered_frame,
            self.viewport_get_grc,
            self.viewport_regenerate_matrices,
            self.metaped_build_var12_item,
            self.metaped_build_var12_outfit,
            self.ped_stream_and_apply_var12,
            self.metaped_get_variants,
            self.metaped_find_item,
            self.g_metaped_item_tables,
            self.metaped_find_outfit,
            self.metaped_get_item_category,
            self.metaped_remove_category,
            self.ped_strip_headgear,
            self.metaped_catalog_b,
            self.ped_comp_variation_get,
            self.ped_meta_set_anim_expr_float,
            self.rage_alloc,
            self.blip_target_entity_ctor,
            self.blip_mgr_alloc_and_create,
            self.blip_mgr_remove_by_handle,
            self.blip_manager,
            self.default_ped_blip_style_hash,
            self.vtable_blip_target_coord,
            self.blip_style_table_ptr,
            self.blip_style_lookup,
            self.anim_manager,
            self.anim_dict_lookup,
            self.ped_script_task_give,
            self.task_operator_new,
            self.event_operator_new,
            self.event_give_ped_task_ctor,
            self.ped_intel_add_event,
            self.task_tree_clear_priority,
            self.ped_comp_intelligence_get,
            self.ped_set_component_variation,
            self.ped_play_anim_clip,
            self.ped_stop_anim,
        ];
        let mut n = 0usize;
        let mut i = 0usize;
        while i < opts.len() {
            if opts[i].is_some() {
                n += 1;
            }
            i += 1;
        }
        n
    }
}

/// Optional V2 Save-Free Native RAGE9 Boot RVAs resolved dynamically from
/// `americasm-signatures.toml` (`JustNoScript`, `CLoadingScreens`, multi-layer `camInterface`,
/// `CFocusEntityMgr` / `CStreaming` / `CPhysical`, and session init globals).
///
/// Every field is `Option<usize>` (zero hardcoded RVAs) so standalone `americasm.asi` degrades
/// gracefully on any alternate build where a signature is absent.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ResolvedSaveFreeBoot {
    // Target 1: Stock Script Suppression (`JustNoScript`).
    pub scr_thread_run_call_site: Option<usize>,
    pub scr_thread_run: Option<usize>,
    pub scr_vm_context_run_vt17: Option<usize>,
    pub gta_thread_tick: Option<usize>,
    pub start_startup_script_call_site: Option<usize>,
    pub start_startup_script: Option<usize>,
    pub script_alloc_thread: Option<usize>,
    pub script_manager_update_all_threads: Option<usize>,
    pub g_startup_script_hash: Option<usize>,
    // Target 2: Loading Screen Shutdown (`CLoadingScreens`).
    pub loading_screen_shutdown_native: Option<usize>,
    pub loading_screen_shutdown: Option<usize>,
    pub loading_screen_update_shutdown: Option<usize>,
    pub loading_screen_is_shutdown_elapsed: Option<usize>,
    pub g_loading_screens: Option<usize>,
    pub g_loading_screen_context: Option<usize>,
    pub g_loading_screen_shutdown_req: Option<usize>,
    // Target 3: Multi-Layer Camera Screen Fade (`camInterface`).
    pub cam_fade_in: Option<usize>,
    pub cam_fade_in_ex: Option<usize>,
    pub cam_fade_out: Option<usize>,
    pub cam_fade_out_ex: Option<usize>,
    pub cam_set_fade: Option<usize>,
    pub cam_is_faded_out: Option<usize>,
    pub cam_is_faded_in: Option<usize>,
    pub cam_is_fading_out: Option<usize>,
    pub cam_is_fading_in: Option<usize>,
    pub g_cam_fade_flags: Option<usize>,
    // Target 4: World Scene Streaming, Focus Override, Collision & Entity Freeze.
    pub streaming_load_all_requested: Option<usize>,
    pub streaming_load_all_requested_flags: Option<usize>,
    pub streaming_load_all_requested_priority: Option<usize>,
    pub focus_entity_mgr_set_pos_and_vel: Option<usize>,
    pub focus_entity_mgr_set_entity: Option<usize>,
    pub focus_entity_mgr_clear_focus: Option<usize>,
    pub focus_entity_mgr_get_pos: Option<usize>,
    pub streaming_request_collision_at_coord: Option<usize>,
    pub streaming_has_collision_loaded_around: Option<usize>,
    pub world_find_ground_z: Option<usize>,
    pub physical_freeze_physics: Option<usize>,
    pub physical_unfreeze_physics: Option<usize>,
    pub g_focus_state: Option<usize>,
    // Target 5: Session Init & Boot Observability.
    pub game_init_session: Option<usize>,
    pub g_default_spawn_pos: Option<usize>,
    pub g_session_started: Option<usize>,
    pub g_game_mode_manager: Option<usize>,
    // Target 6: Empty data-mp\ Boot Bypass & 3D World Render Unlock (15/15 PE-verified 1/1).
    pub boot_profile_fastskip_site: Option<usize>,
    pub boot_profile_gate_site: Option<usize>,
    pub boot_storage_alert_check_site: Option<usize>,
    pub g_storage_alert_dismissed: Option<usize>,
    pub boot_legal_check_site_a: Option<usize>,
    pub boot_legal_check_site_b: Option<usize>,
    pub fn_boot_flow_close: Option<usize>,
    pub fn_set_first_time_calib: Option<usize>,
    pub g_force_render_when_faded_out: Option<usize>,
    pub g_force_faded_render_override: Option<usize>,
    pub render_thread_clear_override: Option<usize>,
    pub g_render_override_cb: Option<usize>,
    pub cam_clear_active_fade: Option<usize>,
    pub g_cam_active_fade_layer: Option<usize>,
    pub g_render_switch_pause: Option<usize>,
    // Target 7: World Streaming / 3D Scene / Collision / Population Unlock (5/5 PE-verified 1/1).
    pub fn_enable_world_streaming: Option<usize>,
    pub g_world_streaming_enabled: Option<usize>,
    pub g_world_event_mgr: Option<usize>,
    pub g_streaming_disabled: Option<usize>,
    pub g_render_phase_gbuf: Option<usize>,
    // Target 8: Boot Pad Auto-Pairing (slot-0 auto-pair on save-free MP boot, 3/3 PE-verified 1/1).
    pub boot_pair_pads_site: Option<usize>,
    pub fn_pair_pad_slot: Option<usize>,
    pub g_active_pad_index: Option<usize>,
}

impl ResolvedSaveFreeBoot {
    /// Populates Save-Free Boot RVAs from a resolved `americasm-signatures.toml` symbol map.
    pub fn from_symbol_map(map: &HashMap<String, usize>) -> Self {
        let get = |name: &str| map.get(name).copied();
        Self {
            scr_thread_run_call_site: get("scr_thread_run_call_site"),
            scr_thread_run: get("scr_thread_run"),
            scr_vm_context_run_vt17: get("scr_vm_context_run_vt17"),
            gta_thread_tick: get("gta_thread_tick"),
            start_startup_script_call_site: get("start_startup_script_call_site"),
            start_startup_script: get("start_startup_script"),
            script_alloc_thread: get("script_alloc_thread"),
            script_manager_update_all_threads: get("script_manager_update_all_threads"),
            g_startup_script_hash: get("g_startup_script_hash"),
            loading_screen_shutdown_native: get("loading_screen_shutdown_native"),
            loading_screen_shutdown: get("loading_screen_shutdown"),
            loading_screen_update_shutdown: get("loading_screen_update_shutdown"),
            loading_screen_is_shutdown_elapsed: get("loading_screen_is_shutdown_elapsed"),
            g_loading_screens: get("g_loading_screens"),
            g_loading_screen_context: get("g_loading_screen_context"),
            g_loading_screen_shutdown_req: get("g_loading_screen_shutdown_req"),
            cam_fade_in: get("cam_fade_in"),
            cam_fade_in_ex: get("cam_fade_in_ex"),
            cam_fade_out: get("cam_fade_out"),
            cam_fade_out_ex: get("cam_fade_out_ex"),
            cam_set_fade: get("cam_set_fade"),
            cam_is_faded_out: get("cam_is_faded_out"),
            cam_is_faded_in: get("cam_is_faded_in"),
            cam_is_fading_out: get("cam_is_fading_out"),
            cam_is_fading_in: get("cam_is_fading_in"),
            g_cam_fade_flags: get("g_cam_fade_flags"),
            streaming_load_all_requested: get("streaming_load_all_requested"),
            streaming_load_all_requested_flags: get("streaming_load_all_requested_flags"),
            streaming_load_all_requested_priority: get("streaming_load_all_requested_priority"),
            focus_entity_mgr_set_pos_and_vel: get("focus_entity_mgr_set_pos_and_vel"),
            focus_entity_mgr_set_entity: get("focus_entity_mgr_set_entity"),
            focus_entity_mgr_clear_focus: get("focus_entity_mgr_clear_focus"),
            focus_entity_mgr_get_pos: get("focus_entity_mgr_get_pos"),
            streaming_request_collision_at_coord: get("streaming_request_collision_at_coord"),
            streaming_has_collision_loaded_around: get("streaming_has_collision_loaded_around"),
            world_find_ground_z: get("world_find_ground_z"),
            physical_freeze_physics: get("physical_freeze_physics"),
            physical_unfreeze_physics: get("physical_unfreeze_physics"),
            g_focus_state: get("g_focus_state"),
            game_init_session: get("game_init_session"),
            g_default_spawn_pos: get("g_default_spawn_pos"),
            g_session_started: get("g_session_started"),
            g_game_mode_manager: get("g_game_mode_manager"),
            boot_profile_fastskip_site: get("boot_profile_fastskip_site"),
            boot_profile_gate_site: get("boot_profile_gate_site"),
            boot_storage_alert_check_site: get("boot_storage_alert_check_site"),
            g_storage_alert_dismissed: get("g_storage_alert_dismissed"),
            boot_legal_check_site_a: get("boot_legal_check_site_a"),
            boot_legal_check_site_b: get("boot_legal_check_site_b"),
            fn_boot_flow_close: get("fn_boot_flow_close"),
            fn_set_first_time_calib: get("fn_set_first_time_calib"),
            g_force_render_when_faded_out: get("g_force_render_when_faded_out"),
            g_force_faded_render_override: get("g_force_faded_render_override"),
            render_thread_clear_override: get("render_thread_clear_override"),
            g_render_override_cb: get("g_render_override_cb"),
            cam_clear_active_fade: get("cam_clear_active_fade"),
            g_cam_active_fade_layer: get("g_cam_active_fade_layer"),
            g_render_switch_pause: get("g_render_switch_pause"),
            fn_enable_world_streaming: get("fn_enable_world_streaming"),
            g_world_streaming_enabled: get("g_world_streaming_enabled"),
            g_world_event_mgr: get("g_world_event_mgr"),
            g_streaming_disabled: get("g_streaming_disabled"),
            g_render_phase_gbuf: get("g_render_phase_gbuf"),
            boot_pair_pads_site: get("boot_pair_pads_site"),
            fn_pair_pad_slot: get("fn_pair_pad_slot"),
            g_active_pad_index: get("g_active_pad_index"),
        }
    }

    /// Resolves Save-Free Boot symbols from a `americasm-signatures.toml` document against `text`.
    pub fn resolve_from_toml(toml_text: &str, text: &[u8], text_rva: usize) -> Self {
        let map = resolve_symbol_map_from_toml(toml_text, text, text_rva);
        Self::from_symbol_map(&map)
    }

    /// Counts how many of the 66 Save-Free Boot symbols resolved cleanly.
    pub const fn resolved_count(&self) -> usize {
        let opts: [Option<usize>; 66] = [
            self.scr_thread_run_call_site,
            self.scr_thread_run,
            self.scr_vm_context_run_vt17,
            self.gta_thread_tick,
            self.start_startup_script_call_site,
            self.start_startup_script,
            self.script_alloc_thread,
            self.script_manager_update_all_threads,
            self.g_startup_script_hash,
            self.loading_screen_shutdown_native,
            self.loading_screen_shutdown,
            self.loading_screen_update_shutdown,
            self.loading_screen_is_shutdown_elapsed,
            self.g_loading_screens,
            self.g_loading_screen_context,
            self.g_loading_screen_shutdown_req,
            self.cam_fade_in,
            self.cam_fade_in_ex,
            self.cam_fade_out,
            self.cam_fade_out_ex,
            self.cam_set_fade,
            self.cam_is_faded_out,
            self.cam_is_faded_in,
            self.cam_is_fading_out,
            self.cam_is_fading_in,
            self.g_cam_fade_flags,
            self.streaming_load_all_requested,
            self.streaming_load_all_requested_flags,
            self.streaming_load_all_requested_priority,
            self.focus_entity_mgr_set_pos_and_vel,
            self.focus_entity_mgr_set_entity,
            self.focus_entity_mgr_clear_focus,
            self.focus_entity_mgr_get_pos,
            self.streaming_request_collision_at_coord,
            self.streaming_has_collision_loaded_around,
            self.world_find_ground_z,
            self.physical_freeze_physics,
            self.physical_unfreeze_physics,
            self.g_focus_state,
            self.game_init_session,
            self.g_default_spawn_pos,
            self.g_session_started,
            self.g_game_mode_manager,
            self.boot_profile_fastskip_site,
            self.boot_profile_gate_site,
            self.boot_storage_alert_check_site,
            self.g_storage_alert_dismissed,
            self.boot_legal_check_site_a,
            self.boot_legal_check_site_b,
            self.fn_boot_flow_close,
            self.fn_set_first_time_calib,
            self.g_force_render_when_faded_out,
            self.g_force_faded_render_override,
            self.render_thread_clear_override,
            self.g_render_override_cb,
            self.cam_clear_active_fade,
            self.g_cam_active_fade_layer,
            self.g_render_switch_pause,
            self.fn_enable_world_streaming,
            self.g_world_streaming_enabled,
            self.g_world_event_mgr,
            self.g_streaming_disabled,
            self.g_render_phase_gbuf,
            self.boot_pair_pads_site,
            self.fn_pair_pad_slot,
            self.g_active_pad_index,
        ];
        let mut n = 0usize;
        let mut i = 0usize;
        while i < opts.len() {
            if opts[i].is_some() {
                n += 1;
            }
            i += 1;
        }
        n
    }
}

/// Optional V2 stability hook RVAs resolved dynamically from `americasm-signatures.toml`
/// (`PED_POOL` & `ENT2_POOL` stale-slot compaction + `fwTimer` 1.0 timescale lock).
///
/// Every field is `Option<usize>` (zero hardcoded RVAs).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ResolvedStabilityHooks {
    pub prune_ped_slots_site: Option<usize>,
    pub prune_ent2_slots_site: Option<usize>,
    pub fwtimer_update_lock_site: Option<usize>,
    pub g_fwtimer_scales: Option<usize>,
    pub g_effective_timescale: Option<usize>,
    // FiveM / GTA Online non-freezing Pause Menu & Alt-Tab (`fwTimer` always live in MP).
    pub pause_menu_freeze_check_site: Option<usize>,
    pub pause_menu_start_menu_pause_site: Option<usize>,
    pub fwtimer_sys_pause_bit1_site: Option<usize>,
    pub fwtimer_sys_pause_bit2_site: Option<usize>,
    pub focus_loss_pause_call_site: Option<usize>,
    pub script_user_pause_start_site: Option<usize>,
    pub fn_fwtimer_end_menu_pause: Option<usize>,
    pub fn_fwtimer_end_user_pause: Option<usize>,
    pub g_fwtimer_req_menu_pause: Option<usize>,
    // Xbox Scarlett "Controller Disconnected" popup & gameplay-input lockout suppression.
    pub controller_disconnected_check_site: Option<usize>,
}

impl ResolvedStabilityHooks {
    /// Populates V2 stability hook RVAs from a resolved `americasm-signatures.toml` symbol map.
    pub fn from_symbol_map(map: &HashMap<String, usize>) -> Self {
        let get = |name: &str| map.get(name).copied();
        Self {
            prune_ped_slots_site: get("prune_ped_slots_site"),
            prune_ent2_slots_site: get("prune_ent2_slots_site"),
            fwtimer_update_lock_site: get("fwtimer_update_lock_site"),
            g_fwtimer_scales: get("g_fwtimer_scales"),
            g_effective_timescale: get("g_effective_timescale"),
            pause_menu_freeze_check_site: get("pause_menu_freeze_check_site"),
            pause_menu_start_menu_pause_site: get("pause_menu_start_menu_pause_site"),
            fwtimer_sys_pause_bit1_site: get("fwtimer_sys_pause_bit1_site"),
            fwtimer_sys_pause_bit2_site: get("fwtimer_sys_pause_bit2_site"),
            focus_loss_pause_call_site: get("focus_loss_pause_call_site"),
            script_user_pause_start_site: get("script_user_pause_start_site"),
            fn_fwtimer_end_menu_pause: get("fn_fwtimer_end_menu_pause"),
            fn_fwtimer_end_user_pause: get("fn_fwtimer_end_user_pause"),
            g_fwtimer_req_menu_pause: get("g_fwtimer_req_menu_pause"),
            controller_disconnected_check_site: get("controller_disconnected_check_site"),
        }
    }

    /// Resolves V2 stability hook symbols from a `americasm-signatures.toml` document against `text`.
    pub fn resolve_from_toml(toml_text: &str, text: &[u8], text_rva: usize) -> Self {
        let map = resolve_symbol_map_from_toml(toml_text, text, text_rva);
        Self::from_symbol_map(&map)
    }

    /// Counts how many of the 15 stability, non-freezing MP pause, & controller-popup symbols resolved cleanly.
    pub const fn resolved_count(&self) -> usize {
        let opts: [Option<usize>; 15] = [
            self.prune_ped_slots_site,
            self.prune_ent2_slots_site,
            self.fwtimer_update_lock_site,
            self.g_fwtimer_scales,
            self.g_effective_timescale,
            self.pause_menu_freeze_check_site,
            self.pause_menu_start_menu_pause_site,
            self.fwtimer_sys_pause_bit1_site,
            self.fwtimer_sys_pause_bit2_site,
            self.focus_loss_pause_call_site,
            self.script_user_pause_start_site,
            self.fn_fwtimer_end_menu_pause,
            self.fn_fwtimer_end_user_pause,
            self.g_fwtimer_req_menu_pause,
            self.controller_disconnected_check_site,
        ];
        let mut n = 0usize;
        let mut i = 0usize;
        while i < opts.len() {
            if opts[i].is_some() {
                n += 1;
            }
            i += 1;
        }
        n
    }
}

/// Confirmed host title module located in the current process.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredTitle {
    pub base: usize,
    pub size: usize,
    pub source: DiscoverySource,
    pub resolved: ResolvedHostCore,
    pub pause_ui: Option<ResolvedPauseUi>,
    pub world_sync: Option<ResolvedWorldSync>,
    pub extended_sync: ResolvedExtendedSync,
    pub combat_veh_sync: ResolvedCombatVehicleSync,
    pub world_3d_sync: ResolvedWorld3dSync,
    pub save_free_boot: ResolvedSaveFreeBoot,
    pub stability_hooks: ResolvedStabilityHooks,
}

#[derive(Clone, Debug, Default)]
struct ParsedTomlSig {
    name: String,
    pattern: String,
    resolve: String,
    offset: isize,
    disp_offset: usize,
    instr_end_offset: usize,
    call_offset: usize,
}

fn parse_toml_signatures(toml_text: &str) -> Vec<ParsedTomlSig> {
    let mut out = Vec::new();
    let mut current: Option<ParsedTomlSig> = None;

    for raw_line in toml_text.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line == "[[signatures]]" {
            if let Some(prev) = current.take()
                && !prev.name.is_empty()
                && !prev.pattern.is_empty()
            {
                out.push(prev);
            }
            current = Some(ParsedTomlSig::default());
            continue;
        }
        if line.starts_with('[') {
            if let Some(prev) = current.take()
                && !prev.name.is_empty()
                && !prev.pattern.is_empty()
            {
                out.push(prev);
            }
            continue;
        }
        let Some(entry) = current.as_mut() else {
            continue;
        };
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        let unquoted = val
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(val);
        match key {
            "name" => entry.name = unquoted.to_owned(),
            "pattern" => entry.pattern = unquoted.to_owned(),
            "resolve" => entry.resolve = unquoted.to_ascii_lowercase(),
            "offset" => {
                if let Ok(v) = unquoted.parse::<isize>() {
                    entry.offset = v;
                }
            }
            "disp_offset" => {
                if let Ok(v) = unquoted.parse::<usize>() {
                    entry.disp_offset = v;
                }
            }
            "instr_end_offset" => {
                if let Ok(v) = unquoted.parse::<usize>() {
                    entry.instr_end_offset = v;
                }
            }
            "call_offset" => {
                if let Ok(v) = unquoted.parse::<usize>() {
                    entry.call_offset = v;
                }
            }
            _ => {}
        }
    }

    if let Some(prev) = current
        && !prev.name.is_empty()
        && !prev.pattern.is_empty()
    {
        out.push(prev);
    }
    out
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_quotes = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

/// Parses a `americasm-signatures.toml` profile and resolves every unique AOB match against `text`
/// (starting at virtual RVA `text_rva`). Ambiguous or unmatched entries are skipped cleanly.
pub fn resolve_symbol_map_from_toml(
    toml_text: &str,
    text: &[u8],
    text_rva: usize,
) -> HashMap<String, usize> {
    let mut resolved = HashMap::new();
    for sig in parse_toml_signatures(toml_text) {
        let Ok(pat) = Pattern::parse_tls_safe(&sig.pattern) else {
            continue;
        };
        let matches = pat.find_all(text);
        if matches.len() != 1 {
            continue;
        }
        let match_off = matches[0];
        let Some(match_rva) = text_rva.checked_add(match_off) else {
            continue;
        };
        let rva = match sig.resolve.as_str() {
            "" | "direct" => match_rva.checked_add_signed(sig.offset),
            "rip_rel32" => extract_rip_rel32(
                &text[match_off..],
                match_rva,
                sig.disp_offset,
                sig.instr_end_offset,
            ),
            "call_rel32" => extract_call_rel32(&text[match_off..], match_rva, sig.call_offset),
            _ => None,
        };
        if let Some(addr) = rva {
            resolved.insert(sig.name, addr);
        }
    }
    resolved
}

impl ResolvedHostCore {
    /// Resolves core symbols from a `americasm-signatures.toml` symbol map (supports both generic
    /// TOML names and `americasm-aob` canonical names).
    pub fn from_symbol_map(map: &HashMap<String, usize>) -> Option<Self> {
        let get = |names: &[&str]| names.iter().find_map(|&n| map.get(n).copied());
        Some(Self {
            script_tick_call_site: get(&[
                "script_tick_call_site",
                "CTheScripts::Process->UpdateAll",
            ])?,
            scr_create_thread: get(&["create_thread", "scrThread::CreateThread"])?,
            create_ped: get(&["ped_factory_create", "CPedFactory::CreatePed"])?,
            ped_creation_params_ctor: get(&[
                "ped_creation_params_ctor",
                "CPedCreationParams::Ctor",
            ])?,
            create_player: get(&["world_create_player", "CGame::CreatePlayer"])?,
            create_vehicle: get(&["vehicle_factory_create", "CVehicleFactory::CreateVehicle"])?,
            veh_creation_params_ctor: get(&[
                "vehicle_creation_params_ctor",
                "CVehicleCreationParams::Ctor",
            ])?,
            ped_teleport: get(&["ped_teleport", "CPed::Teleport"])?,
            g_blip_pool: get(&["blip_pool", "g_BlipPool"])?,
            local_player: get(&["local_player", "LOCAL_PLAYER"])?,
            ped_pool: get(&["ped_pool", "PED_POOL"])?,
            veh_pool: get(&["vehicle_pool", "VEHICLE_POOL"])?,
            sm_threads: get(&["script_threads", "sm_Threads"])?,
        })
    }
}

impl ResolvedWorldSync {
    /// Resolves world-sync symbols from a `americasm-signatures.toml` symbol map.
    pub fn from_symbol_map(map: &HashMap<String, usize>) -> Option<Self> {
        let get = |names: &[&str]| names.iter().find_map(|&n| map.get(n).copied());
        Some(Self {
            get_base_model_info_from_hash: get(&[
                "model_info_from_hash",
                "GetBaseModelInfoFromHash",
            ])?,
            gen_default_ped_variation: get(&[
                "ped_gen_default_variation",
                "GenDefaultPedVariation",
            ])?,
            stream_push_prio: get(&["stream_push_priority", "StreamPushPrio"])?,
            stream_pop_prio: get(&["stream_pop_priority", "StreamPopPrio"])?,
            ped_model_req_async: get(&["ped_model_request_async", "PedModelReq::RequestAsync"])?,
            ped_model_req_is_loaded: get(&["ped_model_is_loaded", "PedModelReq::IsLoaded"])?,
            ped_model_req_resolve_var12: get(&[
                "ped_model_resolve_variation",
                "PedModelReq::ResolveVar12",
            ])?,
            ped_model_req_release: get(&["ped_model_release", "PedModelReq::Release"])?,
            ped_post_create: get(&["ped_post_create", "CPed::PostCreate"])?,
            ped_destroy_wrapper: get(&["ped_destroy", "CPed::DestroyWrapper"])?,
            entity_set_position: get(&["entity_set_position", "CEntity::SetPosition"])?,
            ped_set_heading: get(&["ped_set_heading", "CPed::SetHeading"])?,
            request_vehicle_model: get(&["vehicle_model_request", "RequestVehicleModel"])?,
            have_assets_loaded: get(&["assets_loaded", "HaveAssetsLoaded"])?,
            veh_post_create_finalize: get(&[
                "vehicle_post_create_finalize",
                "CVehicleFactory::PostCreateFinalize",
            ])?,
            game_world_queue_add: get(&["world_queue_add", "CGameWorld::QueueAdd"])?,
            veh_destroy: get(&["vehicle_destroy", "CVehicleFactory::DestroyVehicle"])?,
            veh_set_position: get(&["vehicle_set_position", "CVehicle::SetPosition"])?,
            veh_set_matrix: get(&["vehicle_set_matrix", "CVehicle::SetMatrix"])?,
            clock_set_time: get(&["clock_set_time", "CClock::SetTime"])?,
            weather_find_index: get(&["weather_find_index", "CWeather::FindIndex"])?,
            weather_force_now: get(&["weather_force_now", "CWeather::ForceNow"])?,
            weather_set_over_time: get(&["weather_set_over_time", "CWeather::SetOverTime"])?,
            g_clock_datetime: get(&["clock_date_time", "g_ClockDateTime"])?,
            g_clock_script_paused: get(&["clock_script_paused", "g_ClockScriptPaused"])?,
            g_weather: get(&["weather_state", "g_Weather"])?,
        })
    }
}

/// Resolves the directory containing this ASI DLL (`americasm.asi` / `americasm.dll`) via
/// `GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS)` so `mods\americasm-signatures.toml`
/// always takes precedence over any stale file in the process working directory.
#[cfg(windows)]
fn current_asi_dll_dir() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::HMODULE;
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
        GetModuleFileNameW, GetModuleHandleExW,
    };

    let mut hmod: HMODULE = std::ptr::null_mut();
    let ok = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            current_asi_dll_dir as *const () as *const u16,
            &mut hmod,
        )
    };
    if ok == 0 || hmod.is_null() {
        return None;
    }
    let mut buf = [0u16; 1024];
    let len = unsafe { GetModuleFileNameW(hmod, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    let path = PathBuf::from(OsString::from_wide(&buf[..len]));
    path.parent().map(Path::to_path_buf)
}

#[cfg(not(windows))]
fn current_asi_dll_dir() -> Option<PathBuf> {
    None
}

/// Attempts to load an external `americasm-signatures.toml` (or legacy `cta-signatures.toml`,
/// bounded to [`MAX_SIGNATURES_TOML_BYTES`]) from `AMERICASM_SIGNATURES_PATH`,
/// `CTA_SIGNATURES_PATH`, `<dll_dir>/americasm-signatures.toml`, `<dll_dir>/cta-signatures.toml`,
/// `./americasm-signatures.toml`, or `./cta-signatures.toml`.
pub fn load_external_signatures_toml(dll_dir: Option<&Path>) -> Option<String> {
    let mut candidates: Vec<PathBuf> = Vec::with_capacity(8);
    for env_key in ["AMERICASM_SIGNATURES_PATH", "CTA_SIGNATURES_PATH"] {
        if let Ok(env_path) = std::env::var(env_key) {
            let trimmed = env_path.trim();
            if !trimmed.is_empty() {
                candidates.push(PathBuf::from(trimmed));
            }
        }
    }
    if let Some(dir) = dll_dir {
        candidates.push(dir.join(SIGNATURES_TOML_FILENAME));
        candidates.push(dir.join(LEGACY_SIGNATURES_TOML_FILENAME));
    }
    candidates.push(PathBuf::from("mods").join(SIGNATURES_TOML_FILENAME));
    candidates.push(PathBuf::from(SIGNATURES_TOML_FILENAME));
    candidates.push(PathBuf::from(LEGACY_SIGNATURES_TOML_FILENAME));

    for path in candidates {
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() as usize > MAX_SIGNATURES_TOML_BYTES {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path) {
            crate::diag_log::log(
                "signatures_loaded",
                &format!("path={} bytes={}", path.display(), text.len()),
            );
            return Some(text);
        }
    }
    None
}

/// Parses an in-memory PE64 header slice (e.g. first 4096 bytes of a mapped module)
/// and locates its virtual `.text` section (`VirtualAddress`, `VirtualSize`, `SizeOfImage`).
pub fn parse_mapped_pe_info(header: &[u8]) -> Option<MappedPeInfo> {
    if header.len() < 0x100 || &header[0..2] != b"MZ" {
        return None;
    }
    let lfanew =
        u32::from_le_bytes([header[0x3c], header[0x3d], header[0x3e], header[0x3f]]) as usize;
    if lfanew.checked_add(0x108)? > header.len() || &header[lfanew..lfanew + 4] != b"PE\0\0" {
        return None;
    }
    let num_sections = u16::from_le_bytes([header[lfanew + 6], header[lfanew + 7]]) as usize;
    let opt_size = u16::from_le_bytes([header[lfanew + 20], header[lfanew + 21]]) as usize;
    let opt_off = lfanew.checked_add(24)?;
    if opt_size < 0x40 || opt_off.checked_add(opt_size)? > header.len() {
        return None;
    }
    // Require PE32+ (64-bit) optional header magic 0x020B.
    let magic = u16::from_le_bytes([header[opt_off], header[opt_off + 1]]);
    if magic != 0x020B {
        return None;
    }
    let size_of_image = u32::from_le_bytes([
        header[opt_off + 56],
        header[opt_off + 57],
        header[opt_off + 58],
        header[opt_off + 59],
    ]) as usize;
    if size_of_image < MIN_TITLE_IMAGE_SIZE {
        return None;
    }

    let sec_table = opt_off + opt_size;
    if sec_table.checked_add(num_sections.checked_mul(40)?)? > header.len() {
        return None;
    }
    for i in 0..num_sections {
        let o = sec_table + i * 40;
        let name = &header[o..o + 8];
        if name.starts_with(b".text\0") || name == b".text\0\0\0" {
            let vsize =
                u32::from_le_bytes([header[o + 8], header[o + 9], header[o + 10], header[o + 11]])
                    as usize;
            let vaddr = u32::from_le_bytes([
                header[o + 12],
                header[o + 13],
                header[o + 14],
                header[o + 15],
            ]) as usize;
            if vaddr > 0 && vsize > 0 && vaddr.saturating_add(vsize) <= size_of_image {
                return Some(MappedPeInfo {
                    size_of_image,
                    text_rva: vaddr,
                    text_virtual_size: vsize,
                });
            }
        }
    }
    None
}

/// Validates a mapped candidate PE image at `[base, base + size)` via PE header inspection
/// and runtime `americasm-signatures.toml` AOB pattern resolution.
///
/// # Safety
/// Caller must ensure `base` is a candidate process address checked via `VirtualQuery` or
/// `GetModuleInformation`.
pub unsafe fn validate_mapped_candidate(
    base: usize,
    reported_size: usize,
    source: DiscoverySource,
) -> Option<DiscoveredTitle> {
    if base == 0 || reported_size < MIN_TITLE_IMAGE_SIZE {
        return None;
    }
    if !is_readable_range(base, 0x1000) {
        return None;
    }
    // SAFETY: verified first 4 KiB page is committed & readable.
    let header = unsafe { std::slice::from_raw_parts(base as *const u8, 0x1000) };
    let pe = parse_mapped_pe_info(header)?;
    let image_size = pe.size_of_image.min(reported_size.max(pe.size_of_image));
    let text_addr = base.checked_add(pe.text_rva)?;
    if !is_readable_range(text_addr, pe.text_virtual_size) {
        return None;
    }
    // SAFETY: `.text` virtual span verified committed & readable.
    let text_slice =
        unsafe { std::slice::from_raw_parts(text_addr as *const u8, pe.text_virtual_size) };
    let dll_dir = current_asi_dll_dir();
    let toml_text = load_external_signatures_toml(dll_dir.as_deref())?;
    let toml_map = resolve_symbol_map_from_toml(&toml_text, text_slice, pe.text_rva);
    let resolved = ResolvedHostCore::from_symbol_map(&toml_map)?;
    let pause_ui = ResolvedPauseUi::from_symbol_map(&toml_map);
    let world_sync = ResolvedWorldSync::from_symbol_map(&toml_map);
    let extended_sync = ResolvedExtendedSync::from_symbol_map(&toml_map);
    let combat_veh_sync = ResolvedCombatVehicleSync::from_symbol_map(&toml_map);
    let world_3d_sync = ResolvedWorld3dSync::from_symbol_map(&toml_map);
    let save_free_boot = ResolvedSaveFreeBoot::from_symbol_map(&toml_map);
    let stability_hooks = ResolvedStabilityHooks::from_symbol_map(&toml_map);
    Some(DiscoveredTitle {
        base,
        size: image_size,
        source,
        resolved,
        pause_ui,
        world_sync,
        extended_sync,
        combat_veh_sync,
        world_3d_sync,
        save_free_boot,
        stability_hooks,
    })
}

/// Layer 2 + Layer 3 discovery: first scans loaded PEB modules (`EnumProcessModules`,
/// works regardless of hashed `.dll` filename), then falls back to `VirtualQuery` VAD scan
/// for manually-mapped images in forks that bypass the Windows Loader.
pub fn discover_title_in_process() -> Option<DiscoveredTitle> {
    scan_peb_modules().or_else(scan_vad_manual_maps)
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn scan_peb_modules() -> Option<DiscoveredTitle> {
    use windows_sys::Win32::Foundation::HMODULE;
    use windows_sys::Win32::System::ProcessStatus::{
        EnumProcessModules, GetModuleInformation, MODULEINFO,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    // SAFETY: querying current process module handles via Win32 PSAPI.
    unsafe {
        let proc_handle = GetCurrentProcess();
        let mut modules: Vec<HMODULE> = vec![std::ptr::null_mut(); 1024];
        let mut needed = 0u32;
        let ok = EnumProcessModules(
            proc_handle,
            modules.as_mut_ptr(),
            (modules.len() * std::mem::size_of::<HMODULE>()) as u32,
            &mut needed,
        );
        if ok == 0 {
            return None;
        }
        let count = (needed as usize / std::mem::size_of::<HMODULE>()).min(modules.len());
        for &hmod in &modules[..count] {
            if hmod.is_null() {
                continue;
            }
            let mut info: MODULEINFO = std::mem::zeroed();
            if GetModuleInformation(
                proc_handle,
                hmod,
                &mut info,
                std::mem::size_of::<MODULEINFO>() as u32,
            ) == 0
            {
                continue;
            }
            let base = info.lpBaseOfDll as usize;
            let size = info.SizeOfImage as usize;
            if size < MIN_TITLE_IMAGE_SIZE {
                continue;
            }
            if let Some(found) =
                validate_mapped_candidate(base, size, DiscoverySource::PebModuleScan)
            {
                return Some(found);
            }
        }
    }
    None
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
fn scan_peb_modules() -> Option<DiscoveredTitle> {
    None
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn scan_vad_manual_maps() -> Option<DiscoveredTitle> {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
        PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, VirtualQuery,
    };

    let mut addr: usize = 0x0000_0000_0001_0000;
    let max_user: usize = 0x0000_7FFF_FFFF_0000;
    let mut steps = 0usize;

    while addr < max_user && steps < 250_000 {
        steps += 1;
        let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `VirtualQuery` safely inspects virtual address ranges.
        let ret = unsafe {
            VirtualQuery(
                addr as *const _,
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if ret == 0 || mbi.RegionSize == 0 {
            break;
        }
        let base = mbi.BaseAddress as usize;
        let alloc_base = mbi.AllocationBase as usize;
        let readable = (mbi.Protect & (PAGE_GUARD | PAGE_NOACCESS)) == 0
            && (mbi.Protect
                & (PAGE_READONLY | PAGE_READWRITE | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE))
                != 0;

        if mbi.State == MEM_COMMIT && base == alloc_base && readable && mbi.RegionSize >= 0x1000 {
            // Quick 2-byte `MZ` check before validating full PE header.
            // SAFETY: verified committed readable region of >= 4 KiB.
            let hdr = unsafe { std::slice::from_raw_parts(base as *const u8, 0x1000) };
            if &hdr[0..2] == b"MZ"
                && let Some(pe) = parse_mapped_pe_info(hdr)
                && let Some(found) = unsafe {
                    validate_mapped_candidate(base, pe.size_of_image, DiscoverySource::VadManualMap)
                }
            {
                return Some(found);
            }
        }

        match base.checked_add(mbi.RegionSize) {
            Some(next) if next > addr => addr = next,
            _ => break,
        }
    }
    None
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
fn scan_vad_manual_maps() -> Option<DiscoveredTitle> {
    None
}

/// Returns `true` if a Win32 `MEMORY_BASIC_INFORMATION.Protect` mask permits reading
/// (including copy-on-write relocated `.text`/`.data` pages: `PAGE_WRITECOPY` and
/// `PAGE_EXECUTE_WRITECOPY`).
pub const fn is_readable_protect(prot: u32) -> bool {
    const PAGE_NOACCESS: u32 = 0x01;
    const PAGE_READONLY: u32 = 0x02;
    const PAGE_READWRITE: u32 = 0x04;
    const PAGE_WRITECOPY: u32 = 0x08;
    const PAGE_EXECUTE_READ: u32 = 0x20;
    const PAGE_EXECUTE_READWRITE: u32 = 0x40;
    const PAGE_EXECUTE_WRITECOPY: u32 = 0x80;
    const PAGE_GUARD: u32 = 0x100;

    if (prot & (PAGE_GUARD | PAGE_NOACCESS)) != 0 {
        return false;
    }
    (prot
        & (PAGE_READONLY
            | PAGE_READWRITE
            | PAGE_WRITECOPY
            | PAGE_EXECUTE_READ
            | PAGE_EXECUTE_READWRITE
            | PAGE_EXECUTE_WRITECOPY))
        != 0
}

/// Returns `true` if a Win32 `MEMORY_BASIC_INFORMATION.Protect` mask permits writing.
pub const fn is_writable_protect(prot: u32) -> bool {
    const PAGE_NOACCESS: u32 = 0x01;
    const PAGE_READWRITE: u32 = 0x04;
    const PAGE_WRITECOPY: u32 = 0x08;
    const PAGE_EXECUTE_READWRITE: u32 = 0x40;
    const PAGE_EXECUTE_WRITECOPY: u32 = 0x80;
    const PAGE_GUARD: u32 = 0x100;

    if (prot & (PAGE_GUARD | PAGE_NOACCESS)) != 0 {
        return false;
    }
    (prot & (PAGE_READWRITE | PAGE_EXECUTE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_WRITECOPY))
        != 0
}

/// Capacity of the hot-path per-thread `PageCache` (512 entries eliminates per-read
/// `VirtualQuery` syscalls across active RAGE9 pools + 64 remote peds/vehicles).
pub const PAGE_CACHE_CAPACITY: usize = 512;

/// TTL for small dynamic heap regions (`< 1 MiB`) in `PageCache`.
pub const PAGE_CACHE_SMALL_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// TTL for large permanent RAGE9 pool/image regions (`>= 1 MiB`) in `PageCache`.
pub const PAGE_CACHE_LARGE_TTL: std::time::Duration = std::time::Duration::from_secs(600);

/// Threshold separating dynamic heap regions from permanent RAGE9 pool arenas (`1 MiB`).
pub const PAGE_CACHE_LARGE_REGION_BYTES: usize = 1024 * 1024;

#[cfg(all(windows, target_arch = "x86_64"))]
mod page_cache {
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use super::{
        PAGE_CACHE_CAPACITY, PAGE_CACHE_LARGE_REGION_BYTES, PAGE_CACHE_LARGE_TTL,
        PAGE_CACHE_SMALL_TTL,
    };

    const CACHE_SLOTS: usize = PAGE_CACHE_CAPACITY;
    const PAGE_SHIFT: usize = 12;

    #[derive(Copy, Clone)]
    struct CachedRegion {
        epoch: u64,
        page_key: usize,
        region_base: usize,
        region_end: usize,
        protect: u32,
        expires_at: Option<Instant>,
    }

    impl CachedRegion {
        const EMPTY: Self = Self {
            epoch: 0,
            page_key: 0,
            region_base: 0,
            region_end: 0,
            protect: 0,
            expires_at: None,
        };
    }

    static CACHE_EPOCH: AtomicU64 = AtomicU64::new(1);
    static CACHE_HITS: AtomicU64 = AtomicU64::new(0);
    static CACHE_MISSES: AtomicU64 = AtomicU64::new(0);

    thread_local! {
        static CACHE: RefCell<[CachedRegion; CACHE_SLOTS]> =
            const { RefCell::new([CachedRegion::EMPTY; CACHE_SLOTS]) };
        static LAST_HIT_SLOT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[inline]
    fn slot_index(page_key: usize) -> usize {
        // Mix high bits so contiguous 4 KiB pages and spaced pool bases distribute cleanly across 512 slots.
        (page_key ^ (page_key >> 9)) & (CACHE_SLOTS - 1)
    }

    pub fn bump_epoch() {
        CACHE_EPOCH.fetch_add(1, Ordering::Relaxed);
    }

    pub fn hits() -> u64 {
        CACHE_HITS.load(Ordering::Relaxed)
    }

    pub fn misses() -> u64 {
        CACHE_MISSES.load(Ordering::Relaxed)
    }

    /// Queries the committed region `(region_end, protect)` covering `cursor`, consulting the
    /// per-thread 512-entry `PageCache` (MRU fast-path + 512-slot hash table with 5 s / 600 s TTL)
    /// to eliminate redundant `VirtualQuery` syscalls on hot entity-sync paths.
    pub fn query_committed_region(cursor: usize) -> Option<(usize, u32)> {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEMORY_BASIC_INFORMATION, VirtualQuery,
        };

        let page_key = cursor >> PAGE_SHIFT;
        let slot = slot_index(page_key);
        let epoch = CACHE_EPOCH.load(Ordering::Relaxed);
        let now = Instant::now();

        let cached = CACHE.with(|c| {
            let table = c.borrow();
            // O(1) MRU region fast path (covers consecutive reads within the same RAGE9 pool arena).
            let mru = LAST_HIT_SLOT.with(std::cell::Cell::get);
            let mru_entry = table[mru];
            if mru_entry.epoch == epoch
                && cursor >= mru_entry.region_base
                && cursor < mru_entry.region_end
                && mru_entry.expires_at.is_some_and(|exp| now < exp)
            {
                return Some((mru_entry.region_end, mru_entry.protect));
            }
            // Direct 512-slot page lookup.
            let entry = table[slot];
            if entry.epoch == epoch
                && (entry.page_key == page_key
                    || (cursor >= entry.region_base && cursor < entry.region_end))
                && cursor < entry.region_end
                && entry.expires_at.is_some_and(|exp| now < exp)
            {
                LAST_HIT_SLOT.with(|cell| cell.set(slot));
                Some((entry.region_end, entry.protect))
            } else {
                None
            }
        });
        if let Some(hit) = cached {
            CACHE_HITS.fetch_add(1, Ordering::Relaxed);
            return Some(hit);
        }

        CACHE_MISSES.fetch_add(1, Ordering::Relaxed);
        let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `VirtualQuery` never faults on arbitrary user addresses.
        let ret = unsafe {
            VirtualQuery(
                cursor as *const _,
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if ret == 0 || mbi.State != MEM_COMMIT {
            return None;
        }
        let region_base = mbi.BaseAddress as usize;
        let region_end = region_base.checked_add(mbi.RegionSize)?;
        if region_end <= cursor {
            return None;
        }
        let protect = mbi.Protect;
        let is_large = mbi.RegionSize >= PAGE_CACHE_LARGE_REGION_BYTES;
        let ttl: Duration = if is_large {
            PAGE_CACHE_LARGE_TTL
        } else {
            PAGE_CACHE_SMALL_TTL
        };
        CACHE.with(|c| {
            c.borrow_mut()[slot] = CachedRegion {
                epoch,
                page_key,
                region_base,
                region_end,
                protect,
                expires_at: Some(now + ttl),
            };
        });
        LAST_HIT_SLOT.with(|cell| cell.set(slot));
        Some((region_end, protect))
    }
}

/// Invalidates cached `VirtualQuery` page entries across threads (called once per game tick).
pub fn bump_page_cache_epoch() {
    #[cfg(all(windows, target_arch = "x86_64"))]
    page_cache::bump_epoch();
}

/// Returns cumulative `PageCache` hits (eliminated `VirtualQuery` syscalls).
pub fn page_cache_hits() -> u64 {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        page_cache::hits()
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    {
        0
    }
}

/// Returns cumulative `PageCache` misses (`VirtualQuery` syscalls performed).
pub fn page_cache_misses() -> u64 {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        page_cache::misses()
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    {
        0
    }
}

/// Checks via cached `VirtualQuery` that `[addr, addr + len)` is entirely committed & readable
/// (including `PAGE_WRITECOPY` and `PAGE_EXECUTE_WRITECOPY`).
#[cfg(all(windows, target_arch = "x86_64"))]
pub fn is_readable_range(addr: usize, len: usize) -> bool {
    if addr == 0 || len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let mut cursor = addr;
    let mut hops = 0usize;
    while cursor < end && hops < 1024 {
        hops += 1;
        let Some((region_end, prot)) = page_cache::query_committed_region(cursor) else {
            return false;
        };
        if !is_readable_protect(prot) {
            return false;
        }
        cursor = region_end;
    }
    cursor >= end
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
pub fn is_readable_range(_addr: usize, _len: usize) -> bool {
    false
}

/// Checks via cached `VirtualQuery` that `[addr, addr + len)` is entirely committed & writable.
#[cfg(all(windows, target_arch = "x86_64"))]
pub fn is_writable_range(addr: usize, len: usize) -> bool {
    if addr == 0 || len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let mut cursor = addr;
    let mut hops = 0usize;
    while cursor < end && hops < 1024 {
        hops += 1;
        let Some((region_end, prot)) = page_cache::query_committed_region(cursor) else {
            return false;
        };
        if !is_writable_protect(prot) {
            return false;
        }
        cursor = region_end;
    }
    cursor >= end
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
pub fn is_writable_range(_addr: usize, _len: usize) -> bool {
    false
}
