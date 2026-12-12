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
use americasm_proto::combat_sync::{EVENT_REMOTE_SHOT, EVENT_VITALS, RemoteShot, Vitals};
use americasm_proto::{
    AnimSync, BagTarget, BagValue, CharacterAppearance, CharacterCreateRequest, ClientEvent,
    ClientTransport, ConnectionStatus, ForceTeleport, KnownServersStore, Lmp3Capabilities,
    MpConfig, NetEntityId, PlayerDied, PlayerId, PlayerState, ProtocolNegotiation, ServerRespawn,
    VehicleState, VoiceRange, WeaponFireEvent, WorldSyncEvent, angular_velocity_between,
    decode_capability_tlv, negotiate_capabilities, normalize_server_endpoint, player_flags,
    quat_from_rotation_columns, vehicle_flags,
};
use americasm_scripting::{ClientWorldOp, ScriptValue, decode_script_args};
use americasm_voice::{AudioBackendMode, CameraListenerPose, LiveAudioConfig, LiveAudioEngine};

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
    engine_equip_ped_weapon, engine_is_ped_dead_or_fatal, engine_is_ped_dead_or_fatal_with_ecs,
    engine_read_ped_health, engine_read_ped_weapon_hash, engine_remove_native_blip,
    engine_set_ped_downed, engine_set_ped_health, is_valid_world_pos, normalize_weapon_hash,
    read_vehicle_steer_angle,
};

/// Failed tries to put the local player's full health back to 100, per ped. A fix that holds
/// costs none: the engine's stat callback can undo it later, and it is put back again then.
const HEALTH_MAX_FIX_TRIES: u8 = 3;
/// How long the game's own death plays on the body before it is brought back on the spot and
/// held downed. Every respawn revived an engine-dead body 3 s in without a crash; a server
/// without the downed state respawns at 3 s, before this.
const ENGINE_DEATH_SETTLE: Duration = Duration::from_millis(3500);
/// Revives of one downed spell after engine deaths: a body the game keeps killing is left to it.
const ENGINE_DEATH_MAX_REVIVES: u8 = 3;
/// How long a downed body the game itself brought back must stay alive before it is held down
/// again (1.2.0: after the engine's own revive the player walked and shot while still downed).
const ENGINE_SELF_REVIVE_CONFIRM: Duration = Duration::from_millis(400);
/// A held-down player moving faster than this on foot is up and walking: the ragdoll did not hold.
const DOWNED_WALK_SPEED: f32 = 1.2;
/// How long that walking may last before the body is frozen where it is instead.
const DOWNED_WALK_GRACE: Duration = Duration::from_millis(1500);
/// How often the downed hold writes its state to the log.
const DOWNED_WATCH_EVERY: Duration = Duration::from_secs(2);

/// Full health on the server's scale (`lag_comp::DEFAULT_MAX_HEALTH`).
const SERVER_FULL_HEALTH: f32 = 100.0;

/// The local player sits in a seat another player holds (see
/// [`crate::world_sync::local_seat_yield_target`]).
#[derive(Clone, Copy, Debug)]
struct LocalSeatYield {
    veh: usize,
    seat: i8,
    /// Free seats tried so far.
    attempt: u8,
    next_at: Instant,
    /// No free seat was left and the player was taken out of the car.
    gave_up: bool,
}
/// How long a seat conflict lasts before the local player moves: another player's state can lag
/// their exit by a packet or two.
const SEAT_YIELD_AFTER: Duration = Duration::from_millis(300);
/// Wait between two moves while the engine refuses one.
const SEAT_YIELD_RETRY: Duration = Duration::from_millis(500);
/// Free seats tried before the local player is taken out of the car instead.
const SEAT_YIELD_MAX_ATTEMPTS: u8 = 4;

/// host engine world sector scale (`32.0f` per sector).
const WORLD_SECTOR_SCALE: f32 = 32.0;
/// Emote clip flag: the clip plays on the upper body only.
const EMOTE_UPPER_BODY: u32 = 0x20_0000;
/// A death this soon after a server respawn means the ped never came back (see the tick).
const DEATH_LOOP_WINDOW: Duration = Duration::from_millis(1500);
/// How long after a model swap the new ped's health is put back when it reads dead. Some game
/// characters start at their dead line (health 80, line 80), which read as a death: the server
/// downed the player and the revive that followed crashed the game (2026-12-11 16:05Z, 16:29Z).
const LOCAL_SWAP_HEALTH_WINDOW: Duration = Duration::from_millis(1500);
/// The most the Creator lifts its anchor onto ground found under it after it opened (collision
/// that streamed in late sits a little above where the ped was put).
const CREATOR_ANCHOR_MAX_LIFT: f32 = 1.5;
/// Give up on recreating the ped after this long and let the normal death flow run.
const DEATH_LOOP_FIX_TIMEOUT: Duration = Duration::from_secs(6);

/// Compass N/S/E/W blip hash preserved by the story-blip sweeper.
const BLIP_COMPASS_HASH: u32 = 0xd981_9535;
const BLIP_STRIDE: usize = 0x150;

/// Minimum occupied entries in `PED_POOL` before considering the world loaded (avoids
/// triggering story-block on loading screens per `#77`).
const WORLD_READY_MIN_PEDS: u32 = 4;

/// Continuous in-play settle duration required before enabling story purge, script blocking,
/// and `world_create_player` model swaps (prevents deadlocking native loading-screen fade-out).
/// `camGameplayDirector` u32: milliseconds since the last input (the idle zoom starts past a limit).
const GAMEPLAY_DIR_IDLE_MS_OFF: usize = 0xA7C;
const WORLD_READY_SETTLE: Duration = Duration::from_secs(5);

/// How often the ragdoll holding a downed player on the floor is renewed; shorter than
/// [`DOWNED_RAGDOLL_MIN_MS`] so the ragdoll never settles into a get-up.
const DOWNED_RAGDOLL_RENEW: Duration = Duration::from_millis(1500);
/// Minimum duration of each downed ragdoll request.
const DOWNED_RAGDOLL_MIN_MS: i32 = 4000;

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
/// The local player's ped, for the fire hook: the fire call runs for every armed ped and
/// vehicle in the world, and only our own shots count.
static LOCAL_PED_FOR_FIRE: AtomicUsize = AtomicUsize::new(0);
/// The weapon of the last counted local shot (for the clip ammo log).
static LAST_LOCAL_FIRE_WEAPON: AtomicUsize = AtomicUsize::new(0);
/// Fire calls seen by the hook (all peds), and how many fired nothing.
static FIRE_HOOK_CALLS: AtomicU32 = AtomicU32::new(0);
static FIRE_HOOK_DRY: AtomicU32 = AtomicU32::new(0);

thread_local! {
    /// The firer of the fire call now running on this thread (set before the call, read after).
    static FIRE_CALL_FIRER: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

/// Fast-path gate for the Character Creator front-facing studio camera override in `cam_commit_site`.
static CREATOR_CAM_ACTIVE: AtomicBool = AtomicBool::new(false);
static CREATOR_CAM_FRAME: OnceLock<Mutex<Option<[[f32; 4]; 4]>>> = OnceLock::new();
/// QA only: the camera frame's fields after the matrix (`+0x40..+0x100`) as the engine filled
/// them, read in the commit hook while the Creator camera is on.
static CREATOR_CAM_DUMP: Mutex<Option<[u32; 48]>> = Mutex::new(None);
/// Set once the QA folder exists, so the commit hook only copies the dump in QA runs.
static CREATOR_CAM_DEBUG: AtomicBool = AtomicBool::new(false);
/// Focus distance for the Creator camera (`f32` bits): the distance to what it looks at.
static CREATOR_CAM_FOCUS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Camera frame field the depth of field focuses at, in metres. The engine leaves the gameplay
/// camera's value there (about 2.4 m), which blurred the Creator's face close-up at 0.9 m.
/// Found live on 2026-12-11 by writing it while the face zoom was on.
const CAM_FRAME_FOCUS_DISTANCE: usize = 0x74;
/// QA only: `(offset, value)` writes into the camera frame while the Creator camera is on, read
/// from `creator_cam_patch.txt` in the QA folder (lines `0x58=0.5`), to find the focus fields.
static CREATOR_CAM_PATCH: Mutex<Vec<(usize, f32)>> = Mutex::new(Vec::new());

fn set_creator_camera_override(frame: Option<[[f32; 4]; 4]>) {
    if frame.is_none() {
        CREATOR_CAM_FOCUS.store(0, Ordering::Relaxed);
    }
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
        hat: d.hat,
        glasses: d.glasses,
        hat_item_hash: d.hat_item_hash,
        glasses_item_hash: d.glasses_item_hash,
        undershirt: d.undershirt,
        undershirt_item_hash: d.undershirt_item_hash,
        body_chest: d.body_chest,
        body_belly: d.body_belly,
        body_muscle: d.body_muscle,
        body_hip: d.body_hip,
        body_shoulder: d.body_shoulder,
        outfit: d.outfit,
    }
}

/// Heading the Character Creator turns the ped (and its camera) to. New characters open the
/// Creator at the default spawn, where the spawn heading (0, facing north) puts the camera
/// behind a palm tree; facing south puts it in the open motel courtyard instead.
pub fn creator_view_heading(pos: [f32; 3], spawn_heading: f32) -> f32 {
    let dx = pos[0] - DEFAULT_SAVEFREE_SPAWN_POS[0];
    let dy = pos[1] - DEFAULT_SAVEFREE_SPAWN_POS[1];
    if dx * dx + dy * dy <= 8.0 * 8.0 {
        std::f32::consts::PI
    } else {
        spawn_heading
    }
}

/// Computes a RAGE9 `camFrame` (`[Right, Forward, Up, Pos(w=0)]`) positioned directly in front
/// of the standing Character Creator ped and offset slightly left in camera space so the character
/// stands cleanly framed on the right two-thirds of the viewport (clear of the left creator panel).
/// Runs the QA wardrobe sweep in the open Creator: starts one when a request file appears in the
/// QA folder, then puts each catalog item on the Creator ped in turn.
fn tick_wardrobe_sweep(
    rt: &mut AsiRuntime,
    title: DiscoveredTitle,
    local_ped: usize,
    ped_model: u64,
) {
    static DIR: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    let Some(dir) = DIR.get_or_init(crate::wardrobe_sweep::qa_dir).as_ref() else {
        return;
    };
    let now = Instant::now();
    if rt.wardrobe_sweep.is_none() {
        if now < rt.wardrobe_sweep_poll {
            return;
        }
        rt.wardrobe_sweep_poll = now + std::time::Duration::from_secs(1);
        let Some(req) = crate::wardrobe_sweep::take_request(dir) else {
            return;
        };
        let mut base = rt.creator_preview_appearance.clone().unwrap_or_default();
        if base.ped_model == 0 {
            base.ped_model = ped_model;
        }
        let mut delay = std::time::Duration::ZERO;
        if let Some(model) = req.model
            && model != base.ped_model
        {
            if crate::metaped_wardrobe::model_gender(model)
                != crate::metaped_wardrobe::model_gender(base.ped_model)
            {
                // The other gender's items would be put on the new body (a male T-shirt on the
                // female body): keep the slot picks and let them resolve for the new gender.
                base.hair_item_hash = 0;
                base.hair_color_item_hash = 0;
                base.beard_item_hash = 0;
                base.eyebrows_item_hash = 0;
                base.top_item_hash = 0;
                base.pants_item_hash = 0;
                base.shoes_item_hash = 0;
                base.accessory_item_hash = 0;
            }
            base.ped_model = model;
            rt.world_sync.queue_local_model_swap(model);
            delay = std::time::Duration::from_secs(5);
        }
        let gender = crate::metaped_wardrobe::model_gender(base.ped_model);
        rt.creator_preview_appearance = Some(base.clone());
        rt.creator_preview_dirty = true;
        rt.wardrobe_sweep_base = base;
        rt.wardrobe_sweep = Some(crate::wardrobe_sweep::WardrobeSweep::start(
            dir, &req, gender, delay,
        ));
    }
    let base = rt.wardrobe_sweep_base.clone();
    let Some(sweep) = rt.wardrobe_sweep.as_mut() else {
        return;
    };
    let action = sweep.tick(&base, || {
        crate::metaped_wardrobe::inspect_worn_components(
            title.base,
            &title.world_3d_sync.metaped_wardrobe,
            local_ped,
        )
    });
    match action {
        crate::wardrobe_sweep::SweepAction::Idle => {}
        crate::wardrobe_sweep::SweepAction::Wear {
            appearance,
            face_zoom,
        } => {
            if std::env::var_os("AMERICASM_WORN_DUMP").is_some() {
                let dump = crate::metaped_wardrobe::dump_worn_entries(
                    title.base,
                    &title.world_3d_sync.metaped_wardrobe,
                    local_ped,
                );
                // One line per piece: a log line holds 512 characters.
                for chunk in dump.split(',').collect::<Vec<_>>().chunks(5) {
                    crate::diag_log::log("wardrobe_worn_entries", &chunk.join(","));
                }
            }
            rt.creator_preview_appearance = Some(appearance);
            rt.creator_preview_dirty = true;
            rt.creator_face_zoom = face_zoom;
        }
        crate::wardrobe_sweep::SweepAction::Finished { .. } => {
            let worn = crate::metaped_wardrobe::inspect_worn_components(
                title.base,
                &title.world_3d_sync.metaped_wardrobe,
                local_ped,
            );
            let list: Vec<String> = worn
                .iter()
                .map(|c| format!("{:08x}:{:08x}", c.category_hash, c.item_hash))
                .collect();
            crate::diag_log::log(
                "wardrobe_sweep_worn",
                &format!("model=0x{ped_model:016x} cat:item={}", list.join(",")),
            );
            rt.creator_preview_appearance = Some(rt.wardrobe_sweep_base.clone());
            rt.creator_preview_dirty = true;
            rt.creator_face_zoom = false;
            rt.wardrobe_sweep = None;
        }
    }
}

/// QA only (with `AMERICASM_QA_CAPTURE_DIR`): tries Creator stage spots. `stage.req` lines:
/// `x y z heading` moves the Creator's ped (and its camera) there; `probe cx cy half step` writes
/// the ground height on a grid around (cx, cy) to `stage_probe.csv` (streamed area only).
fn tick_stage_scout(rt: &mut AsiRuntime, title: DiscoveredTitle) {
    static DIR: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    static POLL: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
    let Some(dir) = DIR.get_or_init(crate::wardrobe_sweep::qa_dir).as_ref() else {
        return;
    };
    let now = Instant::now();
    {
        let Ok(mut poll) = POLL.lock() else {
            return;
        };
        if poll.is_some_and(|t| now < t) {
            return;
        }
        *poll = Some(now + Duration::from_millis(500));
    }
    let path = dir.join("stage.req");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let _ = std::fs::remove_file(&path);
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        let nums: Vec<f32> = parts
            .iter()
            .skip(usize::from(parts.first() == Some(&"probe")))
            .filter_map(|p| p.parse::<f32>().ok())
            .filter(|v| v.is_finite())
            .collect();
        if parts.first() == Some(&"probe") && nums.len() == 4 {
            let Some(rva) = title.save_free_boot.world_find_ground_z else {
                continue;
            };
            type FindGroundZFn = unsafe extern "C" fn(f32, f32) -> f32;
            let find: FindGroundZFn = unsafe { std::mem::transmute(title.base + rva) };
            let (cx, cy, half, step) = (nums[0], nums[1], nums[2].min(600.0), nums[3].max(2.0));
            let mut out = String::new();
            let mut y = cy - half;
            while y <= cy + half {
                let mut x = cx - half;
                while x <= cx + half {
                    let gz = unsafe { find(x, y) };
                    out.push_str(&format!("{x:.1},{y:.1},{gz:.2}\n"));
                    x += step;
                }
                y += step;
            }
            let _ = std::fs::write(dir.join("stage_probe.csv"), out);
            crate::diag_log::log("stage_scout", &format!("probe at [{cx:.1},{cy:.1}] done"));
        } else if nums.len() == 4 {
            let pos = [nums[0], nums[1], nums[2]];
            rt.creator_anchor = Some((pos, nums[3]));
            rt.creator_ped_yaw = nums[3];
            rt.creator_frozen_ped = 0;
            crate::diag_log::log(
                "stage_scout",
                &format!(
                    "stage [{:.1},{:.1},{:.1}] hdg={:.2}",
                    pos[0], pos[1], pos[2], nums[3]
                ),
            );
        }
    }
}

/// Runs the QA ped model sweep in the open Creator: starts one when `model_sweep.req` appears in
/// the QA folder, then makes the player each listed model in turn (see `model_sweep.rs`).
fn tick_model_sweep(rt: &mut AsiRuntime, title: DiscoveredTitle, local_ped: usize, ped_model: u64) {
    static DIR: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    let Some(dir) = DIR.get_or_init(crate::wardrobe_sweep::qa_dir).as_ref() else {
        return;
    };
    let now = Instant::now();
    if rt.model_sweep.is_none() {
        if rt.wardrobe_sweep.is_some() || now < rt.model_sweep_poll {
            return;
        }
        rt.model_sweep_poll = now + std::time::Duration::from_secs(1);
        let Some(req) = crate::model_sweep::take_request(dir) else {
            return;
        };
        rt.model_sweep = crate::model_sweep::ModelSweep::start(dir, &req);
        if rt.model_sweep.is_none() {
            crate::diag_log::log("model_sweep", "request without a readable list");
            return;
        }
    }
    let Some(sweep) = rt.model_sweep.as_mut() else {
        return;
    };
    let action = sweep.tick(
        ped_model,
        |key| unsafe { crate::world_sync::probe_ped_model(title, key) },
        || {
            crate::metaped_wardrobe::inspect_worn_components(
                title.base,
                &title.world_3d_sync.metaped_wardrobe,
                local_ped,
            )
        },
    );
    match action {
        crate::model_sweep::ModelSweepAction::Idle => {}
        crate::model_sweep::ModelSweepAction::Swap { model, appearance } => {
            rt.world_sync.queue_local_model_swap(model);
            rt.creator_preview_appearance = Some(appearance);
            rt.creator_preview_dirty = true;
            rt.creator_face_zoom = false;
        }
        crate::model_sweep::ModelSweepAction::Wear { appearance } => {
            rt.creator_preview_appearance = Some(appearance);
            rt.creator_preview_dirty = true;
        }
        crate::model_sweep::ModelSweepAction::Finished { .. } => {
            rt.model_sweep = None;
        }
    }
}

/// How much lower the face close-up aims on the female body (metres).
const CREATOR_FEMALE_FACE_DROP: f32 = 0.09;

/// Creator camera placement: `(distance in front, camera height, look-at height, side shift)`.
fn creator_camera_offsets(face_zoom: bool) -> (f32, f32, f32, f32) {
    if face_zoom {
        (0.90, 0.64, 0.62, -0.14)
    } else {
        (2.30, 0.30, 0.12, -0.38)
    }
}

/// Distance from the Creator camera to the point it looks at: where it should be in focus.
pub fn creator_camera_focus_distance(face_zoom: bool) -> f32 {
    let (dist, cam_z, look_z, _) = creator_camera_offsets(face_zoom);
    (dist * dist + (cam_z - look_z) * (cam_z - look_z)).sqrt()
}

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

    let (dist, cam_z, look_z, side_shift) = creator_camera_offsets(face_zoom);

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
    if game_window_is_foreground() {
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

/// Stages, mounts and registers queued resource stream files, and runs the F8 `streamproof`
/// check. Main script thread only.
fn process_engine_stream(rt: &mut AsiRuntime, title: &DiscoveredTitle) {
    for plan in rt.resources.take_stream_plans() {
        rt.engine_stream.queue(plan);
    }
    let proof = rt.stream_proof_requested.take();
    if proof.is_none() && !rt.engine_stream.has_pending() {
        return;
    }
    let data_mp = rt.data_mp_dir();
    if let Some(engine_path) = proof {
        // SAFETY: main script thread, live discovered title.
        let lines = unsafe {
            rt.engine_stream
                .run_proof(title, &data_mp, engine_path.as_deref())
        };
        for line in lines {
            crate::diag_log::log("stream_proof", &line);
            crate::overlay_d3d12::push_console_log(format!("STREAMPROOF {line}"));
        }
    }
    if !rt.engine_stream.has_pending() {
        return;
    }
    if !title.stream_content.has_mount_and_register() {
        let dropped = rt.engine_stream.take_pending();
        if !rt.stream_signatures_warned {
            rt.stream_signatures_warned = true;
            crate::diag_log::log(
                "stream_unavailable",
                &format!(
                    "custom content signatures missing; stream files of {} resource(s) not loaded",
                    dropped.len()
                ),
            );
        }
        return;
    }
    for plan in rt.engine_stream.take_pending() {
        let staged = match crate::engine_stream::stage_plan(&data_mp, &plan) {
            Ok(staged) => staged,
            Err(err) => {
                crate::diag_log::log(
                    "stream_stage_failed",
                    &format!("resource={} err={err}", plan.resource),
                );
                continue;
            }
        };
        for (rel, why) in &staged.skipped {
            crate::diag_log::log(
                "stream_skipped",
                &format!("resource={} file={rel} reason={why}", plan.resource),
            );
        }
        if staged.files.is_empty() {
            continue;
        }
        // SAFETY: main script thread, live discovered title.
        let report = unsafe { rt.engine_stream.apply(title, &staged) };
        crate::diag_log::log("stream_registered", &report.summary());
        for (name, err) in &report.failed {
            crate::diag_log::log(
                "stream_register_failed",
                &format!("resource={} file={name} err={err}", report.resource),
            );
        }
        if !report.registered.is_empty() || !report.failed.is_empty() {
            crate::overlay_d3d12::push_console_log(format!(
                "CUSTOM CONTENT {}: {} file(s) registered, {} failed",
                report.resource,
                report.registered.len(),
                report.failed.len()
            ));
        }
    }
}

/// How often the weapon wheel's list (owned items, item in the hands) is read.
const OWNED_WEAPONS_READ_EVERY: Duration = Duration::from_millis(400);
/// Ammo for a weapon added with the give request when the server sent no count (the engine's
/// own equip call adds 100 too), and the most one give may carry.
const LOCAL_WEAPON_DEFAULT_AMMO: i32 = 100;
const LOCAL_WEAPON_MAX_AMMO: i32 = 9999;

/// How long the photo-mode key legend stays on screen after entering.
const PHOTO_HINT_SECS: u64 = 6;
/// Built-in photo mode key when the keybind registry has no entry (F6).
const VK_PHOTO_DEFAULT: u32 = 0x75;
const VK_ESCAPE: i32 = 0x1B;
static PHOTO_KEY_SHARED_LOGGED: AtomicBool = AtomicBool::new(false);

/// Photo mode in progress: the ped it froze and the free camera.
struct PhotoSession {
    cam: crate::photo_mode::PhotoCamera,
    frozen_ped: usize,
    started: Instant,
    last_step: Instant,
}

#[cfg(windows)]
fn photo_key_down(vk: i32) -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    // SAFETY: Win32 `GetAsyncKeyState` is safe to poll from any thread. Our own import, so the
    // input gate (which only rewrites the game's imports) never hides keys from us.
    unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
}

#[cfg(not(windows))]
fn photo_key_down(_vk: i32) -> bool {
    false
}

/// Test framing: with `AMERICASM_PHOTO_CAM_FILE=<path>` holding `dx,dy,dz,yaw_deg,pitch_deg`
/// (offset from the ped), photo mode puts its camera there whenever the file changes, so the
/// same shot can be taken again exactly.
fn place_photo_cam_from_file(session: &mut PhotoSession, now: Instant) {
    static LAST: Mutex<(Option<Instant>, String)> = Mutex::new((None, String::new()));
    let Some(path) = std::env::var_os("AMERICASM_PHOTO_CAM_FILE") else {
        return;
    };
    let Ok(mut last) = LAST.try_lock() else {
        return;
    };
    if last
        .0
        .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(500))
    {
        return;
    }
    last.0 = Some(now);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let text = text.trim().to_owned();
    if text == last.1 {
        return;
    }
    let v: Vec<f32> = text
        .split(',')
        .filter_map(|p| p.trim().parse::<f32>().ok())
        .collect();
    if let &[dx, dy, dz, yaw, pitch] = v.as_slice() {
        session
            .cam
            .place([dx, dy, dz], yaw.to_radians(), pitch.to_radians());
        crate::diag_log::log("photo_cam_file", &format!("placed={text}"));
    }
    last.1 = text;
}

/// F9 (unless a resource maps it): log one capture of nearby players and cars.
const VK_CAPTURE: i32 = 0x78;

fn tick_capture_key(rt: &mut AsiRuntime, title: DiscoveredTitle, local: Option<&PlayerState>) {
    #[cfg(windows)]
    let foreground = game_window_is_foreground();
    #[cfg(not(windows))]
    let foreground = false;
    let pressed = rt
        .capture_key_edge
        .pressed(foreground && photo_key_down(VK_CAPTURE));
    let key = pressed
        && !crate::overlay_d3d12::is_gameplay_input_suppressed()
        && !rt.keybinds.any_action_on_vk(VK_CAPTURE as u32);
    if !key && !std::mem::take(&mut rt.capture_requested) {
        return;
    }
    // SAFETY: script tick, attached title.
    let lines = unsafe {
        rt.world_sync
            .log_capture(title.base, &title.combat_veh_sync, local.map(|s| s.pos))
    };
    crate::diag_log::log("capture", &format!("end lines={lines}"));
}

