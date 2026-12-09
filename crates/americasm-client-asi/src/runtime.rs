//! Self-contained multiplayer runtime core for `americasm.asi`.
//!
//! Uses ONLY `americasm_aob`, `americasm_hook`, and `americasm_proto` (zero dependency on `larp-hle` or
//! `larp-loader`). Installs AOB-resolved `CTheScripts::UpdateAll` + `scrThread::CreateThread`
//! hooks, streams local player state over LMP2 encrypted UDP, sweeps story blips on
//! `g_BlipPool`, and unhooks cleanly on `DLL_PROCESS_DETACH`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use americasm_hook::{CallSiteHook, EntryDetour, HookRegs, ffi_guard};
use americasm_nui::NuiBackendMode;
use americasm_proto::{
    AnimSync, BagTarget, BagValue, CharacterAppearance, CharacterCreateRequest, ClientEvent,
    ClientTransport, ConnectionStatus, ForceTeleport, KnownServersStore, Lmp3Capabilities,
    MpConfig, NetEntityId, PlayerId, PlayerState, ProtocolNegotiation, ServerRespawn, VehicleState,
    VoiceRange, WeaponFireEvent, WorldSyncEvent, decode_capability_tlv, negotiate_capabilities,
    normalize_server_endpoint, player_flags, vehicle_flags,
};
use americasm_scripting::{ClientWorldOp, ScriptValue, decode_script_args};
use americasm_voice::{
    AudioBackendMode, CameraListenerPose, LiveAudioConfig, LiveAudioEngine,
};

use crate::boot_spawn::{
    DEFAULT_SAVEFREE_SPAWN_POS, EngineBootOps, JustNoScriptHooks, SaveFreeBootMachine,
};
use crate::client_resources::{
    ClientResourceManager, ClientScriptFlush, EVENT_RESOURCE_HOT_RELOAD, EVENT_RESOURCE_STOPPED,
    LocalPlayerNativeState, parse_resource_event_name,
};
use crate::discovery::{
    DiscoveredTitle, DiscoverySource, ResolvedCombatVehicleSync, ResolvedExtendedSync,
    default_masterlist_url, is_readable_range, is_writable_range,
};
use crate::host_abi::{ValidatedHostAbi, is_host_ui_active};
use crate::isolation::{is_mp_enabled, resolve_config_path, resolve_identity_key_path_for};
use crate::keybinds::KeybindRegistry;
use crate::netdump::{ClientNetdumpRecorder, NetdumpDirection};
use crate::overlay_ui::{
    COL_ACCENT_BLUE, CameraProjectionSnapshot, CreatorAppearanceDraft, DEFAULT_RP_PED_MODEL,
    InWorldHudSnapshot, LoadingScreenTheme, LoadingStage, NametagRender, OverlayCommand,
    RadarBlipRender, ResmonEntryRender, WorldMarkerRender, WorldTextRender,
};
use crate::pause_ui::{PauseUiHooks, pause_ui_hooks_enabled};
use crate::stability_hooks::StabilityHooks;
use crate::story_purge::StoryPurgeHooks;
use crate::world_sync::{
    ENTITY_HANDLE_OFF, ENTITY_TYPE_OFF, ENTITY_TYPE_VEHICLE, PED_COMP_PHYSICS_SLOT,
    PED_COMP_VEHICLE_SLOT, PED_IN_VEHICLE_BIT, PED_PHYSICS_VEL_OFF, PED_VEHICLE_FLAGS_OFF,
    PED_VEHICLE_PTR_OFF, ParsedAppearance, StandaloneWorldSync, build_vehicle_seat_occupants,
    compute_local_player_flags, engine_create_coord_blip, engine_detect_local_vehicle_seat,
    engine_equip_ped_weapon, engine_is_ped_dead_or_fatal_with_ecs, engine_read_ped_health,
    engine_read_ped_weapon_hash, engine_remove_native_blip, engine_set_ped_downed,
    engine_set_ped_health, find_shot_target_hit, is_valid_world_pos, normalize_weapon_hash,
};

/// host engine world sector scale (`32.0f` per sector).
const WORLD_SECTOR_SCALE: f32 = 32.0;

/// Compass N/S/E/W blip hash preserved by the story-blip sweeper.
const BLIP_COMPASS_HASH: u32 = 0xd981_9535;
const BLIP_STRIDE: usize = 0x150;

/// Minimum occupied entries in `PED_POOL` before considering the world loaded (avoids
/// triggering story-block on loading screens per `#77`).
const WORLD_READY_MIN_PEDS: u32 = 4;

/// Continuous in-play settle duration required before enabling story purge, script blocking,
/// and `world_create_player` model swaps (prevents deadlocking native loading-screen fade-out).
const WORLD_READY_SETTLE: Duration = Duration::from_secs(5);

/// Default story/mission script program hashes blocked once `world_ready` is true and
/// `switches.disable_story_missions` is enabled.
///
/// NOTE: `0xb5dd_d565` is intentionally excluded because suppressing it on fresh/Prologue saves
/// deadlocks the native loading screen before the 3D world finishes fading in.
pub const STORY_DENY_HASHES: &[u32] = &[
    0xf024_c932,
    0x71bd_9cf7,
    0x2163_727e,
    0xf7ca_b3c1,
    0x72e7_3a29,
    0x41b6_3fe9,
    0x010a_7b89,
    0x074c_5c69,
    0x4f92_9213,
    0xc665_60e7,
];

/// Strips low 4-bit host engine pointer tags (`ptr & !0x0f`).
#[inline]
pub const fn untag_ptr(ptr: u64) -> usize {
    (ptr & !0x0f) as usize
}

/// Fast-path lock-free flag checked by `scrThread::CreateThread` detour.
static BLOCK_STORY_SCRIPTS: AtomicBool = AtomicBool::new(false);

/// Captures `CTheScripts::UpdateAll`'s `cl` argument (`cl != 0` = active/unpaused gameplay tick,
/// `cl == 0` = paused/loading) in the `before` callback so the `after` callback never reads a
/// callee-clobbered volatile `rcx` register!
static ACTIVE_SCRIPT_TICK: AtomicBool = AtomicBool::new(true);

#[allow(dead_code)]
const PROTAGONIST_JASON_HASH: u64 = 0xfbf1_dae4_1545_b75d;
#[allow(dead_code)]
const PROTAGONIST_LUCIA_HASH: u64 = 0x6b13_b6b4_3f95_9856;
const PED_COMP_VEH_ALT_SLOT: usize = 0x46;
const PED_VEH_ALT_PTR_OFF: usize = 0xda0;
const PED_VEH_ALT_FLAG_OFF: usize = 0xdb2;

/// Lock-free counter bumped by the optional AOB-resolved `weapon_fire_event_site` hook.
static PENDING_LOCAL_SHOTS: AtomicU32 = AtomicU32::new(0);

/// Fast-path gate for the Character Creator front-facing studio camera override in `cam_commit_site`.
static CREATOR_CAM_ACTIVE: AtomicBool = AtomicBool::new(false);
static CREATOR_CAM_FRAME: OnceLock<Mutex<Option<[[f32; 4]; 4]>>> = OnceLock::new();

fn set_creator_camera_override(frame: Option<[[f32; 4]; 4]>) {
    let cell = CREATOR_CAM_FRAME.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = cell.lock() {
        *guard = frame;
    }
    CREATOR_CAM_ACTIVE.store(frame.is_some(), Ordering::Release);
}

fn draft_to_parsed_appearance(d: CreatorAppearanceDraft) -> ParsedAppearance {
    ParsedAppearance {
        ped_model: d.ped_model,
        hair_style: d.hair_style,
        hair_color: d.hair_color,
        beard_style: d.beard_style,
        top_drawable: d.top_drawable,
        top_texture: d.top_texture,
        pants_drawable: d.pants_drawable,
        pants_texture: d.pants_texture,
        shoes_drawable: d.shoes_drawable,
        shoes_texture: d.shoes_texture,
        accessories_drawable: d.accessories_drawable,
        accessories_texture: d.accessories_texture,
        hair_item_hash: d.hair_item_hash,
        hair_color_item_hash: d.hair_color_item_hash,
        beard_item_hash: d.beard_item_hash,
        eyebrows_item_hash: d.eyebrows_item_hash,
        top_item_hash: d.top_item_hash,
        pants_item_hash: d.pants_item_hash,
        shoes_item_hash: d.shoes_item_hash,
        accessory_item_hash: d.accessory_item_hash,
        body_chest: d.body_chest,
        body_belly: d.body_belly,
        body_muscle: d.body_muscle,
        body_hip: d.body_hip,
        body_shoulder: d.body_shoulder,
    }
}

/// Computes a RAGE9 `camFrame` (`[Right, Forward, Up, Pos(w=0)]`) positioned directly in front
/// of the standing Character Creator ped and offset slightly left in camera space so the character
/// stands cleanly framed on the right two-thirds of the viewport (clear of the left creator panel).
pub fn build_creator_camera_frame(
    ped_pos: [f32; 3],
    cam_heading: f32,
    face_zoom: bool,
) -> [[f32; 4]; 4] {
    let h = if cam_heading.is_finite() {
        cam_heading
    } else {
        0.0
    };
    let (s, c) = h.sin_cos();
    // Ped faces `[-sin(h), cos(h), 0]` in RAGE9 (`Mat34V::from_pos_heading`).
    let ped_fwd = [-s, c, 0.0f32];
    // Camera faces opposite `ped_fwd` (looking straight at the character's front).
    let cam_fwd_xy = [-ped_fwd[0], -ped_fwd[1], 0.0f32];
    // `cam_right = normalize(cross(cam_fwd_xy, world_up))`.
    let cam_right = [cam_fwd_xy[1], -cam_fwd_xy[0], 0.0f32];

    let (dist, cam_z, look_z, side_shift) = if face_zoom {
        (0.90f32, 0.64f32, 0.62f32, -0.14f32)
    } else {
        (2.30f32, 0.30f32, 0.12f32, -0.38f32)
    };

    let cam_pos = [
        ped_pos[0] + ped_fwd[0] * dist + cam_right[0] * side_shift,
        ped_pos[1] + ped_fwd[1] * dist + cam_right[1] * side_shift,
        ped_pos[2] + cam_z,
    ];
    let target = [
        ped_pos[0] + cam_right[0] * side_shift,
        ped_pos[1] + cam_right[1] * side_shift,
        ped_pos[2] + look_z,
    ];

    let mut fwd = [
        target[0] - cam_pos[0],
        target[1] - cam_pos[1],
        target[2] - cam_pos[2],
    ];
    let flen = (fwd[0] * fwd[0] + fwd[1] * fwd[1] + fwd[2] * fwd[2]).sqrt();
    if flen > 1e-4 && flen.is_finite() {
        fwd[0] /= flen;
        fwd[1] /= flen;
        fwd[2] /= flen;
    } else {
        fwd = [0.0, -1.0, 0.0];
    }

    // `right = normalize(cross(fwd, [0, 0, 1]))`
    let mut right = [fwd[1], -fwd[0], 0.0f32];
    let rlen = (right[0] * right[0] + right[1] * right[1]).sqrt();
    if rlen > 1e-4 && rlen.is_finite() {
        right[0] /= rlen;
        right[1] /= rlen;
    } else {
        right = [1.0, 0.0, 0.0];
    }

    // `up = cross(right, fwd)`
    let up = [
        right[1] * fwd[2] - right[2] * fwd[1],
        right[2] * fwd[0] - right[0] * fwd[2],
        right[0] * fwd[1] - right[1] * fwd[0],
    ];

    [
        [right[0], right[1], right[2], 0.0],
        [fwd[0], fwd[1], fwd[2], 0.0],
        [up[0], up[1], up[2], 0.0],
        // `w = 0.0` sets RAGE9 high-precision cell sector `(0, 0)` so world pos equals `[x, y, z]`.
        [cam_pos[0], cam_pos[1], cam_pos[2], 0.0],
    ]
}

/// Fast-path lock-free stop signal for the background discovery thread.
static DETACHING: AtomicBool = AtomicBool::new(false);

/// Raw `HINSTANCE` captured atomically inside `DllMain(DLL_PROCESS_ATTACH)` without touching
/// the filesystem, heap, or mutexes under the Windows Loader Lock.
static DLL_HINST: AtomicUsize = AtomicUsize::new(0);

/// Ensures lazy `DLL_HINST` -> `dll_dir` resolution runs at most once outside `DllMain`.
static HINST_RESOLVED: AtomicBool = AtomicBool::new(false);

/// Diagnostic milestone log written inside isolated `<data-mp>/americasm_asi.log` (zero secrets).
pub const ASI_DIAG_LOG_FILENAME: &str = "americasm_asi.log";
/// Maximum size of `americasm_asi.log` in bytes before further appends are suppressed.
const MAX_DIAG_LOG_BYTES: u64 = 64 * 1024;

/// Ensures background discovery thread is spawned at most once outside `DllMain`.
static DISCOVERY_STARTED: AtomicBool = AtomicBool::new(false);

/// Ensures the 50 Hz fallback transport poll thread is spawned at most once.
static TRANSPORT_POLL_STARTED: AtomicBool = AtomicBool::new(false);

/// Appends a single timestamped milestone line to `<data-mp>/americasm_asi.log` (bounded, zero secrets).
pub fn append_diag_log(path: &Path, milestone: &str, detail: &str) {
    let Ok(safe_path) = crate::sp_isolation::guard_mp_write_path(path) else {
        return;
    };
    if let Some(parent) = safe_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(meta) = fs::metadata(&safe_path)
        && meta.len() >= MAX_DIAG_LOG_BYTES
    {
        return;
    }
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&safe_path)
    {
        let _ = writeln!(f, "[americasm.asi] {milestone}: {detail}");
    }
}

/// Truncates `<data-mp>/americasm_asi.log` cleanly on attach and writes the opening milestone.
pub fn reset_diag_log(path: &Path, detail: &str) {
    let Ok(safe_path) = crate::sp_isolation::guard_mp_write_path(path) else {
        return;
    };
    if let Some(parent) = safe_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&safe_path)
    {
        let _ = writeln!(f, "[americasm.asi] attach_begin: {detail}");
    }
}

/// Applies optional `CTA_SERVER` / `CTA_NICKNAME` environment overrides onto `cfg` so drop-in
/// cross-fork launches can specify a target server without editing `multiplayer.ini`.
pub fn apply_env_connect_overrides(
    cfg: &mut MpConfig,
    cta_server_env: Option<&str>,
    cta_nick_env: Option<&str>,
) {
    if let Some(raw) = cta_server_env {
        let norm = normalize_server_endpoint(raw);
        if !norm.is_empty() {
            cfg.server = norm;
            cfg.auto_connect = true;
        }
    }
    if let Some(raw_nick) = cta_nick_env {
        let trimmed = raw_nick.trim();
        if !trimmed.is_empty() {
            cfg.nickname = trimmed.to_owned();
        }
    }
}

/// Total SP story blips swept across the session.
static BLIPS_SWEPT: AtomicU64 = AtomicU64::new(0);

static RUNTIME: OnceLock<Mutex<AsiRuntime>> = OnceLock::new();
/// Explicit allowlist of native MP script blip handles (`[CBlip + 0x140]`) that the 1 Hz
/// story-blip sweeper (`sweep_story_blips_at`) must NEVER hide.
static MP_BLIP_ALLOWLIST: OnceLock<Mutex<HashSet<u32>>> = OnceLock::new();

fn mp_blip_allowlist_lock() -> &'static Mutex<HashSet<u32>> {
    MP_BLIP_ALLOWLIST.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Adds a native MP blip handle to [`MP_BLIP_ALLOWLIST`] so story-blip sweep preserves it.
pub fn mp_blip_allowlist_insert(handle: u32) {
    if handle == 0 {
        return;
    }
    if let Ok(mut set) = mp_blip_allowlist_lock().lock() {
        set.insert(handle);
    }
}

/// Removes a native MP blip handle from [`MP_BLIP_ALLOWLIST`].
pub fn mp_blip_allowlist_remove(handle: u32) {
    if let Ok(mut set) = mp_blip_allowlist_lock().lock() {
        set.remove(&handle);
    }
}

/// Clears all handles from [`MP_BLIP_ALLOWLIST`] (called on disconnect / detach).
pub fn mp_blip_allowlist_clear() {
    if let Ok(mut set) = mp_blip_allowlist_lock().lock() {
        set.clear();
    }
}

/// Returns `true` if `handle` is protected inside [`MP_BLIP_ALLOWLIST`].
pub fn mp_blip_allowlist_contains(handle: u32) -> bool {
    mp_blip_allowlist_lock()
        .lock()
        .is_ok_and(|set| set.contains(&handle))
}

/// Canonical gameplay controls tracked by client Lua `IsControlJustPressed(controlName)`.
pub const TRACKED_GAMEPLAY_CONTROLS: &[(&str, i32)] = &[
    ("E", 0x45),
    ("G", 0x47),
    ("L", 0x4C),
    ("TAB", 0x09),
    ("I", 0x49),
    ("M", 0x4D),
    ("ALT", 0x12),
];

/// Pure edge-detector for [`TRACKED_GAMEPLAY_CONTROLS`]: returns newly pressed controls when
/// `suppressed == false` and ALWAYS returns an empty set when `suppressed == true` (chat / F8 / NUI).
pub fn compute_control_edges_from_mask(
    prev_mask: &mut u16,
    cur_mask: u16,
    suppressed: bool,
) -> BTreeSet<String> {
    let rising = cur_mask & !*prev_mask;
    *prev_mask = cur_mask;
    let mut out = BTreeSet::new();
    if suppressed {
        return out;
    }
    for (idx, &(name, _)) in TRACKED_GAMEPLAY_CONTROLS.iter().enumerate() {
        if (rising & (1u16 << idx)) != 0 {
            out.insert(name.to_owned());
        }
    }
    out
}

fn poll_gameplay_control_edges(prev_mask: &mut u16, suppressed: bool) -> BTreeSet<String> {
    let mut cur_mask = 0u16;
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
        for (idx, &(_, vk)) in TRACKED_GAMEPLAY_CONTROLS.iter().enumerate() {
            // SAFETY: Win32 `GetAsyncKeyState` is safe to poll from any thread.
            let down = unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 };
            if down {
                cur_mask |= 1u16 << idx;
            }
        }
    }
    compute_control_edges_from_mask(prev_mask, cur_mask, suppressed)
}

/// Lock-free `HINSTANCE` recorder called strictly inside `DllMain(DLL_PROCESS_ATTACH)`.
#[inline]
pub fn record_dll_hinst(hinst: *mut core::ffi::c_void) {
    DLL_HINST.store(hinst as usize, Ordering::Release);
}

/// Resolves `dll_dir` lazily from the recorded `HINSTANCE` safely outside the Windows Loader Lock.
pub fn ensure_initialized_from_hinst() {
    if HINST_RESOLVED.swap(true, Ordering::AcqRel) {
        return;
    }
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        let raw = DLL_HINST.load(Ordering::Acquire);
        if raw != 0 {
            let dll_dir = unsafe { dll_dir_from_hmodule(raw as *mut core::ffi::c_void) };
            let _ = init_isolation(dll_dir);
        }
    }
}

/// Starts the background PEB/VAD title discovery thread safely outside `DllMain` (no-op in SP).
pub fn start_discovery_thread() -> bool {
    ensure_initialized_from_hinst();
    let (enabled, dll_dir, masterlist_url) = {
        let Ok(mut rt) = runtime_lock().lock() else {
            return false;
        };
        if !rt.enabled {
            rt.enabled = is_mp_enabled(rt.dll_dir.as_deref());
        }
        (rt.enabled, rt.dll_dir.clone(), rt.masterlist_url.clone())
    };
    if !enabled {
        return false;
    }
    pin_self_module();
    crate::diag_log::init_session(dll_dir.as_deref(), is_host_ui_active(), &masterlist_url);
    if DISCOVERY_STARTED.swap(true, Ordering::AcqRel) {
        return true;
    }
    let spawned = std::thread::Builder::new()
        .name("cta-mp-discovery".to_owned())
        .spawn(|| {
            crate::diag_log::log("autostart", "background PEB/VAD discovery thread started");
            if let Ok(rt) = runtime_lock().lock() {
                let log_path = rt.diag_log_path();
                append_diag_log(
                    &log_path,
                    "autostart",
                    "background PEB/VAD discovery thread started",
                );
            }
            while !is_detaching() {
                if let Ok(rt) = runtime_lock().lock()
                    && rt.is_attached()
                {
                    break;
                }
                if let Some(title) = crate::discovery::discover_title_in_process() {
                    let _ = attach_discovered(title);
                    break;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        });
    spawned.is_ok()
}

/// Spawns a lightweight 20 ms (`50 Hz`) background transport poll & UDP heartbeat thread that keeps
/// `ClientTransport` handshaking, ACKing, and sending unblocked keepalives whenever `tick_hook`
/// is unavailable OR has not fired within the last 80 ms (e.g. during loading screens or brief
/// streaming hitches), preventing false server timeout kicks.
/// Terminates cleanly as soon as [`is_detaching`] becomes `true`.
pub fn spawn_transport_poll_thread() -> bool {
    if TRANSPORT_POLL_STARTED.swap(true, Ordering::AcqRel) {
        return true;
    }
    let spawned = std::thread::Builder::new()
        .name("cta-mp-net-poll".to_owned())
        .spawn(|| {
            while !is_detaching() {
                std::thread::sleep(Duration::from_millis(20));
                if is_detaching() {
                    break;
                }
                let (should_bg_poll, should_keepalive) = runtime_lock()
                    .try_lock()
                    .map(|rt| {
                        let hitch = rt.tick_hook.is_none()
                            || rt
                                .last_script_tick
                                .is_none_or(|t| t.elapsed() >= Duration::from_millis(80));
                        let connecting = rt.transport.status() == ConnectionStatus::Connecting;
                        let connected = rt.transport.status() == ConnectionStatus::Connected;
                        (rt.enabled && (hitch || connecting), rt.enabled && connected && hitch)
                    })
                    .unwrap_or((false, false));
                if !should_bg_poll && !should_keepalive {
                    continue;
                }
                drain_overlay_commands();
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    if should_keepalive {
                        let _ = rt.transport.send_keepalive_heartbeat(Instant::now());
                    }
                    if should_bg_poll {
                        poll_transport_and_events(&mut rt);
                    }
                }
            }
        });
    if spawned.is_err() {
        TRANSPORT_POLL_STARTED.store(false, Ordering::Release);
        return false;
    }
    true
}

/// Evaluates whether 48 kHz Opus voice is enabled (defaults `true` unless `CTA_MP_VOICE=0|false`).
pub fn voice_enabled_from_env(env_val: Option<&str>) -> bool {
    !matches!(
        env_val.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "no" | "off")
    )
}

