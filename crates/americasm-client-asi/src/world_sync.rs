//! Standalone AOB-resolved world synchronization for `americasm.asi`:
//! - Remote player ped lifecycle (`CreatePed`, `PostCreate`, valid handle/vtable guard,
//!   ground-Z preservation, fast `r9b = 0` step, idle-skip + distance cadence, clean despawn)
//! - Remote vehicle 6-DOF lifecycle (`CreateVehicle`, `PostCreateFinalize`, `QueueAdd`,
//!   `CVehicle::SetMatrix` / `SetPosition`, clean despawn)
//! - Server-authoritative clock & weather sync (`CClock::SetTime`, `g_ClockScriptPaused`,
//!   `CWeather::FindIndex` / `ForceNow` / `SetOverTime`, clean release on disconnect)

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::process_mem::{ProcessMemory, SelfProcessMemory};

/// Wire flag bit requesting server-side OneSync ambient street vehicle promotion (`owner = NONE`).
pub const VEHICLE_FLAG_AMBIENT_PROMOTE: u16 = 0x8000;

static BLOCK_AMBIENT_VEHICLES: AtomicBool = AtomicBool::new(false);

thread_local! {
    static IN_MP_VEHICLE_SPAWN: Cell<bool> = const { Cell::new(false) };
}

/// Enables or disables blocking of local random engine vehicle spawns (`CVehicleFactory::CreateVehicle + 8`).
pub fn set_block_ambient_vehicles(block: bool) {
    BLOCK_AMBIENT_VEHICLES.store(block, Ordering::Release);
}

/// Returns `true` when the ambient vehicle gate hook should suppress a non-MP vehicle spawn.
#[inline]
pub fn should_block_ambient_vehicle_spawn() -> bool {
    BLOCK_AMBIENT_VEHICLES.load(Ordering::Acquire) && !IN_MP_VEHICLE_SPAWN.with(Cell::get)
}

struct MpVehSpawnGuard;
impl MpVehSpawnGuard {
    fn enter() -> Self {
        IN_MP_VEHICLE_SPAWN.with(|c| c.set(true));
        Self
    }
}
impl Drop for MpVehSpawnGuard {
    fn drop(&mut self) {
        IN_MP_VEHICLE_SPAWN.with(|c| c.set(false));
    }
}

/// Pre-streamed `(fw_model_id, var12)` payload armed strictly for the duration of
/// `step_local_model_swap`'s `CGame::CreatePlayer` call so `world_create_player_sync_req_site`
/// (`0x0267399c` -> `0x05bafa20`) bypasses RAGE9's synchronous `LoadAllRequestedObjects` flush
/// (which triggers an `int3` assertion at `title+0x009d9c1f` when invoked from `on_script_tick`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct PreloadedLocalSwapPayload {
    fw_model_id: u32,
    var12: [u8; 12],
    bypassed: bool,
}

static LOCAL_SWAP_PRELOAD_ARMED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static PRELOADED_LOCAL_SWAP: Cell<Option<PreloadedLocalSwapPayload>> = const { Cell::new(None) };
}

struct LocalSwapPreloadGuard;

impl LocalSwapPreloadGuard {
    fn arm(fw_model_id: u32, var12: [u8; 12]) -> Self {
        PRELOADED_LOCAL_SWAP.with(|c| {
            c.set(Some(PreloadedLocalSwapPayload {
                fw_model_id,
                var12,
                bypassed: false,
            }));
        });
        LOCAL_SWAP_PRELOAD_ARMED.store(true, Ordering::Release);
        Self
    }

    fn was_bypassed(&self) -> bool {
        PRELOADED_LOCAL_SWAP.with(|c| c.get().is_some_and(|p| p.bypassed))
    }
}

impl Drop for LocalSwapPreloadGuard {
    fn drop(&mut self) {
        LOCAL_SWAP_PRELOAD_ARMED.store(false, Ordering::Release);
        PRELOADED_LOCAL_SWAP.with(|c| c.set(None));
    }
}

/// Returns `true` when a `PedVariation12` has no concrete outfit hash (`var12[0..4] == 0`),
/// meaning `0x05bafa20` would otherwise invoke the PRNG outfit picker (`0x0075f0e0`) and
/// force a synchronous `LoadAllRequestedObjects` flush.
#[inline]
pub fn var12_needs_random_outfit(var12: &[u8; 12]) -> bool {
    u32::from_le_bytes([var12[0], var12[1], var12[2], var12[3]]) == 0
}

/// Applies the preloaded local-swap bypass to the `world_create_player_sync_req_site` register
/// snapshot (`RCX = out_req`, `EDX = fw_model_id`, `R8 = var12_ptr`).
///
/// # Safety
/// When armed with a matching `fw_model_id`, `regs.rcx` must point to at least `0x18` writable
/// bytes (`PedModelRequestBuf`) and `regs.r8` must point to at least `12` writable bytes (`var12`).
unsafe fn apply_create_player_sync_req_bypass(regs: &mut americasm_hook::HookRegs) -> bool {
    let Some(mut payload) = PRELOADED_LOCAL_SWAP.with(Cell::get) else {
        return false;
    };
    if (regs.rdx as u32) != payload.fw_model_id {
        return false;
    }
    let out_req = regs.rcx as usize;
    let var12_ptr = regs.r8 as usize;
    if out_req < MIN_USER_ADDR || var12_ptr < MIN_USER_ADDR {
        return false;
    }
    // Zero `out_req` so `world_create_player`'s epilogue (`0x5da07d0` -> `0x52d56f0`) sees
    // `slot == 0` and safely no-ops while `step_local_model_swap`'s own `swap.req` pins the
    // streamed assets across `CreatePedWithVar`.
    // SAFETY: Caller (`world_create_player`) passes stack-allocated `[rsp+0x68]` (0x18B) and
    // `[rsp+0x58]` (12B), both verified above `MIN_USER_ADDR`.
    unsafe {
        std::ptr::write_bytes(out_req as *mut u8, 0, std::mem::size_of::<PedModelRequestBuf>());
        std::ptr::copy_nonoverlapping(payload.var12.as_ptr(), var12_ptr as *mut u8, 12);
    }
    regs.rax = regs.rcx;
    regs.skip_call = 1;
    payload.bypassed = true;
    PRELOADED_LOCAL_SWAP.with(|c| c.set(Some(payload)));
    true
}

/// Skippable call-site hook installed at `world_create_player_sync_req_site` (`0x0267399c` ->
/// `0x05bafa20`). Passes through untouched for native game boot; during `step_local_model_swap`,
/// injects our already-streamed `(fw_model_id, var12)` and skips `0x05bafa20` so RAGE9 never
/// invokes synchronous `CStreaming::LoadAllRequestedObjects` (`0x01c82b20`) mid-script-tick.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn on_create_player_sync_req_before(
    regs: *mut americasm_hook::HookRegs,
    _user_data: usize,
) {
    if !LOCAL_SWAP_PRELOAD_ARMED.load(Ordering::Acquire) || regs.is_null() {
        return;
    }
    americasm_hook::ffi_guard("world_create_player_sync_req", (), || {
        // SAFETY: `regs` is a valid non-null 16-byte aligned `HookRegs` frame from `americasm-hook`.
        let r = unsafe { &mut *regs };
        let _ = unsafe { apply_create_player_sync_req_bypass(r) };
    });
}

use americasm_proto::{
    ActionSyncError, AnimSync, BagTarget, BagValue, DoorState, EntityAttachmentEdge, NetEntityId,
    PlayerId, PlayerState, StateBagStore, VehiclePhysicsStateV2, VehicleState, WorldEnvState,
    player_flags, vehicle_flags,
};

use crate::discovery::{
    DiscoveredTitle, ResolvedCombatVehicleSync, ResolvedExtendedSync, ResolvedHostCore,
    ResolvedWorld3dSync, ResolvedWorldSync, is_readable_range, is_writable_range,
};
use crate::runtime::untag_ptr;

const MIN_USER_ADDR: usize = 0x1_0000;
const MAX_USER_ADDR: usize = 0x0000_7fff_ffff_ffff;
const WORLD_SECTOR_SCALE: f32 = 32.0;
pub const INVALID_MODEL_ID: u32 = 0x003f_ffff;
pub const ENTITY_TYPE_VEHICLE: u8 = 2;
pub const ENTITY_TYPE_PED: u8 = 3;
pub const ENTITY_TYPE_OFF: usize = 0x30;
pub const ENTITY_HANDLE_OFF: usize = 0x9c;
pub const WEAPON_UNARMED_HASH: u32 = 0xa271_9263;
pub const PED_COMP_PHYSICS_SLOT: usize = 0x32;
pub const PED_PHYSICS_VEL_OFF: usize = 0x620;
pub const PED_COMP_VEHICLE_SLOT: usize = 0x47;
pub const PED_VEHICLE_FLAGS_OFF: usize = 0x10;
pub const PED_IN_VEHICLE_BIT: u8 = 0x20;
pub const PED_VEHICLE_PTR_OFF: usize = 0x898;
pub const MAX_VEHICLE_SEAT_IDX: i8 = 15;
pub const PLAYER_SPRINT_SPEED_MPS: f32 = 4.6;
const PED_WEAPON_EQUIPPED_HASH_OFF: usize = 0x368;
const VEH_SEATS_ARRAY_OFF: usize = 0x40;
const VEH_SEATS_STRIDE: usize = 0x08;
const MODEL_INFO_TYPE_OFF: usize = 0x99;
const MODEL_TYPE_MASK: u8 = 0x07;
const MODEL_TYPE_VEHICLE: u8 = 5;
const MODEL_TYPE_PED: u8 = 6;
const MODEL_REQ_TIMEOUT: Duration = Duration::from_secs(10);
const SPAWN_FAIL_COOLDOWN: Duration = Duration::from_secs(1);

/// Vehicle interpolation buffer render delay (`100 ms` ring buffer for smooth 25–30 Hz playback).
pub const VEH_INTERP_DELAY_MS: u64 = 100;

/// Maximum bounded dead-reckoning horizon for vehicles when network snapshots stall (`250 ms`).
pub const VEH_DEAD_RECKON_MAX_MS: u64 = 250;

/// Orientation correction deadzone (`0.08 rad` ~ 4.58 deg) eliminating micro-rotation jitter on
/// interpolated synced vehicles.
pub const VEH_ORIENT_DEADZONE_RAD: f32 = 0.08;

/// Fixed ring-buffer capacity for [`VehicleInterpBuffer`] (zero per-tick heap allocations).
pub const VEH_INTERP_RING_CAP: usize = 16;

/// Explicit neutral relationship group assigned on remote ped spawn (`REL_NO_RELATIONSHIP`).
const REL_GROUP_NO_RELATIONSHIP_HASH: u32 = 0x252f_f97d;
/// `CPedConfigFlags` flag 121 (`CanAttackFriendly`: `byte [comp40 + 0x1f] |= 0x02`).
const PED_CONFIG_FLAGS_CAN_ATTACK_FRIENDLY_OFF: usize = 0x1f;
const PED_CONFIG_FLAGS_CAN_ATTACK_FRIENDLY_BIT: u8 = 0x02;
/// `CPedEventGroup` combat/damage reaction exempt bit (`[comp1a + 0xd60] |= 0x02`).
const EVENT_GROUP_COMBAT_REACTION_EXEMPT_OFF: usize = 0xd60;
const EVENT_GROUP_COMBAT_REACTION_EXEMPT_BIT: u8 = 0x02;
/// `CPedIntelligence::m_TaskTreePed` offset (`[intel + 0x650]`) & `m_Tasks[6]` (`[tree + 0x20]`).
const INTEL_TASK_TREE_PED_OFF: usize = 0x650;
const TASK_TREE_TASKS_ARRAY_OFF: usize = 0x20;
const PED_HANDLE_TYPE_MASK: u32 = 0x003e_0000;
const PED_HANDLE_TYPE_PED: u32 = 0x0006_0000;

/// Verified clear-sky weather catalog hash for fallback normalization of `CLEAR`/`EXTRASUNNY`.
pub const WEATHER_CLEAR_FALLBACK_HASH: u32 = 0x000b_4d9c;
const WEATHER_CLEAR_LEGACY_HASH: u32 = 0x36a8_3d84;

/// Maximum MetaPed equipped variation categories considered valid before bailing out on
/// non-MetaPed / malformed NPC models.
pub const MAX_METAPED_EQUIPPED_CATS: u32 = 64;

/// State bag key used for synced character clothing & appearance JSON (`BagTarget::Player(pid)`).
pub const CHARACTER_APPEARANCE_BAG_KEY: &str = "character:appearance";

/// State bag key used for replicated server-authoritative `WorldProp` metadata (`BagTarget::Entity(id)`).
pub const WORLD_PROP_META_BAG_KEY: &str = "prop:meta";

/// State bag key used for replicated server-authoritative `ServerPed` metadata (`BagTarget::Entity(id)`).
pub const SERVER_PED_META_BAG_KEY: &str = "ped:meta";

/// Client-side tracked replicated `ServerPed` decoded from `BagTarget::Entity(id)` `"ped:meta"`.
#[derive(Clone, Debug, PartialEq)]
pub struct ReplicatedServerPed {
    pub net_id: NetEntityId,
    pub model_hash: u64,
    pub pos: [f32; 3],
    pub heading: f32,
    pub frozen: bool,
    pub invincible: bool,
    pub routing_bucket: u32,
    pub scenario: String,
    pub owner_resource: String,
    pub meta_json: String,
}

/// Parsed clothing & appearance descriptor decoded from `character:appearance` state bag JSON.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedAppearance {
    pub ped_model: u64,
    pub hair_style: u16,
    pub hair_color: u8,
    pub beard_style: u16,
    pub top_drawable: u16,
    pub top_texture: u8,
    pub pants_drawable: u16,
    pub pants_texture: u8,
    pub shoes_drawable: u16,
    pub shoes_texture: u8,
    pub accessories_drawable: u16,
    pub accessories_texture: u8,
    pub hair_item_hash: u32,
    pub hair_color_item_hash: u32,
    pub beard_item_hash: u32,
    pub eyebrows_item_hash: u32,
    pub top_item_hash: u32,
    pub pants_item_hash: u32,
    pub shoes_item_hash: u32,
    pub accessory_item_hash: u32,
    pub body_chest: Option<f32>,
    pub body_belly: Option<f32>,
    pub body_muscle: Option<f32>,
    pub body_hip: Option<f32>,
    pub body_shoulder: Option<f32>,
}

/// Converts a [`ParsedAppearance`] (from Character Creator preview or synced `character:appearance`
/// state bag JSON) into a deterministic [`crate::metaped_wardrobe::WardrobeRequest`] with exact
/// 32-bit RAGE9 wardrobe hashes and optional body-shape sliders.
pub fn parsed_appearance_to_wardrobe_request(
    app: &ParsedAppearance,
) -> crate::metaped_wardrobe::WardrobeRequest {
    use crate::metaped_wardrobe::{
        BodyShapeSliders, WardrobeRequest, WardrobeSlot, item_at_slot_and_gender, model_gender,
    };
    let gender = model_gender(app.ped_model);
    let resolve_slot = |explicit: u32, idx: u16, slot: WardrobeSlot| -> u32 {
        if explicit != 0 {
            explicit
        } else if idx > 0 {
            item_at_slot_and_gender(slot, gender, usize::from(idx) - 1).map_or(0, |it| it.hash)
        } else {
            0
        }
    };
    let hashes = [
        resolve_slot(app.hair_item_hash, app.hair_style, WardrobeSlot::Hair),
        resolve_slot(
            app.hair_color_item_hash,
            u16::from(app.hair_color),
            WardrobeSlot::HairColor,
        ),
        resolve_slot(
            app.beard_item_hash,
            app.beard_style,
            WardrobeSlot::FacialHair,
        ),
        resolve_slot(
            app.eyebrows_item_hash,
            u16::from(app.top_texture),
            WardrobeSlot::Eyebrows,
        ),
        resolve_slot(app.top_item_hash, app.top_drawable, WardrobeSlot::Top),
        resolve_slot(app.pants_item_hash, app.pants_drawable, WardrobeSlot::Pants),
        resolve_slot(app.shoes_item_hash, app.shoes_drawable, WardrobeSlot::Shoes),
        resolve_slot(
            app.accessory_item_hash,
            app.accessories_drawable,
            WardrobeSlot::Accessory,
        ),
    ];
    let items: Vec<u32> = hashes.into_iter().filter(|&h| h != 0).collect();
    let muscle = app
        .body_muscle
        .or_else(|| crate::metaped_wardrobe::decode_body_slider_u8(app.pants_texture));
    let chest = app
        .body_chest
        .or_else(|| crate::metaped_wardrobe::decode_body_slider_u8(app.shoes_texture));
    let belly = app
        .body_belly
        .or_else(|| crate::metaped_wardrobe::decode_body_slider_u8(app.accessories_texture));
    WardrobeRequest {
        items,
        remove_items: Vec::new(),
        remove_categories: Vec::new(),
        body_shape: BodyShapeSliders {
            chest,
            belly,
            muscle,
            hip: app.body_hip,
            shoulder: app.body_shoulder,
        },
    }
}

/// Client-side tracked replicated `WorldProp` decoded from `BagTarget::Entity(id)` `"prop:meta"`.
#[derive(Clone, Debug, PartialEq)]
pub struct ReplicatedWorldProp {
    pub net_id: NetEntityId,
    pub model_hash: u64,
    pub pos: [f32; 3],
    pub heading: f32,
    pub frozen: bool,
    pub routing_bucket: u32,
    pub owner_resource: String,
    pub meta_json: String,
}

/// Parses the compact JSON emitted by `CharacterAppearance::to_state_bag_json()`.
pub fn parse_appearance_state_bag_json(json: &str) -> Option<ParsedAppearance> {
    let trimmed = json.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return None;
    }
    let mut out = ParsedAppearance::default();
    let mut found_any = false;

    if let Some(model_str) = extract_json_string(trimmed, "model") {
        let m = model_str
            .strip_prefix("0x")
            .or_else(|| model_str.strip_prefix("0X"))
            .and_then(|hex| u64::from_str_radix(hex, 16).ok())
            .or_else(|| model_str.parse::<u64>().ok());
        if let Some(val) = m {
            out.ped_model = val;
            found_any = true;
        }
    }
    if let Some((a, b)) = extract_json_u64_pair(trimmed, "hair") {
        out.hair_style = a.min(u64::from(u16::MAX)) as u16;
        out.hair_color = b.min(u64::from(u8::MAX)) as u8;
        found_any = true;
    }
    if let Some(v) = extract_json_u64(trimmed, "beard") {
        out.beard_style = v.min(u64::from(u16::MAX)) as u16;
        found_any = true;
    }
    if let Some((a, b)) = extract_json_u64_pair(trimmed, "top") {
        out.top_drawable = a.min(u64::from(u16::MAX)) as u16;
        out.top_texture = b.min(u64::from(u8::MAX)) as u8;
        found_any = true;
    }
    if let Some((a, b)) = extract_json_u64_pair(trimmed, "pants") {
        out.pants_drawable = a.min(u64::from(u16::MAX)) as u16;
        out.pants_texture = b.min(u64::from(u8::MAX)) as u8;
        found_any = true;
    }
    if let Some((a, b)) = extract_json_u64_pair(trimmed, "shoes") {
        out.shoes_drawable = a.min(u64::from(u16::MAX)) as u16;
        out.shoes_texture = b.min(u64::from(u8::MAX)) as u8;
        found_any = true;
    }
    if let Some((a, b)) = extract_json_u64_pair(trimmed, "acc") {
        out.accessories_drawable = a.min(u64::from(u16::MAX)) as u16;
        out.accessories_texture = b.min(u64::from(u8::MAX)) as u8;
        found_any = true;
    }

    found_any.then_some(out)
}

/// Parses replicated `WorldProp` `"prop:meta"` JSON produced by server `EntityAuthority`.
pub fn parse_world_prop_meta_json(net_id: NetEntityId, json: &str) -> Option<ReplicatedWorldProp> {
    let trimmed = json.trim();
    if !net_id.is_valid() || !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return None;
    }
    let model_hash = extract_json_string(trimmed, "model")
        .and_then(|s| {
            s.strip_prefix("0x")
                .or_else(|| s.strip_prefix("0X"))
                .and_then(|hex| u64::from_str_radix(hex, 16).ok())
                .or_else(|| s.parse::<u64>().ok())
        })
        .or_else(|| extract_json_u64(trimmed, "model"))?;
    if model_hash == 0 {
        return None;
    }
    let pos = extract_json_f32_triple(trimmed, "pos")?;
    if !pos.iter().all(|v| v.is_finite()) {
        return None;
    }
    let heading = extract_json_f32(trimmed, "heading")
        .filter(|v| v.is_finite())
        .unwrap_or(0.0);
    let frozen = extract_json_bool(trimmed, "frozen").unwrap_or(true);
    let routing_bucket = extract_json_u64(trimmed, "bucket")
        .map(|v| v.min(u64::from(u32::MAX)) as u32)
        .unwrap_or(0);
    let owner_resource = extract_json_string(trimmed, "res").unwrap_or_default();
    let meta_json = extract_json_string(trimmed, "meta").unwrap_or_default();

    Some(ReplicatedWorldProp {
        net_id,
        model_hash,
        pos,
        heading,
        frozen,
        routing_bucket,
        owner_resource,
        meta_json,
    })
}

/// Parses replicated `ServerPed` `"ped:meta"` JSON produced by server `EntityAuthority`.
pub fn parse_server_ped_meta_json(net_id: NetEntityId, json: &str) -> Option<ReplicatedServerPed> {
    let trimmed = json.trim();
    if !net_id.is_valid() || !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return None;
    }
    let model_hash = extract_json_string(trimmed, "model")
        .and_then(|s| {
            s.strip_prefix("0x")
                .or_else(|| s.strip_prefix("0X"))
                .and_then(|hex| u64::from_str_radix(hex, 16).ok())
                .or_else(|| s.parse::<u64>().ok())
        })
        .or_else(|| extract_json_u64(trimmed, "model"))?;
    if model_hash == 0 {
        return None;
    }
    let pos = extract_json_f32_triple(trimmed, "pos")?;
    if !pos.iter().all(|v| v.is_finite()) {
        return None;
    }
    let heading = extract_json_f32(trimmed, "heading")
        .filter(|v| v.is_finite())
        .unwrap_or(0.0);
    let frozen = extract_json_bool(trimmed, "frozen").unwrap_or(false);
    let invincible = extract_json_bool(trimmed, "invincible").unwrap_or(false);
    let routing_bucket = extract_json_u64(trimmed, "bucket")
        .map(|v| v.min(u64::from(u32::MAX)) as u32)
        .unwrap_or(0);
    let scenario = extract_json_string(trimmed, "scenario").unwrap_or_default();
    let owner_resource = extract_json_string(trimmed, "res").unwrap_or_default();
    let meta_json = extract_json_string(trimmed, "meta").unwrap_or_default();

    Some(ReplicatedServerPed {
        net_id,
        model_hash,
        pos,
        heading,
        frozen,
        invincible,
        routing_bucket,
        scenario,
        owner_resource,
        meta_json,
    })
}

fn find_json_field_value<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\":");
    let pos = json.find(&needle)?;
    Some(json[pos + needle.len()..].trim_start())
}

fn extract_json_string(json: &str, key: &str) -> Option<String> {
    let rest = find_json_field_value(json, key)?;
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Some(out),
            '\\' => {
                if let Some(esc) = chars.next() {
                    out.push(esc);
                }
            }
            c => out.push(c),
        }
    }
    None
}

fn extract_json_u64(json: &str, key: &str) -> Option<u64> {
    let rest = find_json_field_value(json, key)?;
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    rest[..end].parse::<u64>().ok()
}

fn extract_json_f32(json: &str, key: &str) -> Option<f32> {
    let rest = find_json_field_value(json, key)?;
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || matches!(c, '-' | '+' | '.' | 'e' | 'E')))
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    rest[..end].parse::<f32>().ok()
}

fn extract_json_bool(json: &str, key: &str) -> Option<bool> {
    let rest = find_json_field_value(json, key)?;
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

fn extract_json_u64_pair(json: &str, key: &str) -> Option<(u64, u64)> {
    let rest = find_json_field_value(json, key)?;
    let inner = rest.strip_prefix('[')?;
    let close = inner.find(']')?;
    let (a, b) = inner[..close].split_once(',')?;
    Some((a.trim().parse::<u64>().ok()?, b.trim().parse::<u64>().ok()?))
}

fn extract_json_f32_triple(json: &str, key: &str) -> Option<[f32; 3]> {
    let rest = find_json_field_value(json, key)?;
    let inner = rest.strip_prefix('[')?;
    let close = inner.find(']')?;
    let mut parts = inner[..close].split(',');
    let x = parts.next()?.trim().parse::<f32>().ok()?;
    let y = parts.next()?.trim().parse::<f32>().ok()?;
    let z = parts.next()?.trim().parse::<f32>().ok()?;
    Some([x, y, z])
}

/// Validates a `PED_COMP 0x07` (`ped_comp_variation_get`) pointer before touching MetaPed slots
/// so non-MetaPed NPC models skip clothing application cleanly without crashing.
pub fn is_metaped_variation_comp_valid(comp07_ptr: usize) -> bool {
    if !is_plausible_user_ptr(comp07_ptr) || !is_readable_range(comp07_ptr, 0x2d0) {
        return false;
    }
    // SAFETY: verified committed readable `[comp07_ptr, comp07_ptr + 0x2d0)`.
    let cat_count = unsafe { std::ptr::read_unaligned((comp07_ptr + 0x2c4) as *const u32) };
    let cat_array = unsafe { std::ptr::read_unaligned((comp07_ptr + 0x2c8) as *const u64) };
    if cat_count > MAX_METAPED_EQUIPPED_CATS {
        return false;
    }
    if cat_count > 0 && !is_plausible_user_ptr(untag_ptr(cat_array)) {
        return false;
    }
    true
}

/// MetaPed customization slot category mapped from RAGE9's live `g_metaped_item_tables` JOAAT hashes.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum MetapedSlotKind {
    Hair,
    Beard,
    Top,
    Bottom,
    Shoes,
    Accessories,
}

/// Classifies a RAGE9 MetaPed `category_hash` (`[item_entry + 0x18]`) into a Character Studio slot.
pub const fn classify_metaped_category(cat_hash: u32) -> Option<MetapedSlotKind> {
    match cat_hash {
        // `hair`
        0x864b_03ae => Some(MetapedSlotKind::Hair),
        // `beard`, `brows`
        0x44d2_709f | 0x7c50_ad43 => Some(MetapedSlotKind::Beard),
        // `top`, `upper`, `torso`, `coat`, `tank`
        0x4c5d_d09a | 0x3294_3af2 | 0x7ea8_c1d8 | 0xa13f_4d28 | 0x0404_4647 => {
            Some(MetapedSlotKind::Top)
        }
        // `bottom`, `lower`, `short`, `skirt`, `legs`
        0xeee0_a2b6 | 0x43ca_ca9b | 0x9d43_fee8 | 0x4856_abeb | 0x8650_f673 => {
            Some(MetapedSlotKind::Bottom)
        }
        // `shoes`, `shoe`, `boots`, `feet`
        0xd7c6_badd | 0xb68e_74bd | 0x777e_c6ef | 0x1889_d3b0 => Some(MetapedSlotKind::Shoes),
        // `hats`, `hat`, `headwear`, `glasses`, `eyewear`, `accessories`, `gloves`, `masks`, `mask`,
        // `watches`, `watch`, `necklaces`, `chain`, `bracelets`, `bags`, `neckwear`, `socks`
        0x9925_c067
        | 0x973d_e809
        | 0xf9ad_1a06
        | 0x05cb_9f45
        | 0x05e4_7ca6
        | 0x79d7_df96
        | 0xeabe_0032
        | 0x7505_ef42
        | 0xfaf8_f32f
        | 0x7fe8_4e9e
        | 0x446a_712a
        | 0x284f_1925
        | 0x238b_39d9
        | 0xe42f_a6f7
        | 0x6bc9_3976
        | 0x5fc2_9285
        | 0x7b42_0f92 => Some(MetapedSlotKind::Accessories),
        _ => None,
    }
}