fn set_photo_overlay(active: bool, hint: bool) {
    crate::overlay_d3d12::set_photo_mode(active, hint);
}

fn notify_photo_mode(rt: &mut AsiRuntime, active: bool) {
    let flush = rt
        .resources
        .dispatch_local_event("americasm:photoMode", vec![ScriptValue::Bool(active)]);
    apply_client_script_flush(rt, flush);
}

fn stop_photo_mode(
    rt: &mut AsiRuntime,
    title: DiscoveredTitle,
    reason: &str,
    release_vk: Option<i32>,
) {
    let Some(session) = rt.photo.take() else {
        return;
    };
    let creator_open = crate::overlay_d3d12::is_creator_open();
    // The Creator owns the ped freeze and the camera while it is open; leave both to it.
    if !creator_open {
        if session.frozen_ped != 0 {
            let _ = unsafe {
                StandaloneWorldSync::set_local_ped_frozen(title, session.frozen_ped, false)
            };
        }
        set_creator_camera_override(None);
    }
    set_photo_overlay(false, false);
    rt.photo_release_vk = release_vk;
    notify_photo_mode(rt, false);
    crate::diag_log::log("photo_mode", &format!("active=false reason={reason}"));
    crate::overlay_d3d12::push_console_log(format!("PHOTO MODE OFF ({reason})"));
}

/// Photo mode: `F6` / F8 `photo` / chat `/photo` toggles a free camera around the frozen local
/// ped with our HUD hidden. Runs after the Creator block so its camera override wins this tick.
fn tick_photo_mode(
    rt: &mut AsiRuntime,
    title: DiscoveredTitle,
    local_ped: usize,
    local_state: Option<&PlayerState>,
    now: Instant,
) {
    use crate::photo_mode::{PhotoCamera, PhotoInput, keys};

    #[cfg(windows)]
    let foreground = game_window_is_foreground();
    #[cfg(not(windows))]
    let foreground = false;
    let ui_busy = crate::overlay_d3d12::is_gameplay_input_suppressed();
    let creator_open = crate::overlay_d3d12::is_creator_open();

    let photo_vk = rt
        .keybinds
        .vk_for_action(crate::keybinds::ACTION_PHOTO_MODE)
        .unwrap_or(VK_PHOTO_DEFAULT);
    let photo_vk = i32::try_from(photo_vk).unwrap_or(0x75);
    let mut toggle = std::mem::take(&mut rt.photo_toggle_requested);
    // A resource key mapping on the same key wins (F6 is a common job-menu key); `/photo` and
    // F8 `photo` still work, and players can move photo mode with F8 `bind photo_mode <key>`.
    let key_shared = rt
        .keybinds
        .other_action_on_same_key(crate::keybinds::ACTION_PHOTO_MODE)
        .map(|m| m.resource.clone());
    if let Some(ref owner) = key_shared
        && !PHOTO_KEY_SHARED_LOGGED.swap(true, Ordering::Relaxed)
    {
        crate::diag_log::log(
            "photo_mode",
            &format!("key_shared_with={owner} key_ignored=true"),
        );
    }
    // Edges track the raw key so a key that closed chat or the console does not fire here once
    // that UI is gone.
    if rt
        .photo_key_edge
        .pressed(foreground && photo_key_down(photo_vk))
        && !ui_busy
        && key_shared.is_none()
    {
        toggle = true;
    }
    let exit_vk = if photo_key_down(VK_ESCAPE) {
        Some(VK_ESCAPE)
    } else if photo_key_down(keys::BACKSPACE) {
        Some(keys::BACKSPACE)
    } else {
        None
    };
    let exit_pressed = rt.photo_exit_edge.pressed(foreground && exit_vk.is_some()) && !ui_busy;

    if let Some(session) = rt.photo.as_ref() {
        let dead = local_state
            .is_none_or(|lp| lp.flags & (player_flags::DEAD | player_flags::IN_VEHICLE) != 0);
        let stop_reason = if toggle {
            Some(("toggle", Some(photo_vk)))
        } else if exit_pressed {
            Some(("exit key", exit_vk))
        } else if creator_open {
            Some(("character creator opened", None))
        } else if dead || rt.local_downed {
            Some(("player not on foot", None))
        } else if local_ped == 0 || local_ped != session.frozen_ped {
            Some(("player ped changed", None))
        } else if !rt.world_ready {
            Some(("left the world", None))
        } else {
            None
        };
        if let Some((reason, release)) = stop_reason {
            stop_photo_mode(rt, title, reason, release);
            return;
        }
    } else if toggle {
        let refuse = if !rt.world_ready || local_ped == 0 {
            Some("not in the world yet")
        } else if creator_open {
            Some("close the character creator first")
        } else if rt.local_downed {
            Some("not while downed")
        } else {
            match local_state {
                None => Some("not in the world yet"),
                Some(lp) if lp.flags & player_flags::DEAD != 0 => Some("not while dead"),
                Some(lp) if lp.flags & player_flags::IN_VEHICLE != 0 => {
                    Some("leave the vehicle first")
                }
                Some(_) => None,
            }
        };
        if let Some(why) = refuse {
            crate::overlay_d3d12::push_console_log(format!("PHOTO MODE: {why}"));
            crate::diag_log::log("photo_mode", &format!("refused={why}"));
            return;
        }
        let Some(lp) = local_state else {
            return;
        };
        let live = crate::overlay_d3d12::read_live_camera_snapshot(
            title.base,
            &title.world_3d_sync,
            false,
        )
        .map(|c| (c.cam_pos, c.cam_fwd));
        let cam = PhotoCamera::start(lp.pos, lp.heading, live);
        let frozen = unsafe { StandaloneWorldSync::set_local_ped_frozen(title, local_ped, true) };
        StandaloneWorldSync::zero_local_ped_velocity(title, local_ped);
        rt.photo = Some(PhotoSession {
            cam,
            frozen_ped: local_ped,
            started: now,
            last_step: now,
        });
        set_creator_camera_override(Some(cam.frame()));
        set_photo_overlay(true, true);
        notify_photo_mode(rt, true);
        let p = cam.pos();
        crate::diag_log::log(
            "photo_mode",
            &format!(
                "active=true frozen={frozen} live_cam={} cam=[{:.1},{:.1},{:.1}]",
                live.is_some(),
                p[0],
                p[1],
                p[2]
            ),
        );
        crate::overlay_d3d12::push_console_log(
            "PHOTO MODE ON: WASD move, Q/E down/up, arrows look, Shift fast, Ctrl slow, F6 or Esc to exit"
                .to_owned(),
        );
        return;
    }

    let Some(session) = rt.photo.as_mut() else {
        return;
    };
    let dt = now
        .saturating_duration_since(session.last_step)
        .as_secs_f32();
    session.last_step = now;
    let input = if foreground && !ui_busy {
        PhotoInput::from_keys(photo_key_down)
    } else {
        PhotoInput::default()
    };
    session.cam.step(input, dt);
    place_photo_cam_from_file(session, now);
    let frame = session.cam.frame();
    let hint =
        now.saturating_duration_since(session.started) < Duration::from_secs(PHOTO_HINT_SECS);
    StandaloneWorldSync::zero_local_ped_velocity(title, local_ped);
    set_creator_camera_override(Some(frame));
    set_photo_overlay(true, hint);
}

/// Runs client resource commands bound with `RegisterKeyMapping` (`+cmd` / `-cmd` on hold).
fn run_script_key_mappings(rt: &mut AsiRuntime, suppressed: bool) {
    let mappings = rt.resources.script_key_mappings();
    if rt.script_keys.sync(&mappings, &mut rt.keybinds) {
        crate::diag_log::log(
            "script_keys_synced",
            &format!("bindings={}", rt.script_keys.binding_count()),
        );
    }
    #[cfg(windows)]
    let foreground = game_window_is_foreground();
    #[cfg(not(windows))]
    let foreground = false;
    let commands = rt.script_keys.poll(
        |vk| {
            #[cfg(windows)]
            {
                use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
                let Ok(vk) = i32::try_from(vk) else {
                    return false;
                };
                // SAFETY: Win32 `GetAsyncKeyState` is safe to poll from any thread.
                foreground && unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
            }
            #[cfg(not(windows))]
            {
                let _ = (vk, foreground);
                false
            }
        },
        suppressed,
    );
    if commands.is_empty() {
        return;
    }
    let local_pid = rt.transport.local_player_id().unwrap_or(PlayerId::NONE);
    for command in commands {
        let (handled, flush) =
            rt.resources
                .dispatch_chat_command(local_pid, &command, &[], &command);
        apply_client_script_flush(rt, flush);
        crate::diag_log::log(
            "script_key_command",
            &format!("{command} handled={handled}"),
        );
    }
}

/// Lock-free `HINSTANCE` recorder called strictly inside `DllMain(DLL_PROCESS_ATTACH)`.
#[inline]
pub fn record_dll_hinst(hinst: *mut core::ffi::c_void) {
    DLL_HINST.store(hinst as usize, Ordering::Release);
}

/// The folder the mod was loaded from. Call outside `DllMain` only.
pub fn loaded_dll_dir() -> Option<PathBuf> {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        let raw = DLL_HINST.load(Ordering::Acquire);
        if raw != 0 {
            // SAFETY: `raw` is this module's own `HINSTANCE`, recorded in `DllMain`.
            return unsafe { dll_dir_from_hmodule(raw as *mut core::ffi::c_void) };
        }
    }
    None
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

/// How long resource downloads wait for the server's advertised resource HTTP port.
const ASSET_PORT_BAG_WAIT: Duration = Duration::from_millis(1500);

/// How often the resource monitor's per-resource metrics are re-collected on the game thread.
const RESMON_SAMPLE_EVERY: Duration = Duration::from_millis(250);

/// How long a connected session waits for the first game script tick before giving up.
const NO_GAME_TICK_GIVE_UP: Duration = Duration::from_secs(45);

/// How long the game may go without a script tick before the network poll thread steps in.
const SCRIPT_TICK_STALL: Duration = Duration::from_millis(80);

/// True when the background poll must keep the session alive: there is no game tick source at
/// all, or the source has not ticked for [`SCRIPT_TICK_STALL`] (loading screen, streaming hitch).
/// A host ABI callback is a tick source just like the call-site hook; treating it as missing
/// made the poll thread fight the game thread for the runtime lock 50 times a second.
fn script_tick_stalled(has_tick_source: bool, last_tick: Option<Instant>, now: Instant) -> bool {
    !has_tick_source
        || last_tick.is_none_or(|t| now.saturating_duration_since(t) >= SCRIPT_TICK_STALL)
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
                        let hitch = script_tick_stalled(
                            rt.tick_hook.is_some() || rt.host_tick_registered,
                            rt.last_script_tick,
                            Instant::now(),
                        );
                        let connecting = rt.transport.status() == ConnectionStatus::Connecting;
                        let connected = rt.transport.status() == ConnectionStatus::Connected;
                        (
                            rt.enabled && (hitch || connecting),
                            rt.enabled && connected && hitch,
                        )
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

/// Post-handshake encrypted event advertising V3 client `Lmp3Capabilities::IMPLEMENTED.bits()`.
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
        if !trimmed.is_empty()
            && trimmed.bytes().all(|b| b.is_ascii_digit())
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
    /// Until when a ped from a model swap gets its health back when it reads dead
    /// ([`LOCAL_SWAP_HEALTH_WINDOW`]).
    local_swap_health_until: Option<Instant>,
    pending_local_weapon: Option<u32>,
    /// Ammo the server gave with the last weapon (`GivePlayerWeapon`), used if the weapon has to
    /// be added to the inventory with the give request.
    local_weapon_ammo: i32,
    /// A weapon equipped on the local ped, when, and whether the give request was already tried:
    /// its inventory entry is checked a moment later.
    local_weapon_check: Option<(u32, Instant, bool)>,
    /// The `/gadget` item on its way into the hand (given, then drawn and checked).
    local_item_try: Option<crate::world_sync::ItemHoldTry>,
    /// What the weapon wheel lists (`GetOwnedWeapons`), the item in the hands, and when both
    /// were last read.
    owned_weapons: Vec<americasm_scripting::OwnedWeapon>,
    /// Weapons the server gave the local player this session (`combat:give_weapon`,
    /// `admin:giveweapon`). Others the body owns (a game character's own loadout) are hidden from
    /// the wheel and put away when drawn.
    granted_weapons: std::collections::HashSet<u32>,
    /// The item last put away for not being granted (logged once per item).
    unowned_holstered: u32,
    held_weapon: u32,
    owned_weapons_read_at: Option<Instant>,
    /// Chat and console lines typed while a join is in progress, sent once in the world.
    pending_console_commands: crate::pending_commands::PendingCommands,
    pending_open_creator: bool,
    creator_auto_swapped: bool,
    creator_anchor: Option<([f32; 3], f32)>,
    /// Where the player stood when the Creator moved them to [`americasm_proto::CREATOR_STAGE`].
    creator_return: Option<([f32; 3], f32)>,
    /// The join spawn the server sent this session (`cta:spawn:ServerRespawn` with reason
    /// `join`). A new character lands there after the Creator rather than at
    /// [`americasm_proto::NEW_CHARACTER_SPAWN`].
    server_join_spawn: Option<([f32; 3], f32)>,
    creator_ped_yaw: f32,
    creator_face_zoom: bool,
    /// QA wardrobe sweep in the Creator (only with `AMERICASM_QA_CAPTURE_DIR`).
    wardrobe_sweep: Option<crate::wardrobe_sweep::WardrobeSweep>,
    wardrobe_sweep_base: ParsedAppearance,
    wardrobe_sweep_poll: Instant,
    /// QA ped model sweep in the Creator (only with `AMERICASM_QA_CAPTURE_DIR`).
    model_sweep: Option<crate::model_sweep::ModelSweep>,
    model_sweep_poll: Instant,
    creator_frozen_ped: usize,
    creator_preview_appearance: Option<ParsedAppearance>,
    creator_preview_dirty: bool,
    local_driven_veh: Option<(u64, NetEntityId, Instant, usize)>,
    local_health: f32,
    /// The local player's own health on the server's scale (`100` = full), for the HUD bar and
    /// the health reports.
    local_health_server: f32,
    /// The local ped's dead threshold and when it was last read (re-read once a second).
    dead_threshold: f32,
    dead_threshold_at: Option<Instant>,
    police_quiet: crate::police_quiet::PoliceQuiet,
    minimap_force: crate::minimap::MinimapForce,
    hud_parts_hide: crate::hud_parts::HudPartsHide,
    /// Times the local ped's movement context was put back to `default` (sprint profile).
    move_context_resets: u32,
    /// The local ped's full health on the engine's scale, re-read with the threshold: its health
    /// pools' capacity, or what it reads while it has no health component (always full then).
    max_health: f32,
    /// The local ped's armor bar (`0..=100`), `None` without armor; re-read with the threshold.
    local_armor: Option<f32>,
    /// When the last own-health report went to the server, and the value it carried.
    last_vitals_sent: Option<(Instant, f32)>,
    /// Vehicle and seat of the last `local_seat` log line.
    last_seat_log: Option<(usize, i8)>,
    /// The local player sits in a seat another player holds.
    seat_yield: Option<LocalSeatYield>,
    /// Where the local ped last moved by more than a couple of centimetres, and when.
    foot_anchor: Option<([f32; 3], Instant)>,
    /// Whether the current blocked-walk stretch was logged.
    foot_blocked_logged: bool,
    /// The server health last written into the engine and what the engine read back after it.
    health_ref: Option<crate::world_sync::HealthRef>,
    /// Weapons seen firing through the fire hook. Others (fists, melee weapons) keep the click
    /// way, as they never go through the engine's fire call.
    hook_fired_weapons: std::collections::HashSet<u32>,
    local_downed: bool,
    /// When the local ped died to the environment and is held downed waiting for the server's
    /// death-respawn flow; released after a grace period if no server resource takes it over.
    env_death_at: Option<Instant>,
    /// When the last server respawn ran, and where it put the ped (death-loop check).
    last_respawn_exec: Option<(Instant, [f32; 3], f32)>,
    /// Watches the landing after a teleport (the area may not be streamed in yet).
    landing_guard: Option<crate::world_sync::LandingGuard>,
    /// A ped that stayed engine-dead through a respawn is being recreated: since when, and the
    /// respawn spot to put the new ped on.
    death_loop_fix: Option<(Instant, [f32; 3], f32)>,
    /// Local ped held down while downed (ragdoll, or frozen when the ragdoll signature does not
    /// resolve, so a downed player can never run around).
    downed_frozen_ped: usize,
    /// The game itself killed the local ped (a car, a fall) and we leave the body to it.
    local_engine_dead: bool,
    /// Since when the game's own death has played on the downed body.
    engine_dead_since: Option<Instant>,
    /// Engine-dead bodies brought back and held downed in this downed spell.
    engine_death_revives: u8,
    /// Since when an engine-dead downed body reads alive again (the game revived it itself).
    engine_alive_since: Option<Instant>,
    /// Since when a held-down player has been moving on foot (the ragdoll did not take).
    downed_walk_since: Option<Instant>,
    /// Last `downed_watch` log line.
    downed_watch_at: Option<Instant>,
    /// The local ped whose health component was created and its full health checked.
    health_max_ped: usize,
    /// Calls left to fix that ped's full health: the engine can put it straight back.
    health_max_tries: u8,
    /// The local ped the engine may not damage because it has no health above its dead line.
    band_guard_ped: usize,
    /// Where (and facing which way) the local player went down (freeze fallback only).
    downed_anchor: Option<([f32; 3], f32)>,
    /// Last ragdoll request that keeps a downed local player lying on the floor.
    downed_ragdoll_at: Option<Instant>,
    local_shot_seq: u32,
    last_local_shot_at: Option<Instant>,
    prev_fire_key_down: bool,
    boot_engage: crate::boot_engage::BootEngage,
    /// Watches for the engaged pad's stale forward (see oot_engage::PadWatch).
    pad_watch: crate::boot_engage::PadWatch,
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
    /// Main-thread frame pacing for the 30 s `net_feel` diag line.
    frame_times: crate::net_feel::FrameTimeStats,
    /// Previous driven-vehicle pose, for the velocity and angular velocity we send.
    local_veh_motion: Option<LocalVehicleMotion>,
    last_script_tick: Option<Instant>,
    connected_at: Option<Instant>,
    last_connected_endpoint: String,
    last_connected_server_name: String,
    entered_world_notified: bool,
    /// When the loading screen may hand over: resources in, world loaded (see `join_gate`).
    join: crate::join_gate::JoinTracker,
    join_ready: bool,
    join_last_step: Option<crate::join_gate::JoinStep>,
    join_failures_shown: Vec<(String, String)>,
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
    /// Native blips of an ended session, removed by the next script tick.
    native_blips_to_release: Vec<u32>,
    /// Last resource-monitor sample and when it was taken (see [`RESMON_SAMPLE_EVERY`]).
    resmon_entries: Vec<ResmonEntryRender>,
    resmon_sampled_at: Option<Instant>,
    prev_control_keys_down: u16,
    last_input_suppressed: bool,
    negotiated_lmp3_caps: Lmp3Capabilities,
    keybinds: KeybindRegistry,
    script_keys: crate::script_keybinds::ScriptKeyDispatcher,
    engine_stream: crate::engine_stream::EngineStreamState,
    stream_proof_requested: Option<Option<String>>,
    stream_signatures_warned: bool,
    /// Photo mode session (free camera, frozen ped, HUD hidden) while active.
    photo: Option<PhotoSession>,
    /// F8 `photo` / chat `/photo` asked to toggle photo mode on the next in-world tick.
    photo_toggle_requested: bool,
    photo_key_edge: crate::photo_mode::KeyEdge,
    photo_exit_edge: crate::photo_mode::KeyEdge,
    /// F9: write what this client knows about nearby players and cars into the log (vimp extra 9).
    capture_key_edge: crate::photo_mode::KeyEdge,
    /// F8 `capture` asked for one capture on the next in-world tick.
    capture_requested: bool,
    /// After photo mode ends on a key, keep the game's keyboard gated until that key is up, so
    /// the release of `Esc` does not reach the game as a fresh press and open the pause menu.
    photo_release_vk: Option<i32>,
    netdump: ClientNetdumpRecorder,
    netdump_tick: u32,
}

// SAFETY: `AsiRuntime` is strictly synchronized behind the global `RUNTIME` `Mutex`.
unsafe impl Send for AsiRuntime {}

impl AsiRuntime {
    fn clear_session_intents(&mut self) {
        self.pending_console_commands.clear();
        self.server_join_spawn = None;
        self.last_respawn_exec = None;
        self.landing_guard = None;
        self.death_loop_fix = None;
    }

    /// Everything a session leaves behind on the client, reset when it ends: by a server or
    /// network disconnect, the player leaving, or a direct switch to another server. The world
    /// teardown itself (remote avatars, cars, blips, environment) runs on the next in-play
    /// script tick through `pending_despawn_all`. Callable from any thread: no engine calls.
    fn end_session_state(&mut self) {
        self.voice = None;
        // The next server sets its own channel; never carry a radio channel across sessions.
        self.voice_range = VoiceRange::Normal;
        self.voice_radio_freq = 0;
        self.resources.unload_all();
        release_native_blips_on_game_thread(self);
        self.active_speakers.clear();
        self.negotiated_lmp3_caps = Lmp3Capabilities::NONE;
        crate::diag_log::set_active_protocol_version(americasm_proto::PROTOCOL_VERSION);
        self.prev_control_keys_down = 0;
        self.connected_at = None;
        self.entered_world_notified = false;
        self.join_ready = false;
        self.pending_despawn_all = true;
        self.clear_session_intents();
        self.pending_respawn = None;
        self.pending_force_teleport = None;
        self.pending_local_health = None;
        self.health_ref = None;
        self.pending_local_weapon = None;
        self.pending_open_creator = false;
        self.creator_auto_swapped = false;
        self.local_driven_veh = None;
        self.local_health = 100.0;
        self.local_downed = false;
        self.prev_fire_key_down = false;
        PENDING_LOCAL_SHOTS.store(0, Ordering::Relaxed);
        self.world_sync.queue_env_release();
        crate::world_sync::set_block_ambient_vehicles(false);
    }

    /// Swaps in a freshly connected transport. A session still running on the old one is ended
    /// first, so its avatars, cars and blips are torn down instead of leaking into the next
    /// server's instance (a direct switch never produces a `Disconnected` event).
    fn install_transport(&mut self, connected: ClientTransport, reason: &str) {
        let had_session = self.transport.status() != ConnectionStatus::Disconnected;
        self.transport.disconnect(reason);
        if had_session {
            self.end_session_state();
        } else {
            self.clear_session_intents();
        }
        self.transport = connected;
    }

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
            local_swap_health_until: None,
            pending_local_weapon: None,
            local_weapon_ammo: LOCAL_WEAPON_DEFAULT_AMMO,
            local_weapon_check: None,
            local_item_try: None,
            owned_weapons: Vec::new(),
            granted_weapons: std::collections::HashSet::new(),
            unowned_holstered: 0,
            held_weapon: 0,
            owned_weapons_read_at: None,
            pending_console_commands: crate::pending_commands::PendingCommands::new(),
            pending_open_creator: false,
            creator_auto_swapped: false,
            creator_anchor: None,
            creator_return: None,
            server_join_spawn: None,
            creator_ped_yaw: 0.0,
            creator_face_zoom: false,
            wardrobe_sweep: None,
            wardrobe_sweep_base: ParsedAppearance::default(),
            wardrobe_sweep_poll: Instant::now(),
            model_sweep: None,
            model_sweep_poll: Instant::now(),
            creator_frozen_ped: 0,
            creator_preview_appearance: None,
            creator_preview_dirty: false,
            local_driven_veh: None,
            local_health: 100.0,
            local_health_server: 100.0,
            dead_threshold: 100.0,
            dead_threshold_at: None,
            police_quiet: crate::police_quiet::PoliceQuiet::default(),
            minimap_force: crate::minimap::MinimapForce::default(),
            hud_parts_hide: crate::hud_parts::HudPartsHide::default(),
            move_context_resets: 0,
            max_health: 100.0,
            local_armor: None,
            last_vitals_sent: None,
            last_seat_log: None,
            seat_yield: None,
            foot_anchor: None,
            foot_blocked_logged: false,
            health_ref: None,
            hook_fired_weapons: std::collections::HashSet::new(),
            local_downed: false,
            env_death_at: None,
            last_respawn_exec: None,
            landing_guard: None,
            death_loop_fix: None,
            downed_frozen_ped: 0,
            local_engine_dead: false,
            engine_dead_since: None,
            engine_death_revives: 0,
            engine_alive_since: None,
            downed_walk_since: None,
            downed_watch_at: None,
            health_max_ped: 0,
            health_max_tries: 0,
            band_guard_ped: 0,
            downed_anchor: None,
            downed_ragdoll_at: None,
            local_shot_seq: 0,
            last_local_shot_at: None,
            prev_fire_key_down: false,
            boot_engage: crate::boot_engage::BootEngage::default(),
            pad_watch: crate::boot_engage::PadWatch::default(),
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
            frame_times: crate::net_feel::FrameTimeStats::default(),
            local_veh_motion: None,
            last_script_tick: None,
            connected_at: None,
            last_connected_endpoint: String::new(),
            last_connected_server_name: String::new(),
            entered_world_notified: false,
            join: crate::join_gate::JoinTracker::default(),
            join_ready: false,
            join_last_step: None,
            join_failures_shown: Vec::new(),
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
            native_blips_to_release: Vec::new(),
            resmon_entries: Vec::new(),
            resmon_sampled_at: None,
            prev_control_keys_down: 0,
            last_input_suppressed: false,
            negotiated_lmp3_caps: Lmp3Capabilities::NONE,
            keybinds: KeybindRegistry::new(),
            script_keys: crate::script_keybinds::ScriptKeyDispatcher::new(),
            engine_stream: crate::engine_stream::EngineStreamState::new(),
            stream_proof_requested: None,
            stream_signatures_warned: false,
            photo: None,
            photo_toggle_requested: false,
            photo_key_edge: crate::photo_mode::KeyEdge::default(),
            photo_exit_edge: crate::photo_mode::KeyEdge::default(),
            capture_key_edge: crate::photo_mode::KeyEdge::default(),
            capture_requested: false,
            photo_release_vk: None,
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
    let known_path = crate::sp_isolation::guard_mp_write_path(
        &safe_key_path.with_file_name("known_servers.json"),
    )?;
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
        {
            let resolved: Vec<String> = title
                .stream_content
                .entries()
                .iter()
                .map(|(name, rva)| match rva {
                    Some(rva) => format!("{name}=0x{rva:x}"),
                    None => format!("{name}=missing"),
                })
                .collect();
            append_diag_log(&diag_log, "aob_stream_content", &resolved.join(" "));
        }