/// Initializes a 48 kHz Opus [`LiveAudioEngine`] when `enable_voice` is `true`.
/// Uses [`AudioBackendMode::AutoWasapi`] in production (falling back cleanly to headless if no
/// audio device is available) and returns `None` when voice is disabled.
pub fn init_voice_engine(
    enable_voice: bool,
    backend_mode: AudioBackendMode,
) -> Option<LiveAudioEngine> {
    if !enable_voice {
        return None;
    }
    Some(LiveAudioEngine::new(LiveAudioConfig {
        backend_mode,
        ..LiveAudioConfig::default()
    }))
}

/// Post-handshake encrypted event advertising V3 client `Lmp3Capabilities::ALL_KNOWN.bits()`.
pub const EVENT_LMP3_HELLO: &str = "__americasm:lmp3:hello";

/// Server reply event carrying negotiated `Lmp3Capabilities::bits()` (ignored by legacy V2 servers).
pub const EVENT_LMP3_ACK: &str = "__americasm:lmp3:ack";

/// Encodes client `Lmp3Capabilities` for `"__americasm:lmp3:hello"` (`0x<hex>`).
pub fn encode_lmp3_hello_payload(caps: Lmp3Capabilities) -> Vec<u8> {
    format!("0x{:x}", caps.bits()).into_bytes()
}

/// Decodes a capability bitmask from `"__americasm:lmp3:ack"` payload bytes, supporting ASCII
/// `0x<hex>`, ASCII decimal, 10-byte `L3` TLV, raw 8-byte LE `u64`, and encoded script args.
pub fn parse_lmp3_caps_payload(payload: &[u8]) -> Option<Lmp3Capabilities> {
    if payload.is_empty() {
        return None;
    }
    if payload.len() == americasm_proto::LMP3_CAP_TLV_LEN
        && payload[0..2] == americasm_proto::LMP3_CAP_TLV_MAGIC
        && let Ok(caps) = decode_capability_tlv(payload)
    {
        return Some(caps);
    }
    if let Ok(text) = std::str::from_utf8(payload) {
        let trimmed = text.trim();
        if let Some(hex) = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
            && let Ok(bits) = u64::from_str_radix(hex, 16)
        {
            return Some(Lmp3Capabilities::from_raw(bits));
        }
        if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit())
            && let Ok(bits) = trimmed.parse::<u64>()
        {
            return Some(Lmp3Capabilities::from_raw(bits));
        }
        if !trimmed.is_empty()
            && trimmed.len() <= 16
            && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
            && let Ok(bits) = u64::from_str_radix(trimmed, 16)
        {
            return Some(Lmp3Capabilities::from_raw(bits));
        }
    }
    if payload.len() == 8 {
        let raw = u64::from_le_bytes([
            payload[0], payload[1], payload[2], payload[3], payload[4], payload[5], payload[6],
            payload[7],
        ]);
        return Some(Lmp3Capabilities::from_raw(raw));
    }
    if let Ok(args) = decode_script_args(payload) {
        match args.first() {
            Some(ScriptValue::Int(v)) if *v >= 0 => {
                return Some(Lmp3Capabilities::from_raw(*v as u64));
            }
            Some(ScriptValue::Str(s)) => return parse_lmp3_caps_payload(s.as_bytes()),
            _ => {}
        }
    }
    None
}

/// Applies an incoming `"__americasm:lmp3:ack"` payload against client `Lmp3Capabilities`.
pub fn apply_lmp3_ack(
    client_caps: Lmp3Capabilities,
    payload: &[u8],
) -> Option<ProtocolNegotiation> {
    let server_caps = parse_lmp3_caps_payload(payload)?;
    Some(negotiate_capabilities(client_caps, server_caps))
}

/// Counts active remote entities across OneSync scope tiers (`Near <= 40m`, `Mid <= 120m`, `Far <= 300m`).
pub fn compute_scope_tier_counts(
    local_pos: [f32; 3],
    remote_peds: &[(PlayerId, PlayerState)],
    remote_vehs: &[(NetEntityId, VehicleState)],
) -> (u32, u32, u32) {
    let mut near = 0u32;
    let mut mid = 0u32;
    let mut far = 0u32;
    let mut classify = |pos: [f32; 3]| {
        let dx = pos[0] - local_pos[0];
        let dy = pos[1] - local_pos[1];
        let dz = pos[2] - local_pos[2];
        let d2 = dx * dx + dy * dy + dz * dz;
        if !d2.is_finite() {
            return;
        }
        if d2 <= 40.0 * 40.0 {
            near += 1;
        } else if d2 <= 120.0 * 120.0 {
            mid += 1;
        } else if d2 <= 300.0 * 300.0 {
            far += 1;
        }
    };
    for (_, st) in remote_peds {
        classify(st.pos);
    }
    for (_, vst) in remote_vehs {
        classify(vst.pos);
    }
    (near, mid, far)
}

/// Builds a 3D Voice v2 [`CameraListenerPose`] from a live `grcViewport` camera snapshot when
/// available, falling back cleanly to the local player's position and heading.
pub fn camera_listener_pose(
    cam: Option<CameraProjectionSnapshot>,
    fallback_pos: [f32; 3],
    fallback_heading: f32,
) -> CameraListenerPose {
    if let Some(c) = cam
        && c.cam_pos.iter().all(|v| v.is_finite())
        && c.cam_fwd.iter().all(|v| v.is_finite())
    {
        let f = c.cam_fwd;
        let len_sq = f[0] * f[0] + f[1] * f[1] + f[2] * f[2];
        if len_sq > 1e-6 {
            let inv = 1.0 / len_sq.sqrt();
            let fwd = [f[0] * inv, f[1] * inv, f[2] * inv];
            let world_up = [0.0f32, 0.0, 1.0];
            let right = [
                fwd[1] * world_up[2] - fwd[2] * world_up[1],
                fwd[2] * world_up[0] - fwd[0] * world_up[2],
                fwd[0] * world_up[1] - fwd[1] * world_up[0],
            ];
            let up = [
                right[1] * fwd[2] - right[2] * fwd[1],
                right[2] * fwd[0] - right[0] * fwd[2],
                right[0] * fwd[1] - right[1] * fwd[0],
            ];
            return CameraListenerPose::new(c.cam_pos, fwd, right, up);
        }
    }
    CameraListenerPose::from_pos_heading(fallback_pos, fallback_heading)
}

pub struct AsiRuntime {
    dll_dir: Option<PathBuf>,
    host_abi: Option<ValidatedHostAbi>,
    host_tick_registered: bool,
    enabled: bool,
    title: Option<DiscoveredTitle>,
    config_path: Option<PathBuf>,
    config: MpConfig,
    masterlist_url: String,
    enable_voice: bool,
    voice: Option<LiveAudioEngine>,
    voice_ptt: bool,
    voice_range: VoiceRange,
    voice_radio_freq: u32,
    transport: ClientTransport,
    world_sync: StandaloneWorldSync,
    resources: ClientResourceManager,
    pending_despawn_all: bool,
    pending_respawn: Option<ServerRespawn>,
    pending_force_teleport: Option<ForceTeleport>,
    pending_local_health: Option<(f32, bool)>,
    pending_local_weapon: Option<u32>,
    pending_open_creator: bool,
    creator_auto_swapped: bool,
    creator_anchor: Option<([f32; 3], f32)>,
    creator_ped_yaw: f32,
    creator_face_zoom: bool,
    creator_frozen_ped: usize,
    creator_preview_appearance: Option<ParsedAppearance>,
    creator_preview_dirty: bool,
    local_driven_veh: Option<(u64, NetEntityId, Instant, usize)>,
    local_health: f32,
    local_downed: bool,
    local_shot_seq: u32,
    last_local_shot_at: Option<Instant>,
    prev_fire_key_down: bool,
    tick_hook: Option<CallSiteHook>,
    script_hook: Option<EntryDetour>,
    veh_spawn_gate_hook: Option<CallSiteHook>,
    weapon_fire_hook: Option<CallSiteHook>,
    cam_commit_hook: Option<CallSiteHook>,
    create_player_sync_req_hook: Option<CallSiteHook>,
    pause_ui_hooks: Option<PauseUiHooks>,
    story_purge_hooks: Option<StoryPurgeHooks>,
    just_no_script_hooks: Option<JustNoScriptHooks>,
    stability_hooks: Option<StabilityHooks>,
    native_invoker: Option<crate::native_invoker::NativeInvoker>,
    boot_machine: Option<SaveFreeBootMachine>,
    last_state_send: Instant,
    last_voice_mix: Instant,
    last_blip_sweep: Instant,
    last_veh_pop_sync: Instant,
    last_health_log: Instant,
    last_script_tick: Option<Instant>,
    connected_at: Option<Instant>,
    last_connected_endpoint: String,
    last_connected_server_name: String,
    entered_world_notified: bool,
    last_loading_theme: Option<LoadingScreenTheme>,
    world_ready: bool,
    world_ready_since: Option<Instant>,
    character_locked: bool,
    last_error: Option<String>,
    scratch_remote_peds: Vec<(PlayerId, PlayerState)>,
    scratch_remote_vehs: Vec<(NetEntityId, VehicleState)>,
    scratch_speaker_positions: HashMap<PlayerId, [f32; 3]>,
    active_speakers: HashMap<PlayerId, Instant>,
    script_to_native_blips: HashMap<u32, u32>,
    prev_control_keys_down: u16,
    negotiated_lmp3_caps: Lmp3Capabilities,
    keybinds: KeybindRegistry,
    netdump: ClientNetdumpRecorder,
    netdump_tick: u32,
}

// SAFETY: `AsiRuntime` is strictly synchronized behind the global `RUNTIME` `Mutex`.
unsafe impl Send for AsiRuntime {}

impl AsiRuntime {
    fn new() -> Self {
        let now = Instant::now();
        let voice_env = std::env::var("AMERICASM_VOICE")
            .ok()
            .or_else(|| std::env::var("CTA_MP_VOICE").ok());
        let enable_voice = voice_enabled_from_env(voice_env.as_deref());
        Self {
            dll_dir: None,
            host_abi: None,
            host_tick_registered: false,
            enabled: false,
            title: None,
            config_path: None,
            config: MpConfig::default(),
            masterlist_url: default_masterlist_url(),
            enable_voice,
            voice: None,
            voice_ptt: false,
            voice_range: VoiceRange::Normal,
            voice_radio_freq: 0,
            transport: ClientTransport::new(),
            world_sync: StandaloneWorldSync::new(),
            resources: ClientResourceManager::new(),
            pending_despawn_all: false,
            pending_respawn: None,
            pending_force_teleport: None,
            pending_local_health: None,
            pending_local_weapon: None,
            pending_open_creator: false,
            creator_auto_swapped: false,
            creator_anchor: None,
            creator_ped_yaw: 0.0,
            creator_face_zoom: false,
            creator_frozen_ped: 0,
            creator_preview_appearance: None,
            creator_preview_dirty: false,
            local_driven_veh: None,
            local_health: 100.0,
            local_downed: false,
            local_shot_seq: 0,
            last_local_shot_at: None,
            prev_fire_key_down: false,
            tick_hook: None,
            script_hook: None,
            veh_spawn_gate_hook: None,
            weapon_fire_hook: None,
            cam_commit_hook: None,
            create_player_sync_req_hook: None,
            pause_ui_hooks: None,
            story_purge_hooks: None,
            just_no_script_hooks: None,
            stability_hooks: None,
            native_invoker: None,
            boot_machine: None,
            last_state_send: now,
            last_voice_mix: now,
            last_blip_sweep: now,
            last_veh_pop_sync: now,
            last_health_log: now,
            last_script_tick: None,
            connected_at: None,
            last_connected_endpoint: String::new(),
            last_connected_server_name: String::new(),
            entered_world_notified: false,
            last_loading_theme: None,
            world_ready: false,
            world_ready_since: None,
            character_locked: false,
            last_error: None,
            scratch_remote_peds: Vec::new(),
            scratch_remote_vehs: Vec::new(),
            scratch_speaker_positions: HashMap::new(),
            active_speakers: HashMap::new(),
            script_to_native_blips: HashMap::new(),
            prev_control_keys_down: 0,
            negotiated_lmp3_caps: Lmp3Capabilities::NONE,
            keybinds: KeybindRegistry::new(),
            netdump: ClientNetdumpRecorder::default(),
            netdump_tick: 0,
        }
    }

    fn data_mp_dir(&self) -> PathBuf {
        self.effective_config_path()
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| crate::isolation::resolve_data_dir(self.dll_dir.as_deref()))
    }

    fn protocol_mode_label(&self) -> &'static str {
        if self.negotiated_lmp3_caps.is_empty() {
            "LMP2"
        } else {
            "LMP3"
        }
    }

    /// Lazily initializes `cta-voice` (48 kHz Opus + WASAPI with headless fallback) ONLY when
    /// MP is active and `enable_voice` is true (never touches audio hardware in dormant SP!).
    fn ensure_voice_initialized(&mut self) {
        if !self.enabled || !self.enable_voice || self.voice.is_some() {
            return;
        }
        if let Some(mut eng) = init_voice_engine(true, AudioBackendMode::AutoWasapi) {
            eng.set_push_to_talk(self.voice_ptt);
            eng.set_range(self.voice_range);
            eng.set_radio_freq(self.voice_radio_freq);
            self.voice = Some(eng);
        }
    }

    pub fn is_attached(&self) -> bool {
        self.title.is_some()
    }

    pub fn masterlist_url(&self) -> &str {
        &self.masterlist_url
    }

    pub fn status_json(&self) -> String {
        let sum = self.transport.summary();
        let identity = self.transport.identity_id().map_or("", |id| id.as_str());
        let source = self.title.map_or("none", |t| t.source.as_str());
        let base = self.title.map_or(0, |t| t.base);
        let local_id = sum.local_player_id.map_or(0, |p| p.raw());
        let pause_ui_hook_count = self
            .pause_ui_hooks
            .as_ref()
            .map_or(0, PauseUiHooks::installed_count);
        let world_sync_ready = self.title.is_some_and(|t| t.world_sync.is_some());
        let (voice_live, voice_headless) = self.voice.as_ref().map_or((false, false), |v| {
            let st = v.status();
            (st.capture_live || st.playback_live, st.headless)
        });
        let err = sum
            .last_error
            .as_deref()
            .or(self.last_error.as_deref())
            .unwrap_or("");
        format!(
            r#"{{"enabled":{},"attached":{},"discovery_source":"{}","title_base":"0x{:016x}","status":"{}","protocol":"{}","lmp3_caps":{},"encrypted":{},"identity_id":"{}","character_locked":{},"local_player_id":{},"player_count":{},"max_players":{},"server_profile":"{}","rtt_ms":{},"rx_packets_per_sec":{},"server":"{}","masterlist_url":"{}","host_ui_active":{},"overlay_active":{},"voice_enabled":{},"voice_live":{},"voice_headless":{},"voice_ptt":{},"blips_swept":{},"world_sync_ready":{},"remote_peds":{},"remote_vehicles":{},"pause_ui_hooks":{},"pause_tabs_hidden":{},"map_rails_hidden":{},"pause_apps_blocked":{},"last_error":"{}"}}"#,
            self.enabled,
            self.title.is_some(),
            source,
            base,
            sum.status.as_str(),
            self.protocol_mode_label(),
            self.negotiated_lmp3_caps.bits(),
            self.transport.is_encrypted(),
            escape_json(identity),
            self.character_locked,
            local_id,
            sum.player_count,
            sum.max_players,
            sum.server_profile.as_str(),
            sum.rtt_ms,
            sum.rx_packets_per_sec,
            escape_json(&self.config.server),
            escape_json(&self.masterlist_url),
            is_host_ui_active(),
            crate::overlay_d3d12::is_overlay_active(),
            self.enable_voice,
            voice_live,
            voice_headless,
            self.voice_ptt,
            BLIPS_SWEPT.load(Ordering::Relaxed),
            world_sync_ready,
            self.world_sync.active_ped_count(),
            self.world_sync.active_vehicle_count(),
            pause_ui_hook_count,
            crate::pause_ui::tabs_hidden_count(),
            crate::pause_ui::rails_hidden_count(),
            crate::pause_ui::blocked_apps_count(),
            escape_json(err),
        )
    }

    fn effective_config_path(&self) -> PathBuf {
        if let Some(ref cfg) = self.config_path {
            return cfg.clone();
        }
        if let Some(ref abi) = self.host_abi
            && let Some(ref dir) = abi.data_mp_dir
        {
            return dir.join(crate::isolation::CONFIG_FILENAME);
        }
        resolve_config_path(self.dll_dir.as_deref())
    }

    fn resolved_identity_path(&self) -> PathBuf {
        let cfg = self.effective_config_path();
        resolve_identity_key_path_for(&cfg)
    }

    fn diag_log_path(&self) -> PathBuf {
        let cfg = self.effective_config_path();
        match cfg.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir.join(ASI_DIAG_LOG_FILENAME),
            _ => PathBuf::from(ASI_DIAG_LOG_FILENAME),
        }
    }

    /// Loads or generates the persistent Ed25519 `identity.key` beside `multiplayer.ini` /
    /// `data-mp` (matching R22/R23). Never called when dormant in singleplayer (`!enabled`).
    fn ensure_identity_loaded(&mut self) {
        if self.transport.identity_id().is_some() {
            return;
        }
        let raw_key_path = self.resolved_identity_path();
        let key_path = match crate::sp_isolation::guard_mp_write_path(&raw_key_path) {
            Ok(p) => p,
            Err(err) => {
                self.last_error = Some(format!("identity path rejected: {err}"));
                return;
            }
        };
        if let Err(err) = self.transport.load_or_create_identity(&key_path) {
            self.last_error = Some(format!("identity load failed: {err}"));
        }
    }
}

/// Performs DNS resolution, Ed25519 identity loading, TOFU `known_servers.json` lookup,
/// UDP socket bind, and initial LMP2 handshake packet send **completely outside `RUNTIME` mutex**
/// so network/DNS stalls NEVER contend with the game main thread's `on_script_tick`!
pub fn connect_transport_unlocked(
    key_path: &Path,
    server_addr: &str,
    nickname: &str,
    ped_model: u64,
) -> Result<ClientTransport, String> {
    let safe_key_path = crate::sp_isolation::guard_mp_write_path(key_path)?;
    let normalized = normalize_server_endpoint(server_addr);
    let mut transport = ClientTransport::new();
    if let Err(err) = transport.load_or_create_identity(&safe_key_path) {
        tracing::error!(%err, path = %safe_key_path.display(), "asi: aborting connect after identity.key load failure");
        return Err(format!(
            "failed to load or create persistent identity at '{}': {err}",
            safe_key_path.display()
        ));
    }
    let known_path =
        crate::sp_isolation::guard_mp_write_path(&safe_key_path.with_file_name("known_servers.json"))?;
    transport.set_known_servers_path(&known_path);
    let pinned = KnownServersStore::load(&known_path)
        .ok()
        .and_then(|store| store.get(&normalized).copied());
    let res = if let Some(expected_pub) = pinned {
        transport.connect_pinned(&normalized, nickname, ped_model, expected_pub)
    } else {
        transport.connect(&normalized, nickname, ped_model)
    };
    res.map(|()| transport).map_err(|e| e.to_string())
}

pub fn runtime_lock() -> &'static Mutex<AsiRuntime> {
    RUNTIME.get_or_init(|| Mutex::new(AsiRuntime::new()))
}

/// Initializes `dll_dir` and evaluates the strict SP isolation gate.
pub fn init_isolation(dll_dir: Option<PathBuf>) -> bool {
    let enabled = is_mp_enabled(dll_dir.as_deref());
    if let Ok(mut rt) = runtime_lock().lock() {
        rt.dll_dir = dll_dir;
        rt.enabled = enabled;
    }
    enabled
}

/// Applies a validated [`ValidatedHostAbi`] handoff from an emulator fork:
/// - Records optional `data_mp_dir`; wires `near_alloc` and `register_tick_cb` only when MP is enabled.
/// - Installs the MP-only VEH crash handler into `<data_mp_dir>/asi-crash.log` when MP is enabled.
/// - If `module_base` & `module_size` were provided, attaches immediately via Layer 1; otherwise
///   leaves PEB/VAD discovery active as fallback and returns `true`.
pub fn init_host_abi(abi: ValidatedHostAbi) -> bool {
    ensure_initialized_from_hinst();
    let module_span = abi.module_base;
    let register_tick = abi.register_tick_cb;
    let near_alloc = abi.near_alloc;
    let (enabled, crash_dir) = {
        let Ok(mut rt) = runtime_lock().lock() else {
            return false;
        };
        if !rt.enabled {
            rt.enabled = is_mp_enabled(rt.dll_dir.as_deref());
        }
        if let Some(ref dir) = abi.data_mp_dir {
            rt.config_path = Some(dir.join(crate::isolation::CONFIG_FILENAME));
        }
        rt.host_abi = Some(abi);
        if rt.enabled {
            let cfg_path = rt.effective_config_path();
            (true, cfg_path.parent().map(Path::to_path_buf))
        } else {
            (false, None)
        }
    };

    // SP dormancy: never wire the near-allocator or a host tick callback unless MP is enabled.
    if enabled {
        pin_self_module();
        // Wire `HostAbi::near_alloc` directly into `cta-hook`'s ±2 GiB trampoline allocator!
        americasm_hook::register_near_allocator(near_alloc);
    }
    if let Some(dir) = crash_dir {
        let _ = crate::crash::install_veh_crash_handler(&dir);
    }
    if enabled && let Some(reg_fn) = register_tick {
        // SAFETY: host supplied a valid C-ABI `register_tick_cb` in `HostAbi`.
        let ok = unsafe { reg_fn(on_host_tick, 0) };
        if ok && let Ok(mut rt) = runtime_lock().lock() {
            rt.host_tick_registered = true;
        }
    }
    if let Some((base, size)) = module_span {
        return try_attach_host(base, size);
    }
    true
}