/// Safely walks a RAGE9 MetaPed SwissTable (`g_metaped_item_tables[catalog_idx]`, stride `0x30`,
/// group size `0xd0`: 16 control bytes + 16 × 12-byte slots) through [`ProcessMemory`] and returns
/// sorted, deduplicated live `item_hash` values.
pub fn scan_metaped_item_table_items<M: ProcessMemory>(
    mem: &M,
    table_addr: usize,
    max_items: usize,
) -> Vec<u32> {
    if !is_plausible_user_ptr(table_addr) || max_items == 0 {
        return Vec::new();
    }
    if mem.read_u8(table_addr + 0x28) != Some(1) {
        return Vec::new();
    }
    let Some(num_groups) = mem
        .read_u32(table_addr + 0x18)
        .filter(|&n| n > 0 && n <= 4096)
    else {
        return Vec::new();
    };
    let Some(groups_raw) = mem.read_u64(table_addr + 0x20) else {
        return Vec::new();
    };
    let groups_ptr = untag_ptr(groups_raw);
    if !is_plausible_user_ptr(groups_ptr) {
        return Vec::new();
    }

    let mut out = Vec::new();
    for g in 0..(num_groups as usize) {
        let Some(group_addr) = groups_ptr.checked_add(g * 0xd0) else {
            break;
        };
        let Some(ctrl) = mem.read_array::<16>(group_addr) else {
            break;
        };
        for (slot_idx, &tag) in ctrl.iter().enumerate() {
            if (tag & 0x80) != 0 {
                continue;
            }
            if let Some(hash) = mem
                .read_u32(group_addr + 0x10 + slot_idx * 12)
                .filter(|&h| h != 0)
            {
                out.push(hash);
                if out.len() >= max_items {
                    break;
                }
            }
        }
        if out.len() >= max_items {
            break;
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Cached live RAGE9 MetaPed item hashes bucketed by Character Studio category.
#[derive(Clone, Debug, Default)]
pub struct MetapedCatalogCache {
    pub hair: Vec<u32>,
    pub beard: Vec<u32>,
    pub tops: Vec<u32>,
    pub bottoms: Vec<u32>,
    pub shoes: Vec<u32>,
    pub accessories: Vec<u32>,
    pub fallback_items: Vec<u32>,
}

impl MetapedCatalogCache {
    /// Resolves a 1-based UI stepper index (`1..=N`) into a real live RAGE9 MetaPed `item_hash`.
    /// Values `> 0xFFFF` are treated as raw 32-bit hashes directly; `0` means unset/default.
    pub fn resolve_item_hash(&self, kind: MetapedSlotKind, raw_id: u32) -> Option<u32> {
        if raw_id == 0 {
            return None;
        }
        if raw_id > u32::from(u16::MAX) {
            return Some(raw_id);
        }
        let bucket = match kind {
            MetapedSlotKind::Hair => &self.hair,
            MetapedSlotKind::Beard => &self.beard,
            MetapedSlotKind::Top => &self.tops,
            MetapedSlotKind::Bottom => &self.bottoms,
            MetapedSlotKind::Shoes => &self.shoes,
            MetapedSlotKind::Accessories => &self.accessories,
        };
        let list = if !bucket.is_empty() {
            bucket
        } else if !self.fallback_items.is_empty() {
            &self.fallback_items
        } else {
            return None;
        };
        let idx = (raw_id as usize - 1) % list.len();
        Some(list[idx])
    }
}

static METAPED_CATALOG_CACHE: std::sync::OnceLock<std::sync::Mutex<Option<MetapedCatalogCache>>> =
    std::sync::OnceLock::new();

unsafe fn ensure_metaped_catalog_loaded(
    base: usize,
    w3d: &ResolvedWorld3dSync,
) -> Option<MetapedCatalogCache> {
    let cell = METAPED_CATALOG_CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(guard) = cell.try_lock()
        && let Some(ref cached) = *guard
    {
        return Some(cached.clone());
    }
    let (Some(tables_rva), Some(find_rva)) = (w3d.g_metaped_item_tables, w3d.metaped_find_item)
    else {
        return None;
    };
    let mem = SelfProcessMemory::new();
    let tables_base = untag_ptr(mem.read_u64(base + tables_rva)?);
    if !is_plausible_user_ptr(tables_base) {
        return None;
    }
    let all_hashes = scan_metaped_item_table_items(&mem, tables_base, 8192);
    if all_hashes.is_empty() {
        return None;
    }

    type FindItemFn = unsafe extern "C" fn(u8, u32) -> *const u8;
    let find_item: FindItemFn = unsafe { std::mem::transmute(base + find_rva) };

    let mut cache = MetapedCatalogCache::default();
    for &item_hash in &all_hashes {
        let mut cur_hash = item_hash;
        let mut cat_hash = 0u32;
        for _ in 0..4 {
            let entry = untag_ptr(unsafe { find_item(0, cur_hash) } as u64);
            if !is_plausible_user_ptr(entry) {
                break;
            }
            if let Some(ch) = mem.read_u32(entry + 0x18).filter(|&v| v != 0) {
                cat_hash = ch;
                break;
            }
            let Some(parent) = mem.read_u32(entry + 0x04).filter(|&v| v != 0 && v != cur_hash)
            else {
                break;
            };
            cur_hash = parent;
        }
        if let Some(slot) = classify_metaped_category(cat_hash) {
            match slot {
                MetapedSlotKind::Hair => cache.hair.push(item_hash),
                MetapedSlotKind::Beard => cache.beard.push(item_hash),
                MetapedSlotKind::Top => cache.tops.push(item_hash),
                MetapedSlotKind::Bottom => cache.bottoms.push(item_hash),
                MetapedSlotKind::Shoes => cache.shoes.push(item_hash),
                MetapedSlotKind::Accessories => cache.accessories.push(item_hash),
            }
        } else if cache.fallback_items.len() < 256 {
            cache.fallback_items.push(item_hash);
        }
    }

    crate::diag_log::log(
        "metaped_catalog_loaded",
        &format!(
            "total={} hair={} beard={} tops={} bottoms={} shoes={} acc={} fallback={}",
            all_hashes.len(),
            cache.hair.len(),
            cache.beard.len(),
            cache.tops.len(),
            cache.bottoms.len(),
            cache.shoes.len(),
            cache.accessories.len(),
            cache.fallback_items.len()
        ),
    );

    if let Ok(mut guard) = cell.lock() {
        *guard = Some(cache.clone());
    }
    Some(cache)
}

#[repr(C, align(16))]
struct Var12Aligned([u8; 16]);

/// Applies synced `character:appearance` clothing & hair indices to a live ped using AOB-resolved
/// MetaPed / component variation symbols with strict bounds checks.
///
/// # Safety
/// Must run on the game's main script tick thread with a valid `ped_ptr`.
pub unsafe fn engine_apply_ped_appearance(
    base: usize,
    w3d: &ResolvedWorld3dSync,
    ped_ptr: usize,
    ped_handle: u32,
    app: &ParsedAppearance,
) -> bool {
    if !is_plausible_user_ptr(base) || !is_plausible_user_ptr(ped_ptr) || ped_handle == 0 {
        return false;
    }
    if let Some(var_get_rva) = w3d.ped_comp_variation_get {
        type CompVarGetFn = unsafe extern "C" fn(u32) -> *mut u8;
        let get_var: CompVarGetFn = unsafe { std::mem::transmute(base + var_get_rva) };
        let comp07 = untag_ptr(unsafe { get_var(ped_handle) } as u64);
        if !is_metaped_variation_comp_valid(comp07) {
            return false;
        }
    } else if w3d.ped_set_component_variation.is_none() {
        return false;
    }

    if let Some(set_comp_rva) = w3d.ped_set_component_variation {
        type SetCompVarFn = unsafe extern "C" fn(*mut u8, u32, u32, u32, u32);
        let set_comp: SetCompVarFn = unsafe { std::mem::transmute(base + set_comp_rva) };
        let slots: [(u32, u16, u8); 6] = [
            (2, app.hair_style, app.hair_color),
            (1, app.beard_style, app.hair_color),
            (11, app.top_drawable, app.top_texture),
            (4, app.pants_drawable, app.pants_texture),
            (6, app.shoes_drawable, app.shoes_texture),
            (7, app.accessories_drawable, app.accessories_texture),
        ];
        for (comp_id, drawable, texture) in slots {
            if drawable > 0 || texture > 0 {
                unsafe {
                    set_comp(
                        ped_ptr as *mut u8,
                        comp_id,
                        u32::from(drawable),
                        u32::from(texture),
                        0,
                    );
                }
            }
        }
        return true;
    }

    let (Some(build_rva), Some(apply_rva)) = (
        w3d.metaped_build_var12_item,
        w3d.ped_stream_and_apply_var12,
    ) else {
        return false;
    };
    let catalog = unsafe { ensure_metaped_catalog_loaded(base, w3d) };
    type BuildVar12Fn = unsafe extern "C" fn(*mut u8, u32, u8, u32);
    type StreamApplyVar12Fn =
        unsafe extern "C" fn(*mut u8, *mut u8, u8, *const u8, u8, *const [f32; 4]);
    let build_var12: BuildVar12Fn = unsafe { std::mem::transmute(base + build_rva) };
    let apply_var12: StreamApplyVar12Fn = unsafe { std::mem::transmute(base + apply_rva) };

    let zero_vec = Vec4Aligned([0.0; 4]);
    let mut applied_any = false;
    let pairs: [(MetapedSlotKind, u32); 6] = [
        (MetapedSlotKind::Hair, u32::from(app.hair_style)),
        (MetapedSlotKind::Beard, u32::from(app.beard_style)),
        (MetapedSlotKind::Top, u32::from(app.top_drawable)),
        (MetapedSlotKind::Bottom, u32::from(app.pants_drawable)),
        (MetapedSlotKind::Shoes, u32::from(app.shoes_drawable)),
        (
            MetapedSlotKind::Accessories,
            u32::from(app.accessories_drawable),
        ),
    ];
    for (slot_kind, raw_id) in pairs {
        let Some(item_hash) = (if let Some(ref cat) = catalog {
            cat.resolve_item_hash(slot_kind, raw_id)
        } else if raw_id > u32::from(u16::MAX) {
            Some(raw_id)
        } else {
            None
        }) else {
            continue;
        };
        if let Some(find_rva) = w3d.metaped_find_item {
            type FindItemFn = unsafe extern "C" fn(u8, u32) -> *const u8;
            let find_item: FindItemFn = unsafe { std::mem::transmute(base + find_rva) };
            let entry = untag_ptr(unsafe { find_item(0, item_hash) } as u64);
            if !is_plausible_user_ptr(entry) {
                continue;
            }
        } else {
            continue;
        }
        let mut var12 = Var12Aligned([0u8; 16]);
        let mut out_handle = Var12Aligned([0u8; 16]);
        unsafe {
            build_var12(var12.0.as_mut_ptr(), item_hash, 0, 0);
            var12.0[0x0a] = 0x0f;
            apply_var12(
                out_handle.0.as_mut_ptr(),
                ped_ptr as *mut u8,
                1,
                var12.0.as_ptr(),
                0,
                &zero_vec.0,
            );
        }
        applied_any = true;
    }
    applied_any
}

/// Applies or stops a synced emote (`WorldSyncEvent::AnimSync`) on a live ped via AOB-resolved
/// animation/task symbols (zero hardcoded RVAs; graceful no-op if unavailable).
///
/// # Safety
/// Must run on the game's main script tick thread with a valid `ped_ptr`.
pub unsafe fn engine_apply_ped_anim(
    base: usize,
    w3d: &ResolvedWorld3dSync,
    ext: &ResolvedExtendedSync,
    ped_ptr: usize,
    ped_handle: u32,
    anim: &AnimSync,
) -> bool {
    if !is_plausible_user_ptr(base) || !is_plausible_user_ptr(ped_ptr) || ped_handle == 0 {
        return false;
    }
    let is_stop = anim.dict_hash == 0 || anim.clip_hash == 0;
    if is_stop {
        if let Some(stop_rva) = w3d.ped_stop_anim {
            type StopAnimFn = unsafe extern "C" fn(*mut u8);
            let stop_fn: StopAnimFn = unsafe { std::mem::transmute(base + stop_rva) };
            unsafe { stop_fn(ped_ptr as *mut u8) };
            return true;
        }
        let intel_rva = w3d.ped_comp_intelligence_get.or(ext.ped_comp_intelligence);
        let clear_rva = w3d.task_tree_clear_priority.or(ext.clear_task_at_priority);
        if let (Some(intel_rva), Some(clear_rva), Some(vt_rva)) =
            (intel_rva, clear_rva, ext.vtable_task_tree_ped)
        {
            type GetIntelFn = unsafe extern "C" fn(u32) -> *mut u8;
            type ClearPrioFn = unsafe extern "C" fn(*mut u8, u32);
            let get_intel: GetIntelFn = unsafe { std::mem::transmute(base + intel_rva) };
            let clear_prio: ClearPrioFn = unsafe { std::mem::transmute(base + clear_rva) };
            let intel = untag_ptr(unsafe { get_intel(ped_handle) } as u64);
            let expected_vt = (base + vt_rva) as u64;
            if is_plausible_user_ptr(intel)
                && let Some(tree_ptr) = read_u64_safe(intel + INTEL_TASK_TREE_PED_OFF).map(untag_ptr)
                && is_plausible_user_ptr(tree_ptr)
                && read_u64_safe(tree_ptr) == Some(expected_vt)
            {
                unsafe { clear_prio(tree_ptr as *mut u8, 3) };
                return true;
            }
        }
        return false;
    }

    if let Some(play_rva) = w3d.ped_play_anim_clip {
        type PlayAnimFn = unsafe extern "C" fn(*mut u8, u32, u32, f32, f32, u32);
        let play_fn: PlayAnimFn = unsafe { std::mem::transmute(base + play_rva) };
        let speed = if anim.speed.is_finite() {
            anim.speed.clamp(0.1, 4.0)
        } else {
            1.0
        };
        let phase = if anim.phase.is_finite() {
            anim.phase.clamp(0.0, 1.0)
        } else {
            0.0
        };
        unsafe {
            play_fn(
                ped_ptr as *mut u8,
                anim.dict_hash,
                anim.clip_hash,
                phase,
                speed,
                anim.flags,
            );
        }
        return true;
    }

    false
}

/// Creates a real native minimap + pause map coordinate blip using AOB-resolved `CBlipManager`
/// primitives (`v2_aobs_report.md` §4.2). Returns the native blip handle (`[blip + 0x140]`) on success.
///
/// # Safety
/// Must run on the game's main script tick thread while `base` is valid.
pub unsafe fn engine_create_coord_blip(
    base: usize,
    w3d: &ResolvedWorld3dSync,
    pos: [f32; 3],
    sprite: u32,
    _color: u32,
) -> Option<u32> {
    if !is_plausible_user_ptr(base) || !is_valid_world_pos(pos) {
        return None;
    }
    let alloc_rva = w3d.rage_alloc?;
    let vt_coord_rva = w3d.vtable_blip_target_coord?;
    let mgr_rva = w3d.blip_manager?;
    let create_rva = w3d.blip_mgr_alloc_and_create?;
    let default_style_rva = w3d.default_ped_blip_style_hash?;

    let mgr = read_u64_safe(base + mgr_rva).map(untag_ptr)?;
    if !is_plausible_user_ptr(mgr) {
        return None;
    }
    let style_hash = read_u32_safe(base + default_style_rva).filter(|&h| h != 0)?;

    type RageAllocFn = unsafe extern "C" fn(usize) -> *mut u8;
    type BlipCreateFn = unsafe extern "C" fn(*mut u8, u32, *mut *mut u8) -> *mut u8;
    let rage_alloc: RageAllocFn = unsafe { std::mem::transmute(base + alloc_rva) };
    let blip_create: BlipCreateFn = unsafe { std::mem::transmute(base + create_rva) };

    let target = unsafe { rage_alloc(0x20) };
    let target_addr = untag_ptr(target as u64);
    if !is_plausible_user_ptr(target_addr) || !is_writable_range(target_addr, 0x20) {
        return None;
    }
    unsafe {
        std::ptr::write_bytes(target_addr as *mut u8, 0, 0x20);
        std::ptr::write_unaligned(target_addr as *mut u64, (base + vt_coord_rva) as u64);
        std::ptr::write_unaligned((target_addr + 0x08) as *mut u16, 0x168u16);
        std::ptr::write_unaligned(
            (target_addr + 0x10) as *mut [f32; 4],
            [pos[0], pos[1], pos[2], 0.0],
        );
    }

    let mut target_slot: *mut u8 = target_addr as *mut u8;
    let blip_ptr = untag_ptr(
        unsafe { blip_create(mgr as *mut u8, style_hash, &mut target_slot) } as u64,
    );
    let leftover = untag_ptr(target_slot as u64);
    if is_plausible_user_ptr(leftover)
        && let Some(vt) = read_u64_safe(leftover).map(untag_ptr)
        && is_plausible_user_ptr(vt)
        && let Some(dtor_addr) = read_u64_safe(vt + 0x20).map(untag_ptr)
        && is_plausible_user_ptr(dtor_addr)
    {
        type TargetDtorFn = unsafe extern "C" fn(*mut u8, u32);
        let dtor: TargetDtorFn = unsafe { std::mem::transmute(dtor_addr) };
        unsafe { dtor(leftover as *mut u8, 1) };
    }

    if !is_plausible_user_ptr(blip_ptr) || !is_writable_range(blip_ptr, 0x150) {
        return None;
    }
    unsafe {
        *((blip_ptr + 0xa9) as *mut u8) = 0x03;
        if sprite != 0 {
            std::ptr::write_unaligned((blip_ptr + 0x100) as *mut u32, sprite);
        }
        std::ptr::write_unaligned((blip_ptr + 0x10c) as *mut f32, 1.0e12f32);
        let cur_flags = std::ptr::read_unaligned((blip_ptr + 0x114) as *const u16);
        let next_flags = (cur_flags & !(0x0020 | 0x0080)) | 0x0001 | 0x0200;
        std::ptr::write_unaligned((blip_ptr + 0x114) as *mut u16, next_flags);
        *((blip_ptr + 0x11b) as *mut u8) = 0x80;
        let handle = std::ptr::read_unaligned((blip_ptr + 0x140) as *const u32);
        (handle != 0).then_some(handle)
    }
}

/// Removes a native blip previously created via [`engine_create_coord_blip`] by handle.
///
/// # Safety
/// Must run on the game's main script tick thread while `base` is valid.
pub unsafe fn engine_remove_native_blip(
    base: usize,
    w3d: &ResolvedWorld3dSync,
    handle: u32,
) -> bool {
    if !is_plausible_user_ptr(base) || handle == 0 {
        return false;
    }
    let (Some(mgr_rva), Some(rem_rva)) = (w3d.blip_manager, w3d.blip_mgr_remove_by_handle) else {
        return false;
    };
    let Some(mgr) = read_u64_safe(base + mgr_rva).map(untag_ptr) else {
        return false;
    };
    if !is_plausible_user_ptr(mgr) {
        return false;
    }
    type BlipRemoveFn = unsafe extern "C" fn(*mut u8, i32);
    let rem_fn: BlipRemoveFn = unsafe { std::mem::transmute(base + rem_rva) };
    unsafe { rem_fn(mgr as *mut u8, handle as i32) };
    true
}
const WEATHER_EXTRASUNNY_LEGACY_HASH: u32 = 0x97aa_0a79;

const CLOCK_HOUR_OFF: usize = 0x10;
const CLOCK_MINUTE_OFF: usize = 0x14;
const CLOCK_SECOND_OFF: usize = 0x18;
const WEATHER_FORCE_IDX_OFF: usize = 0x5244;
const WEATHER_OVERTIME_IDX_OFF: usize = 0x524c;
const WEATHER_OVERTIME_INTERP_OFF: usize = 0x5250;
const WEATHER_OVERTIME_RATE_OFF: usize = 0x5254;
const MIN_WEATHER_TRANSITION_SEC: f32 = 0.05;

/// Hard teleport snap threshold for on-foot remote peds (`> 15.0 m` — genuine warp/respawn only).
pub const LOCO_HARD_SNAP_DIST_M: f32 = 15.0;
pub const LOCO_HARD_SNAP_DIST_SQ: f32 = LOCO_HARD_SNAP_DIST_M * LOCO_HARD_SNAP_DIST_M;
/// Critically-damped spring smooth time (`0.18 s`, `zeta = 1.0`, zero overshoot).
pub const LOCO_SMOOTH_TIME_SECS: f32 = 0.18;
/// Maximum horizontal catch-up speed (`14.0 m/s`) so gaps close smoothly without popping.
pub const LOCO_DAMP_MAX_SPEED_MPS: f32 = 14.0;
/// Sub-decimeter deadband (`< 0.08 m`): zero `SetPosition` jitter once converged.
pub const LOCO_DAMP_DEADBAND_M: f32 = 0.08;
/// Smooth heading slerp turn speed (`rad/s`).
pub const LOCO_HEADING_SLERP_RAD_S: f32 = 6.5;
/// Maximum drift (`3.0 m`) within which locomotion writes yield to Priority 0/1 melee hit reactions/ragdoll.
pub const HIT_REACTION_YIELD_MAX_DRIFT_SQ: f32 = 3.0 * 3.0;

/// Maximum simultaneous spawned remote player peds (prevents host engine ped pool exhaustion DoS).
pub const MAX_REMOTE_PEDS: usize = 64;
/// Maximum simultaneous spawned remote vehicles (prevents host engine vehicle pool exhaustion DoS).
pub const MAX_REMOTE_VEHICLES: usize = 64;
/// Maximum concurrent in-flight streaming model requests per entity class.
pub const MAX_PENDING_MODEL_REQUESTS: usize = 16;
/// Maximum valid world coordinate magnitude accepted from network state (`20 km`).
pub const MAX_WORLD_COORD_ABS: f32 = 20_000.0;

/// Ground-Z preservation threshold: if live entity Z and network Z differ by `<= 2.5 m`,
/// keep host engine's grounded Z so remote players stay planted on curbs, slopes, and sidewalks.
pub const GROUND_Z_PRESERVE_THRESHOLD_M: f32 = 2.5;

/// Portal/occlusion update thresholds for fast `r9b = 0` per-frame ped movement.
const PED_PORTAL_WARP_DIST_SQ: f32 = 4.0 * 4.0;
const PED_PORTAL_ACCUM_DIST_SQ: f32 = 1.5 * 1.5;

/// Distance-tiered ped update cadence thresholds (`<= 35 m` every tick, `35..90 m` every 2nd, `> 90 m` every 4th).
const PED_CADENCE_NEAR_DIST_SQ: f32 = 35.0 * 35.0;
const PED_CADENCE_MID_DIST_SQ: f32 = 90.0 * 90.0;

#[repr(C, align(16))]
#[derive(Copy, Clone)]
struct Vec4Aligned([f32; 4]);

#[repr(C, align(16))]
#[derive(Copy, Clone)]
struct Mat34V {
    col0: [f32; 4],
    col1: [f32; 4],
    col2: [f32; 4],
    col3: [f32; 4],
}

impl Mat34V {
    fn from_pos_heading(pos: [f32; 3], heading: f32) -> Self {
        let h = sanitize_f32(heading);
        let (s, c) = h.sin_cos();
        Self {
            col0: [c, s, 0.0, 0.0],
            col1: [-s, c, 0.0, 0.0],
            col2: [0.0, 0.0, 1.0, 0.0],
            col3: [
                sanitize_f32(pos[0]),
                sanitize_f32(pos[1]),
                sanitize_f32(pos[2]),
                0.0,
            ],
        }
    }
}

/// 16-byte aligned host engine sector-encoded `Mat34V` matching `CVehicle::SetMatrix`.
#[repr(C, align(16))]
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct SectorMat34V {
    pub col0: [f32; 4],
    pub col1: [f32; 4],
    pub col2: [f32; 4],
    pub col3_local: [f32; 3],
    pub sector_xy: [i16; 2],
}

#[repr(C, align(16))]
struct PedCreationParamsBuf([u8; 0x170]);

impl PedCreationParamsBuf {
    fn zeroed() -> Self {
        Self([0u8; 0x170])
    }
    fn write_u8(&mut self, off: usize, v: u8) {
        self.0[off] = v;
    }
    fn write_u16(&mut self, off: usize, v: u16) {
        self.0[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }
    fn write_u32(&mut self, off: usize, v: u32) {
        self.0[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn write_bytes(&mut self, off: usize, src: &[u8]) {
        self.0[off..off + src.len()].copy_from_slice(src);
    }
}

#[repr(C, align(16))]
struct VehCreationParamsBuf([u8; 0x740]);

// Compile-time host engine ABI size and 16-byte alignment guards (prevents stack overflows on CreatePed/CreateVehicle).
const _: () = assert!(std::mem::size_of::<PedCreationParamsBuf>() == 0x170);
const _: () = assert!(std::mem::align_of::<PedCreationParamsBuf>() == 16);
const _: () = assert!(std::mem::size_of::<VehCreationParamsBuf>() == 0x740);
const _: () = assert!(std::mem::align_of::<VehCreationParamsBuf>() == 16);
const _: () = assert!(std::mem::size_of::<Mat34V>() == 0x40);
const _: () = assert!(std::mem::align_of::<Mat34V>() == 16);
const _: () = assert!(std::mem::size_of::<SectorMat34V>() == 0x40);
const _: () = assert!(std::mem::align_of::<SectorMat34V>() == 16);
const _: () = assert!(std::mem::size_of::<Vec4Aligned>() == 0x10);
const _: () = assert!(std::mem::align_of::<Vec4Aligned>() == 16);

impl VehCreationParamsBuf {
    fn zeroed() -> Self {
        Self([0u8; 0x740])
    }
    fn write_u8(&mut self, off: usize, v: u8) {
        self.0[off] = v;
    }
    fn write_u16(&mut self, off: usize, v: u16) {
        self.0[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }
    fn write_u32(&mut self, off: usize, v: u32) {
        self.0[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn write_mat34v(&mut self, off: usize, mat: &Mat34V) {
        let mut cursor = off;
        for col in [&mat.col0, &mat.col1, &mat.col2, &mat.col3] {
            for &f in col {
                self.0[cursor..cursor + 4].copy_from_slice(&f.to_le_bytes());
                cursor += 4;
            }
        }
    }
}

#[repr(C, align(8))]
struct PedModelRequestBuf([u8; 0x18]);

impl PedModelRequestBuf {
    fn zeroed() -> Self {
        Self([0u8; 0x18])
    }
}

struct PendingPedModel {
    fw_model_id: u32,
    req: Box<PedModelRequestBuf>,
    started: Instant,
}

struct RemoteAvatar {
    ped_ptr: usize,
    handle: u32,
    vtable: usize,
    ped_model: u64,
    last_pos: [f32; 3],
    last_heading: f32,
    last_portal_pos: [f32; 3],
    loco: crate::locomotion::RemotePedLocoState,
    anim_graph_loco: AnimGraphLocoState,
    spawned_at: Instant,
    ticks_since_spawn: u8,
    last_update: Instant,
    ai_configured: bool,
    equipped_weapon: u32,
    seated_veh: Option<(NetEntityId, i8)>,
    downed: bool,
}

/// ECS Component 51 (`0x33`) slot index holding the ped lethal death flag.
pub const PED_COMP_DEATH_SLOT: usize = 51;

/// Byte offset inside ECS Component 51 (`0x33`) for the lethal death state flag (`u8 != 0`).
pub const PED_COMP_DEATH_FLAG_OFF: usize = 0xbf4;

/// Number of initial ticks after remote ped spawn during which position overwrites are skipped
/// so RAGE9 finishes initial visibility/draw registration cleanly.
pub const REMOTE_PED_SPAWN_GRACE_TICKS: u8 = 2;

/// Maximum wall-clock duration of the remote ped spawn-visibility grace window.
pub const REMOTE_PED_SPAWN_GRACE_DURATION: Duration = Duration::from_millis(200);

/// RAGE9 `CPedCreationParams` kind byte (`+0x08`) for MetaPed streamed variation spawns.
pub const PED_CREATE_KIND_METAPED: u8 = 6;

/// RAGE9 `CPedCreationParams` kind byte (`+0x08`) for default-dressed non-MetaPed spawns.
pub const PED_CREATE_KIND_DRESSED: u8 = 0x22;

/// Exponential smoothing rate (`s^-1`) for the direct animation-graph locomotion fallback.
pub const ANIM_GRAPH_SPEED_FOLLOW: f32 = 4.0;

/// Animation-graph locomotion state constant: standing idle.
pub const ANIM_GRAPH_STATE_STANDING: u32 = 1;

/// Animation-graph locomotion state constant: moving (walk/run/sprint).
pub const ANIM_GRAPH_STATE_MOVING: u32 = 2;

/// Minimum smoothed horizontal speed (`m/s`) to enter `ANIM_GRAPH_STATE_MOVING`.
pub const ANIM_GRAPH_MOVING_THRESHOLD_MPS: f32 = 0.20;

/// Number of entries in RAGE9's 16-slot animation-graph parameter hash table.
pub const ANIM_GRAPH_HASH_SLOTS: usize = 16;

/// Byte stride of each entry in the 16-slot animation-graph parameter hash table.
pub const ANIM_GRAPH_SLOT_STRIDE: usize = 16;

/// Exponentially smoothed animation-graph locomotion fallback state for remote peds.
///
/// Guarantees remote peds never T-pose or ice-skate after a hard teleport/snap or when
/// native task pool allocation fails.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AnimGraphLocoState {
    pub smoothed_speed: f32,
    pub loco_state: u32,
}

impl Default for AnimGraphLocoState {
    fn default() -> Self {
        Self::new()
    }
}

impl AnimGraphLocoState {
    /// Creates an idle standing animation-graph locomotion state.
    #[inline]
    pub const fn new() -> Self {
        Self {
            smoothed_speed: 0.0,
            loco_state: ANIM_GRAPH_STATE_STANDING,
        }
    }

    /// Resets smoothed speed to zero and returns to standing idle.
    #[inline]
    pub fn reset(&mut self) {
        self.smoothed_speed = 0.0;
        self.loco_state = ANIM_GRAPH_STATE_STANDING;
    }

    /// Advances the exponential speed follower (`SPEED_FOLLOW = 4.0`) by `dt_s` seconds
    /// toward `target_speed_mps` and returns `(smoothed_speed, loco_state)`.
    pub fn step(&mut self, target_speed_mps: f32, dt_s: f32) -> (f32, u32) {
        let target = if target_speed_mps.is_finite() {
            target_speed_mps.clamp(0.0, 15.0)
        } else {
            0.0
        };
        let dt = if dt_s.is_finite() {
            dt_s.clamp(0.0, 0.25)
        } else {
            0.0
        };
        let alpha = 1.0 - (-ANIM_GRAPH_SPEED_FOLLOW * dt).exp();
        self.smoothed_speed += (target - self.smoothed_speed) * alpha;
        if !self.smoothed_speed.is_finite() || self.smoothed_speed < 0.001 {
            self.smoothed_speed = 0.0;
        }
        self.loco_state = if self.smoothed_speed >= ANIM_GRAPH_MOVING_THRESHOLD_MPS {
            ANIM_GRAPH_STATE_MOVING
        } else {
            ANIM_GRAPH_STATE_STANDING
        };
        (self.smoothed_speed, self.loco_state)
    }
}

/// Returns `true` while a freshly spawned remote ped is still inside its spawn-visibility
/// grace window (avoiding frame-0 position overwrites before RAGE9 renders the ped).
#[inline]
pub fn is_in_spawn_visibility_grace(
    spawned_at: Instant,
    now: Instant,
    ticks_since_spawn: u8,
) -> bool {
    ticks_since_spawn < REMOTE_PED_SPAWN_GRACE_TICKS
        && now.saturating_duration_since(spawned_at) < REMOTE_PED_SPAWN_GRACE_DURATION
}

/// Selects the `CPedCreationParams` kind byte (`+0x08`):
/// preserves our verified MetaPed pipeline (`6`) whenever `var12` carries variation data,
/// and falls back to `KIND_DRESSED` (`0x22`) when `var12` is empty/all-zero.
#[inline]
pub fn select_ped_create_kind(var12: &[u8; 12]) -> u8 {
    if var12.iter().any(|&b| b != 0) {
        PED_CREATE_KIND_METAPED
    } else {
        PED_CREATE_KIND_DRESSED
    }
}

/// Walks a RAGE9 16-slot animation-graph parameter hash table via [`crate::process_mem::ProcessMemory`]
/// and returns the value address (`slot + 0x04`) for `key_hash` if present and readable.
pub fn find_anim_graph_param_slot<M: crate::process_mem::ProcessMemory>(
    mem: &M,
    table_base: usize,
    key_hash: u32,
) -> Option<usize> {
    if !is_plausible_user_ptr(table_base) || key_hash == 0 {
        return None;
    }
    for slot in 0..ANIM_GRAPH_HASH_SLOTS {
        let entry_addr = table_base.checked_add(slot * ANIM_GRAPH_SLOT_STRIDE)?;
        let slot_key = mem.read_u32(entry_addr)?;
        if slot_key == key_hash {
            return entry_addr.checked_add(4);
        }
    }
    None
}

/// Reads a ped's ECS Component 51 (`0x33`) lethal death flag (`+0xbf4`) through
/// [`crate::process_mem::ProcessMemory`] using our AOB-resolved `ped_comp_stride`,
/// `ped_comp_map`, and `ped_comp_pools` globals.
///
/// Crash-proof: returns `None` on missing AOBs, invalid ped handle, unmapped slot (`0xffff`),
/// or any unreadable pointer/page.
pub fn read_ped_ecs_death_flag<M: crate::process_mem::ProcessMemory>(
    mem: &M,
    base: usize,
    ext: &ResolvedExtendedSync,
    ped_handle: u32,
) -> Option<bool> {
    let (Some(stride_rva), Some(map_rva), Some(pools_rva)) =
        (ext.ped_comp_stride, ext.ped_comp_map, ext.ped_comp_pools)
    else {
        return None;
    };
    if !is_plausible_user_ptr(base) || !is_valid_ped_handle(ped_handle) {
        return None;
    }
    let ped_idx = (ped_handle & 0x1_ffff) as usize;
    let stride = mem.read_u32(base.checked_add(stride_rva)?)? as usize;
    if stride <= PED_COMP_DEATH_SLOT {
        return None;
    }
    let map_ptr = untag_ptr(mem.read_u64(base.checked_add(map_rva)?)?);
    let pools_ptr = untag_ptr(mem.read_u64(base.checked_add(pools_rva)?)?);
    if !is_plausible_user_ptr(map_ptr) || !is_plausible_user_ptr(pools_ptr) {
        return None;
    }
    let map_off = ped_idx
        .checked_mul(stride)?
        .checked_add(PED_COMP_DEATH_SLOT)?
        .checked_mul(2)?;
    let comp_idx = mem.read_u16(map_ptr.checked_add(map_off)?)?;
    if comp_idx == 0xffff {
        return None;
    }
    let pool_entry = pools_ptr.checked_add(PED_COMP_DEATH_SLOT * 16)?;
    let pool_base = untag_ptr(mem.read_u64(pool_entry)?);
    let elem_size = mem.read_u64(pool_entry.checked_add(8)?)? as usize;
    if !is_plausible_user_ptr(pool_base) || elem_size <= PED_COMP_DEATH_FLAG_OFF {
        return None;
    }
    let comp_ptr = pool_base.checked_add(usize::from(comp_idx).checked_mul(elem_size)?)?;
    let flag = mem.read_u8(comp_ptr.checked_add(PED_COMP_DEATH_FLAG_OFF)?)?;
    Some(flag != 0)
}

/// One timestamped 6-DOF vehicle snapshot stored in [`VehicleInterpBuffer`].
#[derive(Clone, Copy, Debug)]
pub struct VehicleInterpSample {
    pub recv_at: Instant,
    pub pos: [f32; 3],
    pub rot_quat: [f32; 4],
    pub vel: [f32; 3],
    pub ang_vel: [f32; 3],
    pub steer_angle: f32,
}

/// Interpolated (or bounded dead-reckoned) 6-DOF vehicle pose output by [`VehicleInterpBuffer`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VehicleSampledPose {
    pub pos: [f32; 3],
    pub rot_quat: [f32; 4],
    pub steer_angle: f32,
    pub dead_reckoned: bool,
}

/// Fixed-size 100 ms ring buffer providing linear position interpolation, shortest-arc quaternion
/// SLERP, bounded ease-out dead-reckoning (`<= 250 ms`), smooth dead-reckoning recovery (zero
/// backward snapback), FiveM `0.08 rad` orientation deadzone, and smooth steering interpolation
/// with zero heap allocations.
#[derive(Clone, Debug)]
pub struct VehicleInterpBuffer {
    ring: [Option<VehicleInterpSample>; VEH_INTERP_RING_CAP],
    head: usize,
    len: usize,
    last_applied_quat: [f32; 4],
    last_pushed_pos: [f32; 3],
    last_pushed_quat: [f32; 4],
    last_pushed_vel: [f32; 3],
    last_pushed_steer: f32,
    has_pushed: bool,
    last_sampled_pos: Option<[f32; 3]>,
    last_sample_at: Option<Instant>,
    was_dead_reckoning: bool,
}

impl Default for VehicleInterpBuffer {
    fn default() -> Self {
        Self::new([0.0, 0.0, 0.0, 1.0])
    }
}

impl VehicleInterpBuffer {
    pub fn new(initial_quat: [f32; 4]) -> Self {
        let q = quat_normalize(initial_quat);
        Self {
            ring: [None; VEH_INTERP_RING_CAP],
            head: 0,
            len: 0,
            last_applied_quat: q,
            last_pushed_pos: [0.0; 3],
            last_pushed_quat: q,
            last_pushed_vel: [0.0; 3],
            last_pushed_steer: 0.0,
            has_pushed: false,
            last_sampled_pos: None,
            last_sample_at: None,
            was_dead_reckoning: false,
        }
    }

    /// Re-anchors the ring buffer at an authoritative live pose (e.g. when the local driver exits
    /// a vehicle) so delayed 1-RTT server echoes never snap the vehicle backward.
    pub fn reset_to(
        &mut self,
        now: Instant,
        pos: [f32; 3],
        rot_quat: [f32; 4],
        vel: [f32; 3],
        ang_vel: [f32; 3],
        steer_angle: f32,
    ) {
        let clean_pos = [sanitize_f32(pos[0]), sanitize_f32(pos[1]), sanitize_f32(pos[2])];
        let clean_quat = quat_normalize(rot_quat);
        let clean_vel = [sanitize_f32(vel[0]), sanitize_f32(vel[1]), sanitize_f32(vel[2])];
        let clean_ang = [
            sanitize_f32(ang_vel[0]),
            sanitize_f32(ang_vel[1]),
            sanitize_f32(ang_vel[2]),
        ];
        let clean_steer = sanitize_f32(steer_angle).clamp(-1.2, 1.2);
        self.ring = [None; VEH_INTERP_RING_CAP];
        self.ring[0] = Some(VehicleInterpSample {
            recv_at: now,
            pos: clean_pos,
            rot_quat: clean_quat,
            vel: clean_vel,
            ang_vel: clean_ang,
            steer_angle: clean_steer,
        });
        self.head = 0;
        self.len = 1;
        self.last_applied_quat = clean_quat;
        self.last_pushed_pos = clean_pos;
        self.last_pushed_quat = clean_quat;
        self.last_pushed_vel = clean_vel;
        self.last_pushed_steer = clean_steer;
        self.has_pushed = true;
        self.last_sampled_pos = Some(clean_pos);
        self.last_sample_at = Some(now);
        self.was_dead_reckoning = false;
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Pushes a new network snapshot into the 16-entry ring buffer. Deduplicates unchanged
    /// snapshots arriving on the same frame so interpolation does not stall on stale timestamps.
    pub fn push(
        &mut self,
        recv_at: Instant,
        pos: [f32; 3],
        rot_quat: [f32; 4],
        vel: [f32; 3],
        ang_vel: [f32; 3],
        steer_angle: f32,
    ) {
        let clean_pos = [sanitize_f32(pos[0]), sanitize_f32(pos[1]), sanitize_f32(pos[2])];
        let clean_quat = quat_normalize(rot_quat);
        let clean_vel = [sanitize_f32(vel[0]), sanitize_f32(vel[1]), sanitize_f32(vel[2])];
        let clean_ang = [
            sanitize_f32(ang_vel[0]),
            sanitize_f32(ang_vel[1]),
            sanitize_f32(ang_vel[2]),
        ];
        let clean_steer = sanitize_f32(steer_angle).clamp(-1.2, 1.2);

        if self.has_pushed {
            let same_pos = dist_sq_3d(self.last_pushed_pos, clean_pos) < 1e-6;
            let same_quat = quat_angle_between_rad(self.last_pushed_quat, clean_quat) < 1e-4;
            let same_vel = dist_sq_3d(self.last_pushed_vel, clean_vel) < 1e-4;
            let same_steer = (self.last_pushed_steer - clean_steer).abs() < 1e-4;
            if same_pos && same_quat && same_vel && same_steer {
                return;
            }
        }
        self.last_pushed_pos = clean_pos;
        self.last_pushed_quat = clean_quat;
        self.last_pushed_vel = clean_vel;
        self.last_pushed_steer = clean_steer;
        self.has_pushed = true;

        let sample = VehicleInterpSample {
            recv_at,
            pos: clean_pos,
            rot_quat: clean_quat,
            vel: clean_vel,
            ang_vel: clean_ang,
            steer_angle: clean_steer,
        };
        if self.len < VEH_INTERP_RING_CAP {
            let idx = (self.head + self.len) % VEH_INTERP_RING_CAP;
            self.ring[idx] = Some(sample);
            self.len += 1;
        } else {
            self.ring[self.head] = Some(sample);
            self.head = (self.head + 1) % VEH_INTERP_RING_CAP;
        }
    }

    /// Samples the vehicle pose at `now - 100 ms` (linear position + shortest-arc quaternion SLERP
    /// and smooth steering, or bounded `<= 250 ms` dead-reckoning past the latest snapshot) and
    /// applies the FiveM `0.08 rad` orientation correction deadzone.
    pub fn sample(&mut self, now: Instant) -> Option<VehicleSampledPose> {
        if self.len == 0 {
            return None;
        }
        let get = |i: usize| self.ring[(self.head + i) % VEH_INTERP_RING_CAP];
        let oldest = get(0)?;
        let latest = get(self.len - 1)?;

        let render_at = now
            .checked_sub(Duration::from_millis(VEH_INTERP_DELAY_MS))
            .unwrap_or(oldest.recv_at);

        let (raw_pos, raw_quat, steer_angle, dead_reckoned) = if self.len == 1 || render_at >= latest.recv_at {
            // Bounded dead-reckoning (`<= 250 ms`) forward from the latest snapshot.
            let dt = render_at
                .saturating_duration_since(latest.recv_at)
                .min(Duration::from_millis(VEH_DEAD_RECKON_MAX_MS))
                .as_secs_f32();
            let pos = [
                latest.pos[0] + latest.vel[0] * dt,
                latest.pos[1] + latest.vel[1] * dt,
                latest.pos[2] + latest.vel[2] * dt,
            ];
            let rot = integrate_quat_ang_vel(latest.rot_quat, latest.ang_vel, dt);
            (pos, rot, latest.steer_angle, dt > 0.0)
        } else if render_at <= oldest.recv_at {
            (oldest.pos, oldest.rot_quat, oldest.steer_angle, false)
        } else {
            // Find bracketing pair `(a, b)` where `a.recv_at <= render_at <= b.recv_at`.
            let mut pair = (oldest, latest);
            for i in 0..(self.len - 1) {
                if let (Some(a), Some(b)) = (get(i), get(i + 1))
                    && render_at >= a.recv_at
                    && render_at <= b.recv_at
                {
                    pair = (a, b);
                    break;
                }
            }
            let (a, b) = pair;
            let span_s = b
                .recv_at
                .saturating_duration_since(a.recv_at)
                .as_secs_f32();
            let t = if span_s > 1e-6 {
                (render_at
                    .saturating_duration_since(a.recv_at)
                    .as_secs_f32()
                    / span_s)
                    .clamp(0.0, 1.0)
            } else {
                1.0
            };
            let pos = [
                a.pos[0] + (b.pos[0] - a.pos[0]) * t,
                a.pos[1] + (b.pos[1] - a.pos[1]) * t,
                a.pos[2] + (b.pos[2] - a.pos[2]) * t,
            ];
            let rot = quat_slerp_shortest(a.rot_quat, b.rot_quat, t);
            let steer = a.steer_angle + (b.steer_angle - a.steer_angle) * t;
            (pos, rot, steer, false)
        };

        // Smooth recovery from dead-reckoning back into bracketed interpolation so a braking or
        // turning car never snaps backward instantaneously when the next snapshot arrives.
        let dt_frame = self
            .last_sample_at
            .map_or(0.016, |prev| {
                now.saturating_duration_since(prev).as_secs_f32()
            })
            .clamp(0.001, 0.12);
        let pos = if !dead_reckoned
            && self.was_dead_reckoning
            && let Some(prev_pos) = self.last_sampled_pos
        {
            let err_sq = dist_sq_3d(prev_pos, raw_pos);
            if err_sq > 0.02 * 0.02 && err_sq <= 10.0 * 10.0 {
                let alpha = (1.0 - (-dt_frame / 0.12).exp()).clamp(0.0, 1.0);
                [
                    prev_pos[0] + (raw_pos[0] - prev_pos[0]) * alpha,
                    prev_pos[1] + (raw_pos[1] - prev_pos[1]) * alpha,
                    prev_pos[2] + (raw_pos[2] - prev_pos[2]) * alpha,
                ]
            } else {
                self.was_dead_reckoning = false;
                raw_pos
            }
        } else {
            if dead_reckoned {
                self.was_dead_reckoning = true;
            }
            raw_pos
        };
        self.last_sampled_pos = Some(pos);
        self.last_sample_at = Some(now);

        // FiveM `netBlender.cpp` `0.08 rad` orientation correction deadzone.
        let filtered_quat =
            apply_orient_deadzone(self.last_applied_quat, raw_quat, VEH_ORIENT_DEADZONE_RAD);
        self.last_applied_quat = filtered_quat;

        Some(VehicleSampledPose {
            pos,
            rot_quat: filtered_quat,
            steer_angle,
            dead_reckoned,
        })
    }
}

struct RemoteVehicle {
    veh_ptr: usize,
    handle: u32,
    vtable: usize,
    model_hash: u64,
    last_pos: [f32; 3],
    last_rot_quat: [f32; 4],
    interp: VehicleInterpBuffer,
    last_flags: u16,
    last_steer_angle: f32,
    last_plate: String,
    last_color_primary: Option<(u8, u8, u8)>,
    last_color_secondary: Option<(u8, u8, u8)>,
    last_body_hp: Option<f32>,
    last_engine_hp: Option<f32>,
    spawned_at: Instant,
    was_local_driver: bool,
    driver_exit_grace_until: Option<Instant>,
}

#[derive(Default)]
struct EnvSyncState {
    pending_env: Option<WorldEnvState>,
    pending_release: bool,
    clock_paused_by_mp: bool,
    weather_forced_by_mp: bool,
    fow_revealed_by_mp: bool,
    last_weather_hash: u32,
}

struct PendingLocalModelSwap {
    model_hash: u64,
    fw_model_id: u32,
    req: Box<PedModelRequestBuf>,
    started: Instant,
}

/// Standalone remote-ped, remote-vehicle 6-DOF, local teleport/model-swap, and clock/weather
/// synchronizer for `americasm.asi`.
/// Minimum cooldown (`1500 ms`) between consecutive local ped `engine_destroy_ped` +
/// `CGame::CreatePlayer` swaps to prevent rapid back-to-back destroy/recreate crashes.
pub const LOCAL_MODEL_SWAP_COOLDOWN: Duration = Duration::from_millis(1500);

/// Returns `true` when `now` is still within [`LOCAL_MODEL_SWAP_COOLDOWN`] of `last_swap_at`.
#[inline]
pub fn is_local_model_swap_cooling_down(last_swap_at: Option<Instant>, now: Instant) -> bool {
    last_swap_at.is_some_and(|t| now.saturating_duration_since(t) < LOCAL_MODEL_SWAP_COOLDOWN)
}

#[derive(Default)]
pub struct StandaloneWorldSync {
    avatars: HashMap<PlayerId, RemoteAvatar>,
    vehicles: HashMap<NetEntityId, RemoteVehicle>,
    pending_ped_models: HashMap<u64, PendingPedModel>,
    ped_spawn_cooldown: HashMap<PlayerId, Instant>,
    pending_veh_models: HashMap<u64, Instant>,
    veh_spawn_cooldown: HashMap<NetEntityId, Instant>,
    promoted_local_vehs: HashMap<usize, Instant>,
    /// Most recent local vehicle pointer + timestamp (protects newly-exited cars from ambient sweep).
    last_local_veh_ptr: Option<(usize, Instant)>,
    pending_local_swap: Option<PendingLocalModelSwap>,
    stale_local_reqs: Vec<PedModelRequestBuf>,
    last_local_swap_at: Option<Instant>,
    env: EnvSyncState,
    pending_doors: Vec<DoorState>,
    applied_doors: HashMap<u32, DoorState>,
    pending_anims: Vec<AnimSync>,
    active_anims: HashMap<PlayerId, AnimSync>,
    applied_appearances: HashMap<PlayerId, String>,
    local_appearance_ped_ptr: usize,
    wardrobe_mgr: crate::metaped_wardrobe::MetaPedWardrobeManager,
    replicated_props: BTreeMap<NetEntityId, ReplicatedWorldProp>,
    replicated_peds: BTreeMap<NetEntityId, ReplicatedServerPed>,
    onesync_pop_mode: String,
    last_friendly_attack_local_ped: usize,
    tick_counter: u64,
    // Reusable scratch buffers (zero per-tick heap allocations in steady state).
    scratch_live_peds: HashSet<PlayerId>,
    scratch_stale_peds: Vec<PlayerId>,
    scratch_expired_models: Vec<u64>,
    scratch_live_vehs: HashSet<NetEntityId>,
    scratch_stale_vehs: Vec<NetEntityId>,
}

// SAFETY: `StandaloneWorldSync` lives exclusively behind `RUNTIME` mutex and all engine calls
// run exclusively on the game's main script tick thread.
unsafe impl Send for StandaloneWorldSync {}

impl StandaloneWorldSync {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn active_ped_count(&self) -> usize {
        self.avatars.len()
    }

    pub fn active_vehicle_count(&self) -> usize {
        self.vehicles.len()
    }

    pub fn active_prop_count(&self) -> usize {
        self.replicated_props.len()
    }

    /// Returns the server `NetEntityId` if `veh_ptr` is a tracked server-synced vehicle (allowing
    /// the local player to enter and drive any synced parked car seamlessly under its canonical ID).
    pub fn net_id_for_veh_ptr(&self, veh_ptr: usize) -> Option<NetEntityId> {
        if veh_ptr < MIN_USER_ADDR {
            return None;
        }
        self.vehicles
            .iter()
            .find(|(_, rv)| rv.veh_ptr == veh_ptr)
            .map(|(&vid, _)| vid)
    }

    pub fn queue_env_state(&mut self, env: WorldEnvState) {
        self.env.pending_env = Some(env);
        self.env.pending_release = false;
    }

    pub fn queue_env_release(&mut self) {
        self.env.pending_env = None;
        self.env.pending_release = true;
    }

    /// Queues an authoritative [`DoorState`] update to apply on the main script tick thread.
    pub fn queue_door_state(&mut self, door: DoorState) {
        if self.pending_doors.len() >= 256 {
            self.pending_doors.remove(0);
        }
        self.pending_doors.push(door);
    }

    /// Returns the most recently applied [`DoorState`] for `door_hash`, if any.
    pub fn applied_door(&self, door_hash: u32) -> Option<&DoorState> {
        self.applied_doors.get(&door_hash)
    }

    /// Queues an inbound or local [`AnimSync`] emote update to apply on the main script tick thread.
    pub fn queue_anim_sync(&mut self, anim: AnimSync) {
        if self.pending_anims.len() >= 256 {
            self.pending_anims.remove(0);
        }
        self.pending_anims.push(anim);
    }

    /// Returns the currently tracked active emote for `player_id`, if any.
    pub fn active_anim(&self, player_id: PlayerId) -> Option<&AnimSync> {
        self.active_anims.get(&player_id)
    }

    /// Reconciles client-tracked replicated `WorldProp`s directly from `BagTarget::Entity(id)`
    /// `"prop:meta"` state bags (removing deleted props cleanly).
    pub fn sync_replicated_props(&mut self, state_bags: &StateBagStore) {
        let mut next: BTreeMap<NetEntityId, ReplicatedWorldProp> = BTreeMap::new();
        for delta in state_bags.replicated_snapshot() {
            if let BagTarget::Entity(net_id) = delta.target
                && delta.key == WORLD_PROP_META_BAG_KEY
                && let BagValue::Str(ref json) = delta.value
                && let Some(prop) = parse_world_prop_meta_json(net_id, json)
            {
                next.insert(net_id, prop);
            }
        }
        self.replicated_props = next;
    }

    /// Returns all currently replicated server-authoritative `WorldProp`s tracked on the client.
    pub fn replicated_props(&self) -> &BTreeMap<NetEntityId, ReplicatedWorldProp> {
        &self.replicated_props
    }

    /// Reconciles client-tracked replicated `ServerPed`s directly from `BagTarget::Entity(id)`
    /// `"ped:meta"` state bags (anti-cloning 1:1 `NetEntityId` map + removal on delete/disconnect)
    /// and caches the server's active `world:pop_mode` (`"off" | "vehicles" | "full"`).
    pub fn sync_replicated_peds(&mut self, state_bags: &StateBagStore) {
        let mut next: BTreeMap<NetEntityId, ReplicatedServerPed> = BTreeMap::new();
        for delta in state_bags.replicated_snapshot() {
            if let BagTarget::Entity(net_id) = delta.target
                && delta.key == SERVER_PED_META_BAG_KEY
                && let BagValue::Str(ref json) = delta.value
                && let Some(ped) = parse_server_ped_meta_json(net_id, json)
            {
                next.insert(net_id, ped);
            } else if delta.target == BagTarget::Global
                && delta.key == "world:pop_mode"
                && let BagValue::Str(ref mode) = delta.value
            {
                self.onesync_pop_mode = mode.clone();
            }
        }
        self.replicated_peds = next;
    }

    /// Returns all currently replicated server-authoritative `ServerPed`s tracked on the client.
    pub fn replicated_peds(&self) -> &BTreeMap<NetEntityId, ReplicatedServerPed> {
        &self.replicated_peds
    }

    /// Returns the number of replicated server-authoritative NPC peds currently tracked.
    pub fn replicated_ped_count(&self) -> usize {
        self.replicated_peds.len()
    }

    /// Returns the server's active OneSync population mode (`"off" | "vehicles" | "full"`).
    pub fn onesync_pop_mode(&self) -> &str {
        if self.onesync_pop_mode.is_empty() {
            "vehicles"
        } else {
            &self.onesync_pop_mode
        }
    }

    /// Returns the live tracked vehicle pointer for a server `NetEntityId`, if spawned.
    pub fn veh_ptr_for_net_id(&self, net_id: NetEntityId) -> Option<usize> {
        self.vehicles.get(&net_id).map(|rv| rv.veh_ptr)
    }

    /// Queues a non-blocking async local player ped model swap (`CGame::CreatePlayer`) executed on
    /// the game's main script tick thread once the model streams into memory.
    pub fn queue_local_model_swap(&mut self, model_hash: u64) {
        if model_hash == 0 {
            return;
        }
        if self
            .pending_local_swap
            .as_ref()
            .is_some_and(|s| s.model_hash == model_hash)
        {
            return;
        }
        if let Some(prev) = self.pending_local_swap.take()
            && prev.fw_model_id != INVALID_MODEL_ID
        {
            self.stale_local_reqs.push(*prev.req);
        }
        self.pending_local_swap = Some(PendingLocalModelSwap {
            model_hash,
            fw_model_id: INVALID_MODEL_ID,
            req: Box::new(PedModelRequestBuf::zeroed()),
            started: Instant::now(),
        });
    }

    /// Freezes or unfreezes the local player ped via AOB-resolved `CPhysical::FreezePhysics` /
    /// `UnfreezePhysics`. Used while the standalone Character Creator is open so WASD/controller
    /// cannot walk away during character customization.
    ///
    /// # Safety
    /// Must run on the main script tick thread with a valid live `local_ped`.
    pub unsafe fn set_local_ped_frozen(
        title: DiscoveredTitle,
        local_ped: usize,
        frozen: bool,
    ) -> bool {
        if local_ped < MIN_USER_ADDR {
            return false;
        }
        let rva = if frozen {
            title.save_free_boot.physical_freeze_physics
        } else {
            title.save_free_boot.physical_unfreeze_physics
        };
        let Some(rva) = rva else {
            return false;
        };
        type FreezeFn = unsafe extern "C" fn(*mut u8);
        let f: FreezeFn = unsafe { std::mem::transmute(title.base + rva) };
        unsafe { f(local_ped as *mut u8) };
        true
    }

    /// Zeroes local ped horizontal/vertical velocity in `PED_COMP_PHYSICS` (`0x32`).
    pub fn zero_local_ped_velocity(title: DiscoveredTitle, local_ped: usize) {
        if local_ped < MIN_USER_ADDR {
            return;
        }
        if let Some(handle) = read_u32_safe(local_ped + ENTITY_HANDLE_OFF).filter(|&h| h != 0) {
            write_ped_velocity(title.base, &title.extended_sync, handle, [0.0; 3], true);
        }
    }

    /// Rotates the local player ped in place using AOB-resolved `CPed::SetHeading`.
    ///
    /// # Safety
    /// Must run on the main script tick thread with a valid live `local_ped`.
    pub unsafe fn set_local_ped_heading(title: DiscoveredTitle, local_ped: usize, heading: f32) {
        if local_ped < MIN_USER_ADDR || !heading.is_finite() {
            return;
        }
        if let Some(ws) = title.world_sync {
            unsafe { engine_set_ped_heading(title.base, &ws, local_ped, heading) };
        }
    }

    /// Queues a live Character Creator [`ParsedAppearance`] preview onto `local_ped` using the
    /// non-blocking RAGE9 MetaPed wardrobe & body-shape streaming manager.
    ///
    /// # Safety
    /// Must run on the main script tick thread with a valid live `local_ped`.
    pub unsafe fn apply_local_ped_preview_appearance(
        &mut self,
        title: DiscoveredTitle,
        local_ped: usize,
        local_pos: [f32; 3],
        app: &ParsedAppearance,
    ) -> bool {
        if local_ped < MIN_USER_ADDR {
            return false;
        }
        let req = parsed_appearance_to_wardrobe_request(app);
        if !req.is_empty() && title.world_3d_sync.metaped_wardrobe.has_direct_equip_pipeline() {
            self.wardrobe_mgr
                .queue_ped_wardrobe(0, local_ped, local_pos, &req);
            let stats = self
                .wardrobe_mgr
                .tick(title.base, &title.world_3d_sync.metaped_wardrobe);
            crate::diag_log::log(
                "metaped_wardrobe_queue",
                &format!(
                    "ped=local items={} body={} req={} eq={} body_ok={}",
                    req.items.len(),
                    req.body_shape.has_any(),
                    stats.requested,
                    stats.equipped,
                    stats.body_applied
                ),
            );
            return true;
        }
        let Some(handle) = read_u32_safe(local_ped + ENTITY_HANDLE_OFF).filter(|&h| h != 0) else {
            return false;
        };
        unsafe {
            engine_apply_ped_appearance(title.base, &title.world_3d_sync, local_ped, handle, app)
        }
    }

    /// Advances all queued local and remote MetaPed wardrobe streaming/equip jobs by one tick.
    pub fn tick_wardrobe(&mut self, title: DiscoveredTitle) -> crate::metaped_wardrobe::WardrobeTickStats {
        let stats = self
            .wardrobe_mgr
            .tick(title.base, &title.world_3d_sync.metaped_wardrobe);
        if stats.equipped > 0 || stats.body_applied > 0 || stats.expired > 0 {
            crate::diag_log::log(
                "metaped_wardrobe_tick",
                &format!(
                    "req={} eq={} body={} exp={} active={}",
                    stats.requested,
                    stats.equipped,
                    stats.body_applied,
                    stats.expired,
                    stats.active_peds
                ),
            );
        }
        stats
    }

    /// Teleports the local player ped authoritatively using AOB-resolved `CPed::Teleport`
    /// (and sets heading when finite).
    ///
    /// # Safety
    /// Must run on the main script tick thread with a valid live `local_ped`.
    pub unsafe fn teleport_local_ped(
        title: DiscoveredTitle,
        local_ped: usize,
        pos: [f32; 3],
        heading: f32,
    ) -> bool {
        if local_ped < MIN_USER_ADDR || !is_valid_world_pos(pos) {
            return false;
        }
        type TpFn = unsafe extern "C" fn(*mut u8, *const Vec4Aligned);
        let tp: TpFn = unsafe { std::mem::transmute(title.base + title.resolved.ped_teleport) };
        let v = Vec4Aligned([
            sanitize_f32(pos[0]),
            sanitize_f32(pos[1]),
            sanitize_f32(pos[2]),
            0.0,
        ]);
        unsafe { tp(local_ped as *mut u8, &v) };
        if heading.is_finite()
            && let Some(ws) = title.world_sync
        {
            unsafe { engine_set_ped_heading(title.base, &ws, local_ped, heading) };
        }
        true
    }

    /// Drives any pending local ped model swap (`CPed::DestroyWrapper` -> `CGame::CreatePlayer`).
    /// Returns `true` if `LOCAL_PLAYER` was recreated this tick (caller must not dereference the
    /// old pre-swap `local_ped` pointer on this tick).
    ///
    /// # Safety
    /// Must run exclusively on the game's main script tick thread while `title` is valid.
    pub unsafe fn step_local_model_swap(
        &mut self,
        title: DiscoveredTitle,
        local_pos: [f32; 3],
        local_heading: f32,
        in_vehicle: bool,
        now: Instant,
    ) -> bool {
        let Some(ws) = title.world_sync else {
            self.pending_local_swap = None;
            self.stale_local_reqs.clear();
            self.last_local_swap_at = None;
            return false;
        };
        for mut stale in self.stale_local_reqs.drain(..) {
            unsafe { engine_ped_model_release(title.base, &ws, &mut stale) };
        }
        let Some(mut swap) = self.pending_local_swap.take() else {
            return false;
        };

        // Step 1: Resolve `fw_model_id` and start async streaming request.
        if swap.fw_model_id == INVALID_MODEL_ID {
            let Some((_, fw_id, mtype)) =
                (unsafe { engine_get_model_info_from_hash(title.base, &ws, swap.model_hash) })
            else {
                crate::diag_log::log(
                    "local_swap_err",
                    &format!("model=0x{:016x} not_found", swap.model_hash),
                );
                return false;
            };
            if mtype != MODEL_TYPE_PED {
                return false;
            }
            swap.fw_model_id = fw_id;
            let mut var12 = unsafe { engine_gen_default_ped_variation(title.base, &ws, fw_id) };
            if var12_needs_random_outfit(&var12)
                && let Some(rand_rva) = title.extended_sync.ped_gen_random_variation
            {
                var12 = unsafe { engine_gen_random_ped_variation(title.base, rand_rva, fw_id) };
            }
            unsafe {
                engine_ped_model_request_async(title.base, &ws, &mut swap.req, fw_id, &var12);
            }
            self.pending_local_swap = Some(swap);
            return false;
        }

        // Step 2: Poll non-blocking until resident in RAM.
        let loaded = unsafe { engine_ped_model_req_is_loaded(title.base, &ws, &swap.req) }
            && unsafe { engine_have_assets_loaded(title.base, &ws, swap.fw_model_id) };
        if !loaded {
            if now.saturating_duration_since(swap.started) >= MODEL_REQ_TIMEOUT {
                unsafe { engine_ped_model_release(title.base, &ws, &mut swap.req) };
                crate::diag_log::log(
                    "local_swap_timeout",
                    &format!("model=0x{:016x}", swap.model_hash),
                );
            } else {
                self.pending_local_swap = Some(swap);
            }
            return false;
        }

        // Step 3: Wait until on foot so we never destroy a seated driver.
        if in_vehicle {
            if now.saturating_duration_since(swap.started) >= MODEL_REQ_TIMEOUT {
                unsafe { engine_ped_model_release(title.base, &ws, &mut swap.req) };
            } else {
                self.pending_local_swap = Some(swap);
            }
            return false;
        }

        // Step 3b: Enforce 1500 ms minimum cooldown between consecutive destroy+recreate swaps.
        if is_local_model_swap_cooling_down(self.last_local_swap_at, now) {
            self.pending_local_swap = Some(swap);
            return false;
        }

        let local_player_addr = title.base + title.resolved.local_player;
        let old_player = read_usize_safe(local_player_addr)
            .map(|p| untag_ptr(p as u64))
            .unwrap_or(0);
        if old_player < MIN_USER_ADDR {
            unsafe { engine_ped_model_release(title.base, &ws, &mut swap.req) };
            return false;
        }

        let mut pos16 = Vec4Aligned([
            sanitize_f32(local_pos[0]),
            sanitize_f32(local_pos[1]),
            sanitize_f32(local_pos[2]),
            0.0,
        ]);
        // Unfreeze physics right before destroying `old_player` so a frozen Character Creator
        // ped never leaves dangling physics state during `engine_destroy_ped`.
        let _ = unsafe { Self::set_local_ped_frozen(title, old_player, false) };
        self.last_local_swap_at = Some(now);
        unsafe { engine_destroy_ped(title.base, &ws, old_player) };
        if read_usize_safe(local_player_addr).unwrap_or(1) != 0 {
            unsafe { engine_ped_model_release(title.base, &ws, &mut swap.req) };
            return true;
        }

        let raw_var12 = unsafe { engine_ped_model_req_resolve_var12(title.base, &ws, &swap.req) };
        let resolved_var12 = normalize_streamed_var12(raw_var12);
        let outfit_hash = u32::from_le_bytes([
            resolved_var12[0],
            resolved_var12[1],
            resolved_var12[2],
            resolved_var12[3],
        ]);

        type CreatePlayerFn = unsafe extern "C" fn(*mut Vec4Aligned, u64);
        let create_player: CreatePlayerFn =
            unsafe { std::mem::transmute(title.base + title.resolved.create_player) };
        let bypass_guard = LocalSwapPreloadGuard::arm(swap.fw_model_id, resolved_var12);
        unsafe {
            create_player(&mut pos16, swap.model_hash);
        }
        let bypassed = bypass_guard.was_bypassed();
        drop(bypass_guard);
        unsafe {
            engine_ped_model_release(title.base, &ws, &mut swap.req);
        }

        if let Some(new_player) = read_usize_safe(local_player_addr)
            .map(|p| untag_ptr(p as u64))
            .filter(|&p| p >= MIN_USER_ADDR)
        {
            if local_heading.is_finite() {
                unsafe { engine_set_ped_heading(title.base, &ws, new_player, local_heading) };
            }
            self.last_friendly_attack_local_ped = 0;
            self.local_appearance_ped_ptr = 0;
            crate::diag_log::log(
                "local_swap_ok",
                &format!(
                    "model=0x{:016x} outfit=0x{:08x} bypass={bypassed}",
                    swap.model_hash, outfit_hash
                ),
            );
        }
        true
    }

    /// Synchronizes remote players, remote vehicles, and server clock/weather onto the live
    /// host engine world on the main script tick thread.
    ///
    /// # Safety
    /// Must run exclusively on the game's main script tick thread while `title` is valid.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn step_main_thread(
        &mut self,
        title: DiscoveredTitle,
        local_player_id: Option<PlayerId>,
        local_ped: usize,
        local_pos: [f32; 3],
        local_veh_ptr: Option<usize>,
        local_seat_idx: i8,
        local_veh_net_id: NetEntityId,
        remote_players: &[(PlayerId, PlayerState)],
        remote_vehicles: &[(NetEntityId, VehicleState)],
        state_bags: &StateBagStore,
        control_env: bool,
        now: Instant,
    ) {
        let Some(ws) = title.world_sync else {
            return;
        };
        let ext = title.extended_sync;
        let cv = title.combat_veh_sync;
        let w3d = title.world_3d_sync;
        self.tick_counter = self.tick_counter.wrapping_add(1);

        // 0. Enable `CanAttackFriendly` (flag 121) once per local ped so melee lock-on works
        //    against remote MP players when `ped_comp_config_flags` is AOB-resolved.
        if local_ped >= MIN_USER_ADDR
            && local_ped != self.last_friendly_attack_local_ped
            && let Some(handle) = read_u32_safe(local_ped + ENTITY_HANDLE_OFF)
            && unsafe { enable_ped_can_attack_friendly(title.base, &ext, handle) }
        {
            self.last_friendly_attack_local_ped = local_ped;
        }

        // 1. Apply or release server clock, weather & Full Map FOW reveal.
        if control_env {
            if let Some(env) = self.env.pending_env.take() {
                unsafe { apply_world_env(title.base, &ws, &mut self.env, &env) };
            }
            let _ = apply_map_fow_reveal(title.base, &ext, &mut self.env, true);
        } else if self.env.pending_release {
            self.env.pending_release = false;
            release_world_env(title.base, &ws, &ext, &mut self.env);
        }

        // 2. Apply queued authoritative world door state updates (`WorldSyncEvent::DoorState`).
        if !self.pending_doors.is_empty() {
            let doors = std::mem::take(&mut self.pending_doors);
            for door in doors {
                if unsafe { engine_apply_door_state(title.base, &cv, &door) } {
                    record_applied_door(&mut self.applied_doors, door, MAX_APPLIED_DOORS);
                }
            }
        }

        // 3. Reconcile remote vehicles FIRST so multi-passenger seat warping finds newly spawned
        //    vehicles immediately on the same tick.
        let local_is_driver = local_seat_idx == 0;
        // `None` if this pass destroyed the local player's vehicle (wsync-02).
        let local_veh_ptr = unsafe {
            self.sync_remote_vehicles(
                title.base,
                &title.resolved,
                &ws,
                &cv,
                local_veh_ptr,
                local_is_driver,
                remote_vehicles,
                state_bags,
                now,
            )
        };

        // 4. Reconcile remote player avatars (SmoothDamp, bUpdatePhysics=1, punchable physics,
        //    weapon equip, downed state, multi-passenger seat warp, despawn).
        unsafe {
            self.sync_remote_peds(
                title.base,
                &title.resolved,
                &ws,
                &ext,
                &cv,
                local_pos,
                local_veh_ptr,
                local_veh_net_id,
                remote_players,
                now,
            );
        }

        // 5. Reconcile synced clothing & appearance (`character:appearance` JSON) on local & remote peds.
        if let Some(lpid) = local_player_id
            && local_ped >= MIN_USER_ADDR
            && let Some(BagValue::Str(json)) =
                state_bags.get(BagTarget::Player(lpid), CHARACTER_APPEARANCE_BAG_KEY)
        {
            let ped_changed = local_ped != self.local_appearance_ped_ptr;
            let json_changed = self
                .applied_appearances
                .get(&lpid)
                .is_none_or(|prev| prev != json);
            if (ped_changed || json_changed)
                && let Some(parsed) = parse_appearance_state_bag_json(json)
            {
                let req = parsed_appearance_to_wardrobe_request(&parsed);
                if !req.is_empty() && w3d.metaped_wardrobe.has_direct_equip_pipeline() {
                    self.wardrobe_mgr
                        .queue_ped_wardrobe(0, local_ped, local_pos, &req);
                    crate::diag_log::log(
                        "metaped_wardrobe_sync",
                        &format!(
                            "ped=local pid={} items={} body={}",
                            lpid.raw(),
                            req.items.len(),
                            req.body_shape.has_any()
                        ),
                    );
                } else if let Some(handle) = read_u32_safe(local_ped + ENTITY_HANDLE_OFF) {
                    let _ = unsafe {
                        engine_apply_ped_appearance(title.base, &w3d, local_ped, handle, &parsed)
                    };
                }
                self.applied_appearances.insert(lpid, json.clone());
                self.local_appearance_ped_ptr = local_ped;
            }
        }
        for (&pid, av) in &self.avatars {
            if !is_valid_ped_entity(av.ped_ptr, av.handle, av.vtable) {
                continue;
            }
            if let Some(BagValue::Str(json)) =
                state_bags.get(BagTarget::Player(pid), CHARACTER_APPEARANCE_BAG_KEY)
            {
                let json_changed = self
                    .applied_appearances
                    .get(&pid)
                    .is_none_or(|prev| prev != json);
                if json_changed
                    && let Some(parsed) = parse_appearance_state_bag_json(json)
                {
                    let req = parsed_appearance_to_wardrobe_request(&parsed);
                    if !req.is_empty() && w3d.metaped_wardrobe.has_direct_equip_pipeline() {
                        self.wardrobe_mgr.queue_ped_wardrobe(
                            u64::from(pid.raw()),
                            av.ped_ptr,
                            av.last_pos,
                            &req,
                        );
                        crate::diag_log::log(
                            "metaped_wardrobe_sync",
                            &format!(
                                "ped=remote pid={} items={} body={}",
                                pid.raw(),
                                req.items.len(),
                                req.body_shape.has_any()
                            ),
                        );
                    } else {
                        let _ = unsafe {
                            engine_apply_ped_appearance(
                                title.base,
                                &w3d,
                                av.ped_ptr,
                                av.handle,
                                &parsed,
                            )
                        };
                    }
                    self.applied_appearances.insert(pid, json.clone());
                }
            }
        }
        self.applied_appearances
            .retain(|pid, _| Some(*pid) == local_player_id || self.avatars.contains_key(pid));
        let wstats = self.tick_wardrobe(title);
        if wstats.equipped > 0 {
            // Re-wake RAGE9's standing locomotion graph on remote peds whenever MetaPed wardrobe
            // equip rebuilds their skeleton, preventing post-equip T-pose/A-pose.
            for av in self.avatars.values() {
                if is_valid_ped_entity(av.ped_ptr, av.handle, av.vtable) {
                    let _ = unsafe {
                        crate::locomotion::issue_go_to_point_task(
                            title.base,
                            &ext,
                            av.handle,
                            av.last_pos,
                            1.0,
                        )
                    };
                }
            }
        }

        // 6. Apply queued synced emotes (`WorldSyncEvent::AnimSync`) on local & remote peds.
        if !self.pending_anims.is_empty() {
            let anims = std::mem::take(&mut self.pending_anims);
            for anim in anims {
                let is_stop = anim.dict_hash == 0 || anim.clip_hash == 0;
                if is_stop {
                    self.active_anims.remove(&anim.player_id);
                } else {
                    self.active_anims.insert(anim.player_id, anim.clone());
                }
                if Some(anim.player_id) == local_player_id {
                    if local_ped >= MIN_USER_ADDR
                        && let Some(handle) = read_u32_safe(local_ped + ENTITY_HANDLE_OFF)
                    {
                        let _ = unsafe {
                            engine_apply_ped_anim(title.base, &w3d, &ext, local_ped, handle, &anim)
                        };
                    }
                } else if let Some(av) = self.avatars.get(&anim.player_id)
                    && is_valid_ped_entity(av.ped_ptr, av.handle, av.vtable)
                {
                    let _ = unsafe {
                        engine_apply_ped_anim(title.base, &w3d, &ext, av.ped_ptr, av.handle, &anim)
                    };
                }
            }
        }
        self.active_anims
            .retain(|pid, _| Some(*pid) == local_player_id || self.avatars.contains_key(pid));

        // 7. Reconcile replicated `WorldProp` and `ServerPed` entries from State Bags.
        self.sync_replicated_props(state_bags);
        self.sync_replicated_peds(state_bags);
    }

    /// OneSync ambient vehicle sync (1 Hz on main script thread):
    /// - When `is_pop_owner == true` (empty fresh zone): promotes up to 6 nearby local ambient
    ///   street vehicles within `120 m` to the server so all players see the exact same cars.
    /// - When `is_pop_owner == false` (populated zone / relog): cleanly despawns leftover local
    ///   untracked ambient vehicles (max 4/sweep) so only server-synced vehicles exist.
    ///
    /// # Safety
    /// Must run exclusively on the game's main script tick thread while `title` is valid.
    pub unsafe fn step_onesync_ambient_vehicles(
        &mut self,
        title: DiscoveredTitle,
        local_pos: [f32; 3],
        local_veh_ptr: Option<usize>,
        is_pop_owner: bool,
        now: Instant,
        out_promotions: &mut Vec<VehicleState>,
    ) {
        let Some(ws) = title.world_sync else {
            return;
        };
        self.promoted_local_vehs
            .retain(|_, ts| now.saturating_duration_since(*ts) < Duration::from_secs(15));

        let veh_pool_global = title.base + title.resolved.veh_pool;
        let pool_entries = scan_veh_pool_live(veh_pool_global);
        if pool_entries.is_empty() {
            return;
        }
        static LOGGED_AMBIENT_VEHS: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        if !LOGGED_AMBIENT_VEHS.swap(true, std::sync::atomic::Ordering::Relaxed) {
            let sample: Vec<String> = pool_entries
                .iter()
                .take(8)
                .map(|(_, m, p, _)| format!("0x{m:016x}@[{:.1},{:.1},{:.1}]", p[0], p[1], p[2]))
                .collect();
            crate::diag_log::log(
                "ambient_veh_models",
                &format!("count={} sample=[{}]", pool_entries.len(), sample.join(",")),
            );
        }

        if is_pop_owner {
            let mut candidates: Vec<(f32, usize, u64, [f32; 3], f32)> = Vec::new();
            for (veh_ptr, model, pos, heading) in pool_entries {
                if local_veh_ptr == Some(veh_ptr)
                    || self.vehicles.values().any(|rv| rv.veh_ptr == veh_ptr)
                    || self.promoted_local_vehs.contains_key(&veh_ptr)
                {
                    continue;
                }
                let d2 = dist_sq_3d(local_pos, pos);
                if d2 > 120.0 * 120.0 {
                    continue;
                }
                // Skip if already within 5.5 m of a server-tracked vehicle.
                if self
                    .vehicles
                    .values()
                    .any(|rv| dist_sq_3d(rv.last_pos, pos) <= 5.5 * 5.5)
                {
                    continue;
                }
                candidates.push((d2, veh_ptr, model, pos, heading));
            }
            candidates.sort_by(|a, b| a.0.total_cmp(&b.0));
            for (_, veh_ptr, model, pos, heading) in candidates.into_iter().take(6) {
                self.promoted_local_vehs.insert(veh_ptr, now);
                let half = sanitize_f32(heading) * 0.5;
                out_promotions.push(VehicleState {
                    net_id: NetEntityId::NONE,
                    owner: PlayerId::NONE,
                    model,
                    pos,
                    rot_quat: [0.0, 0.0, half.sin(), half.cos()],
                    vel: [0.0; 3],
                    ang_vel: [0.0; 3],
                    steer_angle: 0.0,
                    flags: VEHICLE_FLAG_AMBIENT_PROMOTE,
                    seat_occupants: Vec::new(),
                });
            }
        } else {
            let mut destroyed = 0usize;
            for (veh_ptr, _model, pos, _heading) in pool_entries {
                if destroyed >= 4 {
                    break;
                }
                let is_tracked = self.vehicles.values().any(|rv| rv.veh_ptr == veh_ptr);
                let is_promoted = self.promoted_local_vehs.contains_key(&veh_ptr);
                let d2 = dist_sq_3d(local_pos, pos);
                if !should_sweep_ambient_vehicle(
                    veh_ptr,
                    local_veh_ptr,
                    self.last_local_veh_ptr,
                    is_tracked,
                    is_promoted,
                    d2,
                    now,
                ) {
                    continue;
                }
                unsafe { engine_destroy_vehicle(title.base, &ws, veh_ptr) };
                destroyed += 1;
            }
        }
    }

    /// Cleanly despawns all spawned remote peds/vehicles, releases pending streaming requests,
    /// and restores SP clock/weather/FOW overrides.
    ///
    /// # Safety
    /// Must run on the main script tick thread (or during explicit detach while world is alive).
    pub unsafe fn despawn_all(&mut self, title: DiscoveredTitle) {
        let Some(ws) = title.world_sync else {
            self.clear_tracking();
            return;
        };
        for (_, av) in self.avatars.drain() {
            if is_valid_ped_entity(av.ped_ptr, av.handle, av.vtable) {
                unsafe { engine_destroy_ped(title.base, &ws, av.ped_ptr) };
            }
        }
        for (_, rv) in self.vehicles.drain() {
            if is_valid_vehicle_entity(rv.veh_ptr, rv.handle, rv.vtable) {
                unsafe { engine_destroy_vehicle(title.base, &ws, rv.veh_ptr) };
            }
        }
        for (_, mut req) in self.pending_ped_models.drain() {
            unsafe { engine_ped_model_release(title.base, &ws, &mut req.req) };
        }
        if let Some(mut swap) = self.pending_local_swap.take()
            && swap.fw_model_id != INVALID_MODEL_ID
        {
            unsafe { engine_ped_model_release(title.base, &ws, &mut swap.req) };
        }
        for mut stale in self.stale_local_reqs.drain(..) {
            unsafe { engine_ped_model_release(title.base, &ws, &mut stale) };
        }
        self.pending_veh_models.clear();
        self.ped_spawn_cooldown.clear();
        self.veh_spawn_cooldown.clear();
        self.promoted_local_vehs.clear();
        self.last_local_veh_ptr = None;
        self.pending_doors.clear();
        self.applied_doors.clear();
        self.pending_anims.clear();
        self.active_anims.clear();
        self.applied_appearances.clear();
        self.local_appearance_ped_ptr = 0;
        self.wardrobe_mgr.clear();
        self.replicated_props.clear();
        self.replicated_peds.clear();
        self.onesync_pop_mode.clear();
        self.last_friendly_attack_local_ped = 0;
        release_world_env(title.base, &ws, &title.extended_sync, &mut self.env);
    }

    /// Clears Rust tracking tables without calling into game memory (used during process exit).
    pub fn clear_tracking(&mut self) {
        self.avatars.clear();
        self.vehicles.clear();
        self.pending_ped_models.clear();
        self.ped_spawn_cooldown.clear();
        self.pending_veh_models.clear();
        self.veh_spawn_cooldown.clear();
        self.promoted_local_vehs.clear();
        self.last_local_veh_ptr = None;
        self.pending_local_swap = None;
        self.stale_local_reqs.clear();
        self.last_local_swap_at = None;
        self.pending_doors.clear();
        self.applied_doors.clear();
        self.pending_anims.clear();
        self.active_anims.clear();
        self.applied_appearances.clear();
        self.local_appearance_ped_ptr = 0;
        self.wardrobe_mgr.clear();
        self.replicated_props.clear();
        self.replicated_peds.clear();
        self.onesync_pop_mode.clear();
        self.last_friendly_attack_local_ped = 0;
        self.env = EnvSyncState::default();
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn sync_remote_peds(
        &mut self,
        base: usize,
        core: &ResolvedHostCore,
        ws: &ResolvedWorldSync,
        ext: &ResolvedExtendedSync,
        cv: &ResolvedCombatVehicleSync,
        local_pos: [f32; 3],
        local_veh_ptr: Option<usize>,
        local_veh_net_id: NetEntityId,
        remote_players: &[(PlayerId, PlayerState)],
        now: Instant,
    ) {
        self.scratch_live_peds.clear();
        for &(id, _) in remote_players {
            self.scratch_live_peds.insert(id);
        }
        self.scratch_stale_peds.clear();
        for &id in self.avatars.keys() {
            if !self.scratch_live_peds.contains(&id) {
                self.scratch_stale_peds.push(id);
            }
        }
        for i in 0..self.scratch_stale_peds.len() {
            let pid = self.scratch_stale_peds[i];
            self.ped_spawn_cooldown.remove(&pid);
            self.wardrobe_mgr.cancel_ped(u64::from(pid.raw()));
            self.applied_appearances.remove(&pid);
            if let Some(av) = self.avatars.remove(&pid) {
                if is_valid_ped_entity(av.ped_ptr, av.handle, av.vtable) {
                    unsafe { engine_destroy_ped(base, ws, av.ped_ptr) };
                }
                crate::diag_log::log(
                    "remote_ped_despawn",
                    &format!(
                        "pid={} handle=0x{:08x} active={}",
                        pid.raw(),
                        av.handle,
                        self.avatars.len()
                    ),
                );
            }
        }

        // Expire timed-out async ped model requests cleanly.
        self.scratch_expired_models.clear();
        for (&h, req) in &self.pending_ped_models {
            if now.saturating_duration_since(req.started) >= MODEL_REQ_TIMEOUT {
                self.scratch_expired_models.push(h);
            }
        }
        for i in 0..self.scratch_expired_models.len() {
            let hash = self.scratch_expired_models[i];
            if let Some(mut req) = self.pending_ped_models.remove(&hash) {
                unsafe { engine_ped_model_release(base, ws, &mut req.req) };
            }
        }

        for &(pid, ref st) in remote_players {
            if !is_valid_world_pos(st.pos) {
                continue;
            }
            // Validate existing avatar handle + vtable; drop & respawn if engine recycled the slot.
            let need_respawn = match self.avatars.get(&pid) {
                Some(av) => {
                    !is_valid_ped_entity(av.ped_ptr, av.handle, av.vtable)
                        || (st.ped_model != 0 && av.ped_model != st.ped_model)
                }
                None => true,
            };
            if need_respawn {
                if let Some(old) = self.avatars.remove(&pid) {
                    self.wardrobe_mgr.cancel_ped(u64::from(pid.raw()));
                    self.applied_appearances.remove(&pid);
                    if is_valid_ped_entity(old.ped_ptr, old.handle, old.vtable) {
                        unsafe { engine_destroy_ped(base, ws, old.ped_ptr) };
                    }
                }
                if st.ped_model == 0 || self.avatars.len() >= MAX_REMOTE_PEDS {
                    continue;
                }
                if self
                    .ped_spawn_cooldown
                    .get(&pid)
                    .is_some_and(|&until| now < until)
                {
                    continue;
                }
                if let Some((ped_ptr, handle, vtable)) =
                    unsafe { self.try_spawn_remote_ped(base, core, ws, pid, st, now) }
                {
                    self.ped_spawn_cooldown.remove(&pid);
                    let ai_configured =
                        unsafe { configure_remote_ped_combat_ai(base, ext, handle) };
                    let loco_ready = crate::locomotion::is_locomotion_ready(ext);
                    // Wake up RAGE9's locomotion/idle graph immediately on spawn so stationary
                    // remote peds drop out of A-pose into natural standing idle.
                    let _ = unsafe {
                        crate::locomotion::issue_go_to_point_task(base, ext, handle, st.pos, 1.0)
                    };
                    self.avatars.insert(
                        pid,
                        RemoteAvatar {
                            ped_ptr,
                            handle,
                            vtable,
                            ped_model: st.ped_model,
                            last_pos: st.pos,
                            last_heading: st.heading,
                            last_portal_pos: st.pos,
                            loco: crate::locomotion::RemotePedLocoState::with_initial_heading(
                                st.heading,
                            ),
                            anim_graph_loco: AnimGraphLocoState::new(),
                            spawned_at: now,
                            ticks_since_spawn: 0,
                            last_update: now,
                            ai_configured,
                            equipped_weapon: 0,
                            seated_veh: None,
                            downed: false,
                        },
                    );
                    crate::diag_log::log(
                        "remote_ped_spawn",
                        &format!(
                            "pid={} handle=0x{:08x} model=0x{:016x} ai={} loco={} active={}",
                            pid.raw(),
                            handle,
                            st.ped_model,
                            ai_configured,
                            loco_ready,
                            self.avatars.len()
                        ),
                    );
                }
                continue;
            }

            // Look up target vehicle pointer for multi-passenger seat warping before borrowing avatar mutably.
            let desired_seat = if (st.flags & player_flags::IN_VEHICLE) != 0
                && st.veh_net_id.is_valid()
                && (0..=MAX_VEHICLE_SEAT_IDX).contains(&st.seat_idx)
            {
                let vptr = self
                    .vehicles
                    .get(&st.veh_net_id)
                    .map(|rv| rv.veh_ptr)
                    .or_else(|| {
                        (local_veh_net_id.is_valid() && local_veh_net_id == st.veh_net_id)
                            .then_some(local_veh_ptr)
                            .flatten()
                    });
                vptr.map(|ptr| (st.veh_net_id, st.seat_idx, ptr))
            } else {
                None
            };

            let Some(av) = self.avatars.get_mut(&pid) else {
                continue;
            };
            if !av.ai_configured {
                av.ai_configured = unsafe { configure_remote_ped_combat_ai(base, ext, av.handle) };
            }

            // Equip remote ped weapon on change (`weapon_hash`).
            let desired_weapon = normalize_weapon_hash(st.weapon_hash);
            if av.equipped_weapon != desired_weapon {
                let _ = unsafe { engine_equip_ped_weapon(base, cv, av.handle, desired_weapon) };
                av.equipped_weapon = desired_weapon;
            }

            // Mirror remote downed/dead state cleanly.
            let is_dead = (st.flags & player_flags::DEAD) != 0;
            if av.downed != is_dead {
                let _ = unsafe { engine_set_ped_downed(base, cv, av.ped_ptr, is_dead) };
                av.downed = is_dead;
            }

            // Multi-passenger seat warp: when seated in a tracked vehicle, warp once into `seat_idx`
            // and skip on-foot position writes so driver + passengers ride together with zero fighting!
            if let Some((veh_nid, seat_idx, veh_ptr)) = desired_seat {
                if av.seated_veh != Some((veh_nid, seat_idx)) {
                    let _ = unsafe {
                        engine_warp_ped_into_vehicle_seat(base, cv, av.ped_ptr, veh_ptr, seat_idx)
                    };
                    av.seated_veh = Some((veh_nid, seat_idx));
                }
                av.last_pos = st.pos;
                av.last_heading = sanitize_f32(st.heading);
                av.last_update = now;
                continue;
            } else if av.seated_veh.is_some() {
                av.seated_veh = None;
            }
            // Distance-tiered cadence staggered by player_id so distant crowds never spike CPU.
            let dist_sq = dist_sq_3d(local_pos, st.pos);
            let stride = ped_sync_stride_for_dist_sq(dist_sq);
            if stride > 1
                && !(self.tick_counter.wrapping_add(u64::from(pid.raw()))).is_multiple_of(stride)
            {
                continue;
            }

            let dt_s = now
                .saturating_duration_since(av.last_update)
                .as_secs_f32()
                .clamp(0.004, 0.12);
            av.last_update = now;

            // Spawn-visibility grace window: avoid overwriting a freshly spawned remote ped's
            // position on frame 0/1 so RAGE9 finishes initial draw registration cleanly.
            if is_in_spawn_visibility_grace(av.spawned_at, now, av.ticks_since_spawn) {
                av.ticks_since_spawn = av.ticks_since_spawn.saturating_add(1);
                continue;
            }
            av.ticks_since_spawn = av.ticks_since_spawn.saturating_add(1);

            // Ground-Z preservation: keep grounded Z within 2.5 m so feet stay planted.
            let engine_pos = read_entity_pos(av.ped_ptr).unwrap_or(av.last_pos);
            let (final_z, z_snapped) = resolve_on_foot_ground_z(engine_pos[2], st.pos[2]);
            let target_pos = [st.pos[0], st.pos[1], final_z];
            let drift_sq = dist_sq_3d(engine_pos, target_pos);
            let force_snap = z_snapped || drift_sq > LOCO_HARD_SNAP_DIST_SQ;

            // Priority 0/1 melee hit-reaction / ragdoll yield (`< 3.0 m` drift, non-warp).
            let has_reaction = unsafe { has_active_hit_reaction_or_ragdoll(base, ext, av.handle) };
            if should_yield_for_hit_reaction(has_reaction, drift_sq, force_snap) {
                av.last_pos = engine_pos;
                av.loco.track_vel_xy = [0.0; 2];
                continue;
            }

            // Compute FiveM `NetBlenderPedNetworkVelocity` preserving live engine `curVel.z`
            // (gravity / stairs / curbs) unless vertical divergence exceeds `1.5 m`.
            let cur_vel = read_ped_velocity(base, ext, av.handle).unwrap_or([0.0; 3]);
            let (blended_net_vel, write_vel_z) = crate::locomotion::blend_ped_network_velocity(
                engine_pos,
                cur_vel,
                st.pos,
                st.vel,
                LOCO_SMOOTH_TIME_SECS,
                crate::locomotion::NET_BLENDER_MAX_VEL_DIFF_MPS,
            );

            // Drive remote ped via native RAGE9 locomotion tasks (`CTaskMoveGoToPointAndStandStill`
            // + `CTaskComplexControlMovement` + `CTaskMoveAchieveHeading` + `SetDesiredHeading`)
            // with FiveM `NetBlenderPedNetworkVelocity` blending for smooth walk/run/sprint.
            let cmd = crate::locomotion::plan_remote_ped_locomotion(
                &mut av.loco,
                engine_pos,
                av.last_heading,
                target_pos,
                st.heading,
                st.vel,
                dt_s,
                force_snap,
                now,
            );
            match cmd {
                crate::locomotion::LocomotionCommand::HardSnap { pos, heading } => {
                    unsafe {
                        engine_set_ped_pos(base, ws, av.ped_ptr, pos, true, true);
                        engine_set_ped_heading(base, ws, av.ped_ptr, heading);
                        let _ = crate::locomotion::issue_go_to_point_task(
                            base, ext, av.handle, pos, 1.0,
                        );
                    }
                    write_ped_velocity(base, ext, av.handle, [0.0, 0.0, 0.0], true);
                    av.anim_graph_loco.reset();
                    unsafe {
                        apply_anim_graph_locomotion_fallback(
                            base,
                            ext,
                            av.handle,
                            &mut av.anim_graph_loco,
                            st.vel,
                            dt_s,
                        );
                    }
                    av.last_pos = pos;
                    av.last_heading = heading;
                    av.last_portal_pos = pos;
                }
                crate::locomotion::LocomotionCommand::GoToPoint {
                    target,
                    blend_ratio,
                    desired_heading,
                    damped_pos,
                    tracking_vel_xy,
                } => {
                    let ok = unsafe {
                        crate::locomotion::issue_go_to_point_task(
                            base,
                            ext,
                            av.handle,
                            target,
                            blend_ratio,
                        )
                    };
                    if ok {
                        if !unsafe {
                            crate::locomotion::set_ped_desired_heading(
                                base,
                                ext,
                                av.handle,
                                desired_heading,
                            )
                        } {
                            unsafe { engine_set_ped_heading(base, ws, av.ped_ptr, desired_heading) };
                        }
                        if let Some(pos) = damped_pos {
                            let (update_portal, warp) = should_update_ped_portal(
                                av.last_pos,
                                av.last_portal_pos,
                                pos,
                                false,
                            );
                            unsafe {
                                engine_set_ped_pos(base, ws, av.ped_ptr, pos, update_portal, warp);
                            }
                            av.last_pos = pos;
                            if update_portal {
                                av.last_portal_pos = pos;
                            }
                        } else {
                            av.last_pos = engine_pos;
                        }
                        if tracking_vel_xy.is_some() || write_vel_z {
                            write_ped_velocity(
                                base,
                                ext,
                                av.handle,
                                blended_net_vel,
                                write_vel_z,
                            );
                        }
                        av.last_heading = desired_heading;
                    } else {
                        // Graceful fallback if locomotion AOBs or CTask pool are unavailable.
                        av.loco.rollback_failed_move_task();
                        let fallback_pos = damped_pos.unwrap_or(target_pos);
                        let (update_portal, warp) = should_update_ped_portal(
                            av.last_pos,
                            av.last_portal_pos,
                            fallback_pos,
                            false,
                        );
                        unsafe {
                            engine_set_ped_pos(
                                base,
                                ws,
                                av.ped_ptr,
                                fallback_pos,
                                update_portal,
                                warp,
                            );
                            engine_set_ped_heading(base, ws, av.ped_ptr, desired_heading);
                        }
                        if tracking_vel_xy.is_some() || write_vel_z {
                            write_ped_velocity(
                                base,
                                ext,
                                av.handle,
                                blended_net_vel,
                                write_vel_z,
                            );
                        }
                        unsafe {
                            apply_anim_graph_locomotion_fallback(
                                base,
                                ext,
                                av.handle,
                                &mut av.anim_graph_loco,
                                blended_net_vel,
                                dt_s,
                            );
                        }
                        av.last_pos = fallback_pos;
                        if update_portal {
                            av.last_portal_pos = fallback_pos;
                        }
                        av.last_heading = desired_heading;
                    }
                }
                crate::locomotion::LocomotionCommand::StopAt { heading } => {
                    let _ = unsafe {
                        crate::locomotion::clear_primary_move_task(base, ext, av.handle)
                    };
                    if !unsafe {
                        crate::locomotion::set_ped_desired_heading(base, ext, av.handle, heading)
                    } {
                        unsafe { engine_set_ped_heading(base, ws, av.ped_ptr, heading) };
                    }
                    // Preserve live engine Z velocity when stopping on stairs/slopes.
                    write_ped_velocity(base, ext, av.handle, [0.0, 0.0, cur_vel[2]], false);
                    av.last_pos = engine_pos;
                    av.last_heading = heading;
                }
                crate::locomotion::LocomotionCommand::AchieveHeading { heading } => {
                    let ok = unsafe {
                        crate::locomotion::issue_achieve_heading_task(base, ext, av.handle, heading)
                    };
                    if ok {
                        let _ = unsafe {
                            crate::locomotion::set_ped_desired_heading(
                                base, ext, av.handle, heading,
                            )
                        };
                    } else {
                        unsafe { engine_set_ped_heading(base, ws, av.ped_ptr, heading) };
                    }
                    av.last_pos = engine_pos;
                    av.last_heading = heading;
                }
                crate::locomotion::LocomotionCommand::HoldNativeTask {
                    desired_heading,
                    update_heading,
                    damped_pos,
                    tracking_vel_xy,
                } => {
                    if let Some(pos) = damped_pos {
                        let (update_portal, warp) =
                            should_update_ped_portal(av.last_pos, av.last_portal_pos, pos, false);
                        unsafe {
                            engine_set_ped_pos(base, ws, av.ped_ptr, pos, update_portal, warp);
                        }
                        av.last_pos = pos;
                        if update_portal {
                            av.last_portal_pos = pos;
                        }
                    } else {
                        av.last_pos = engine_pos;
                    }
                    if tracking_vel_xy.is_some() || write_vel_z {
                        write_ped_velocity(base, ext, av.handle, blended_net_vel, write_vel_z);
                    }
                    if update_heading {
                        if !unsafe {
                            crate::locomotion::set_ped_desired_heading(
                                base,
                                ext,
                                av.handle,
                                desired_heading,
                            )
                        } {
                            unsafe { engine_set_ped_heading(base, ws, av.ped_ptr, desired_heading) };
                        }
                        av.last_heading = desired_heading;
                    }
                }
            }
        }
    }

    unsafe fn try_spawn_remote_ped(
        &mut self,
        base: usize,
        core: &ResolvedHostCore,
        ws: &ResolvedWorldSync,
        pid: PlayerId,
        st: &PlayerState,
        now: Instant,
    ) -> Option<(usize, u32, usize)> {
        let model_hash = st.ped_model;
        if let Some(pending) = self.pending_ped_models.get(&model_hash) {
            if !unsafe { engine_ped_model_req_is_loaded(base, ws, &pending.req) }
                || !unsafe { engine_have_assets_loaded(base, ws, pending.fw_model_id) }
            {
                return None;
            }
            let raw_var12 = unsafe { engine_ped_model_req_resolve_var12(base, ws, &pending.req) };
            let var12 = normalize_streamed_var12(raw_var12);
            let fw_model_id = pending.fw_model_id;
            let spawned = unsafe {
                engine_spawn_ped(base, core, ws, fw_model_id, &var12, st.pos, st.heading)
            };
            if spawned.is_some() {
                if let Some(mut req) = self.pending_ped_models.remove(&model_hash) {
                    unsafe { engine_ped_model_release(base, ws, &mut req.req) };
                }
            } else {
                // Cooldown prevents 60 Hz spawn loops if pool allocation or validation ever fails.
                self.ped_spawn_cooldown
                    .insert(pid, now + SPAWN_FAIL_COOLDOWN);
            }
            return spawned;
        }

        if self.pending_ped_models.len() >= MAX_PENDING_MODEL_REQUESTS {
            return None;
        }
        let resolved = unsafe { engine_get_model_info_from_hash(base, ws, model_hash) }
            .filter(|&(_, _, mt)| mt == MODEL_TYPE_PED)
            .or_else(|| {
                let fallback = crate::overlay_ui::DEFAULT_RP_PED_MODEL;
                (model_hash != fallback)
                    .then(|| unsafe { engine_get_model_info_from_hash(base, ws, fallback) })
                    .flatten()
                    .filter(|&(_, _, mt)| mt == MODEL_TYPE_PED)
            });
        let (_, fw_model_id, _) = resolved?;
        let var12 = unsafe { engine_gen_default_ped_variation(base, ws, fw_model_id) };
        let mut req = Box::new(PedModelRequestBuf::zeroed());
        unsafe { engine_ped_model_request_async(base, ws, &mut req, fw_model_id, &var12) };
        self.pending_ped_models.insert(
            model_hash,
            PendingPedModel {
                fw_model_id,
                req,
                started: now,
            },
        );
        None
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn sync_remote_vehicles(
        &mut self,
        base: usize,
        core: &ResolvedHostCore,
        ws: &ResolvedWorldSync,
        cv: &ResolvedCombatVehicleSync,
        mut local_veh_ptr: Option<usize>,
        local_is_driver: bool,
        remote_vehicles: &[(NetEntityId, VehicleState)],
        state_bags: &StateBagStore,
        now: Instant,
    ) -> Option<usize> {
        self.scratch_live_vehs.clear();
        for &(id, _) in remote_vehicles {
            self.scratch_live_vehs.insert(id);
        }
        prune_spawn_cooldowns(&mut self.veh_spawn_cooldown, &self.scratch_live_vehs, now);
        self.scratch_stale_vehs.clear();
        for &id in self.vehicles.keys() {
            if !self.scratch_live_vehs.contains(&id) {
                self.scratch_stale_vehs.push(id);
            }
        }
        for i in 0..self.scratch_stale_vehs.len() {
            let vid = self.scratch_stale_vehs[i];
            self.veh_spawn_cooldown.remove(&vid);
            if let Some(rv) = self.vehicles.remove(&vid)
                && is_valid_vehicle_entity(rv.veh_ptr, rv.handle, rv.vtable)
            {
                // Never destroy the vehicle out from under the local driver during a transient
                // snapshot gap or server eviction; untrack it so local driving stays seamless.
                if local_is_driver && local_veh_ptr == Some(rv.veh_ptr) {
                    self.last_local_veh_ptr = Some((rv.veh_ptr, now));
                    continue;
                }
                forget_if_same(&mut local_veh_ptr, rv.veh_ptr);
                unsafe { engine_destroy_vehicle(base, ws, rv.veh_ptr) };
            }
        }

        self.pending_veh_models
            .retain(|_, started| now.saturating_duration_since(*started) < MODEL_REQ_TIMEOUT);

        for &(vid, ref st) in remote_vehicles {
            if !is_valid_world_pos(st.pos) {
                continue;
            }
            let need_respawn = match self.vehicles.get(&vid) {
                Some(rv) => {
                    !is_valid_vehicle_entity(rv.veh_ptr, rv.handle, rv.vtable)
                        || (st.model != 0 && rv.model_hash != st.model)
                }
                None => true,
            };
            if need_respawn {
                if let Some(old) = self.vehicles.remove(&vid) {
                    let was_valid = is_valid_vehicle_entity(old.veh_ptr, old.handle, old.vtable);
                    if was_valid {
                        forget_if_same(&mut local_veh_ptr, old.veh_ptr);
                        unsafe { engine_destroy_vehicle(base, ws, old.veh_ptr) };
                    } else if now.saturating_duration_since(old.spawned_at)
                        < Duration::from_secs(2)
                    {
                        // Guard against rapid overlap-eviction respawn storms in RAGE9's vehicle factory.
                        self.veh_spawn_cooldown
                            .insert(vid, now + SPAWN_FAIL_COOLDOWN);
                        continue;
                    }
                }
                if st.model == 0 || self.vehicles.len() >= MAX_REMOTE_VEHICLES {
                    continue;
                }
                if self
                    .veh_spawn_cooldown
                    .get(&vid)
                    .is_some_and(|&until| now < until)
                {
                    continue;
                }
                // Zero-flicker OneSync bind: if an untracked local vehicle with matching model sits
                // within 4.5 m (e.g. just promoted by this client!), adopt it directly instead of
                // spawning a duplicate on top of it!
                if let Some((veh_ptr, handle, vtable)) =
                    self.try_adopt_matching_local_vehicle(base + core.veh_pool, st.model, st.pos)
                {
                    self.veh_spawn_cooldown.remove(&vid);
                    let mut interp = VehicleInterpBuffer::new(st.rot_quat);
                    interp.push(now, st.pos, st.rot_quat, st.vel, st.ang_vel, st.steer_angle);
                    self.vehicles.insert(
                        vid,
                        RemoteVehicle {
                            veh_ptr,
                            handle,
                            vtable,
                            model_hash: st.model,
                            last_pos: st.pos,
                            last_rot_quat: quat_normalize(st.rot_quat),
                            interp,
                            last_flags: 0,
                            last_steer_angle: 0.0,
                            last_plate: String::new(),
                            last_color_primary: None,
                            last_color_secondary: None,
                            last_body_hp: None,
                            last_engine_hp: None,
                            spawned_at: now,
                            was_local_driver: false,
                            driver_exit_grace_until: None,
                        },
                    );
                    if let Some(rv) = self.vehicles.get_mut(&vid) {
                        unsafe { engine_apply_vehicle_visuals(base, cv, rv, st, state_bags) };
                    }
                    continue;
                }
                let Some((_, fw_model_id, model_type)) =
                    (unsafe { engine_get_model_info_from_hash(base, ws, st.model) })
                else {
                    crate::diag_log::log(
                        "remote_veh_model_unknown",
                        &format!("vid={} model=0x{:016x}", vid.raw(), st.model),
                    );
                    self.veh_spawn_cooldown
                        .insert(vid, now + SPAWN_FAIL_COOLDOWN);
                    continue;
                };
                if model_type != MODEL_TYPE_VEHICLE {
                    crate::diag_log::log(
                        "remote_veh_model_wrong_type",
                        &format!("vid={} model=0x{:016x} type={model_type}", vid.raw(), st.model),
                    );
                    self.veh_spawn_cooldown
                        .insert(vid, now + SPAWN_FAIL_COOLDOWN);
                    continue;
                }
                if !unsafe { engine_have_assets_loaded(base, ws, fw_model_id) } {
                    if self.pending_veh_models.contains_key(&st.model)
                        || self.pending_veh_models.len() < MAX_PENDING_MODEL_REQUESTS
                    {
                        self.pending_veh_models.entry(st.model).or_insert_with(|| {
                            unsafe { engine_request_vehicle_model(base, ws, fw_model_id) };
                            now
                        });
                    }
                    continue;
                }
                self.pending_veh_models.remove(&st.model);
                let heading = heading_from_quat(st.rot_quat);
                if let Some((veh_ptr, handle, vtable)) =
                    unsafe { engine_spawn_vehicle(base, core, ws, fw_model_id, st.pos, heading) }
                {
                    crate::diag_log::log(
                        "remote_veh_spawn",
                        &format!(
                            "vid={} handle=0x{:08x} model=0x{:016x} pos=[{:.1},{:.1},{:.1}] active={}",
                            vid.raw(),
                            handle,
                            st.model,
                            st.pos[0],
                            st.pos[1],
                            st.pos[2],
                            self.vehicles.len() + 1
                        ),
                    );
                    self.veh_spawn_cooldown.remove(&vid);
                    let mut interp = VehicleInterpBuffer::new(st.rot_quat);
                    interp.push(now, st.pos, st.rot_quat, st.vel, st.ang_vel, st.steer_angle);
                    self.vehicles.insert(
                        vid,
                        RemoteVehicle {
                            veh_ptr,
                            handle,
                            vtable,
                            model_hash: st.model,
                            last_pos: st.pos,
                            last_rot_quat: quat_normalize(st.rot_quat),
                            interp,
                            last_flags: 0,
                            last_steer_angle: 0.0,
                            last_plate: String::new(),
                            last_color_primary: None,
                            last_color_secondary: None,
                            last_body_hp: None,
                            last_engine_hp: None,
                            spawned_at: now,
                            was_local_driver: false,
                            driver_exit_grace_until: None,
                        },
                    );
                    if let Some(rv) = self.vehicles.get_mut(&vid) {
                        unsafe { engine_apply_vehicle_visuals(base, cv, rv, st, state_bags) };
                    }
                } else {
                    self.veh_spawn_cooldown
                        .insert(vid, now + SPAWN_FAIL_COOLDOWN);
                }
                continue;
            }

            let Some(rv) = self.vehicles.get_mut(&vid) else {
                continue;
            };

            // Never overwrite transform while the local player is the DRIVER (`seat_idx == 0`) of
            // this exact synced vehicle! Passengers (`seat_idx > 0`) MUST receive driver updates.
            if local_is_driver && local_veh_ptr == Some(rv.veh_ptr) {
                unsafe { engine_apply_vehicle_visuals(base, cv, rv, st, state_bags) };
                let live_pos = read_entity_pos(rv.veh_ptr).unwrap_or(st.pos);
                rv.last_pos = live_pos;
                rv.last_rot_quat = quat_normalize(st.rot_quat);
                rv.was_local_driver = true;
                rv.driver_exit_grace_until = None;
                self.last_local_veh_ptr = Some((rv.veh_ptr, now));
                continue;
            }

            // On the exact tick the local driver exits, re-anchor the interpolation buffer at the
            // vehicle's live engine pose and arm a 250 ms grace window so 1-RTT delayed server
            // echoes never snap the just-parked car backward!
            if rv.was_local_driver {
                rv.was_local_driver = false;
                let live_pos = read_entity_pos(rv.veh_ptr).unwrap_or(rv.last_pos);
                rv.last_pos = live_pos;
                rv.interp.reset_to(
                    now,
                    live_pos,
                    rv.last_rot_quat,
                    [0.0; 3],
                    [0.0; 3],
                    st.steer_angle,
                );
                rv.driver_exit_grace_until = Some(now + Duration::from_millis(250));
                self.last_local_veh_ptr = Some((rv.veh_ptr, now));
                unsafe { engine_apply_vehicle_visuals(base, cv, rv, st, state_bags) };
                continue;
            }
            if let Some(until) = rv.driver_exit_grace_until {
                if now < until {
                    let live_pos = read_entity_pos(rv.veh_ptr).unwrap_or(rv.last_pos);
                    if dist_sq_3d(live_pos, st.pos) <= 10.0 * 10.0 {
                        rv.last_pos = live_pos;
                        unsafe { engine_apply_vehicle_visuals(base, cv, rv, st, state_bags) };
                        continue;
                    }
                }
                rv.driver_exit_grace_until = None;
            }

            rv.interp
                .push(now, st.pos, st.rot_quat, st.vel, st.ang_vel, st.steer_angle);

            // Sample smooth 100 ms ring-buffered position + shortest-arc quaternion SLERP +
            // bounded `<= 250 ms` dead-reckoning + FiveM `0.08 rad` orientation deadzone.
            let sampled = rv.interp.sample(now).unwrap_or(VehicleSampledPose {
                pos: st.pos,
                rot_quat: quat_normalize(st.rot_quat),
                steer_angle: st.steer_angle,
                dead_reckoned: false,
            });
            let mut smoothed_st = st.clone();
            smoothed_st.steer_angle = sampled.steer_angle;
            unsafe { engine_apply_vehicle_visuals(base, cv, rv, &smoothed_st, state_bags) };

            let pos_delta_sq = dist_sq_3d(rv.last_pos, sampled.pos);
            let orient_delta = quat_angle_between_rad(rv.last_rot_quat, sampled.rot_quat);
            if pos_delta_sq < 0.0001 && orient_delta < 0.001 {
                continue;
            }
            let warp = pos_delta_sq > PED_PORTAL_WARP_DIST_SQ;
            let old_w = read_entity_mat_w_lanes(rv.veh_ptr);
            if sampled.rot_quat.iter().all(|v| v.is_finite()) && quat_norm_sq(sampled.rot_quat) > 0.25
            {
                unsafe {
                    engine_set_veh_matrix(
                        base,
                        ws,
                        rv.veh_ptr,
                        sampled.pos,
                        sampled.rot_quat,
                        old_w,
                        warp,
                    );
                }
            } else {
                unsafe { engine_set_veh_pos(base, ws, rv.veh_ptr, sampled.pos, warp) };
            }
            rv.last_pos = sampled.pos;
            rv.last_rot_quat = sampled.rot_quat;
        }
        local_veh_ptr
    }

    fn try_adopt_matching_local_vehicle(
        &self,
        veh_pool_global: usize,
        model_hash: u64,
        pos: [f32; 3],
    ) -> Option<(usize, u32, usize)> {
        let mut best: Option<(f32, usize)> = None;
        for (veh_ptr, m, vpos, _) in scan_veh_pool_live(veh_pool_global) {
            if m != model_hash || self.vehicles.values().any(|rv| rv.veh_ptr == veh_ptr) {
                continue;
            }
            let d2 = dist_sq_3d(vpos, pos);
            if d2 <= 4.5 * 4.5 && best.is_none_or(|(bd, _)| d2 < bd) {
                best = Some((d2, veh_ptr));
            }
        }
        let (_, veh_ptr) = best?;
        let handle = read_u32_safe(veh_ptr + ENTITY_HANDLE_OFF)?;
        let vtable = read_usize_safe(veh_ptr).filter(|&v| v >= MIN_USER_ADDR)?;
        Some((veh_ptr, handle, vtable))
    }
}

/// Scans `VEH_POOL` (`fwPool<CVehicle>`) safely, returning `(veh_ptr, model_hash, pos, heading)`
/// for every live committed vehicle entry.
fn scan_veh_pool_live(veh_pool_global: usize) -> Vec<(usize, u64, [f32; 3], f32)> {
    let mut out = Vec::new();
    let Some(pool_ptr) = read_usize_safe(veh_pool_global)
        .map(|p| untag_ptr(p as u64))
        .filter(|&p| p >= MIN_USER_ADDR)
    else {
        return out;
    };
    if !is_readable_range(pool_ptr, 0x38) {
        return out;
    }
    let storage = read_usize_safe(pool_ptr)
        .map(|p| untag_ptr(p as u64))
        .unwrap_or(0);
    let stride = read_u32_safe(pool_ptr + 0x08).unwrap_or(0) as usize;
    let cap = read_u32_safe(pool_ptr + 0x0c).unwrap_or(0) as usize;
    let flags_ptr = read_usize_safe(pool_ptr + 0x28)
        .map(|p| untag_ptr(p as u64))
        .unwrap_or(0);
    let alloc_mask = read_u32_safe(pool_ptr + 0x30).unwrap_or(0);
    if storage < MIN_USER_ADDR
        || flags_ptr < MIN_USER_ADDR
        || !(0xA0..=0x4000).contains(&stride)
        || cap == 0
        || cap > 4096
        || alloc_mask == 0
    {
        return out;
    }
    let scan_cap = cap.min(512);
    if !is_readable_range(flags_ptr, scan_cap * 4) {
        return out;
    }
    for idx in 0..scan_cap {
        let slot_flags = unsafe { std::ptr::read_unaligned((flags_ptr + idx * 4) as *const u32) };
        if ((!slot_flags) & alloc_mask) != 0 {
            continue;
        }
        let veh = storage + idx * stride;
        if !is_readable_range(veh, 0xA0)
            || read_u8_safe(veh + ENTITY_TYPE_OFF) != Some(ENTITY_TYPE_VEHICLE)
        {
            continue;
        }
        let Some(pos) = read_entity_pos(veh) else {
            continue;
        };
        if !is_valid_world_pos(pos) {
            continue;
        }
        let model_info = read_usize_safe(veh + 0x20)
            .map(|p| untag_ptr(p as u64))
            .unwrap_or(0);
        let model_hash = if model_info >= MIN_USER_ADDR && is_readable_range(model_info + 0x60, 8) {
            unsafe { std::ptr::read_unaligned((model_info + 0x60) as *const u64) }
        } else {
            0
        };
        if model_hash == 0 {
            continue;
        }
        let m44 = read_f32_safe(veh + 0x44).unwrap_or(0.0);
        let m54 = read_f32_safe(veh + 0x54).unwrap_or(1.0);
        let heading = sanitize_f32(m44.atan2(m54));
        out.push((veh, model_hash, pos, heading));
    }
    out
}
// ---------------------------------------------------------------------------

/// Returns `true` when an untracked local vehicle in `VEH_POOL` is safe to sweep by OneSync
/// non-population-owner cleanup. Protects the active local vehicle, recently-exited local cars
/// (5 s grace), tracked server vehicles, and recently-promoted ambient cars.
pub fn should_sweep_ambient_vehicle(
    veh_ptr: usize,
    local_veh_ptr: Option<usize>,
    last_local_veh: Option<(usize, Instant)>,
    is_tracked_remote: bool,
    is_recently_promoted: bool,
    dist_sq_to_local: f32,
    now: Instant,
) -> bool {
    const LOCAL_EXIT_SWEEP_GRACE: Duration = Duration::from_secs(5);
    if local_veh_ptr == Some(veh_ptr) || is_tracked_remote || is_recently_promoted {
        return false;
    }
    if let Some((last_ptr, exited_at)) = last_local_veh
        && last_ptr == veh_ptr
        && now.saturating_duration_since(exited_at) < LOCAL_EXIT_SWEEP_GRACE
    {
        return false;
    }
    dist_sq_to_local <= 220.0 * 220.0
}

/// Validates that a world coordinate triplet is finite and within `±MAX_WORLD_COORD_ABS`.
#[inline]
pub fn is_valid_world_pos(pos: [f32; 3]) -> bool {
    pos.iter()
        .all(|v| v.is_finite() && v.abs() <= MAX_WORLD_COORD_ABS)
}

#[inline]
fn sanitize_f32(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

#[inline]
fn dist_sq_3d(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    dx * dx + dy * dy + dz * dz
}

#[inline]
fn quat_norm_sq(q: [f32; 4]) -> f32 {
    q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]
}

#[inline]
fn heading_from_quat(q: [f32; 4]) -> f32 {
    let siny_cosp = 2.0 * (q[3] * q[2] + q[0] * q[1]);
    let cosy_cosp = 1.0 - 2.0 * (q[1] * q[1] + q[2] * q[2]);
    sanitize_f32(siny_cosp.atan2(cosy_cosp))
}

/// Preserves host engine's grounded Z within `2.5 m` so remote on-foot avatars stay planted on
/// sidewalks, curbs, and slopes without floating or sinking. Returns `(resolved_z, snapped)`.
#[inline]
pub fn resolve_on_foot_ground_z(live_z: f32, net_z: f32) -> (f32, bool) {
    if !live_z.is_finite() || !net_z.is_finite() {
        return (sanitize_f32(net_z), true);
    }
    if (live_z - net_z).abs() <= GROUND_Z_PRESERVE_THRESHOLD_M {
        (live_z, false)
    } else {
        (net_z, true)
    }
}

/// Returns `(update_portal_r9b, warp)` for `CEntity::SetPosition`.
/// Keeps `r9b = 0` on smooth per-frame movement; sets `r9b = 1` ONLY on warp (`> 4 m`),
/// vertical snap, or `>= 1.5 m` accumulated travel since the last portal refresh.
#[inline]
pub fn should_update_ped_portal(
    last_pos: [f32; 3],
    last_portal_pos: [f32; 3],
    target_pos: [f32; 3],
    z_snapped: bool,
) -> (bool, bool) {
    let step_sq = dist_sq_3d(last_pos, target_pos);
    let warp = z_snapped || step_sq > PED_PORTAL_WARP_DIST_SQ;
    let accum_sq = dist_sq_3d(last_portal_pos, target_pos);
    let update_portal = warp || accum_sq >= PED_PORTAL_ACCUM_DIST_SQ;
    (update_portal, warp)
}

/// Returns `true` if a remote ped moved `< 1 cm` and rotated `< 0.005 rad`, enabling idle-skip.
#[inline]
pub fn is_remote_ped_stationary(
    last_pos: [f32; 3],
    last_heading: f32,
    next_pos: [f32; 3],
    next_heading: f32,
) -> bool {
    let pos_sq = dist_sq_3d(last_pos, next_pos);
    let mut dh = (next_heading - last_heading).abs();
    if dh > std::f32::consts::PI {
        dh = (std::f32::consts::TAU - dh).abs();
    }
    pos_sq < 0.0001 && dh < 0.005
}

/// Returns the tick stride (`1`, `2`, or `4`) for a remote ped at `dist_sq` from the local player.
#[inline]
pub fn ped_sync_stride_for_dist_sq(dist_sq: f32) -> u64 {
    if dist_sq <= PED_CADENCE_NEAR_DIST_SQ {
        1
    } else if dist_sq <= PED_CADENCE_MID_DIST_SQ {
        2
    } else {
        4
    }
}

/// Normalizes a 12-byte ped variation descriptor to LOD tier 1 (`var12[0x0a] = 1`).
#[inline]
pub fn normalize_streamed_var12(mut var12: [u8; 12]) -> [u8; 12] {
    var12[0x0a] = 1;
    var12
}

/// Normalizes a quaternion `[x, y, z, w]` cleanly, falling back to identity `[0, 0, 0, 1]`.
#[inline]
pub fn quat_normalize(q: [f32; 4]) -> [f32; 4] {
    let x = sanitize_f32(q[0]);
    let y = sanitize_f32(q[1]);
    let z = sanitize_f32(q[2]);
    let w = sanitize_f32(q[3]);
    let n = (x * x + y * y + z * z + w * w).sqrt();
    if n.is_finite() && n > 1e-6 {
        [x / n, y / n, z / n, w / n]
    } else {
        [0.0, 0.0, 0.0, 1.0]
    }
}

/// Shortest-arc spherical linear interpolation (`SLERP`) between two quaternions `[x, y, z, w]`.
#[inline]
pub fn quat_slerp_shortest(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    let qa = quat_normalize(a);
    let mut qb = quat_normalize(b);
    let t = sanitize_f32(t).clamp(0.0, 1.0);
    let mut dot = qa[0] * qb[0] + qa[1] * qb[1] + qa[2] * qb[2] + qa[3] * qb[3];
    if dot < 0.0 {
        dot = -dot;
        qb = [-qb[0], -qb[1], -qb[2], -qb[3]];
    }
    if dot > 0.9995 {
        return quat_normalize([
            qa[0] + (qb[0] - qa[0]) * t,
            qa[1] + (qb[1] - qa[1]) * t,
            qa[2] + (qb[2] - qa[2]) * t,
            qa[3] + (qb[3] - qa[3]) * t,
        ]);
    }
    let theta_0 = dot.clamp(-1.0, 1.0).acos();
    let sin_theta_0 = theta_0.sin();
    if sin_theta_0.abs() < 1e-6 {
        return qa;
    }
    let theta = theta_0 * t;
    let s0 = (theta_0 - theta).sin() / sin_theta_0;
    let s1 = theta.sin() / sin_theta_0;
    quat_normalize([
        qa[0] * s0 + qb[0] * s1,
        qa[1] * s0 + qb[1] * s1,
        qa[2] * s0 + qb[2] * s1,
        qa[3] * s0 + qb[3] * s1,
    ])
}

/// Shortest angular difference (radians, `0..=pi`) between two quaternions.
#[inline]
pub fn quat_angle_between_rad(a: [f32; 4], b: [f32; 4]) -> f32 {
    let qa = quat_normalize(a);
    let qb = quat_normalize(b);
    let dot = (qa[0] * qb[0] + qa[1] * qb[1] + qa[2] * qb[2] + qa[3] * qb[3])
        .abs()
        .clamp(0.0, 1.0);
    2.0 * dot.acos()
}

/// Applies FiveM `netBlender.cpp`'s orientation correction deadzone (`0.08 rad` ~ 4.58 deg):
/// retains `current` whenever the shortest angular difference to `target` is `< deadzone_rad`.
#[inline]
pub fn apply_orient_deadzone(current: [f32; 4], target: [f32; 4], deadzone_rad: f32) -> [f32; 4] {
    let cur = quat_normalize(current);
    let tgt = quat_normalize(target);
    if quat_angle_between_rad(cur, tgt) < sanitize_f32(deadzone_rad).max(0.0) {
        cur
    } else {
        tgt
    }
}

/// Integrates angular velocity `ang_vel` (`rad/s`) onto unit quaternion `q` over `dt_s`.
#[inline]
fn integrate_quat_ang_vel(q: [f32; 4], ang_vel: [f32; 3], dt_s: f32) -> [f32; 4] {
    let q = quat_normalize(q);
    let dt = sanitize_f32(dt_s).max(0.0);
    if dt <= 1e-6 {
        return q;
    }
    let wx = sanitize_f32(ang_vel[0]);
    let wy = sanitize_f32(ang_vel[1]);
    let wz = sanitize_f32(ang_vel[2]);
    let mag = (wx * wx + wy * wy + wz * wz).sqrt();
    if mag <= 1e-5 {
        return q;
    }
    let half_angle = 0.5 * mag * dt;
    let s = half_angle.sin() / mag;
    let dq = [wx * s, wy * s, wz * s, half_angle.cos()];
    // Hamilton product `dq * q` (world-frame angular velocity step).
    quat_normalize([
        dq[3] * q[0] + dq[0] * q[3] + dq[1] * q[2] - dq[2] * q[1],
        dq[3] * q[1] - dq[0] * q[2] + dq[1] * q[3] + dq[2] * q[0],
        dq[3] * q[2] + dq[0] * q[1] - dq[1] * q[0] + dq[2] * q[3],
        dq[3] * q[3] - dq[0] * q[0] - dq[1] * q[1] - dq[2] * q[2],
    ])
}

/// Builds a 16-byte aligned host engine sector-encoded `SectorMat34V` from position, quaternion, and
/// preserved `.w` lanes for 6-DOF `CVehicle::SetMatrix`.
pub fn build_sector_mat34v_from_quat(
    pos: [f32; 3],
    rot_quat: [f32; 4],
    old_w: [f32; 3],
) -> SectorMat34V {
    let norm = quat_norm_sq(rot_quat).sqrt();
    let [qx, qy, qz, qw] = if norm.is_finite() && norm > 1e-6 {
        [
            rot_quat[0] / norm,
            rot_quat[1] / norm,
            rot_quat[2] / norm,
            rot_quat[3] / norm,
        ]
    } else {
        [0.0, 0.0, 0.0, 1.0]
    };

    let xx = qx * qx;
    let yy = qy * qy;
    let zz = qz * qz;
    let xy = qx * qy;
    let xz = qx * qz;
    let yz = qy * qz;
    let wx = qw * qx;
    let wy = qw * qy;
    let wz = qw * qz;

    let col0 = [
        1.0 - 2.0 * (yy + zz),
        2.0 * (xy + wz),
        2.0 * (xz - wy),
        old_w[0],
    ];
    let col1 = [
        2.0 * (xy - wz),
        1.0 - 2.0 * (xx + zz),
        2.0 * (yz + wx),
        old_w[1],
    ];
    let col2 = [
        2.0 * (xz + wy),
        2.0 * (yz - wx),
        1.0 - 2.0 * (xx + yy),
        old_w[2],
    ];

    let wx_pos = sanitize_f32(pos[0]);
    let wy_pos = sanitize_f32(pos[1]);
    let wz_pos = sanitize_f32(pos[2]);
    let sx = (wx_pos / WORLD_SECTOR_SCALE)
        .floor()
        .clamp(-32768.0, 32767.0) as i16;
    let sy = (wy_pos / WORLD_SECTOR_SCALE)
        .floor()
        .clamp(-32768.0, 32767.0) as i16;
    let lx = wx_pos - f32::from(sx) * WORLD_SECTOR_SCALE;
    let ly = wy_pos - f32::from(sy) * WORLD_SECTOR_SCALE;

    SectorMat34V {
        col0,
        col1,
        col2,
        col3_local: [lx, ly, wz_pos],
        sector_xy: [sx, sy],
    }
}

/// Maps default `CLEAR` (`0x36a8_3d84`) and legacy `EXTRASUNNY` (`0x97aa_0a79`) cleanly to
/// verified clear-sky weather entry [`WEATHER_CLEAR_FALLBACK_HASH`] (`0x000b_4d9c`).
#[inline]
pub const fn normalize_engine_weather_hash(weather_hash: u32) -> u32 {
    if weather_hash == WEATHER_CLEAR_LEGACY_HASH || weather_hash == WEATHER_EXTRASUNNY_LEGACY_HASH {
        WEATHER_CLEAR_FALLBACK_HASH
    } else {
        weather_hash
    }
}

/// Shortest signed angular delta (`target - current`) wrapped into `[-PI, PI]`.
#[inline]
pub fn angle_delta_rad(target: f32, current: f32) -> f32 {
    let mut d = (sanitize_f32(target) - sanitize_f32(current)) % std::f32::consts::TAU;
    if d > std::f32::consts::PI {
        d -= std::f32::consts::TAU;
    } else if d < -std::f32::consts::PI {
        d += std::f32::consts::TAU;
    }
    d
}

/// Smoothly rotates `current_hdg` toward `target_hdg` capped by [`LOCO_HEADING_SLERP_RAD_S`].
#[inline]
pub fn slerp_heading(current_hdg: f32, target_hdg: f32, dt_s: f32) -> f32 {
    let cur = sanitize_f32(current_hdg);
    let tgt = sanitize_f32(target_hdg);
    let dt = sanitize_f32(dt_s).clamp(0.001, 0.25);
    let delta = angle_delta_rad(tgt, cur);
    let max_step = LOCO_HEADING_SLERP_RAD_S * dt;
    cur + delta.clamp(-max_step, max_step)
}

/// Returns `true` when locomotion writes should yield to an active Priority 0 (`PhysicalResponse` /
/// ragdoll) or Priority 1 (`EventResponseTemp` / melee hit flinch) task (`< 3.0 m` drift, non-warp).
#[inline]
pub fn should_yield_for_hit_reaction(
    has_reaction_task: bool,
    pos_delta_sq: f32,
    force_snap: bool,
) -> bool {
    has_reaction_task
        && !force_snap
        && pos_delta_sq.is_finite()
        && pos_delta_sq < HIT_REACTION_YIELD_MAX_DRIFT_SQ
}

/// Critically-damped 2nd-order (`SmoothDamp`, `zeta = 1.0`, zero overshoot) continuous horizontal
/// tracking from `engine_pos` toward `target_pos` (`0.18 s` smooth time, `14 m/s` max catch-up),
/// preserving grounded `Z`. Returns `(damped_pos, effective_speed_mps)`.
#[inline]
pub fn compute_critically_damped_tracking(
    engine_pos: [f32; 3],
    target_pos: [f32; 3],
    target_vel: [f32; 3],
    track_vel_xy: &mut [f32; 2],
    dt_s: f32,
) -> (Option<[f32; 3]>, f32) {
    let ex = sanitize_f32(engine_pos[0]);
    let ey = sanitize_f32(engine_pos[1]);
    let tz = sanitize_f32(target_pos[2]);
    let tx = sanitize_f32(target_pos[0]);
    let ty = sanitize_f32(target_pos[1]);
    let tvx = sanitize_f32(target_vel[0]);
    let tvy = sanitize_f32(target_vel[1]);
    let dt = sanitize_f32(dt_s).clamp(0.004, 0.12);

    let err_x = ex - tx;
    let err_y = ey - ty;
    let dist = (err_x * err_x + err_y * err_y).sqrt();
    let net_speed = (tvx * tvx + tvy * tvy).sqrt();

    if !dist.is_finite() || dist < LOCO_DAMP_DEADBAND_M {
        let decay = (-10.0 * dt).exp();
        track_vel_xy[0] = sanitize_f32(track_vel_xy[0]) * decay;
        track_vel_xy[1] = sanitize_f32(track_vel_xy[1]) * decay;
        return (None, net_speed);
    }

    let omega = 2.0 / LOCO_SMOOTH_TIME_SECS;
    let x = omega * dt;
    let exp = 1.0 / (1.0 + x + 0.48 * x * x + 0.235 * x * x * x);

    let max_change = LOCO_DAMP_MAX_SPEED_MPS * LOCO_SMOOTH_TIME_SECS;
    let (clamped_ex, clamped_ey) = if dist > max_change {
        let scale = max_change / dist;
        (err_x * scale, err_y * scale)
    } else {
        (err_x, err_y)
    };
    let clamped_tx = ex - clamped_ex;
    let clamped_ty = ey - clamped_ey;

    let cur_vx = sanitize_f32(track_vel_xy[0]);
    let cur_vy = sanitize_f32(track_vel_xy[1]);
    let temp_x = (cur_vx + omega * clamped_ex) * dt;
    let temp_y = (cur_vy + omega * clamped_ey) * dt;
    let mut next_vx = (cur_vx - omega * temp_x) * exp;
    let mut next_vy = (cur_vy - omega * temp_y) * exp;
    let mut next_x = clamped_tx + (clamped_ex + temp_x) * exp;
    let mut next_y = clamped_ty + (clamped_ey + temp_y) * exp;

    // Prevent overshooting past target along the error vector.
    let orig_to_target_x = tx - ex;
    let orig_to_target_y = ty - ey;
    let out_to_target_x = next_x - tx;
    let out_to_target_y = next_y - ty;
    if orig_to_target_x * out_to_target_x + orig_to_target_y * out_to_target_y > 0.0 {
        next_x = tx;
        next_y = ty;
        next_vx = 0.0;
        next_vy = 0.0;
    }

    // Clamp single-tick step to `LOCO_DAMP_MAX_SPEED_MPS * dt` for zero visual pops.
    let step_x = next_x - ex;
    let step_y = next_y - ey;
    let step_len = (step_x * step_x + step_y * step_y).sqrt();
    let max_step = LOCO_DAMP_MAX_SPEED_MPS * dt;
    if step_len > max_step && step_len > 1e-6 {
        let s = max_step / step_len;
        next_x = ex + step_x * s;
        next_y = ey + step_y * s;
    }

    track_vel_xy[0] = next_vx;
    track_vel_xy[1] = next_vy;
    let eff_speed = ((next_x - ex).hypot(next_y - ey) / dt).max(net_speed);
    (Some([next_x, next_y, tz]), eff_speed)
}

/// Returns `true` when the live game clock differs from the server target clock by `>= 60 s`.
#[inline]
pub fn clock_needs_sync(cur: (i32, i32, i32), target: (i32, i32, i32)) -> bool {
    let cur_sec = cur.0.rem_euclid(24) * 3600 + cur.1.rem_euclid(60) * 60 + cur.2.rem_euclid(60);
    let tgt_sec =
        target.0.rem_euclid(24) * 3600 + target.1.rem_euclid(60) * 60 + target.2.rem_euclid(60);
    let diff = (cur_sec - tgt_sec).abs();
    let wrap = diff.min(86_400 - diff);
    wrap >= 60
}

// ---------------------------------------------------------------------------
// Memory-guarded entity inspection & direct AOB-resolved C++ calls
// ---------------------------------------------------------------------------

fn read_u8_safe(addr: usize) -> Option<u8> {
    if addr < MIN_USER_ADDR || !is_readable_range(addr, 1) {
        return None;
    }
    Some(unsafe { (addr as *const u8).read_unaligned() })
}

fn read_u32_safe(addr: usize) -> Option<u32> {
    if addr < MIN_USER_ADDR || !is_readable_range(addr, 4) {
        return None;
    }
    Some(unsafe { (addr as *const u32).read_unaligned() })
}

fn read_i32_safe(addr: usize) -> Option<i32> {
    read_u32_safe(addr).map(|v| v as i32)
}

fn read_f32_safe(addr: usize) -> Option<f32> {
    read_u32_safe(addr).map(f32::from_bits)
}

fn read_u64_safe(addr: usize) -> Option<u64> {
    if addr < MIN_USER_ADDR || !is_readable_range(addr, 8) {
        return None;
    }
    Some(unsafe { (addr as *const u64).read_unaligned() })
}

fn read_usize_safe(addr: usize) -> Option<usize> {
    if addr < MIN_USER_ADDR || !is_readable_range(addr, 8) {
        return None;
    }
    Some(unsafe { (addr as *const usize).read_unaligned() })
}

fn write_u8_safe(addr: usize, val: u8) -> bool {
    if addr < MIN_USER_ADDR || !is_writable_range(addr, 1) {
        return false;
    }
    unsafe { (addr as *mut u8).write_unaligned(val) };
    true
}

fn write_i32_safe(addr: usize, val: i32) -> bool {
    if addr < MIN_USER_ADDR || !is_writable_range(addr, 4) {
        return false;
    }
    unsafe { (addr as *mut i32).write_unaligned(val) };
    true
}

fn write_f32_safe(addr: usize, val: f32) -> bool {
    if addr < MIN_USER_ADDR || !is_writable_range(addr, 4) {
        return false;
    }
    unsafe { (addr as *mut f32).write_unaligned(val) };
    true
}

/// Validates that `ped_ptr` still points to the exact live `CPed` entity (`type == 4`, matching
/// `handle` and `vtable`) before any write or `DestroyWrapper` call.
pub fn is_valid_ped_entity(ped_ptr: usize, expected_handle: u32, expected_vtable: usize) -> bool {
    ped_ptr >= MIN_USER_ADDR
        && expected_vtable >= MIN_USER_ADDR
        && read_usize_safe(ped_ptr) == Some(expected_vtable)
        && read_u8_safe(ped_ptr + ENTITY_TYPE_OFF) == Some(ENTITY_TYPE_PED)
        && read_u32_safe(ped_ptr + ENTITY_HANDLE_OFF) == Some(expected_handle)
}

/// Drops the cached local vehicle pointer when that exact vehicle is about to be destroyed, so
/// nothing later in the same tick dereferences or warps into the freed `CVehicle`.
fn forget_if_same(local_veh_ptr: &mut Option<usize>, destroyed: usize) {
    if *local_veh_ptr == Some(destroyed) {
        *local_veh_ptr = None;
    }
}

/// Upper bound on distinct doors kept in `applied_doors` (same as the transport's door cap).
pub const MAX_APPLIED_DOORS: usize = 2048;

/// Records an applied door without letting a server grow the map past `cap` distinct doors;
/// updates to an already tracked door are always kept (wsync-06).
fn record_applied_door(applied: &mut HashMap<u32, DoorState>, door: DoorState, cap: usize) {
    if applied.len() < cap || applied.contains_key(&door.door_hash) {
        applied.insert(door.door_hash, door);
    }
}

/// Drops spawn cooldowns that expired or whose vehicle the server no longer lists (wsync-06).
fn prune_spawn_cooldowns(
    cooldowns: &mut HashMap<NetEntityId, Instant>,
    live: &HashSet<NetEntityId>,
    now: Instant,
) {
    cooldowns.retain(|vid, until| live.contains(vid) && now < *until);
}

/// Validates that `veh_ptr` still points to the exact live `CVehicle` entity (`type == 3`,
/// matching `handle` and `vtable`) before any write or `DestroyVehicle` call.
pub fn is_valid_vehicle_entity(
    veh_ptr: usize,
    expected_handle: u32,
    expected_vtable: usize,
) -> bool {
    veh_ptr >= MIN_USER_ADDR
        && expected_vtable >= MIN_USER_ADDR
        && read_usize_safe(veh_ptr) == Some(expected_vtable)
        && read_u8_safe(veh_ptr + ENTITY_TYPE_OFF) == Some(ENTITY_TYPE_VEHICLE)
        && read_u32_safe(veh_ptr + ENTITY_HANDLE_OFF) == Some(expected_handle)
}

fn read_entity_pos(entity: usize) -> Option<[f32; 3]> {
    if entity < MIN_USER_ADDR || !is_readable_range(entity + 0x70, 0x10) {
        return None;
    }
    let lx = read_f32_safe(entity + 0x70)?;
    let ly = read_f32_safe(entity + 0x74)?;
    let z = read_f32_safe(entity + 0x78)?;
    let raw_sec = read_u32_safe(entity + 0x7c)?;
    let sx = (raw_sec & 0xffff) as u16 as i16;
    let sy = ((raw_sec >> 16) & 0xffff) as u16 as i16;
    let wx = lx + f32::from(sx) * WORLD_SECTOR_SCALE;
    let wy = ly + f32::from(sy) * WORLD_SECTOR_SCALE;
    (wx.is_finite() && wy.is_finite() && z.is_finite()).then_some([wx, wy, z])
}

fn read_entity_mat_w_lanes(entity: usize) -> [f32; 3] {
    [
        read_f32_safe(entity + 0x4c).unwrap_or(0.0),
        read_f32_safe(entity + 0x5c).unwrap_or(0.0),
        read_f32_safe(entity + 0x6c).unwrap_or(0.0),
    ]
}

unsafe fn engine_get_model_info_from_hash(
    base: usize,
    ws: &ResolvedWorldSync,
    model_hash: u64,
) -> Option<(usize, u32, u8)> {
    type FnType = unsafe extern "C" fn(u64, *mut u32, u8) -> u64;
    let f: FnType = unsafe { std::mem::transmute(base + ws.get_base_model_info_from_hash) };
    let mut fw_model_id: u32 = INVALID_MODEL_ID;
    let info = unsafe { f(model_hash, &mut fw_model_id, 0) } as usize;
    if info < MIN_USER_ADDR || (fw_model_id & INVALID_MODEL_ID) == INVALID_MODEL_ID {
        return None;
    }
    let model_type = read_u8_safe(info + MODEL_INFO_TYPE_OFF)? & MODEL_TYPE_MASK;
    Some((info, fw_model_id, model_type))
}

unsafe fn engine_gen_default_ped_variation(
    base: usize,
    ws: &ResolvedWorldSync,
    fw_model_id: u32,
) -> [u8; 12] {
    type FnType = unsafe extern "C" fn(*mut u8, u32, *const u8);
    let f: FnType = unsafe { std::mem::transmute(base + ws.gen_default_ped_variation) };
    let mut var12 = [0u8; 12];
    unsafe { f(var12.as_mut_ptr(), fw_model_id, std::ptr::null()) };
    var12
}

unsafe fn engine_gen_random_ped_variation(base: usize, rva: usize, fw_model_id: u32) -> [u8; 12] {
    type FnType = unsafe extern "C" fn(*mut u8, u32, *const u8);
    let f: FnType = unsafe { std::mem::transmute(base + rva) };
    let mut var12 = [0u8; 12];
    unsafe { f(var12.as_mut_ptr(), fw_model_id, std::ptr::null()) };
    var12
}

unsafe fn engine_ped_model_request_async(
    base: usize,
    ws: &ResolvedWorldSync,
    req: &mut PedModelRequestBuf,
    fw_model_id: u32,
    var12: &[u8; 12],
) {
    type PushPrioFn = unsafe extern "C" fn(u16);
    type PopPrioFn = unsafe extern "C" fn();
    type AsyncReqFn = unsafe extern "C" fn(
        *mut u8,
        *const u32,
        *mut u8,
        *const u32,
        u8,
        u8,
        u8,
        *const Vec4Aligned,
    );
    let push_prio: PushPrioFn = unsafe { std::mem::transmute(base + ws.stream_push_prio) };
    let pop_prio: PopPrioFn = unsafe { std::mem::transmute(base + ws.stream_pop_prio) };
    let async_req: AsyncReqFn = unsafe { std::mem::transmute(base + ws.ped_model_req_async) };

    req.0 = [0u8; 0x18];
    req.0[4..8].copy_from_slice(&fw_model_id.to_le_bytes());
    req.0[8..20].copy_from_slice(var12);
    req.0[0x12] = 1;
    req.0[0x14] = 0;
    req.0[0x15] = 1;
    req.0[0x16] = 0;

    let zero_u32: u32 = 0;
    let zero_vec = Vec4Aligned([0.0; 4]);
    unsafe {
        push_prio(0x1f);
        async_req(
            req.0.as_mut_ptr(),
            &fw_model_id,
            req.0.as_mut_ptr().add(8),
            &zero_u32,
            1,
            1,
            1,
            &zero_vec,
        );
        pop_prio();
    }
}

unsafe fn engine_ped_model_req_is_loaded(
    base: usize,
    ws: &ResolvedWorldSync,
    req: &PedModelRequestBuf,
) -> bool {
    type IsLoadedFn = unsafe extern "C" fn(*const u8) -> u8;
    let f: IsLoadedFn = unsafe { std::mem::transmute(base + ws.ped_model_req_is_loaded) };
    unsafe { f(req.0.as_ptr()) != 0 }
}

unsafe fn engine_ped_model_req_resolve_var12(
    base: usize,
    ws: &ResolvedWorldSync,
    req: &PedModelRequestBuf,
) -> [u8; 12] {
    type ResolveFn = unsafe extern "C" fn(*const u8, *mut u8);
    let f: ResolveFn = unsafe { std::mem::transmute(base + ws.ped_model_req_resolve_var12) };
    let mut out = [0u8; 12];
    unsafe { f(req.0.as_ptr(), out.as_mut_ptr()) };
    out
}

unsafe fn engine_ped_model_release(
    base: usize,
    ws: &ResolvedWorldSync,
    req: &mut PedModelRequestBuf,
) {
    type ReleaseFn = unsafe extern "C" fn(*mut u8);
    let f: ReleaseFn = unsafe { std::mem::transmute(base + ws.ped_model_req_release) };
    unsafe { f(req.0.as_mut_ptr()) };
}

unsafe fn engine_spawn_ped(
    base: usize,
    core: &ResolvedHostCore,
    ws: &ResolvedWorldSync,
    fw_model_id: u32,
    var12: &[u8; 12],
    pos: [f32; 3],
    heading: f32,
) -> Option<(usize, u32, usize)> {
    type CtorFn = unsafe extern "C" fn(*mut u8, *const u32, *const Mat34V) -> *mut u8;
    type CreateFn = unsafe extern "C" fn(*mut u8) -> u64;
    type PostCreateFn = unsafe extern "C" fn(*mut u8, u32, u32);
    let ctor: CtorFn = unsafe { std::mem::transmute(base + core.ped_creation_params_ctor) };
    let create: CreateFn = unsafe { std::mem::transmute(base + core.create_ped) };
    let post_create: PostCreateFn = unsafe { std::mem::transmute(base + ws.ped_post_create) };

    let mat = Mat34V::from_pos_heading(pos, heading);
    let mut params = PedCreationParamsBuf::zeroed();
    unsafe { ctor(params.0.as_mut_ptr(), &fw_model_id, &mat) };

    params.write_u16(0x00, 1); // popType = POPTYPE_MISSION
    params.write_u32(0x04, 7); // ownedBy = script/mission
    params.write_u8(0x08, select_ped_create_kind(var12));
    params.write_u8(0x09, 0);
    params.write_bytes(0x54, var12);
    params.write_u8(0x60, 1);
    params.write_u8(0x61, 1);
    params.write_u8(0x62, 1);
    params.write_u8(0x63, 1);
    params.write_u8(0x64, 1); // bForceCreate = 1
    params.write_u8(0x69, 1);
    params.write_u8(0x6d, 1);
    params.write_u8(0x73, 1);
    // Assign explicit neutral relationship group (`REL_NO_RELATIONSHIP`) so remote peds never
    // inherit `PLAYER` / `COMPANION` / `COP` and remain punchable in melee.
    params.write_u32(0xa0, REL_GROUP_NO_RELATIONSHIP_HASH);

    let ped = untag_ptr(unsafe { create(params.0.as_mut_ptr()) });
    if ped < MIN_USER_ADDR {
        return None;
    }
    let ent_type = read_u8_safe(ped + ENTITY_TYPE_OFF);
    if ent_type != Some(ENTITY_TYPE_PED) {
        crate::diag_log::log(
            "remote_ped_spawn_reject",
            &format!("ped=0x{ped:x} ent_type={ent_type:?} expected={ENTITY_TYPE_PED}"),
        );
        unsafe { engine_destroy_ped(base, ws, ped) };
        return None;
    }
    unsafe { post_create(ped as *mut u8, 0, 1) };
    let Some(handle) = read_u32_safe(ped + ENTITY_HANDLE_OFF).filter(|&h| h != 0) else {
        unsafe { engine_destroy_ped(base, ws, ped) };
        return None;
    };
    let Some(vtable) = read_usize_safe(ped).filter(|&v| v >= MIN_USER_ADDR) else {
        unsafe { engine_destroy_ped(base, ws, ped) };
        return None;
    };
    Some((ped, handle, vtable))
}

fn read_u16_safe(addr: usize) -> Option<u16> {
    if addr < MIN_USER_ADDR || !is_readable_range(addr, 2) {
        return None;
    }
    Some(unsafe { (addr as *const u16).read_unaligned() })
}

fn resolve_ped_physics_comp(
    base: usize,
    ext: &ResolvedExtendedSync,
    ped_handle: u32,
) -> Option<usize> {
    let (Some(stride_rva), Some(map_rva), Some(pools_rva)) =
        (ext.ped_comp_stride, ext.ped_comp_map, ext.ped_comp_pools)
    else {
        return None;
    };
    if !is_plausible_user_ptr(base) || !is_valid_ped_handle(ped_handle) {
        return None;
    }
    let ped_idx = (ped_handle & 0x1_ffff) as usize;
    let stride = read_u32_safe(base + stride_rva).unwrap_or(0) as usize;
    let map_ptr = read_usize_safe(base + map_rva)
        .map(|p| untag_ptr(p as u64))
        .unwrap_or(0);
    let pools_ptr = read_usize_safe(base + pools_rva)
        .map(|p| untag_ptr(p as u64))
        .unwrap_or(0);
    if stride <= PED_COMP_PHYSICS_SLOT || map_ptr < MIN_USER_ADDR || pools_ptr < MIN_USER_ADDR {
        return None;
    }
    let slot_addr = map_ptr.saturating_add((ped_idx * stride + PED_COMP_PHYSICS_SLOT) * 2);
    let comp_idx = read_u16_safe(slot_addr).filter(|&idx| idx != 0xffff)?;
    let pool_base = read_usize_safe(pools_ptr + PED_COMP_PHYSICS_SLOT * 16)
        .map(|p| untag_ptr(p as u64))
        .unwrap_or(0);
    let elem_size = read_usize_safe(pools_ptr + PED_COMP_PHYSICS_SLOT * 16 + 8).unwrap_or(0);
    if pool_base < MIN_USER_ADDR || elem_size < PED_PHYSICS_VEL_OFF + 16 {
        return None;
    }
    Some(pool_base.saturating_add(usize::from(comp_idx) * elem_size))
}

/// Reads live `[vx, vy, vz]` velocity from `PED_COMP_PHYSICS` (`0x32`, `+0x620`) so FiveM
/// `NetBlenderPedNetworkVelocity` can preserve live engine `curVel.z` (gravity/stairs/curbs).
fn read_ped_velocity(
    base: usize,
    ext: &ResolvedExtendedSync,
    ped_handle: u32,
) -> Option<[f32; 3]> {
    let comp = resolve_ped_physics_comp(base, ext, ped_handle)?;
    let vx = read_f32_safe(comp + PED_PHYSICS_VEL_OFF)?;
    let vy = read_f32_safe(comp + PED_PHYSICS_VEL_OFF + 4)?;
    let vz = read_f32_safe(comp + PED_PHYSICS_VEL_OFF + 8)?;
    (vx.is_finite() && vy.is_finite() && vz.is_finite()).then_some([vx, vy, vz])
}

/// Writes blended velocity into `PED_COMP_PHYSICS` (`0x32`, `+0x620`), strictly leaving engine `Z`
/// untouched unless `write_z == true` (`|dz| > 1.5 m`).
fn write_ped_velocity(
    base: usize,
    ext: &ResolvedExtendedSync,
    ped_handle: u32,
    vel: [f32; 3],
    write_z: bool,
) {
    let Some(comp) = resolve_ped_physics_comp(base, ext, ped_handle) else {
        return;
    };
    let _ = write_f32_safe(comp + PED_PHYSICS_VEL_OFF, sanitize_f32(vel[0]));
    let _ = write_f32_safe(comp + PED_PHYSICS_VEL_OFF + 4, sanitize_f32(vel[1]));
    if write_z {
        let _ = write_f32_safe(comp + PED_PHYSICS_VEL_OFF + 8, sanitize_f32(vel[2]));
    }
}

unsafe fn engine_destroy_ped(base: usize, ws: &ResolvedWorldSync, ped: usize) {
    type DestroyFn = unsafe extern "C" fn(*mut u8);
    let f: DestroyFn = unsafe { std::mem::transmute(base + ws.ped_destroy_wrapper) };
    unsafe { f(ped as *mut u8) };
}

#[inline]
fn is_valid_ped_handle(ped_handle: u32) -> bool {
    ped_handle != 0 && (ped_handle & PED_HANDLE_TYPE_MASK) == PED_HANDLE_TYPE_PED
}

#[inline]
fn is_plausible_user_ptr(addr: usize) -> bool {
    (MIN_USER_ADDR..=MAX_USER_ADDR).contains(&addr)
}

/// Enables `CPedConfigFlags` flag 121 (`CanAttackFriendly`: `byte [comp40 + 0x1f] |= 0x02`)
/// using the AOB-resolved `ped_comp_config_flags` getter so melee lock-on works on remote peds.
unsafe fn enable_ped_can_attack_friendly(
    base: usize,
    ext: &ResolvedExtendedSync,
    ped_handle: u32,
) -> bool {
    let Some(getter_rva) = ext.ped_comp_config_flags else {
        return false;
    };
    if !is_plausible_user_ptr(base) || !is_valid_ped_handle(ped_handle) {
        return false;
    }
    type GetFlagsFn = unsafe extern "C" fn(u32) -> *mut u8;
    let get_flags: GetFlagsFn = unsafe { std::mem::transmute(base + getter_rva) };
    let comp40 = unsafe { get_flags(ped_handle) } as usize;
    if !is_plausible_user_ptr(comp40) {
        return false;
    }
    let addr = comp40 + PED_CONFIG_FLAGS_CAN_ATTACK_FRIENDLY_OFF;
    let Some(cur) = read_u8_safe(addr) else {
        return false;
    };
    write_u8_safe(addr, cur | PED_CONFIG_FLAGS_CAN_ATTACK_FRIENDLY_BIT)
}

/// Suppresses ambient AI wandering/fleeing on a remote ped while exempting melee/damage hit
/// reactions (`[comp1a + 0xd60] |= 0x02`) using strictly AOB-resolved symbols.
unsafe fn configure_remote_ped_combat_ai(
    base: usize,
    ext: &ResolvedExtendedSync,
    ped_handle: u32,
) -> bool {
    let (Some(ev_group_rva), Some(set_block_rva), Some(flush_rva)) = (
        ext.ped_comp_event_group,
        ext.set_blocking_non_temp_events,
        ext.flush_all_events,
    ) else {
        return false;
    };
    if !is_plausible_user_ptr(base) || !is_valid_ped_handle(ped_handle) {
        return false;
    }
    type GetCompFn = unsafe extern "C" fn(u32) -> *mut u8;
    type SetBlockingFn = unsafe extern "C" fn(*mut u8, u8);
    type FlushFn = unsafe extern "C" fn(*mut u8);

    let get_comp1a: GetCompFn = unsafe { std::mem::transmute(base + ev_group_rva) };
    let comp1a = unsafe { get_comp1a(ped_handle) };
    if !is_plausible_user_ptr(comp1a as usize) {
        return false;
    }
    let set_blocking: SetBlockingFn = unsafe { std::mem::transmute(base + set_block_rva) };
    let flush: FlushFn = unsafe { std::mem::transmute(base + flush_rva) };
    unsafe {
        set_blocking(comp1a, 1);
        let exempt_addr = (comp1a as usize) + EVENT_GROUP_COMBAT_REACTION_EXEMPT_OFF;
        if let Some(cur) = read_u8_safe(exempt_addr) {
            let _ = write_u8_safe(exempt_addr, cur | EVENT_GROUP_COMBAT_REACTION_EXEMPT_BIT);
        }
        flush(comp1a);
    }

    if let (Some(intel_rva), Some(tree_vt_rva), Some(clear_rva)) = (
        ext.ped_comp_intelligence,
        ext.vtable_task_tree_ped,
        ext.clear_task_at_priority,
    ) {
        let get_intel: GetCompFn = unsafe { std::mem::transmute(base + intel_rva) };
        let intel = unsafe { get_intel(ped_handle) } as usize;
        if is_plausible_user_ptr(intel)
            && let Some(tree) = read_usize_safe(intel + INTEL_TASK_TREE_PED_OFF)
            && is_plausible_user_ptr(tree)
            && read_usize_safe(tree).is_some_and(|vt| vt.wrapping_sub(base) == tree_vt_rva)
        {
            type ClearPrioFn = unsafe extern "C" fn(*mut u8, u32);
            let clear_prio: ClearPrioFn = unsafe { std::mem::transmute(base + clear_rva) };
            for prio in [1u32, 2u32, 3u32] {
                unsafe { clear_prio(tree as *mut u8, prio) };
            }
        }
    }
    true
}

/// Returns `true` when `ped_handle` has an active Priority 0 (`PhysicalResponse` / ragdoll) or
/// Priority 1 (`EventResponseTemp` / melee hit flinch) task via AOB-resolved `CTaskTreePed`.
unsafe fn has_active_hit_reaction_or_ragdoll(
    base: usize,
    ext: &ResolvedExtendedSync,
    ped_handle: u32,
) -> bool {
    let (Some(intel_rva), Some(tree_vt_rva)) =
        (ext.ped_comp_intelligence, ext.vtable_task_tree_ped)
    else {
        return false;
    };
    if !is_plausible_user_ptr(base) || !is_valid_ped_handle(ped_handle) {
        return false;
    }
    type GetCompFn = unsafe extern "C" fn(u32) -> *mut u8;
    let get_intel: GetCompFn = unsafe { std::mem::transmute(base + intel_rva) };
    let intel = unsafe { get_intel(ped_handle) } as usize;
    if !is_plausible_user_ptr(intel) {
        return false;
    }
    let Some(tree) = read_usize_safe(intel + INTEL_TASK_TREE_PED_OFF) else {
        return false;
    };
    if !is_plausible_user_ptr(tree)
        || !read_usize_safe(tree).is_some_and(|vt| vt.wrapping_sub(base) == tree_vt_rva)
    {
        return false;
    }
    let prio0 = read_usize_safe(tree + TASK_TREE_TASKS_ARRAY_OFF).unwrap_or(0);
    let prio1 = read_usize_safe(tree + TASK_TREE_TASKS_ARRAY_OFF + 8).unwrap_or(0);
    is_plausible_user_ptr(prio0) || is_plausible_user_ptr(prio1)
}

unsafe fn engine_set_ped_pos(
    base: usize,
    ws: &ResolvedWorldSync,
    ped: usize,
    pos: [f32; 3],
    update_portal: bool,
    warp: bool,
) {
    type SetPosFn = unsafe extern "C" fn(*mut u8, *const Vec4Aligned, u8, u8, u8);
    let f: SetPosFn = unsafe { std::mem::transmute(base + ws.entity_set_position) };
    let v = Vec4Aligned([
        sanitize_f32(pos[0]),
        sanitize_f32(pos[1]),
        sanitize_f32(pos[2]),
        0.0,
    ]);
    // Always pass `bUpdatePhysics = 1` (`r9b = 1`) so collision capsules track the visual ped
    // smoothly for melee punches; gate heavy portal rescans via 5th arg (`update_portal || warp`).
    unsafe { f(ped as *mut u8, &v, 1, 1, u8::from(update_portal || warp)) };
}

unsafe fn engine_set_ped_heading(
    base: usize,
    ws: &ResolvedWorldSync,
    ped: usize,
    heading_rad: f32,
) {
    type SetHdgFn = unsafe extern "C" fn(*mut u8, f32);
    let f: SetHdgFn = unsafe { std::mem::transmute(base + ws.ped_set_heading) };
    unsafe { f(ped as *mut u8, sanitize_f32(heading_rad)) };
}

unsafe fn engine_have_assets_loaded(base: usize, ws: &ResolvedWorldSync, fw_model_id: u32) -> bool {
    type FnType = unsafe extern "C" fn(u32) -> u8;
    let f: FnType = unsafe { std::mem::transmute(base + ws.have_assets_loaded) };
    unsafe { f(fw_model_id) != 0 }
}

unsafe fn engine_request_vehicle_model(base: usize, ws: &ResolvedWorldSync, fw_model_id: u32) {
    type FnType = unsafe extern "C" fn(u32, u32, u32) -> u8;
    let f: FnType = unsafe { std::mem::transmute(base + ws.request_vehicle_model) };
    unsafe {
        let _ = f(fw_model_id, 0, 0);
    }
}

unsafe fn engine_spawn_vehicle(
    base: usize,
    core: &ResolvedHostCore,
    ws: &ResolvedWorldSync,
    fw_model_id: u32,
    pos: [f32; 3],
    heading: f32,
) -> Option<(usize, u32, usize)> {
    type CtorFn = unsafe extern "C" fn(*mut u8) -> *mut u8;
    type CreateFn = unsafe extern "C" fn(*mut u8) -> u64;
    type FinalizeFn = unsafe extern "C" fn(*mut u8, *mut u8);
    type QueueAddFn = unsafe extern "C" fn(*mut u8, u8);
    let ctor: CtorFn = unsafe { std::mem::transmute(base + core.veh_creation_params_ctor) };
    let create: CreateFn = unsafe { std::mem::transmute(base + core.create_vehicle) };
    let finalize: FinalizeFn = unsafe { std::mem::transmute(base + ws.veh_post_create_finalize) };
    let queue_add: QueueAddFn = unsafe { std::mem::transmute(base + ws.game_world_queue_add) };

    let mat = Mat34V::from_pos_heading(pos, heading);
    let mut params = VehCreationParamsBuf::zeroed();
    unsafe { ctor(params.0.as_mut_ptr()) };

    params.write_u8(0x000, 1);
    params.write_u8(0x129, 0);
    params.write_u32(0x630, fw_model_id);
    params.write_u32(0x634, 12);
    params.write_u32(0x638, 5);
    params.write_u16(0x644, 9);
    params.write_mat34v(0x650, &mat);
    params.write_u8(0x690, 1);
    params.write_u8(0x691, 1);
    params.write_u8(0x693, 0);
    params.write_u8(0x694, 0);
    params.write_u8(0x6c4, 1);
    params.write_u8(0x6c5, 1);
    params.write_u8(0x6e0, 0x0a);
    params.write_u16(0x730, 0x10);

    let _mp_spawn_guard = MpVehSpawnGuard::enter();
    let veh = untag_ptr(unsafe { create(params.0.as_mut_ptr()) });
    if veh < MIN_USER_ADDR {
        return None;
    }
    let ent_type = read_u8_safe(veh + ENTITY_TYPE_OFF);
    if ent_type != Some(ENTITY_TYPE_VEHICLE) {
        crate::diag_log::log(
            "remote_veh_spawn_reject",
            &format!("veh=0x{veh:x} ent_type={ent_type:?} expected={ENTITY_TYPE_VEHICLE}"),
        );
        unsafe { engine_destroy_vehicle(base, ws, veh) };
        return None;
    }
    unsafe {
        finalize(veh as *mut u8, params.0.as_mut_ptr());
        queue_add(veh as *mut u8, 0);
    }
    let Some(handle) = read_u32_safe(veh + ENTITY_HANDLE_OFF).filter(|&h| h != 0) else {
        unsafe { engine_destroy_vehicle(base, ws, veh) };
        return None;
    };
    let Some(vtable) = read_usize_safe(veh).filter(|&v| v >= MIN_USER_ADDR) else {
        unsafe { engine_destroy_vehicle(base, ws, veh) };
        return None;
    };
    Some((veh, handle, vtable))
}

unsafe fn engine_destroy_vehicle(base: usize, ws: &ResolvedWorldSync, veh: usize) {
    type DestroyFn = unsafe extern "C" fn(*mut u8, u8);
    let f: DestroyFn = unsafe { std::mem::transmute(base + ws.veh_destroy) };
    unsafe { f(veh as *mut u8, 0) };
}

unsafe fn engine_set_veh_pos(
    base: usize,
    ws: &ResolvedWorldSync,
    veh: usize,
    pos: [f32; 3],
    warp: bool,
) {
    type SetPosFn = unsafe extern "C" fn(*mut u8, *const Vec4Aligned, u8, u8, u8);
    let f: SetPosFn = unsafe { std::mem::transmute(base + ws.veh_set_position) };
    let v = Vec4Aligned([
        sanitize_f32(pos[0]),
        sanitize_f32(pos[1]),
        sanitize_f32(pos[2]),
        0.0,
    ]);
    unsafe { f(veh as *mut u8, &v, 1, 1, u8::from(warp)) };
}

unsafe fn engine_set_veh_matrix(
    base: usize,
    ws: &ResolvedWorldSync,
    veh: usize,
    pos: [f32; 3],
    rot_quat: [f32; 4],
    old_w: [f32; 3],
    warp: bool,
) {
    type SetMatFn = unsafe extern "C" fn(*mut u8, *const SectorMat34V, u8, u8, u8);
    let f: SetMatFn = unsafe { std::mem::transmute(base + ws.veh_set_matrix) };
    let mat = build_sector_mat34v_from_quat(pos, rot_quat, old_w);
    unsafe { f(veh as *mut u8, &mat, 1, 1, u8::from(warp)) };
}

unsafe fn apply_world_env(
    base: usize,
    ws: &ResolvedWorldSync,
    state: &mut EnvSyncState,
    env: &WorldEnvState,
) {
    // 1. Server clock pause + delta-gated `CClock::SetTime`.
    if env.freeze_clock != state.clock_paused_by_mp
        && write_u8_safe(base + ws.g_clock_script_paused, u8::from(env.freeze_clock))
    {
        state.clock_paused_by_mp = env.freeze_clock;
    }
    let target = (
        i32::from(env.hour.min(23)),
        i32::from(env.minute.min(59)),
        i32::from(env.second.min(59)),
    );
    let cur = (|| {
        let dt = base + ws.g_clock_datetime;
        Some((
            read_i32_safe(dt + CLOCK_HOUR_OFF)?,
            read_i32_safe(dt + CLOCK_MINUTE_OFF)?,
            read_i32_safe(dt + CLOCK_SECOND_OFF)?,
        ))
    })();
    if cur.is_none_or(|c| clock_needs_sync(c, target)) {
        type SetTimeFn = unsafe extern "C" fn(i32, i32, i32);
        let f: SetTimeFn = unsafe { std::mem::transmute(base + ws.clock_set_time) };
        unsafe { f(target.0, target.1, target.2) };
    }

    // 2. Server weather (`CLEAR`/`EXTRASUNNY` -> `0x000b_4d9c`, `CWeather::FindIndex >= 0` guard).
    let weather_hash = normalize_engine_weather_hash(env.weather_hash);
    let next_weather_hash = normalize_engine_weather_hash(env.next_weather_hash);
    if weather_hash != 0 && weather_hash != state.last_weather_hash {
        type FindIdxFn = unsafe extern "C" fn(*const u8, u32) -> i32;
        let find_idx: FindIdxFn = unsafe { std::mem::transmute(base + ws.weather_find_index) };
        let idx = unsafe { find_idx((base + ws.g_weather) as *const u8, weather_hash) };
        if idx >= 0 {
            if next_weather_hash != 0
                && env.transition_pct.is_finite()
                && env.transition_pct > 0.0
                && unsafe { find_idx((base + ws.g_weather) as *const u8, next_weather_hash) } >= 0
            {
                type SetOverTimeFn = unsafe extern "C" fn(u32, f32);
                let set_ot: SetOverTimeFn =
                    unsafe { std::mem::transmute(base + ws.weather_set_over_time) };
                let sec = (env.transition_pct * 10.0).max(MIN_WEATHER_TRANSITION_SEC);
                unsafe { set_ot(next_weather_hash, sec) };
            } else {
                type ForceNowFn = unsafe extern "C" fn(u32);
                let force_now: ForceNowFn =
                    unsafe { std::mem::transmute(base + ws.weather_force_now) };
                unsafe { force_now(weather_hash) };
            }
            state.weather_forced_by_mp = true;
            state.last_weather_hash = weather_hash;
        }
    }
}

/// Applies or clears 100% Map Fog-of-War reveal when AOB-resolved `map_fow_hide` is available.
fn apply_map_fow_reveal(
    base: usize,
    ext: &ResolvedExtendedSync,
    state: &mut EnvSyncState,
    reveal: bool,
) -> bool {
    if state.fow_revealed_by_mp == reveal {
        return true;
    }
    let Some(hide_rva) = ext.map_fow_hide else {
        return false;
    };
    let want = u8::from(reveal);
    let ok_main = write_u8_safe(base + hide_rva, want);
    let ok_render = ext
        .map_fow_hide_render
        .is_none_or(|rva| write_u8_safe(base + rva, want));
    if ok_main && ok_render {
        state.fow_revealed_by_mp = reveal;
        true
    } else {
        false
    }
}

fn release_world_env(
    base: usize,
    ws: &ResolvedWorldSync,
    ext: &ResolvedExtendedSync,
    state: &mut EnvSyncState,
) {
    if state.clock_paused_by_mp {
        let _ = write_u8_safe(base + ws.g_clock_script_paused, 0);
        state.clock_paused_by_mp = false;
    }
    if state.weather_forced_by_mp {
        let w = base + ws.g_weather;
        let _ = write_i32_safe(w + WEATHER_FORCE_IDX_OFF, -1);
        let _ = write_i32_safe(w + WEATHER_OVERTIME_IDX_OFF, -1);
        let _ = write_f32_safe(w + WEATHER_OVERTIME_INTERP_OFF, 0.0);
        let _ = write_f32_safe(w + WEATHER_OVERTIME_RATE_OFF, 0.0);
        state.weather_forced_by_mp = false;
        state.last_weather_hash = 0;
    }
    if state.fow_revealed_by_mp {
        let _ = apply_map_fow_reveal(base, ext, state, false);
    }
}

// ---------------------------------------------------------------------------
// V2.2 Pure Combat, Health, Seat, Vehicle Metadata & Raycast Helpers
// ---------------------------------------------------------------------------

/// Normalizes engine weapon hashes (`WEAPON_UNARMED = 0xa2719263` -> `0` on the wire).
#[inline]
pub const fn normalize_weapon_hash(raw: u32) -> u32 {
    if raw == WEAPON_UNARMED_HASH { 0 } else { raw }
}

/// Safely clamps server-authoritative health onto the host engine ped health scale while
/// preventing SP's native Wasted screen from hijacking MP downed/revive flow (`min = dead_threshold + 1.0`).
#[inline]
pub fn clamp_safe_ped_health(server_health: f32, dead_threshold: f32, downed: bool) -> f32 {
    let thresh = if dead_threshold.is_finite() {
        dead_threshold.clamp(0.0, 150.0)
    } else {
        100.0
    };
    let floor = thresh + 1.0;
    if downed || !server_health.is_finite() || server_health <= 0.0 {
        return floor;
    }
    // Map server `0..=100` (or `0..=200`) cleanly above `dead_threshold`.
    let mapped = if server_health <= 100.0 && thresh >= 99.0 {
        thresh + server_health
    } else {
        server_health
    };
    mapped.clamp(floor, 200.0)
}

/// Computes live `PlayerState::flags` (`IN_VEHICLE`, `DEAD`, `SPRINTING`, `CROUCHING`, `AIMING`).
#[inline]
pub fn compute_local_player_flags(
    in_vehicle: bool,
    vel: [f32; 3],
    weapon_hash: u32,
    is_aiming: bool,
    is_crouching: bool,
    is_dead: bool,
) -> u32 {
    let mut flags = 0u32;
    if in_vehicle {
        flags |= player_flags::IN_VEHICLE;
    }
    if is_dead {
        flags |= player_flags::DEAD;
    }
    if !in_vehicle && !is_dead {
        let speed_xy = sanitize_f32(vel[0]).hypot(sanitize_f32(vel[1]));
        if speed_xy >= PLAYER_SPRINT_SPEED_MPS {
            flags |= player_flags::SPRINTING;
        }
        if is_crouching && speed_xy < PLAYER_SPRINT_SPEED_MPS {
            flags |= player_flags::CROUCHING;
        }
    }
    if is_aiming && !is_dead && normalize_weapon_hash(weapon_hash) != 0 {
        flags |= player_flags::AIMING;
    }
    flags
}

/// Scans a vehicle seat occupant pointer array (up to 16 seats) and returns the matching
/// `seat_idx` (`0..=15`) for `target_ped` (stripping low 4-bit pointer tags).
pub fn detect_ped_seat_in_array(seat_peds: &[usize], target_ped: usize) -> Option<i8> {
    let needle = untag_ptr(target_ped as u64);
    if needle < MIN_USER_ADDR {
        return None;
    }
    for (idx, &raw) in seat_peds
        .iter()
        .take((MAX_VEHICLE_SEAT_IDX as usize) + 1)
        .enumerate()
    {
        if untag_ptr(raw as u64) == needle {
            return i8::try_from(idx).ok();
        }
    }
    None
}

/// Builds a deterministic, sorted, deduplicated `(seat_idx, PlayerId)` list for a vehicle from
/// the local player and remote players currently synced inside `veh_net_id`.
pub fn build_vehicle_seat_occupants(
    veh_net_id: NetEntityId,
    local_pid: PlayerId,
    local_seat: i8,
    remote_players: &[(PlayerId, PlayerState)],
) -> Vec<(i8, PlayerId)> {
    let mut seats: Vec<(i8, PlayerId)> = Vec::new();
    if local_pid.is_valid() && (0..=MAX_VEHICLE_SEAT_IDX).contains(&local_seat) {
        seats.push((local_seat, local_pid));
    }
    if veh_net_id.is_valid() {
        for &(pid, ref st) in remote_players {
            if pid == local_pid || !pid.is_valid() {
                continue;
            }
            if (st.flags & player_flags::IN_VEHICLE) != 0
                && st.veh_net_id == veh_net_id
                && (0..=MAX_VEHICLE_SEAT_IDX).contains(&st.seat_idx)
                && !seats.iter().any(|&(s, _)| s == st.seat_idx)
            {
                seats.push((st.seat_idx, pid));
            }
        }
    }
    seats.sort_by_key(|&(seat, _)| seat);
    seats
}

/// Parses a packed RGB color from a replicated Entity State Bag value (`Int(0xRRGGBB)` or
/// `"#RRGGBB"` / `"RRGGBB"` hex string).
pub fn parse_rgb_color(val: &BagValue) -> Option<(u8, u8, u8)> {
    match val {
        BagValue::Int(n) => {
            let bits = (*n as u32) & 0x00ff_ffff;
            Some((
                ((bits >> 16) & 0xff) as u8,
                ((bits >> 8) & 0xff) as u8,
                (bits & 0xff) as u8,
            ))
        }
        BagValue::Str(s) => {
            let trimmed = s.trim();
            let hex = trimmed
                .strip_prefix('#')
                .or_else(|| trimmed.strip_prefix("0x"))
                .or_else(|| trimmed.strip_prefix("0X"))
                .unwrap_or(trimmed);
            if hex.len() != 6 {
                return None;
            }
            let bits = u32::from_str_radix(hex, 16).ok()?;
            Some((
                ((bits >> 16) & 0xff) as u8,
                ((bits >> 8) & 0xff) as u8,
                (bits & 0xff) as u8,
            ))
        }
        _ => None,
    }
}

/// Client-side pelvis-centered capsule hit-test matching `americasm-server`'s `LagCompensator`
/// (`radius = 0.85 m`, `half_height = 0.90 m`, head sphere at `pos.z + 0.65 m`, `r = 0.45 m`).
/// Returns `(claimed_target, claimed_hit_pos, headshot)` for the nearest remote player along the ray.
pub fn find_shot_target_hit(
    origin: [f32; 3],
    dir: [f32; 3],
    max_range: f32,
    remote_players: &[(PlayerId, PlayerState)],
) -> Option<(PlayerId, [f32; 3], bool)> {
    const CAPSULE_RADIUS: f32 = 0.85;
    const CAPSULE_HALF_H: f32 = 0.90;
    const HEAD_CENTER_Z: f32 = 0.65;
    const HEAD_RADIUS: f32 = 0.45;
    const HEAD_MIN_Z: f32 = 0.45;

    if !is_valid_world_pos(origin) || !max_range.is_finite() || max_range <= 0.0 {
        return None;
    }
    let dlen = (dir[0] * dir[0] + dir[1] * dir[1] + dir[2] * dir[2]).sqrt();
    if !dlen.is_finite() || dlen < 1e-4 {
        return None;
    }
    let ndir = [dir[0] / dlen, dir[1] / dlen, dir[2] / dlen];

    let mut best: Option<(f32, PlayerId, [f32; 3], bool)> = None;
    for &(pid, ref st) in remote_players {
        if !pid.is_valid() || !is_valid_world_pos(st.pos) || (st.flags & player_flags::DEAD) != 0 {
            continue;
        }
        let to_p = [
            st.pos[0] - origin[0],
            st.pos[1] - origin[1],
            st.pos[2] - origin[2],
        ];
        let t = (to_p[0] * ndir[0] + to_p[1] * ndir[1] + to_p[2] * ndir[2]).clamp(0.0, max_range);
        if t <= 0.05 {
            continue;
        }
        let ray_pt = [
            origin[0] + ndir[0] * t,
            origin[1] + ndir[1] * t,
            origin[2] + ndir[2] * t,
        ];
        let clamped_z = ray_pt[2].clamp(st.pos[2] - CAPSULE_HALF_H, st.pos[2] + CAPSULE_HALF_H);
        let seg_pt = [st.pos[0], st.pos[1], clamped_z];
        let d_sq = dist_sq_3d(ray_pt, seg_pt);
        if d_sq <= CAPSULE_RADIUS * CAPSULE_RADIUS && best.is_none_or(|(bt, _, _, _)| t < bt) {
            let head_center = [st.pos[0], st.pos[1], st.pos[2] + HEAD_CENTER_Z];
            let head_d_sq = dist_sq_3d(ray_pt, head_center);
            let headshot =
                head_d_sq <= HEAD_RADIUS * HEAD_RADIUS && ray_pt[2] >= st.pos[2] + HEAD_MIN_Z;
            best = Some((t, pid, ray_pt, headshot));
        }
    }
    best.map(|(_, pid, hit_pos, hs)| (pid, hit_pos, hs))
}

// ---------------------------------------------------------------------------
// V2.2 AOB-Resolved Combat, Weapon, Health, Seat, Vehicle & Door Engine Calls
// ---------------------------------------------------------------------------

/// Reads a ped's currently equipped weapon hash via AOB-resolved `ped_get_equipped_weapon_in_slot`
/// or `ped_comp_weapon_get` (`comp4b + 0x368`), normalized so unarmed maps to `0`.
///
/// # Safety
/// Must run on the main script tick thread with a valid `base` and `ped_handle`.
pub unsafe fn engine_read_ped_weapon_hash(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped_handle: u32,
) -> u32 {
    if !is_plausible_user_ptr(base) || !is_valid_ped_handle(ped_handle) {
        return 0;
    }
    if let Some(rva) = cv.ped_get_equipped_weapon_in_slot {
        type GetSlotWeaponFn = unsafe extern "C" fn(u32) -> u32;
        let f: GetSlotWeaponFn = unsafe { std::mem::transmute(base + rva) };
        let h = normalize_weapon_hash(unsafe { f(ped_handle) });
        if h != 0 {
            return h;
        }
    }
    if let Some(rva) = cv.ped_comp_weapon_get {
        type GetCompFn = unsafe extern "C" fn(u32) -> *mut u8;
        let f: GetCompFn = unsafe { std::mem::transmute(base + rva) };
        let comp = untag_ptr(unsafe { f(ped_handle) } as u64);
        if is_plausible_user_ptr(comp)
            && let Some(raw_hash) = read_u32_safe(comp + PED_WEAPON_EQUIPPED_HASH_OFF)
        {
            return normalize_weapon_hash(raw_hash);
        }
    }
    0
}

/// Equips `weapon_hash` (`0` = unarmed) on a ped using AOB-resolved `ped_comp_weapon_get`,
/// `weapon_info_get` / `item_info_get`, `weapon_set_equipped_info`, and `weapon_ensure_unarmed`.
///
/// # Safety
/// Must run on the main script tick thread with a valid `base` and `ped_handle`.
pub unsafe fn engine_equip_ped_weapon(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped_handle: u32,
    weapon_hash: u32,
) -> bool {
    let Some(get_comp_rva) = cv.ped_comp_weapon_get else {
        return false;
    };
    if !is_plausible_user_ptr(base) || !is_valid_ped_handle(ped_handle) {
        return false;
    }
    type GetCompFn = unsafe extern "C" fn(u32) -> *mut u8;
    let get_comp: GetCompFn = unsafe { std::mem::transmute(base + get_comp_rva) };
    let comp = untag_ptr(unsafe { get_comp(ped_handle) } as u64);
    if !is_plausible_user_ptr(comp) {
        return false;
    }

    let norm = normalize_weapon_hash(weapon_hash);
    if norm == 0 {
        if let Some(rva) = cv.weapon_ensure_unarmed {
            type EnsureUnarmedFn = unsafe extern "C" fn(*mut u8);
            let f: EnsureUnarmedFn = unsafe { std::mem::transmute(base + rva) };
            unsafe { f(comp as *mut u8) };
            return true;
        }
        if let (Some(set_info_rva), Some(unarmed_rva)) =
            (cv.weapon_set_equipped_info, cv.unarmed_weapon_info)
            && let Some(unarmed_info) = read_usize_safe(base + unarmed_rva)
            && is_plausible_user_ptr(unarmed_info)
        {
            type SetInfoFn = unsafe extern "C" fn(*mut u8, *const u8);
            let set_info: SetInfoFn = unsafe { std::mem::transmute(base + set_info_rva) };
            unsafe { set_info(comp as *mut u8, unarmed_info as *const u8) };
            return true;
        }
        return false;
    }

    let Some(set_info_rva) = cv.weapon_set_equipped_info else {
        return false;
    };
    let info_ptr = if let Some(rva) = cv.weapon_info_get {
        type GetWeaponInfoFn = unsafe extern "C" fn(u32) -> *const u8;
        let f: GetWeaponInfoFn = unsafe { std::mem::transmute(base + rva) };
        unsafe { f(norm) as usize }
    } else if let Some(rva) = cv.item_info_get {
        type GetItemInfoFn = unsafe extern "C" fn(u32) -> *const u8;
        let f: GetItemInfoFn = unsafe { std::mem::transmute(base + rva) };
        unsafe { f(norm) as usize }
    } else {
        0
    };
    if !is_plausible_user_ptr(info_ptr) {
        return false;
    }
    type SetInfoFn = unsafe extern "C" fn(*mut u8, *const u8);
    let set_info: SetInfoFn = unsafe { std::mem::transmute(base + set_info_rva) };
    unsafe { set_info(comp as *mut u8, info_ptr as *const u8) };
    let _ = write_u32_safe(comp + PED_WEAPON_EQUIPPED_HASH_OFF, norm);
    true
}

/// Reads an entity's live health via AOB-resolved `entity_get_health`.
///
/// # Safety
/// Must run on the main script tick thread with a valid `ped` pointer.
pub unsafe fn engine_read_ped_health(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
) -> Option<f32> {
    let rva = cv.entity_get_health?;
    if !is_plausible_user_ptr(base) || !is_plausible_user_ptr(ped) {
        return None;
    }
    type GetHealthFn = unsafe extern "C" fn(*const u8) -> f32;
    let f: GetHealthFn = unsafe { std::mem::transmute(base + rva) };
    let hp = unsafe { f(ped as *const u8) };
    hp.is_finite().then_some(hp)
}

/// Reads an entity's dead health threshold via AOB-resolved `entity_get_dead_threshold` (defaults to `100.0`).
///
/// # Safety
/// Must run on the main script tick thread with a valid `ped` pointer.
pub unsafe fn engine_read_ped_dead_threshold(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
) -> f32 {
    let Some(rva) = cv.entity_get_dead_threshold else {
        return 100.0;
    };
    if !is_plausible_user_ptr(base) || !is_plausible_user_ptr(ped) {
        return 100.0;
    }
    type GetThreshFn = unsafe extern "C" fn(*const u8) -> f32;
    let f: GetThreshFn = unsafe { std::mem::transmute(base + rva) };
    let v = unsafe { f(ped as *const u8) };
    if v.is_finite() { v } else { 100.0 }
}

/// Applies a safe, `ProcessMemory`-guarded animation-graph locomotion speed fallback
/// via AOB-resolved `ped_comp_motion_data` when task allocation fails or after a hard snap,
/// preventing remote peds from T-posing or ice-skating.
unsafe fn apply_anim_graph_locomotion_fallback(
    base: usize,
    ext: &ResolvedExtendedSync,
    ped_handle: u32,
    anim_state: &mut AnimGraphLocoState,
    target_vel: [f32; 3],
    dt_s: f32,
) {
    let speed_mps = target_vel[0].hypot(target_vel[1]);
    let (smoothed_speed, _loco_state) = anim_state.step(speed_mps, dt_s);
    let (blend_ratio, _) = crate::locomotion::speed_to_move_blend_ratio(smoothed_speed);
    let Some(motion_rva) = ext.ped_comp_motion_data else {
        return;
    };
    if !is_plausible_user_ptr(base) || !is_valid_ped_handle(ped_handle) {
        return;
    }
    type GetMotionDataFn = unsafe extern "C" fn(u32) -> usize;
    let get_motion: GetMotionDataFn = unsafe { std::mem::transmute(base + motion_rva) };
    let motion_ptr = untag_ptr(unsafe { get_motion(ped_handle) } as u64);
    if !is_plausible_user_ptr(motion_ptr) {
        return;
    }
    // Verify `motion_ptr` is readable through `SelfProcessMemory` and writable before
    // updating the desired move-blend ratio (`+0x18` in `CPedMotionData`).
    use crate::process_mem::ProcessMemory as _;
    let mem = crate::process_mem::SelfProcessMemory::new();
    let desired_blend_addr = motion_ptr.wrapping_add(0x18);
    if mem.read_f32(desired_blend_addr).is_some()
        && crate::discovery::is_writable_range(desired_blend_addr, 4)
    {
        // SAFETY: verified readable via `ReadProcessMemory` and writable via `VirtualQuery`.
        unsafe { (desired_blend_addr as *mut f32).write_unaligned(blend_ratio.clamp(0.0, 3.0)) };
    }
}

/// Returns `true` when AOB-resolved `entity_is_dead_or_fatal` reports `ped` as dead/fatal.
///
/// # Safety
/// Must run on the main script tick thread with a valid `ped` pointer.
pub unsafe fn engine_is_ped_dead_or_fatal(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
) -> bool {
    let Some(rva) = cv.entity_is_dead_or_fatal else {
        return false;
    };
    if !is_plausible_user_ptr(base) || !is_plausible_user_ptr(ped) {
        return false;
    }
    type IsDeadFn = unsafe extern "C" fn(*const u8) -> u8;
    let f: IsDeadFn = unsafe { std::mem::transmute(base + rva) };
    unsafe { f(ped as *const u8) != 0 }
}

/// Enhanced death check combining read-only ECS Component 51 (`0x33`, `+0xbf4`) detection
/// with the AOB-resolved `entity_is_dead_or_fatal` fallback.
///
/// # Safety
/// Must run on the main script tick thread with a valid `ped` pointer.
pub unsafe fn engine_is_ped_dead_or_fatal_with_ecs(
    base: usize,
    ext: &ResolvedExtendedSync,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
    ped_handle: Option<u32>,
) -> bool {
    if let Some(handle) = ped_handle
        && read_ped_ecs_death_flag(&crate::process_mem::SelfProcessMemory::new(), base, ext, handle)
            == Some(true)
    {
        return true;
    }
    unsafe { engine_is_ped_dead_or_fatal(base, cv, ped) }
}

/// Applies authoritative server health to `ped` via AOB-resolved `ped_set_health` using the
/// safe `dead_threshold + 1.0` clamping guard so SP Wasted flow never hijacks MP downed state.
///
/// # Safety
/// Must run on the main script tick thread with a valid `ped` pointer.
pub unsafe fn engine_set_ped_health(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
    server_health: f32,
    downed: bool,
) -> bool {
    let Some(rva) = cv.ped_set_health else {
        return false;
    };
    if !is_plausible_user_ptr(base) || !is_plausible_user_ptr(ped) {
        return false;
    }
    let thresh = unsafe { engine_read_ped_dead_threshold(base, cv, ped) };
    let safe_hp = clamp_safe_ped_health(server_health, thresh, downed);
    type SetHealthFn = unsafe extern "C" fn(*mut u8, f32, u32);
    let f: SetHealthFn = unsafe { std::mem::transmute(base + rva) };
    unsafe { f(ped as *mut u8, safe_hp, 0) };
    true
}

/// Enters or exits MP downed state cleanly: toggles `entity_set_invincible` (suppressing SP
/// Wasted flow while downed) and invokes optional `ped_set_ragdoll` when AOB-resolved.
///
/// # Safety
/// Must run on the main script tick thread with a valid `ped` pointer.
pub unsafe fn engine_set_ped_downed(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
    downed: bool,
) -> bool {
    if !is_plausible_user_ptr(base) || !is_plausible_user_ptr(ped) {
        return false;
    }
    let mut touched = false;
    if let Some(inv_rva) = cv.entity_set_invincible {
        type SetInvFn = unsafe extern "C" fn(*mut u8, u8);
        let f: SetInvFn = unsafe { std::mem::transmute(base + inv_rva) };
        unsafe { f(ped as *mut u8, u8::from(downed)) };
        touched = true;
    }
    if let Some(rag_rva) = cv.ped_set_ragdoll {
        type SetRagdollFn = unsafe extern "C" fn(*mut u8, u8);
        let f: SetRagdollFn = unsafe { std::mem::transmute(base + rag_rva) };
        unsafe { f(ped as *mut u8, u8::from(downed)) };
        touched = true;
    }
    touched
}

/// Detects the exact seat index (`0` = driver, `1..=15` = passenger) of `ped_ptr` inside `veh_ptr`
/// via AOB-resolved `veh_comp_seats_get`. Falls back gracefully to `0` if seat component is absent.
///
/// # Safety
/// Must run on the main script tick thread with valid live `veh_ptr` and `ped_ptr`.
pub unsafe fn engine_detect_local_vehicle_seat(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    veh_ptr: usize,
    ped_ptr: usize,
) -> i8 {
    let Some(seats_rva) = cv.veh_comp_seats_get else {
        return 0;
    };
    if !is_plausible_user_ptr(base)
        || !is_plausible_user_ptr(veh_ptr)
        || !is_plausible_user_ptr(ped_ptr)
    {
        return 0;
    }
    let Some(veh_handle) = read_u32_safe(veh_ptr + ENTITY_HANDLE_OFF) else {
        return 0;
    };
    type GetSeatsFn = unsafe extern "C" fn(u32) -> *const u8;
    let get_seats: GetSeatsFn = unsafe { std::mem::transmute(base + seats_rva) };
    let comp = untag_ptr(unsafe { get_seats(veh_handle) } as u64);
    if !is_plausible_user_ptr(comp) {
        return 0;
    }
    let array_base = comp.saturating_add(VEH_SEATS_ARRAY_OFF);
    let mut seat_ptrs = [0usize; 16];
    for (idx, slot) in seat_ptrs.iter_mut().enumerate() {
        let Some(raw) = read_usize_safe(array_base + idx * VEH_SEATS_STRIDE) else {
            break;
        };
        *slot = raw;
    }
    detect_ped_seat_in_array(&seat_ptrs, ped_ptr).unwrap_or(0)
}

/// Warps a remote ped into authoritative `seat_idx` (`0..=15`) of `veh_ptr` via AOB-resolved
/// `ped_warp_into_vehicle_seat`.
///
/// # Safety
/// Must run on the main script tick thread with valid live `ped_ptr` and `veh_ptr`.
pub unsafe fn engine_warp_ped_into_vehicle_seat(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped_ptr: usize,
    veh_ptr: usize,
    seat_idx: i8,
) -> bool {
    let Some(warp_rva) = cv.ped_warp_into_vehicle_seat else {
        return false;
    };
    if !is_plausible_user_ptr(base)
        || !is_plausible_user_ptr(ped_ptr)
        || !is_plausible_user_ptr(veh_ptr)
        || !(0..=MAX_VEHICLE_SEAT_IDX).contains(&seat_idx)
    {
        return false;
    }
    // `ped_warp_into_vehicle_seat` expects a 2-qword descriptor `{ ped_ptr, veh_ptr }` + seat index.
    #[repr(C)]
    struct WarpSeatPair {
        ped: usize,
        veh: usize,
    }
    type WarpSeatFn = unsafe extern "C" fn(*const WarpSeatPair, i32);
    let f: WarpSeatFn = unsafe { std::mem::transmute(base + warp_rva) };
    let pair = WarpSeatPair {
        ped: ped_ptr,
        veh: veh_ptr,
    };
    unsafe { f(&pair, i32::from(seat_idx)) };
    true
}

/// Applies `vehicle_flags` (`HEADLIGHTS`, `HIGHBEAMS`, `SIREN_LIGHTS`, `SIREN_AUDIO`, `LOCKED`),
/// `steer_angle`, and replicated `BagTarget::Entity(vid)` metadata (`veh:plate`, `veh:color_primary`,
/// `veh:color_secondary`, `veh:body_hp`, `veh:engine_hp`) to a tracked remote vehicle.
///
/// # Safety
/// Must run on the main script tick thread with a valid live `rv.veh_ptr`.
unsafe fn engine_apply_vehicle_visuals(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    rv: &mut RemoteVehicle,
    st: &VehicleState,
    state_bags: &StateBagStore,
) {
    if !is_plausible_user_ptr(base) || !is_plausible_user_ptr(rv.veh_ptr) {
        return;
    }

    // 1. Vehicle flags (lights, sirens, door lock state).
    let flags_diff = rv.last_flags ^ st.flags;
    if flags_diff != 0 {
        let lights_mask =
            vehicle_flags::HEADLIGHTS | vehicle_flags::HIGHBEAMS | vehicle_flags::BRAKE_LIGHTS;
        if (flags_diff & lights_mask) != 0 {
            if let Some(rva) = cv.veh_set_lights_state {
                type SetLightsFn = unsafe extern "C" fn(*mut u8, u16);
                let f: SetLightsFn = unsafe { std::mem::transmute(base + rva) };
                unsafe { f(rv.veh_ptr as *mut u8, st.flags & lights_mask) };
            } else {
                let _ = unsafe {
                    apply_vehicle_lights_comp(base, cv, rv.veh_ptr, st.flags & lights_mask)
                };
            }
        }
        let siren_mask = vehicle_flags::SIREN_LIGHTS | vehicle_flags::SIREN_AUDIO;
        if (flags_diff & siren_mask) != 0 {
            if let Some(rva) = cv.veh_set_siren_state {
                type SetSirenFn = unsafe extern "C" fn(*mut u8, u8, u8);
                let f: SetSirenFn = unsafe { std::mem::transmute(base + rva) };
                unsafe {
                    f(
                        rv.veh_ptr as *mut u8,
                        u8::from((st.flags & vehicle_flags::SIREN_LIGHTS) != 0),
                        u8::from((st.flags & vehicle_flags::SIREN_AUDIO) != 0),
                    );
                }
            } else {
                let _ = unsafe {
                    apply_vehicle_siren_active(
                        base,
                        cv,
                        rv.veh_ptr,
                        (st.flags & vehicle_flags::SIREN_LIGHTS) != 0,
                    )
                };
            }
        }
        if (flags_diff & vehicle_flags::LOCKED) != 0
            && let Some(rva) = cv.veh_set_door_locked
        {
            type SetLockFn = unsafe extern "C" fn(*mut u8, u8);
            let f: SetLockFn = unsafe { std::mem::transmute(base + rva) };
            unsafe {
                f(
                    rv.veh_ptr as *mut u8,
                    u8::from((st.flags & vehicle_flags::LOCKED) != 0),
                );
            }
        }
        rv.last_flags = st.flags;
    }

    // 2. Front-wheel steering angle tracking.
    let steer = sanitize_f32(st.steer_angle).clamp(-1.2, 1.2);
    if (steer - rv.last_steer_angle).abs() >= 0.01 {
        rv.last_steer_angle = steer;
    }

    // 3. Replicated `BagTarget::Entity(vid)` metadata (`veh:plate`, `veh:color_*`, `veh:body_hp`, `veh:engine_hp`).
    let target = BagTarget::Entity(st.net_id);
    if let Some(BagValue::Str(plate)) = state_bags.get(target, "veh:plate")
        && plate != &rv.last_plate
    {
        if let Some(rva) = cv.veh_set_plate_text
            && let Ok(c_plate) = std::ffi::CString::new(plate.as_str())
        {
            type SetPlateFn = unsafe extern "C" fn(*mut u8, *const std::ffi::c_char);
            let f: SetPlateFn = unsafe { std::mem::transmute(base + rva) };
            unsafe { f(rv.veh_ptr as *mut u8, c_plate.as_ptr()) };
        }
        rv.last_plate.clone_from(plate);
    }

    let primary_rgb = state_bags
        .get(target, "veh:color_primary")
        .and_then(parse_rgb_color);
    let secondary_rgb = state_bags
        .get(target, "veh:color_secondary")
        .and_then(parse_rgb_color);
    if (primary_rgb.is_some() && primary_rgb != rv.last_color_primary)
        || (secondary_rgb.is_some() && secondary_rgb != rv.last_color_secondary)
    {
        if let Some(set_rgb_rva) = cv.veh_set_custom_rgb_color {
            type SetRgbFn = unsafe extern "C" fn(*const usize, u32, u8, u8, u8);
            let set_rgb: SetRgbFn = unsafe { std::mem::transmute(base + set_rgb_rva) };
            let ptr_pair = [rv.veh_ptr, 0usize];
            if let Some((r, g, b)) = primary_rgb
                && primary_rgb != rv.last_color_primary
            {
                unsafe { set_rgb(ptr_pair.as_ptr(), 0, r, g, b) };
            }
            if let Some((r, g, b)) = secondary_rgb
                && secondary_rgb != rv.last_color_secondary
            {
                unsafe { set_rgb(ptr_pair.as_ptr(), 1, r, g, b) };
            }
        }
        if let (Some(get_cse_rva), Some(apply_cse_rva)) =
            (cv.veh_get_custom_shader_effect, cv.veh_cse_apply_color)
        {
            type GetCseFn = unsafe extern "C" fn(*mut u8) -> *mut u8;
            type ApplyCseFn = unsafe extern "C" fn(*mut u8);
            let get_cse: GetCseFn = unsafe { std::mem::transmute(base + get_cse_rva) };
            let apply_cse: ApplyCseFn = unsafe { std::mem::transmute(base + apply_cse_rva) };
            let cse = untag_ptr(unsafe { get_cse(rv.veh_ptr as *mut u8) } as u64);
            if is_plausible_user_ptr(cse) {
                unsafe { apply_cse(cse as *mut u8) };
            }
        }
        if primary_rgb.is_some() {
            rv.last_color_primary = primary_rgb;
        }
        if secondary_rgb.is_some() {
            rv.last_color_secondary = secondary_rgb;
        }
    }

    if let Some(hp) = bag_as_f32(state_bags.get(target, "veh:body_hp")) {
        rv.last_body_hp = Some(hp.clamp(0.0, 1000.0));
    }
    if let Some(hp) = bag_as_f32(state_bags.get(target, "veh:engine_hp")) {
        rv.last_engine_hp = Some(hp.clamp(0.0, 1000.0));
    }
}

/// Applies an authoritative world [`DoorState`] update via AOB-resolved `door_system_find_by_hash`
/// + `door_system_set_state` (degrading cleanly to a no-op if absent on the current build).
///
/// # Safety
/// Must run on the main script tick thread with a valid `base`.
pub unsafe fn engine_apply_door_state(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    door: &DoorState,
) -> bool {
    let (Some(find_rva), Some(set_rva)) = (cv.door_system_find_by_hash, cv.door_system_set_state)
    else {
        return false;
    };
    if !is_plausible_user_ptr(base) || door.door_hash == 0 {
        return false;
    }
    type FindDoorFn = unsafe extern "C" fn(u32) -> *mut u8;
    type SetDoorFn = unsafe extern "C" fn(*mut u8, u8, f32);
    let find_door: FindDoorFn = unsafe { std::mem::transmute(base + find_rva) };
    let set_door: SetDoorFn = unsafe { std::mem::transmute(base + set_rva) };
    let door_ptr = untag_ptr(unsafe { find_door(door.door_hash) } as u64);
    if !is_plausible_user_ptr(door_ptr) {
        return false;
    }
    let ratio = sanitize_f32(door.open_ratio).clamp(0.0, 1.0);
    unsafe { set_door(door_ptr as *mut u8, u8::from(door.locked), ratio) };
    true
}

#[inline]
fn bag_as_f32(val: Option<&BagValue>) -> Option<f32> {
    match val? {
        BagValue::Float(f) if f.is_finite() => Some(*f as f32),
        BagValue::Int(i) => Some(*i as f32),
        _ => None,
    }
}

fn write_u32_safe(addr: usize, val: u32) -> bool {
    if addr < MIN_USER_ADDR || !is_writable_range(addr, 4) {
        return false;
    }
    unsafe { (addr as *mut u32).write_unaligned(val) };
    true
}

// ---- V3.2 Entity Attachment Graph & Vehicle Physics V2 Delta Tracker ----

/// Maximum allowed attachment hierarchy depth (root -> level 1 -> level 2 -> level 3 -> level 4).
pub const MAX_ATTACHMENT_DEPTH: usize = 4;

/// World-space 3D rigid transform (`position` + unit `[x, y, z, w]` quaternion).
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct EntityTransform {
    pub pos: [f32; 3],
    pub quat: [f32; 4],
}

impl Default for EntityTransform {
    fn default() -> Self {
        Self {
            pos: [0.0; 3],
            quat: [0.0, 0.0, 0.0, 1.0],
        }
    }
}

/// Hamilton quaternion multiplication `a * b` for `[x, y, z, w]` quaternions.
#[inline]
pub fn quat_mul(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let [ax, ay, az, aw] = a;
    let [bx, by, bz, bw] = b;
    quat_normalize([
        aw * bx + ax * bw + ay * bz - az * by,
        aw * by - ax * bz + ay * bw + az * bx,
        aw * bz + ax * by - ay * bx + az * bw,
        aw * bw - ax * bx - ay * by - az * bz,
    ])
}

/// Rotates a 3D vector `v` by unit quaternion `q = [x, y, z, w]`.
#[inline]
pub fn quat_rotate_vec3(q: [f32; 4], v: [f32; 3]) -> [f32; 3] {
    let [qx, qy, qz, qw] = quat_normalize(q);
    let vx = sanitize_f32(v[0]);
    let vy = sanitize_f32(v[1]);
    let vz = sanitize_f32(v[2]);

    // t = 2 * cross(q.xyz, v)
    let tx = 2.0 * (qy * vz - qz * vy);
    let ty = 2.0 * (qz * vx - qx * vz);
    let tz = 2.0 * (qx * vy - qy * vx);

    // v' = v + qw * t + cross(q.xyz, t)
    [
        vx + qw * tx + (qy * tz - qz * ty),
        vy + qw * ty + (qz * tx - qx * tz),
        vz + qw * tz + (qx * ty - qy * tx),
    ]
}

/// Composes a parent world transform with a child's local offset and local rotation.
#[inline]
pub fn compose_transform(
    parent: EntityTransform,
    local_offset: [f32; 3],
    local_quat: [f32; 4],
) -> EntityTransform {
    let p_quat = quat_normalize(parent.quat);
    let rotated_offset = quat_rotate_vec3(p_quat, local_offset);
    EntityTransform {
        pos: [
            sanitize_f32(parent.pos[0]) + rotated_offset[0],
            sanitize_f32(parent.pos[1]) + rotated_offset[1],
            sanitize_f32(parent.pos[2]) + rotated_offset[2],
        ],
        quat: quat_mul(p_quat, local_quat),
    }
}

/// Errors returned by [`AttachmentGraph::attach`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum AttachmentError {
    InvalidEntityId,
    SelfAttachment,
    CycleDetected,
    MaxDepthExceeded,
    InvalidEdge,
}

/// Client-side entity attachment hierarchy with strict cycle detection, max-depth cap
/// (`MAX_ATTACHMENT_DEPTH = 4`), orphan pruning, and multi-level world transform resolution.
#[derive(Clone, Debug, Default)]
pub struct AttachmentGraph {
    edges: HashMap<NetEntityId, EntityAttachmentEdge>,
}

impl AttachmentGraph {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.edges.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.edges.is_empty()
    }

    #[inline]
    pub fn get(&self, child: NetEntityId) -> Option<&EntityAttachmentEdge> {
        self.edges.get(&child)
    }

    /// Inserts or updates a child->parent attachment edge after validating bounds,
    /// rejecting cycles (`A -> B -> A`), and enforcing [`MAX_ATTACHMENT_DEPTH`].
    pub fn attach(&mut self, edge: EntityAttachmentEdge) -> Result<(), AttachmentError> {
        if let Err(err) = edge.validate() {
            return Err(match err {
                ActionSyncError::InvalidEntityId { .. } => AttachmentError::InvalidEntityId,
                ActionSyncError::SelfAttachment(_) => AttachmentError::SelfAttachment,
                _ => AttachmentError::InvalidEdge,
            });
        }

        // 1. Cycle check + ancestor depth of `edge.parent_net_id`.
        let mut cursor = edge.parent_net_id;
        let mut parent_depth: usize = 0;
        let mut guard: usize = 0;
        while let Some(parent_edge) = self.edges.get(&cursor) {
            if parent_edge.parent_net_id == edge.child_net_id {
                return Err(AttachmentError::CycleDetected);
            }
            parent_depth += 1;
            guard += 1;
            if guard > MAX_ATTACHMENT_DEPTH + 1 {
                return Err(AttachmentError::CycleDetected);
            }
            cursor = parent_edge.parent_net_id;
        }

        // 2. Compute maximum descendant height rooted at `edge.child_net_id`.
        let subtree_height = self.subtree_height(edge.child_net_id, 0);
        if parent_depth + 1 + subtree_height > MAX_ATTACHMENT_DEPTH {
            return Err(AttachmentError::MaxDepthExceeded);
        }

        self.edges.insert(edge.child_net_id, edge);
        Ok(())
    }

    /// Detaches a single child entity from its parent.
    pub fn detach(&mut self, child: NetEntityId) -> bool {
        self.edges.remove(&child).is_some()
    }

    /// Removes `entity` and gracefully drops any orphaned descendants whose ancestor chain
    /// depended on `entity`. Returns the number of removed edges.
    pub fn remove_entity(&mut self, entity: NetEntityId) -> usize {
        let mut to_remove = HashSet::new();
        if self.edges.contains_key(&entity) {
            to_remove.insert(entity);
        }
        for &child in self.edges.keys() {
            let mut cur = child;
            for _ in 0..=MAX_ATTACHMENT_DEPTH {
                let Some(e) = self.edges.get(&cur) else {
                    break;
                };
                if e.parent_net_id == entity {
                    to_remove.insert(child);
                    break;
                }
                cur = e.parent_net_id;
            }
        }
        let count = to_remove.len();
        for id in to_remove {
            self.edges.remove(&id);
        }
        count
    }

    /// Drops any edge whose child or any ancestor is absent from `live_entities`.
    /// Returns the number of pruned edges.
    pub fn prune_orphans(&mut self, live_entities: &HashSet<NetEntityId>) -> usize {
        let mut orphans = Vec::new();
        for &child in self.edges.keys() {
            if !live_entities.contains(&child) {
                orphans.push(child);
                continue;
            }
            let mut cur = child;
            let mut steps = 0usize;
            while let Some(edge) = self.edges.get(&cur) {
                steps += 1;
                if steps > MAX_ATTACHMENT_DEPTH || !live_entities.contains(&edge.parent_net_id) {
                    orphans.push(child);
                    break;
                }
                cur = edge.parent_net_id;
            }
        }
        let count = orphans.len();
        for id in orphans {
            self.edges.remove(&id);
        }
        count
    }

    /// Resolves the world-space [`EntityTransform`] of `entity` by composing parent transforms
    /// from the unattached root down to `entity`. Returns `None` if the root is missing
    /// (orphaned) or if a cycle/depth violation is encountered.
    pub fn resolve_world_transform(
        &self,
        entity: NetEntityId,
        base_transforms: &HashMap<NetEntityId, EntityTransform>,
    ) -> Option<EntityTransform> {
        if !self.edges.contains_key(&entity) {
            return base_transforms.get(&entity).copied();
        }

        // Collect chain from `entity` up to root (at most `MAX_ATTACHMENT_DEPTH` edges).
        let mut chain = Vec::with_capacity(MAX_ATTACHMENT_DEPTH);
        let mut visited = [NetEntityId::NONE; MAX_ATTACHMENT_DEPTH + 1];
        let mut visited_len = 0usize;
        let mut cur = entity;

        while let Some(edge) = self.edges.get(&cur) {
            if chain.len() >= MAX_ATTACHMENT_DEPTH
                || visited[..visited_len].contains(&cur)
            {
                return None;
            }
            visited[visited_len] = cur;
            visited_len += 1;
            chain.push(*edge);
            cur = edge.parent_net_id;
        }

        let mut world = *base_transforms.get(&cur)?;
        for edge in chain.iter().rev() {
            world = compose_transform(world, edge.local_offset, edge.local_quat());
        }
        Some(world)
    }

    fn subtree_height(&self, root: NetEntityId, depth: usize) -> usize {
        if depth >= MAX_ATTACHMENT_DEPTH {
            return 0;
        }
        let mut max_h = 0usize;
        for edge in self.edges.values() {
            if edge.parent_net_id == root {
                let h = 1 + self.subtree_height(edge.child_net_id, depth + 1);
                if h > max_h {
                    max_h = h;
                }
            }
        }
        max_h
    }
}

/// Diff emitted by [`VehicleStateV2Tracker::update`] so native vehicle mutations fire
/// only when a physical/visual property genuinely changes.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct VehiclePhysicsV2Delta {
    pub is_initial: bool,
    pub newly_burst_tires: u8,
    pub repaired_tires: u8,
    pub newly_broken_windows: u8,
    pub newly_opened_doors: u8,
    pub newly_closed_doors: u8,
    pub newly_detached_doors: u8,
    pub light_flags_changed: u8,
    pub siren_stage_changed: Option<u8>,
    pub roof_state_changed: Option<u8>,
    pub landing_gear_changed: Option<u8>,
    pub paint_changed: bool,
    pub dirt_changed: bool,
    pub engine_health_changed: bool,
    pub body_health_changed: bool,
    pub fuel_changed: bool,
    pub rotor_rpm_changed: bool,
}

impl VehiclePhysicsV2Delta {
    /// Returns `true` if any tracked field changed (or if this is the initial observation).
    #[inline]
    pub const fn has_any_change(&self) -> bool {
        self.is_initial
            || self.newly_burst_tires != 0
            || self.repaired_tires != 0
            || self.newly_broken_windows != 0
            || self.newly_opened_doors != 0
            || self.newly_closed_doors != 0
            || self.newly_detached_doors != 0
            || self.light_flags_changed != 0
            || self.siren_stage_changed.is_some()
            || self.roof_state_changed.is_some()
            || self.landing_gear_changed.is_some()
            || self.paint_changed
            || self.dirt_changed
            || self.engine_health_changed
            || self.body_health_changed
            || self.fuel_changed
            || self.rotor_rpm_changed
    }
}

/// Per-vehicle [`VehiclePhysicsStateV2`] delta tracker suppressing redundant native updates.
#[derive(Clone, Debug, Default)]
pub struct VehicleStateV2Tracker {
    states: HashMap<NetEntityId, VehiclePhysicsStateV2>,
}

impl VehicleStateV2Tracker {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.states.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.states.is_empty()
    }

    #[inline]
    pub fn get(&self, net_id: NetEntityId) -> Option<&VehiclePhysicsStateV2> {
        self.states.get(&net_id)
    }

    pub fn remove(&mut self, net_id: NetEntityId) -> bool {
        self.states.remove(&net_id).is_some()
    }

    pub fn clear(&mut self) {
        self.states.clear();
    }

    /// Updates tracked state for `net_id` and returns the exact [`VehiclePhysicsV2Delta`].
    pub fn update(
        &mut self,
        net_id: NetEntityId,
        next: VehiclePhysicsStateV2,
    ) -> VehiclePhysicsV2Delta {
        let Some(prev) = self.states.insert(net_id, next) else {
            return VehiclePhysicsV2Delta {
                is_initial: true,
                newly_burst_tires: next.tire_burst_mask,
                repaired_tires: 0,
                newly_broken_windows: next.broken_window_mask,
                newly_opened_doors: next.door_open_mask,
                newly_closed_doors: 0,
                newly_detached_doors: next.door_detached_mask,
                light_flags_changed: next.light_flags,
                siren_stage_changed: (next.siren_stage != 0).then_some(next.siren_stage),
                roof_state_changed: (next.roof_state != 0).then_some(next.roof_state),
                landing_gear_changed: (next.landing_gear_state != 0)
                    .then_some(next.landing_gear_state),
                paint_changed: next.paint_primary != 0
                    || next.paint_secondary != 0
                    || next.paint_pearlescent != 0,
                dirt_changed: next.dirt_level != 0,
                engine_health_changed: true,
                body_health_changed: true,
                fuel_changed: true,
                rotor_rpm_changed: next.rotor_rpm_q8 != 0,
            };
        };

        VehiclePhysicsV2Delta {
            is_initial: false,
            newly_burst_tires: next.tire_burst_mask & !prev.tire_burst_mask,
            repaired_tires: prev.tire_burst_mask & !next.tire_burst_mask,
            newly_broken_windows: next.broken_window_mask & !prev.broken_window_mask,
            newly_opened_doors: next.door_open_mask & !prev.door_open_mask,
            newly_closed_doors: prev.door_open_mask & !next.door_open_mask,
            newly_detached_doors: next.door_detached_mask & !prev.door_detached_mask,
            light_flags_changed: prev.light_flags ^ next.light_flags,
            siren_stage_changed: (next.siren_stage != prev.siren_stage)
                .then_some(next.siren_stage),
            roof_state_changed: (next.roof_state != prev.roof_state).then_some(next.roof_state),
            landing_gear_changed: (next.landing_gear_state != prev.landing_gear_state)
                .then_some(next.landing_gear_state),
            paint_changed: next.paint_primary != prev.paint_primary
                || next.paint_secondary != prev.paint_secondary
                || next.paint_pearlescent != prev.paint_pearlescent,
            dirt_changed: next.dirt_level != prev.dirt_level,
            engine_health_changed: next.engine_health_q8 != prev.engine_health_q8,
            body_health_changed: next.body_health_q8 != prev.body_health_q8,
            fuel_changed: next.fuel_q8 != prev.fuel_q8,
            rotor_rpm_changed: next.rotor_rpm_q8 != prev.rotor_rpm_q8,
        }
    }
}

/// Offset of `u32` ECS entity ID inside `CEntity` / `CVehicle` (`[rcx + 0x9C]`).
const VEH_ECS_ENTITY_ID_OFF: usize = 0x9c;
/// Offset of atomic light-state bitmask inside `CVehicleLightsComponent` (`veh_comp` slot `0x06`).
const VEH_LIGHTS_FLAGS_OFF: usize = 0x10;

/// Applies replicated vehicle headlights/highbeams/brake lights directly to RAGE9's
/// `CVehicleLightsComponent` (`veh_comp_lights_get` -> atomic bitflags `0x100`/`0x800`/`0x1000`
/// at `[comp + 0x10]`), with full pointer/readable/writable safety guards and graceful fallback.
///
/// # Safety
/// Must run on the main script tick thread with a valid live `veh_ptr`.
pub unsafe fn apply_vehicle_lights_comp(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    veh_ptr: usize,
    light_flags: u16,
) -> bool {
    let Some(rva) = cv.veh_comp_lights_get else {
        return false;
    };
    if !is_plausible_user_ptr(base)
        || !is_plausible_user_ptr(veh_ptr)
        || (veh_ptr & 0x07) != 0
        || !crate::discovery::is_readable_range(veh_ptr + VEH_ECS_ENTITY_ID_OFF, 4)
    {
        return false;
    }
    let entity_id = unsafe { ((veh_ptr + VEH_ECS_ENTITY_ID_OFF) as *const u32).read_unaligned() };
    if entity_id == 0 {
        return false;
    }
    type GetLightsCompFn = unsafe extern "C" fn(u32) -> *mut u8;
    let get_comp: GetLightsCompFn = unsafe { std::mem::transmute(base + rva) };
    let comp_ptr = untag_ptr(unsafe { get_comp(entity_id) } as u64);
    if !is_plausible_user_ptr(comp_ptr)
        || !crate::discovery::is_writable_range(comp_ptr + VEH_LIGHTS_FLAGS_OFF, 4)
    {
        return false;
    }
    let flags_ptr = (comp_ptr + VEH_LIGHTS_FLAGS_OFF) as *const std::sync::atomic::AtomicU32;
    let flags = unsafe { &*flags_ptr };
    if (light_flags & vehicle_flags::HEADLIGHTS) != 0 {
        flags.fetch_or(0x100, std::sync::atomic::Ordering::AcqRel);
    } else {
        flags.fetch_and(!0x100, std::sync::atomic::Ordering::AcqRel);
    }
    if (light_flags & vehicle_flags::HIGHBEAMS) != 0 {
        flags.fetch_or(0x800, std::sync::atomic::Ordering::AcqRel);
    } else {
        flags.fetch_and(!0x800, std::sync::atomic::Ordering::AcqRel);
    }
    if (light_flags & vehicle_flags::BRAKE_LIGHTS) != 0 {
        flags.fetch_or(0x1000, std::sync::atomic::Ordering::AcqRel);
    } else {
        flags.fetch_and(!0x1000, std::sync::atomic::Ordering::AcqRel);
    }
    true
}

/// Applies replicated vehicle emergency siren state via PE-verified `veh_set_siren_active`
/// (`fn(u32 entity_id, u8 active)`), with full null/bounds/alignment guards and graceful fallback.
///
/// # Safety
/// Must run on the main script tick thread with a valid live `veh_ptr`.
pub unsafe fn apply_vehicle_siren_active(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    veh_ptr: usize,
    active: bool,
) -> bool {
    let Some(rva) = cv.veh_set_siren_active else {
        return false;
    };
    if !is_plausible_user_ptr(base)
        || !is_plausible_user_ptr(veh_ptr)
        || (veh_ptr & 0x07) != 0
        || !crate::discovery::is_readable_range(veh_ptr + VEH_ECS_ENTITY_ID_OFF, 4)
    {
        return false;
    }
    let entity_id = unsafe { ((veh_ptr + VEH_ECS_ENTITY_ID_OFF) as *const u32).read_unaligned() };
    if entity_id == 0 {
        return false;
    }
    type SetSirenActiveFn = unsafe extern "C" fn(u32, u8);
    let f: SetSirenActiveFn = unsafe { std::mem::transmute(base + rva) };
    unsafe { f(entity_id, u8::from(active)) };
    true
}

/// Opens or shuts a vehicle door (`door_id` in `0..=7`) via PE-verified `veh_set_door_open` /
/// `veh_set_door_shut` with full pointer/bounds/alignment guards and graceful fallback.
///
/// # Safety
/// Must run on the main script tick thread with a valid live `veh_ptr`.
pub unsafe fn apply_vehicle_door_state(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    veh_ptr: usize,
    door_id: u8,
    open: bool,
    instant: bool,
) -> bool {
    if door_id > 7
        || !is_plausible_user_ptr(base)
        || !is_plausible_user_ptr(veh_ptr)
        || (veh_ptr & 0x07) != 0
        || !crate::discovery::is_readable_range(veh_ptr + VEH_ECS_ENTITY_ID_OFF, 4)
    {
        return false;
    }
    if open {
        let Some(rva) = cv.veh_set_door_open else {
            return false;
        };
        type SetDoorOpenFn = unsafe extern "C" fn(*mut u8, i32, u8, u8);
        let f: SetDoorOpenFn = unsafe { std::mem::transmute(base + rva) };
        unsafe { f(veh_ptr as *mut u8, i32::from(door_id), 0, u8::from(instant)) };
        true
    } else {
        let Some(rva) = cv.veh_set_door_shut else {
            return false;
        };
        type SetDoorShutFn = unsafe extern "C" fn(*mut u8, i32, u8);
        let f: SetDoorShutFn = unsafe { std::mem::transmute(base + rva) };
        unsafe { f(veh_ptr as *mut u8, i32::from(door_id), u8::from(instant)) };
        true
    }
}

/// Bursts a vehicle tire (`wheel_id` in `0..=7`) via PE-verified `veh_set_tyre_burst` with full
/// pointer/bounds/alignment guards and graceful fallback when absent.
///
/// # Safety
/// Must run on the main script tick thread with a valid live `veh_ptr`.
pub unsafe fn apply_vehicle_tyre_burst(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    veh_ptr: usize,
    wheel_id: u8,
    on_rim: bool,
    burst: bool,
) -> bool {
    let Some(rva) = cv.veh_set_tyre_burst else {
        return false;
    };
    if wheel_id > 7
        || !is_plausible_user_ptr(base)
        || !is_plausible_user_ptr(veh_ptr)
        || (veh_ptr & 0x07) != 0
        || !crate::discovery::is_readable_range(veh_ptr + VEH_ECS_ENTITY_ID_OFF, 4)
    {
        return false;
    }
    type SetTyreBurstFn = unsafe extern "C" fn(*mut u8, i32, u8, u8, u32, u32);
    let f: SetTyreBurstFn = unsafe { std::mem::transmute(base + rva) };
    unsafe {
        f(
            veh_ptr as *mut u8,
            i32::from(wheel_id),
            u8::from(on_rim),
            u8::from(burst),
            0,
            0,
        );
    }
    true
}

/// Rolls a vehicle window up or down (`window_id` in `0..=7`) via PE-verified
/// `veh_set_window_state` with full pointer/bounds/alignment guards and graceful fallback.
///
/// # Safety
/// Must run on the main script tick thread with a valid live `veh_ptr`.
pub unsafe fn apply_vehicle_window_state(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    veh_ptr: usize,
    window_id: u8,
    roll_down: bool,
    instant: bool,
) -> bool {
    let Some(rva) = cv.veh_set_window_state else {
        return false;
    };
    if window_id > 7
        || !is_plausible_user_ptr(base)
        || !is_plausible_user_ptr(veh_ptr)
        || (veh_ptr & 0x07) != 0
        || !crate::discovery::is_readable_range(veh_ptr + VEH_ECS_ENTITY_ID_OFF, 4)
    {
        return false;
    }
    type SetWindowStateFn = unsafe extern "C" fn(*mut u8, u8, i32, u8);
    let f: SetWindowStateFn = unsafe { std::mem::transmute(base + rva) };
    unsafe {
        f(
            veh_ptr as *mut u8,
            u8::from(roll_down),
            i32::from(window_id),
            u8::from(instant),
        );
    }
    true
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    fn wsync_02_destroying_local_vehicle_forgets_its_pointer() {
        let mut local = Some(0x1000usize);
        forget_if_same(&mut local, 0x2000);
        assert_eq!(local, Some(0x1000));
        forget_if_same(&mut local, 0x1000);
        assert_eq!(local, None);
    }

    #[test]
    fn wsync_06_door_map_and_spawn_cooldowns_stay_bounded() {
        let door = |door_hash: u32| DoorState {
            door_hash,
            locked: false,
            open_ratio: 0.0,
        };
        let mut applied = HashMap::new();
        for hash in 1..=4u32 {
            record_applied_door(&mut applied, door(hash), 2);
        }
        assert_eq!(applied.len(), 2);
        // An update to a tracked door is still kept at the cap.
        record_applied_door(&mut applied, door(1), 2);
        assert_eq!(applied.len(), 2);

        let now = Instant::now();
        let live_id = NetEntityId(1);
        let gone_id = NetEntityId(2);
        let mut cooldowns = HashMap::new();
        cooldowns.insert(live_id, now + Duration::from_secs(5));
        cooldowns.insert(gone_id, now + Duration::from_secs(5));
        let live: HashSet<NetEntityId> = [live_id].into_iter().collect();
        prune_spawn_cooldowns(&mut cooldowns, &live, now);
        assert!(cooldowns.contains_key(&live_id));
        assert!(!cooldowns.contains_key(&gone_id));
        prune_spawn_cooldowns(&mut cooldowns, &live, now + Duration::from_secs(6));
        assert!(cooldowns.is_empty());
    }

    #[test]
    fn p0_03_host_creation_param_and_matrix_abi_sizes_and_alignment() {
        assert_eq!(std::mem::size_of::<PedCreationParamsBuf>(), 0x170);
        assert_eq!(std::mem::align_of::<PedCreationParamsBuf>(), 16);
        assert_eq!(std::mem::size_of::<VehCreationParamsBuf>(), 0x740);
        assert_eq!(std::mem::align_of::<VehCreationParamsBuf>(), 16);
        assert_eq!(std::mem::size_of::<Mat34V>(), 0x40);
        assert_eq!(std::mem::align_of::<Mat34V>(), 16);
        assert_eq!(std::mem::size_of::<SectorMat34V>(), 0x40);
        assert_eq!(std::mem::align_of::<SectorMat34V>(), 16);
        assert_eq!(std::mem::size_of::<Vec4Aligned>(), 0x10);
        assert_eq!(std::mem::align_of::<Vec4Aligned>(), 16);
    }

    #[test]
    fn v32_vehicle_helpers_resolve_and_guard_null_or_oob_gracefully() {
        let mut map = HashMap::new();
        map.insert("veh_set_door_shut".to_owned(), 0x04a9_da10);
        map.insert("veh_set_tyre_burst".to_owned(), 0x04aa_1570);
        map.insert("veh_set_window_state".to_owned(), 0x05aa_c780);
        map.insert("veh_comp_lights_get".to_owned(), 0x04da_0df0);
        map.insert("veh_comp_siren_get".to_owned(), 0x04ec_2d10);
        map.insert("veh_set_light_flags_by_handle".to_owned(), 0x04aa_5710);
        map.insert("veh_set_siren_active".to_owned(), 0x04aa_56d0);
        let cv = ResolvedCombatVehicleSync::from_symbol_map(&map);
        assert_eq!(cv.veh_set_door_shut, Some(0x04a9_da10));
        assert_eq!(cv.veh_set_tyre_burst, Some(0x04aa_1570));
        assert_eq!(cv.veh_set_window_state, Some(0x05aa_c780));
        assert_eq!(cv.veh_comp_lights_get, Some(0x04da_0df0));
        assert_eq!(cv.veh_comp_siren_get, Some(0x04ec_2d10));
        assert_eq!(cv.veh_set_light_flags_by_handle, Some(0x04aa_5710));
        assert_eq!(cv.veh_set_siren_active, Some(0x04aa_56d0));
        assert_eq!(cv.resolved_count(), 7);

        // Null base, null veh_ptr, unaligned ptr, and OOB door/wheel/window indices must all
        // gracefully return `false` without dereferencing invalid memory.
        let empty = ResolvedCombatVehicleSync::default();
        unsafe {
            assert!(!apply_vehicle_lights_comp(0, &cv, 0, vehicle_flags::HEADLIGHTS));
            assert!(!apply_vehicle_lights_comp(0x1000_0000, &empty, 0x2000_0000, 0xFF));
            assert!(!apply_vehicle_siren_active(0, &cv, 0, true));
            assert!(!apply_vehicle_siren_active(0x1000_0000, &cv, 0x2000_0003, true));
            assert!(!apply_vehicle_door_state(0x1000_0000, &cv, 0x2000_0000, 9, false, true));
            assert!(!apply_vehicle_tyre_burst(0x1000_0000, &cv, 0x2000_0000, 9, true, true));
            assert!(!apply_vehicle_window_state(0x1000_0000, &cv, 0x2000_0000, 9, true, true));
        }
    }

    #[test]
    fn v3_local_swap_preload_bypass_injects_var12_zeroes_req_and_skips_sync_flush() {
        assert!(var12_needs_random_outfit(&[0u8; 12]));
        assert!(!var12_needs_random_outfit(&[
            0x78, 0x56, 0x34, 0x12, 0, 0, 0, 0, 0x14, 0, 1, 0xff
        ]));

        let expected_var12 = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x14, 0x00, 0x01, 0xff];
        let mut out_req = PedModelRequestBuf([0xAAu8; 0x18]);
        let mut target_var12 = [0xBBu8; 12];

        // 1. Disarmed: callback must pass through without touching memory or skip_call.
        let mut regs = americasm_hook::HookRegs {
            rcx: (&mut out_req as *mut PedModelRequestBuf) as u64,
            rdx: 0x0000_1234,
            r8: target_var12.as_mut_ptr() as u64,
            ..Default::default()
        };
        on_create_player_sync_req_before(&mut regs as *mut _, 0);
        assert_eq!(regs.skip_call, 0);
        assert_eq!(out_req.0, [0xAAu8; 0x18]);
        assert_eq!(target_var12, [0xBBu8; 12]);

        // 2. Armed with mismatched fw_model_id: must NOT bypass.
        let guard = LocalSwapPreloadGuard::arm(0x0000_5678, expected_var12);
        on_create_player_sync_req_before(&mut regs as *mut _, 0);
        assert_eq!(regs.skip_call, 0);
        assert!(!guard.was_bypassed());
        drop(guard);

        // 3. Armed with matching fw_model_id: zeroes out_req, copies var12, sets rax=rcx & skip_call=1.
        let guard = LocalSwapPreloadGuard::arm(0x0000_1234, expected_var12);
        on_create_player_sync_req_before(&mut regs as *mut _, 0);
        assert_eq!(regs.skip_call, 1);
        assert_eq!(regs.rax, regs.rcx);
        assert_eq!(out_req.0, [0u8; 0x18]);
        assert_eq!(target_var12, expected_var12);
        assert!(guard.was_bypassed());
        drop(guard);

        // 4. Dropped RAII guard disarms cleanly.
        assert!(!LOCAL_SWAP_PRELOAD_ARMED.load(Ordering::Acquire));
        let mut regs2 = americasm_hook::HookRegs {
            rcx: (&mut out_req as *mut PedModelRequestBuf) as u64,
            rdx: 0x0000_1234,
            r8: target_var12.as_mut_ptr() as u64,
            ..Default::default()
        };
        on_create_player_sync_req_before(&mut regs2 as *mut _, 0);
        assert_eq!(regs2.skip_call, 0);

        // 5. Invalid low pointers must never dereference or bypass even when armed.
        let guard = LocalSwapPreloadGuard::arm(0x0000_1234, expected_var12);
        let mut bad_regs = americasm_hook::HookRegs {
            rcx: 0x100,
            rdx: 0x0000_1234,
            r8: 0x200,
            ..Default::default()
        };
        on_create_player_sync_req_before(&mut bad_regs as *mut _, 0);
        assert_eq!(bad_regs.skip_call, 0);
        assert!(!guard.was_bypassed());
        drop(guard);

        // 6. Both new signatures resolve via `ResolvedExtendedSync::from_symbol_map`.
        let mut sym_map = HashMap::new();
        sym_map.insert("world_create_player_sync_req_site".to_owned(), 0x0267_399c);
        sym_map.insert("ped_gen_random_variation".to_owned(), 0x0075_f0e0);
        let ext = ResolvedExtendedSync::from_symbol_map(&sym_map);
        assert_eq!(ext.world_create_player_sync_req_site, Some(0x0267_399c));
        assert_eq!(ext.ped_gen_random_variation, Some(0x0075_f0e0));
    }

    #[test]
    fn audit_vehicle_interp_dead_reckoning_recovery_has_zero_backward_snap() {
        let t0 = Instant::now();
        let mut buf = VehicleInterpBuffer::new([0.0, 0.0, 0.0, 1.0]);
        // Car driving at 30 m/s along +X.
        buf.push(t0, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0], [30.0, 0.0, 0.0], [0.0; 3], 0.0);
        buf.push(
            t0 + Duration::from_millis(40),
            [1.2, 0.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
            [30.0, 0.0, 0.0],
            [0.0; 3],
            0.0,
        );

        // Network stalls for 240 ms; sample enters bounded dead-reckoning past t0 + 40 ms.
        let dr = buf
            .sample(t0 + Duration::from_millis(280))
            .expect("dead reckon sample");
        assert!(dr.dead_reckoned);
        assert!(dr.pos[0] > 4.0, "dr.pos={:?}", dr.pos);

        // Next snapshot arrives showing the driver braked hard (only at x = 2.0 m).
        buf.push(
            t0 + Duration::from_millis(296),
            [2.0, 0.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
            [0.0, 0.0, 0.0],
            [0.0; 3],
            0.0,
        );
        let recovered = buf
            .sample(t0 + Duration::from_millis(296))
            .expect("post-stall sample");
        assert!(!recovered.dead_reckoned);
        // Smooth recovery: single 16 ms frame step must NOT snap backward > 0.6 m!
        let step_back = (dr.pos[0] - recovered.pos[0]).abs();
        assert!(
            step_back < 0.6,
            "backward snap after dead-reckoning must be smoothed (dr={}, rec={}, step={})",
            dr.pos[0],
            recovered.pos[0],
            step_back
        );
    }

    #[test]
    fn audit_vehicle_interp_reset_to_prevents_driver_exit_snapback() {
        let t0 = Instant::now();
        let mut buf = VehicleInterpBuffer::new([0.0, 0.0, 0.0, 1.0]);
        buf.push(t0, [10.0, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0], [20.0, 0.0, 0.0], [0.0; 3], 0.0);
        buf.push(
            t0 + Duration::from_millis(50),
            [11.0, 0.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
            [20.0, 0.0, 0.0],
            [0.0; 3],
            0.0,
        );

        // Driver parks at x = 15.0 m and exits -> reset_to live engine pose.
        let t_exit = t0 + Duration::from_millis(120);
        buf.reset_to(
            t_exit,
            [15.0, 0.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
            [0.0; 3],
            [0.0; 3],
            0.0,
        );
        let pose = buf.sample(t_exit).expect("sample after reset");
        assert_eq!(pose.pos, [15.0, 0.0, 0.0]);
        assert!(!pose.dead_reckoned);
    }

    #[test]
    fn audit_ambient_sweep_protects_promoted_and_recently_exited_vehicles() {
        let t0 = Instant::now();
        let veh_ptr = 0x1000_0000usize;
        // Recently promoted car must never be swept when pop_owner flips to false.
        assert!(!should_sweep_ambient_vehicle(
            veh_ptr,
            None,
            None,
            false,
            true,
            100.0,
            t0,
        ));
        // Recently exited local car must be protected for 5 seconds.
        assert!(!should_sweep_ambient_vehicle(
            veh_ptr,
            None,
            Some((veh_ptr, t0)),
            false,
            false,
            100.0,
            t0 + Duration::from_secs(3),
        ));
        // After 5 s grace expires, untracked local ambient car can be swept.
        assert!(should_sweep_ambient_vehicle(
            veh_ptr,
            None,
            Some((veh_ptr, t0)),
            false,
            false,
            100.0,
            t0 + Duration::from_secs(6),
        ));
    }
}