        if let Some(mp_dir) = ini_path.parent() {
            let _ = crate::crash::install_veh_crash_handler(mp_dir);
            // Crash-loop guard: record this start and read how the previous one ended.
            let boot_prev = crate::boot_guard::begin(mp_dir, rt.config.auto_connect);
            crate::diag_log::log(
                "prev_run",
                &crate::boot_guard::describe_previous_run(&boot_prev),
            );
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
        // In MP the story wallet ($0 / $0) can be built during loading, before the world is
        // ready, and is not set again after; hide it from the start of the session.
        crate::story_purge::arm_wallet_hide_before_world(rt.enabled, &rt.config.switches);
        crate::diag_log::log(
            "story_purge_hooks",
            &format!("installed={}", story_purge_hooks.installed_count()),
        );

        // Install early Save-Free Native RAGE9 Boot `JustNoScript` hooks (MP-only, SP dormant).
        let just_no_script_hooks =
            unsafe { JustNoScriptHooks::install(title.base, &title.save_free_boot, rt.enabled) };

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
            let mut bm =
                SaveFreeBootMachine::new(initial_spawn_pos, rt.config.ped_model, Instant::now());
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
                CallSiteHook::install_before_after(
                    title.base + fire_rva,
                    on_weapon_fire_before,
                    on_weapon_fire_after,
                    0,
                )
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

        // Keep keys typed into chat, the console or the Creator away from the game's own input.
        let gate_installed = std::env::var("AMERICASM_INPUT_GATE").as_deref() != Ok("0")
            && crate::input_gate::install();
        crate::diag_log::log("input_gate", &format!("installed={gate_installed}"));

        // Mouse look sensitivity: scales the Raw Input counts larp turns the camera with.
        let sens_installed = std::env::var("AMERICASM_MOUSE_SENS_HOOK").as_deref() != Ok("0")
            && crate::mouse_sens::install();
        let sens_env = crate::mouse_sens::apply_env_override();
        crate::diag_log::log(
            "mouse_sens",
            &format!("installed={sens_installed} env_override={sens_env:?}"),
        );

        // Character Creator front studio camera. Prefer the publish site: it feeds the global
        // rendered frame, so hair and cloth see the Creator camera too. The commit site only
        // changes the viewport copy (hair drew beside the head there).
        let cam_site = [
            ("publish", title.world_3d_sync.cam_publish_frame_site),
            ("commit", title.world_3d_sync.cam_commit_site),
        ]
        .into_iter()
        .find_map(|(name, rva)| {
            rva.filter(|&r| read_u8_safe(title.base + r) == Some(0xE8))
                .map(|r| (name, r))
        });
        cam_trace_init();
        let cam_commit_hook = if let Some((site_name, cam_rva)) = cam_site {
            match unsafe {
                CallSiteHook::install_before(title.base + cam_rva, on_cam_commit_before, 0)
            } {
                Ok(h) => {
                    crate::diag_log::log("cam_commit_hook", &format!("installed site={site_name}"));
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
        let create_player_sync_req_hook = if let Some(site_rva) =
            title.extended_sync.world_create_player_sync_req_site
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
        rt.health_ref = None;
        rt.pending_local_weapon = None;
        rt.local_health = 100.0;
        rt.local_downed = false;
        rt.character_locked = false;
        rt.last_error = None;

        let auto_connect = if rt.config.auto_connect {
            Some((
                next_connect_request(),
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

    // Crash-loop guard: after repeated failed starts while auto-joining with the overlay active,
    // leave the in-game drawing layer off for this start (`AMERICASM_OVERLAY` overrides).
    crate::boot_guard::mark(crate::boot_guard::Stage::HooksInstalled);
    let boot_prev =
        crate::boot_guard::previous_run().unwrap_or(crate::boot_guard::PreviousRun::FIRST_START);
    let overlay_policy = crate::boot_guard::overlay_policy(
        &boot_prev,
        std::env::var(crate::boot_guard::OVERLAY_ENV)
            .ok()
            .as_deref(),
        auto_connect_params.is_some(),
    );

    // Install standalone D3D12 overlay ONLY when host fork has not marked its own UI active.
    let overlay_ok =
        overlay_policy.overlay_enabled() && crate::overlay_d3d12::try_install_overlay_hooks(true);
    if overlay_ok {
        crate::boot_guard::note_overlay_active();
    }
    let overlay_detail = format!(
        "installed={overlay_ok} host_ui_active={} policy={}",
        is_host_ui_active(),
        overlay_policy.as_str()
    );
    append_diag_log(&diag_log, "overlay_hooks", &overlay_detail);
    crate::diag_log::log("overlay_hooks", &overlay_detail);
    for notice in [
        crate::boot_guard::previous_run_notice(&boot_prev),
        crate::boot_guard::overlay_policy_notice(overlay_policy, &boot_prev),
    ]
    .into_iter()
    .flatten()
    {
        crate::diag_log::log("boot_notice", &notice);
        crate::overlay_d3d12::push_console_log(notice.clone());
        crate::overlay_d3d12::push_toast(notice);
    }

    // Perform DNS resolution & UDP bind OUTSIDE `runtime_lock()` so the game main thread never stalls!
    if let Some((attempt, key_path, server, nick, model)) = auto_connect_params
        && CONNECT_REQUEST.load(Ordering::SeqCst) == attempt
    {
        let detail = format!("endpoint={server} nick={nick}");
        append_diag_log(&diag_log, "connect_started", &detail);
        crate::diag_log::log("connect_started", &detail);
        crate::overlay_d3d12::notify_begin_loading(&server, &server);
        let res = connect_transport_unlocked(&key_path, &server, &nick, model);
        if let Ok(mut rt) = runtime_lock().lock()
            && CONNECT_REQUEST.load(Ordering::SeqCst) == attempt
        {
            match res {
                Ok(connected) => {
                    rt.install_transport(connected, "reconnecting");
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

// Reserve before spawning a resolver: worker scheduling must not decide which
// selection wins. Cancellation also advances this counter.
static CONNECT_REQUEST: AtomicU64 = AtomicU64::new(0);

fn next_connect_request() -> u64 {
    CONNECT_REQUEST
        .fetch_add(1, Ordering::SeqCst)
        .wrapping_add(1)
}

/// Connects `ClientTransport` to `server_addr` over LMP2 encrypted UDP, ensuring the
/// persistent Ed25519 `identity.key` is loaded before handshake (matching R22/R23).
/// DNS resolution and socket binding execute completely outside `runtime_lock()` so
/// connecting NEVER stalls the game main thread's `on_script_tick`!
pub fn connect(server_addr: &str, nickname: &str, ped_model: u64) -> bool {
    connect_request(next_connect_request(), server_addr, nickname, ped_model)
}

fn connect_request(attempt: u64, server_addr: &str, nickname: &str, ped_model: u64) -> bool {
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
    if CONNECT_REQUEST.load(Ordering::SeqCst) != attempt {
        return false;
    }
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
    finish_connect(&mut rt, attempt, normalized, nickname, ped_model, res)
}

fn finish_connect(
    rt: &mut AsiRuntime,
    attempt: u64,
    normalized: String,
    nickname: &str,
    ped_model: u64,
    res: Result<ClientTransport, String>,
) -> bool {
    if CONNECT_REQUEST.load(Ordering::SeqCst) != attempt {
        return false;
    }
    match res {
        Ok(connected) => {
            rt.config.server = normalized.clone();
            rt.config.nickname = nickname.to_owned();
            rt.config.ped_model = ped_model;
            rt.last_connected_endpoint = normalized.clone();
            rt.last_connected_server_name.clear();
            rt.character_locked = false;
            rt.install_transport(connected, "switching server");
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
    } else if rt.enabled && rt.voice_ptt && rt.transport.status() == ConnectionStatus::Connected {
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
    if active && rt.enable_voice && rt.transport.status() == ConnectionStatus::Connected {
        rt.ensure_voice_initialized();
    }
    if let Some(ref mut voice) = rt.voice {
        voice.set_push_to_talk(active);
    }
    true
}

/// Bag keys the server (voice resource) sets on the local player for the voice channel.
const VOICE_MODE_BAG: &str = "player:voice_mode";
const VOICE_RADIO_BAG: &str = "voice:radio_freq";

/// Reads the voice range and radio channel the server set for this player, as the voice
/// resource writes them (`"whisper" | "normal" | "shout"` and an integer channel, 0 = off).
/// `None` keeps the current value: a missing or malformed bag never changes the route.
fn voice_channel_from_bags(
    mode: Option<&BagValue>,
    radio: Option<&BagValue>,
) -> (Option<VoiceRange>, Option<u32>) {
    let range = match mode {
        Some(BagValue::Str(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "whisper" => Some(VoiceRange::Whisper),
            "normal" => Some(VoiceRange::Normal),
            "shout" => Some(VoiceRange::Shout),
            _ => None,
        },
        _ => None,
    };
    let freq = match radio {
        Some(BagValue::Int(i)) => u32::try_from(*i).ok(),
        Some(BagValue::Float(f)) if f.is_finite() && *f >= 0.0 && f.fract() == 0.0 => {
            (*f <= f64::from(u32::MAX)).then_some(*f as u32)
        }
        Some(BagValue::Null) => Some(0),
        _ => None,
    };
    (range, freq)
}

/// Follows the server-authorized voice range and radio channel (set by the voice resource on
/// this player's bag) with the active voice encoder. Before this the HUD showed the new range or
/// radio channel while the audio stayed on normal proximity.
fn sync_voice_channel_from_bags(rt: &mut AsiRuntime) {
    if rt.transport.status() != ConnectionStatus::Connected {
        return;
    }
    let Some(me) = rt.transport.local_player_id() else {
        return;
    };
    let bags = rt.transport.state_bags();
    let (range, freq) = voice_channel_from_bags(
        bags.get(BagTarget::Player(me), VOICE_MODE_BAG),
        bags.get(BagTarget::Player(me), VOICE_RADIO_BAG),
    );
    let range = range.unwrap_or(rt.voice_range);
    let freq = freq.unwrap_or(rt.voice_radio_freq);
    if range == rt.voice_range && freq == rt.voice_radio_freq {
        return;
    }
    rt.voice_range = range;
    rt.voice_radio_freq = freq;
    if let Some(ref mut voice) = rt.voice {
        voice.set_range(range);
        voice.set_radio_freq(freq);
    }
    crate::diag_log::log(
        "voice_channel",
        &format!("range={range:?} radio_freq={freq} (from server bags)"),
    );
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

/// Tells the server at once that the player left when the game window closes, so other players
/// do not see a frozen copy until the server's timeout (15 s). Runs on the window thread and never
/// waits long for the runtime; sends once.
pub fn leave_on_window_close() {
    static SENT: AtomicBool = AtomicBool::new(false);
    if SENT.swap(true, Ordering::AcqRel) {
        return;
    }
    for _ in 0..20 {
        if let Ok(mut rt) = runtime_lock().try_lock() {
            crate::diag_log::log("disconnect", "reason=game window closed");
            next_connect_request();
            rt.transport.disconnect("game closed");
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    crate::diag_log::log(
        "disconnect",
        "reason=game window closed, runtime busy, not sent",
    );
}

/// Disconnects the active LMP2 session cleanly (full `despawn_all`, `mp_blip_allowlist_clear`,
/// NUI unmount & focus release) so the player can return to the Server Browser without restarting.
pub fn disconnect(reason: &str) -> bool {
    next_connect_request();
    crate::diag_log::log("disconnect", &format!("reason={reason}"));
    crate::overlay_d3d12::set_nui_focus_state(false, false, false);
    let Ok(mut rt) = runtime_lock().lock() else {
        return false;
    };
    rt.transport.disconnect(reason);
    // This runs on whatever thread asked to leave (overlay, network poll, C ABI):
    // `end_session_state` makes no engine calls; the world goes on the next script tick.
    rt.end_session_state();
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
    next_connect_request();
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
    crate::boot_guard::mark(crate::boot_guard::Stage::CleanExit);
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
        rt.native_blips_to_release.clear();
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
        rt.health_ref = None;
        rt.pending_local_weapon = None;
        rt.pending_open_creator = false;
        rt.creator_auto_swapped = false;
        rt.creator_anchor = None;
        rt.creator_return = None;
        rt.clear_session_intents();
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
        let entered = Instant::now();
        let paused = !ACTIVE_SCRIPT_TICK.load(Ordering::Relaxed);
        if !paused {
            // SAFETY: running on the live RAGE9 main script thread; 1 ns fast-path when queue empty.
            let _ = unsafe { crate::native_invoker::drain_on_script_thread() };
        }
        run_script_tick_inner(paused);
        if !paused {
            crate::perf_stats::record_tick(entered.elapsed());
        }
    });
}

/// Drains interactive standalone overlay commands OUTSIDE `runtime_lock()` so Connect DNS
/// never contends with the game main thread.
/// Overlay commands that found the runtime busy. They already left the overlay's queue, so
/// dropping them would lose a Creator submit or leave a preview click without effect; they run
/// first on the next drain instead.
static REQUEUED_OVERLAY_COMMANDS: Mutex<Vec<OverlayCommand>> = Mutex::new(Vec::new());
/// Bound on [`REQUEUED_OVERLAY_COMMANDS`]: a runtime that stays locked must not grow it forever.
const MAX_REQUEUED_OVERLAY_COMMANDS: usize = 64;

fn requeue_overlay_command(cmd: OverlayCommand) {
    if let Ok(mut q) = REQUEUED_OVERLAY_COMMANDS.lock()
        && q.len() < MAX_REQUEUED_OVERLAY_COMMANDS
    {
        q.push(cmd);
    }
}

fn take_requeued_overlay_commands() -> Vec<OverlayCommand> {
    REQUEUED_OVERLAY_COMMANDS
        .lock()
        .map(|mut q| std::mem::take(&mut *q))
        .unwrap_or_default()
}

fn drain_overlay_commands() {
    if !crate::overlay_d3d12::is_overlay_active() {
        return;
    }
    let mut cmds = take_requeued_overlay_commands();
    cmds.extend(crate::overlay_d3d12::drain_pending_commands());
    for cmd in cmds {
        match cmd {
            OverlayCommand::Connect {
                endpoint,
                server_name,
            } => {
                let attempt = next_connect_request();
                crate::overlay_d3d12::notify_loading_stage(LoadingStage::Resolving);
                let _ = std::thread::Builder::new()
                    .name("cta-asi-connect".to_owned())
                    .spawn(move || {
                        let (nick, model) = {
                            let Ok(rt) = runtime_lock().lock() else {
                                return;
                            };
                            (rt.config.nickname.clone(), rt.config.ped_model)
                        };
                        if !connect_request(attempt, &endpoint, &nick, model) {
                            let err = runtime_lock()
                                .lock()
                                .ok()
                                .and_then(|rt| rt.last_error.clone())
                                .unwrap_or_else(|| format!("Failed to connect to {endpoint}"));
                            if CONNECT_REQUEST.load(Ordering::SeqCst) != attempt {
                                return;
                            }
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
            OverlayCommand::RetryResources => {
                if let Ok(mut rt) = runtime_lock().lock() {
                    rt.resources.retry_failed();
                    rt.join.retry(Instant::now());
                    rt.join_failures_shown.clear();
                    rt.join_last_step = None;
                }
            }
            OverlayCommand::JoinWithoutResources => {
                if let Ok(mut rt) = runtime_lock().lock() {
                    rt.join.join_anyway();
                    rt.join_failures_shown.clear();
                    crate::diag_log::log(
                        "join_anyway",
                        "entering without the resources that failed",
                    );
                }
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
                    send_chat_line(&mut rt, &text, true);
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
                } else {
                    requeue_overlay_command(OverlayCommand::PreviewCharacterModel(model_hash));
                }
            }
            OverlayCommand::PreviewCharacterOutfit {
                model,
                outfit,
                preset,
            } => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.creator_preview_dirty = true;
                    rt.world_sync
                        .queue_local_model_swap_outfit(model, outfit, preset, true);
                } else {
                    requeue_overlay_command(OverlayCommand::PreviewCharacterOutfit {
                        model,
                        outfit,
                        preset,
                    });
                }
            }
            OverlayCommand::PreviewCharacterAppearance(draft) => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    // A running QA wardrobe sweep owns the Creator ped until it ends.
                    if rt.wardrobe_sweep.is_some() {
                        continue;
                    }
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
                } else {
                    requeue_overlay_command(OverlayCommand::PreviewCharacterAppearance(draft));
                }
            }
            OverlayCommand::CreatorCameraControl {
                rotate_delta_deg,
                face_zoom,
            } => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.creator_ped_yaw += (f32::from(rotate_delta_deg)).to_radians();
                    rt.creator_face_zoom = face_zoom;
                } else {
                    requeue_overlay_command(OverlayCommand::CreatorCameraControl {
                        rotate_delta_deg,
                        face_zoom,
                    });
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
                            hat: appearance.hat,
                            glasses: appearance.glasses,
                            undershirt: appearance.undershirt,
                            outfit: appearance.outfit,
                        },
                    };
                    if let Err(err) = rt.transport.send_character_create(&req) {
                        crate::overlay_d3d12::notify_character_error(format!(
                            "Failed to submit character: {err}"
                        ));
                    } else {
                        rt.config.nickname = name;
                        rt.creator_preview_appearance =
                            Some(draft_to_parsed_appearance(appearance));
                        rt.creator_preview_dirty = true;
                        rt.world_sync
                            .set_local_outfit_pref(ped_model, appearance.outfit);
                        rt.world_sync.queue_local_model_swap(ped_model);
                    }
                } else {
                    requeue_overlay_command(OverlayCommand::CreateCharacter {
                        name,
                        ped_model,
                        appearance,
                    });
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
                } else {
                    requeue_overlay_command(OverlayCommand::NuiWindowResized { width, height });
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
                } else {
                    requeue_overlay_command(OverlayCommand::NetdumpControl(mode));
                }
            }
            OverlayCommand::PhotoMode => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.photo_toggle_requested = true;
                } else {
                    requeue_overlay_command(OverlayCommand::PhotoMode);
                }
            }
            OverlayCommand::NetCapture => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.capture_requested = true;
                } else {
                    requeue_overlay_command(OverlayCommand::NetCapture);
                }
            }
            OverlayCommand::Gadget(item) => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.pending_local_weapon = Some(item);
                } else {
                    requeue_overlay_command(OverlayCommand::Gadget(item));
                }
            }
            OverlayCommand::StreamProof(engine_path) => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.stream_proof_requested = Some(engine_path);
                    crate::overlay_d3d12::push_console_log(
                        "STREAM PROOF QUEUED (runs on the next in-world tick)".to_owned(),
                    );
                } else {
                    requeue_overlay_command(OverlayCommand::StreamProof(engine_path));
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
                } else {
                    requeue_overlay_command(OverlayCommand::ListKeybinds);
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
            ClientWorldOp::StopEmote => stop_local_emote(rt, local_pid),
            ClientWorldOp::SubmitShopAppearance(req) => {
                let _ = rt.transport.send_shop_appearance(&req);
            }
            // The weapon wheel's pick: only an item the wheel listed, or empty hands.
            ClientWorldOp::SelectWeapon { item } => {
                // Picking what is already in the hand keeps it there (drawing the same item
                // again put it away).
                let listed = item != rt.held_weapon
                    && (item == 0 || rt.owned_weapons.iter().any(|w| w.hash == item));
                crate::diag_log::log(
                    "weapon_wheel_pick",
                    &format!(
                        "item=0x{item:08x} listed={listed} held=0x{:08x}",
                        rt.held_weapon
                    ),
                );
                if listed {
                    rt.pending_local_weapon = Some(item);
                }
            }
        }
    }
}

/// Stops the local player's emote here and for everyone nearby.
fn stop_local_emote(rt: &mut AsiRuntime, local_pid: PlayerId) {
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

/// Sends one chat or slash-command line: a client resource command first, else the server.
/// While a join is still in progress (`NotConnected` during `Connecting`) the line is held in
/// `pending_console_commands` and sent once the player is in the world, instead of dropped.
fn send_chat_line(rt: &mut AsiRuntime, text: &str, may_queue: bool) {
    let trimmed = text.trim();
    // Built-in client command: `/photo` toggles photo mode.
    if trimmed.eq_ignore_ascii_case("/photo") || trimmed.eq_ignore_ascii_case("/photomode") {
        rt.photo_toggle_requested = true;
        return;
    }
    // `/gadget <rod|binoculars|flashlight|off>`: a handheld item in the hand (others see it too).
    let (cmd, rest) = trimmed
        .split_once(char::is_whitespace)
        .unwrap_or((trimmed, ""));
    if cmd.eq_ignore_ascii_case("/gadget") {
        match crate::overlay_ui::parse_gadget_arg(rest) {
            Some(item) => rt.pending_local_weapon = Some(item),
            None => crate::overlay_d3d12::push_console_log(
                "USAGE: /gadget rod|binoculars|flashlight|off".to_owned(),
            ),
        }
        return;
    }
    let mut handled_locally = false;
    if let Some(rest) = trimmed.strip_prefix('/') {
        let mut parts = rest.split_whitespace();
        if let Some(cmd) = parts.next() {
            let args: Vec<String> = parts.map(str::to_owned).collect();
            let local_pid = rt.transport.local_player_id().unwrap_or(PlayerId::NONE);
            let (handled, flush) = rt
                .resources
                .dispatch_chat_command(local_pid, cmd, &args, trimmed);
            apply_client_script_flush(rt, flush);
            handled_locally = handled;
        }
    }
    if handled_locally {
        return;
    }
    let result = rt.transport.send_chat(text);
    let not_connected = matches!(result, Err(americasm_proto::TransportError::NotConnected));
    if not_connected && may_queue && rt.transport.status() == ConnectionStatus::Connecting {
        let outcome = rt.pending_console_commands.push(trimmed, Instant::now());
        let queued = outcome != crate::pending_commands::PushOutcome::Refused;
        crate::diag_log::log(
            "chat_queued",
            &format!(
                "queued={queued} len={} cmd={}",
                trimmed.len(),
                trimmed.starts_with('/')
            ),
        );
        crate::overlay_d3d12::push_console_log(if queued {
            format!("QUEUED UNTIL JOINED: {trimmed}")
        } else {
            format!("NOT SENT (TOO LONG TO HOLD WHILE JOINING): {trimmed}")
        });
        return;
    }
    let ok = result.is_ok();
    crate::diag_log::log(
        "chat_send",
        &format!(
            "ok={ok} len={} cmd={}",
            trimmed.len(),
            trimmed.starts_with('/')
        ),
    );
    if not_connected {
        crate::overlay_d3d12::push_console_log(format!("NOT SENT, NOT CONNECTED: {trimmed}"));
    }
}

/// Sends the lines held while joining, oldest first (expired ones are dropped).
fn flush_pending_console_commands(rt: &mut AsiRuntime) {
    let lines = rt.pending_console_commands.drain_ready(Instant::now());
    if lines.is_empty() {
        return;
    }
    crate::diag_log::log("chat_queue_flush", &format!("lines={}", lines.len()));
    for line in lines {
        send_chat_line(rt, &line, false);
    }
}

/// Polls `rt.transport` and processes connection/chat/world events. Safe to invoke from either
/// the main script tick hook OR the 50 Hz fallback background transport poll thread (zero host engine
/// entity mutations occur here).
pub(crate) fn poll_transport_and_events(rt: &mut AsiRuntime) {
    crate::boot_guard::apply_deferred_marks();
    let poll_out = rt.transport.poll();
    for ev in poll_out.events {
        match ev {
            ClientEvent::Connected {
                local_player_id,
                server_info,
            } => {
                // A teardown still pending from the last session (left or switched from the
                // pause menu, where no in-play tick ran yet) must finish before this session's
                // world sync starts; clearing it here leaked old avatars into the new instance.
                rt.negotiated_lmp3_caps = Lmp3Capabilities::NONE;
                crate::diag_log::set_active_protocol_version(americasm_proto::PROTOCOL_VERSION);
                crate::boot_guard::mark(crate::boot_guard::Stage::Connected);
                rt.connected_at = Some(Instant::now());
                rt.last_connected_server_name = server_info.name.clone();
                rt.entered_world_notified = false;
                rt.join.reset(Instant::now());
                rt.join_ready = false;
                rt.join_last_step = None;
                rt.join_failures_shown.clear();
                rt.creator_auto_swapped = false;
                rt.pending_open_creator = !rt.transport.character_locked();
                // Voice WASAPI hardware is initialized lazily on first PTT press or incoming remote
                // voice packet so LarpCity's Spatial Audio (ISpatialAudioClient) is never disturbed.
                // Load persisted `<data-mp>\keybinds.json` and sync WndProc hotkeys.
                let data_mp_dir = rt.data_mp_dir();
                rt.keybinds.configure_storage_dir(&data_mp_dir);
                crate::overlay_input::sync_bound_vks(&rt.keybinds);
                // Advertise V3 LMP3 capabilities over the encrypted LMP2 channel.
                // Legacy V2 servers ignore this event cleanly, keeping the client in LMP2 mode.
                let hello_payload = encode_lmp3_hello_payload(Lmp3Capabilities::IMPLEMENTED);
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
                    if let Some(neg) = apply_lmp3_ack(Lmp3Capabilities::IMPLEMENTED, &payload) {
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
                if sender_id == PlayerId::SERVER && name == EVENT_REMOTE_SHOT {
                    if let Some(shot) = RemoteShot::decode(&payload) {
                        rt.world_sync.queue_remote_shot(shot);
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
                    if lua_server_respawn_is_join(&payload) {
                        rt.server_join_spawn = Some((respawn.pos, respawn.heading));
                    }
                    rt.pending_respawn = Some(respawn);
                } else if sender_id == PlayerId::SERVER && name == "combat:give_weapon" {
                    if let Ok(args) = decode_script_args(&payload)
                        && let Some(ScriptValue::Int(hash)) = args.first()
                    {
                        rt.pending_local_weapon = Some(*hash as u32);
                        rt.granted_weapons.insert(*hash as u32);
                        rt.local_weapon_ammo = match args.get(1) {
                            Some(ScriptValue::Int(ammo)) if *ammo > 0 => i32::try_from(*ammo)
                                .unwrap_or(i32::MAX)
                                .min(LOCAL_WEAPON_MAX_AMMO),
                            _ => LOCAL_WEAPON_DEFAULT_AMMO,
                        };
                    }
                } else if sender_id == PlayerId::SERVER && name == "admin:giveweapon" {
                    // Console `giveweapon` sends `{"weapon_hash":N}` instead of script args.
                    if let Some(hash) = parse_admin_weapon_hash(&payload) {
                        rt.pending_local_weapon = Some(hash);
                        rt.granted_weapons.insert(hash);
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
                    && name == "cta:vehicles:spawned"
                    && let Ok(args) = decode_script_args(&payload)
                    && let Some(pos) = rt
                        .transport
                        .local_player_id()
                        .and_then(|me| own_vehicle_spawn_pos(&args, me))
                {
                    // Our `/veh` car: checked for a roof once it streams in (`place_own_vehicle`).
                    rt.world_sync.expect_own_vehicle(pos, Instant::now());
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
                // Possibly on the network poll thread: `end_session_state` makes no engine calls.
                rt.end_session_state();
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
        // The server advertises its resource HTTP port in a Global bag that can trail the
        // manifests by a moment: start downloads once it is here, or after a short wait (a
        // server without it uses the default port).
        let advertised = rt
            .transport
            .state_bags()
            .get(
                BagTarget::Global,
                crate::client_resources::ASSET_HTTP_PORT_BAG,
            )
            .cloned();
        let waited_for_port = rt
            .connected_at
            .is_none_or(|t| t.elapsed() >= ASSET_PORT_BAG_WAIT);
        if advertised.is_some() || waited_for_port {
            rt.resources.note_advertised_asset_port(advertised.as_ref());
            let manifests = rt.transport.authenticated_manifests().clone();
            rt.resources.sync_from_authenticated_manifests(&manifests);
        }
        let (synced, total) = rt.resources.sync_progress();
        if total > 0 && !rt.entered_world_notified {
            crate::overlay_d3d12::notify_loading_resource_progress(synced, total);
        }
        if total > 0 && synced >= total && !rt.resources.is_syncing() {
            crate::boot_guard::mark(crate::boot_guard::Stage::ResourcesDone);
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
                        rt.world_sync
                            .set_local_outfit_pref(app.ped_model, app.outfit);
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
                if Some(ack.shooter_id) == local_pid || Some(ack.victim_id) == local_pid {
                    crate::diag_log::log(
                        "damage_ack",
                        &format!(
                            "role={} seq={} shooter={} victim={} accepted={} damage={:.1} remaining={:.1} lethal={}",
                            if Some(ack.victim_id) == local_pid {
                                "victim"
                            } else {
                                "shooter"
                            },
                            ack.shot_seq,
                            ack.shooter_id.raw(),
                            ack.victim_id.raw(),
                            ack.accepted,
                            ack.damage,
                            ack.remaining_health,
                            ack.lethal
                        ),
                    );
                }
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
                // The server sends a respawn to everyone in the player's bucket: only ours moves
                // us. Taking every one teleported all players to the harbor when one respawned.
                if !server_respawn_is_ours(rt.transport.local_player_id(), &respawn) {
                    continue;
                }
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

    // Keep the loading screen up until the server's resources are downloaded and started, then
    // while Save-Free Boot compiles pipelines and streams Leonida (`world_ready == true`, with a
    // 60 s cap counted from when the resources were in: a cold shader cache took 32 s). On upstream forks without Save-Free Boot
    // (`boot_machine.is_none()`), release 800 ms after the resources so manual title prompts work.
    // Without the overlay nothing is drawn, so the old timing applies.
    let loading_release_cap = if rt.boot_machine.is_some() {
        Duration::from_secs(60)
    } else {
        Duration::from_millis(800)
    };
    if rt.transport.status() == ConnectionStatus::Connected && !rt.entered_world_notified {
        rt.join_ready = if crate::overlay_d3d12::is_overlay_active() {
            update_join_progress(rt, loading_release_cap)
        } else {
            rt.world_ready
                || rt
                    .connected_at
                    .is_some_and(|t| t.elapsed() >= loading_release_cap)
        };
    }
    // Entering the world needs the game thread: remote peds, vehicles and the local player are
    // all driven from the script tick. If the build gave us no tick at all (no call-site hook and
    // no host callback), the network poll thread alone would report a playable session that
    // never syncs. Hold the loading screen and give up with a clear reason instead.
    if rt.transport.status() == ConnectionStatus::Connected
        && !rt.entered_world_notified
        && rt.last_script_tick.is_none()
        && rt
            .connected_at
            .is_some_and(|t| t.elapsed() >= NO_GAME_TICK_GIVE_UP)
    {
        let reason = "AmericasM could not hook this game build's script tick, so the world \
                      cannot sync. Update AmericasM or the game."
            .to_owned();
        crate::diag_log::log("no_game_tick", "giving up on the join");
        rt.transport.disconnect("client has no game tick");
        rt.connected_at = None;
        rt.join_ready = false;
        rt.clear_session_intents();
        rt.last_error = Some(reason.clone());
        let ep = rt.last_connected_endpoint.clone();
        crate::overlay_d3d12::notify_unexpected_disconnect(ep.clone(), ep, reason);
        return;
    }
    if rt.transport.status() == ConnectionStatus::Connected
        && !rt.entered_world_notified
        && rt.join_ready
        && rt.last_script_tick.is_some()
    {
        rt.entered_world_notified = true;
        if crate::overlay_d3d12::is_overlay_active() {
            crate::overlay_d3d12::notify_loading_stage(LoadingStage::EnteringWorld);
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
                map_self_hover: false,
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
        if rt.world_ready {
            crate::boot_guard::mark(crate::boot_guard::Stage::InWorld);
        }
        flush_pending_console_commands(rt);
    }
}

/// Feeds this tick's resource and world state to the join gate, shows the loading screen what is
/// happening (download counters, the failure panel, "Loading the world"), and returns whether the
/// player may enter now.
fn update_join_progress(rt: &mut AsiRuntime, world_cap: Duration) -> bool {
    use crate::join_gate::{JoinInputs, JoinStep, LoadingDownload};
    let now = Instant::now();
    let syncing = rt.resources.is_syncing();
    let (_, total) = rt.resources.sync_progress();
    let not_running = rt.resources.failed_resources();
    let live = if syncing {
        crate::client_resources::live_sync_progress()
    } else {
        None
    };
    if let Some(p) = &live {
        rt.join
            .meter
            .observe(now, p.net_bytes, p.bytes_done, p.files_done);
    }
    // Every byte in (only local checks left) or the batch finished: nothing more comes from the
    // server, so a still meter is not a stall.
    let downloaded = syncing
        && (rt.resources.sync_downloaded()
            || live
                .as_ref()
                .is_some_and(|p| p.bytes_total > 0 && p.bytes_done >= p.bytes_total));
    let inputs = JoinInputs {
        resources_total: total,
        files_total: rt.resources.manifest_file_count(),
        resources_loaded: total.saturating_sub(not_running.len()),
        syncing,
        downloaded,
        world_ready: rt.world_ready,
        world_cap,
    };
    let step = rt.join.step(now, &inputs);

    let failures = if step != JoinStep::ResourcesFailed {
        Vec::new()
    } else if syncing {
        let why = format!(
            "no data from the server for {} s",
            rt.join.meter.stalled_for(now).as_secs()
        );
        not_running
            .into_iter()
            .map(|(name, _)| (name, why.clone()))
            .collect()
    } else {
        not_running
    };
    if failures != rt.join_failures_shown {
        if !failures.is_empty() {
            let list: Vec<String> = failures
                .iter()
                .map(|(name, why)| format!("{name}: {why}"))
                .collect();
            crate::diag_log::log("join_resources_failed", &list.join("; "));
        }
        crate::overlay_d3d12::notify_loading_failures(failures.clone());
        rt.join_failures_shown = failures;
    }

    if rt.join_last_step != Some(step) {
        match step {
            JoinStep::ResourceList | JoinStep::Downloading | JoinStep::ResourcesFailed => {
                crate::overlay_d3d12::notify_loading_stage(LoadingStage::SyncingResources);
            }
            JoinStep::LoadingWorld => {
                crate::overlay_d3d12::notify_loading_stage(LoadingStage::LoadingWorld);
            }
            JoinStep::Enter => {}
        }
        crate::diag_log::log(
            "join_step",
            &format!("{step:?} total={total} syncing={syncing} downloaded={downloaded}"),
        );
        rt.join_last_step = Some(step);
    }
    if matches!(step, JoinStep::Downloading | JoinStep::ResourcesFailed) {
        let bytes_per_sec = rt.join.meter.bytes_per_sec();
        let stalled_secs = rt.join.meter.stalled_for(now).as_secs();
        crate::overlay_d3d12::notify_loading_download(live.map(|p| LoadingDownload {
            files_done: p.files_done,
            files_total: p.files_total,
            bytes_done: p.bytes_done,
            bytes_total: p.bytes_total,
            current: p.current,
            current_bytes: p.current_bytes,
            bytes_per_sec,
            stalled_secs,
        }));
    }
    step == JoinStep::Enter
}

/// Hands the session's native blips to the next script tick, which removes them from the
/// engine. Disconnects run on the overlay, network-poll or caller thread, where calling into the
/// blip pool could race the game's own use of it.
fn release_native_blips_on_game_thread(rt: &mut AsiRuntime) {
    if rt.title.is_none() {
        rt.script_to_native_blips.clear();
        mp_blip_allowlist_clear();
        return;
    }
    rt.native_blips_to_release
        .extend(rt.script_to_native_blips.drain().map(|(_, native)| native));
}

/// Script-tick side of [`release_native_blips_on_game_thread`]. Runs paused or not, so blips
/// do not linger on the pause map while the player picks another server.
fn release_pending_native_blips(rt: &mut AsiRuntime, title: &DiscoveredTitle) {
    if rt.native_blips_to_release.is_empty() {
        return;
    }
    for native_handle in std::mem::take(&mut rt.native_blips_to_release) {
        mp_blip_allowlist_remove(native_handle);
        // SAFETY: called from the main script tick with the attached `title`.
        let _ =
            unsafe { engine_remove_native_blip(title.base, &title.world_3d_sync, native_handle) };
    }
    if rt.script_to_native_blips.is_empty() {
        mp_blip_allowlist_clear();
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
    release_pending_native_blips(&mut rt, &title);

    poll_transport_and_events(&mut rt);
    // A disconnect seen by this poll is released on this same game-thread tick.
    release_pending_native_blips(&mut rt, &title);
    sync_voice_channel_from_bags(&mut rt);

    let now = Instant::now();
    rt.frame_times.tick(now);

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
        crate::pause_ui::sweep_from_tick();
        rt.frame_times.break_interval();
        return;
    }

    // Safely read LOCAL_PLAYER (untagged) and verify `in_play` (not on loading/frontend/pause UI
    // + present in `PED_POOL`). When Save-Free Boot has reached `Ready`, enter `world_ready`
    // immediately; otherwise wait `WORLD_READY_SETTLE` (5 s) as safe fallback.
    let frontend_or_paused = is_frontend_or_paused(title.base, &title.extended_sync);
    // The overlay also steps aside while the pause menu, map or settings are open: in MP the
    // game keeps running under them, so its own pause flags stay off.
    let pause_menu_visible = crate::pause_ui::pause_menu_visible(title.base);
    crate::overlay_d3d12::set_game_paused(frontend_or_paused || pause_menu_visible);
    if pause_menu_visible {
        crate::pause_ui::sweep_from_tick();
    }
    let local_ped = read_u64_safe(title.base + title.resolved.local_player)
        .map(untag_ptr)
        .unwrap_or(0);
    let ped_pool_global = title.base + title.resolved.ped_pool;
    let in_play = !frontend_or_paused
        && local_ped != 0
        && compute_local_ped_slot(ped_pool_global, local_ped).is_some();
    LOCAL_PED_FOR_FIRE.store(if in_play { local_ped } else { 0 }, Ordering::Relaxed);
    let savefree_ready = rt
        .boot_machine
        .as_ref()
        .is_some_and(SaveFreeBootMachine::is_ready);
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
            if rt.transport.status() == ConnectionStatus::Connected {
                crate::boot_guard::mark(crate::boot_guard::Stage::InWorld);
            }
            let _ = rt.world_ready_since.get_or_insert(now);
            crate::diag_log::log(
                "world_ready",
                &format!(
                    "local_ped_active=true occupied_peds={occ} savefree_ready={savefree_ready} ui_flags={}",
                    title.extended_sync.ui_frontend_active.is_some()
                ),
            );
            BLOCK_STORY_SCRIPTS.store(rt.config.switches.disable_story_missions, Ordering::Relaxed);
            crate::pause_ui::sync_switches(true, &rt.config.switches);
            crate::story_purge::sync_switches(true, &rt.config.switches);
        }
    } else if rt
        .world_ready_since
        .is_some_and(|since| now.saturating_duration_since(since) >= Duration::from_secs(20))
    {
        crate::story_purge::enable_anim_scene_purge();
    }
    if rt.world_ready && in_play {
        // SAFETY: main thread, inside the script tick; off unless AMERICASM_HUD_SCRIPT is set.
        unsafe { crate::hud_script_probe::tick(title.base, &title.combat_veh_sync, now) };
    }

    // Custom content: mount each resource's stream folder and register its files with the
    // engine streamer, here on the main thread once the engine's own content is mounted.
    if rt.world_ready {
        process_engine_stream(&mut rt, &title);
    }
    // No idle cinematic zoom: it cut to a blurred close-up after about 75 s without input, in the
    // Creator and in the world. Zero the gameplay camera's no-input timer every frame.
    if rt.world_ready
        && let Some(rva) = title.combat_veh_sync.g_gameplay_camera_director
        && let Some(dir) = read_u64_safe(title.base + rva).map(|p| p as usize)
        && dir != 0
        && is_writable_range(dir + GAMEPLAY_DIR_IDLE_MS_OFF, 4)
    {
        // SAFETY: the live camera director; the u32 was checked writable just above.
        unsafe { ((dir + GAMEPLAY_DIR_IDLE_MS_OFF) as *mut u32).write_unaligned(0) };
    }
    // The server's `[characters]` rules for the Creator's character list.
    if crate::overlay_d3d12::is_creator_open()
        && let Some(americasm_proto::state_bag::BagValue::Str(rules)) =
            rt.transport.state_bags().get(
                americasm_proto::state_bag::BagTarget::Global,
                americasm_proto::ped_catalog::CHARACTER_RULES_BAG_KEY,
            )
    {
        let (game, locked) = americasm_proto::ped_catalog::decode_character_rules(rules);
        crate::overlay_d3d12::set_creator_character_rules(game, locked);
    }
    // Server-owner police switches: scanner chatter (police_chatter, off by default) and the
    // wanted level (nable_wanted_police). Without them the singleplayer police arrest players.
    if rt.world_ready && in_play {
        let bag = |key: &str| match rt
            .transport
            .state_bags()
            .get(americasm_proto::state_bag::BagTarget::Global, key)
        {
            Some(americasm_proto::state_bag::BagValue::Str(s)) => Some(s.clone()),
            Some(americasm_proto::state_bag::BagValue::Bool(b)) => Some(b.to_string()),
            _ => None,
        };
        let chatter_on = crate::police_quiet::convar_on(bag("__convar:police_chatter").as_deref());
        let wanted_on =
            crate::police_quiet::convar_on(bag("__convar:world_enable_wanted_police").as_deref());
        let minimap_dynamic =
            crate::police_quiet::convar_on(bag("__convar:minimap_dynamic").as_deref());
        let hide_story_hud = rt.config.switches.disable_sp_story_hud;
        let calls = rt.police_quiet.step(chatter_on, wanted_on, now);
        if calls != crate::police_quiet::PoliceCalls::default() {
            unsafe {
                crate::police_quiet::apply(title.base, &title.combat_veh_sync, local_ped, calls)
            };
        }
        // Minimap always on (the game's "dynamic" setting keeps it hidden on foot in MP), unless
        // the server owner keeps the game's own choice with `minimap_dynamic`.
        if !minimap_dynamic
            && rt.minimap_force.due(now)
            && let Some(old) =
                unsafe { crate::minimap::force_on(title.base, &title.combat_veh_sync) }
        {
            crate::diag_log::log("minimap_forced_on", &format!("old_setting={old}"));
        }
        // The weapon wheel's reveal shows the story wallet and stat bars: keep those parts hidden.
        if hide_story_hud && rt.hud_parts_hide.due(now) {
            let mask = crate::hud_parts::mask();
            let wrote =
                unsafe { crate::hud_parts::apply(title.base, &title.combat_veh_sync, mask) };
            if wrote > 0 {
                crate::diag_log::log(
                    "hud_parts_hidden",
                    &format!("mask={mask:#018x} wrote={wrote}"),
                );
            }
            if let Some((id, def, rules)) =
                unsafe { crate::hud_parts::apply_force_show(title.base, &title.combat_veh_sync) }
            {
                crate::diag_log::log(
                    "hud_part_forced",
                    &format!("part={id} own_default={def} own_rules={rules}"),
                );
            }
        }
        // Mouse sensitivity follows the game's own Look/Aim Sensitivity sliders.
        if let Some(s) = unsafe { crate::mouse_sens::tick(title.base, &title.combat_veh_sync) } {
            let m = crate::mouse_sens::multipliers();
            crate::diag_log::log(
                "mouse_sens",
                &format!("sliders={s:?} look={:?} aim={:?}", m.look, m.aim),
            );
        }
    }

    // A ped fresh from a model swap that starts at its dead line reads as dead: give it the
    // player's health (a downed player's held-down health) before anything reads its state.
    if let Some(until) = rt.local_swap_health_until {
        if now >= until {
            rt.local_swap_health_until = None;
        } else if in_play
            && unsafe { engine_is_ped_dead_or_fatal(title.base, &title.combat_veh_sync, local_ped) }
        {
            let server_hp = if rt.local_downed {
                0.0
            } else if rt.local_health_server.is_finite() && rt.local_health_server >= 1.0 {
                rt.local_health_server.min(SERVER_FULL_HEALTH)
            } else {
                SERVER_FULL_HEALTH
            };
            let written = unsafe {
                engine_set_ped_health(
                    title.base,
                    &title.combat_veh_sync,
                    local_ped,
                    server_hp,
                    rt.local_downed,
                )
            };
            if !rt.local_downed {
                rt.health_ref = Some(crate::world_sync::HealthRef::new(server_hp, now));
            }
            rt.dead_threshold_at = None;
            let still_dead = unsafe {
                engine_is_ped_dead_or_fatal(title.base, &title.combat_veh_sync, local_ped)
            };
            crate::diag_log::log(
                "local_swap_health",
                &format!(
                    "health={server_hp:.1} downed={} written={written} still_dead={still_dead}",
                    rt.local_downed
                ),
            );
        }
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
    if in_play
        && rt
            .dead_threshold_at
            .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(250))
    {
        // Full health back to 100 (dead line 80) whenever the player's stat callback set it to
        // its dead line, which left no health to lose: a car brushing past killed.
        // The component is asked for on every check: one call on the first tick in play did not
        // make one (12:07Z, 12:40Z), and the engine's own first damage makes it with no health
        // above the dead line, so that damage kills.
        let create = true;
        if rt.health_max_ped != local_ped {
            rt.health_max_ped = local_ped;
            rt.health_max_tries = HEALTH_MAX_FIX_TRIES;
        }
        if !rt.local_downed
            && !rt.local_engine_dead
            && rt.health_max_tries > 0
            && let Some(fix) = unsafe {
                crate::world_sync::engine_fix_ped_health_max(
                    title.base,
                    &title.combat_veh_sync,
                    local_ped,
                    create,
                )
            }
        {
            let fixed = fix
                .after
                .is_some_and(|m| (m - crate::world_sync::PLAYER_FULL_HEALTH).abs() <= 0.01);
            if !fixed {
                rt.health_max_tries -= 1;
            }
            let server_hp = rt.health_ref.as_ref().map_or(100.0, |r| r.server);
            if !fix.linked {
                // The refill made the engine's health full: the server's health goes back on.
                unsafe {
                    engine_set_ped_health(
                        title.base,
                        &title.combat_veh_sync,
                        local_ped,
                        server_hp,
                        false,
                    );
                }
                rt.health_ref = Some(crate::world_sync::HealthRef::new(server_hp, now));
            }
            let dead_line = unsafe {
                crate::world_sync::engine_read_ped_dead_threshold(
                    title.base,
                    &title.combat_veh_sync,
                    local_ped,
                )
            };
            crate::diag_log::log(
                "health_max_fix",
                &format!(
                    "old_max={:.1} after={:?} dead_line={dead_line:.1} fixed={fixed} \
                     linked={} health={server_hp:.1} created={create} tries_left={}",
                    fix.old_max, fix.after, fix.linked, rt.health_max_tries
                ),
            );
        }
        rt.dead_threshold = unsafe {
            crate::world_sync::engine_read_ped_dead_threshold(
                title.base,
                &title.combat_veh_sync,
                local_ped,
            )
        };
        let pools_max = unsafe {
            crate::world_sync::engine_read_ped_max_health(
                title.base,
                &title.combat_veh_sync,
                local_ped,
            )
        };
        // With no health above the dead line any engine damage kills: a 1-point fall at the
        // respawn spot killed 2 s after a respawn (12:22Z). Until the full health can be fixed,
        // the engine may not damage the player; the server's health (guns, fists) still works.
        // No component yet counts too: the engine's first damage would make it with no band.
        let band_zero =
            pools_max.is_some_and(|m| crate::world_sync::health_band_is_zero(m, rt.dead_threshold));
        let no_component = pools_max.is_none()
            && title.combat_veh_sync.ped_health_pools_get.is_some()
            && title.combat_veh_sync.health_pool_set_multiplier.is_some();
        // Nothing can hurt the player in the Creator: a classic body there lost health on the
        // roof and died, and its death respawned it out of the Creator (19:12Z).
        let in_creator = crate::overlay_d3d12::is_creator_open();
        let guard =
            (band_zero || no_component || in_creator) && !rt.local_downed && !rt.local_engine_dead;
        if guard != (rt.band_guard_ped == local_ped)
            && unsafe {
                crate::world_sync::engine_set_ped_invincible(
                    title.base,
                    &title.combat_veh_sync,
                    local_ped,
                    guard,
                )
            }
        {
            rt.band_guard_ped = if guard { local_ped } else { 0 };
            crate::diag_log::log(
                "health_band_guard",
                &format!(
                    "on={guard} max={:?} dead_line={:.1} creator={in_creator}",
                    pools_max, rt.dead_threshold
                ),
            );
        }
        if let Some(max) = pools_max {
            rt.max_health = max;
        } else if title.combat_veh_sync.ped_health_pools_get.is_none() {
            // Health scale unknown: the old mapping (an alive band of zero selects it).
            rt.max_health = rt.dead_threshold;
        } else if !rt.local_downed && rt.local_health > rt.dead_threshold {
            // No health component yet: never damaged or set, so what it reads is full.
            rt.max_health = rt.local_health;
        }
        rt.local_armor = read_u32_safe(local_ped + ENTITY_HANDLE_OFF).and_then(|h| unsafe {
            crate::world_sync::engine_read_ped_armor(title.base, &title.combat_veh_sync, h)
        });
        rt.dead_threshold_at = Some(now);
    }
    // Server health is the engine's alive band (above the dead line, up to full) on 0..=100,
    // counted from our last write in case the engine does not read back exactly what we wrote.
    let engine_hp = crate::world_sync::EngineHealthScale {
        dead_threshold: rt.dead_threshold,
        max: rt.max_health,
    }
    .to_server(rt.local_health);
    let health_ref = rt
        .health_ref
        .get_or_insert_with(|| crate::world_sync::HealthRef::new(SERVER_FULL_HEALTH, now));
    health_ref.capture(engine_hp, now);
    let ref_health = health_ref.server_health(engine_hp, SERVER_FULL_HEALTH);
    rt.local_health_server = if rt.local_downed { 0.0 } else { ref_health };
    // Own health to the server: damage it never saw (falls, crashes, NPCs). On change at most
    // four times a second, and every 5 s regardless.
    if in_play
        && rt.world_ready
        && !rt.local_downed
        && rt.env_death_at.is_none()
        && rt.pending_local_health.is_none()
        && rt.health_ref.as_ref().is_some_and(|r| r.captured())
        && rt
            .negotiated_lmp3_caps
            .contains(Lmp3Capabilities::COMBAT_SYNC)
        && rt.transport.status() == ConnectionStatus::Connected
    {
        let hp = rt.local_health_server;
        let armor = rt.local_armor;
        let due = rt.last_vitals_sent.is_none_or(|(at, sent)| {
            let since = now.saturating_duration_since(at);
            (since >= Duration::from_millis(250) && (hp - sent).abs() >= 1.0)
                || since >= Duration::from_secs(5)
        });
        if due {
            let payload = Vitals { health: hp, armor }.encode();
            let _ = rt.transport.send_net_event(EVENT_VITALS, &payload);
            if rt
                .last_vitals_sent
                .is_none_or(|(_, sent)| (hp - sent).abs() >= 1.0)
            {
                crate::diag_log::log(
                    "vitals_sent",
                    &format!(
                        "health={hp:.1} engine={engine_hp:.1} ref={:?} thresh={:.1} max={:.1} raw={:.1}",
                        rt.health_ref, rt.dead_threshold, rt.max_health, rt.local_health
                    ),
                );
            }
            rt.last_vitals_sent = Some((now, hp));
        }
    }
    // Which seat the game puts us in, and what the car's seat list holds (the other players
    // see the seat we send).
    let seat_key = local_veh_ptr.zip(local_state.as_ref().map(|s| s.seat_idx));
    if seat_key != rt.last_seat_log {
        rt.last_seat_log = seat_key;
        if let Some((veh, seat)) = seat_key {
            let entries = unsafe {
                crate::world_sync::debug_vehicle_seat_entries(
                    title.base,
                    &title.combat_veh_sync,
                    veh,
                )
            };
            let listed = entries.map_or_else(
                || "unreadable".to_owned(),
                |e| {
                    e.iter()
                        .enumerate()
                        .filter(|&(_, &v)| v & 0x1_FFFF != 0x1_FFFF)
                        .map(|(i, v)| format!("{i}:{v:05x}"))
                        .collect::<Vec<_>>()
                        .join(",")
                },
            );
            crate::diag_log::log(
                "local_seat",
                &format!(
                    "veh_h=0x{:08x} seat={seat} ped_h=0x{:08x} entries=[{listed}]",
                    read_u32_safe(veh + crate::world_sync::ENTITY_HANDLE_OFF).unwrap_or(0),
                    read_u32_safe(local_ped + crate::world_sync::ENTITY_HANDLE_OFF).unwrap_or(0),
                ),
            );
        }
    }
    // Another player holds the seat the game just put us in: pressing F at a car someone drives
    // makes the game pull their character out on this screen, while the server keeps them in
    // the seat and rejects ours. Move over to a free seat (or out) so both screens agree.
    let held_seat = local_veh_ptr
        .zip(local_state.as_ref().map(|s| s.seat_idx))
        .filter(|&(_, seat)| in_play && rt.world_ready && seat >= 0)
        .and_then(|(veh, seat)| {
            let nid = rt.world_sync.net_id_for_veh_ptr(veh)?;
            let local_pid = rt.transport.local_player_id().unwrap_or(PlayerId::NONE);
            let held: Vec<i8> = rt
                .transport
                .remote_players()
                .iter()
                .filter(|&(&pid, _)| pid != local_pid)
                .filter_map(|(_, rp)| rp.latest_state())
                .filter(|s| s.veh_net_id == nid && s.seat_idx >= 0)
                .map(|s| s.seat_idx)
                .collect();
            held.contains(&seat).then_some((veh, seat, held))
        });
    if let Some((veh, seat, held)) = held_seat {
        let mut y = match rt.seat_yield {
            Some(y) if y.veh == veh && y.seat == seat => y,
            _ => LocalSeatYield {
                veh,
                seat,
                attempt: 0,
                next_at: now + SEAT_YIELD_AFTER,
                gave_up: false,
            },
        };
        if !y.gave_up && now >= y.next_at {
            let entries = unsafe {
                crate::world_sync::debug_vehicle_seat_entries(
                    title.base,
                    &title.combat_veh_sync,
                    veh,
                )
            };
            let occupied: Vec<bool> = entries.map_or_else(Vec::new, |e| {
                e.iter().map(|&v| v & 0x1_FFFF != 0x1_FFFF).collect()
            });
            let target = if y.attempt < SEAT_YIELD_MAX_ATTEMPTS {
                crate::world_sync::local_seat_yield_target(&held, &occupied, y.attempt)
            } else {
                None
            };
            if let Some(to) = target {
                let ok = unsafe {
                    crate::world_sync::engine_warp_ped_into_vehicle_seat(
                        title.base,
                        &title.combat_veh_sync,
                        local_ped,
                        veh,
                        to,
                    )
                };
                if ok {
                    rt.world_sync.note_local_seat_warp(local_ped, veh, now);
                }
                crate::diag_log::log(
                    "local_seat_yield",
                    &format!(
                        "from={seat} to={to} attempt={} ok={ok} held={held:?}",
                        y.attempt
                    ),
                );
                y.attempt += 1;
                y.next_at = now + SEAT_YIELD_RETRY;
            } else {
                let outcome = unsafe {
                    rt.world_sync.unseat_local_ped(
                        title.base,
                        &title.extended_sync,
                        &title.combat_veh_sync,
                        local_ped,
                        veh,
                        now,
                    )
                };
                crate::diag_log::log(
                    "local_seat_yield",
                    &format!(
                        "from={seat} to=out attempt={} outcome={} held={held:?}",
                        y.attempt,
                        outcome.as_str()
                    ),
                );
                y.gave_up = true;
            }
        }
        rt.seat_yield = Some(y);
    } else {
        rt.seat_yield = None;
    }
    // A ped that is still engine-dead right after a server respawn will not come back (seen
    // after being teleported into a car): each respawn ended in a new death. Recreate the
    // player ped instead and put the new one on the respawn spot.
    if let Some((at, pos, heading)) = rt.death_loop_fix
        && now.saturating_duration_since(at) >= DEATH_LOOP_FIX_TIMEOUT
    {
        rt.death_loop_fix = None;
        crate::diag_log::log(
            "death_loop_fix",
            &format!(
                "timed out pos=[{:.1},{:.1},{:.1}] hdg={heading:.2}",
                pos[0], pos[1], pos[2]
            ),
        );
    }
    if rt.world_ready
        && rt.death_loop_fix.is_none()
        && let Some((at, pos, heading)) = rt.last_respawn_exec
        && now.saturating_duration_since(at) < DEATH_LOOP_WINDOW
        && let Some(ref lp) = local_state
        && (lp.flags & player_flags::DEAD) != 0
        && (lp.flags & player_flags::IN_VEHICLE) == 0
        && lp.ped_model != 0
    {
        rt.last_respawn_exec = None;
        rt.world_sync.queue_local_model_swap(lp.ped_model);
        rt.death_loop_fix = Some((now, pos, heading));
        crate::diag_log::log(
            "death_loop_fix",
            &format!(
                "dead {}ms after respawn: recreating ped model=0x{:016x}",
                now.saturating_duration_since(at).as_millis(),
                lp.ped_model
            ),
        );
    }
    // A death in the Creator stays local: the server's respawn would take the player out of it.
    // The ped is made again from its model, which gives it full health.
    let in_creator = crate::overlay_d3d12::is_creator_open();
    if in_creator
        && rt.world_ready
        && !rt.local_downed
        && rt.death_loop_fix.is_none()
        && let Some(ref lp) = local_state
        && (lp.flags & player_flags::DEAD) != 0
        && lp.ped_model != 0
    {
        rt.world_sync.queue_local_model_swap(lp.ped_model);
        rt.death_loop_fix = Some((now, lp.pos, lp.heading));
        crate::diag_log::log(
            "creator_death_fix",
            &format!("recreating ped model=0x{:016x}", lp.ped_model),
        );
    }
    // Environmental death (fall, crash, NPC): the engine reports the ped dead while no server
    // kill put us in the downed state. Report it once so the server's death-respawn flow runs,
    // and hold the ped downed instead of letting the singleplayer flow revive it on the spot.
    if rt.world_ready
        && !in_creator
        && !rt.local_downed
        && rt.death_loop_fix.is_none()
        && rt.local_swap_health_until.is_none_or(|until| now >= until)
        && rt.transport.status() == ConnectionStatus::Connected
        && let Some(ref lp) = local_state
        && (lp.flags & player_flags::DEAD) != 0
        && let Some(local_pid) = rt.transport.local_player_id()
    {
        let _ = rt.transport.send_player_died(&PlayerDied {
            player_id: local_pid,
            killer_id: None,
            weapon_hash: 0,
            pos: lp.pos,
        });
        // Engine health at the moment of death tells a real death (at or below the threshold)
        // from a dead flag read while the health is still fine.
        let hp_at_death = rt.local_health;
        let dead_threshold = unsafe {
            crate::world_sync::engine_read_ped_dead_threshold(
                title.base,
                &title.combat_veh_sync,
                local_ped,
            )
        };
        rt.local_downed = true;
        rt.local_health = 0.0;
        rt.pending_local_health = Some((0.0, true));
        rt.env_death_at = Some(now);
        crate::diag_log::log(
            "local_player_died_env",
            &format!(
                "pos=[{:.1},{:.1},{:.1}] hp={hp_at_death:.1} dead_threshold={dead_threshold:.1} in_vehicle={}",
                lp.pos[0],
                lp.pos[1],
                lp.pos[2],
                (lp.flags & player_flags::IN_VEHICLE) != 0
            ),
        );
    }
    if let Some(died_at) = rt.env_death_at {
        let server_downed = rt.transport.local_player_id().is_some_and(|pid| {
            matches!(
                rt.transport
                    .state_bags()
                    .get(BagTarget::Player(pid), "player:downed"),
                Some(BagValue::Bool(true))
            )
        });
        if !rt.local_downed || server_downed {
            // A server respawn/revive cleared it, or the death-respawn resource owns it now.
            rt.env_death_at = None;
        } else if now.saturating_duration_since(died_at) >= Duration::from_secs(8) {
            // No server resource took the death over: let the game's own respawn run.
            rt.env_death_at = None;
            rt.local_downed = false;
            rt.local_health = 100.0;
            rt.pending_local_health = Some((100.0, false));
            crate::diag_log::log(
                "local_env_death_released",
                "no server downed state after 8s",
            );
        }
    }

    // Execute queued authoritative server spawn, teleport, health, downed/revive, and weapon directives!
    if rt.world_ready && in_play {
        // The game itself killed the ped (a car, a fall): its own death runs on the body until the
        // server respawns or revives us. Raising the health of that body and ragdolling it while
        // the engine's death ran crashed the game twice (03:35Z, 11:48Z: the ped's physics list
        // was reset while a worker purged it).
        if !rt.local_downed {
            rt.local_engine_dead = false;
            rt.engine_dead_since = None;
            rt.engine_death_revives = 0;
            rt.engine_alive_since = None;
            rt.downed_walk_since = None;
        }
        if let Some((_, true)) = rt.pending_local_health
            && (rt.local_engine_dead
                || unsafe {
                    engine_is_ped_dead_or_fatal(title.base, &title.combat_veh_sync, local_ped)
                })
        {
            rt.pending_local_health = None;
            if !rt.local_engine_dead {
                rt.local_engine_dead = true;
                rt.engine_dead_since = Some(now);
                crate::diag_log::log("local_engine_dead", "downed body left to the engine");
            }
        }
        if let Some((hp, downed)) = rt.pending_local_health.take() {
            if !downed {
                rt.local_engine_dead = false;
            }
            unsafe {
                let _ =
                    engine_set_ped_downed(title.base, &title.combat_veh_sync, local_ped, downed);
                // That set or cleared the engine's invincibility: the band guard is set again.
                rt.band_guard_ped = 0;
                if !downed
                    && (rt.downed_frozen_ped != 0
                        || engine_is_ped_dead_or_fatal(
                            title.base,
                            &title.combat_veh_sync,
                            local_ped,
                        ))
                {
                    let _ = crate::world_sync::engine_revive_ped(
                        title.base,
                        &title.extended_sync,
                        &title.combat_veh_sync,
                        local_ped,
                    );
                }
                let _ = engine_set_ped_health(
                    title.base,
                    &title.combat_veh_sync,
                    local_ped,
                    hp,
                    downed,
                );
            }
            rt.health_ref = Some(crate::world_sync::HealthRef::new(hp, now));
            // The write can create the health component, which moves the threshold and the
            // full health: read both again before the write settles.
            rt.dead_threshold_at = None;
        }
        // Keep a downed player lying on the floor until the server revives or respawns them.
        // The engine never lets the local player's health drop below its dead threshold (it
        // stays at threshold + epsilon), so the ped stays alive and is held down by a ragdoll
        // that is renewed before it can settle and get up. Without the ragdoll signature it
        // falls back to freezing the ped where it went down.
        if rt.local_downed
            && !rt.local_engine_dead
            && unsafe { engine_is_ped_dead_or_fatal(title.base, &title.combat_veh_sync, local_ped) }
        {
            // Died in the engine while held downed (with no health above the dead line, the
            // downed health is the dead line): leave the body to the engine from here on.
            rt.local_engine_dead = true;
            rt.engine_dead_since = Some(now);
            let (hp, thresh) = unsafe {
                (
                    engine_read_ped_health(title.base, &title.combat_veh_sync, local_ped),
                    crate::world_sync::engine_read_ped_dead_threshold(
                        title.base,
                        &title.combat_veh_sync,
                        local_ped,
                    ),
                )
            };
            crate::diag_log::log(
                "local_engine_dead",
                &format!(
                    "died while downed; hold stopped hp={hp:?} thresh={thresh:.1} revives={}",
                    rt.engine_death_revives
                ),
            );
        }
        // The game's own death has played on the body (a car, a fall) and it lies where it fell:
        // bring it back there the engine's way and hold it downed like a server kill, so the
        // player stays on the floor until the respawn (12:49Z: straight to the hospital with no
        // death to see). Not sooner: touching the body while the engine's death ran crashed the
        // game twice (03:35Z, 11:48Z).
        if rt.local_downed
            && rt.local_engine_dead
            && rt.engine_death_revives < ENGINE_DEATH_MAX_REVIVES
            && rt
                .engine_dead_since
                .is_some_and(|t| now.saturating_duration_since(t) >= ENGINE_DEATH_SETTLE)
        {
            rt.engine_death_revives += 1;
            rt.engine_dead_since = None;
            let revived = unsafe {
                crate::world_sync::engine_revive_ped(
                    title.base,
                    &title.extended_sync,
                    &title.combat_veh_sync,
                    local_ped,
                )
            };
            // Downed on the ground beside the car, not slumped in its seat.
            let unseat = match local_veh_ptr {
                Some(veh) if revived => unsafe {
                    rt.world_sync.unseat_local_ped(
                        title.base,
                        &title.extended_sync,
                        &title.combat_veh_sync,
                        local_ped,
                        veh,
                        now,
                    )
                },
                _ => crate::world_sync::UnseatOutcome::OnFoot,
            };
            if revived {
                unsafe {
                    let _ =
                        engine_set_ped_downed(title.base, &title.combat_veh_sync, local_ped, true);
                    let _ = engine_set_ped_health(
                        title.base,
                        &title.combat_veh_sync,
                        local_ped,
                        0.0,
                        true,
                    );
                }
                rt.band_guard_ped = 0;
                rt.local_engine_dead = false;
                rt.downed_ragdoll_at = None;
                rt.health_ref = Some(crate::world_sync::HealthRef::new(0.0, now));
                rt.dead_threshold_at = None;
            }
            crate::diag_log::log(
                "engine_death_downed",
                &format!(
                    "revived={revived} unseat={} n={}",
                    unseat.as_str(),
                    rt.engine_death_revives
                ),
            );
        }
        // The game brought the engine-dead downed body back by itself: in 1.2.0 the player then
        // walked and shot while the server still had them downed (13:38:37Z, after the third
        // revive). Once it has stayed alive for a moment, hold it down again like a server kill.
        if rt.local_downed && rt.local_engine_dead {
            let dead_now = unsafe {
                engine_is_ped_dead_or_fatal(title.base, &title.combat_veh_sync, local_ped)
            };
            if dead_now {
                rt.engine_alive_since = None;
            } else {
                let since = *rt.engine_alive_since.get_or_insert(now);
                if now.saturating_duration_since(since) >= ENGINE_SELF_REVIVE_CONFIRM {
                    rt.engine_alive_since = None;
                    unsafe {
                        let _ = engine_set_ped_downed(
                            title.base,
                            &title.combat_veh_sync,
                            local_ped,
                            true,
                        );
                        let _ = engine_set_ped_health(
                            title.base,
                            &title.combat_veh_sync,
                            local_ped,
                            0.0,
                            true,
                        );
                    }
                    rt.band_guard_ped = 0;
                    rt.local_engine_dead = false;
                    rt.engine_dead_since = None;
                    rt.downed_ragdoll_at = None;
                    rt.downed_walk_since = None;
                    rt.health_ref = Some(crate::world_sync::HealthRef::new(0.0, now));
                    rt.dead_threshold_at = None;
                    crate::diag_log::log(
                        "engine_self_revive_downed",
                        &format!("held down again revives={}", rt.engine_death_revives),
                    );
                }
            }
        }
        if rt.local_downed
            && rt
                .downed_watch_at
                .is_none_or(|at| now.saturating_duration_since(at) >= DOWNED_WATCH_EVERY)
            && let Some(ref lp) = local_state
        {
            rt.downed_watch_at = Some(now);
            let (hp, thresh, dead) = unsafe {
                (
                    engine_read_ped_health(title.base, &title.combat_veh_sync, local_ped),
                    crate::world_sync::engine_read_ped_dead_threshold(
                        title.base,
                        &title.combat_veh_sync,
                        local_ped,
                    ),
                    engine_is_ped_dead_or_fatal(title.base, &title.combat_veh_sync, local_ped),
                )
            };
            crate::diag_log::log(
                "downed_watch",
                &format!(
                    "hp={hp:?} thresh={thresh:.1} engine_dead={dead} left_to_engine={} \
                     ragdoll={} frozen={} speed={:.2} pos=[{:.1},{:.1},{:.1}]",
                    rt.local_engine_dead,
                    rt.downed_ragdoll_at.is_some(),
                    rt.downed_anchor.is_some(),
                    lp.vel[0].hypot(lp.vel[1]),
                    lp.pos[0],
                    lp.pos[1],
                    lp.pos[2]
                ),
            );
        }
        // Up and walking while held down: the ragdoll did not take on this body. Freeze it where
        // it is instead, so a downed player can never play on.
        if rt.local_downed
            && !rt.local_engine_dead
            && rt.downed_anchor.is_none()
            && let Some(ref lp) = local_state
        {
            let walking = lp.seat_idx < 0 && lp.vel[0].hypot(lp.vel[1]) > DOWNED_WALK_SPEED;
            if !walking {
                rt.downed_walk_since = None;
            } else if now.saturating_duration_since(*rt.downed_walk_since.get_or_insert(now))
                >= DOWNED_WALK_GRACE
            {
                rt.downed_walk_since = None;
                let _ =
                    unsafe { StandaloneWorldSync::set_local_ped_frozen(title, local_ped, true) };
                rt.downed_frozen_ped = local_ped;
                rt.downed_anchor = Some((lp.pos, lp.heading));
                rt.downed_ragdoll_at = None;
                crate::diag_log::log(
                    "downed_walk_frozen",
                    &format!("pos=[{:.1},{:.1},{:.1}]", lp.pos[0], lp.pos[1], lp.pos[2]),
                );
            }
        }
        if rt.local_downed
            && !rt.local_engine_dead
            && let Some(ref lp) = local_state
        {
            let renew = rt
                .downed_ragdoll_at
                .is_none_or(|at| now.saturating_duration_since(at) >= DOWNED_RAGDOLL_RENEW);
            let ragdolled = renew
                && read_u32_safe(local_ped + ENTITY_HANDLE_OFF).is_some_and(|h| unsafe {
                    crate::world_sync::engine_request_ped_ragdoll(
                        title.base,
                        &title.combat_veh_sync,
                        h,
                        DOWNED_RAGDOLL_MIN_MS,
                        -1,
                        0,
                    )
                });
            if ragdolled {
                rt.downed_ragdoll_at = Some(now);
                rt.downed_frozen_ped = local_ped;
            } else if rt.downed_ragdoll_at.is_none() {
                if rt.downed_frozen_ped != local_ped {
                    let _ = unsafe {
                        StandaloneWorldSync::set_local_ped_frozen(title, local_ped, true)
                    };
                    rt.downed_frozen_ped = local_ped;
                    rt.downed_anchor = Some((lp.pos, lp.heading));
                }
                StandaloneWorldSync::zero_local_ped_velocity(title, local_ped);
                if let Some((anchor, heading)) = rt.downed_anchor {
                    let dx = lp.pos[0] - anchor[0];
                    let dy = lp.pos[1] - anchor[1];
                    if dx * dx + dy * dy > 0.04 {
                        let _ = unsafe {
                            StandaloneWorldSync::teleport_local_ped(
                                title, local_ped, anchor, heading,
                            )
                        };
                    }
                }
            }
        } else if !rt.local_downed && rt.downed_frozen_ped != 0 {
            rt.local_engine_dead = false;
            if rt.downed_anchor.is_some() {
                let _ =
                    unsafe { StandaloneWorldSync::set_local_ped_frozen(title, local_ped, false) };
            }
            rt.downed_frozen_ped = 0;
            rt.downed_anchor = None;
            rt.downed_ragdoll_at = None;
        }
        // Head-size tuning (AMERICASM_HEAD_SCALE_FILE): hold the file's value on the local base.
        if let Some(ref lp) = local_state
            && crate::metaped_wardrobe::is_player_base_model(lp.ped_model)
        {
            crate::metaped_wardrobe::tick_head_scale_tuning(
                title.base,
                &title.world_3d_sync.metaped_wardrobe,
                local_ped,
                now,
            );
        }
        // Jason (male) / Lucia (female) movement for the local MP ped. Idempotent; re-applied after
        // every model swap or respawn, which recreates the component with no override.
        if let Some(ref lp) = local_state
            && let Some(ped_handle) = read_u32_safe(local_ped + ENTITY_HANDLE_OFF)
        {
            let ext = &title.extended_sync;
            let group = crate::loco_archetype::protagonist_loco_group(matches!(
                crate::metaped_wardrobe::model_gender(lp.ped_model),
                crate::metaped_wardrobe::WardrobeGender::Female
            ));
            let res = unsafe {
                crate::loco_archetype::apply_loco_group_override(
                    title.base,
                    ext.ped_comp_loco_archetype_get,
                    ext.loco_archetype_group_find,
                    ped_handle,
                    local_ped,
                    group,
                )
            };
            // Movement context back to `default` so the gait profile allows run and sprint.
            let csync = &title.combat_veh_sync;
            if unsafe {
                crate::loco_archetype::apply_default_move_context(
                    title.base,
                    csync.ped_get_anim_comp,
                    csync.anim_net_get_hash_param,
                    csync.anim_net_set_hash_param,
                    ped_handle,
                )
            } {
                rt.move_context_resets += 1;
                // The engine puts the walk-only context back every frame; log the first few only.
                if rt.move_context_resets <= 3 {
                    crate::diag_log::log(
                        "local_move_context",
                        &format!("set=default count={}", rt.move_context_resets),
                    );
                }
            }
            if res == crate::loco_archetype::LocoOverrideResult::Applied {
                crate::diag_log::log(
                    "local_loco_group",
                    &format!("model=0x{:016x} group=0x{group:08x}", lp.ped_model),
                );
            }
        }
        // The weapon wheel's list and the item in the hands, a few times a second.
        if rt
            .owned_weapons_read_at
            .is_none_or(|at| now.saturating_duration_since(at) >= OWNED_WEAPONS_READ_EVERY)
            && let Some(handle) = read_u32_safe(local_ped + ENTITY_HANDLE_OFF)
        {
            rt.owned_weapons_read_at = Some(now);
            let (base, cv) = (title.base, &title.combat_veh_sync);
            let granted = &rt.granted_weapons;
            rt.owned_weapons =
                unsafe { crate::world_sync::engine_owned_weapons(base, cv, local_ped) }
                    .into_iter()
                    .filter(|w| crate::world_sync::weapon_allowed(w.hash, granted))
                    .collect();
            let gadget = crate::world_sync::local_gadget();
            rt.held_weapon = if gadget != 0
                && unsafe { crate::world_sync::engine_ped_holds_item(base, cv, handle, gadget) }
                    == Some(true)
            {
                gadget
            } else {
                unsafe { engine_read_ped_weapon_hash(base, cv, handle) }
            };
            // A weapon the body came with (a game character's own loadout), not one the server
            // gave: put it away, so a player starts with empty hands whatever the model.
            if !crate::world_sync::weapon_allowed(rt.held_weapon, &rt.granted_weapons)
                && rt.pending_local_weapon.is_none()
            {
                rt.pending_local_weapon = Some(0);
                if rt.unowned_holstered != rt.held_weapon {
                    rt.unowned_holstered = rt.held_weapon;
                    crate::diag_log::log(
                        "unowned_weapon_holstered",
                        &format!("item=0x{:08x}", rt.held_weapon),
                    );
                }
            }
        }
        if let Some(weapon_hash) = rt.pending_local_weapon.take() {
            let handheld = americasm_proto::game_weapons::is_handheld_item(weapon_hash);
            crate::world_sync::set_local_gadget(if handheld { weapon_hash } else { 0 });
            rt.local_item_try = None;
            if handheld {
                let via = unsafe {
                    crate::world_sync::engine_hold_item(
                        title.base,
                        &title.combat_veh_sync,
                        local_ped,
                        weapon_hash,
                        crate::world_sync::HoldMethod::Draw,
                    )
                };
                crate::diag_log::log(
                    "local_item_hold",
                    &format!("hash=0x{weapon_hash:08x} via={via:?}"),
                );
                rt.local_item_try = Some(crate::world_sync::ItemHoldTry::new(weapon_hash, now));
            } else {
                let ok = unsafe {
                    engine_equip_ped_weapon(
                        title.base,
                        &title.combat_veh_sync,
                        local_ped,
                        weapon_hash,
                    )
                };
                crate::diag_log::log(
                    "local_weapon_equip",
                    &format!("hash=0x{weapon_hash:08x} ok={ok}"),
                );
            }
            if weapon_hash != 0 && !handheld {
                rt.local_weapon_check = Some((weapon_hash, now, false));
            }
        }
        // The give is async: draw the gadget once it is owned, and check that it is held.
        if let Some(t) = rt.local_item_try
            && now >= t.next_at
            && let Some(handle) = read_u32_safe(local_ped + ENTITY_HANDLE_OFF)
        {
            let (base, cv) = (title.base, &title.combat_veh_sync);
            let held =
                unsafe { crate::world_sync::engine_ped_holds_item(base, cv, handle, t.item) };
            rt.local_item_try =
                crate::world_sync::next_hold_try(t, held, now).map(|(next, method)| {
                    let via = unsafe {
                        crate::world_sync::engine_hold_item(base, cv, local_ped, t.item, method)
                    };
                    crate::diag_log::log(
                        "local_item_retry",
                        &format!(
                            "hash=0x{:08x} try={} held={held:?} via={via:?}",
                            t.item, next.tries
                        ),
                    );
                    next
                });
            if rt.local_item_try.is_none() {
                let flags = unsafe {
                    crate::world_sync::engine_owned_item_flags(base, cv, local_ped, t.item)
                };
                let checks = unsafe {
                    crate::world_sync::engine_local_hand_checks(base, cv, local_ped, handle, t.item)
                };
                crate::diag_log::log(
                    "local_item_held",
                    &format!(
                        "hash=0x{:08x} held={held:?} tries={} item_flags={flags:?} checks={checks:x?}",
                        t.item, t.tries
                    ),
                );
            }
        }
        // Whether the weapon landed in the inventory the weapon wheel lists. A gun the equip call
        // drew without adding it is added once with the game's give request (exact ammo).
        if let Some((weapon_hash, at, gave)) = rt.local_weapon_check
            && now.saturating_duration_since(at) >= Duration::from_millis(1500)
        {
            rt.local_weapon_check = None;
            let (inventory, owned) = unsafe {
                crate::world_sync::engine_ped_inventory_check(
                    title.base,
                    &title.combat_veh_sync,
                    local_ped,
                    weapon_hash,
                )
            };
            let flags = unsafe {
                crate::world_sync::engine_owned_item_flags(
                    title.base,
                    &title.combat_veh_sync,
                    local_ped,
                    weapon_hash,
                )
            };
            crate::diag_log::log(
                "local_weapon_inventory",
                &format!(
                    "hash=0x{weapon_hash:08x} inventory={inventory:?} owned={owned:?} gave={gave}                      item_flags={flags:?}"
                ),
            );
            if owned == Some(false)
                && !gave
                && !americasm_proto::game_weapons::is_handheld_item(weapon_hash)
            {
                let ammo = rt.local_weapon_ammo;
                let outcome = unsafe {
                    crate::world_sync::engine_give_item(
                        title.base,
                        &title.combat_veh_sync,
                        local_ped,
                        weapon_hash,
                        ammo,
                        true,
                    )
                };
                crate::diag_log::log(
                    "local_weapon_give",
                    &format!("hash=0x{weapon_hash:08x} ammo={ammo} outcome={outcome:?}"),
                );
                rt.local_weapon_check = Some((weapon_hash, now, true));
            }
        }
        if let Some(tp) = rt.pending_force_teleport.take() {
            // A driver is corrected by moving the car: teleporting only the ped leaves the
            // car, and the driver in it, where it was, so the client could never comply.
            let driven = local_veh_ptr.filter(|&veh| {
                rt.local_driven_veh
                    .is_some_and(|(_, _, _, driven_ptr)| driven_ptr == veh)
            });
            let ok = match driven {
                // SAFETY: script tick thread; `veh` is the live car the local player drives.
                Some(veh) => unsafe {
                    StandaloneWorldSync::move_local_vehicle(title, veh, tp.pos, true)
                },
                None => unsafe {
                    StandaloneWorldSync::teleport_local_ped(title, local_ped, tp.pos, tp.heading)
                },
            };
            crate::diag_log::log(
                "force_teleport_exec",
                &format!(
                    "ok={ok} car={} pos=[{:.1},{:.1},{:.1}]",
                    driven.is_some(),
                    tp.pos[0],
                    tp.pos[1],
                    tp.pos[2]
                ),
            );
            if ok && driven.is_none() {
                start_landing_guard(&mut rt, title, tp.pos, tp.heading, now);
            }
            (local_state, local_veh_ptr) = read_local_player_state_with_vehicle(
                title.base,
                &title.extended_sync,
                &title.combat_veh_sync,
                local_ped,
                rt.local_downed,
            );
        } else if let Some(respawn) = rt.pending_respawn.take() {
            // Clear downed/ragdoll state and restore authoritative health on respawn or in-place medic revive.
            // A downed ped's ragdoll pulls an earlier teleport back to where it fell, so a respawn
            // out of the downed state always places the ped again once it is up.
            let was_downed = rt.local_downed;
            rt.local_downed = false;
            rt.local_health = if respawn.health.is_finite() {
                respawn.health.clamp(1.0, 200.0)
            } else {
                100.0
            };
            unsafe {
                let _ = engine_set_ped_downed(title.base, &title.combat_veh_sync, local_ped, false);
                // A downed ped is held in a ragdoll (or is engine-dead): end that and get it up
                // the engine's way, as a plain health write leaves it lying on the floor.
                if rt.downed_frozen_ped != 0
                    || engine_is_ped_dead_or_fatal(title.base, &title.combat_veh_sync, local_ped)
                {
                    let revived = crate::world_sync::engine_revive_ped(
                        title.base,
                        &title.extended_sync,
                        &title.combat_veh_sync,
                        local_ped,
                    );
                    crate::diag_log::log("local_engine_revive", &format!("ok={revived}"));
                }
                let _ = engine_set_ped_health(
                    title.base,
                    &title.combat_veh_sync,
                    local_ped,
                    rt.local_health,
                    false,
                );
            }
            rt.health_ref = Some(crate::world_sync::HealthRef::new(
                rt.local_health.min(SERVER_FULL_HEALTH),
                now,
            ));
            // Skip teleport when already within 0.5 m (in-place medic `RevivePlayer`).
            let need_tp = was_downed
                || local_state.as_ref().is_none_or(|lp| {
                    let dx = lp.pos[0] - respawn.pos[0];
                    let dy = lp.pos[1] - respawn.pos[1];
                    let dz = lp.pos[2] - respawn.pos[2];
                    dx * dx + dy * dy + dz * dz > 0.25
                });
            // A respawn is on foot: a ped killed at the wheel stayed in its seat and the teleport
            // took the car along to the hospital (12:55Z).
            if need_tp && let Some(veh) = local_veh_ptr {
                let outcome = unsafe {
                    rt.world_sync.unseat_local_ped(
                        title.base,
                        &title.extended_sync,
                        &title.combat_veh_sync,
                        local_ped,
                        veh,
                        now,
                    )
                };
                crate::diag_log::log("respawn_unseat", outcome.as_str());
            }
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
            if need_tp && ok {
                start_landing_guard(&mut rt, title, respawn.pos, respawn.heading, now);
            }
            rt.last_respawn_exec = Some((now, respawn.pos, respawn.heading));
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

        if let Some(mut guard) = rt.landing_guard.take()
            && let Some(ref lp) = local_state
        {
            let ground = unsafe {
                StandaloneWorldSync::engine_ground_z(title, guard.target[0], guard.target[1])
            };
            match guard.step(lp.pos[2], ground, now) {
                crate::world_sync::LandingAction::PutBack => {
                    if lp.pos[2] > guard.target[2] + crate::world_sync::LANDING_RISE_M {
                        crate::diag_log::log(
                            "landing_fallback",
                            &format!(
                                "z={:.1} spot=[{:.1},{:.1},{:.1}]",
                                lp.pos[2], guard.target[0], guard.target[1], guard.target[2]
                            ),
                        );
                    }
                    let _ = unsafe {
                        StandaloneWorldSync::teleport_local_ped(
                            title,
                            local_ped,
                            guard.target,
                            guard.heading,
                        )
                    };
                    if guard.put_backs == 1 || guard.put_backs.is_multiple_of(10) {
                        crate::diag_log::log(
                            "landing_put_back",
                            &format!(
                                "n={} z={:.1} ground={ground:?} spot=[{:.1},{:.1},{:.1}]",
                                guard.put_backs,
                                lp.pos[2],
                                guard.target[0],
                                guard.target[1],
                                guard.target[2]
                            ),
                        );
                    }
                    rt.landing_guard = Some(guard);
                }
                crate::world_sync::LandingAction::Wait => rt.landing_guard = Some(guard),
                action => crate::diag_log::log(
                    "landing_done",
                    &format!(
                        "landed={} put_backs={} ms={}",
                        action == crate::world_sync::LandingAction::Done,
                        guard.put_backs,
                        now.saturating_duration_since(guard.started).as_millis()
                    ),
                ),
            }
        }

        // First-login RP Character Creator + automatic swap off SP protagonist (Jason/Lucia).
        if rt.transport.status() == ConnectionStatus::Connected
            && let Some(ref lp) = local_state
        {
            if rt.character_locked {
                if let Some((saved_model, saved_outfit)) =
                    rt.transport.character().map(|c| (c.ped_model, c.outfit))
                    && saved_model != 0
                    && lp.ped_model != saved_model
                {
                    rt.world_sync
                        .set_local_outfit_pref(saved_model, saved_outfit);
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
                rt.local_swap_health_until = Some(now + LOCAL_SWAP_HEALTH_WINDOW);
                // The new ped can sit at the old one's address: set its damage guard again.
                rt.band_guard_ped = 0;
                // The engine's death went with the old body: the new ped never ran it, and the
                // engine's revive on such a ped crashed the game (write at +0x18). A downed
                // player is held down on the new ped the usual way instead.
                if rt.local_engine_dead {
                    rt.local_engine_dead = false;
                    rt.engine_dead_since = None;
                    if rt.local_downed {
                        rt.pending_local_health = Some((0.0, true));
                    }
                    crate::diag_log::log("local_engine_dead", "cleared: ped recreated");
                }
                if creator_open {
                    // The Creator keeps the outfit the new ped wears (a game character's look).
                    let (model, outfit) = rt.world_sync.local_outfit();
                    crate::overlay_d3d12::notify_creator_outfit(model, outfit);
                }
                if let Some((_, pos, heading)) = rt.death_loop_fix.take() {
                    rt.pending_force_teleport = Some(ForceTeleport {
                        pos,
                        heading,
                        reason: "death loop fix".into(),
                    });
                    crate::diag_log::log("death_loop_fix", "ped recreated");
                }
                return;
            }

            if creator_open {
                let ground_z_opt = title.save_free_boot.world_find_ground_z.and_then(|rva| {
                    type FindGroundZFn = unsafe extern "C" fn(f32, f32) -> f32;
                    let f: FindGroundZFn = unsafe { std::mem::transmute(title.base + rva) };
                    let gz = unsafe { f(lp.pos[0], lp.pos[1]) };
                    (gz.is_finite() && gz > -200.0 && gz < 2000.0).then_some(gz)
                });
                let (mut anchor_pos, cam_heading) = match rt.creator_anchor {
                    Some(a) => a,
                    None => {
                        let a = if let Some(stage) = americasm_proto::CREATOR_STAGE {
                            rt.creator_return = Some((lp.pos, lp.heading));
                            stage
                        } else {
                            let mut pos = lp.pos;
                            if let Some(gz) = ground_z_opt
                                && pos[2] < gz + 0.90
                            {
                                pos[2] = gz + 1.05;
                            }
                            (pos, creator_view_heading(pos, lp.heading))
                        };
                        let pos = a.0;
                        rt.creator_anchor = Some(a);
                        rt.creator_ped_yaw = a.1;
                        crate::diag_log::log(
                            "creator_opened",
                            &format!(
                                "pos=[{:.1},{:.1},{:.1}] gz={ground_z_opt:?} hdg={:.2} model=0x{:016x}",
                                pos[0], pos[1], pos[2], lp.heading, lp.ped_model
                            ),
                        );
                        a
                    }
                };
                // If collision streamed in AFTER Creator opened and the ped was anchored below
                // standing pelvis height (`gz + 0.90`), lift the anchor cleanly onto the ground!
                // The stage's height is measured, and indoors the ground probe finds the roof.
                // Only a small lift: the probe sometimes finds something high above the ped (the
                // roof beside the Harbor spot, 3.7 m up), which left every later model hanging in
                // the air in a falling pose (2026-12-11, after a coast guard model).
                if rt.creator_return.is_none()
                    && let Some(gz) = ground_z_opt
                    && anchor_pos[2] < gz + 0.90
                    && gz + 1.05 - anchor_pos[2] <= CREATOR_ANCHOR_MAX_LIFT
                {
                    crate::diag_log::log(
                        "creator_anchor_lift",
                        &format!(
                            "z {:.2} -> {:.2} (ground {gz:.2})",
                            anchor_pos[2],
                            gz + 1.05
                        ),
                    );
                    anchor_pos[2] = gz + 1.05;
                    rt.creator_anchor = Some((anchor_pos, cam_heading));
                }
                if rt.creator_frozen_ped != local_ped {
                    // A new ped (each model change) starts a little above the old one; small
                    // offsets stayed under the drift limit below and added up, so after a dozen
                    // models the ped hung in the air. Put every new ped on the anchor.
                    let _ = unsafe {
                        StandaloneWorldSync::teleport_local_ped(
                            title,
                            local_ped,
                            anchor_pos,
                            rt.creator_ped_yaw,
                        )
                    };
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
                // Only re-anchor on real drift (pushed away, or falling through unstreamed
                // ground). A 2 cm threshold fought the engine's own ground snap every frame,
                // which showed as the frozen Creator ped twitching.
                let dx = lp.pos[0] - anchor_pos[0];
                let dy = lp.pos[1] - anchor_pos[1];
                let dz = lp.pos[2] - anchor_pos[2];
                if dx * dx + dy * dy > 0.04 || dz.abs() > 0.5 {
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
                tick_wardrobe_sweep(&mut rt, title, local_ped, lp.ped_model);
                tick_model_sweep(&mut rt, title, local_ped, lp.ped_model);
                tick_stage_scout(&mut rt, title);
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
                // The female body is shorter: aim the face close-up lower so her face sits in
                // the middle of the shot like the male faces (it was in the bottom third).
                let mut cam_anchor = anchor_pos;
                if rt.creator_face_zoom
                    && crate::metaped_wardrobe::model_gender(lp.ped_model)
                        == crate::metaped_wardrobe::WardrobeGender::Female
                {
                    cam_anchor[2] -= CREATOR_FEMALE_FACE_DROP;
                }
                let frame =
                    build_creator_camera_frame(cam_anchor, cam_heading, rt.creator_face_zoom);
                CREATOR_CAM_FOCUS.store(
                    creator_camera_focus_distance(rt.creator_face_zoom).to_bits(),
                    Ordering::Relaxed,
                );
                set_creator_camera_override(Some(frame));
                tick_creator_cam_debug(rt.creator_face_zoom);
                rt.world_sync.set_creator_lighting(true);
            } else {
                rt.world_sync.set_creator_lighting(false);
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
                    if let Some(back) = rt.creator_return.take() {
                        // The Creator only opens for a new character: land it at the server's
                        // join spawn, else outside the airport terminal, else back where it was.
                        let slot = rt.transport.local_player_id().map_or(0, PlayerId::raw);
                        let (pos, heading) = rt
                            .server_join_spawn
                            .or(americasm_proto::new_character_landing(slot))
                            .unwrap_or(back);
                        let ok = unsafe {
                            StandaloneWorldSync::teleport_local_ped(title, local_ped, pos, heading)
                        };
                        // The landing spot may not have streamed in yet: hold the player there
                        // until the ground has loaded, as for a server teleport.
                        if ok {
                            start_landing_guard(&mut rt, title, pos, heading, now);
                            // A spot next to the base can push the player up onto a roof: then
                            // they go to the base spot, which is proven clear.
                            let fallback = americasm_proto::NEW_CHARACTER_SPAWN
                                .filter(|b| rt.server_join_spawn.is_none() && b.0 != pos);
                            if let Some(guard) = rt.landing_guard.as_mut() {
                                guard.fallback = fallback;
                            }
                        }
                        crate::diag_log::log(
                            "creator_landing",
                            &format!(
                                "ok={ok} pos=[{:.1},{:.1},{:.1}] hdg={heading:.2} join_spawn={}",
                                pos[0],
                                pos[1],
                                pos[2],
                                rt.server_join_spawn.is_some()
                            ),
                        );
                    }
                    crate::diag_log::log("creator_closed", "unfrozen=true cam_released=true");
                }
            }
        } else {
            set_creator_camera_override(None);
            rt.world_sync.set_creator_lighting(false);
        }

        tick_photo_mode(&mut rt, title, local_ped, local_state.as_ref(), now);
        tick_capture_key(&mut rt, title, local_state.as_ref());
        flush_cam_trace();

        if now.saturating_duration_since(rt.last_health_log) >= Duration::from_secs(30) {
            rt.last_health_log = now;
            let clock = rt.transport.render_clock();
            let (render_delay_ms, jitter_ms, render_clock_snaps) =
                (clock.delay_ms(), clock.jitter_ms(), clock.snap_count());
            let report = crate::net_feel::NetFeelReport {
                frames: rt.frame_times.take_percentiles(),
                interp: rt.transport.take_interp_stats(),
                world: rt.world_sync.take_feel_stats(),
                render_delay_ms,
                jitter_ms,
                render_clock_snaps,
                rtt_ms: rt.transport.rtt_ms(),
                loss_pct: rt.transport.packet_loss_pct(),
            };
            crate::diag_log::log("net_feel", &report.line());
            crate::diag_log::log("perf_30s", &crate::perf_stats::take_report_line());
            crate::diag_log::log(
                "health_30s",
                &format!(
                    "fps={} ping_ms={} peers={} vehs={} proto={} world_ready={} creator={} keys_gated={} wallet={}/{}",
                    crate::overlay_d3d12::current_fps(),
                    rt.transport.rtt_ms(),
                    rt.transport.remote_players().len(),
                    rt.transport.vehicles().len(),
                    rt.protocol_mode_label(),
                    rt.world_ready,
                    crate::overlay_d3d12::is_creator_open(),
                    crate::input_gate::ASYNC_KEYS_GATED.load(Ordering::Relaxed),
                    crate::story_purge::captured_currency_count(),
                    crate::story_purge::hidden_currency_widgets_count(),
                ),
            );
        }
    }

    // Detect local weapon fire (via `weapon_fire_event_site` hook or fallback trigger edge)
    // and emit `ReliableMsg::WeaponFire(WeaponFireEvent)` to server `LagCompensator`.
    // Strictly suppressed whenever Chat, F8 Console, focused NUI, or Pause Menu has focus!
    // Photo mode is a camera of ours: game controls, resource keys and shots wait until it ends.
    let input_suppressed_now =
        crate::overlay_d3d12::is_gameplay_input_suppressed() || rt.photo.is_some();
    if input_suppressed_now {
        PENDING_LOCAL_SHOTS.store(0, Ordering::Release);
        rt.prev_fire_key_down = false;
    }
    // Save-free boot skips the title's "press A" engage: attach the keyboard pad to user 0.
    if rt.world_ready {
        let foreground = game_window_is_foreground();
        // SAFETY: `title` is the running image and its save-free boot RVAs; script tick thread.
        unsafe {
            rt.boot_engage
                .tick(title.base, &title.save_free_boot, foreground, now);
        }
        // The handed-over keyboard pad keeps a stale "forward": without this the character can
        // walk on its own (often after a teleport) until the player holds a move key.
        if rt.boot_engage.take_just_engaged() {
            rt.pad_watch.start();
        }
        let speed = local_state
            .as_ref()
            .filter(|lp| lp.seat_idx < 0 && lp.vel[2].abs() < 1.0)
            .map_or(0.0, |lp| lp.vel[0].hypot(lp.vel[1]));
        let walking = speed > 0.5 && !rt.local_downed;
        // A gamepad on user 0 walks with no key held: leave it alone.
        let keyboard_only = title
            .save_free_boot
            .g_input_device_mgr
            .and_then(|rva| crate::boot_engage::user0_device_count(title.base + rva))
            == Some(1);
        match rt.pad_watch.step(
            crate::sprint_assist::player_move_key_down(),
            walking,
            foreground && !input_suppressed_now && keyboard_only,
            now,
        ) {
            crate::boot_engage::PadWatchAction::None => {}
            crate::boot_engage::PadWatchAction::Tap => {
                crate::sprint_assist::tap_forward_once();
                crate::diag_log::log(
                    "pad_watch",
                    &format!("phantom walk speed={speed:.2} tap={}", rt.pad_watch.taps()),
                );
            }
            crate::boot_engage::PadWatchAction::Stopped => {
                crate::diag_log::log("pad_watch", "phantom walk stopped");
            }
        }
        // A full-body emote ends when the player walks off (upper-body ones play on).
        let local_pid = rt.transport.local_player_id().unwrap_or(PlayerId::NONE);
        if local_pid.is_valid()
            && rt
                .world_sync
                .active_emote_flags(local_pid)
                .is_some_and(|f| f & EMOTE_UPPER_BODY == 0)
            && local_state.as_ref().is_some_and(|lp| lp.seat_idx < 0)
            && foreground
            && !input_suppressed_now
            && crate::sprint_assist::player_real_move_key_down()
        {
            stop_local_emote(&mut rt, local_pid);
            crate::diag_log::log("emote_local", "stopped by a move key");
        }
    }
    // No Space tap train: with the movement context reset above, holding Shift sprints as in
    // singleplayer, and the train only made the player hop. Space stays a plain jump.
    crate::sprint_assist::set_allowed(false);
    // UI owns the keyboard (chat, console, Creator, browser, focused NUI): the game's own
    // pause menu is not UI of ours, so it keeps its keys.
    let (_, nui_owns_keys, overlay_owns_keys) =
        crate::overlay_d3d12::gameplay_input_suppression_reasons();
    if let Some(vk) = rt.photo_release_vk
        && !photo_key_down(vk)
    {
        rt.photo_release_vk = None;
    }
    crate::input_gate::set_gated(
        nui_owns_keys || overlay_owns_keys || rt.photo.is_some() || rt.photo_release_vk.is_some(),
    );
    if !input_suppressed_now
        && let Some(ref lp) = local_state
        && rt.world_ready
        && !rt.local_downed
        && rt.transport.status() == ConnectionStatus::Connected
        && let Some(local_pid) = rt.transport.local_player_id()
    {
        let hooked_shots = PENDING_LOCAL_SHOTS.swap(0, Ordering::AcqRel);
        // Guns fire through the engine's fire call (hooked); fists and melee weapons do not, so
        // a weapon goes the click way until the hook has seen it fire.
        let held = normalize_weapon_hash(lp.weapon_hash);
        // A firearm with the hook in: only the engine's own fire is a shot. A click it did not
        // fire on (gun not raised, reloading, empty) hit the other player for real (12:15Z).
        let hook_knows_weapon = rt.weapon_fire_hook.is_some()
            && (rt.hook_fired_weapons.contains(&held)
                || americasm_proto::game_weapons::is_firearm(held));
        let mut hooked_shots = hooked_shots;
        if hooked_shots > 0 && held != 0 && rt.hook_fired_weapons.insert(held) {
            crate::diag_log::log("weapon_fire_hook_learned", &format!("weapon=0x{held:08x}"));
            // The click way already sent this gun's first round.
            if rt
                .last_local_shot_at
                .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(250))
            {
                hooked_shots = 0;
            }
        }
        // A rod, binoculars or flashlight in the hand is no weapon: its click is not a punch.
        let fallback_fire =
            if !hook_knows_weapon && !americasm_proto::game_weapons::is_handheld_item(held) {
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
            let close_range = americasm_proto::game_weapons::is_close_range(weapon_hash);
            let max_range = if close_range { 3.0 } else { 250.0 };
            let remote_snap: Vec<(PlayerId, PlayerState)> = rt
                .transport
                .remote_players()
                .iter()
                .filter_map(|(&pid, rp)| rp.latest_state().map(|s| (pid, s.clone())))
                .collect();
            let camera = crate::overlay_d3d12::read_live_camera_snapshot(
                title.base,
                &title.world_3d_sync,
                false,
            )
            .map(|c| (c.cam_pos, c.cam_fwd));
            let plan = crate::world_sync::plan_local_shot(
                lp.pos,
                lp.heading,
                weapon_hash,
                camera,
                max_range,
                &remote_snap,
            );
            let (origin, dir, hit) = (plan.origin, plan.dir, plan.hit);
            let seq = rt.local_shot_seq;
            if seq <= 50 || seq.is_multiple_of(10) {
                let clip = (hooked_shots > 0)
                    .then(|| read_weapon_clip_ammo(LAST_LOCAL_FIRE_WEAPON.load(Ordering::Relaxed)))
                    .flatten();
                crate::diag_log::log(
                    "shot_sent",
                    &format!(
                        "seq={seq} weapon=0x{weapon_hash:08x} aim={} dir=[{:.2},{:.2},{:.2}] target={} hooked={hooked_shots} clip={} hook_calls={} hook_dry={}",
                        if plan.camera_aim { "camera" } else { "body" },
                        dir[0],
                        dir[1],
                        dir[2],
                        hit.map_or(0, |(pid, _, _)| pid.raw()),
                        clip.map_or_else(|| "-".to_owned(), |c| c.to_string()),
                        FIRE_HOOK_CALLS.load(Ordering::Relaxed),
                        FIRE_HOOK_DRY.load(Ordering::Relaxed),
                    ),
                );
            }
            let (claimed_target, claimed_hit_pos, headshot) = match hit {
                Some((tid, hpos, hs)) => (Some(tid), hpos, hs),
                None => (None, [0.0; 3], false),
            };
            let client_time_ms = rt.transport.estimated_server_time_ms().unwrap_or(0) as u32;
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
        // A ped pushing into a wall or a door keeps its walk velocity while it stands still;
        // the other players' copy then ran off to find a way round. Send what it really does.
        if in_veh {
            rt.foot_anchor = None;
        } else {
            let (vel, anchor) =
                crate::world_sync::blocked_foot_velocity(state.pos, state.vel, rt.foot_anchor, now);
            if vel != state.vel && !rt.foot_blocked_logged {
                rt.foot_blocked_logged = true;
                crate::diag_log::log(
                    "local_vel_blocked",
                    &format!(
                        "engine_vel=[{:.2},{:.2}] pos=[{:.2},{:.2},{:.2}]",
                        state.vel[0], state.vel[1], state.pos[0], state.pos[1], state.pos[2]
                    ),
                );
            } else if vel == state.vel {
                rt.foot_blocked_logged = false;
            }
            rt.foot_anchor = Some(anchor);
            state.vel = vel;
        }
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
                // Only one right here: an owned car of this model left elsewhere is another car.
                let r2 = crate::world_sync::OWN_VEH_BIND_RADIUS_M.powi(2);
                rt.transport
                    .vehicles()
                    .values()
                    .find(|v| {
                        v.owner == local_pid
                            && v.model == state.veh_model
                            && (0..3)
                                .map(|i| (v.pos[i] - state.veh_pos[i]).powi(2))
                                .sum::<f32>()
                                <= r2
                    })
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
                    } else if now.saturating_duration_since(*last_create) >= Duration::from_secs(3)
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
                // Full orientation (pitch and roll on slopes and in turns) and velocities measured
                // from successive poses, so observers can dead-reckon and the server can relay
                // the car as of each broadcast instant.
                let rot_quat = local_veh_ptr
                    .and_then(read_entity_rotation_quat)
                    .unwrap_or([0.0, 0.0, half.sin(), half.cos()]);
                let (vel, ang_vel) = rt
                    .local_veh_motion
                    .as_ref()
                    .map_or((state.vel, [0.0; 3]), |m| {
                        m.velocities_to(cur_ptr, now, state.veh_pos, rot_quat, state.vel)
                    });
                rt.local_veh_motion = Some(LocalVehicleMotion {
                    ptr: cur_ptr,
                    at: now,
                    pos: state.veh_pos,
                    rot_quat,
                    vel,
                    ang_vel,
                });
                // Front-wheel angle, so other players see the wheels turn.
                let steer_angle = local_veh_ptr
                    .and_then(|p| {
                        // SAFETY: script tick thread; `p` is the live car the local player drives.
                        unsafe { read_vehicle_steer_angle(title.base, &title.combat_veh_sync, p) }
                    })
                    .unwrap_or(0.0);
                let veh_state = VehicleState {
                    net_id: veh_net_id,
                    owner: local_pid,
                    model: state.veh_model,
                    pos: state.veh_pos,
                    rot_quat,
                    vel,
                    ang_vel,
                    steer_angle,
                    flags: vflags,
                    seat_occupants,
                };
                let _ = rt.transport.send_vehicle_state(&veh_state);
            }
        } else {
            // Player just exited a synced vehicle: publish one final stationary parked snapshot
            // so the server persists its exact resting coordinates in SQLite.
            rt.local_veh_motion = None;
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
                    rot_quat: read_entity_rotation_quat(prev_ptr).unwrap_or([
                        0.0,
                        0.0,
                        half.sin(),
                        half.cos(),
                    ]),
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
            // A ped just taken out of its seat, and its vehicle, are deleted a few frames later,
            // so this runs again on the next frames until nothing is left waiting.
            // The next server may already be connected (switched from the pause menu) and its
            // Creator may have queued our model swap this tick: that swap is not old-session state.
            let next_session_swap = if rt.transport.status() == ConnectionStatus::Connected {
                rt.world_sync.take_pending_local_swap()
            } else {
                None
            };
            let (avatars, vehicles) = rt.world_sync.tracked_counts();
            let finished = unsafe { rt.world_sync.despawn_all(title) };
            if !finished {
                rt.pending_despawn_all = true;
            }
            crate::diag_log::log(
                "session_teardown",
                &format!(
                    "avatars={avatars} vehicles={vehicles} finished={finished} next_session={}",
                    next_session_swap.is_some()
                        || rt.transport.status() == ConnectionStatus::Connected
                ),
            );
            if let Some(swap) = next_session_swap {
                rt.world_sync.restore_pending_local_swap(swap);
            }
        } else if rt.transport.status() == ConnectionStatus::Connected
            && let Some(ref lp) = local_state
        {
            let rt_ref = &mut *rt;
            rt_ref.scratch_remote_peds.clear();
            if !crate::overlay_d3d12::is_creator_open() {
                for (pid, ist) in rt_ref.transport.sample_remote_players() {
                    // Someone making their character stays private, frozen on the Creator stage.
                    if americasm_proto::on_creator_stage(ist.pos) {
                        continue;
                    }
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
            // Talking mouths: the engine's talking face on everyone heard in voice chat, and on
            // our own ped while push-to-talk sends.
            let local_talking = rt_ref.voice_ptt
                && rt_ref
                    .voice
                    .as_ref()
                    .is_some_and(|v| v.status().capture_live);
            let local_face = read_u32_safe(local_ped + ENTITY_HANDLE_OFF)
                .filter(|_| in_play)
                .map(|h| (h, local_talking));
            // SAFETY: main script tick thread with a valid `title`.
            unsafe {
                rt_ref.world_sync.apply_voice_faces(
                    title.base,
                    &title.combat_veh_sync,
                    &rt_ref.active_speakers,
                    local_face,
                    now,
                );
            }

            if crate::overlay_d3d12::is_overlay_active() {
                if !rt_ref.entered_world_notified && rt_ref.join_ready {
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
                // Rings lie on the ground: each marker's ground is probed once, here on the
                // game's script thread (the same probe the Creator uses).
                let ground_probe = title.save_free_boot.world_find_ground_z;
                let game_base = title.base;
                let markers_now = std::time::Instant::now();
                // The local player's feet, while upright on foot (ped origin is 1 m up).
                let upright =
                    player_flags::IN_VEHICLE | player_flags::DEAD | player_flags::CROUCHING;
                let feet = (lp.flags & upright == 0).then(|| {
                    [
                        lp.pos[0],
                        lp.pos[1],
                        lp.pos[2] - crate::marker_ground::PED_ORIGIN_ABOVE_GROUND_M,
                    ]
                });
                // Markers behind walls fade out: the engine's line probe from the camera.
                let los_probe = crate::marker_los::LineProbe::from_rvas(
                    title.world_3d_sync.shape_probe_init_line,
                    title.world_3d_sync.shape_probe_run,
                    title.world_3d_sync.shape_probe_release,
                );
                let los_cam = crate::overlay_d3d12::read_live_camera_snapshot(
                    title.base,
                    &title.world_3d_sync,
                    false,
                )
                .map(|c| c.cam_pos);
                let mut los_budget = crate::marker_los::PROBES_PER_TICK;
                let mut world_markers = crate::marker_ground::with_cache(|cache| {
                    let active = rt_ref.resources.active_world_markers();
                    let active_ids: HashSet<u32> = active.iter().map(|m| m.id).collect();
                    cache.retain(|h| active_ids.contains(&h));
                    let mut budget = crate::marker_ground::PROBES_PER_TICK;
                    let world_markers = active
                        .into_iter()
                        .map(|m| {
                            let ground = (m.kind != 1).then(|| {
                                cache.plane_for(
                                    m.id,
                                    m.pos,
                                    m.scale[0].clamp(0.15, 25.0),
                                    m.scale[1].clamp(0.15, 25.0),
                                    lp.pos,
                                    feet,
                                    markers_now,
                                    &mut budget,
                                    |x, y| {
                                        type FindGroundZFn = unsafe extern "C" fn(f32, f32) -> f32;
                                        let rva = ground_probe?;
                                        // SAFETY: game script thread; resolved probe entry.
                                        let f: FindGroundZFn =
                                            unsafe { std::mem::transmute(game_base + rva) };
                                        let gz = unsafe { f(x, y) };
                                        (gz.is_finite() && gz > -200.0 && gz < 2000.0).then_some(gz)
                                    },
                                )
                            });
                            WorldMarkerRender {
                                handle: m.id,
                                kind: m.kind,
                                pos: m.pos,
                                scale: m.scale,
                                color: m.color,
                                draw_dist: m.draw_dist,
                                ground: ground.flatten(),
                                visible: 1.0,
                            }
                        })
                        .collect::<Vec<_>>();
                    for e in cache.take_events() {
                        crate::diag_log::log(
                            "marker_ground",
                            &format!(
                                "marker={} at=[{:.2},{:.2},{:.2}] source={} ground_z={:.2}                                  below_marker={:.2} slope=[{:.3},{:.3}]",
                                e.handle,
                                e.pos[0],
                                e.pos[1],
                                e.pos[2],
                                e.source.as_str(),
                                e.plane.z,
                                e.pos[2] - e.plane.z,
                                e.plane.slope_x,
                                e.plane.slope_y,
                            ),
                        );
                    }
                    world_markers
                });
                if let Some(cam) = los_cam {
                    crate::marker_los::with_cache(|los| {
                        let marker_ids: HashSet<u32> =
                            world_markers.iter().map(|m| m.handle).collect();
                        los.retain(|h| marker_ids.contains(&h));
                        for m in &mut world_markers {
                            let rz = m.scale[2].clamp(0.15, 25.0);
                            let (base_z, top_z) = if m.kind == 1 {
                                (m.pos[2] + rz * 0.4, m.pos[2] + rz * 1.4)
                            } else {
                                let z = m.ground.map_or(m.pos[2], |g| g.z)
                                    + crate::marker_los::BASE_LIFT_M;
                                (z, z + rz.max(1.0))
                            };
                            let (x, y) = (m.pos[0], m.pos[1]);
                            m.visible = los.visibility(
                                m.handle,
                                [x, y, base_z],
                                [x, y, top_z],
                                cam,
                                m.draw_dist.clamp(1.0, 120.0),
                                markers_now,
                                &mut los_budget,
                                |from, to| {
                                    let probe = los_probe?;
                                    // SAFETY: game script thread; RVAs from this image's scan.
                                    Some(unsafe { probe.blocked(game_base, from, to) })
                                },
                            );
                        }
                        if los.log_due(markers_now, Duration::from_secs(10)) {
                            let probes = los.take_probe_count();
                            if probes > 0 {
                                // One control probe straight down from the camera: the ground is
                                // always in the way, so `down_hit=false` means the probe is blind.
                                let down_hit = los_probe.map(|p| {
                                    // SAFETY: game script thread; RVAs from this image's scan.
                                    unsafe {
                                        p.blocked(game_base, cam, [cam[0], cam[1], cam[2] - 40.0])
                                    }
                                });
                                crate::diag_log::log(
                                    "marker_los",
                                    &format!(
                                        "probes={probes} markers={} hidden={} probe={} down_hit={down_hit:?} cam=[{:.1},{:.1},{:.1}]",
                                        world_markers.len(),
                                        los.hidden_count(),
                                        los_probe.is_some(),
                                        cam[0],
                                        cam[1],
                                        cam[2]
                                    ),
                                );
                            }
                        }
                    });
                }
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
                    nametags.push(NametagRender {
                        player_id: pid.raw(),
                        name,
                        world_pos: [st.pos[0], st.pos[1], st.pos[2] + 1.15],
                        downed,
                        speaking,
                    });
                }
                let camera = crate::overlay_d3d12::read_live_camera_snapshot(
                    title.base,
                    &title.world_3d_sync,
                    false,
                );
                // Resource metrics only feed the resource monitor panel, which shows them as
                // text: four refreshes a second are plenty, instead of one per game frame.
                if rt_ref
                    .resmon_sampled_at
                    .is_none_or(|t| now.saturating_duration_since(t) >= RESMON_SAMPLE_EVERY)
                {
                    rt_ref.resmon_sampled_at = Some(now);
                    rt_ref.resmon_entries = rt_ref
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
                }
                let resmon_entries = rt_ref.resmon_entries.clone();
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
                    // The name this client joined with (what the server and others show).
                    local_nickname: if rt_ref.transport.nickname().trim().is_empty() {
                        rt_ref.config.nickname.clone()
                    } else {
                        rt_ref.transport.nickname().to_owned()
                    },
                    map_self_hover: crate::overlay_d3d12::is_game_paused()
                        && crate::pause_ui::map_hovers_own_arrow(
                            title.base,
                            title.base + title.resolved.g_blip_pool,
                            lp.pos,
                        ),
                    cash,
                    bank,
                    voice_enabled: rt_ref.enable_voice,
                    voice_ptt: rt_ref.voice_ptt,
                    voice_range: rt_ref.voice_range,
                    local_health: Some(rt_ref.local_health_server),
                    local_armor: rt_ref.local_armor,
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
            // Photo mode too: E or F reaching a resource opened a shop prompt behind the camera.
            let input_suppressed =
                crate::overlay_d3d12::is_gameplay_input_suppressed() || rt_ref.photo.is_some();
            if input_suppressed != rt_ref.last_input_suppressed {
                rt_ref.last_input_suppressed = input_suppressed;
                let (paused, nui, overlay) =
                    crate::overlay_d3d12::gameplay_input_suppression_reasons();
                crate::diag_log::log(
                    "input_suppressed",
                    &format!(
                        "{input_suppressed} paused={paused} nui_focus={nui} overlay={overlay} photo={} pause_mouse_dropped={}",
                        rt_ref.photo.is_some(),
                        crate::mouse_sens::PAUSED_DROPPED.load(Ordering::Relaxed)
                    ),
                );
            }
            let pressed_edges =
                poll_gameplay_control_edges(&mut rt_ref.prev_control_keys_down, input_suppressed);
            rt_ref
                .resources
                .set_control_input_state(pressed_edges, input_suppressed);
            run_script_key_mappings(rt_ref, input_suppressed);

            // Attach live WebView2 NUI compositor to the captured game HWND with isolated
            // `<data-mp>\nui-cache\` profile (automatic HeadlessFallback if runtime is absent).
            let captured_hwnd = crate::overlay_d3d12::captured_game_hwnd();
            // A/B switch for input tests: `AMERICASM_NUI=0` leaves the WebView2 child window out.
            if captured_hwnd != 0 && std::env::var("AMERICASM_NUI").as_deref() != Ok("0") {
                let nui_cache_dir = americasm_nui::nui_profile_dir_for_server(
                    &crate::isolation::resolve_data_dir(rt_ref.dll_dir.as_deref())
                        .join("nui-cache"),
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
                weapons: rt_ref.owned_weapons.clone(),
                held_weapon: rt_ref.held_weapon,
            };
            // `GetGroundZAt` (FiveM `GetGroundZFor_3dCoord`): the engine's ground probe, called
            // by the VM on this thread.
            if let Some(rva) = title.save_free_boot.world_find_ground_z {
                let game_base = title.base;
                rt_ref
                    .resources
                    .ensure_ground_probe((game_base, rva), move |x, y| {
                        type FindGroundZFn = unsafe extern "C" fn(f32, f32) -> f32;
                        // SAFETY: the VM runs only inside `poll_and_tick`, on the main script
                        // tick thread, with the title this probe was resolved from.
                        let f: FindGroundZFn = unsafe { std::mem::transmute(game_base + rva) };
                        let gz = unsafe { f(x, y) };
                        (gz.is_finite() && gz > -200.0 && gz < 2000.0).then_some(gz)
                    });
            }
            let lua_started = Instant::now();
            let lua_flush = rt_ref.resources.poll_and_tick(
                now,
                lua_players,
                rt_ref.transport.state_bags(),
                &[],
                Some(&native_snap),
            );
            apply_client_script_flush(rt_ref, lua_flush);
            crate::perf_stats::record_lua(lua_started.elapsed());
            let local_pid = rt_ref.transport.local_player_id();
            let render_ms = rt_ref.transport.render_server_time_ms();
            let interval_ms = rt_ref.transport.snapshot_interval_ms();
            let transport = &rt_ref.transport;
            rt_ref.world_sync.set_vehicle_timeline(
                render_ms,
                interval_ms,
                rt_ref
                    .scratch_remote_vehs
                    .iter()
                    .filter_map(|(vid, _)| Some((*vid, transport.vehicle_server_time_ms(*vid)?))),
            );
            let wsync_started = Instant::now();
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
            crate::perf_stats::record_world_sync(wsync_started.elapsed());

            // OneSync ambient vehicle sync (1 Hz):
            // - Only block/sweep local ambient traffic when the server explicitly sets
            //   `world:pop_mode == "off"`. When traffic is enabled (`vehicles` / `full` / `infinity`),
            //   promote up to 6 nearby street cars while `world:pop_owner == true`, and NEVER gate or
            //   destroy normal streaming street traffic cars (prevents distant low-poly LODs from
            //   popping out of existence as they stream in!).
            let pop_mode_off = matches!(
                rt_ref
                    .transport
                    .get_state_bag(BagTarget::Global, "world:pop_mode"),
                Some(BagValue::Str(s)) if s.eq_ignore_ascii_case("off")
            );
            crate::world_sync::set_block_ambient_vehicles(pop_mode_off);
            if let Some(lid) = rt_ref.transport.local_player_id()
                && let Some(BagValue::Bool(is_pop_owner)) = rt_ref
                    .transport
                    .get_state_bag(BagTarget::Player(lid), "world:pop_owner")
            {
                let pop_owner = *is_pop_owner;
                if now.saturating_duration_since(rt_ref.last_veh_pop_sync) >= Duration::from_secs(1)
                {
                    rt_ref.last_veh_pop_sync = now;
                    if pop_owner || pop_mode_off {
                        let mut promotions = Vec::new();
                        unsafe {
                            rt_ref.world_sync.step_onesync_ambient_vehicles(
                                title,
                                lp.pos,
                                local_veh_ptr,
                                pop_owner && !pop_mode_off,
                                now,
                                &mut promotions,
                            );
                        }
                        for v in promotions {
                            let _ = rt_ref.transport.send_vehicle_state(&v);
                        }
                    }
                }
            }

            // 48 kHz Opus voice TX/RX proximity spatial pump (strictly MP-connected, lazy WASAPI).
            if rt_ref.enable_voice {
                let local_id = rt_ref.transport.local_player_id();
                let incoming_voice = rt_ref.transport.drain_voice_frames();
                if rt_ref.voice_ptt || !incoming_voice.is_empty() {
                    rt_ref.ensure_voice_initialized();
                }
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
                    // Each mix step plays out one 20 ms frame, so advance the clock by exactly
                    // 20 ms per step (catching up after slow frames) instead of resetting it to
                    // `now`; otherwise below ~100 fps playout runs slower than real time and the
                    // jitter buffers overflow. Resync after a long stall instead of bursting.
                    const VOICE_MIX_STEP: Duration = Duration::from_millis(20);
                    if now.saturating_duration_since(rt_ref.last_voice_mix)
                        > Duration::from_millis(200)
                    {
                        rt_ref.last_voice_mix = now.checked_sub(VOICE_MIX_STEP).unwrap_or(now);
                    }
                    let mut mix_steps = 0;
                    while mix_steps < 4
                        && now.saturating_duration_since(rt_ref.last_voice_mix) >= VOICE_MIX_STEP
                    {
                        rt_ref.last_voice_mix += VOICE_MIX_STEP;
                        mix_steps += 1;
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

/// Test-only camera trace (`AMERICASM_CAM_TRACE=<csv path>`): every camera publish records the
/// time and the camera's forward vector, so mouse-look smoothness can be measured per frame.
static CAM_TRACE_ON: AtomicBool = AtomicBool::new(false);
static CAM_TRACE_PATH: OnceLock<std::path::PathBuf> = OnceLock::new();
type CamTraceRow = (f64, usize, [f32; 3], [f32; 3]);
static CAM_TRACE_BUF: Mutex<Vec<CamTraceRow>> = Mutex::new(Vec::new());

/// `QueryPerformanceCounter` in seconds (same clock as Python's `time.perf_counter`).
#[cfg(windows)]
fn qpc_seconds() -> f64 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn QueryPerformanceCounter(count: *mut i64) -> i32;
        fn QueryPerformanceFrequency(freq: *mut i64) -> i32;
    }
    let (mut count, mut freq) = (0i64, 0i64);
    // SAFETY: plain Win32 calls writing into the two locals.
    unsafe {
        QueryPerformanceCounter(&mut count);
        QueryPerformanceFrequency(&mut freq);
    }
    if freq == 0 {
        0.0
    } else {
        count as f64 / freq as f64
    }
}

#[cfg(not(windows))]
fn qpc_seconds() -> f64 {
    0.0
}

fn cam_trace_init() {
    if let Ok(path) = std::env::var("AMERICASM_CAM_TRACE")
        && !path.is_empty()
        && CAM_TRACE_PATH.set(std::path::PathBuf::from(path)).is_ok()
    {
        CAM_TRACE_ON.store(true, Ordering::Release);
    }
}

fn trace_cam_frame(ptr: usize) {
    if ptr < 0x1_0000 || !is_readable_range(ptr, 0x40) {
        return;
    }
    // SAFETY: `[ptr, ptr + 0x40)` was just checked readable; `camFrame` is 4 x f32x4.
    let f = unsafe { std::ptr::read_unaligned(ptr as *const [[f32; 4]; 4]) };
    let row = (
        qpc_seconds(),
        ptr,
        [f[1][0], f[1][1], f[1][2]],
        [f[3][0], f[3][1], f[3][2]],
    );
    if let Ok(mut buf) = CAM_TRACE_BUF.try_lock() {
        buf.push(row);
    }
}

/// Runtime tick: appends buffered camera trace rows to the trace file.
fn flush_cam_trace() {
    if !CAM_TRACE_ON.load(Ordering::Relaxed) {
        return;
    }
    let rows = match CAM_TRACE_BUF.try_lock() {
        Ok(mut buf) if buf.len() >= 256 => std::mem::take(&mut *buf),
        _ => return,
    };
    let Some(path) = CAM_TRACE_PATH.get() else {
        return;
    };
    let mut out = String::with_capacity(rows.len() * 96);
    for (t, ptr, fwd, pos) in rows {
        use std::fmt::Write as _;
        let _ = writeln!(
            out,
            "{t:.6},{ptr:x},{:.6},{:.6},{:.6},{:.3},{:.3},{:.3}",
            fwd[0], fwd[1], fwd[2], pos[0], pos[1], pos[2]
        );
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        use std::io::Write as _;
        let _ = file.write_all(out.as_bytes());
    }
}

/// Optional `cam_commit_site` before-hook: overrides `camFrame` (`RCX`) with our front-facing
/// Character Creator studio camera ONLY while the Character Creator modal is open.
extern "C" fn on_cam_commit_before(regs: *mut HookRegs, _user: usize) {
    if CAM_TRACE_ON.load(Ordering::Relaxed) && !regs.is_null() {
        // SAFETY: the trampoline passes its live register block.
        let ptr = unsafe { (*regs).rcx as usize };
        ffi_guard("asi::cam_trace", (), || trace_cam_frame(ptr));
    }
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
        let focus = f32::from_bits(CREATOR_CAM_FOCUS.load(Ordering::Relaxed));
        if focus.is_finite()
            && focus > 0.1
            && is_writable_range(cam_frame_ptr + CAM_FRAME_FOCUS_DISTANCE, 4)
        {
            // SAFETY: verified writable just above; a plain `f32` field of the live frame.
            unsafe {
                std::ptr::write_unaligned(
                    (cam_frame_ptr + CAM_FRAME_FOCUS_DISTANCE) as *mut f32,
                    focus,
                );
            }
        }
        if CREATOR_CAM_DEBUG.load(Ordering::Relaxed) && is_writable_range(cam_frame_ptr, 0x100) {
            if let Ok(mut dump) = CREATOR_CAM_DUMP.try_lock() {
                // SAFETY: `[+0x40..+0x100]` verified writable (so readable) just above.
                *dump = Some(unsafe {
                    std::ptr::read_unaligned((cam_frame_ptr + 0x40) as *const [u32; 48])
                });
            }
            if let Ok(patch) = CREATOR_CAM_PATCH.try_lock() {
                for &(off, v) in patch.iter() {
                    if (0x40..0x100).contains(&off) && off % 4 == 0 {
                        // SAFETY: inside the range verified writable above.
                        unsafe { std::ptr::write_unaligned((cam_frame_ptr + off) as *mut f32, v) };
                    }
                }
            }
        }
    });
}

/// QA only (with `AMERICASM_QA_CAPTURE_DIR`): every 2 s while the Creator camera is on, logs the
/// camera frame's fields and loads `creator_cam_patch.txt` from the QA folder.
fn tick_creator_cam_debug(face_zoom: bool) {
    static DIR: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let Some(dir) = DIR.get_or_init(crate::wardrobe_sweep::qa_dir).as_ref() else {
        return;
    };
    CREATOR_CAM_DEBUG.store(true, Ordering::Relaxed);
    let now = Instant::now();
    let Ok(mut last) = LAST.try_lock() else {
        return;
    };
    if last.is_some_and(|t| now.duration_since(t) < std::time::Duration::from_secs(2)) {
        return;
    }
    *last = Some(now);
    let patch: Vec<(usize, f32)> = std::fs::read_to_string(dir.join("creator_cam_patch.txt"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let (k, v) = l.split_once('=')?;
            let off = usize::from_str_radix(k.trim().trim_start_matches("0x"), 16).ok()?;
            Some((off, v.trim().parse::<f32>().ok()?))
        })
        .collect();
    if let Ok(mut p) = CREATOR_CAM_PATCH.lock() {
        *p = patch.clone();
    }
    let dump = CREATOR_CAM_DUMP.lock().ok().and_then(|d| *d);
    if let Some(words) = dump {
        use std::fmt::Write as _;
        let mut s = String::new();
        for (i, w) in words.iter().enumerate() {
            let f = f32::from_bits(*w);
            let _ = if f.is_finite() && (f == 0.0 || (1e-4..1e6).contains(&f.abs())) {
                write!(s, " {:x}={f:.3}", 0x40 + i * 4)
            } else {
                write!(s, " {:x}=#{w:08x}", 0x40 + i * 4)
            };
        }
        crate::diag_log::log(
            "creator_cam_frame",
            &format!("face={face_zoom} patch={patch:?}{s}"),
        );
    }
}

/// `weapon_fire_event_site` before-hook (the call to `weapon_fire_dispatch(weapon, full_params,
/// out, fire_type)`): remembers the weapon and the firer (`full_params + 0x50`) for the
/// after-hook on this thread.
extern "C" fn on_weapon_fire_before(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_weapon_fire_before", (), || {
        if regs.is_null() {
            return;
        }
        // SAFETY: the trampoline passes its live register block.
        let (weapon, params) = unsafe { ((*regs).rcx as usize, (*regs).rdx as usize) };
        let firer = if params >= 0x10000 {
            read_u64_safe(params + FIRE_PARAMS_FIRER_OFF).map_or(0, untag_ptr)
        } else {
            0
        };
        FIRE_CALL_FIRER.with(|c| c.set((weapon, firer)));
    });
}

/// `weapon_fire_event_site` after-hook: counts one local shot when the call fired (`al != 0`;
/// dry clicks and blocked shots return 0) and the firer is our own ped. Atomics only: this runs
/// inside the engine for every armed ped in the world.
extern "C" fn on_weapon_fire_after(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_weapon_fire_after", (), || {
        let (weapon, firer) = FIRE_CALL_FIRER.with(|c| c.replace((0, 0)));
        let local = LOCAL_PED_FOR_FIRE.load(Ordering::Relaxed);
        if regs.is_null() || local == 0 || firer != local {
            return;
        }
        FIRE_HOOK_CALLS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the trampoline passes its live register block.
        if unsafe { (*regs).rax } & 0xFF == 0 {
            FIRE_HOOK_DRY.fetch_add(1, Ordering::Relaxed);
            return;
        }
        LAST_LOCAL_FIRE_WEAPON.store(weapon, Ordering::Relaxed);
        PENDING_LOCAL_SHOTS.fetch_add(1, Ordering::AcqRel);
    });
}

/// Firing entity in the engine's full fire parameters (`weapon_fire_dispatch`'s `rdx`).
const FIRE_PARAMS_FIRER_OFF: usize = 0x50;

/// Rounds left in a weapon's clip: `*(i32*)(*(u64*)(w + 0x328) + 20 * idx + 12)` with
/// `idx = *(u32*)(w + 0x338)` below the record count `*(u16*)(w + 0x330)`. Read-only, for the log.
fn read_weapon_clip_ammo(weapon: usize) -> Option<i32> {
    if weapon < 0x10000 {
        return None;
    }
    let idx = read_u32_safe(weapon + 0x338)? as usize;
    let count = usize::from(read_u16_safe(weapon + 0x330)?);
    if idx >= count {
        return None;
    }
    let records = untag_ptr(read_u64_safe(weapon + 0x328)?);
    if records < 0x10000 {
        return None;
    }
    read_u32_safe(records + 20 * idx + 12).map(|v| v as i32)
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

/// Reads `weapon_hash` from the console `giveweapon` payload `{"weapon_hash":N}`.
/// Where the server put the `/veh` car of `cta:vehicles:spawned` (`{owner, x, y, z, ...}`),
/// when the car is `me`'s.
fn own_vehicle_spawn_pos(args: &[ScriptValue], me: PlayerId) -> Option<[f32; 3]> {
    let Some(ScriptValue::Map(m)) = args.first() else {
        return None;
    };
    let num = |k: &str| match m.get(k) {
        Some(ScriptValue::Int(v)) => Some(*v as f64),
        Some(ScriptValue::Float(v)) => Some(*v),
        _ => None,
    };
    let owner = num("owner")?;
    if owner != f64::from(me.raw()) {
        return None;
    }
    let pos = [num("x")? as f32, num("y")? as f32, num("z")? as f32];
    pos.iter().all(|v| v.is_finite()).then_some(pos)
}

fn parse_admin_weapon_hash(payload: &[u8]) -> Option<u32> {
    let text = std::str::from_utf8(payload).ok()?;
    let rest = &text[text.find("\"weapon_hash\"")? + "\"weapon_hash\"".len()..];
    let digits: String = rest
        .trim_start_matches([' ', ':'])
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse::<u32>().ok().filter(|&h| h != 0)
}

/// Whether a `cta:spawn:ServerRespawn` Lua NetEvent payload is the server's join spawn
/// (`reason = "join"`), as opposed to a death or medic respawn.
fn lua_server_respawn_is_join(payload: &[u8]) -> bool {
    let Ok(args) = decode_script_args(payload) else {
        return false;
    };
    matches!(
        args.first(),
        Some(ScriptValue::Map(map))
            if matches!(map.get("reason"), Some(ScriptValue::Str(r)) if r == "join")
    )
}

/// Parses a `cta:spawn:ServerRespawn` Lua NetEvent payload (`{ x, y, z, heading }`) into a
/// [`ServerRespawn`] directive so fresh standalone clients teleport cleanly to the server spawn.
/// Whether a native respawn from the server is for this player (the server sends it to everyone
/// in the player's bucket).
fn server_respawn_is_ours(local: Option<PlayerId>, respawn: &ServerRespawn) -> bool {
    local == Some(respawn.player_id)
}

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

/// Reads an entity's full rotation (`right`, `forward`, `up` columns at `+0x40/+0x50/+0x60`, the
/// layout `read_local_player_state` takes the heading from and remote vehicles are written with)
/// as a unit quaternion `[x, y, z, w]`.
pub fn read_entity_rotation_quat(entity: usize) -> Option<[f32; 4]> {
    if !is_readable_range(entity, 0x70) {
        return None;
    }
    // SAFETY: verified `[entity, entity + 0x70)` is committed & readable.
    let block = unsafe { std::slice::from_raw_parts(entity as *const u8, 0x70) };
    let f = |off: usize| -> Option<f32> {
        Some(f32::from_le_bytes(
            block.get(off..off + 4)?.try_into().ok()?,
        ))
    };
    let col = |off: usize| -> Option<[f32; 3]> { Some([f(off)?, f(off + 4)?, f(off + 8)?]) };
    let (c0, c1, c2) = (col(0x40)?, col(0x50)?, col(0x60)?);
    // Reject anything that is not close to a rotation (unit, orthogonal columns).
    let len = |c: [f32; 3]| (c[0] * c[0] + c[1] * c[1] + c[2] * c[2]).sqrt();
    let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    if [c0, c1, c2].iter().any(|&c| (len(c) - 1.0).abs() > 0.05)
        || dot(c0, c1).abs() > 0.05
        || dot(c0, c2).abs() > 0.05
        || dot(c1, c2).abs() > 0.05
    {
        return None;
    }
    quat_from_rotation_columns(c0, c1, c2)
}

/// Pose of the vehicle the local player drove at the previous state send.
#[derive(Clone, Copy, Debug)]
pub struct LocalVehicleMotion {
    pub ptr: usize,
    pub at: Instant,
    pub pos: [f32; 3],
    pub rot_quat: [f32; 4],
    pub vel: [f32; 3],
    pub ang_vel: [f32; 3],
}

impl LocalVehicleMotion {
    /// Velocity and angular velocity from the previous pose to this one, lightly smoothed. Falls
    /// back to `fallback_vel` and zero spin after a vehicle change, a long gap or a teleport.
    pub fn velocities_to(
        &self,
        ptr: usize,
        now: Instant,
        pos: [f32; 3],
        rot_quat: [f32; 4],
        fallback_vel: [f32; 3],
    ) -> ([f32; 3], [f32; 3]) {
        let dt = now.saturating_duration_since(self.at).as_secs_f32();
        let d = [
            pos[0] - self.pos[0],
            pos[1] - self.pos[1],
            pos[2] - self.pos[2],
        ];
        let dist_sq = d[0] * d[0] + d[1] * d[1] + d[2] * d[2];
        if ptr != self.ptr || !(0.005..=0.25).contains(&dt) || dist_sq > 25.0 * 25.0 {
            return (fallback_vel, [0.0; 3]);
        }
        let raw_vel = [d[0] / dt, d[1] / dt, d[2] / dt];
        let raw_ang = angular_velocity_between(self.rot_quat, rot_quat, dt);
        let blend = |prev: [f32; 3], raw: [f32; 3]| {
            let v = [
                prev[0] + (raw[0] - prev[0]) * 0.6,
                prev[1] + (raw[1] - prev[1]) * 0.6,
                prev[2] + (raw[2] - prev[2]) * 0.6,
            ];
            if v.iter().all(|c| c.is_finite()) {
                v
            } else {
                [0.0; 3]
            }
        };
        (blend(self.vel, raw_vel), blend(self.ang_vel, raw_ang))
    }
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

/// `true` when the foreground window belongs to this (game) process. `GetAsyncKeyState` is
/// global, so key and click polls must not count input typed into another app.
#[cfg(windows)]
pub(crate) fn game_window_is_foreground() -> bool {
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };
    let fg = unsafe { GetForegroundWindow() };
    let mut fg_pid = 0u32;
    !fg.is_null()
        && unsafe { GetWindowThreadProcessId(fg, &mut fg_pid) } != 0
        && fg_pid == unsafe { GetCurrentProcessId() }
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn poll_local_fire_input() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    const VK_LBUTTON: i32 = 0x01;
    game_window_is_foreground() && (unsafe { GetAsyncKeyState(VK_LBUTTON) } as u16 & 0x8000) != 0
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
fn poll_local_fire_input() -> bool {
    false
}

/// Reads local player pose, physics velocity (`PED_COMP_PHYSICS = 0x32` at `+0x620`), live weapon,
/// combat flags (`AIMING`/`DEAD`/`SPRINTING`/`CROUCHING`), and multi-seat vehicle occupancy
/// (`PED_COMP_VEHICLE = 0x47`, `PED_IN_VEHICLE_BIT = 0x20` at `+0x10`, `seat_idx = 0..=15`).
/// Starts watching the landing at a teleport's spot, and asks for the collision there.
fn start_landing_guard(
    rt: &mut AsiRuntime,
    title: DiscoveredTitle,
    pos: [f32; 3],
    heading: f32,
    now: Instant,
) {
    // SAFETY: main script tick thread with a valid `title`.
    let _ = unsafe { StandaloneWorldSync::engine_request_collision_at(title, pos) };
    rt.landing_guard = Some(crate::world_sync::LandingGuard::new(pos, heading, now));
}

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
        if let Some(comp32) = read_ped_component_ptr(
            base,
            ext,
            handle,
            PED_COMP_PHYSICS_SLOT,
            PED_PHYSICS_VEL_OFF + 12,
        ) && is_readable_range(comp32 + PED_PHYSICS_VEL_OFF, 12)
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
        // A `/gadget` item drawn straight into the hand is not in the weapon manager's table.
        let gadget = crate::world_sync::local_gadget();
        if gadget != 0
            && unsafe { crate::world_sync::engine_ped_holds_item(base, cv, handle, gadget) }
                == Some(true)
        {
            state.weapon_hash = gadget;
        }

        // 3. Multi-seat vehicle occupancy (`PED_IN_VEHICLE_BIT = 0x20` at `[comp47 + 0x10]`, `veh_ptr` at `+0x898`)
        //    with fallback to `PED_COMP_VEH_ALT_SLOT = 0x46` (`+0xdb2` flag, `+0xda0` ptr).
        let mut seated_veh: Option<usize> = None;
        if let Some(comp47) = read_ped_component_ptr(
            base,
            ext,
            handle,
            PED_COMP_VEHICLE_SLOT,
            PED_VEHICLE_PTR_OFF + 8,
        ) && read_u8_safe(comp47 + PED_VEHICLE_FLAGS_OFF)
            .is_some_and(|flags| (flags & PED_IN_VEHICLE_BIT) != 0)
            && let Some(veh_ptr) = read_u64_safe(comp47 + PED_VEHICLE_PTR_OFF).map(untag_ptr)
            && veh_ptr != 0
            && read_u8_safe(veh_ptr + ENTITY_TYPE_OFF) == Some(ENTITY_TYPE_VEHICLE)
        {
            seated_veh = Some(veh_ptr);
        }
        if seated_veh.is_none()
            && let Some(comp46) = read_ped_component_ptr(
                base,
                ext,
                handle,
                PED_COMP_VEH_ALT_SLOT,
                PED_VEH_ALT_FLAG_OFF + 1,
            )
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
    crate::mouse_sens::set_armed_on_foot(
        !in_vehicle
            && !crate::overlay_d3d12::is_gameplay_input_suppressed()
            && crate::world_sync::normalize_weapon_hash(state.weapon_hash) != 0,
    );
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

    #[test]
    fn the_voice_route_follows_the_server_bags() {
        let s = |v: &str| BagValue::Str(v.to_owned());
        assert_eq!(
            voice_channel_from_bags(Some(&s("shout")), Some(&BagValue::Int(42))),
            (Some(VoiceRange::Shout), Some(42))
        );
        assert_eq!(
            voice_channel_from_bags(Some(&s(" Whisper ")), Some(&BagValue::Float(7.0))),
            (Some(VoiceRange::Whisper), Some(7))
        );
        // Radio off when the bag is cleared; unknown or malformed values change nothing.
        assert_eq!(
            voice_channel_from_bags(Some(&s("loud")), Some(&BagValue::Null)),
            (None, Some(0))
        );
        assert_eq!(
            voice_channel_from_bags(None, Some(&BagValue::Int(-1))),
            (None, None)
        );
        assert_eq!(
            voice_channel_from_bags(None, Some(&BagValue::Float(1.5))),
            (None, None)
        );
    }

    #[test]
    fn a_healthy_host_tick_keeps_the_network_thread_quiet() {
        let now = Instant::now();
        let fresh = Some(now);
        let stale = now.checked_sub(Duration::from_millis(200));
        // Host ABI callback or call-site hook, ticking: no background polling.
        assert!(!script_tick_stalled(true, fresh, now));
        // Ticking source that stalled (loading screen, hitch), or never ticked: poll.
        assert!(script_tick_stalled(true, stale, now));
        assert!(script_tick_stalled(true, None, now));
        // No tick source at all: always poll.
        assert!(script_tick_stalled(false, fresh, now));
    }

    #[test]
    fn switching_servers_tears_down_the_old_session() {
        let mut rt = AsiRuntime::new();
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        rt.transport
            .connect(&silent.local_addr().unwrap().to_string(), "Old", 1)
            .unwrap();
        rt.join_ready = true;
        rt.local_downed = true;
        rt.pending_respawn = None;
        rt.server_join_spawn = Some(([1.; 3], 0.));
        rt.install_transport(ClientTransport::new(), "switching server");
        // The old world is torn down on the next in-play tick, not left for the new server.
        assert!(rt.pending_despawn_all);
        assert!(!rt.join_ready);
        assert!(!rt.local_downed);
        assert!(rt.server_join_spawn.is_none());
        // A first connection has no session to end.
        let mut fresh = AsiRuntime::new();
        fresh.install_transport(ClientTransport::new(), "connect");
        assert!(!fresh.pending_despawn_all);
    }

    #[test]
    fn review_failed_switch_keeps_current_destination() {
        let mut rt = AsiRuntime::new();
        rt.last_connected_endpoint = "current".into();
        rt.character_locked = true;
        let old_server = rt.config.server.clone();
        let current = CONNECT_REQUEST.load(Ordering::SeqCst);
        assert!(!finish_connect(
            &mut rt,
            current,
            "failed".into(),
            "test",
            1,
            Err("offline".into())
        ));
        assert_eq!(rt.last_error.as_deref(), Some("offline"));
        assert!(!finish_connect(
            &mut rt,
            current.wrapping_sub(1),
            "late".into(),
            "test",
            1,
            Ok(ClientTransport::new())
        ));
        assert_eq!(rt.last_connected_endpoint, "current");
        assert_eq!(rt.config.server, old_server);
        assert!(rt.character_locked);
    }

    #[test]
    fn review_timeout_discards_session_commands_and_spawn_targets() {
        let mut rt = AsiRuntime::new();
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        rt.transport.set_timeouts(Duration::ZERO, Duration::ZERO);
        rt.transport
            .connect(&silent.local_addr().unwrap().to_string(), "Timeout", 1)
            .unwrap();
        rt.pending_console_commands.push("private", Instant::now());
        rt.server_join_spawn = Some(([1.; 3], 0.));
        rt.last_respawn_exec = Some((Instant::now(), [2.; 3], 0.));
        rt.death_loop_fix = rt.last_respawn_exec;
        poll_transport_and_events(&mut rt);
        assert_eq!(rt.transport.status(), ConnectionStatus::Disconnected);
        assert!(rt.pending_console_commands.is_empty());
        assert!(rt.server_join_spawn.is_none());
        assert!(rt.last_respawn_exec.is_none());
        assert!(rt.death_loop_fix.is_none());
    }

    #[test]
    fn only_our_own_respawn_moves_us() {
        let respawn = ServerRespawn {
            player_id: PlayerId(2),
            pos: [-5329.7, 3437.0, 67.0],
            heading: 0.0,
            ped_model: 0x682F_7549_0EDA_43FB,
            health: 100.0,
        };
        assert!(server_respawn_is_ours(Some(PlayerId(2)), &respawn));
        assert!(!server_respawn_is_ours(Some(PlayerId(1)), &respawn));
        assert!(!server_respawn_is_ours(None, &respawn));
    }

    #[test]
    fn console_giveweapon_payload_gives_the_weapon_hash() {
        assert_eq!(
            parse_admin_weapon_hash(br#"{"weapon_hash":453432689}"#),
            Some(453_432_689)
        );
        let spawned = |owner: i64| {
            let mut m = std::collections::BTreeMap::new();
            m.insert("owner".to_string(), ScriptValue::Int(owner));
            m.insert("x".to_string(), ScriptValue::Float(-5286.4));
            m.insert("y".to_string(), ScriptValue::Float(3491.3));
            m.insert("z".to_string(), ScriptValue::Int(66));
            vec![ScriptValue::Map(m)]
        };
        assert_eq!(
            own_vehicle_spawn_pos(&spawned(18), PlayerId(18)),
            Some([-5286.4, 3491.3, 66.0])
        );
        assert_eq!(own_vehicle_spawn_pos(&spawned(19), PlayerId(18)), None);
        assert_eq!(own_vehicle_spawn_pos(&[], PlayerId(18)), None);
        assert_eq!(parse_admin_weapon_hash(br#"{"weapon_hash": 7}"#), Some(7));
        assert_eq!(parse_admin_weapon_hash(br#"{"weapon_hash":0}"#), None);
        assert_eq!(parse_admin_weapon_hash(b"{}"), None);
    }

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
        assert!(
            !is_mp_enabled(None),
            "test requires AMERICASM_MP/CTA_MP/LARP_MP unset"
        );
        assert!(init_host_abi(abi(None)));
        let _ = americasm_hook::TrampolineMem::allocate_and_seal(near_target, &[0xC3]);
        assert_eq!(
            TICK_REGS.load(Ordering::Relaxed),
            0,
            "tick cb registered in SP"
        );
        assert_eq!(
            NEAR_ALLOCS.load(Ordering::Relaxed),
            0,
            "near_alloc wired in SP"
        );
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
            stream_content: crate::discovery::ResolvedStreamContent::default(),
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