/// Host-supplied tick callback invoked when an emulator fork registers via `HostAbi::register_tick_cb`.
extern "C" fn on_host_tick(_user: usize) {
    ffi_guard("asi::on_host_tick", (), || run_script_tick_inner(false));
}

/// Attaches the standalone runtime to a discovered host engine title module, installs AOB-resolved
/// `americasm_hook` hooks, loads isolated `multiplayer.ini` + `identity.key`, and optionally
/// auto-connects over LMP2 encrypted UDP.
pub fn attach_discovered(title: DiscoveredTitle) -> bool {
    let (diag_log, auto_connect_params) = {
        let Ok(mut rt) = runtime_lock().lock() else {
            return false;
        };
        if !rt.enabled {
            // Re-check env vars in case `cta_mp_attach` was called directly without `DllMain`.
            rt.enabled = is_mp_enabled(rt.dll_dir.as_deref());
            if !rt.enabled {
                return false;
            }
        }
        pin_self_module();
        if rt.title.is_some() {
            return true;
        }
        crate::diag_log::init_session(
            rt.dll_dir.as_deref(),
            is_host_ui_active(),
            &rt.masterlist_url,
        );
        // When running inside a host fork that already provides built-in MP engine hooks + UI
        // (`CTA_MP_HOST_UI_ACTIVE=1`), stay 100% dormant so we NEVER collide with the host's
        // script-tick / pause-UI hook sites (`#602`).
        if is_host_ui_active() {
            crate::diag_log::log(
                "attach_yield",
                "host_ui_active=true: yielding all engine and overlay hooks to built-in host MP",
            );
            return false;
        }
        crate::diag_log::log(
            "attach_begin",
            &format!(
                "source={} base=0x{:016x} size=0x{:x} world_sync={} pause_ui={}",
                title.source.as_str(),
                title.base,
                title.size,
                title.world_sync.is_some(),
                title.pause_ui.is_some()
            ),
        );

        let ini_path = rt.effective_config_path();
        rt.config = MpConfig::load_or_default(&ini_path);
        let env_server = std::env::var("AMERICASM_SERVER")
            .ok()
            .or_else(|| std::env::var("CTA_SERVER").ok());
        let env_nick = std::env::var("AMERICASM_NICKNAME")
            .ok()
            .or_else(|| std::env::var("CTA_NICKNAME").ok());
        apply_env_connect_overrides(&mut rt.config, env_server.as_deref(), env_nick.as_deref());
        let diag_log = ini_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or_else(
                || PathBuf::from(ASI_DIAG_LOG_FILENAME),
                |dir| dir.join(ASI_DIAG_LOG_FILENAME),
            );
        reset_diag_log(
            &diag_log,
            &format!(
                "source={} base=0x{:016x} size=0x{:x} world_sync={}",
                title.source.as_str(),
                title.base,
                title.size,
                title.world_sync.is_some()
            ),
        );
        append_diag_log(
            &diag_log,
            "aob_resolved",
            &format!(
                "tick_rva=0x{:x} create_thread_rva=0x{:x} pause_ui={} sfb={} stab={} loco={}",
                title.resolved.script_tick_call_site,
                title.resolved.scr_create_thread,
                title.pause_ui.is_some(),
                title.save_free_boot.resolved_count(),
                title.stability_hooks.resolved_count(),
                title.extended_sync.task_goto_point_ctor.is_some(),
            ),
        );

        if let Some(mp_dir) = ini_path.parent() {
            let _ = crate::crash::install_veh_crash_handler(mp_dir);
            let known_path = mp_dir.join("known_servers.json");
            crate::overlay_d3d12::configure_known_servers_path(&known_path);
        }
        crate::overlay_d3d12::set_live_camera_source(Some((title.base, title.world_3d_sync)));
        crate::crash::set_title_span(title.base, title.size);
        rt.config_path = Some(ini_path);
        rt.ensure_identity_loaded();

        let tick_site = title.base + title.resolved.script_tick_call_site;
        let create_thread = title.base + title.resolved.scr_create_thread;

        // Install main-thread script tick `after` hook via `americasm_hook` unless host already
        // registered a tick callback. Non-fatal on failure: fallback 50 Hz poll thread keeps
        // LMP2 transport & standalone overlay 100% functional on any fork!
        let tick_hook = if rt.host_tick_registered {
            append_diag_log(&diag_log, "tick_hook", "host_abi_callback");
            crate::diag_log::log("tick_hook", "host_abi_callback");
            None
        } else {
            match unsafe {
                CallSiteHook::install_before_after(
                    tick_site,
                    on_script_tick_before,
                    on_script_tick_after,
                    0,
                )
            } {
                Ok(h) => {
                    append_diag_log(&diag_log, "tick_hook", "installed");
                    crate::diag_log::log("tick_hook", "installed");
                    Some(h)
                }
                Err(err) => {
                    tracing::warn!(%err, "tick CallSiteHook failed; continuing with 50 Hz background transport poll");
                    append_diag_log(&diag_log, "tick_hook", &format!("fallback_bg_poll ({err})"));
                    crate::diag_log::log("tick_hook", &format!("fallback_bg_poll ({err})"));
                    None
                }
            }
        };

        // Install `scrThread::CreateThread` entry detour via `americasm_hook`.
        let script_hook = match unsafe { EntryDetour::install(create_thread, on_create_thread, 0) }
        {
            Ok(h) => Some(h),
            Err(err) => {
                tracing::warn!(%err, "optional scrThread::CreateThread detour failed; continuing");
                None
            }
        };

        // Install opt-in R20 Pause Menu SP-tab & left Map Filter rail hooks ONLY when enabled via
        // `SpDisableSwitches` and AOB-resolved cleanly (0 hooks installed if opted out!).
        let pause_ui_hooks = if pause_ui_hooks_enabled(&rt.config.switches)
            && let Some(ref resolved_ui) = title.pause_ui
        {
            // SAFETY: `title.base` and `resolved_ui` were uniquely AOB-verified in `.text`.
            unsafe { PauseUiHooks::install(title.base, resolved_ui, &rt.config.switches) }
        } else {
            None
        };

        // Install AOB-resolved SP Story Purge & SP currency wallet hide hooks.
        let story_purge_hooks = unsafe {
            StoryPurgeHooks::install(
                title.base,
                &title.extended_sync,
                title.pause_ui.as_ref(),
                &rt.config.switches,
            )
        };
        crate::diag_log::log(
            "story_purge_hooks",
            &format!("installed={}", story_purge_hooks.installed_count()),
        );

        // Install early Save-Free Native RAGE9 Boot `JustNoScript` hooks (MP-only, SP dormant).
        let just_no_script_hooks = unsafe {
            JustNoScriptHooks::install(title.base, &title.save_free_boot, rt.enabled)
        };

        // Install V2 playtest stability hooks (`PED_POOL` & `ENT2_POOL` compaction + `fwTimer` 1.0 lock).
        let stability_hooks = unsafe {
            StabilityHooks::install(
                title.base,
                &title.resolved,
                &title.stability_hooks,
                rt.enabled,
            )
        };

        // Install panic-safe, SP-dormant RAGE9 script-VM native invoker hook (non-fatal if absent).
        let native_invoker = unsafe {
            crate::native_invoker::NativeInvoker::install(
                title.base,
                title.extended_sync.script_vm_native_dispatch_site,
                rt.enabled,
            )
        };

        // Initialize the bounded non-blocking Save-Free Boot state machine when save-free AOBs resolved.
        // Derive a deterministic non-colliding ring slot from nickname (falling back to PID) so
        // simultaneous local players (PlayerOne, PlayerTwo, PlayerThree) never stack on frame 1.
        let mut nick_hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in rt.config.nickname.as_bytes() {
            nick_hash ^= u64::from(*b);
            nick_hash = nick_hash.wrapping_mul(0x0100_0000_01b3);
        }
        let spawn_slot = if rt.config.nickname.is_empty() || rt.config.nickname == "Player" {
            (std::process::id() as usize) % 12
        } else {
            (nick_hash as usize) % 12
        };
        let spawn_angle = (spawn_slot as f32) * (std::f32::consts::TAU / 12.0);
        let initial_spawn_pos = [
            DEFAULT_SAVEFREE_SPAWN_POS[0] + spawn_angle.cos() * 2.0,
            DEFAULT_SAVEFREE_SPAWN_POS[1] + spawn_angle.sin() * 2.0,
            DEFAULT_SAVEFREE_SPAWN_POS[2],
        ];
        let boot_machine = if title.save_free_boot.resolved_count() > 0 {
            let mut bm = SaveFreeBootMachine::new(
                initial_spawn_pos,
                rt.config.ped_model,
                Instant::now(),
            );
            // Set `g_DefaultSpawnPos` as early as possible before `CGame::InitSession` spawns LOCAL_PLAYER.
            let mut ops = EngineBootOps::new(&title);
            let _ = bm.step(&mut ops, Instant::now());
            Some(bm)
        } else {
            None
        };

        // Install OneSync ambient vehicle gate hook at `CVehicleFactory::CreateVehicle + 8`
        // (`call ValidateVehicleParams`; setting `rax = 0` triggers engine's own `test al, al; jz return_null`).
        let veh_gate_site = title.base + title.resolved.create_vehicle + 8;
        let veh_spawn_gate_hook = if read_u8_safe(veh_gate_site) == Some(0xE8) {
            match unsafe {
                CallSiteHook::install_after(veh_gate_site, on_vehicle_validate_after, 0)
            } {
                Ok(h) => {
                    crate::diag_log::log("veh_spawn_gate_hook", "installed");
                    Some(h)
                }
                Err(err) => {
                    tracing::warn!(%err, "optional ambient vehicle gate hook failed; continuing");
                    None
                }
            }
        } else {
            None
        };

        // Install optional AOB-resolved `weapon_fire_event_site` hook for instant local shot reporting.
        let weapon_fire_hook = if let Some(fire_rva) = title.combat_veh_sync.weapon_fire_event_site
            && read_u8_safe(title.base + fire_rva) == Some(0xE8)
        {
            match unsafe {
                CallSiteHook::install_after(title.base + fire_rva, on_weapon_fire_after, 0)
            } {
                Ok(h) => {
                    crate::diag_log::log("weapon_fire_hook", "installed");
                    Some(h)
                }
                Err(err) => {
                    tracing::warn!(%err, "optional weapon_fire_event_site hook failed; using fallback");
                    None
                }
            }
        } else {
            None
        };

        // Install optional AOB-resolved `cam_commit_site` hook for the Character Creator front studio camera.
        let cam_commit_hook = if let Some(cam_rva) = title.world_3d_sync.cam_commit_site
            && read_u8_safe(title.base + cam_rva) == Some(0xE8)
        {
            match unsafe {
                CallSiteHook::install_before(title.base + cam_rva, on_cam_commit_before, 0)
            } {
                Ok(h) => {
                    crate::diag_log::log("cam_commit_hook", "installed");
                    Some(h)
                }
                Err(err) => {
                    tracing::warn!(%err, "optional cam_commit_site hook failed; continuing");
                    None
                }
            }
        } else {
            None
        };

        // Install optional AOB-resolved `world_create_player_sync_req_site` hook so local player
        // model swaps reuse our asynchronously pre-streamed `(fw_id, var12)` and bypass `0x05bafa20`'s
        // synchronous `LoadAllRequestedObjects` flush (which triggers `int3` inside `on_script_tick`).
        let create_player_sync_req_hook =
            if let Some(site_rva) = title.extended_sync.world_create_player_sync_req_site
                && read_u8_safe(title.base + site_rva) == Some(0xE8)
            {
                match unsafe {
                    CallSiteHook::install_before_skippable(
                        title.base + site_rva,
                        crate::world_sync::on_create_player_sync_req_before,
                        0,
                    )
                } {
                    Ok(h) => {
                        crate::diag_log::log("create_player_sync_req_hook", "installed");
                        Some(h)
                    }
                    Err(err) => {
                        tracing::warn!(
                            %err,
                            "optional world_create_player_sync_req_site hook failed; continuing"
                        );
                        None
                    }
                }
            } else {
                None
            };

        crate::discovery::bump_page_cache_epoch();
        BLOCK_STORY_SCRIPTS.store(false, Ordering::Relaxed);
        PENDING_LOCAL_SHOTS.store(0, Ordering::Relaxed);
        set_creator_camera_override(None);
        crate::world_sync::set_block_ambient_vehicles(false);
        rt.title = Some(title);
        rt.tick_hook = tick_hook;
        rt.script_hook = script_hook;
        rt.veh_spawn_gate_hook = veh_spawn_gate_hook;
        rt.weapon_fire_hook = weapon_fire_hook;
        rt.cam_commit_hook = cam_commit_hook;
        rt.create_player_sync_req_hook = create_player_sync_req_hook;
        rt.pause_ui_hooks = pause_ui_hooks;
        rt.story_purge_hooks = Some(story_purge_hooks);
        rt.just_no_script_hooks = Some(just_no_script_hooks);
        rt.stability_hooks = Some(stability_hooks);
        rt.native_invoker = native_invoker;
        rt.boot_machine = boot_machine;
        rt.pending_despawn_all = false;
        rt.pending_local_health = None;
        rt.pending_local_weapon = None;
        rt.local_health = 100.0;
        rt.local_downed = false;
        rt.character_locked = false;
        rt.last_error = None;

        let auto_connect = if rt.config.auto_connect {
            Some((
                rt.resolved_identity_path(),
                rt.config.server.clone(),
                rt.config.nickname.clone(),
                rt.config.ped_model,
            ))
        } else {
            None
        };
        (diag_log, auto_connect)
    };

    // Always start the lightweight 50 Hz fallback poll thread so LMP2 handshake + overlay commands
    // progress immediately during boot/loading screens or when `tick_hook` is unavailable.
    let _ = spawn_transport_poll_thread();

    // Install standalone D3D12 overlay ONLY when host fork has not marked its own UI active.
    let overlay_ok = crate::overlay_d3d12::try_install_overlay_hooks(true);
    let overlay_detail = format!(
        "installed={overlay_ok} host_ui_active={}",
        is_host_ui_active()
    );
    append_diag_log(&diag_log, "overlay_hooks", &overlay_detail);
    crate::diag_log::log("overlay_hooks", &overlay_detail);

    // Perform DNS resolution & UDP bind OUTSIDE `runtime_lock()` so the game main thread never stalls!
    if let Some((key_path, server, nick, model)) = auto_connect_params {
        let detail = format!("endpoint={server} nick={nick}");
        append_diag_log(&diag_log, "connect_started", &detail);
        crate::diag_log::log("connect_started", &detail);
        crate::overlay_d3d12::notify_begin_loading(&server, &server);
        let res = connect_transport_unlocked(&key_path, &server, &nick, model);
        if let Ok(mut rt) = runtime_lock().lock() {
            match res {
                Ok(connected) => {
                    rt.transport.disconnect("reconnecting");
                    rt.transport = connected;
                    rt.last_error = None;
                    crate::overlay_d3d12::notify_loading_stage(LoadingStage::Connecting);
                }
                Err(err) => {
                    append_diag_log(&diag_log, "connect_error", &err);
                    crate::diag_log::log("connect_error", &format!("endpoint={server} err={err}"));
                    rt.last_error = Some(err);
                }
            }
        }
    }
    true
}

/// Connects `ClientTransport` to `server_addr` over LMP2 encrypted UDP, ensuring the
/// persistent Ed25519 `identity.key` is loaded before handshake (matching R22/R23).
/// DNS resolution and socket binding execute completely outside `runtime_lock()` so
/// connecting NEVER stalls the game main thread's `on_script_tick`!
pub fn connect(server_addr: &str, nickname: &str, ped_model: u64) -> bool {
    let (key_path, dll_dir, masterlist_url) = {
        let Ok(mut rt) = runtime_lock().lock() else {
            return false;
        };
        if !rt.enabled {
            rt.enabled = is_mp_enabled(rt.dll_dir.as_deref());
            if !rt.enabled {
                return false;
            }
        }
        if rt.config_path.is_none() {
            let ini_path = resolve_config_path(rt.dll_dir.as_deref());
            rt.config_path = Some(ini_path);
        }
        (
            rt.resolved_identity_path(),
            rt.dll_dir.clone(),
            rt.masterlist_url.clone(),
        )
    };
    crate::diag_log::init_session(dll_dir.as_deref(), is_host_ui_active(), &masterlist_url);
    let normalized = normalize_server_endpoint(server_addr);
    crate::diag_log::log(
        "connect_started",
        &format!("endpoint={normalized} nick={nickname}"),
    );
    crate::overlay_d3d12::notify_begin_loading(&normalized, &normalized);

    // Always ensure the 50 Hz fallback poll thread is running when connecting explicitly.
    let _ = spawn_transport_poll_thread();

    // DNS + UDP bind + initial handshake send run completely OUTSIDE `runtime_lock()`.
    let res = connect_transport_unlocked(&key_path, server_addr, nickname, ped_model);

    let Ok(mut rt) = runtime_lock().lock() else {
        return false;
    };
    rt.config.server = normalized.clone();
    rt.config.nickname = nickname.to_owned();
    rt.config.ped_model = ped_model;
    rt.last_connected_endpoint = normalized.clone();
    rt.character_locked = false;
    match res {
        Ok(connected) => {
            rt.transport.disconnect("switching server");
            rt.transport = connected;
            rt.last_error = None;
            crate::overlay_d3d12::notify_loading_stage(LoadingStage::Connecting);
            crate::diag_log::log(
                "connect_socket_ready",
                &format!("endpoint={normalized} handshake_sent=true"),
            );
            true
        }
        Err(err) => {
            crate::diag_log::log("connect_error", &format!("endpoint={normalized} err={err}"));
            rt.last_error = Some(err);
            false
        }
    }
}

/// Enables or disables 48 kHz Opus voice capture/playback in `AsiRuntime`.
pub fn set_voice_enabled(enabled: bool) -> bool {
    let Ok(mut rt) = runtime_lock().lock() else {
        return false;
    };
    rt.enable_voice = enabled;
    if !enabled {
        rt.voice = None;
    } else if rt.enabled && rt.transport.status() == ConnectionStatus::Connected {
        rt.ensure_voice_initialized();
    }
    true
}

/// Sets Push-to-Talk state for 48 kHz Opus proximity/radio voice transmission.
pub fn set_push_to_talk(active: bool) -> bool {
    let Ok(mut rt) = runtime_lock().lock() else {
        return false;
    };
    rt.voice_ptt = active;
    if let Some(ref mut voice) = rt.voice {
        voice.set_push_to_talk(active);
    }
    true
}

/// Sets proximity voice range (`Whisper` / `Normal` / `Shout`) and optional radio frequency.
pub fn set_voice_channel(range: VoiceRange, radio_freq: u32) -> bool {
    let Ok(mut rt) = runtime_lock().lock() else {
        return false;
    };
    rt.voice_range = range;
    rt.voice_radio_freq = radio_freq;
    if let Some(ref mut voice) = rt.voice {
        voice.set_range(range);
        voice.set_radio_freq(radio_freq);
    }
    true
}

/// Disconnects the active LMP2 session cleanly (full `despawn_all`, `mp_blip_allowlist_clear`,
/// NUI unmount & focus release) so the player can return to the Server Browser without restarting.
pub fn disconnect(reason: &str) -> bool {
    crate::diag_log::log("disconnect", &format!("reason={reason}"));
    crate::overlay_d3d12::set_nui_focus_state(false, false, false);
    let Ok(mut rt) = runtime_lock().lock() else {
        return false;
    };
    rt.transport.disconnect(reason);
    rt.voice = None;
    rt.resources.unload_all();
    if let Some(title) = rt.title {
        for (_, native_handle) in rt.script_to_native_blips.drain() {
            mp_blip_allowlist_remove(native_handle);
            // SAFETY: title base is valid while attached.
            let _ = unsafe {
                engine_remove_native_blip(title.base, &title.world_3d_sync, native_handle)
            };
        }
    } else {
        rt.script_to_native_blips.clear();
    }
    mp_blip_allowlist_clear();
    rt.active_speakers.clear();
    rt.prev_control_keys_down = 0;
    rt.connected_at = None;
    rt.entered_world_notified = false;
    rt.pending_despawn_all = true;
    rt.pending_respawn = None;
    rt.pending_force_teleport = None;
    rt.pending_local_health = None;
    rt.pending_local_weapon = None;
    rt.pending_open_creator = false;
    rt.creator_auto_swapped = false;
    rt.local_driven_veh = None;
    rt.local_health = 100.0;
    rt.local_downed = false;
    rt.prev_fire_key_down = false;
    PENDING_LOCAL_SHOTS.store(0, Ordering::Relaxed);
    rt.world_sync.queue_env_release();
    crate::world_sync::set_block_ambient_vehicles(false);
    rt.character_locked = false;
    crate::overlay_d3d12::notify_character_ready();
    true
}

static MODULE_PINNED: AtomicBool = AtomicBool::new(false);

/// Pins this DLL for the rest of the process (`GET_MODULE_HANDLE_EX_FLAG_PIN`), so a host
/// `FreeLibrary` can never unmap code that the VEH, a patched game call site or one of our
/// threads still points into (hook-05). Called only once MP is enabled. Returns `true` once
/// the module is pinned.
pub fn pin_self_module() -> bool {
    if MODULE_PINNED.load(Ordering::Acquire) {
        return true;
    }
    #[cfg(windows)]
    {
        const GET_MODULE_HANDLE_EX_FLAG_PIN: u32 = 0x0000_0001;
        const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x0000_0004;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetModuleHandleExW(
                dw_flags: u32,
                lp_module_name: *const u16,
                ph_module: *mut *mut core::ffi::c_void,
            ) -> i32;
        }
        let mut hmod: *mut core::ffi::c_void = core::ptr::null_mut();
        // SAFETY: with `FROM_ADDRESS`, `lp_module_name` is any address inside this image.
        let ok = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_PIN | GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
                pin_self_module as *const () as *const u16,
                &mut hmod,
            )
        };
        if ok != 0 {
            MODULE_PINNED.store(true, Ordering::Release);
        }
    }
    MODULE_PINNED.load(Ordering::Acquire)
}

/// Lock-free teardown signal used when `DLL_PROCESS_DETACH` fires during process exit
/// (`reserved != null`), avoiding any risk of deadlocking on killed threads holding `RUNTIME`.
pub fn mark_detaching() {
    DETACHING.store(true, Ordering::SeqCst);
    BLOCK_STORY_SCRIPTS.store(false, Ordering::SeqCst);
    set_creator_camera_override(None);
    crate::world_sync::set_block_ambient_vehicles(false);
    crate::pause_ui::deactivate();
    crate::story_purge::deactivate();
    crate::boot_spawn::deactivate_just_no_script();
    crate::stability_hooks::deactivate();
    crate::native_invoker::deactivate_lockfree();
}

/// Cleanly disconnects and unhooks all `americasm_hook` trampolines. Called from the overlay
/// `Quit` command only; `DllMain` never calls it, and the module is pinned once MP is enabled
/// (see [`pin_self_module`]), so `FreeLibrary` cannot unmap live hook or VEH targets.
pub fn detach() {
    mark_detaching();
    crate::discovery::bump_page_cache_epoch();
    crate::overlay_d3d12::set_live_camera_source(None);
    crate::overlay_d3d12::uninstall_overlay_hooks();
    crate::crash::uninstall_veh_crash_handler();
    mp_blip_allowlist_clear();
    if let Ok(mut rt) = runtime_lock().lock() {
        rt.transport.disconnect("dll detach");
        rt.voice = None;
        rt.resources.unload_all();
        rt.world_sync.clear_tracking();
        rt.script_to_native_blips.clear();
        rt.active_speakers.clear();
        rt.prev_control_keys_down = 0;
        rt.boot_machine = None;
        if let Some(mut inv) = rt.native_invoker.take() {
            inv.uninstall();
        }
        rt.stability_hooks = None;
        rt.just_no_script_hooks = None;
        rt.story_purge_hooks = None;
        rt.pause_ui_hooks = None;
        rt.create_player_sync_req_hook = None;
        rt.cam_commit_hook = None;
        rt.weapon_fire_hook = None;
        rt.veh_spawn_gate_hook = None;
        rt.tick_hook = None;
        rt.script_hook = None;
        rt.title = None;
        rt.world_ready = false;
        rt.world_ready_since = None;
        rt.pending_despawn_all = false;
        rt.pending_respawn = None;
        rt.pending_force_teleport = None;
        rt.pending_local_health = None;
        rt.pending_local_weapon = None;
        rt.pending_open_creator = false;
        rt.creator_auto_swapped = false;
        rt.creator_anchor = None;
        rt.creator_frozen_ped = 0;
        rt.creator_preview_appearance = None;
        rt.creator_preview_dirty = false;
        rt.local_driven_veh = None;
        rt.local_health = 100.0;
        rt.local_downed = false;
        rt.prev_fire_key_down = false;
        PENDING_LOCAL_SHOTS.store(0, Ordering::Relaxed);
        rt.character_locked = false;
    }
}

pub fn is_detaching() -> bool {
    DETACHING.load(Ordering::Relaxed)
}

/// Helper exposed for tests to verify `cta_mp_attach` Layer 1 flow.
pub fn try_attach_host(base: usize, size: usize) -> bool {
    ensure_initialized_from_hinst();
    if let Ok(mut rt) = runtime_lock().lock()
        && !rt.enabled
    {
        rt.enabled = is_mp_enabled(rt.dll_dir.as_deref());
        if !rt.enabled {
            return false;
        }
    }
    // SAFETY: `validate_mapped_candidate` checks `VirtualQuery` readability before reading PE headers.
    let Some(title) = (unsafe {
        crate::discovery::validate_mapped_candidate(base, size, DiscoverySource::HostExport)
    }) else {
        return false;
    };
    attach_discovered(title)
}

/// Captures `CTheScripts::UpdateAll`'s `cl` argument before the call runs (`cl != 0` = active
/// gameplay tick, `cl == 0` = paused/loading).
extern "C" fn on_script_tick_before(regs: *mut HookRegs, _user: usize) {
    if !regs.is_null() {
        let active = (unsafe { (*regs).rcx } & 0xff) != 0;
        ACTIVE_SCRIPT_TICK.store(active, Ordering::Relaxed);
    }
}

/// Main-thread script tick callback (`CTheScripts::Process->UpdateAll` after-hook).
///
/// Uses `ACTIVE_SCRIPT_TICK` captured before `UpdateAll` (`cl != 0` = active gameplay,
/// `cl == 0` = paused/loading). While paused/loading, keeps UDP transport alive via `poll()`
/// while skipping host engine entity mutations.
extern "C" fn on_script_tick_after(_regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_script_tick_after", (), || {
        let paused = !ACTIVE_SCRIPT_TICK.load(Ordering::Relaxed);
        if !paused {
            // SAFETY: running on the live RAGE9 main script thread; 1 ns fast-path when queue empty.
            let _ = unsafe { crate::native_invoker::drain_on_script_thread() };
        }
        run_script_tick_inner(paused);
    });
}

/// Drains interactive standalone overlay commands OUTSIDE `runtime_lock()` so Connect DNS
/// never contends with the game main thread.
fn drain_overlay_commands() {
    if !crate::overlay_d3d12::is_overlay_active() {
        return;
    }
    for cmd in crate::overlay_d3d12::drain_pending_commands() {
        match cmd {
            OverlayCommand::Connect {
                endpoint,
                server_name,
            } => {
                let (nick, model) = runtime_lock()
                    .try_lock()
                    .map(|mut rt| {
                        rt.last_connected_endpoint = endpoint.clone();
                        rt.last_connected_server_name = server_name.clone();
                        (rt.config.nickname.clone(), rt.config.ped_model)
                    })
                    .unwrap_or_else(|_| ("Player".to_owned(), 0));
                crate::overlay_d3d12::notify_loading_stage(LoadingStage::Resolving);
                let _ = std::thread::Builder::new()
                    .name("cta-asi-connect".to_owned())
                    .spawn(move || {
                        if !connect(&endpoint, &nick, model) {
                            let err = runtime_lock()
                                .try_lock()
                                .ok()
                                .and_then(|rt| rt.last_error.clone())
                                .unwrap_or_else(|| format!("Failed to connect to {endpoint}"));
                            crate::overlay_d3d12::notify_unexpected_disconnect(
                                endpoint,
                                server_name,
                                err,
                            );
                        }
                    });
            }
            OverlayCommand::CancelConnect => {
                let _ = disconnect("cancelled by user");
            }
            OverlayCommand::Disconnect => {
                let _ = disconnect("console disconnect");
            }
            OverlayCommand::Quit => {
                detach();
                std::process::exit(0);
            }
            OverlayCommand::SendChat(text) => {
                if let Ok(mut rt) = runtime_lock().lock() {
                    let trimmed = text.trim();
                    let mut handled_locally = false;
                    if let Some(rest) = trimmed.strip_prefix('/') {
                        let mut parts = rest.split_whitespace();
                        if let Some(cmd) = parts.next() {
                            let args: Vec<String> = parts.map(str::to_owned).collect();
                            let local_pid =
                                rt.transport.local_player_id().unwrap_or(PlayerId::NONE);
                            let (handled, flush) = rt
                                .resources
                                .dispatch_chat_command(local_pid, cmd, &args, trimmed);
                            apply_client_script_flush(&mut rt, flush);
                            handled_locally = handled;
                        }
                    }
                    if !handled_locally {
                        let ok = rt.transport.send_chat(&text).is_ok();
                        crate::diag_log::log(
                            "chat_send",
                            &format!("ok={ok} len={} cmd={}", trimmed.len(), trimmed.starts_with('/')),
                        );
                    }
                }
            }
            OverlayCommand::SetPtt(active) => {
                let _ = set_push_to_talk(active);
            }
            OverlayCommand::RefreshDirectory => {
                crate::overlay_d3d12::trigger_directory_refresh();
            }
            OverlayCommand::PreviewCharacterModel(model_hash) => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    if let Some(ref mut app) = rt.creator_preview_appearance {
                        app.ped_model = model_hash;
                    }
                    rt.creator_preview_dirty = true;
                    rt.world_sync.queue_local_model_swap(model_hash);
                }
            }
            OverlayCommand::PreviewCharacterAppearance(draft) => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    let prev_model = rt
                        .creator_preview_appearance
                        .as_ref()
                        .map_or(0, |a| a.ped_model);
                    let parsed = draft_to_parsed_appearance(draft);
                    rt.creator_preview_appearance = Some(parsed);
                    rt.creator_preview_dirty = true;
                    if draft.ped_model != 0 && draft.ped_model != prev_model {
                        rt.world_sync.queue_local_model_swap(draft.ped_model);
                    }
                }
            }
            OverlayCommand::CreatorCameraControl {
                rotate_delta_deg,
                face_zoom,
            } => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.creator_ped_yaw += (f32::from(rotate_delta_deg)).to_radians();
                    rt.creator_face_zoom = face_zoom;
                }
            }
            OverlayCommand::CreateCharacter {
                name,
                ped_model,
                appearance,
            } => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    let (first_name, last_name) = split_character_name(&name);
                    let req = CharacterCreateRequest {
                        appearance: CharacterAppearance {
                            first_name,
                            last_name,
                            ped_model,
                            hair_style: appearance.hair_style,
                            hair_color: appearance.hair_color,
                            beard_style: appearance.beard_style,
                            top_drawable: appearance.top_drawable,
                            top_texture: appearance.top_texture,
                            pants_drawable: appearance.pants_drawable,
                            pants_texture: appearance.pants_texture,
                            shoes_drawable: appearance.shoes_drawable,
                            shoes_texture: appearance.shoes_texture,
                            accessories_drawable: appearance.accessories_drawable,
                            accessories_texture: appearance.accessories_texture,
                        },
                    };
                    if let Err(err) = rt.transport.send_character_create(&req) {
                        crate::overlay_d3d12::notify_character_error(format!(
                            "Failed to submit character: {err}"
                        ));
                    } else {
                        rt.config.nickname = name;
                        rt.creator_preview_appearance = Some(draft_to_parsed_appearance(appearance));
                        rt.creator_preview_dirty = true;
                        rt.world_sync.queue_local_model_swap(ped_model);
                    }
                }
            }
            OverlayCommand::ExportDiagnostics => {
                export_diagnostics_from_runtime();
            }
            OverlayCommand::EmergencyReleaseNuiFocus => {
                crate::overlay_d3d12::set_nui_focus_state(false, false, false);
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.resources.emergency_release_nui_focus();
                } else {
                    // Retry on the next drain instead of losing the release.
                    crate::overlay_d3d12::request_emergency_nui_release();
                }
            }
            OverlayCommand::NuiWindowResized { width, height } => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.resources.resize_nui(width, height);
                }
            }
            OverlayCommand::NetdumpControl(mode) => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    let start = mode.unwrap_or(!rt.netdump.is_active());
                    if start {
                        let hz = rt.transport.server_tick_hz().max(30);
                        rt.netdump.start(hz);
                        crate::diag_log::log("netdump_start", &format!("tick_hz={hz}"));
                        crate::overlay_d3d12::push_console_log(format!(
                            "NETDUMP STARTED (AMPCAP01 anonymized ring, {hz}Hz)"
                        ));
                    } else if rt.netdump.is_active() || !rt.netdump.is_empty() {
                        let data_mp_dir = rt.data_mp_dir();
                        match rt.netdump.stop_and_write(&data_mp_dir) {
                            Ok((path, count)) => {
                                let p = path.display().to_string();
                                crate::diag_log::log(
                                    "netdump_stop",
                                    &format!("path={p} records={count}"),
                                );
                                crate::overlay_d3d12::push_console_log(format!(
                                    "NETDUMP SAVED ({count} records): {p}"
                                ));
                            }
                            Err(err) => {
                                crate::overlay_d3d12::push_console_log(format!(
                                    "NETDUMP SAVE FAILED: {err}"
                                ));
                            }
                        }
                    } else {
                        crate::overlay_d3d12::push_console_log("NETDUMP IS NOT ACTIVE".to_owned());
                    }
                }
            }
            OverlayCommand::ListKeybinds => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    if rt.keybinds.storage_path().is_none() {
                        let dir = rt.data_mp_dir();
                        rt.keybinds.configure_storage_dir(&dir);
                        crate::overlay_input::sync_bound_vks(&rt.keybinds);
                    }
                    let binds = rt.keybinds.list();
                    crate::overlay_d3d12::push_console_log(format!(
                        "REGISTERED KEYBINDS ({}):",
                        binds.len()
                    ));
                    for b in binds {
                        crate::overlay_d3d12::push_console_log(format!(
                            "  {:<18} key={:<8} default={:<8} ({})",
                            b.action, b.bound_key, b.default_key, b.description
                        ));
                    }
                }
            }
            OverlayCommand::BindKey { action, key } => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    if rt.keybinds.storage_path().is_none() {
                        let dir = rt.data_mp_dir();
                        rt.keybinds.configure_storage_dir(&dir);
                    }
                    match rt.keybinds.rebind(&action, &key) {
                        Ok(updated) => {
                            crate::overlay_input::sync_bound_vks(&rt.keybinds);
                            crate::diag_log::log(
                                "keybind_updated",
                                &format!("action={} key={}", updated.action, updated.bound_key),
                            );
                            crate::overlay_d3d12::push_console_log(format!(
                                "BOUND '{}' -> {} (saved to keybinds.json)",
                                updated.action, updated.bound_key
                            ));
                        }
                        Err(err) => {
                            crate::overlay_d3d12::push_console_log(format!("BIND ERROR: {err}"));
                        }
                    }
                }
            }
            OverlayCommand::VoiceSetVolume {
                player_id,
                volume_x100,
            } => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.ensure_voice_initialized();
                    let gain = (f32::from(volume_x100) / 100.0).clamp(0.0, 2.0);
                    if let Some(ref mut voice) = rt.voice {
                        voice.set_player_volume(PlayerId(player_id), gain);
                        crate::overlay_d3d12::push_console_log(format!(
                            "VOICE VOLUME: PID {player_id} -> {:.2}x",
                            gain
                        ));
                    } else {
                        crate::overlay_d3d12::push_console_log("VOICE ENGINE DISABLED".to_owned());
                    }
                }
            }
            OverlayCommand::VoiceToggleMute { player_id } => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.ensure_voice_initialized();
                    if let Some(ref mut voice) = rt.voice {
                        let muted = voice.toggle_player_mute(PlayerId(player_id));
                        let st = if muted { "MUTED" } else { "UNMUTED" };
                        crate::overlay_d3d12::push_console_log(format!(
                            "VOICE MUTE: PID {player_id} -> {st}"
                        ));
                    } else {
                        crate::overlay_d3d12::push_console_log("VOICE ENGINE DISABLED".to_owned());
                    }
                }
            }
            OverlayCommand::VoiceSetVad(mode) => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.ensure_voice_initialized();
                    if let Some(ref mut voice) = rt.voice {
                        let next = mode.unwrap_or(!voice.vad_enabled());
                        voice.set_vad_enabled(next);
                        let st = if next { "ON" } else { "OFF" };
                        crate::overlay_d3d12::push_console_log(format!(
                            "VOICE ENERGY+ZCR VAD: {st}"
                        ));
                    } else {
                        crate::overlay_d3d12::push_console_log("VOICE ENGINE DISABLED".to_owned());
                    }
                }
            }
            OverlayCommand::VoiceTest => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.ensure_voice_initialized();
                    if let Some(ref mut voice) = rt.voice {
                        voice.trigger_voice_test_tone();
                        let st = voice.status();
                        crate::overlay_d3d12::push_console_log(format!(
                            "VOICE TEST TONE QUEUED (440Hz, playback_live={} headless={})",
                            st.playback_live, st.headless
                        ));
                    } else {
                        crate::overlay_d3d12::push_console_log("VOICE ENGINE DISABLED".to_owned());
                    }
                }
            }
        }
    }
}

fn split_character_name(raw: &str) -> (String, String) {
    let trimmed = raw.trim();
    match trimmed.split_once(char::is_whitespace) {
        Some((first, last)) => (first.trim().to_owned(), last.trim().to_owned()),
        None => (trimmed.to_owned(), "Citizen".to_owned()),
    }
}

fn export_diagnostics_from_runtime() {
    let (data_mp_dir, input) = {
        let Ok(rt) = runtime_lock().try_lock() else {
            crate::overlay_d3d12::push_console_log(
                "DIAG EXPORT BUSY: try again in a moment.".to_owned(),
            );
            return;
        };
        let data_mp_dir = rt
            .effective_config_path()
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| crate::isolation::resolve_data_dir(rt.dll_dir.as_deref()));

        let aob_summary = match rt.title {
            Some(t) => format!(
                "attached=true source={} world_sync={} pause_ui={} save_free_boot={} stability_hooks={} loco={}",
                t.source.as_str(),
                t.world_sync.is_some(),
                t.pause_ui.is_some(),
                t.save_free_boot.resolved_count(),
                t.stability_hooks.resolved_count(),
                t.extended_sync.task_goto_point_ctor.is_some(),
            ),
            None => "attached=false".to_owned(),
        };
        let nui_summary = format!(
            "mode={:?} detail={}",
            rt.resources.nui().backend_mode(),
            rt.resources.nui().last_attach_detail()
        );
        let sum = rt.transport.summary();
        let network_summary = format!(
            "status={} proto={} lmp3_caps=0x{:x} encrypted={} rtt_ms={} loss_pct={:.1} tick_hz={} players={}/{} remote_peds={} remote_vehicles={} fps={}",
            sum.status.as_str(),
            rt.protocol_mode_label(),
            rt.negotiated_lmp3_caps.bits(),
            rt.transport.is_encrypted(),
            sum.rtt_ms,
            rt.transport.packet_loss_pct(),
            rt.transport.server_tick_hz(),
            sum.player_count,
            sum.max_players,
            rt.world_sync.active_ped_count(),
            rt.world_sync.active_vehicle_count(),
            crate::overlay_d3d12::current_fps(),
        );
        let resmon_lines: Vec<String> = rt
            .resources
            .resource_metrics_snapshot()
            .into_iter()
            .map(|(name, m, handles)| {
                let avg_us = if m.tick_ema_us > 0.0 {
                    m.tick_ema_us.round() as u64
                } else {
                    m.last_tick_us
                };
                format!(
                    "{name:<26} avg={avg_us:>4}us peak={:>4}us mem={:>5}KiB handles={handles}",
                    m.tick_p99_us.max(m.last_tick_us),
                    m.memory_bytes / 1024
                )
            })
            .collect();
        let asi_log_tail: Vec<String> = fs::read_to_string(rt.diag_log_path())
            .ok()
            .map(|txt| {
                let all: Vec<&str> = txt.lines().collect();
                let skip = all.len().saturating_sub(60);
                all[skip..].iter().map(|s| (*s).to_owned()).collect()
            })
            .unwrap_or_default();

        (
            data_mp_dir,
            crate::diag_log::DiagnosticsExportInput {
                aob_summary,
                nui_summary,
                network_summary,
                resmon_lines,
                extra_log_lines: asi_log_tail,
            },
        )
    };

    match crate::diag_log::export_redacted_diagnostics(&data_mp_dir, &input) {
        Ok(path) => {
            let path_str = path.display().to_string();
            let copied = crate::overlay_input::write_clipboard_text(&path_str);
            let clip_msg = if copied {
                " (path copied to clipboard)"
            } else {
                ""
            };
            crate::diag_log::log("diag_export", &format!("path={path_str} copied={copied}"));
            crate::overlay_d3d12::push_console_log(format!(
                "DIAGNOSTICS EXPORTED: {path_str}{clip_msg}"
            ));
        }
        Err(err) => {
            crate::overlay_d3d12::push_console_log(format!("DIAG EXPORT FAILED: {err}"));
        }
    }
}

fn apply_client_script_flush(rt: &mut AsiRuntime, flush: ClientScriptFlush) {
    for (name, payload) in flush.server_events {
        let _ = rt.transport.send_net_event(&name, &payload);
    }
    for (target, key, value, replicated) in flush.state_bag_writes {
        let _ = rt.transport.set_state_bag(target, key, value, replicated);
    }
    for toast in flush.notifications {
        crate::overlay_d3d12::push_toast(toast);
    }
    if let Some(help) = flush.help_text {
        crate::overlay_d3d12::set_help_text(help);
    }
    if let Some(focus) = flush.nui_focus {
        crate::overlay_d3d12::set_nui_focus_state(
            focus.has_focus,
            focus.has_cursor,
            focus.keep_input,
        );
    }
    let local_pid = rt.transport.local_player_id().unwrap_or(PlayerId::NONE);
    for op in flush.client_world_ops {
        match op {
            ClientWorldOp::PlayEmote {
                dict_hash,
                clip_hash,
                flags,
                ..
            } => {
                let anim = AnimSync {
                    player_id: local_pid,
                    dict_hash,
                    clip_hash,
                    phase: 0.0,
                    speed: 1.0,
                    flags,
                };
                let _ = rt.transport.send_anim_sync(&anim);
                if local_pid.is_valid() {
                    rt.world_sync.queue_anim_sync(anim);
                }
            }
            ClientWorldOp::StopEmote => {
                let anim = AnimSync {
                    player_id: local_pid,
                    dict_hash: 0,
                    clip_hash: 0,
                    phase: 0.0,
                    speed: 0.0,
                    flags: 0,
                };
                let _ = rt.transport.send_anim_sync(&anim);
                if local_pid.is_valid() {
                    rt.world_sync.queue_anim_sync(anim);
                }
            }
            ClientWorldOp::SubmitShopAppearance(req) => {
                let _ = rt.transport.send_shop_appearance(&req);
            }
        }
    }
}

/// Polls `rt.transport` and processes connection/chat/world events. Safe to invoke from either
/// the main script tick hook OR the 50 Hz fallback background transport poll thread (zero host engine
/// entity mutations occur here).
pub(crate) fn poll_transport_and_events(rt: &mut AsiRuntime) {
    let poll_out = rt.transport.poll();
    for ev in poll_out.events {
        match ev {
            ClientEvent::Connected {
                local_player_id,
                server_info,
            } => {
                rt.pending_despawn_all = false;
                rt.negotiated_lmp3_caps = Lmp3Capabilities::NONE;
                crate::diag_log::set_active_protocol_version(americasm_proto::PROTOCOL_VERSION);
                rt.connected_at = Some(Instant::now());
                rt.last_connected_server_name = server_info.name.clone();
                rt.entered_world_notified = false;
                rt.creator_auto_swapped = false;
                rt.pending_open_creator = !rt.transport.character_locked();
                rt.ensure_voice_initialized();
                // Load persisted `<data-mp>\keybinds.json` and sync WndProc hotkeys.
                let data_mp_dir = rt.data_mp_dir();
                rt.keybinds.configure_storage_dir(&data_mp_dir);
                crate::overlay_input::sync_bound_vks(&rt.keybinds);
                // Advertise V3 LMP3 capabilities over the encrypted LMP2 channel.
                // Legacy V2 servers ignore this event cleanly, keeping the client in LMP2 mode.
                let hello_payload = encode_lmp3_hello_payload(Lmp3Capabilities::ALL_KNOWN);
                let _ = rt
                    .transport
                    .send_net_event(EVENT_LMP3_HELLO, &hello_payload);
                if let Some(server_addr) = rt.transport.server_addr() {
                    let cache_dir = rt
                        .effective_config_path()
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .map_or_else(
                            || PathBuf::from("resource-cache"),
                            |dir| dir.join("resource-cache"),
                        );
                    rt.resources.start_connect_sync(
                        server_addr,
                        cache_dir,
                        server_info.server_profile,
                    );
                }
                crate::overlay_d3d12::notify_loading_stage(LoadingStage::SyncingResources);
                crate::overlay_input::set_window_title_brand(Some(&server_info.name));
                let log_path = rt.diag_log_path();
                let conn_detail = format!(
                    "pid={} server='{}' encrypted={}",
                    local_player_id.raw(),
                    server_info.name,
                    rt.transport.is_encrypted()
                );
                append_diag_log(&log_path, "connected", &conn_detail);
                crate::diag_log::log("handshake_connected", &conn_detail);
                if rt.config.switches.server_controls_time_weather {
                    let env = rt.transport.world_env().clone();
                    rt.world_sync.queue_env_state(env);
                }
            }
            ClientEvent::Chat {
                sender_name,
                message,
                ..
            } => {
                crate::overlay_d3d12::push_incoming_chat(format!("{sender_name}: {message}"));
            }
            ClientEvent::NetEvent {
                sender_id,
                name,
                payload,
            } => {
                if sender_id == PlayerId::SERVER && name == EVENT_LMP3_ACK {
                    if let Some(neg) = apply_lmp3_ack(Lmp3Capabilities::ALL_KNOWN, &payload) {
                        rt.negotiated_lmp3_caps = neg.active_caps;
                        crate::diag_log::set_active_protocol_version(neg.negotiated_version);
                        crate::diag_log::log(
                            "lmp3_negotiated",
                            &format!(
                                "mode={} version={} caps={}",
                                rt.protocol_mode_label(),
                                neg.negotiated_version,
                                neg.active_caps
                            ),
                        );
                    }
                    continue;
                }
                if rt.netdump.is_active() {
                    rt.netdump_tick = rt.netdump_tick.wrapping_add(1);
                    rt.netdump.record(
                        rt.netdump_tick,
                        sender_id.raw(),
                        NetdumpDirection::ServerToClient,
                        0,
                        &payload,
                    );
                }
                if sender_id == PlayerId::SERVER
                    && name == "cta:spawn:ServerRespawn"
                    && let Some(respawn) = parse_lua_server_respawn(&payload)
                {
                    crate::diag_log::log(
                        "server_respawn_queued",
                        &format!(
                            "source=lua pos=[{:.1},{:.1},{:.1}] hdg={:.2}",
                            respawn.pos[0], respawn.pos[1], respawn.pos[2], respawn.heading
                        ),
                    );
                    rt.pending_respawn = Some(respawn);
                } else if sender_id == PlayerId::SERVER && name == "combat:give_weapon" {
                    if let Ok(args) = decode_script_args(&payload)
                        && let Some(ScriptValue::Int(hash)) = args.first()
                    {
                        rt.pending_local_weapon = Some(*hash as u32);
                    }
                } else if sender_id == PlayerId::SERVER && name == EVENT_RESOURCE_STOPPED {
                    if let Some(res_name) = parse_resource_event_name(&payload) {
                        rt.transport.remove_authenticated_manifest(&res_name);
                        rt.resources.handle_resource_stopped(&res_name);
                    }
                    continue;
                } else if sender_id == PlayerId::SERVER && name == EVENT_RESOURCE_HOT_RELOAD {
                    if let Some(res_name) = parse_resource_event_name(&payload) {
                        let manifests = rt.transport.authenticated_manifests().clone();
                        rt.resources
                            .handle_resource_hot_reload(&res_name, &manifests);
                    }
                    continue;
                } else if sender_id == PlayerId::SERVER && name == "combat:remove_weapon" {
                    rt.pending_local_weapon = Some(0);
                } else if sender_id == PlayerId::SERVER
                    && name == "cta:ui:chatMessage"
                    && let Ok(args) = decode_script_args(&payload)
                {
                    let who = match args.first() {
                        Some(ScriptValue::Str(s)) => s.as_str(),
                        _ => "Server",
                    };
                    let body = match args.get(1) {
                        Some(ScriptValue::Str(s)) => s.as_str(),
                        _ => "",
                    };
                    if !body.is_empty() {
                        crate::overlay_d3d12::push_incoming_chat(format!("[{who}] {body}"));
                    }
                }
                let flush = rt
                    .resources
                    .dispatch_server_net_event(sender_id, &name, &payload);
                apply_client_script_flush(rt, flush);
            }
            ClientEvent::Disconnected { reason } => {
                crate::overlay_input::set_window_title_brand(None);
                let log_path = rt.diag_log_path();
                append_diag_log(&log_path, "disconnected", &reason);
                crate::diag_log::log("disconnected", &format!("reason={reason}"));
                rt.voice = None;
                rt.resources.unload_all();
                if let Some(title) = rt.title {
                    for (_, native_handle) in rt.script_to_native_blips.drain() {
                        mp_blip_allowlist_remove(native_handle);
                        // SAFETY: title base is valid while attached.
                        let _ = unsafe {
                            engine_remove_native_blip(
                                title.base,
                                &title.world_3d_sync,
                                native_handle,
                            )
                        };
                    }
                } else {
                    rt.script_to_native_blips.clear();
                }
                mp_blip_allowlist_clear();
                rt.active_speakers.clear();
                rt.negotiated_lmp3_caps = Lmp3Capabilities::NONE;
                crate::diag_log::set_active_protocol_version(americasm_proto::PROTOCOL_VERSION);
                rt.prev_control_keys_down = 0;
                rt.connected_at = None;
                rt.entered_world_notified = false;
                rt.pending_despawn_all = true;
                rt.pending_respawn = None;
                rt.pending_force_teleport = None;
                rt.pending_local_health = None;
                rt.pending_local_weapon = None;
                rt.pending_open_creator = false;
                rt.creator_auto_swapped = false;
                rt.local_driven_veh = None;
                rt.local_health = 100.0;
                rt.local_downed = false;
                rt.prev_fire_key_down = false;
                PENDING_LOCAL_SHOTS.store(0, Ordering::Relaxed);
                rt.world_sync.queue_env_release();
                crate::world_sync::set_block_ambient_vehicles(false);
                crate::overlay_d3d12::set_nui_focus_state(false, false, false);
                crate::overlay_d3d12::notify_character_ready();
                let ep = if rt.last_connected_endpoint.is_empty() {
                    rt.config.server.clone()
                } else {
                    rt.last_connected_endpoint.clone()
                };
                let srv_name = if rt.last_connected_server_name.is_empty() {
                    ep.clone()
                } else {
                    rt.last_connected_server_name.clone()
                };
                crate::overlay_d3d12::notify_unexpected_disconnect(ep, srv_name, reason);
            }
            _ => {}
        }
    }
    // Reflect live handshake Authenticating & Syncing Resources (X/Y) progress on loading screen.
    if rt.transport.status() == ConnectionStatus::Connecting && rt.transport.is_authenticating() {
        crate::overlay_d3d12::notify_loading_stage(LoadingStage::Authenticating);
    }
    // Kick off non-blocking BLAKE3 client Lua resource sync as soon as LMP2 manifests arrive.
    if rt.transport.status() == ConnectionStatus::Connected {
        let theme = LoadingScreenTheme::from_state_bags(rt.transport.state_bags());
        if theme != rt.last_loading_theme {
            rt.last_loading_theme = theme.clone();
            crate::overlay_d3d12::notify_loading_theme(theme);
        }
        let manifests = rt.transport.authenticated_manifests().clone();
        rt.resources.sync_from_authenticated_manifests(&manifests);
        let (synced, total) = rt.resources.sync_progress();
        if total > 0 && !rt.entered_world_notified {
            crate::overlay_d3d12::notify_loading_resource_progress(synced, total);
        }
    } else if rt.last_loading_theme.is_some() {
        rt.last_loading_theme = None;
        crate::overlay_d3d12::notify_loading_theme(None);
    }
    for tp in rt.transport.drain_force_teleports() {
        if is_valid_world_pos(tp.pos) {
            crate::diag_log::log(
                "force_teleport_queued",
                &format!(
                    "pos=[{:.1},{:.1},{:.1}] reason={}",
                    tp.pos[0], tp.pos[1], tp.pos[2], tp.reason
                ),
            );
            rt.pending_force_teleport = Some(tp);
        }
    }
    for ev in rt.transport.drain_world_events() {
        match ev {
            WorldSyncEvent::CharacterResult(res) => {
                rt.character_locked = res.locked;
                if res.accepted && res.locked {
                    rt.pending_open_creator = false;
                    crate::overlay_d3d12::notify_character_ready();
                    if let Some(app) = res.appearance {
                        let full_name = format!("{} {}", app.first_name, app.last_name)
                            .trim()
                            .to_owned();
                        if !full_name.is_empty() {
                            rt.config.nickname = full_name;
                        }
                        if rt.world_ready && app.ped_model != 0 {
                            rt.world_sync.queue_local_model_swap(app.ped_model);
                        }
                    }
                    crate::diag_log::log("character_ready", "locked=true");
                } else if !res.accepted {
                    crate::overlay_d3d12::notify_character_error(res.reason);
                }
            }
            WorldSyncEvent::DamageAck(ack) => {
                let local_pid = rt.transport.local_player_id();
                if ack.accepted && Some(ack.shooter_id) == local_pid {
                    crate::overlay_d3d12::notify_hitmarker(ack.lethal);
                }
                if ack.accepted && Some(ack.victim_id) == local_pid {
                    let hp = if ack.remaining_health.is_finite() {
                        ack.remaining_health.clamp(0.0, 200.0)
                    } else {
                        rt.local_health
                    };
                    rt.local_health = hp;
                    if ack.lethal {
                        rt.local_downed = true;
                    }
                    rt.pending_local_health = Some((hp, ack.lethal || rt.local_downed));
                }
            }
            WorldSyncEvent::PlayerDied(died) => {
                if Some(died.player_id) == rt.transport.local_player_id() {
                    rt.local_downed = true;
                    rt.local_health = 0.0;
                    rt.pending_local_health = Some((0.0, true));
                    crate::diag_log::log(
                        "local_player_downed",
                        &format!(
                            "killer={} weapon=0x{:08x}",
                            died.killer_id.map_or(0, PlayerId::raw),
                            died.weapon_hash
                        ),
                    );
                }
            }
            WorldSyncEvent::DoorState(door) => {
                rt.world_sync.queue_door_state(door);
            }
            WorldSyncEvent::AnimSync(anim) => {
                rt.world_sync.queue_anim_sync(anim);
            }
            WorldSyncEvent::ServerRespawn(respawn) => {
                if is_valid_world_pos(respawn.pos) {
                    crate::diag_log::log(
                        "server_respawn_queued",
                        &format!(
                            "pos=[{:.1},{:.1},{:.1}] hdg={:.2} hp={:.1}",
                            respawn.pos[0],
                            respawn.pos[1],
                            respawn.pos[2],
                            respawn.heading,
                            respawn.health
                        ),
                    );
                    rt.pending_respawn = Some(respawn);
                }
            }
            WorldSyncEvent::WorldEnvState(env) => {
                if rt.config.switches.server_controls_time_weather {
                    rt.world_sync.queue_env_state(env);
                }
            }
            _ => {}
        }
    }

    // Keep the customizable loading screen visible while Save-Free Boot compiles pipelines and
    // streams Leonida (`world_ready == true`, with a 30 s safety cap). On upstream forks without
    // Save-Free Boot (`boot_machine.is_none()`), release after 800 ms so manual title prompts work.
    let loading_release_cap = if rt.boot_machine.is_some() {
        Duration::from_secs(30)
    } else {
        Duration::from_millis(800)
    };
    if rt.transport.status() == ConnectionStatus::Connected
        && !rt.entered_world_notified
        && (rt.world_ready
            || rt
                .connected_at
                .is_some_and(|t| t.elapsed() >= loading_release_cap))
    {
        rt.entered_world_notified = true;
        if crate::overlay_d3d12::is_overlay_active() {
            crate::overlay_d3d12::notify_loading_stage(LoadingStage::EnteringLeonida);
            crate::overlay_d3d12::notify_entered_world();
            let sum = rt.transport.summary();
            let peers = rt
                .transport
                .remote_players()
                .iter()
                .map(|(&pid, rp)| (pid.raw(), rp.nickname.clone()))
                .collect();
            crate::overlay_d3d12::update_hud_snapshot(InWorldHudSnapshot {
                connection_status: sum.status.as_str().to_owned(),
                server_name: sum.server_name,
                local_player_id: sum.local_player_id.map_or(0, |p| p.raw()),
                identity_id: rt
                    .transport
                    .identity_id()
                    .map_or_else(String::new, |id| id.as_str().to_owned()),
                encrypted: rt.transport.is_encrypted(),
                player_count: sum.player_count,
                max_players: sum.max_players,
                rtt_ms: sum.rtt_ms,
                packet_loss_pct: rt.transport.packet_loss_pct(),
                server_tick_hz: rt.transport.server_tick_hz(),
                active_remote_peds: rt.world_sync.active_ped_count() as u32,
                active_remote_vehicles: rt.world_sync.active_vehicle_count() as u32,
                active_remote_props: rt.resources.active_world_markers().len() as u32,
                fps: crate::overlay_d3d12::current_fps(),
                local_nickname: rt.config.nickname.clone(),
                cash: None,
                bank: None,
                voice_enabled: rt.enable_voice,
                voice_ptt: rt.voice_ptt,
                voice_range: rt.voice_range,
                peers,
                ..InWorldHudSnapshot::default()
            });
        }
        crate::diag_log::log(
            "overlay_entered_world",
            &format!("world_ready={}", rt.world_ready),
        );
    }
}

fn run_script_tick_inner(paused: bool) {
    if DETACHING.load(Ordering::Relaxed) {
        return;
    }

    // Cached `VirtualQuery` answers live at most one tick (see `bump_page_cache_epoch`).
    crate::discovery::bump_page_cache_epoch();
    drain_overlay_commands();

    let Ok(mut rt) = runtime_lock().try_lock() else {
        return;
    };
    rt.last_script_tick = Some(Instant::now());
    let Some(title) = rt.title else {
        return;
    };

    poll_transport_and_events(&mut rt);

    let now = Instant::now();

    // Advance the Save-Free Native RAGE9 Boot state machine on the main script tick thread
    // BEFORE `if paused { return; }` so it can stream collision, spawn/unfreeze `LOCAL_PLAYER`,
    // dismiss `CLoadingScreens`, fade in layers 0 & 2, and clear stuck pause flags on an empty `data-mp\`.
    let pending_spawn_pos = rt.pending_respawn.as_ref().map(|r| r.pos);
    if let Some(ref mut bm) = rt.boot_machine {
        let mut ops = EngineBootOps::new(&title);
        if !bm.is_ready() {
            if let Some(pos) = pending_spawn_pos {
                bm.set_spawn_pos(pos);
            }
            let _ = bm.step(&mut ops, now);
        } else if crate::boot_spawn::BootEngineOps::is_session_started(&ops) {
            // Fast 1-byte check: if `CGame::InitSession` finished after `BootPhase::Ready` and
            // cleared `g_world_streaming_enabled`, wake `fn_enable_world_streaming` immediately.
            let _ = crate::boot_spawn::BootEngineOps::enable_world_streaming(&mut ops);
        }
    }

    // Never read/mutate live host engine entities while paused or on loading screens (`cl != 0`).
    if paused {
        crate::overlay_d3d12::set_game_paused(true);
        return;
    }

    // Safely read LOCAL_PLAYER (untagged) and verify `in_play` (not on loading/frontend/pause UI
    // + present in `PED_POOL`). When Save-Free Boot has reached `Ready`, enter `world_ready`
    // immediately; otherwise wait `WORLD_READY_SETTLE` (5 s) as safe fallback.
    let frontend_or_paused = is_frontend_or_paused(title.base, &title.extended_sync);
    crate::overlay_d3d12::set_game_paused(frontend_or_paused);
    let local_ped = read_u64_safe(title.base + title.resolved.local_player)
        .map(untag_ptr)
        .unwrap_or(0);
    let ped_pool_global = title.base + title.resolved.ped_pool;
    let in_play = !frontend_or_paused
        && local_ped != 0
        && compute_local_ped_slot(ped_pool_global, local_ped).is_some();
    let savefree_ready = rt.boot_machine.as_ref().is_some_and(SaveFreeBootMachine::is_ready);
    if !rt.world_ready {
        let occ = if in_play {
            ped_pool_occupied_count(ped_pool_global)
        } else {
            0
        };
        let ready_now = if savefree_ready {
            in_play
        } else if in_play && occ >= WORLD_READY_MIN_PEDS {
            let since = *rt.world_ready_since.get_or_insert(now);
            now.saturating_duration_since(since) >= WORLD_READY_SETTLE
        } else {
            rt.world_ready_since = None;
            false
        };
        if ready_now {
            rt.world_ready = true;
            let _ = rt.world_ready_since.get_or_insert(now);
            crate::diag_log::log(
                "world_ready",
                &format!(
                    "local_ped_active=true occupied_peds={occ} savefree_ready={savefree_ready} ui_flags={}",
                    title.extended_sync.ui_frontend_active.is_some()
                ),
            );
            BLOCK_STORY_SCRIPTS
                .store(rt.config.switches.disable_story_missions, Ordering::Relaxed);
            crate::pause_ui::sync_switches(true, &rt.config.switches);
            crate::story_purge::sync_switches(true, &rt.config.switches);
        }
    } else if rt
        .world_ready_since
        .is_some_and(|since| now.saturating_duration_since(since) >= Duration::from_secs(20))
    {
        crate::story_purge::enable_anim_scene_purge();
    }

    let (mut local_state, mut local_veh_ptr) = if in_play {
        read_local_player_state_with_vehicle(
            title.base,
            &title.extended_sync,
            &title.combat_veh_sync,
            local_ped,
            rt.local_downed,
        )
    } else {
        (None, None)
    };
    if in_play
        && let Some(live_hp) =
            unsafe { engine_read_ped_health(title.base, &title.combat_veh_sync, local_ped) }
        && !rt.local_downed
    {
        rt.local_health = live_hp;
    }

    // Execute queued authoritative server spawn, teleport, health, downed/revive, and weapon directives!
    if rt.world_ready && in_play {
        if let Some((hp, downed)) = rt.pending_local_health.take() {
            unsafe {
                let _ = engine_set_ped_downed(title.base, &title.combat_veh_sync, local_ped, downed);
                let _ = engine_set_ped_health(
                    title.base,
                    &title.combat_veh_sync,
                    local_ped,
                    hp,
                    downed,
                );
            }
        }
        if let Some(weapon_hash) = rt.pending_local_weapon.take()
            && let Some(ped_handle) = read_u32_safe(local_ped + ENTITY_HANDLE_OFF)
        {
            unsafe {
                let _ = engine_equip_ped_weapon(
                    title.base,
                    &title.combat_veh_sync,
                    ped_handle,
                    weapon_hash,
                );
            }
        }
        if let Some(tp) = rt.pending_force_teleport.take() {
            let ok = unsafe {
                StandaloneWorldSync::teleport_local_ped(title, local_ped, tp.pos, tp.heading)
            };
            crate::diag_log::log(
                "force_teleport_exec",
                &format!(
                    "ok={ok} pos=[{:.1},{:.1},{:.1}]",
                    tp.pos[0], tp.pos[1], tp.pos[2]
                ),
            );
            (local_state, local_veh_ptr) = read_local_player_state_with_vehicle(
                title.base,
                &title.extended_sync,
                &title.combat_veh_sync,
                local_ped,
                rt.local_downed,
            );
        } else if let Some(respawn) = rt.pending_respawn.take() {
            // Clear downed/ragdoll state and restore authoritative health on respawn or in-place medic revive.
            rt.local_downed = false;
            rt.local_health = if respawn.health.is_finite() {
                respawn.health.clamp(1.0, 200.0)
            } else {
                100.0
            };
            unsafe {
                let _ = engine_set_ped_downed(title.base, &title.combat_veh_sync, local_ped, false);
                let _ = engine_set_ped_health(
                    title.base,
                    &title.combat_veh_sync,
                    local_ped,
                    rt.local_health,
                    false,
                );
            }
            // Skip teleport when already within 0.5 m (in-place medic `RevivePlayer`).
            let need_tp = local_state.as_ref().is_none_or(|lp| {
                let dx = lp.pos[0] - respawn.pos[0];
                let dy = lp.pos[1] - respawn.pos[1];
                let dz = lp.pos[2] - respawn.pos[2];
                dx * dx + dy * dy + dz * dz > 0.25
            });
            let ok = if need_tp {
                unsafe {
                    StandaloneWorldSync::teleport_local_ped(
                        title,
                        local_ped,
                        respawn.pos,
                        respawn.heading,
                    )
                }
            } else {
                true
            };
            crate::diag_log::log(
                "server_respawn_exec",
                &format!(
                    "ok={ok} in_place={} pos=[{:.1},{:.1},{:.1}] hp={:.1}",
                    !need_tp, respawn.pos[0], respawn.pos[1], respawn.pos[2], rt.local_health
                ),
            );
            (local_state, local_veh_ptr) = read_local_player_state_with_vehicle(
                title.base,
                &title.extended_sync,
                &title.combat_veh_sync,
                local_ped,
                rt.local_downed,
            );
        }

        // First-login RP Character Creator + automatic swap off SP protagonist (Jason/Lucia).
        if rt.transport.status() == ConnectionStatus::Connected
            && let Some(ref lp) = local_state
        {
            if rt.character_locked {
                if let Some(saved_model) = rt.transport.character().map(|c| c.ped_model)
                    && saved_model != 0
                    && lp.ped_model != saved_model
                {
                    rt.world_sync.queue_local_model_swap(saved_model);
                }
            } else if rt.pending_open_creator {
                rt.pending_open_creator = false;
                crate::overlay_d3d12::notify_character_required(&rt.config.nickname);
                if !rt.creator_auto_swapped {
                    rt.creator_auto_swapped = true;
                    // Always run an async streamed local model swap on creator open so even a
                    // save-free boot ped whose model wasn't resident yet streams in visibly!
                    rt.world_sync.queue_local_model_swap(DEFAULT_RP_PED_MODEL);
                }
            }

            let creator_open = crate::overlay_d3d12::is_creator_open();
            let in_veh = (lp.flags & player_flags::IN_VEHICLE) != 0;
            let swap_heading = if creator_open {
                rt.creator_ped_yaw
            } else {
                lp.heading
            };
            if unsafe {
                rt.world_sync
                    .step_local_model_swap(title, lp.pos, swap_heading, in_veh, now)
            } {
                // `LOCAL_PLAYER` was recreated this tick; re-freeze & re-apply preview next tick.
                rt.creator_frozen_ped = 0;
                rt.creator_preview_dirty = true;
                return;
            }

            if creator_open {
                let (anchor_pos, cam_heading) = match rt.creator_anchor {
                    Some(a) => a,
                    None => {
                        let a = (lp.pos, lp.heading);
                        rt.creator_anchor = Some(a);
                        rt.creator_ped_yaw = lp.heading;
                        crate::diag_log::log(
                            "creator_opened",
                            &format!(
                                "pos=[{:.1},{:.1},{:.1}] hdg={:.2} model=0x{:016x}",
                                lp.pos[0], lp.pos[1], lp.pos[2], lp.heading, lp.ped_model
                            ),
                        );
                        a
                    }
                };
                if rt.creator_frozen_ped != local_ped {
                    let _ = unsafe {
                        StandaloneWorldSync::set_local_ped_frozen(title, local_ped, true)
                    };
                    rt.creator_frozen_ped = local_ped;
                    // Re-apply active wardrobe draft immediately whenever the local ped swaps!
                    if rt.creator_preview_appearance.is_some() {
                        rt.creator_preview_dirty = true;
                    }
                }
                StandaloneWorldSync::zero_local_ped_velocity(title, local_ped);
                let dx = lp.pos[0] - anchor_pos[0];
                let dy = lp.pos[1] - anchor_pos[1];
                let dz = lp.pos[2] - anchor_pos[2];
                if dx * dx + dy * dy + dz * dz > 0.0004 {
                    let _ = unsafe {
                        StandaloneWorldSync::teleport_local_ped(
                            title,
                            local_ped,
                            anchor_pos,
                            rt.creator_ped_yaw,
                        )
                    };
                } else {
                    unsafe {
                        StandaloneWorldSync::set_local_ped_heading(
                            title,
                            local_ped,
                            rt.creator_ped_yaw,
                        );
                    }
                }
                if rt.creator_preview_dirty
                    && let Some(preview_app) = rt.creator_preview_appearance.clone()
                {
                    let ok = unsafe {
                        rt.world_sync.apply_local_ped_preview_appearance(
                            title,
                            local_ped,
                            anchor_pos,
                            &preview_app,
                        )
                    };
                    crate::diag_log::log(
                        "metaped_apply",
                        &format!(
                            "ok={ok} hair={} beard={} top={} pants={} shoes={} acc={}",
                            preview_app.hair_style,
                            preview_app.beard_style,
                            preview_app.top_drawable,
                            preview_app.pants_drawable,
                            preview_app.shoes_drawable,
                            preview_app.accessories_drawable
                        ),
                    );
                    rt.creator_preview_dirty = false;
                }
                let _ = rt.world_sync.tick_wardrobe(title);
                let frame =
                    build_creator_camera_frame(anchor_pos, cam_heading, rt.creator_face_zoom);
                set_creator_camera_override(Some(frame));
            } else {
                if rt.creator_frozen_ped != 0 {
                    let _ = unsafe {
                        StandaloneWorldSync::set_local_ped_frozen(title, local_ped, false)
                    };
                    rt.creator_frozen_ped = 0;
                }
                if rt.creator_anchor.is_some() {
                    rt.creator_anchor = None;
                    rt.creator_face_zoom = false;
                    set_creator_camera_override(None);
                    crate::diag_log::log("creator_closed", "unfrozen=true cam_released=true");
                }
            }
        } else {
            set_creator_camera_override(None);
        }

        if now.saturating_duration_since(rt.last_health_log) >= Duration::from_secs(30) {
            rt.last_health_log = now;
            crate::diag_log::log(
                "health_30s",
                &format!(
                    "fps={} ping_ms={} peers={} vehs={} proto={} world_ready={} creator={}",
                    crate::overlay_d3d12::current_fps(),
                    rt.transport.rtt_ms(),
                    rt.transport.remote_players().len(),
                    rt.transport.vehicles().len(),
                    rt.protocol_mode_label(),
                    rt.world_ready,
                    crate::overlay_d3d12::is_creator_open(),
                ),
            );
        }
    }

    // Detect local weapon fire (via `weapon_fire_event_site` hook or fallback trigger edge)
    // and emit `ReliableMsg::WeaponFire(WeaponFireEvent)` to server `LagCompensator`.
    // Strictly suppressed whenever Chat, F8 Console, focused NUI, or Pause Menu has focus!
    let input_suppressed_now = crate::overlay_d3d12::is_gameplay_input_suppressed();
    if input_suppressed_now {
        PENDING_LOCAL_SHOTS.store(0, Ordering::Release);
        rt.prev_fire_key_down = false;
    }
    if !input_suppressed_now
        && let Some(ref lp) = local_state
        && rt.world_ready
        && !rt.local_downed
        && rt.transport.status() == ConnectionStatus::Connected
        && let Some(local_pid) = rt.transport.local_player_id()
    {
        let hooked_shots = PENDING_LOCAL_SHOTS.swap(0, Ordering::AcqRel);
        let fallback_fire = if rt.weapon_fire_hook.is_none() {
            let fire_down = poll_local_fire_input();
            let edge = fire_down && !rt.prev_fire_key_down;
            rt.prev_fire_key_down = fire_down;
            edge && rt
                .last_local_shot_at
                .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(85))
        } else {
            false
        };
        if hooked_shots > 0 || fallback_fire {
            rt.last_local_shot_at = Some(now);
            rt.local_shot_seq = rt.local_shot_seq.wrapping_add(1).max(1);
            let weapon_hash = normalize_weapon_hash(lp.weapon_hash);
            let origin = [lp.pos[0], lp.pos[1], lp.pos[2] + 0.6];
            let (sin_h, cos_h) = lp.heading.sin_cos();
            let dir = [-sin_h, cos_h, 0.0];
            let max_range = if weapon_hash == 0 { 3.0 } else { 250.0 };
            let remote_snap: Vec<(PlayerId, PlayerState)> = rt
                .transport
                .remote_players()
                .iter()
                .filter_map(|(&pid, rp)| rp.latest_state().map(|s| (pid, s.clone())))
                .collect();
            let hit = find_shot_target_hit(origin, dir, max_range, &remote_snap);
            let (claimed_target, claimed_hit_pos, headshot) = match hit {
                Some((tid, hpos, hs)) => (Some(tid), hpos, hs),
                None => (None, [0.0; 3], false),
            };
            let client_time_ms = rt
                .transport
                .estimated_server_time_ms()
                .unwrap_or(0) as u32;
            let fire_ev = WeaponFireEvent {
                shooter_id: local_pid,
                shot_seq: rt.local_shot_seq,
                client_time_ms,
                weapon_hash,
                origin,
                dir,
                claimed_target,
                claimed_hit_pos,
                headshot,
            };
            let _ = rt.transport.send_weapon_fire(&fire_ev);
        }
    }

    if let Some(ref mut state) = local_state
        && rt.world_ready
        && rt.transport.status() == ConnectionStatus::Connected
        && now.saturating_duration_since(rt.last_state_send) >= Duration::from_millis(33)
    {
        rt.last_state_send = now;
        let local_pid = rt.transport.local_player_id().unwrap_or(PlayerId::NONE);
        state.player_id = local_pid;

        // Resolve canonical `veh_net_id` for ANY seated player (driver OR passenger).
        let in_veh = (state.flags & player_flags::IN_VEHICLE) != 0;
        let synced_ptr_nid = local_veh_ptr.and_then(|p| rt.world_sync.net_id_for_veh_ptr(p));
        if in_veh && state.seat_idx > 0 {
            if let Some(nid) = synced_ptr_nid {
                state.veh_net_id = nid;
            }
            // Passenger (`seat_idx > 0`) MUST NOT transmit driver vehicle transform overrides.
            rt.local_driven_veh = None;
        } else if in_veh && state.seat_idx == 0 && state.veh_model != 0 && local_pid.is_valid() {
            // Check if player just entered an already-synced server parked vehicle first!
            let existing_owned = synced_ptr_nid.or_else(|| {
                rt.transport
                    .vehicles()
                    .values()
                    .find(|v| v.owner == local_pid && v.model == state.veh_model)
                    .map(|v| v.net_id)
            });
            let cur_ptr = local_veh_ptr.unwrap_or(0);
            let veh_net_id: NetEntityId;
            let should_send = match &mut rt.local_driven_veh {
                Some((m, nid, last_create, ptr)) if *m == state.veh_model && *ptr == cur_ptr => {
                    if !nid.is_valid()
                        && let Some(found) = existing_owned
                    {
                        *nid = found;
                    }
                    veh_net_id = *nid;
                    if nid.is_valid() {
                        true
                    } else if now.saturating_duration_since(*last_create)
                        >= Duration::from_millis(500)
                    {
                        *last_create = now;
                        true
                    } else {
                        false
                    }
                }
                _ => {
                    let nid = existing_owned.unwrap_or(NetEntityId::NONE);
                    veh_net_id = nid;
                    rt.local_driven_veh = Some((state.veh_model, nid, now, cur_ptr));
                    true
                }
            };
            state.veh_net_id = veh_net_id;
            if should_send {
                let half = state.veh_heading * 0.5;
                let remote_snap: Vec<(PlayerId, PlayerState)> = rt
                    .transport
                    .remote_players()
                    .iter()
                    .filter_map(|(&pid, rp)| rp.latest_state().map(|s| (pid, s.clone())))
                    .collect();
                let seat_occupants =
                    build_vehicle_seat_occupants(veh_net_id, local_pid, 0, &remote_snap);
                let locked = veh_net_id.is_valid()
                    && matches!(
                        rt.transport
                            .get_state_bag(BagTarget::Entity(veh_net_id), "veh:locked"),
                        Some(BagValue::Bool(true))
                    );
                let mut vflags = vehicle_flags::ENGINE_ON;
                if locked {
                    vflags |= vehicle_flags::LOCKED;
                }
                let veh_state = VehicleState {
                    net_id: veh_net_id,
                    owner: local_pid,
                    model: state.veh_model,
                    pos: state.veh_pos,
                    rot_quat: [0.0, 0.0, half.sin(), half.cos()],
                    vel: state.vel,
                    ang_vel: [0.0; 3],
                    steer_angle: 0.0,
                    flags: vflags,
                    seat_occupants,
                };
                let _ = rt.transport.send_vehicle_state(&veh_state);
            }
        } else {
            // Player just exited a synced vehicle: publish one final stationary parked snapshot
            // so the server persists its exact resting coordinates in SQLite.
            if let Some((model, nid, _, prev_ptr)) = rt.local_driven_veh.take()
                && nid.is_valid()
                && prev_ptr != 0
                && let Some(vst) = read_local_player_state(prev_ptr)
            {
                let half = vst.heading * 0.5;
                let parked = VehicleState {
                    net_id: nid,
                    owner: local_pid,
                    model,
                    pos: vst.pos,
                    rot_quat: [0.0, 0.0, half.sin(), half.cos()],
                    vel: [0.0; 3],
                    ang_vel: [0.0; 3],
                    steer_angle: 0.0,
                    flags: 0,
                    seat_occupants: Vec::new(),
                };
                let _ = rt.transport.send_vehicle_state(&parked);
            }
        }
        let _ = rt.transport.send_local_state(state);
    }

    // Standalone AOB-resolved remote-ped, remote-vehicle 6-DOF, and server clock/weather sync!
    if rt.world_ready && in_play {
        if rt.pending_despawn_all {
            rt.pending_despawn_all = false;
            for (_, native_handle) in rt.script_to_native_blips.drain() {
                mp_blip_allowlist_remove(native_handle);
                // SAFETY: running on main script tick thread with valid `title`.
                let _ = unsafe {
                    engine_remove_native_blip(title.base, &title.world_3d_sync, native_handle)
                };
            }
            mp_blip_allowlist_clear();
            crate::discovery::bump_page_cache_epoch();
            // SAFETY: running on main script tick thread with valid `title`.
            unsafe { rt.world_sync.despawn_all(title) };
        } else if rt.transport.status() == ConnectionStatus::Connected
            && let Some(ref lp) = local_state
        {
            let rt_ref = &mut *rt;
            rt_ref.scratch_remote_peds.clear();
            if !crate::overlay_d3d12::is_creator_open() {
                for (pid, ist) in rt_ref.transport.sample_remote_players() {
                    rt_ref.scratch_remote_peds.push((
                        pid,
                        PlayerState {
                            player_id: ist.player_id,
                            pos: ist.pos,
                            heading: ist.heading,
                            vel: ist.vel,
                            ped_model: ist.ped_model,
                            weapon_hash: ist.weapon_hash,
                            flags: ist.flags,
                            veh_net_id: ist.veh_net_id,
                            veh_model: ist.veh_model,
                            veh_pos: ist.veh_pos,
                            veh_heading: ist.veh_heading,
                            seat_idx: ist.seat_idx,
                            ..PlayerState::default()
                        },
                    ));
                }
            }
            rt_ref.scratch_remote_vehs.clear();
            for (&vid, vst) in rt_ref.transport.vehicles() {
                rt_ref.scratch_remote_vehs.push((vid, vst.clone()));
            }
            let control_env = rt_ref.config.switches.server_controls_time_weather;

            // Reconcile client Lua script blips with real native minimap/pause map blips
            // protected by `MP_BLIP_ALLOWLIST` (gracefully falling back to 2D radar blips if
            // native blip AOBs are absent on an alternate host build).
            let script_blips = rt_ref.resources.active_blips();
            let active_script_ids: HashSet<u32> = script_blips.iter().map(|b| b.id).collect();
            let mut removed_script_ids: Vec<u32> = Vec::new();
            for (&sid, &native_h) in &rt_ref.script_to_native_blips {
                if !active_script_ids.contains(&sid) {
                    removed_script_ids.push(sid);
                    mp_blip_allowlist_remove(native_h);
                    // SAFETY: running on main script tick thread with valid `title`.
                    let _ = unsafe {
                        engine_remove_native_blip(title.base, &title.world_3d_sync, native_h)
                    };
                }
            }
            for sid in removed_script_ids {
                rt_ref.script_to_native_blips.remove(&sid);
            }
            let mut fallback_radar_blips: Vec<RadarBlipRender> = Vec::new();
            for sb in &script_blips {
                if let std::collections::hash_map::Entry::Vacant(e) =
                    rt_ref.script_to_native_blips.entry(sb.id)
                {
                    // SAFETY: running on main script tick thread with valid `title`.
                    if let Some(native_h) = unsafe {
                        engine_create_coord_blip(
                            title.base,
                            &title.world_3d_sync,
                            sb.pos,
                            sb.sprite,
                            sb.color,
                        )
                    } {
                        mp_blip_allowlist_insert(native_h);
                        e.insert(native_h);
                    } else {
                        fallback_radar_blips.push(RadarBlipRender {
                            id: sb.id,
                            pos: sb.pos,
                            label: sb.label.clone(),
                            color: COL_ACCENT_BLUE,
                        });
                    }
                }
            }

            // Expire inactive remote voice speakers (> 450 ms since last voice frame).
            rt_ref
                .active_speakers
                .retain(|_, ts| now.saturating_duration_since(*ts) <= Duration::from_millis(450));

            if crate::overlay_d3d12::is_overlay_active() {
                if !rt_ref.entered_world_notified {
                    rt_ref.entered_world_notified = true;
                    crate::overlay_d3d12::notify_entered_world();
                }
                let sum = rt_ref.transport.summary();
                let (cash, bank) = sum
                    .local_player_id
                    .map(|pid| read_local_economy_balances(&rt_ref.transport, pid))
                    .unwrap_or((None, None));
                let peers = rt_ref
                    .transport
                    .remote_players()
                    .iter()
                    .map(|(&pid, rp)| (pid.raw(), rp.nickname.clone()))
                    .collect();
                let world_markers = rt_ref
                    .resources
                    .active_world_markers()
                    .into_iter()
                    .map(|m| WorldMarkerRender {
                        handle: m.id,
                        kind: m.kind,
                        pos: m.pos,
                        scale: m.scale,
                        color: m.color,
                        draw_dist: m.draw_dist,
                    })
                    .collect();
                let world_texts = rt_ref
                    .resources
                    .active_world_texts()
                    .into_iter()
                    .map(|t| WorldTextRender {
                        handle: t.id,
                        pos: t.pos,
                        text: t.text,
                        max_dist: t.max_dist,
                    })
                    .collect();
                let mut nametags = Vec::with_capacity(rt_ref.scratch_remote_peds.len());
                let remote_meta = rt_ref.transport.remote_players();
                let bags = rt_ref.transport.state_bags();
                for &(pid, ref st) in &rt_ref.scratch_remote_peds {
                    let name = remote_meta
                        .get(&pid)
                        .map(|rp| rp.nickname.clone())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| format!("Player {}", pid.raw()));
                    let downed = matches!(
                        bags.get(BagTarget::Player(pid), "player:downed"),
                        Some(BagValue::Bool(true))
                    ) || (st.flags & player_flags::DEAD) != 0;
                    let speaking = rt_ref.active_speakers.contains_key(&pid);
                    let hp_ratio = if downed {
                        0.0
                    } else {
                        match bags.get(BagTarget::Player(pid), "player:health") {
                            Some(BagValue::Float(f)) if f.is_finite() => {
                                ((*f as f32) / 100.0).clamp(0.0, 1.0)
                            }
                            Some(BagValue::Int(i)) => ((*i as f32) / 100.0).clamp(0.0, 1.0),
                            _ => 1.0,
                        }
                    };
                    nametags.push(NametagRender {
                        player_id: pid.raw(),
                        name,
                        world_pos: [st.pos[0], st.pos[1], st.pos[2] + 1.15],
                        health_ratio: hp_ratio,
                        downed,
                        speaking,
                    });
                }
                let camera = crate::overlay_d3d12::read_live_camera_snapshot(
                    title.base,
                    &title.world_3d_sync,
                    false,
                );
                let resmon_entries: Vec<ResmonEntryRender> = rt_ref
                    .resources
                    .resource_metrics_snapshot()
                    .into_iter()
                    .map(|(name, m, handles)| {
                        let avg_us = if m.tick_ema_us > 0.0 {
                            m.tick_ema_us.round() as u64
                        } else {
                            m.last_tick_us
                        };
                        ResmonEntryRender {
                            name,
                            avg_us,
                            peak_us: m.tick_p99_us.max(m.last_tick_us),
                            memory_kb: (m.memory_bytes / 1024) as u32,
                            handles: handles as u32,
                            warnings: m.warnings.min(u64::from(u32::MAX)) as u32,
                        }
                    })
                    .collect();
                let (scope_near, scope_mid, scope_far) = compute_scope_tier_counts(
                    lp.pos,
                    &rt_ref.scratch_remote_peds,
                    &rt_ref.scratch_remote_vehs,
                );
                crate::overlay_d3d12::update_hud_snapshot(InWorldHudSnapshot {
                    connection_status: sum.status.as_str().to_owned(),
                    server_name: sum.server_name,
                    local_player_id: sum.local_player_id.map_or(0, |p| p.raw()),
                    identity_id: rt_ref
                        .transport
                        .identity_id()
                        .map_or_else(String::new, |id| id.as_str().to_owned()),
                    encrypted: rt_ref.transport.is_encrypted(),
                    player_count: sum.player_count,
                    max_players: sum.max_players,
                    rtt_ms: sum.rtt_ms,
                    packet_loss_pct: rt_ref.transport.packet_loss_pct(),
                    server_tick_hz: rt_ref.transport.server_tick_hz(),
                    active_remote_peds: rt_ref.world_sync.active_ped_count() as u32,
                    active_remote_vehicles: rt_ref.world_sync.active_vehicle_count() as u32,
                    active_remote_props: rt_ref.resources.active_world_markers().len() as u32,
                    fps: crate::overlay_d3d12::current_fps(),
                    local_nickname: rt_ref.config.nickname.clone(),
                    cash,
                    bank,
                    voice_enabled: rt_ref.enable_voice,
                    voice_ptt: rt_ref.voice_ptt,
                    voice_range: rt_ref.voice_range,
                    peers,
                    camera,
                    world_markers,
                    world_texts,
                    nametags,
                    radar_blips: fallback_radar_blips,
                    resmon_entries,
                    lmp3_caps: rt_ref.negotiated_lmp3_caps.bits(),
                    local_pos: lp.pos,
                    local_heading_deg: lp.heading.to_degrees().rem_euclid(360.0),
                    scope_near_count: scope_near,
                    scope_mid_count: scope_mid,
                    scope_far_count: scope_far,
                    netdump_active: rt_ref.netdump.is_active(),
                    proton_fallback_commands: Vec::new(),
                });
            }

            // Poll edge-triggered gameplay controls (`E`, `G`, `L`, `Tab`, `I`, `M`, `Alt`) for
            // client Lua `IsControlJustPressed`, suppressed whenever chat / F8 / focused NUI is open.
            let input_suppressed = crate::overlay_d3d12::is_gameplay_input_suppressed();
            let pressed_edges = poll_gameplay_control_edges(
                &mut rt_ref.prev_control_keys_down,
                input_suppressed,
            );
            rt_ref
                .resources
                .set_control_input_state(pressed_edges, input_suppressed);

            // Attach live WebView2 NUI compositor to the captured game HWND with isolated
            // `<data-mp>\nui-cache\` profile (automatic HeadlessFallback if runtime is absent).
            let captured_hwnd = crate::overlay_d3d12::captured_game_hwnd();
            if captured_hwnd != 0 {
                let nui_cache_dir = americasm_nui::nui_profile_dir_for_server(
                    &crate::isolation::resolve_data_dir(rt_ref.dll_dir.as_deref()).join("nui-cache"),
                    &rt_ref.last_connected_endpoint,
                );
                let _ = rt_ref.resources.attach_nui_hwnd_with_dir(
                    captured_hwnd,
                    nui_cache_dir,
                    rt_ref.dll_dir.clone(),
                );
                let webview2_ok = matches!(
                    rt_ref.resources.nui().backend_mode(),
                    NuiBackendMode::WebView2DirectComposition
                );
                crate::overlay_d3d12::sync_proton_fallback_webview2(webview2_ok);
            }

            // Tick sandboxed client Lua 5.4 resources at 20 Hz (`< 480 us` watchdog).
            let mut lua_players = BTreeMap::new();
            if let Some(lid) = rt_ref.transport.local_player_id() {
                lua_players.insert(lid, lp.pos);
            }
            for &(pid, ref st) in &rt_ref.scratch_remote_peds {
                lua_players.insert(pid, st.pos);
            }
            let native_snap = LocalPlayerNativeState {
                pos: lp.pos,
                heading_deg: lp.heading.to_degrees(),
                health: rt_ref.local_health,
                in_vehicle: (lp.flags & player_flags::IN_VEHICLE) != 0,
                current_shop: None,
            };
            let lua_flush = rt_ref.resources.poll_and_tick(
                now,
                lua_players,
                rt_ref.transport.state_bags(),
                &[],
                Some(&native_snap),
            );
            apply_client_script_flush(rt_ref, lua_flush);
            let local_pid = rt_ref.transport.local_player_id();
            // SAFETY: running on main script tick thread with valid `title`.
            unsafe {
                rt_ref.world_sync.step_main_thread(
                    title,
                    local_pid,
                    local_ped,
                    lp.pos,
                    local_veh_ptr,
                    lp.seat_idx,
                    lp.veh_net_id,
                    &rt_ref.scratch_remote_peds,
                    &rt_ref.scratch_remote_vehs,
                    rt_ref.transport.state_bags(),
                    control_env,
                    now,
                );
            }

            // OneSync ambient vehicle sync (1 Hz): gate local random spawns when zone is already
            // populated (`world:pop_owner == false`) or promote nearby street cars when owner.
            if let Some(lid) = rt_ref.transport.local_player_id()
                && let Some(BagValue::Bool(is_pop_owner)) = rt_ref
                    .transport
                    .get_state_bag(BagTarget::Player(lid), "world:pop_owner")
            {
                let pop_owner = *is_pop_owner;
                crate::world_sync::set_block_ambient_vehicles(!pop_owner);
                if now.saturating_duration_since(rt_ref.last_veh_pop_sync) >= Duration::from_secs(1)
                {
                    rt_ref.last_veh_pop_sync = now;
                    let mut promotions = Vec::new();
                    unsafe {
                        rt_ref.world_sync.step_onesync_ambient_vehicles(
                            title,
                            lp.pos,
                            local_veh_ptr,
                            pop_owner,
                            now,
                            &mut promotions,
                        );
                    }
                    for v in promotions {
                        let _ = rt_ref.transport.send_vehicle_state(&v);
                    }
                }
            }

            // 48 kHz Opus voice TX/RX proximity spatial pump (strictly MP-connected, graceful headless).
            if rt_ref.enable_voice {
                rt_ref.ensure_voice_initialized();
                let local_id = rt_ref.transport.local_player_id();
                let incoming_voice = rt_ref.transport.drain_voice_frames();
                for vf in &incoming_voice {
                    if vf.speaker_id.is_valid() {
                        rt_ref.active_speakers.insert(vf.speaker_id, now);
                    }
                }
                if let Some(ref mut voice) = rt_ref.voice {
                    if let Some(lid) = local_id {
                        for _ in 0..4 {
                            let Some(frame) = voice.poll_tx_frame(lid) else {
                                break;
                            };
                            let _ = rt_ref.transport.send_voice_frame(&frame);
                        }
                    }
                    if !incoming_voice.is_empty() {
                        voice.ingest_rx_frames(incoming_voice, now);
                    }
                    if now.saturating_duration_since(rt_ref.last_voice_mix)
                        >= Duration::from_millis(20)
                    {
                        rt_ref.last_voice_mix = now;
                        rt_ref.scratch_speaker_positions.clear();
                        for &(pid, ref st) in &rt_ref.scratch_remote_peds {
                            rt_ref.scratch_speaker_positions.insert(pid, st.pos);
                        }
                        let live_cam = crate::overlay_d3d12::read_live_camera_snapshot(
                            title.base,
                            &title.world_3d_sync,
                            false,
                        );
                        let listener = camera_listener_pose(live_cam, lp.pos, lp.heading);
                        let local_occlusion = if (lp.flags & player_flags::IN_VEHICLE) != 0 {
                            0.65
                        } else {
                            0.0
                        };
                        let _ = voice.step_rx_mix_v2(
                            listener,
                            &rt_ref.scratch_speaker_positions,
                            local_occlusion,
                            now,
                        );
                    }
                }
            }
        }
    }

    // Periodic non-destructive World Map story-blip sweep (1 Hz) when enabled.
    if rt.world_ready
        && in_play
        && rt.config.switches.disable_mission_markers_blips
        && now.saturating_duration_since(rt.last_blip_sweep) >= Duration::from_secs(1)
    {
        rt.last_blip_sweep = now;
        let swept = sweep_story_blips_at(
            title.base + title.resolved.g_blip_pool,
            ped_pool_global,
            local_ped,
        );
        if swept > 0 {
            BLIPS_SWEPT.fetch_add(swept as u64, Ordering::Relaxed);
        }
    }
}

/// Optional `cam_commit_site` before-hook: overrides `camFrame` (`RCX`) with our front-facing
/// Character Creator studio camera ONLY while the Character Creator modal is open.
extern "C" fn on_cam_commit_before(regs: *mut HookRegs, _user: usize) {
    if !CREATOR_CAM_ACTIVE.load(Ordering::Acquire) || regs.is_null() {
        return;
    }
    ffi_guard("asi::on_cam_commit_before", (), || {
        let Some(cell) = CREATOR_CAM_FRAME.get() else {
            return;
        };
        let Ok(guard) = cell.try_lock() else {
            return;
        };
        let Some(frame) = *guard else {
            return;
        };
        drop(guard);
        let cam_frame_ptr = unsafe { (*regs).rcx as usize };
        if cam_frame_ptr < 0x1_0000 || !is_writable_range(cam_frame_ptr, 0x40) {
            return;
        }
        // SAFETY: `cam_frame_ptr` is RAGE9's live `camFrame*` (`[Right, Forward, Up, Pos(w=0)]`)
        // verified writable for `[+0x00..+0x40]` right before `cam_commit_rendered_frame`.
        unsafe {
            std::ptr::write_unaligned(cam_frame_ptr as *mut [[f32; 4]; 4], frame);
        }
    });
}

/// Optional `weapon_fire_event_site` after-hook: atomically records a local weapon discharge
/// without touching mutexes inside the engine hook trampoline.
extern "C" fn on_weapon_fire_after(_regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_weapon_fire_after", (), || {
        PENDING_LOCAL_SHOTS.fetch_add(1, Ordering::AcqRel);
    });
}

/// `CVehicleFactory::CreateVehicle + 8` (`ValidateVehicleParams`) after-hook: suppresses local
/// random ambient vehicle spawns whenever OneSync marks another player / server as zone owner.
extern "C" fn on_vehicle_validate_after(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_vehicle_validate_after", (), || {
        if !regs.is_null() && crate::world_sync::should_block_ambient_vehicle_spawn() {
            unsafe { (*regs).rax = 0 };
        }
    });
}

/// `scrThread::CreateThread` entry detour filtering blocked SP story/prologue script hashes.
extern "C" fn on_create_thread(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_create_thread", (), || {
        if !BLOCK_STORY_SCRIPTS.load(Ordering::Relaxed) || regs.is_null() {
            return;
        }
        // SAFETY: `regs` is our valid 16-byte aligned HookRegs frame.
        let r = unsafe { &mut *regs };
        let prog_hash = r.rcx as u32;
        if STORY_DENY_HASHES.contains(&prog_hash) {
            r.rcx = 0;
        }
    });
}

/// Returns `true` when any AOB-resolved frontend/loading-screen or pause global is active.
/// Gracefully returns `false` for unresolved optional globals on unknown future builds.
fn is_frontend_or_paused(base: usize, ext: &ResolvedExtendedSync) -> bool {
    let flag_active = |rva: Option<usize>| -> bool {
        let Some(rva) = rva else {
            return false;
        };
        let addr = base.wrapping_add(rva);
        if !is_readable_range(addr, 1) {
            return true;
        }
        // SAFETY: verified committed readable byte at AOB-resolved global flag.
        unsafe { std::ptr::read_unaligned(addr as *const u8) != 0 }
    };
    flag_active(ext.ui_frontend_active)
        || flag_active(ext.user_pause)
        || flag_active(ext.menu_pause)
        || flag_active(ext.sys_pause)
}

/// Parses a `cta:spawn:ServerRespawn` Lua NetEvent payload (`{ x, y, z, heading }`) into a
/// [`ServerRespawn`] directive so fresh standalone clients teleport cleanly to the server spawn.
fn parse_lua_server_respawn(payload: &[u8]) -> Option<ServerRespawn> {
    let args = decode_script_args(payload).ok()?;
    let ScriptValue::Map(map) = args.first()? else {
        return None;
    };
    let as_f32 = |key: &str| -> Option<f32> {
        match map.get(key)? {
            ScriptValue::Float(v) if v.is_finite() => Some(*v as f32),
            ScriptValue::Int(v) => Some(*v as f32),
            _ => None,
        }
    };
    let pos = [as_f32("x")?, as_f32("y")?, as_f32("z")?];
    if !is_valid_world_pos(pos) {
        return None;
    }
    let heading = as_f32("heading").unwrap_or(0.0);
    Some(ServerRespawn {
        player_id: PlayerId::NONE,
        pos,
        heading,
        ped_model: 0,
        health: 200.0,
    })
}

/// Safely reads local player's sector-decoded `[f32; 3]`, heading, and `ped_model`.
pub fn read_local_player_state(ped: usize) -> Option<PlayerState> {
    if !is_readable_range(ped, 0xA0) {
        return None;
    }
    // SAFETY: verified `[ped, ped + 0xA0)` is committed & readable.
    let block = unsafe { std::slice::from_raw_parts(ped as *const u8, 0xA0) };
    // Strip low 4-bit host engine pointer tags before dereferencing `CBaseModelInfo*`.
    let model_info = untag_ptr(u64::from_le_bytes(block[0x20..0x28].try_into().ok()?));
    let m44 = f32::from_le_bytes(block[0x44..0x48].try_into().ok()?);
    let m54 = f32::from_le_bytes(block[0x54..0x58].try_into().ok()?);
    let local_x = f32::from_le_bytes(block[0x70..0x74].try_into().ok()?);
    let local_y = f32::from_le_bytes(block[0x74..0x78].try_into().ok()?);
    let z = f32::from_le_bytes(block[0x78..0x7C].try_into().ok()?);
    let sector_x = i16::from_le_bytes(block[0x7C..0x7E].try_into().ok()?);
    let sector_y = i16::from_le_bytes(block[0x7E..0x80].try_into().ok()?);

    let world_x = local_x + f32::from(sector_x) * WORLD_SECTOR_SCALE;
    let world_y = local_y + f32::from(sector_y) * WORLD_SECTOR_SCALE;
    let heading = m44.atan2(m54);
    if !world_x.is_finite() || !world_y.is_finite() || !z.is_finite() || !heading.is_finite() {
        return None;
    }

    let ped_model = if model_info != 0 {
        model_info
            .checked_add(0x60)
            .and_then(read_u64_safe)
            .unwrap_or(0)
    } else {
        0
    };

    Some(PlayerState {
        pos: [world_x, world_y, z],
        heading,
        ped_model,
        ..PlayerState::default()
    })
}

/// Resolves a ped ECS component pointer (`slot`: e.g. `PED_COMP_PHYSICS_SLOT = 0x32` or
/// `PED_COMP_VEHICLE_SLOT = 0x47`) via AOB-resolved `ped_comp_stride`/`ped_comp_map`/`ped_comp_pools`.
fn read_ped_component_ptr(
    base: usize,
    ext: &ResolvedExtendedSync,
    ped_handle: u32,
    slot: usize,
    min_elem_size: usize,
) -> Option<usize> {
    let (Some(stride_rva), Some(map_rva), Some(pools_rva)) =
        (ext.ped_comp_stride, ext.ped_comp_map, ext.ped_comp_pools)
    else {
        return None;
    };
    let ped_idx = (ped_handle & 0x1_ffff) as usize;
    let stride = read_u32_safe(base + stride_rva)? as usize;
    let map_ptr = untag_ptr(read_u64_safe(base + map_rva)?);
    let pools_ptr = untag_ptr(read_u64_safe(base + pools_rva)?);
    if stride <= slot || map_ptr == 0 || pools_ptr == 0 {
        return None;
    }
    let slot_addr = map_ptr.saturating_add((ped_idx * stride + slot) * 2);
    let comp_idx = read_u16_safe(slot_addr)?;
    if comp_idx == 0xffff {
        return None;
    }
    let pool_base = untag_ptr(read_u64_safe(pools_ptr + slot * 16)?);
    let elem_size = read_u64_safe(pools_ptr + slot * 16 + 8)? as usize;
    if pool_base == 0 || elem_size < min_elem_size {
        return None;
    }
    Some(pool_base.saturating_add(usize::from(comp_idx) * elem_size))
}

/// Reads live local combat input flags `(is_aiming, is_crouching)` without interfering with overlay/NUI focus.
#[cfg(all(windows, target_arch = "x86_64"))]
fn poll_local_combat_input() -> (bool, bool) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    const VK_RBUTTON: i32 = 0x02;
    const VK_LCONTROL: i32 = 0xA2;
    let aiming = (unsafe { GetAsyncKeyState(VK_RBUTTON) } as u16 & 0x8000) != 0;
    let crouching = (unsafe { GetAsyncKeyState(VK_LCONTROL) } as u16 & 0x8000) != 0;
    (aiming, crouching)
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
fn poll_local_combat_input() -> (bool, bool) {
    (false, false)
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn poll_local_fire_input() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    const VK_LBUTTON: i32 = 0x01;
    (unsafe { GetAsyncKeyState(VK_LBUTTON) } as u16 & 0x8000) != 0
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
fn poll_local_fire_input() -> bool {
    false
}

/// Reads local player pose, physics velocity (`PED_COMP_PHYSICS = 0x32` at `+0x620`), live weapon,
/// combat flags (`AIMING`/`DEAD`/`SPRINTING`/`CROUCHING`), and multi-seat vehicle occupancy
/// (`PED_COMP_VEHICLE = 0x47`, `PED_IN_VEHICLE_BIT = 0x20` at `+0x10`, `seat_idx = 0..=15`).
fn read_local_player_state_with_vehicle(
    base: usize,
    ext: &ResolvedExtendedSync,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
    local_downed: bool,
) -> (Option<PlayerState>, Option<usize>) {
    let Some(mut state) = read_local_player_state(ped) else {
        return (None, None);
    };
    let mut veh_ptr_out: Option<usize> = None;
    let ped_handle = read_u32_safe(ped + ENTITY_HANDLE_OFF);

    if let Some(handle) = ped_handle {
        // 1. Live physics velocity `[f32; 3]` from `PED_COMP_PHYSICS = 0x32` at `+0x620`.
        if let Some(comp32) =
            read_ped_component_ptr(base, ext, handle, PED_COMP_PHYSICS_SLOT, PED_PHYSICS_VEL_OFF + 12)
            && is_readable_range(comp32 + PED_PHYSICS_VEL_OFF, 12)
        {
            let vx = read_f32_safe_rt(comp32 + PED_PHYSICS_VEL_OFF).unwrap_or(0.0);
            let vy = read_f32_safe_rt(comp32 + PED_PHYSICS_VEL_OFF + 4).unwrap_or(0.0);
            let vz = read_f32_safe_rt(comp32 + PED_PHYSICS_VEL_OFF + 8).unwrap_or(0.0);
            if vx.is_finite() && vy.is_finite() && vz.is_finite() {
                state.vel = [vx, vy, vz];
            }
        }

        // 2. Live equipped weapon hash via AOB-resolved `ped_get_equipped_weapon_in_slot` / `ped_comp_weapon_get`.
        state.weapon_hash = unsafe { engine_read_ped_weapon_hash(base, cv, handle) };

        // 3. Multi-seat vehicle occupancy (`PED_IN_VEHICLE_BIT = 0x20` at `[comp47 + 0x10]`, `veh_ptr` at `+0x898`)
        //    with fallback to `PED_COMP_VEH_ALT_SLOT = 0x46` (`+0xdb2` flag, `+0xda0` ptr).
        let mut seated_veh: Option<usize> = None;
        if let Some(comp47) =
            read_ped_component_ptr(base, ext, handle, PED_COMP_VEHICLE_SLOT, PED_VEHICLE_PTR_OFF + 8)
            && read_u8_safe(comp47 + PED_VEHICLE_FLAGS_OFF)
                .is_some_and(|flags| (flags & PED_IN_VEHICLE_BIT) != 0)
            && let Some(veh_ptr) = read_u64_safe(comp47 + PED_VEHICLE_PTR_OFF).map(untag_ptr)
            && veh_ptr != 0
            && read_u8_safe(veh_ptr + ENTITY_TYPE_OFF) == Some(ENTITY_TYPE_VEHICLE)
        {
            seated_veh = Some(veh_ptr);
        }
        if seated_veh.is_none()
            && let Some(comp46) =
                read_ped_component_ptr(base, ext, handle, PED_COMP_VEH_ALT_SLOT, PED_VEH_ALT_FLAG_OFF + 1)
            && read_u8_safe(comp46 + PED_VEH_ALT_FLAG_OFF).is_some_and(|flag| (flag & 1) != 0)
            && let Some(veh_ptr) = read_u64_safe(comp46 + PED_VEH_ALT_PTR_OFF).map(untag_ptr)
            && veh_ptr != 0
            && read_u8_safe(veh_ptr + ENTITY_TYPE_OFF) == Some(ENTITY_TYPE_VEHICLE)
        {
            seated_veh = Some(veh_ptr);
        }
        if let Some(veh_ptr) = seated_veh
            && let Some(veh_st) = read_local_player_state(veh_ptr)
            && veh_st.ped_model != 0
        {
            state.veh_model = veh_st.ped_model;
            state.veh_pos = veh_st.pos;
            state.veh_heading = veh_st.heading;
            state.seat_idx = unsafe { engine_detect_local_vehicle_seat(base, cv, veh_ptr, ped) };
            veh_ptr_out = Some(veh_ptr);
        }
    }

    let in_vehicle = veh_ptr_out.is_some();
    let engine_dead =
        unsafe { engine_is_ped_dead_or_fatal_with_ecs(base, ext, cv, ped, ped_handle) };
    let (is_aiming, is_crouching) = if crate::overlay_d3d12::is_gameplay_input_suppressed() {
        (false, false)
    } else {
        poll_local_combat_input()
    };
    state.flags = compute_local_player_flags(
        in_vehicle,
        state.vel,
        state.weapon_hash,
        is_aiming,
        is_crouching,
        local_downed || engine_dead,
    );
    (Some(state), veh_ptr_out)
}

fn read_f32_safe_rt(addr: usize) -> Option<f32> {
    read_u32_safe(addr).map(f32::from_bits)
}

fn read_u16_safe(addr: usize) -> Option<u16> {
    if !is_readable_range(addr, 2) {
        return None;
    }
    Some(unsafe { std::ptr::read_unaligned(addr as *const u16) })
}

fn bag_value_as_economy_amount(val: &BagValue) -> Option<i64> {
    match val {
        BagValue::Int(v) => Some(*v),
        BagValue::Float(f) if f.is_finite() => Some(f.round() as i64),
        BagValue::Str(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Parses `"cash"` and `"bank"` balances from `"economy:balance"` JSON strings.
pub fn parse_economy_balance_json(raw: &str) -> (Option<i64>, Option<i64>) {
    fn extract_field(raw: &str, key: &str) -> Option<i64> {
        let needle = format!("\"{key}\"");
        let idx = raw.find(&needle)?;
        let after_key = &raw[idx + needle.len()..];
        let colon = after_key.find(':')?;
        let mut rest = after_key[colon + 1..].trim_start();
        if let Some(quoted) = rest.strip_prefix('"') {
            let end = quoted.find('"')?;
            return quoted[..end].trim().parse::<i64>().ok();
        }
        let end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '-'))
            .unwrap_or(rest.len());
        rest = &rest[..end];
        rest.parse::<i64>().ok()
    }
    (extract_field(raw, "cash"), extract_field(raw, "bank"))
}

/// Reads the local player's `(cash, bank)` from State Bags (`"player:economy:{cash,bank}"`,
/// `"economy:{cash,bank}"`, AND `"economy:balance"` JSON on both `Player` and `Entity` targets).
pub fn read_local_economy_balances(
    transport: &ClientTransport,
    local_pid: PlayerId,
) -> (Option<i64>, Option<i64>) {
    let mut cash: Option<i64> = None;
    let mut bank: Option<i64> = None;
    let targets = [
        BagTarget::Player(local_pid),
        BagTarget::Entity(NetEntityId(u32::from(local_pid.raw()))),
    ];
    for target in targets {
        if cash.is_none() {
            cash = ["player:economy:cash", "economy:cash", "cash"]
                .iter()
                .find_map(|k| {
                    transport
                        .get_state_bag(target, k)
                        .and_then(bag_value_as_economy_amount)
                });
        }
        if bank.is_none() {
            bank = ["player:economy:bank", "economy:bank", "bank"]
                .iter()
                .find_map(|k| {
                    transport
                        .get_state_bag(target, k)
                        .and_then(bag_value_as_economy_amount)
                });
        }
        if (cash.is_none() || bank.is_none())
            && let Some(BagValue::Str(json)) = transport.get_state_bag(target, "economy:balance")
        {
            let (jc, jb) = parse_economy_balance_json(json);
            if cash.is_none() {
                cash = jc;
            }
            if bank.is_none() {
                bank = jb;
            }
        }
        if cash.is_some() && bank.is_some() {
            break;
        }
    }
    (cash, bank)
}

/// Non-destructively hides SP story/activity blips in `g_BlipPool` while preserving
/// the local player blip (both direct-pointer `CRegdEntityBlipTarget` and pool-slot
/// `CEntityBlipTarget` / `EntityEx`) and Compass N/S/E/W (`0xd981_9535`).
///
/// Uses host engine's exact `fwPool<CBlip>` layout: `u32` flags at `[pool+0x28]` (`cap * 4` bytes)
/// tested against `alloc_mask = u32[pool+0x30]` (`(slot_flags & alloc_mask) == alloc_mask` for
/// occupied, `((!slot_flags) & alloc_mask) != 0` for free), skips `PENDING_DELETE`
/// (`u8[blip+0x14a] != 0`), and validates writable storage pages.
pub fn sweep_story_blips_at(
    blip_pool_global: usize,
    ped_pool_global: usize,
    local_ped: usize,
) -> usize {
    let allowlist = mp_blip_allowlist_lock()
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default();
    sweep_story_blips_with_allowlist(blip_pool_global, ped_pool_global, local_ped, &allowlist)
}

/// Pure testable variant of [`sweep_story_blips_at`] taking an explicit `allowlist` of native MP
/// blip handles (`[CBlip + 0x140]`) that must NEVER be hidden by the story-blip sweeper.
pub fn sweep_story_blips_with_allowlist(
    blip_pool_global: usize,
    ped_pool_global: usize,
    local_ped: usize,
    mp_blip_allowlist: &HashSet<u32>,
) -> usize {
    let Some(pool_ptr) = read_u64_safe(blip_pool_global)
        .map(untag_ptr)
        .filter(|&p| p != 0)
    else {
        return 0;
    };
    if !is_readable_range(pool_ptr, 0x38) {
        return 0;
    }
    let storage = read_u64_safe(pool_ptr).map(untag_ptr).unwrap_or(0);
    let stride = read_u32_safe(pool_ptr + 0x08).unwrap_or(0) as usize;
    let cap = read_u32_safe(pool_ptr + 0x0c).unwrap_or(0) as usize;
    let flags_ptr = read_u64_safe(pool_ptr + 0x28).map(untag_ptr).unwrap_or(0);
    let alloc_mask = read_u32_safe(pool_ptr + 0x30).unwrap_or(0);
    if storage == 0
        || flags_ptr == 0
        || alloc_mask == 0
        || stride != BLIP_STRIDE
        || cap == 0
        || cap > 8192
    {
        return 0;
    }
    let Some(flags_bytes) = cap.checked_mul(4) else {
        return 0;
    };
    let Some(storage_bytes) = cap.checked_mul(BLIP_STRIDE) else {
        return 0;
    };
    if !is_readable_range(flags_ptr, flags_bytes) || !is_writable_range(storage, storage_bytes) {
        return 0;
    }

    let local_ped = untag_ptr(local_ped as u64);
    let local_ped_slot = compute_local_ped_slot(ped_pool_global, local_ped);

    let mut hidden = 0usize;
    for idx in 0..cap {
        // SAFETY: `[flags_ptr, flags_ptr + cap * 4)` verified committed & readable.
        let slot_flags = unsafe { std::ptr::read_unaligned((flags_ptr + idx * 4) as *const u32) };
        if ((!slot_flags) & alloc_mask) != 0 {
            continue; // free slot
        }

        let blip = storage + idx * BLIP_STRIDE;
        // Skip blips queued for engine removal (`PENDING_DELETE`).
        // SAFETY: `[storage, storage + cap * BLIP_STRIDE)` verified committed & writable.
        if unsafe { *((blip + 0x14a) as *const u8) } != 0 {
            continue;
        }

        let name_hash = unsafe { std::ptr::read_unaligned((blip + 0x88) as *const u32) };
        if name_hash == BLIP_COMPASS_HASH {
            continue;
        }
        // Preserve MP script blips explicitly registered in `MP_BLIP_ALLOWLIST` (`[CBlip + 0x140]`).
        let blip_handle = unsafe { std::ptr::read_unaligned((blip + 0x140) as *const u32) };
        if blip_handle != 0 && mp_blip_allowlist.contains(&blip_handle) {
            continue;
        }

        // Preserve local player arrow (both `CRegdEntityBlipTarget` and `CEntityBlipTarget`/`EntityEx`).
        let target_raw = unsafe { std::ptr::read_unaligned((blip + 0xb0) as *const u64) };
        let target = untag_ptr(target_raw);
        if target != 0 && local_ped != 0 {
            if target
                .checked_add(0x20)
                .and_then(read_u64_safe)
                .map(untag_ptr)
                == Some(local_ped)
            {
                continue;
            }
            if let Some(lp_slot) = local_ped_slot
                && target.checked_add(0x4a).and_then(read_u8_safe) == Some(2)
                && target
                    .checked_add(0x0c)
                    .and_then(read_u32_safe)
                    .is_some_and(|h| (h & 0x1_ffff) == lp_slot)
            {
                continue;
            }
        }

        let display_mask_ptr = (blip + 0xa9) as *mut u8;
        let flags_114_ptr = (blip + 0x114) as *mut u16;
        // SAFETY: blip slot is inside verified writable `g_BlipPool` storage.
        unsafe {
            let cur_mask = *display_mask_ptr;
            let cur_flags = std::ptr::read_unaligned(flags_114_ptr);
            if cur_mask != 0 || (cur_flags & 0x20) == 0 {
                *display_mask_ptr = 0;
                std::ptr::write_unaligned(flags_114_ptr, cur_flags | 0x20);
                hidden += 1;
            }
        }
    }
    hidden
}

/// Scans host engine `fwPool<CPed>` occupation flags at `[pool+0x28]` against `alloc_mask` (`[pool+0x30]`),
/// matching `mp.rs` (`((!slot_flags) & alloc_mask) == 0` for occupied slots).
pub fn ped_pool_occupied_count(ped_pool_global: usize) -> u32 {
    let Some(pool_ptr) = read_u64_safe(ped_pool_global)
        .map(untag_ptr)
        .filter(|&p| p != 0)
    else {
        return 0;
    };
    if !is_readable_range(pool_ptr, 0x38) {
        return 0;
    }
    let cap = read_u32_safe(pool_ptr + 0x0c).unwrap_or(0) as usize;
    let flags_ptr = read_u64_safe(pool_ptr + 0x28).map(untag_ptr).unwrap_or(0);
    let alloc_mask = read_u32_safe(pool_ptr + 0x30).unwrap_or(0);
    if flags_ptr == 0 || alloc_mask == 0 || cap == 0 || cap > 65_536 {
        return 0;
    }
    let scan_cap = cap.min(4096);
    let Some(flags_bytes) = scan_cap.checked_mul(4) else {
        return 0;
    };
    if !is_readable_range(flags_ptr, flags_bytes) {
        return 0;
    }
    let mut occupied = 0u32;
    for idx in 0..scan_cap {
        // SAFETY: `[flags_ptr, flags_ptr + scan_cap * 4)` verified committed & readable.
        let slot_flags = unsafe { std::ptr::read_unaligned((flags_ptr + idx * 4) as *const u32) };
        if ((!slot_flags) & alloc_mask) == 0 {
            occupied = occupied.saturating_add(1);
        }
    }
    occupied
}

fn compute_local_ped_slot(ped_pool_global: usize, local_ped: usize) -> Option<u32> {
    if local_ped == 0 {
        return None;
    }
    let pool_ptr = read_u64_safe(ped_pool_global)
        .map(untag_ptr)
        .filter(|&p| p != 0)?;
    if !is_readable_range(pool_ptr, 0x18) {
        return None;
    }
    let storage = read_u64_safe(pool_ptr).map(untag_ptr)?;
    let stride = read_u32_safe(pool_ptr + 0x08)? as usize;
    let cap = read_u32_safe(pool_ptr + 0x0c)? as usize;
    if storage == 0 || stride == 0 || cap == 0 || local_ped < storage {
        return None;
    }
    let diff = local_ped - storage;
    if !diff.is_multiple_of(stride) {
        return None;
    }
    let slot = diff / stride;
    if slot < cap {
        u32::try_from(slot).ok()
    } else {
        None
    }
}

fn read_u8_safe(addr: usize) -> Option<u8> {
    if !is_readable_range(addr, 1) {
        return None;
    }
    // SAFETY: verified 1 byte committed & readable.
    Some(unsafe { *(addr as *const u8) })
}

fn read_u64_safe(addr: usize) -> Option<u64> {
    if !is_readable_range(addr, 8) {
        return None;
    }
    // SAFETY: verified 8 bytes committed & readable.
    Some(unsafe { std::ptr::read_unaligned(addr as *const u64) })
}

fn read_u32_safe(addr: usize) -> Option<u32> {
    if !is_readable_range(addr, 4) {
        return None;
    }
    // SAFETY: verified 4 bytes committed & readable.
    Some(unsafe { std::ptr::read_unaligned(addr as *const u32) })
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

/// Computes the directory containing the loaded DLL module on Windows.
///
/// # Safety
/// `hmodule` must be a valid `HMODULE` passed by Windows `DllMain` or null.
#[cfg(all(windows, target_arch = "x86_64"))]
pub unsafe fn dll_dir_from_hmodule(hmodule: *mut core::ffi::c_void) -> Option<PathBuf> {
    use windows_sys::Win32::System::LibraryLoader::GetModuleFileNameW;
    let mut buf = [0u16; 1024];
    // SAFETY: querying module path of our own HMODULE.
    let len = unsafe { GetModuleFileNameW(hmodule, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    let path = PathBuf::from(String::from_utf16_lossy(&buf[..len]));
    path.parent().map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::UdpSocket;

    use americasm_proto::{
        Lmp2Frame, PROTOCOL_VERSION, Packet, PacketHeader, PacketPayload, PlayerIdentity,
        ReliableMsg, ServerHandshakeContext, ServerInfo, encode_packet, header_flags,
        parse_lmp2_frame,
    };

    #[test]
    fn nonfatal_tick_hook_fallback_completes_lmp2_aead_handshake_and_writes_diag_log() {
        let tmp =
            std::env::temp_dir().join(format!("cta_asi_tick_fallback_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        // 1. Verify CTA_SERVER / CTA_NICKNAME env overrides normalize portless host & enable auto-connect.
        let mut cfg = MpConfig::default();
        assert!(!cfg.auto_connect);
        apply_env_connect_overrides(&mut cfg, Some("play.americasm.tech"), Some("DropInASI"));
        assert!(cfg.auto_connect);
        assert_eq!(cfg.server, "play.americasm.tech:30120");
        assert_eq!(cfg.nickname, "DropInASI");

        // 2. Bind a local loopback UDP peer speaking real LMP2 AEAD handshake + Welcome.
        let srv_sock = UdpSocket::bind("127.0.0.1:0").expect("bind mock LMP2 server");
        srv_sock
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let srv_addr = srv_sock.local_addr().unwrap();
        let srv_id = PlayerIdentity::generate().unwrap();
        let srv_ctx = ServerHandshakeContext::new(srv_id).unwrap();

        let key_path = tmp.join("identity.key");
        let transport =
            connect_transport_unlocked(&key_path, &srv_addr.to_string(), "DropInASI", 0)
                .expect("unlocked connect");

        // Simulate `AsiRuntime` after non-fatal `tick_hook = None` fallback.
        let mut rt = AsiRuntime::new();
        rt.enabled = true;
        rt.config_path = Some(tmp.join("multiplayer.ini"));
        rt.tick_hook = None;
        rt.transport = transport;
        let log_path = rt.diag_log_path();
        reset_diag_log(&log_path, "test_attach");
        append_diag_log(&log_path, "tick_hook", "fallback_bg_poll");

        // Receive ClientHello -> send ServerChallenge.
        let mut buf = [0u8; 2048];
        let (n1, cli_addr) = srv_sock.recv_from(&mut buf).expect("recv ClientHello");
        let (client_random, client_eph_pub, client_ed_pub) = match parse_lmp2_frame(&buf[..n1]) {
            Ok(Lmp2Frame::ClientHello {
                client_random,
                client_eph_pub,
                client_ed_pub,
            }) => (client_random, client_eph_pub, client_ed_pub),
            other => panic!("expected ClientHello, got {other:?}"),
        };
        let challenge =
            srv_ctx.build_challenge(cli_addr, 1, client_random, client_eph_pub, client_ed_pub);
        srv_sock.send_to(&challenge, cli_addr).unwrap();

        // Pump via fallback `poll_transport_and_events` (ZERO tick_hook!).
        poll_transport_and_events(&mut rt);

        // Receive ClientAuth -> finish handshake & send ServerHello + encrypted Welcome!
        let (n2, _) = srv_sock.recv_from(&mut buf).expect("recv ClientAuth");
        let (auth_rand, auth_epoch, cookie_mac, auth_eph, auth_ed, auth_sig) =
            match parse_lmp2_frame(&buf[..n2]) {
                Ok(Lmp2Frame::ClientAuth {
                    client_random,
                    cookie_epoch,
                    cookie_mac,
                    client_eph_pub,
                    client_ed_pub,
                    client_sig,
                }) => (
                    client_random,
                    cookie_epoch,
                    cookie_mac,
                    client_eph_pub,
                    client_ed_pub,
                    client_sig,
                ),
                other => panic!("expected ClientAuth, got {other:?}"),
            };
        let hs = srv_ctx
            .verify_client_auth(
                cli_addr, 1, auth_rand, auth_epoch, cookie_mac, auth_eph, auth_ed, auth_sig,
            )
            .expect("verify_client_auth");
        srv_sock.send_to(&hs.server_hello_packet, cli_addr).unwrap();
        let mut cipher = hs.cipher;

        // Pump fallback poll -> client completes LMP2 AEAD and sends encrypted Hello.
        for _ in 0..5 {
            poll_transport_and_events(&mut rt);
            if rt.transport.is_encrypted() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            rt.transport.is_encrypted(),
            "LMP2 AEAD must establish without tick_hook"
        );

        // Send encrypted Welcome so client transitions to `Connected` and logs `connected`.
        let welcome_pkt = Packet {
            header: PacketHeader {
                version: PROTOCOL_VERSION,
                flags: header_flags::RELIABLE,
                seq: 1,
                ack: 1,
                ack_bits: 0,
            },
            payload: PacketPayload::Reliable(ReliableMsg::Welcome {
                player_id: PlayerId(42),
                server_info: ServerInfo {
                    name: "DropIn Test".to_owned(),
                    max_players: 64,
                    tick_rate_hz: 30,
                    ..ServerInfo::default()
                },
                existing_players: Vec::new(),
            }),
        };
        let plain = encode_packet(&welcome_pkt).unwrap();
        let mut wire = Vec::new();
        cipher.encrypt_into(&plain, &mut wire).unwrap();
        srv_sock.send_to(&wire, cli_addr).unwrap();

        for _ in 0..5 {
            poll_transport_and_events(&mut rt);
            if rt.transport.status() == ConnectionStatus::Connected {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(rt.transport.status(), ConnectionStatus::Connected);
        assert_eq!(rt.transport.local_player_id(), Some(PlayerId(42)));

        let log_contents = fs::read_to_string(&log_path).expect("read americasm_asi.log");
        assert!(log_contents.contains("tick_hook: fallback_bg_poll"));
        assert!(log_contents.contains("connected: pid=42 server='DropIn Test' encrypted=true"));

        rt.transport.disconnect("test cleanup");
        let _ = fs::remove_dir_all(&tmp);
    }

    /// Serializes tests that flip the global `RUNTIME.enabled` flag.
    static GLOBAL_RUNTIME_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn init_host_abi_registers_tick_and_near_alloc_only_when_mp_enabled() {
        static TICK_REGS: AtomicUsize = AtomicUsize::new(0);
        static NEAR_ALLOCS: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn count_reg(_cb: extern "C" fn(usize), _user: usize) -> bool {
            TICK_REGS.fetch_add(1, Ordering::Relaxed);
            true
        }
        unsafe extern "C" fn count_alloc(_near: usize, _size: usize) -> *mut u8 {
            NEAR_ALLOCS.fetch_add(1, Ordering::Relaxed);
            std::ptr::null_mut()
        }
        let abi = |data_mp_dir: Option<PathBuf>| ValidatedHostAbi {
            module_base: None,
            register_tick_cb: Some(count_reg),
            near_alloc: Some(count_alloc),
            data_mp_dir,
        };
        let near_target = count_alloc as *const () as usize;
        let _lock = GLOBAL_RUNTIME_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let reset = || {
            if let Ok(mut rt) = runtime_lock().lock() {
                rt.enabled = false;
                rt.host_abi = None;
                rt.host_tick_registered = false;
                rt.config_path = None;
            }
        };

        // 1. SP dormant (no env opt-in, no marker): ZERO host tick callback, ZERO near-allocator.
        reset();
        assert!(!is_mp_enabled(None), "test requires AMERICASM_MP/CTA_MP/LARP_MP unset");
        assert!(init_host_abi(abi(None)));
        let _ = americasm_hook::TrampolineMem::allocate_and_seal(near_target, &[0xC3]);
        assert_eq!(TICK_REGS.load(Ordering::Relaxed), 0, "tick cb registered in SP");
        assert_eq!(NEAR_ALLOCS.load(Ordering::Relaxed), 0, "near_alloc wired in SP");
        assert!(!runtime_lock().lock().unwrap().host_tick_registered);

        // 2. MP enabled: both are wired.
        let tmp = std::env::temp_dir().join(format!("cta_asi_host_abi_mp_{}", std::process::id()));
        if let Ok(mut rt) = runtime_lock().lock() {
            rt.enabled = true;
        }
        assert!(init_host_abi(abi(Some(tmp.join("data-mp")))));
        let _ = americasm_hook::TrampolineMem::allocate_and_seal(near_target, &[0xC3]);
        assert_eq!(TICK_REGS.load(Ordering::Relaxed), 1);
        assert!(NEAR_ALLOCS.load(Ordering::Relaxed) >= 1);
        assert!(runtime_lock().lock().unwrap().host_tick_registered);

        americasm_hook::register_near_allocator(None);
        crate::crash::uninstall_veh_crash_handler();
        reset();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn attach_discovered_yields_all_hooks_when_host_ui_is_active() {
        use crate::discovery::{ResolvedExtendedSync, ResolvedHostCore};

        let _lock = GLOBAL_RUNTIME_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        struct HostUiResetGuard;
        impl Drop for HostUiResetGuard {
            fn drop(&mut self) {
                crate::host_abi::set_host_ui_active(false);
                if let Ok(mut rt) = runtime_lock().lock() {
                    rt.enabled = false;
                    rt.title = None;
                }
            }
        }
        let _guard = HostUiResetGuard;

        if let Ok(mut rt) = runtime_lock().lock() {
            rt.enabled = true;
            rt.title = None;
        }
        crate::host_abi::set_host_ui_active(true);

        let synthetic_title = DiscoveredTitle {
            base: 0x0000_7FF7_0000_0000,
            size: 0x0800_0000,
            source: DiscoverySource::HostExport,
            resolved: ResolvedHostCore {
                script_tick_call_site: 0x1000,
                scr_create_thread: 0x2000,
                create_ped: 0x3000,
                ped_creation_params_ctor: 0x3100,
                create_player: 0x3200,
                create_vehicle: 0x3300,
                veh_creation_params_ctor: 0x3400,
                ped_teleport: 0x3500,
                g_blip_pool: 0x3600,
                local_player: 0x3700,
                ped_pool: 0x3800,
                veh_pool: 0x3900,
                sm_threads: 0x3A00,
            },
            pause_ui: None,
            world_sync: None,
            extended_sync: ResolvedExtendedSync::default(),
            combat_veh_sync: ResolvedCombatVehicleSync::default(),
            world_3d_sync: crate::discovery::ResolvedWorld3dSync::default(),
            save_free_boot: crate::discovery::ResolvedSaveFreeBoot::default(),
            stability_hooks: crate::discovery::ResolvedStabilityHooks::default(),
        };

        assert!(
            !attach_discovered(synthetic_title),
            "attach_discovered must return false and yield all hooks when host_ui_active=true"
        );
        let rt = runtime_lock().lock().unwrap();
        assert!(
            !rt.is_attached(),
            "runtime must NOT attach title when yielding"
        );
        assert!(
            rt.tick_hook.is_none(),
            "tick_hook must NOT install when yielding"
        );
        assert!(
            rt.script_hook.is_none(),
            "script_hook must NOT install when yielding"
        );
        assert!(
            !crate::overlay_d3d12::is_overlay_active(),
            "D3D12 overlay must NOT install when yielding"
        );
        assert!(
            !crate::overlay_input::is_wndproc_hooked(),
            "WndProc hook must NOT install when yielding"
        );
    }
}

#[cfg(all(test, windows))]
mod pin_tests {
    #[test]
    fn pin_self_module_pins_once_and_stays_pinned() {
        assert!(super::pin_self_module());
        assert!(super::pin_self_module());
    }
}
