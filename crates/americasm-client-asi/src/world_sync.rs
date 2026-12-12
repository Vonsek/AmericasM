//! Standalone AOB-resolved world synchronization for `americasm.asi`:
//! - Remote player ped lifecycle (`CreatePed`, `PostCreate`, valid handle/vtable guard,
//!   ground-Z preservation, fast `r9b = 0` step, idle-skip + distance cadence, clean despawn)
//! - Remote vehicle 6-DOF lifecycle (`CreateVehicle`, `PostCreateFinalize`, `QueueAdd`,
//!   `CVehicle::SetMatrix` / `SetPosition`, clean despawn)
//! - Server-authoritative clock & weather sync (`CClock::SetTime`, `g_ClockScriptPaused`,
//!   `CWeather::FindIndex` / `ForceNow` / `SetOverTime`, clean release on disconnect)

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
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
        std::ptr::write_bytes(
            out_req as *mut u8,
            0,
            std::mem::size_of::<PedModelRequestBuf>(),
        );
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
/// Seat-change state in the ped vehicle component (`-1` = none in progress).
pub const PED_VEHICLE_SEAT_STATE_OFF: usize = 0x910;
/// Smallest ped vehicle component the seat code touches (the engine's is `0xB30`).
const PED_VEHICLE_COMP_MIN_SIZE: usize = 0x980;
/// Flags the game passes to `SetPedOutOfVehicle` for an instant warp-out: bit 34 makes the
/// engine finish the exit inside the call instead of queueing it for a later frame.
pub const PED_LEAVE_VEHICLE_INSTANT_FLAGS: u64 = 0x4_0004_0038;
pub const MAX_VEHICLE_SEAT_IDX: i8 = 15;
pub const PLAYER_SPRINT_SPEED_MPS: f32 = 4.6;
/// Equip-slot block inside the ped's weapon manager: the engine's own equip request reads the
/// held weapon from here (2026-12-10 weapon RE).
const WEAPON_MANAGER_SLOTS_OFF: usize = 5136;
/// `EquipReq.flags` that draw a given item into hand slot 0: instant attach and start the
/// use-weapon task. The slot is `flags >> 7`; the engine's own `0xD0` targets slot 1, which the
/// attach refuses for a given item, so the gun stayed in the holster (2026-12-10 weapon RE).
const EQUIP_FLAGS_DRAW: u8 = 0x50;
/// Equip slots: `slots + 120` the slot-entry array, `slots + 136` one index byte per slot
/// (`0xFF` = empty); a slot entry holds its item hash at `+0x28`. Slots 0 and 1 are the hands.
const EQUIP_SLOT_ENTRIES_OFF: usize = 120;
const EQUIP_SLOT_INDEX_OFF: usize = 136;
const EQUIP_SLOT_ENTRY_ITEM_OFF: usize = 0x28;
const EQUIP_HAND_SLOTS: [usize; 2] = [0, 1];
/// `EquipReq.flags`: put away what the ped holds.
const EQUIP_FLAGS_HOLSTER: u8 = 0x08;
/// Health-pool set (`ped_health_pools_get`): sum of the pools' capacities, the ped's full health.
const HEALTH_POOLS_MAX_OFF: usize = 56;
/// Health-pool set: the pools' current total, the ped's health.
const HEALTH_POOLS_CUR_OFF: usize = 64;
/// Full health on the server's scale.
pub const SERVER_HEALTH_FULL: f32 = 100.0;
/// Highest seat the local player is moved to when another player holds its seat.
pub const LOCAL_SEAT_YIELD_MAX_SEAT: i8 = 7;
/// Talking face (2026-12-10 lip-sync RE): the engine's `MoodTalking` facial mood, held with an
/// owner tag so the engine's per-frame ambient mood cannot replace it while a player talks.
const MOOD_TALKING: u32 = 0x686A_B158;
const VOICE_FACE_TAG: u32 = 0x227C_25E6;
/// Above ambient (1-5) and aiming (14-19), below combat anger, injury and death.
const VOICE_FACE_PRIORITY: i32 = 20;
/// How often a talking face is requested again; the owner tag holds it in between.
pub const VOICE_FACE_REFRESH: Duration = Duration::from_millis(100);
/// Facial requests component: flags, bit `0x04` = face animation on.
const FACIAL_REQ_FLAGS_OFF: usize = 0x588;
const FACIAL_REQ_ENABLED_BIT: u8 = 0x04;
/// Armor: six pieces in the block at `ped_comp_armor_get(handle) + 0x20`, `0x18` apart
/// (2026-12-10 weapon RE, plain floats).
const ARMOR_BLOCK_OFF: usize = 0x20;
const ARMOR_PIECES: usize = 6;
const ARMOR_PIECE_STRIDE: usize = 0x18;
const ARMOR_CUR_OFF: usize = 0x188;
const ARMOR_MAX_OFF: usize = 0x18C;
const ARMOR_ITEM_OFF: usize = 0x198;
/// A relayed shot's copy stops this far before the local player, so it cannot hit us here: the
/// server applies the real damage.
pub const COSMETIC_SHOT_LOCAL_CLEARANCE_M: f32 = 1.5;
/// `weapon_fire`'s parameter block.
const FIRE_PARAMS_LEN: usize = 0x110;
/// The local player's full health. The player's stat callback applies a 0.65 factor to the
/// health pools that puts all 65 points in pool 1 (x2.6) and none in pools 2 and 3, so the dead
/// line is the full health and any damage killed (a car brushing past). Every pool back at x1
/// gives 100, dead line 80 (2026-12-10 weapon RE follow-up 6).
pub const PLAYER_FULL_HEALTH: f32 = 100.0;
/// A ped's health pool ids, bottom to top: the top one is the health above the dead line.
const HEALTH_POOL_IDS: [u32; 3] = [1, 2, 3];
/// `PoolSet` field that, when non-zero, makes a multiplier change touch a linked object too.
const HEALTH_POOLS_LINK_OFF: usize = 48;
/// A shot hits a ped only this far above or below its position (pelvis), as on the server
/// (`lag_comp::PED_CAPSULE_VERTICAL_TOLERANCE_M`): a claimed hit higher up is refused there.
pub const SHOT_HIT_VERTICAL_TOLERANCE_M: f32 = 0.95;
/// Health above the dead line at or below which the band counts as gone.
const HEALTH_BAND_ZERO_M: f32 = 0.5;
/// Offset of the inventory getter call (`E8 rel32`) in `ped_ensure_inventory_component`.
const INVENTORY_ENSURE_GETTER_CALL_OFF: usize = 18;
/// A `/veh` car's spot is under a roof or inside a building when the topmost surface there is
/// this far above the player's feet (a kerb or a ramp is not).
pub const OWN_VEH_ROOF_MARGIN_M: f32 = 1.8;
/// ... or this far below them (a drop).
pub const OWN_VEH_DROP_MARGIN_M: f32 = 2.5;
/// How far from the player the other spots are tried (the server's distance).
pub const OWN_VEH_SPOT_DIST_M: f32 = 4.8;
/// A standing ped's position is about this far above the ground under it.
const PED_ROOT_ABOVE_GROUND_M: f32 = 1.0;
/// Height above the ground a moved car is put at (the engine settles it).
const OWN_VEH_SPAWN_CLEARANCE_M: f32 = 0.6;
/// How long after the server announces our car we look for it, and keep trying to seat us.
const OWN_VEH_PLACE_TIMEOUT: Duration = Duration::from_secs(15);
const OWN_VEH_SEAT_RETRY: Duration = Duration::from_millis(300);
const OWN_VEH_SEAT_MAX_TRIES: u8 = 12;
/// A car the server put within this of the announced spot is ours.
const OWN_VEH_MATCH_RADIUS_M: f32 = 2.5;
/// Rounds put in an avatar's clip before each relayed shot (the engine caps it at the clip size).
const REMOTE_SHOT_CLIP_TOPUP: i32 = 9999;
/// Seat occupants in the vehicle seat component (`veh_comp_seats_get`): one `u32` per seat holding
/// the occupant's pool index (low 17 bits) and its handle generation above it, without the 5
/// entity-type bits a handle has; `0x1_FFFF` when empty. Matched live against 138 peds, e.g. ped
/// `0x0086_009A` sits in a driver's seat as `0x4_009A`.
const VEH_SEAT_OCCUPANTS_OFF: usize = 0x84;
/// The driver's seat index (`i8`) in the same seat component (`veh_get_driver_seat_index` reads it,
/// rva 0x96C700; RE follow-up 11). The list index is not the seat: a Karin Sultan's driver is 2.
const VEH_SEAT_DRIVER_IDX_OFF: usize = 0x40;
const VEH_SEAT_COUNT: usize = 16;
/// Pool index bits of an entity handle; all ones means no entity.
const HANDLE_INDEX_MASK: u32 = 0x1_FFFF;
/// First generation bit of an entity handle (above the index and the 5 type bits).
const HANDLE_GENERATION_SHIFT: u32 = 22;
const MODEL_INFO_TYPE_OFF: usize = 0x99;
const MODEL_TYPE_MASK: u8 = 0x07;
const MODEL_TYPE_VEHICLE: u8 = 5;
const MODEL_TYPE_PED: u8 = 6;
const MODEL_REQ_TIMEOUT: Duration = Duration::from_secs(10);
const SPAWN_FAIL_COOLDOWN: Duration = Duration::from_secs(1);
/// A remote vehicle the engine deletes within this long of creating it...
const VEH_EARLY_EVICT_WINDOW: Duration = Duration::from_secs(15);
/// ...is re-created only after this wait.
const VEH_EARLY_EVICT_COOLDOWN: Duration = Duration::from_secs(8);
/// Remote vehicles are created within this distance of the local player...
const VEH_STREAM_IN_RADIUS_M: f32 = 350.0;
/// ...and removed again beyond this one (hysteresis, so edge cars do not flicker).
const VEH_STREAM_OUT_RADIUS_M: f32 = 400.0;
/// A server car nobody drives (a parked car, or one a population owner shared) is created only
/// this close, and removed beyond the second radius. A population owner shares up to 12 parked
/// cars per 160 m, so at 350 m a player who crossed the map held 88 of them, every one posed
/// each frame (12:59Z, 16 fps); the game streams its own parked cars past this anyway.
const IDLE_VEH_STREAM_IN_RADIUS_M: f32 = 220.0;
const IDLE_VEH_STREAM_OUT_RADIUS_M: f32 = 260.0;
/// A local car is bound to a server car only this close to the server's spot. A shared car is
/// listed where it stood (0 m away); a car of the same model merely passing by is not it.
const ADOPT_MATCH_RADIUS_M: f32 = 2.0;
/// A street car is shared only once it stood this still across two sweeps (1 s apart): a car
/// shared while rolling would be held where it was listed, a wall in the lane that the traffic
/// behind stops at.
const PROMOTE_STILL_M: f32 = 0.3;

/// A server car nobody drives or sits in, standing still: a parked or shared car.
pub fn is_idle_server_vehicle(st: &VehicleState) -> bool {
    st.owner == PlayerId::NONE
        && st.seat_occupants.is_empty()
        && st.vel.iter().map(|v| v * v).sum::<f32>() < 0.25
}

/// Whether a local street car stood still since the last sweep (`prev` = its spot then).
pub fn ambient_car_stood_still(prev: Option<[f32; 3]>, pos: [f32; 3]) -> bool {
    prev.is_some_and(|p| dist_sq_3d(p, pos) <= PROMOTE_STILL_M * PROMOTE_STILL_M)
}
/// A server car this player owns, of the model it drives and this close to it, is the car it
/// drives (the server made it from this client's state; its id may not be known here yet).
pub const OWN_VEH_BIND_RADIUS_M: f32 = 10.0;

fn dist_sq_2d(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    dx * dx + dy * dy
}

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
    /// Hat and glasses slot indices (1-based within the gender's hats / glasses, 0 = none).
    pub hat: u16,
    pub glasses: u16,
    /// Undershirt choice (1-based within the gender's undershirts, 0 = plain T-shirt).
    pub undershirt: u16,
    pub hair_item_hash: u32,
    pub hair_color_item_hash: u32,
    pub beard_item_hash: u32,
    pub eyebrows_item_hash: u32,
    pub top_item_hash: u32,
    pub pants_item_hash: u32,
    pub shoes_item_hash: u32,
    pub accessory_item_hash: u32,
    pub hat_item_hash: u32,
    pub glasses_item_hash: u32,
    pub undershirt_item_hash: u32,
    pub body_chest: Option<f32>,
    pub body_belly: Option<f32>,
    pub body_muscle: Option<f32>,
    pub body_hip: Option<f32>,
    pub body_shoulder: Option<f32>,
    /// A game character's outfit hash (see `CharacterAppearance::outfit`), 0 = its default.
    pub outfit: u32,
}

/// Converts a [`ParsedAppearance`] (from Character Creator preview or synced `character:appearance`
/// state bag JSON) into a deterministic [`crate::metaped_wardrobe::WardrobeRequest`] with exact
/// 32-bit RAGE9 wardrobe hashes and optional body-shape sliders.
pub fn parsed_appearance_to_wardrobe_request(
    app: &ParsedAppearance,
) -> crate::metaped_wardrobe::WardrobeRequest {
    use crate::metaped_wardrobe::{
        AccessoryGroup, BodyShapeSliders, WardrobeRequest, WardrobeSlot, item_at_group_and_gender,
        item_at_slot_and_gender, model_gender,
    };
    let gender = model_gender(app.ped_model);
    // A game character (any model but the Creator's player bodies) keeps its own pieces in every
    // slot the player left at 0, instead of getting the player body's default item there.
    let npc = app.ped_model != 0 && !crate::metaped_wardrobe::is_player_base_model(app.ped_model);
    let resolve_group = |explicit: u32, idx: u16, group: AccessoryGroup| -> u32 {
        if explicit != 0 {
            explicit
        } else if idx > 0 {
            item_at_group_and_gender(group, gender, usize::from(idx) - 1).map_or(0, |it| it.hash)
        } else {
            0
        }
    };
    let resolve_slot = |explicit: u32, idx: u16, slot: WardrobeSlot| -> u32 {
        if explicit != 0 {
            explicit
        } else if idx > 0 {
            item_at_slot_and_gender(slot, gender, usize::from(idx) - 1).map_or(0, |it| it.hash)
        } else if npc {
            0
        } else {
            crate::metaped_wardrobe::default_item_for(slot, gender)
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
        resolve_group(app.hat_item_hash, app.hat, AccessoryGroup::Hat),
        resolve_group(app.glasses_item_hash, app.glasses, AccessoryGroup::Glasses),
    ];
    let mut items: Vec<u32> = hashes.into_iter().filter(|&h| h != 0).collect();
    crate::metaped_wardrobe::pair_beard_color(&mut items, hashes[2], hashes[1]);
    // One top at a time, with a T-shirt under open or cropped tops.
    let under_choice = if app.undershirt_item_hash != 0 {
        app.undershirt_item_hash
    } else {
        crate::metaped_wardrobe::undershirt_at(gender, app.undershirt)
    };
    let (under, remove_items) = if npc && hashes[4] == 0 {
        // The character's own top stays, with whatever it wears under it.
        (None, Vec::new())
    } else {
        crate::metaped_wardrobe::top_layering_with(hashes[4], under_choice, gender)
    };
    if let Some(under) = under
        && !items.contains(&under)
    {
        let at = items
            .iter()
            .position(|&h| h == hashes[4])
            .unwrap_or(items.len());
        items.insert(at, under);
    }
    let mut remove_categories: Vec<u32> = Vec::new();
    // The preset's own outer layers (jackets, the female base's armour vest) always come off; on
    // a game character only once the player picks a top, which would show under its jacket.
    if !npc || hashes[4] != 0 {
        remove_categories.extend(crate::metaped_wardrobe::BASE_OUTFIT_LAYER_CATEGORIES);
    }
    // Take every accessory off first (random NPC hats, sunglasses, gloves and chains, and the one
    // worn before), then put the chosen one on. Without this a hat stayed on when the player
    // picked glasses next. Repasses keep the category that holds the chosen item. A game
    // character keeps its own accessories until the player picks one.
    if !npc || hashes[7..].iter().any(|&h| h != 0) {
        remove_categories.extend(crate::metaped_wardrobe::plain_starter_strip_categories());
    }
    // A game character's own pieces in the region of each chosen piece come off, so a chosen top
    // is not hidden under its hoodie or harness. Peds with no body under their clothes keep them
    // (the wardrobe job's body-layer guard).
    if npc {
        let (top, pants, shoes) = (hashes[4] != 0, hashes[5] != 0, hashes[6] != 0);
        if top {
            remove_categories.extend(crate::metaped_wardrobe::npc_upper_categories());
        }
        if pants {
            remove_categories.extend(crate::metaped_wardrobe::npc_lower_categories());
        }
        if top && pants {
            remove_categories.extend(crate::metaped_wardrobe::npc_full_body_categories());
        }
        if shoes {
            remove_categories.extend(crate::metaped_wardrobe::npc_feet_categories());
        }
    }
    // No beard chosen: take off one picked earlier in the Creator, with its colour (a game
    // character keeps its own).
    if hashes[2] == 0 && !npc {
        remove_categories.extend([
            crate::metaped_wardrobe::CAT_BEARD,
            crate::metaped_wardrobe::CAT_BEARDCOLOR,
        ]);
    }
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
        remove_items,
        remove_categories,
        body_shape: BodyShapeSliders {
            chest,
            belly,
            muscle,
            hip: app.body_hip,
            shoulder: app.body_shoulder,
        },
        player_head: crate::metaped_wardrobe::is_player_base_model(app.ped_model),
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
    if let Some(v) = extract_json_u64(trimmed, "hat") {
        out.hat = v.min(u64::from(u16::MAX)) as u16;
    }
    if let Some(v) = extract_json_u64(trimmed, "glasses") {
        out.glasses = v.min(u64::from(u16::MAX)) as u16;
    }
    if let Some(v) = extract_json_u64(trimmed, "under") {
        out.undershirt = v.min(u64::from(u16::MAX)) as u16;
    }
    if let Some(v) = extract_json_u64(trimmed, "outfit") {
        out.outfit = u32::try_from(v).unwrap_or(0);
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
        0x9925_c067 | 0x973d_e809 | 0xf9ad_1a06 | 0x05cb_9f45 | 0x05e4_7ca6 | 0x79d7_df96
        | 0xeabe_0032 | 0x7505_ef42 | 0xfaf8_f32f | 0x7fe8_4e9e | 0x446a_712a | 0x284f_1925
        | 0x238b_39d9 | 0xe42f_a6f7 | 0x6bc9_3976 | 0x5fc2_9285 | 0x7b42_0f92 => {
            Some(MetapedSlotKind::Accessories)
        }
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
            let Some(parent) = mem
                .read_u32(entry + 0x04)
                .filter(|&v| v != 0 && v != cur_hash)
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

    let (Some(build_rva), Some(apply_rva)) =
        (w3d.metaped_build_var12_item, w3d.ped_stream_and_apply_var12)
    else {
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
    let _ = (w3d, ped_handle);
    // The engine has no play-anim call: emotes run on its standalone clip helper, which plugs
    // the clip into the ped's secondary animation slot. `dict_hash` carries the clip set key.
    if anim.dict_hash == 0 || anim.clip_hash == 0 {
        return unsafe { crate::emote_clip::stop(ped_ptr) };
    }
    unsafe {
        crate::emote_clip::play(
            base,
            ext,
            ped_ptr,
            anim.dict_hash,
            anim.clip_hash,
            anim.flags,
            Instant::now(),
        )
    }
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
    let blip_ptr =
        untag_ptr(unsafe { blip_create(mgr as *mut u8, style_hash, &mut target_slot) } as u64);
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

/// A remote car's physics body moves on its own between our pose writes, and where it gets stuck
/// (a wall, a local-only car or prop) a normal pose write makes physics sweep the whole gap every
/// frame. Measured in game with two driven bot cars: frame time rose from 19 ms to 75 ms as their
/// bodies fell 30-50 m behind. Once the engine has the body this far from where we last put it,
/// the next write teleports it instead.
const VEH_BODY_RESYNC_DIST_SQ: f32 = 1.0 * 1.0;

/// How far a parked car (its target not moving) may settle up or down on its own before it is
/// teleported back. A car stored a little above the ground (a spawn at the player's height) falls
/// about 1.1 m onto its wheels; teleporting it back at 1 m made it hop every 0.6 s (seen live on a
/// Sultan at Harbor Roadside Lot, 2026-12-10). A body that keeps falling (no ground loaded) still
/// comes back once it is this far below.
const VEH_PARKED_SETTLE_DZ_M: f32 = 3.0;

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
    /// Whether the talking face is held, and when it was last requested.
    face_talking: bool,
    face_at: Option<Instant>,
    vtable: usize,
    ped_model: u64,
    /// Outfit the ped was spawned in (see `StandaloneWorldSync::remote_outfits`).
    outfit: u32,
    last_pos: [f32; 3],
    last_heading: f32,
    last_portal_pos: [f32; 3],
    /// Network position used last frame (for the engine-walk-speed share in `net_feel`).
    last_net_pos: [f32; 3],
    loco: crate::locomotion::RemotePedLocoState,
    /// Jumps, car roofs and ledges (v10.17).
    height: PedHeightFollow,
    /// Guard components the ped lacks (bits of [`PED_GUARD_SLOTS`]; v10.18). While any is
    /// missing no engine call is made on it.
    missing_comps: u8,
    anim_graph_loco: AnimGraphLocoState,
    spawned_at: Instant,
    ticks_since_spawn: u8,
    last_update: Instant,
    ai_configured: bool,
    equipped_weapon: u32,
    /// A handheld item still on its way into the hand (given, then drawn).
    item_try: Option<ItemHoldTry>,
    /// Whether the ped's inventory and weapon manager were checked (created when missing).
    weapon_comps: bool,
    /// Vehicle (net id, seat, engine pointer) the ped was last warped into. The pointer is part
    /// of it so a vehicle re-created under the same net id gets its driver back.
    seated_veh: Option<SeatTarget>,
    /// Seat warp still being retried: a new vehicle gets its seat component only 75–800 ms after
    /// it is created, and the engine refuses the warp until then.
    seat_try: Option<SeatTry>,
    downed: bool,
}

/// Where a remote ped sits: (vehicle net id, seat, engine vehicle pointer).
type SeatTarget = (NetEntityId, i8, usize);

/// A seat warp the engine has not accepted yet.
#[derive(Clone, Copy, Debug, PartialEq)]
struct SeatTry {
    target: SeatTarget,
    /// Refused attempts so far.
    tries: u16,
    first_at: Instant,
    next_at: Instant,
}

impl SeatTry {
    fn new(target: SeatTarget, now: Instant) -> Self {
        Self {
            target,
            tries: 0,
            first_at: now,
            next_at: now,
        }
    }

    /// Records a refused attempt and schedules the next one.
    fn refused(&mut self, now: Instant) {
        self.tries = self.tries.saturating_add(1);
        self.next_at = now + seat_retry_delay(self.tries);
    }
}

/// Wait after `tries` refused seat warps: every 100 ms for the first 2 s (a new vehicle gets its
/// seat component within about 1 s), then every 0.5 s for 10 s more, then every 2 s. A refused
/// warp changes nothing in the engine, so retrying is safe.
fn seat_retry_delay(tries: u16) -> Duration {
    match tries {
        0..=20 => Duration::from_millis(100),
        21..=40 => Duration::from_millis(500),
        _ => Duration::from_secs(2),
    }
}

/// Seat attempts worth a log line: the first, then every power of two.
fn should_log_seat_attempt(attempt: u16) -> bool {
    attempt.is_power_of_two()
}

/// Frames an entity stays alive after an engine seat change on it. The warp-in and the instant
/// warp-out both queue a job that reads the ped and its vehicle about one frame later (the
/// warp-out's is callback 0x2DB4510, queued by 0x78DAA0); deleting either before it ran
/// crashed the client on `bot clear` (null + 0x3c read under 0x1AC4F50).
const SEAT_CHANGE_FENCE_TICKS: u64 = 3;
/// Minimum time for the same, so a slow frame rate still gets the frames.
const SEAT_CHANGE_FENCE: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeferredKind {
    Ped,
    Vehicle,
}

/// A deletion waiting for the seat-change fence on its entity to end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DeferredDestroy {
    kind: DeferredKind,
    ptr: usize,
    handle: u32,
    vtable: usize,
}

/// Keeps a ped and its vehicle alive until the engine's queued seat job has run, and parks
/// deletions that come in before then.
#[derive(Debug, Default)]
struct SeatChangeFence {
    /// (ped, vehicle, alive through this tick, alive until this time).
    fences: Vec<(usize, usize, u64, Instant)>,
    parked: Vec<DeferredDestroy>,
}

impl SeatChangeFence {
    /// An engine seat change just ran on `ped` and `veh`.
    fn record(&mut self, ped: usize, veh: usize, tick: u64, now: Instant) {
        self.fences.push((
            ped,
            veh,
            tick.wrapping_add(SEAT_CHANGE_FENCE_TICKS),
            now + SEAT_CHANGE_FENCE,
        ));
    }

    /// Ends the fences that have had both their frames and their time.
    fn expire(&mut self, tick: u64, now: Instant) {
        self.fences.retain(|&(_, _, t, at)| tick < t || now < at);
    }

    fn holds(&self, ptr: usize) -> bool {
        ptr != 0 && self.fences.iter().any(|&(p, v, _, _)| p == ptr || v == ptr)
    }

    fn is_parked(&self, ptr: usize) -> bool {
        self.parked.iter().any(|d| d.ptr == ptr)
    }

    /// Parks `d` when a fence holds its entity; returns whether it was parked.
    fn park_if_held(&mut self, d: DeferredDestroy) -> bool {
        if !self.holds(d.ptr) {
            return false;
        }
        if !self.parked.contains(&d) {
            self.parked.push(d);
        }
        true
    }

    /// Takes the parked deletions no fence holds any more.
    fn take_released(&mut self) -> Vec<DeferredDestroy> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.parked.len() {
            if self.holds(self.parked[i].ptr) {
                i += 1;
            } else {
                out.push(self.parked.swap_remove(i));
            }
        }
        out
    }

    fn is_idle(&self) -> bool {
        self.parked.is_empty()
    }

    fn clear(&mut self) {
        self.fences.clear();
        self.parked.clear();
    }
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

/// Time constant (s) with which a correction left by a late snapshot fades out of a remote
/// vehicle's rendered pose (error decay instead of a visible snap or a velocity-proportional lag).
pub const VEH_ERROR_DECAY_SECS: f32 = 0.15;

/// Fixed-size ring buffer providing linear position interpolation, shortest-arc quaternion SLERP,
/// bounded dead-reckoning (`<= 250 ms`), error-decay recovery when a late snapshot contradicts
/// the dead-reckoned path (no snap, no lag), an optional orientation deadzone, and smooth steering
/// interpolation with zero heap allocations.
///
/// Two ways to feed it:
/// * [`push_server_sample`](Self::push_server_sample) + [`sample_at`](Self::sample_at): samples
///   are stamped with the server time of the snapshot they came from and rendered at the
///   transport's render clock. This is what world sync uses.
/// * [`push`](Self::push) + [`sample`](Self::sample): legacy local-arrival timeline rendered at
///   `now - 100 ms` with the `0.08 rad` deadzone.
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
    last_sample_at: Option<Instant>,
    was_dead_reckoning: bool,
    /// Snapshot the previous frame dead-reckoned from.
    dr_basis: Option<VehicleInterpSample>,
    /// Decaying world-space position correction added to the raw interpolated pose.
    err_pos: [f32; 3],
    /// Decaying world-frame rotation correction (`output = err_rot * raw`).
    err_rot: [f32; 4],
    /// Largest correction absorbed since the last [`take_max_correction`](Self::take_max_correction).
    max_correction_m: f32,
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
            last_sample_at: None,
            was_dead_reckoning: false,
            dr_basis: None,
            err_pos: [0.0; 3],
            err_rot: [0.0, 0.0, 0.0, 1.0],
            max_correction_m: 0.0,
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
        let sample = clean_vehicle_sample(now, pos, rot_quat, vel, ang_vel, steer_angle);
        self.ring = [None; VEH_INTERP_RING_CAP];
        self.ring[0] = Some(sample);
        self.head = 0;
        self.len = 1;
        self.last_applied_quat = sample.rot_quat;
        self.last_pushed_pos = sample.pos;
        self.last_pushed_quat = sample.rot_quat;
        self.last_pushed_vel = sample.vel;
        self.last_pushed_steer = sample.steer_angle;
        self.has_pushed = true;
        self.last_sample_at = Some(now);
        self.was_dead_reckoning = false;
        self.dr_basis = None;
        self.err_pos = [0.0; 3];
        self.err_rot = [0.0, 0.0, 0.0, 1.0];
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Server time stamp of the newest buffered sample.
    pub fn newest_at(&self) -> Option<Instant> {
        (self.len > 0)
            .then(|| self.ring[(self.head + self.len - 1) % VEH_INTERP_RING_CAP])
            .flatten()
            .map(|s| s.recv_at)
    }

    /// Largest correction (m) absorbed by error decay since the last call.
    pub fn take_max_correction(&mut self) -> f32 {
        std::mem::take(&mut self.max_correction_m)
    }

    fn push_raw(&mut self, sample: VehicleInterpSample) {
        if self.len < VEH_INTERP_RING_CAP {
            let idx = (self.head + self.len) % VEH_INTERP_RING_CAP;
            self.ring[idx] = Some(sample);
            self.len += 1;
        } else {
            self.ring[self.head] = Some(sample);
            self.head = (self.head + 1) % VEH_INTERP_RING_CAP;
        }
        self.last_pushed_pos = sample.pos;
        self.last_pushed_quat = sample.rot_quat;
        self.last_pushed_vel = sample.vel;
        self.last_pushed_steer = sample.steer_angle;
        self.has_pushed = true;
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
        let sample = clean_vehicle_sample(recv_at, pos, rot_quat, vel, ang_vel, steer_angle);
        if self.has_pushed {
            let same_pos = dist_sq_3d(self.last_pushed_pos, sample.pos) < 1e-6;
            let same_quat = quat_angle_between_rad(self.last_pushed_quat, sample.rot_quat) < 1e-4;
            let same_vel = dist_sq_3d(self.last_pushed_vel, sample.vel) < 1e-4;
            let same_steer = (self.last_pushed_steer - sample.steer_angle).abs() < 1e-4;
            if same_pos && same_quat && same_vel && same_steer {
                return;
            }
        }
        self.push_raw(sample);
    }

    /// Pushes a snapshot stamped with the server time of the snapshot it came from. A stamp that
    /// is not newer than the newest buffered sample is ignored (the same snapshot seen on several
    /// frames, or a reordered one). When a parked car starts moving after a slow idle-heartbeat
    /// gap, its resting pose is anchored one `interval` before the first moving sample so it does
    /// not creep forward early.
    #[allow(clippy::too_many_arguments)]
    pub fn push_server_sample(
        &mut self,
        server_at: Instant,
        pos: [f32; 3],
        rot_quat: [f32; 4],
        vel: [f32; 3],
        ang_vel: [f32; 3],
        steer_angle: f32,
        interval: Duration,
    ) {
        let sample = clean_vehicle_sample(server_at, pos, rot_quat, vel, ang_vel, steer_angle);
        if let Some(latest) = self.newest_sample() {
            if server_at <= latest.recv_at {
                return;
            }
            let gap = server_at.saturating_duration_since(latest.recv_at);
            let resting = dist_sq_3d(latest.vel, [0.0; 3]) < 0.05 * 0.05;
            let moved = dist_sq_3d(latest.pos, sample.pos) > 1e-6;
            if gap > interval * 2
                && resting
                && moved
                && let Some(anchor_at) = server_at.checked_sub(interval)
            {
                self.push_raw(VehicleInterpSample {
                    recv_at: anchor_at,
                    ..latest
                });
            }
        }
        self.push_raw(sample);
    }

    fn newest_sample(&self) -> Option<VehicleInterpSample> {
        if self.len == 0 {
            return None;
        }
        self.ring[(self.head + self.len - 1) % VEH_INTERP_RING_CAP]
    }

    /// Samples the vehicle pose at `now - 100 ms` with the FiveM `0.08 rad` orientation deadzone
    /// (legacy local-arrival timeline; see [`sample_at`](Self::sample_at)).
    pub fn sample(&mut self, now: Instant) -> Option<VehicleSampledPose> {
        let oldest = self.ring[self.head % VEH_INTERP_RING_CAP]?;
        let render_at = now
            .checked_sub(Duration::from_millis(VEH_INTERP_DELAY_MS))
            .unwrap_or(oldest.recv_at);
        self.sample_at(render_at, VEH_ORIENT_DEADZONE_RAD)
    }

    /// Samples the vehicle pose at `render_at` on the buffer's timeline: linear position +
    /// shortest-arc SLERP + steering between the bracketing snapshots, or bounded `<= 250 ms`
    /// dead-reckoning past the newest one. When a newer snapshot contradicts a dead-reckoned
    /// path, the difference is kept as a correction that fades out over
    /// [`VEH_ERROR_DECAY_SECS`] (genuine `> 10 m` warps still snap). `orient_deadzone_rad > 0`
    /// holds the previous orientation until the change exceeds it.
    pub fn sample_at(
        &mut self,
        render_at: Instant,
        orient_deadzone_rad: f32,
    ) -> Option<VehicleSampledPose> {
        if self.len == 0 {
            return None;
        }
        let get = |i: usize| self.ring[(self.head + i) % VEH_INTERP_RING_CAP];
        let oldest = get(0)?;
        let latest = get(self.len - 1)?;

        let (raw_pos, raw_quat, steer_angle, dead_reckoned) =
            if self.len == 1 || render_at >= latest.recv_at {
                let (pos, rot) = dead_reckon_vehicle(&latest, render_at);
                let moved = render_at > latest.recv_at;
                (pos, rot, latest.steer_angle, moved)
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
                let span_s = b.recv_at.saturating_duration_since(a.recv_at).as_secs_f32();
                let t = if span_s > 1e-6 {
                    (render_at.saturating_duration_since(a.recv_at).as_secs_f32() / span_s)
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

        // A newer snapshot replaced the one the previous frame extrapolated from: keep the old
        // prediction on screen and let the difference decay instead of snapping.
        if self.was_dead_reckoning
            && let Some(basis) = self.dr_basis
            && latest.recv_at != basis.recv_at
        {
            let (old_pos, old_rot) = dead_reckon_vehicle(&basis, render_at);
            let jump = [
                old_pos[0] - raw_pos[0],
                old_pos[1] - raw_pos[1],
                old_pos[2] - raw_pos[2],
            ];
            let jump_sq = dist_sq_3d(jump, [0.0; 3]);
            if jump_sq <= 10.0 * 10.0 {
                self.err_pos = [
                    self.err_pos[0] + jump[0],
                    self.err_pos[1] + jump[1],
                    self.err_pos[2] + jump[2],
                ];
                let conj_raw = [-raw_quat[0], -raw_quat[1], -raw_quat[2], raw_quat[3]];
                self.err_rot = quat_mul(self.err_rot, quat_mul(old_rot, conj_raw));
                self.max_correction_m = self.max_correction_m.max(jump_sq.sqrt());
            } else {
                self.err_pos = [0.0; 3];
                self.err_rot = [0.0, 0.0, 0.0, 1.0];
            }
        }

        let dt_frame = self
            .last_sample_at
            .map_or(0.016, |prev| {
                render_at.saturating_duration_since(prev).as_secs_f32()
            })
            .clamp(0.0, 0.12);
        let decay = (-dt_frame / VEH_ERROR_DECAY_SECS).exp();
        self.err_pos = [
            self.err_pos[0] * decay,
            self.err_pos[1] * decay,
            self.err_pos[2] * decay,
        ];
        if dist_sq_3d(self.err_pos, [0.0; 3]) < 1e-6 {
            self.err_pos = [0.0; 3];
        }
        self.err_rot = quat_slerp_shortest([0.0, 0.0, 0.0, 1.0], self.err_rot, decay);

        let pos = [
            raw_pos[0] + self.err_pos[0],
            raw_pos[1] + self.err_pos[1],
            raw_pos[2] + self.err_pos[2],
        ];
        let rot = quat_mul(self.err_rot, raw_quat);

        self.was_dead_reckoning = dead_reckoned;
        self.dr_basis = dead_reckoned.then_some(latest);
        self.last_sample_at = Some(render_at);

        let filtered_quat = if orient_deadzone_rad > 0.0 {
            apply_orient_deadzone(self.last_applied_quat, rot, orient_deadzone_rad)
        } else {
            rot
        };
        self.last_applied_quat = filtered_quat;

        Some(VehicleSampledPose {
            pos,
            rot_quat: filtered_quat,
            steer_angle,
            dead_reckoned,
        })
    }
}

fn clean_vehicle_sample(
    at: Instant,
    pos: [f32; 3],
    rot_quat: [f32; 4],
    vel: [f32; 3],
    ang_vel: [f32; 3],
    steer_angle: f32,
) -> VehicleInterpSample {
    VehicleInterpSample {
        recv_at: at,
        pos: [
            sanitize_f32(pos[0]),
            sanitize_f32(pos[1]),
            sanitize_f32(pos[2]),
        ],
        rot_quat: quat_normalize(rot_quat),
        vel: [
            sanitize_f32(vel[0]),
            sanitize_f32(vel[1]),
            sanitize_f32(vel[2]),
        ],
        ang_vel: [
            sanitize_f32(ang_vel[0]),
            sanitize_f32(ang_vel[1]),
            sanitize_f32(ang_vel[2]),
        ],
        steer_angle: sanitize_f32(steer_angle).clamp(-1.2, 1.2),
    }
}

/// Bounded (`<= VEH_DEAD_RECKON_MAX_MS`) linear + angular dead-reckoning from `s` to `at`.
fn dead_reckon_vehicle(s: &VehicleInterpSample, at: Instant) -> ([f32; 3], [f32; 4]) {
    let dt = at
        .saturating_duration_since(s.recv_at)
        .min(Duration::from_millis(VEH_DEAD_RECKON_MAX_MS))
        .as_secs_f32();
    let pos = [
        s.pos[0] + s.vel[0] * dt,
        s.pos[1] + s.vel[1] * dt,
        s.pos[2] + s.vel[2] * dt,
    ];
    (pos, integrate_quat_ang_vel(s.rot_quat, s.ang_vel, dt))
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
    /// Front wheels seen turned once (logged once per car).
    steer_seen: bool,
    last_plate: String,
    last_color_primary: Option<(u8, u8, u8)>,
    last_color_secondary: Option<(u8, u8, u8)>,
    last_body_hp: Option<f32>,
    last_engine_hp: Option<f32>,
    spawned_at: Instant,
    was_local_driver: bool,
    driver_exit_grace_until: Option<Instant>,
    /// `car_physics = wake`: when this car was first fed its network velocity, and whether its
    /// body was checked again a second later (v10.20).
    physics_fed_at: Option<Instant>,
    physics_checked: bool,
    /// `car_physics = wake`: this car was made damage-proof on our screen. An awake copy that hit
    /// a wall took damage locally and caught fire while the owner's car was fine; damage belongs
    /// to the owner. Cleared when we drive it ourselves.
    damage_proof: bool,
}

#[derive(Default)]
struct EnvSyncState {
    pending_env: Option<WorldEnvState>,
    pending_release: bool,
    clock_paused_by_mp: bool,
    weather_forced_by_mp: bool,
    fow_revealed_by_mp: bool,
    last_weather_hash: u32,
    /// Last server time and weather, put back when the Character Creator closes.
    last_env: Option<WorldEnvState>,
    /// The Character Creator is open: hold a bright midday with clear weather.
    creator_lit: bool,
    creator_lit_applied: bool,
}

/// Hour the Character Creator is lit at (sun high and in the south, in front of the
/// south-facing character and behind the camera).
pub const CREATOR_LIGHT_HOUR: u8 = 13;

/// `base` (the server's time and weather, if any) held at a bright midday with clear weather
/// and the clock paused, for the Character Creator.
pub fn creator_lit_env(base: Option<&WorldEnvState>) -> WorldEnvState {
    let mut env = base.cloned().unwrap_or_default();
    env.hour = CREATOR_LIGHT_HOUR;
    env.minute = 0;
    env.second = 0;
    env.weather_hash = WEATHER_CLEAR_FALLBACK_HASH;
    env.next_weather_hash = 0;
    env.transition_pct = 0.0;
    env.freeze_clock = true;
    env
}

pub(crate) struct PendingLocalModelSwap {
    model_hash: u64,
    /// Outfit to wear (0 = the model's own pick: preset 0, else a random outfit).
    outfit: u32,
    /// Outfit preset of the model to wear instead (wins over `outfit`).
    preset: Option<u16>,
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

/// A `/veh` car the server announced for the local player (see [`own_vehicle_spot`]).
struct OwnVehPlace {
    announced: [f32; 3],
    expires: Instant,
    vid: Option<NetEntityId>,
    /// Where the car was moved; `None` until decided.
    spot: Option<[f32; 3]>,
    next_try: Instant,
    tries: u8,
}

/// Where the local player's new `/veh` car should go.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OwnVehSpot {
    /// The server's spot is open ground (or the ground there cannot be probed).
    Keep,
    /// Move the car here (`dir`: which spot around the player) and seat the player in it.
    Move { pos: [f32; 3], dir: &'static str },
}

#[derive(Default)]
pub struct StandaloneWorldSync {
    avatars: HashMap<PlayerId, RemoteAvatar>,
    vehicles: HashMap<NetEntityId, RemoteVehicle>,
    pending_ped_models: HashMap<(u64, u32), PendingPedModel>,
    /// The model the local player became last and the outfit it wears.
    local_outfit: (u64, u32),
    /// See [`Self::set_local_outfit_pref`].
    local_outfit_pref: (u64, u32),
    /// Each remote player's outfit from its `character:appearance` bag (0 = model default).
    remote_outfits: HashMap<PlayerId, u32>,
    ped_spawn_cooldown: HashMap<PlayerId, Instant>,
    pending_veh_models: HashMap<u64, Instant>,
    veh_spawn_cooldown: HashMap<NetEntityId, Instant>,
    promoted_local_vehs: HashMap<usize, Instant>,
    /// Where each nearby local street car stood at the last population sweep.
    ambient_prev_pos: HashMap<usize, [f32; 3]>,
    /// Most recent local vehicle pointer + timestamp (protects newly-exited cars from ambient sweep).
    last_local_veh_ptr: Option<(usize, Instant)>,
    /// Handles of the last [`RECENT_LOCAL_VEHICLES`] cars the local player sat in, newest first:
    /// never swept and never removed as a spawn blocker (v10.16).
    recent_local_vehs: VecDeque<u32>,
    /// New remote cars are held because the game's new-vehicle table is filling (v10.16).
    new_veh_table_holding: bool,
    pending_local_swap: Option<PendingLocalModelSwap>,
    stale_local_reqs: Vec<PedModelRequestBuf>,
    last_local_swap_at: Option<Instant>,
    env: EnvSyncState,
    pending_doors: Vec<DoorState>,
    applied_doors: HashMap<u32, DoorState>,
    /// Shots of other players relayed by the server, played on their characters next tick.
    pending_remote_shots: Vec<americasm_proto::combat_sync::RemoteShot>,
    /// Remote shots received per shooter (for the log).
    remote_shot_counts: HashMap<PlayerId, u32>,
    /// Whether the local ped's talking face is held, and when it was last requested.
    local_face_talking: bool,
    local_face_at: Option<Instant>,
    /// The local player's own `/veh` car while it is checked and, if needed, moved out of a
    /// building with the player seated in it.
    own_veh_place: Option<OwnVehPlace>,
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
    /// Peds and vehicles kept alive for a few frames after a seat change on them.
    seat_fence: SeatChangeFence,
    // Reusable scratch buffers (zero per-tick heap allocations in steady state).
    scratch_live_peds: HashSet<PlayerId>,
    scratch_stale_peds: Vec<PlayerId>,
    scratch_expired_models: Vec<(u64, u32)>,
    scratch_live_vehs: HashSet<NetEntityId>,
    scratch_stale_vehs: Vec<NetEntityId>,
    /// Remote vehicles on the server timeline: render time, per-vehicle snapshot stamps and the
    /// snapshot interval, refreshed every frame by [`set_vehicle_timeline`](Self::set_vehicle_timeline).
    veh_timeline: VehicleTimeline,
    feel: WorldSyncFeelStats,
}

/// Server-timeline inputs for remote vehicle interpolation (one frame).
#[derive(Default)]
struct VehicleTimeline {
    epoch: Option<Instant>,
    render_ms: Option<u64>,
    interval_ms: u64,
    stamps: HashMap<NetEntityId, u64>,
}

impl VehicleTimeline {
    fn at(&mut self, ms: u64) -> Instant {
        let epoch = *self.epoch.get_or_insert_with(Instant::now);
        epoch + Duration::from_millis(ms)
    }
}

/// Smoothness and cost counters for remote entities, accumulated until
/// [`StandaloneWorldSync::take_feel_stats`] reads them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WorldSyncFeelStats {
    /// Frames sampled.
    pub frames: u32,
    /// Remote ped hard snaps (teleport-size corrections).
    pub ped_snaps: u32,
    /// Largest remote ped drift from its network target before correction (m).
    pub ped_max_drift_m: f32,
    /// Largest difference between a remote walker's network height and the height it is drawn
    /// at (m), and how often the height rules moved it (v10.17).
    pub ped_max_height_off_m: f32,
    pub ped_height_places: u32,
    pub ped_height_no_surface: u32,
    pub ped_jumps: u32,
    /// Distance moving remote peds were walked by the engine itself between our writes, and the
    /// distance their network position moved meanwhile (m): the ratio is how well the walk/run
    /// animation keeps up with the real movement.
    pub ped_engine_walk_m: f32,
    pub ped_net_walk_m: f32,
    /// Remote vehicle pose writes that needed a warp (`> 4 m` in one frame).
    pub veh_warps: u32,
    /// Remote vehicle pose writes that teleported a physics body the engine had moved more than
    /// 1 m away from our last write (stuck on something only this client has).
    pub veh_resyncs: u32,
    /// `car_physics = wake`: moving remote car frames whose body was woken and fed, and frames
    /// whose wake the engine refused or only queued.
    pub veh_body_fed: u32,
    pub veh_body_refused: u32,
    /// Moving remote vehicle frames rendered past the newest snapshot (dead-reckoned).
    pub veh_dead_reckoned: u32,
    /// Remote vehicle frames rendered while the car moves (`|v| > 0.5 m/s`); parked cars hold
    /// their last snapshot by design and are not counted.
    pub veh_frames: u32,
    /// Largest correction absorbed by vehicle error decay (m).
    pub veh_max_correction_m: f32,
    /// Main-thread time spent in remote ped / vehicle sync (microseconds): sum, and worst frame.
    pub sync_us_sum: u64,
    pub sync_us_max: u32,
    /// The vehicle share of `sync_us_sum` (the rest is remote peds).
    pub veh_sync_us_sum: u64,
    /// Remote vehicle pose writes (engine `SetMatrix` / `SetPosition`) and their total time (us).
    pub veh_pose_writes: u32,
    pub veh_pose_write_us: u64,
    /// Time spent (us) creating, adopting or re-creating remote vehicles.
    pub veh_respawn_us: u64,
    /// Memory-safety page queries made during sync (see `discovery::PageQueryCounters`).
    pub page_queries: crate::discovery::PageQueryCounters,
}

/// Adds the time from its creation until it is dropped to a microsecond total.
struct ElapsedUs<'a> {
    started: Instant,
    total: &'a mut u64,
}

impl<'a> ElapsedUs<'a> {
    fn start(total: &'a mut u64) -> Self {
        Self {
            started: Instant::now(),
            total,
        }
    }
}

impl Drop for ElapsedUs<'_> {
    fn drop(&mut self) {
        let us = self.started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
        *self.total = self.total.saturating_add(us);
    }
}

// SAFETY: `StandaloneWorldSync` lives exclusively behind `RUNTIME` mutex and all engine calls
// run exclusively on the game's main script tick thread.
unsafe impl Send for StandaloneWorldSync {}

impl StandaloneWorldSync {
    pub fn new() -> Self {
        Self::default()
    }

    /// Hands this frame's server-timeline data for remote vehicles: the transport's render time
    /// (`None` before the first stamped snapshot), the snapshot interval and the server time of
    /// each vehicle's latest state.
    pub fn set_vehicle_timeline(
        &mut self,
        render_server_ms: Option<u64>,
        interval_ms: u64,
        stamps: impl IntoIterator<Item = (NetEntityId, u64)>,
    ) {
        self.veh_timeline.render_ms = render_server_ms;
        self.veh_timeline.interval_ms = interval_ms.clamp(5, 200);
        self.veh_timeline.stamps.clear();
        self.veh_timeline.stamps.extend(stamps);
    }

    /// Smoothness / cost counters since the last call.
    pub fn take_feel_stats(&mut self) -> WorldSyncFeelStats {
        std::mem::take(&mut self.feel)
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

    /// Holds a bright midday with clear weather while the Character Creator is open, so the
    /// character is never shown in the dark; the server's time and weather come back after.
    pub fn set_creator_lighting(&mut self, on: bool) {
        self.env.creator_lit = on;
    }

    /// Queues an authoritative [`DoorState`] update to apply on the main script tick thread.
    /// Queues a shot another player fired, relayed by the server, to play on their character.
    pub fn queue_remote_shot(&mut self, shot: americasm_proto::combat_sync::RemoteShot) {
        if self.pending_remote_shots.len() >= 128 {
            self.pending_remote_shots.remove(0);
        }
        self.pending_remote_shots.push(shot);
    }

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
    /// Flags of the emote `player` is playing, if any.
    pub fn active_emote_flags(&self, player: PlayerId) -> Option<u32> {
        self.active_anims.get(&player).map(|a| a.flags)
    }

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
        let outfit = if self.local_outfit_pref.0 == model_hash {
            self.local_outfit_pref.1
        } else {
            0
        };
        self.queue_local_model_swap_outfit(model_hash, outfit, None, false);
    }

    /// The outfit the local player's character wears in `model` (0 = the model's own pick):
    /// every later swap to that model wears it (respawns, reconnects).
    pub fn set_local_outfit_pref(&mut self, model: u64, outfit: u32) {
        self.local_outfit_pref = (model, outfit);
    }

    /// [`Self::queue_local_model_swap`] in `outfit` (0 = the model's own pick) or in the model's
    /// outfit `preset`. `force` makes the player again even when the same swap is pending (a
    /// new random outfit).
    pub fn queue_local_model_swap_outfit(
        &mut self,
        model_hash: u64,
        outfit: u32,
        preset: Option<u16>,
        force: bool,
    ) {
        if model_hash == 0 {
            return;
        }
        if !force
            && self.pending_local_swap.as_ref().is_some_and(|s| {
                s.model_hash == model_hash && s.outfit == outfit && s.preset == preset
            })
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
            outfit,
            preset,
            fw_model_id: INVALID_MODEL_ID,
            req: Box::new(PedModelRequestBuf::zeroed()),
            started: Instant::now(),
        });
    }

    /// The model the local player became last and the outfit hash it wears (`(0, 0)` before the
    /// first swap).
    pub fn local_outfit(&self) -> (u64, u32) {
        self.local_outfit
    }

    /// Outfit preset hashes of `model_key` (empty when it has none and dresses at random).
    ///
    /// # Safety
    /// Main thread only.
    pub unsafe fn model_outfit_presets(title: DiscoveredTitle, model_key: u64) -> Vec<u32> {
        title
            .world_3d_sync
            .metaped_model_outfit_list
            .map(|rva| unsafe { engine_model_outfit_hashes(title.base, rva, model_key) })
            .unwrap_or_default()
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
        if req.is_empty() {
            // Nothing to put on (a game character in its own clothes): drop an older job.
            self.wardrobe_mgr.cancel_ped(0);
        }
        if !req.is_empty()
            && title
                .world_3d_sync
                .metaped_wardrobe
                .has_direct_equip_pipeline()
        {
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
    pub fn tick_wardrobe(
        &mut self,
        title: DiscoveredTitle,
    ) -> crate::metaped_wardrobe::WardrobeTickStats {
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

    /// Moves the car the local player drives to `pos`, keeping its rotation. Server
    /// corrections (anticheat snapbacks) use it with `warp`, because teleporting only the
    /// ped leaves the car, and the driver with it, where it was.
    ///
    /// # Safety
    /// Must run on the main script tick thread with the live local car.
    pub unsafe fn move_local_vehicle(
        title: DiscoveredTitle,
        veh: usize,
        pos: [f32; 3],
        warp: bool,
    ) -> bool {
        let Some(ws) = title.world_sync.as_ref() else {
            return false;
        };
        if veh < MIN_USER_ADDR || !is_valid_world_pos(pos) {
            return false;
        }
        let rot = crate::runtime::read_entity_rotation_quat(veh).unwrap_or([0.0, 0.0, 0.0, 1.0]);
        let old_w = read_entity_mat_w_lanes(veh);
        unsafe { engine_set_veh_matrix(title.base, ws, veh, pos, rot, old_w, warp) };
        true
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
        // A teleport keeps the ped's velocity: one out of a fall lands at full fall speed.
        Self::zero_local_ped_velocity(title, local_ped);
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
            let Some((model_info, fw_id, mtype)) =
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
            // Protagonist movement data (sprint) on the MP base record, before the ped exists.
            let fields = unsafe {
                crate::loco_archetype::apply_protagonist_movement_fields(
                    model_info,
                    swap.model_hash,
                )
            };
            crate::diag_log::log(
                "local_move_fields",
                &format!(
                    "model=0x{:016x} protagonist_fields={fields}/2",
                    swap.model_hash
                ),
            );
            swap.fw_model_id = fw_id;
            let var12 = match swap.preset {
                Some(i) => unsafe {
                    engine_pinned_ped_variation(
                        title.base,
                        &title.world_3d_sync,
                        fw_id,
                        swap.model_hash,
                        usize::from(i),
                    )
                },
                None => unsafe {
                    engine_outfit_ped_variation(
                        title.base,
                        &title.world_3d_sync,
                        fw_id,
                        swap.outfit,
                    )
                },
            }
            .unwrap_or_else(|| unsafe {
                engine_start_ped_variation(
                    title.base,
                    &ws,
                    title.extended_sync.ped_gen_random_variation,
                    &title.world_3d_sync,
                    fw_id,
                    swap.model_hash,
                )
            });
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

        // The old ped's clothing job must not land on the new ped, which often reuses its slot:
        // a game character then showed the previous character's clothes.
        self.wardrobe_mgr.cancel_ped(0);
        if let Some(new_player) = read_usize_safe(local_player_addr)
            .map(|p| untag_ptr(p as u64))
            .filter(|&p| p >= MIN_USER_ADDR)
        {
            if local_heading.is_finite() {
                unsafe { engine_set_ped_heading(title.base, &ws, new_player, local_heading) };
            }
            self.last_friendly_attack_local_ped = 0;
            self.local_appearance_ped_ptr = 0;
            self.local_outfit = (swap.model_hash, outfit_hash);
            crate::diag_log::log(
                "local_swap_ok",
                &format!(
                    "model=0x{:016x} outfit=0x{:08x} asked=0x{:08x} var12={} bypass={bypassed}",
                    swap.model_hash,
                    outfit_hash,
                    swap.outfit,
                    resolved_var12
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>()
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
        unsafe { self.flush_seat_fence(title.base, &ws, now) };

        // 0. Enable `CanAttackFriendly` (flag 121) once per local ped so melee lock-on works
        //    against remote MP players when `ped_comp_config_flags` is AOB-resolved.
        if local_ped >= MIN_USER_ADDR
            && local_ped != self.last_friendly_attack_local_ped
            && let Some(handle) = read_u32_safe(local_ped + ENTITY_HANDLE_OFF)
            && unsafe { enable_ped_can_attack_friendly(title.base, &ext, handle) }
        {
            self.last_friendly_attack_local_ped = local_ped;
        }

        // 1. Apply or release server clock, weather & Full Map FOW reveal. The Character Creator
        //    holds its own bright midday and keeps any server update for when it closes.
        if self.env.creator_lit {
            if let Some(env) = self.env.pending_env.take() {
                self.env.last_env = Some(env);
            }
            let lit = creator_lit_env(self.env.last_env.as_ref());
            unsafe { apply_world_env(title.base, &ws, &mut self.env, &lit) };
            self.env.creator_lit_applied = true;
        } else if self.env.creator_lit_applied {
            self.env.creator_lit_applied = false;
            if control_env && let Some(env) = self.env.last_env.clone() {
                self.env.pending_env.get_or_insert(env);
            } else {
                release_world_env(title.base, &ws, &ext, &mut self.env);
            }
        }
        if self.env.creator_lit {
            // Held above.
        } else if control_env {
            if let Some(env) = self.env.pending_env.take() {
                unsafe { apply_world_env(title.base, &ws, &mut self.env, &env) };
                self.env.last_env = Some(env);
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

        // 2b. Shots other players fired, played on their avatar with the engine's own fire call
        //     (muzzle flash, sound, tracer). Cosmetic: the server applies the damage.
        if !self.pending_remote_shots.is_empty() {
            let shots = std::mem::take(&mut self.pending_remote_shots);
            for shot in shots {
                let want = normalize_weapon_hash(shot.weapon_hash);
                let fired = match self.avatars.get_mut(&shot.shooter_id) {
                    Some(av) if want != 0 && av.missing_comps == 0 => {
                        if av.equipped_weapon != want {
                            let _ = unsafe {
                                engine_equip_ped_weapon(title.base, &cv, av.ped_ptr, want)
                            };
                            av.equipped_weapon = want;
                        }
                        let end = cosmetic_shot_end(shot.origin, shot.target, Some(local_pos));
                        unsafe {
                            engine_fire_cosmetic_shot(title.base, &cv, av.ped_ptr, av.handle, end)
                        }
                    }
                    _ => None,
                };
                let n = self.remote_shot_counts.entry(shot.shooter_id).or_insert(0);
                *n = n.saturating_add(1);
                if *n <= 20 || n.is_multiple_of(10) {
                    let av = self.avatars.get(&shot.shooter_id);
                    crate::diag_log::log(
                        "remote_shot",
                        &format!(
                            "pid={} n={} weapon=0x{:08x} reach={:.1} avatar={} fired={fired:?}",
                            shot.shooter_id.raw(),
                            n,
                            shot.weapon_hash,
                            dist_sq_3d(shot.origin, shot.target).sqrt(),
                            av.map_or_else(|| "none".to_owned(), |a| format!("0x{:08x}", a.handle)),
                        ),
                    );
                }
            }
        }

        // 3. Reconcile remote vehicles FIRST so multi-passenger seat warping finds newly spawned
        //    vehicles immediately on the same tick.
        let local_is_driver = local_seat_idx == 0;
        let sync_started = Instant::now();
        let queries_before = crate::discovery::thread_page_query_counters();
        // `None` if this pass destroyed the local player's vehicle (wsync-02).
        let local_veh_ptr = unsafe {
            self.sync_remote_vehicles(
                title.base,
                &title.resolved,
                &ws,
                &ext,
                &cv,
                local_veh_ptr,
                local_is_driver,
                local_pos,
                local_veh_net_id,
                local_player_id,
                remote_vehicles,
                state_bags,
                now,
            )
        };
        let veh_sync_us = sync_started.elapsed().as_micros().min(u128::from(u32::MAX)) as u64;
        // 3b. The local player's own `/veh` car: never left inside a building.
        unsafe {
            self.place_own_vehicle(&title, &ws, &cv, local_ped, local_pos, local_veh_ptr, now);
        }

        // 4. Reconcile remote player avatars (SmoothDamp, bUpdatePhysics=1, punchable physics,
        //    weapon equip, downed state, multi-passenger seat warp, despawn).
        self.remote_outfits.clear();
        for (pid, _) in remote_players {
            if let Some(BagValue::Str(json)) =
                state_bags.get(BagTarget::Player(*pid), CHARACTER_APPEARANCE_BAG_KEY)
                && let Some(outfit) = extract_json_u64(json, "outfit")
                    .and_then(|v| u32::try_from(v).ok())
                    .filter(|&v| v != 0)
            {
                self.remote_outfits.insert(*pid, outfit);
            }
        }
        unsafe {
            self.sync_remote_peds(
                title.base,
                &title.resolved,
                &ws,
                &ext,
                &cv,
                &title.world_3d_sync,
                local_pos,
                local_veh_ptr,
                local_veh_net_id,
                remote_players,
                now,
            );
        }
        let sync_us = sync_started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32;
        self.feel.frames = self.feel.frames.saturating_add(1);
        self.feel.sync_us_sum = self.feel.sync_us_sum.saturating_add(u64::from(sync_us));
        self.feel.sync_us_max = self.feel.sync_us_max.max(sync_us);
        self.feel.veh_sync_us_sum = self.feel.veh_sync_us_sum.saturating_add(veh_sync_us);
        let queries = crate::discovery::thread_page_query_counters().since(queries_before);
        let total = &mut self.feel.page_queries;
        total.working_set = total.working_set.saturating_add(queries.working_set);
        total.virtual_query = total.virtual_query.saturating_add(queries.virtual_query);
        total.virtual_query_ns = total
            .virtual_query_ns
            .saturating_add(queries.virtual_query_ns);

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
                if json_changed && let Some(parsed) = parse_appearance_state_bag_json(json) {
                    let req = parsed_appearance_to_wardrobe_request(&parsed);
                    if !req.is_empty() && w3d.metaped_wardrobe.has_direct_equip_pipeline() {
                        self.wardrobe_mgr.queue_ped_wardrobe_from(
                            u64::from(pid.raw()),
                            av.ped_ptr,
                            av.last_pos,
                            &req,
                            av.spawned_at + crate::metaped_wardrobe::FRESH_PED_DRESS_DELAY,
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
                                title.base, &w3d, av.ped_ptr, av.handle, &parsed,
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
                        let ok = unsafe {
                            engine_apply_ped_anim(title.base, &w3d, &ext, local_ped, handle, &anim)
                        };
                        // One line per local emote, so an in-game check shows whether the
                        // dictionary and clip exist in this game (ok=false: not found).
                        crate::diag_log::log(
                            "emote_local",
                            &format!(
                                "dict=0x{:08X} clip=0x{:08X} stop={is_stop} ok={ok}",
                                anim.dict_hash, anim.clip_hash
                            ),
                        );
                    }
                } else if let Some(av) = self.avatars.get(&anim.player_id)
                    && av.missing_comps == 0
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
        // Start emote clips whose set streamed in; keep playing ones updated.
        unsafe { crate::emote_clip::tick(Instant::now()) };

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
        if let Some(h) = local_veh_ptr.and_then(|p| read_u32_safe(p + ENTITY_HANDLE_OFF)) {
            note_recent_local_vehicle(&mut self.recent_local_vehs, h);
        }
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
            let prev_pos = std::mem::take(&mut self.ambient_prev_pos);
            let mut candidates: Vec<(f32, usize, u64, [f32; 3], f32)> = Vec::new();
            for (veh_ptr, model, pos, heading) in pool_entries {
                let d2 = dist_sq_3d(local_pos, pos);
                if d2 > 120.0 * 120.0 {
                    continue;
                }
                self.ambient_prev_pos.insert(veh_ptr, pos);
                if local_veh_ptr == Some(veh_ptr)
                    || self.vehicles.values().any(|rv| rv.veh_ptr == veh_ptr)
                    || self.promoted_local_vehs.contains_key(&veh_ptr)
                    || !ambient_car_stood_still(prev_pos.get(&veh_ptr).copied(), pos)
                {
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
                // Empty cars only. A car with a game driver in it is shared as parked, so every
                // client holds it at the server's pose while its driver keeps pulling away (seen
                // live: such a car bounced between 0 and 9 m/s and never settled).
                if unsafe {
                    read_vehicle_seat_occupants(title.base, &title.combat_veh_sync, veh_ptr)
                }
                .is_none_or(|seats| !seats_all_empty(&seats))
                {
                    continue;
                }
                candidates.push((d2, veh_ptr, model, pos, heading));
            }
            candidates.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut shared = Vec::new();
            for (_, veh_ptr, model, pos, heading) in candidates.into_iter().take(6) {
                shared.push(format!(
                    "0x{:08x}@[{:.1},{:.1},{:.1}]",
                    read_u32_safe(veh_ptr + ENTITY_HANDLE_OFF).unwrap_or(0),
                    pos[0],
                    pos[1],
                    pos[2]
                ));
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
            if !shared.is_empty() {
                crate::diag_log::log(
                    "ambient_promote",
                    &format!("n={} cars=[{}]", shared.len(), shared.join(",")),
                );
            }
        } else {
            self.ambient_prev_pos.clear();
            let mut destroyed = 0usize;
            for (veh_ptr, _model, pos, _heading) in pool_entries {
                if destroyed >= 4 {
                    break;
                }
                let is_tracked = self.vehicles.values().any(|rv| rv.veh_ptr == veh_ptr)
                    || self.seat_fence.holds(veh_ptr)
                    || self.seat_fence.is_parked(veh_ptr);
                let is_promoted = self.promoted_local_vehs.contains_key(&veh_ptr);
                let is_recent = read_u32_safe(veh_ptr + ENTITY_HANDLE_OFF)
                    .is_some_and(|h| self.recent_local_vehs.contains(&h));
                let d2 = dist_sq_3d(local_pos, pos);
                if !should_sweep_ambient_vehicle(
                    veh_ptr,
                    local_veh_ptr,
                    self.last_local_veh_ptr,
                    is_tracked,
                    is_promoted,
                    is_recent,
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

    /// Remote avatars and remote vehicles this tracker currently holds in the game world.
    pub fn tracked_counts(&self) -> (usize, usize) {
        (self.avatars.len(), self.vehicles.len())
    }

    /// Takes the queued local model swap out of the tracker, so a teardown of the previous
    /// session ([`Self::despawn_all`]) does not cancel a swap the next session already queued.
    /// Put it back with [`Self::restore_pending_local_swap`].
    pub(crate) fn take_pending_local_swap(&mut self) -> Option<PendingLocalModelSwap> {
        self.pending_local_swap.take()
    }

    /// Puts back a swap taken by [`Self::take_pending_local_swap`], unless a newer one was
    /// queued meanwhile.
    pub(crate) fn restore_pending_local_swap(&mut self, swap: PendingLocalModelSwap) {
        if self.pending_local_swap.is_none() {
            self.pending_local_swap = Some(swap);
        }
    }

    /// Cleanly despawns all spawned remote peds/vehicles, releases pending streaming requests,
    /// and restores SP clock/weather/FOW overrides.
    ///
    /// # Safety
    /// Must run on the main script tick thread (or during explicit detach while world is alive).
    ///
    /// Returns `false` while a ped just taken out of its seat, or its vehicle, still waits to be
    /// deleted (a few frames); call it again on later frames until it returns `true`.
    pub unsafe fn despawn_all(&mut self, title: DiscoveredTitle) -> bool {
        let Some(ws) = title.world_sync else {
            self.clear_tracking();
            return true;
        };
        let ext = title.extended_sync;
        let cv = title.combat_veh_sync;
        let now = Instant::now();
        self.tick_counter = self.tick_counter.wrapping_add(1);
        for (pid, av) in std::mem::take(&mut self.avatars) {
            unsafe { self.despawn_avatar_ped(title.base, &ws, &ext, &cv, None, pid, &av, now) };
        }
        let vehicles: Vec<RemoteVehicle> = self.vehicles.drain().map(|(_, rv)| rv).collect();
        for rv in vehicles {
            if is_valid_vehicle_entity(rv.veh_ptr, rv.handle, rv.vtable) {
                unsafe { self.destroy_vehicle_fenced(title.base, &ws, &rv) };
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
        self.ambient_prev_pos.clear();
        self.last_local_veh_ptr = None;
        self.pending_doors.clear();
        self.applied_doors.clear();
        self.pending_remote_shots.clear();
        self.remote_shot_counts.clear();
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
        unsafe { self.flush_seat_fence(title.base, &ws, now) };
        self.seat_fence.is_idle()
    }

    /// Deletes the parked peds and vehicles whose seat-change fence has ended, each re-checked
    /// by handle and vtable first.
    ///
    /// # Safety
    /// Must run on the main script tick thread.
    /// Talking mouths: holds the engine's talking face on every avatar whose player is heard in
    /// voice chat, and on the local ped (`local`: its handle and whether it sends voice), and
    /// lets go when they stop.
    ///
    /// # Safety
    /// Must run on the main script tick thread.
    pub unsafe fn apply_voice_faces(
        &mut self,
        base: usize,
        cv: &ResolvedCombatVehicleSync,
        speaking: &HashMap<PlayerId, Instant>,
        local: Option<(u32, bool)>,
        now: Instant,
    ) {
        for (pid, av) in &mut self.avatars {
            if av.missing_comps != 0 {
                continue;
            }
            let talking = speaking.contains_key(pid);
            if let Some(hold) = voice_face_action(talking, av.face_talking, av.face_at, now) {
                let ok = unsafe { engine_set_ped_talking_face(base, cv, av.handle, hold) };
                if hold != av.face_talking {
                    crate::diag_log::log(
                        "voice_face",
                        &format!("pid={} talking={hold} ok={ok:?}", pid.raw()),
                    );
                }
                av.face_talking = hold;
                av.face_at = Some(now);
            }
        }
        if let Some((handle, talking)) = local
            && let Some(hold) =
                voice_face_action(talking, self.local_face_talking, self.local_face_at, now)
        {
            let ok = unsafe { engine_set_ped_talking_face(base, cv, handle, hold) };
            if hold != self.local_face_talking {
                crate::diag_log::log("voice_face", &format!("pid=local talking={hold} ok={ok:?}"));
            }
            self.local_face_talking = hold;
            self.local_face_at = Some(now);
        }
    }

    /// The server announced a `/veh` car for the local player at `pos` (its `spawned` event).
    pub fn expect_own_vehicle(&mut self, pos: [f32; 3], now: Instant) {
        if !pos.iter().all(|v| v.is_finite()) {
            return;
        }
        self.own_veh_place = Some(OwnVehPlace {
            announced: pos,
            expires: now + OWN_VEH_PLACE_TIMEOUT,
            vid: None,
            spot: None,
            next_try: now,
            tries: 0,
        });
    }

    /// Keeps the local player's new `/veh` car out of buildings: once it exists here, probes the
    /// ground at its spot; under a roof, moves it to the first open spot around the player
    /// (ahead, right, left, behind; else where the player stands) and seats the player in it,
    /// which makes this client its driver so the server takes the new position.
    ///
    /// # Safety
    /// Must run on the main script tick thread with a valid `title`.
    #[allow(clippy::too_many_arguments)]
    unsafe fn place_own_vehicle(
        &mut self,
        title: &DiscoveredTitle,
        ws: &ResolvedWorldSync,
        cv: &ResolvedCombatVehicleSync,
        local_ped: usize,
        local_pos: [f32; 3],
        local_veh_ptr: Option<usize>,
        now: Instant,
    ) {
        let Some(mut place) = self.own_veh_place.take() else {
            return;
        };
        if now > place.expires {
            crate::diag_log::log(
                "own_veh_place",
                &format!(
                    "gave_up vid={:?} moved={} tries={}",
                    place.vid.map(|v| v.raw()),
                    place.spot.is_some(),
                    place.tries
                ),
            );
            return;
        }
        let vid = match place.vid {
            Some(vid) => vid,
            None => {
                let found = self
                    .vehicles
                    .iter()
                    .find(|(_, rv)| {
                        dist_sq_2d(rv.last_pos, place.announced)
                            <= OWN_VEH_MATCH_RADIUS_M * OWN_VEH_MATCH_RADIUS_M
                    })
                    .map(|(&vid, _)| vid);
                let Some(vid) = found else {
                    self.own_veh_place = Some(place);
                    return;
                };
                place.vid = Some(vid);
                vid
            }
        };
        let Some(rv) = self.vehicles.get(&vid) else {
            self.own_veh_place = Some(place);
            return;
        };
        let veh_ptr = rv.veh_ptr;
        let spot = match place.spot {
            Some(spot) => spot,
            None => {
                let Some(rva) = title.save_free_boot.world_find_ground_z else {
                    return;
                };
                type FindGroundZFn = unsafe extern "C" fn(f32, f32) -> f32;
                let find: FindGroundZFn = unsafe { std::mem::transmute(title.base + rva) };
                let ground = |x: f32, y: f32| {
                    let z = unsafe { find(x, y) };
                    (z.is_finite() && z > -200.0 && z < 2000.0).then_some(z)
                };
                match own_vehicle_spot(local_pos, rv.last_pos, ground) {
                    OwnVehSpot::Keep => {
                        crate::diag_log::log(
                            "own_veh_place",
                            &format!("vid={} spot=ok", vid.raw()),
                        );
                        return;
                    }
                    OwnVehSpot::Move { pos, dir } => {
                        crate::diag_log::log(
                            "own_veh_place",
                            &format!(
                                "vid={} roofed=[{:.1},{:.1},{:.1}] to={dir} [{:.1},{:.1},{:.1}]",
                                vid.raw(),
                                rv.last_pos[0],
                                rv.last_pos[1],
                                rv.last_pos[2],
                                pos[0],
                                pos[1],
                                pos[2]
                            ),
                        );
                        place.spot = Some(pos);
                        pos
                    }
                }
            }
        };
        if local_veh_ptr == Some(veh_ptr) {
            crate::diag_log::log(
                "own_veh_place",
                &format!("vid={} seated tries={}", vid.raw(), place.tries),
            );
            return;
        }
        // Hold the car at its new spot until we sit in it.
        unsafe { engine_set_veh_pos(title.base, ws, veh_ptr, spot, true) };
        if let Some(rv) = self.vehicles.get_mut(&vid) {
            rv.last_pos = spot;
        }
        if now >= place.next_try {
            if place.tries >= OWN_VEH_SEAT_MAX_TRIES {
                crate::diag_log::log(
                    "own_veh_place",
                    &format!("vid={} seat_failed tries={}", vid.raw(), place.tries),
                );
                return;
            }
            place.tries += 1;
            place.next_try = now + OWN_VEH_SEAT_RETRY;
            let ok =
                unsafe { engine_warp_ped_into_vehicle_seat(title.base, cv, local_ped, veh_ptr, 0) };
            if ok {
                self.note_local_seat_warp(local_ped, veh_ptr, now);
            }
        }
        self.own_veh_place = Some(place);
    }

    /// Records a seat warp of the local player (the engine reads the ped and the car a frame
    /// later, so the car must not be deleted before then) and lets every avatar waiting for a
    /// seat in that car try again at once: the seat it wants may just have come free.
    pub fn note_local_seat_warp(&mut self, ped: usize, veh: usize, now: Instant) {
        self.seat_fence.record(ped, veh, self.tick_counter, now);
        for av in self.avatars.values_mut() {
            if let Some(t) = av.seat_try.as_mut()
                && t.target.2 == veh
            {
                t.next_at = now;
            }
        }
    }

    /// The engine's ground under `(x, y)` (`GetGroundZAt`), when it finds one.
    ///
    /// # Safety
    /// Must run on the main script tick thread while `title` is valid.
    pub unsafe fn engine_ground_z(title: DiscoveredTitle, x: f32, y: f32) -> Option<f32> {
        let rva = title.save_free_boot.world_find_ground_z?;
        type FindGroundZFn = unsafe extern "C" fn(f32, f32) -> f32;
        let f: FindGroundZFn = unsafe { std::mem::transmute(title.base + rva) };
        let z = unsafe { f(sanitize_f32(x), sanitize_f32(y)) };
        (z.is_finite() && z > -200.0 && z < 2000.0).then_some(z)
    }

    /// Asks the streaming for collision around `pos` (the boot does the same at the spawn).
    ///
    /// # Safety
    /// Must run on the main script tick thread while `title` is valid.
    pub unsafe fn engine_request_collision_at(title: DiscoveredTitle, pos: [f32; 3]) -> bool {
        let Some(rva) = title.save_free_boot.streaming_request_collision_at_coord else {
            return false;
        };
        type ReqColFn = unsafe extern "C" fn(*const Vec4Aligned, u32, u8);
        let f: ReqColFn = unsafe { std::mem::transmute(title.base + rva) };
        let v = Vec4Aligned([
            sanitize_f32(pos[0]),
            sanitize_f32(pos[1]),
            sanitize_f32(pos[2]),
            crate::boot_spawn::STREAM_COLLISION_REQ_RADIUS,
        ]);
        unsafe { f(&v, crate::boot_spawn::STREAM_COLLISION_TYPE_SCENE, 1) };
        true
    }

    /// Takes the local player out of `veh` at once (when no seat is free to move to).
    ///
    /// # Safety
    /// Must run on the main script tick thread with a valid live `ped`.
    pub unsafe fn unseat_local_ped(
        &mut self,
        base: usize,
        ext: &ResolvedExtendedSync,
        cv: &ResolvedCombatVehicleSync,
        ped: usize,
        veh: usize,
        now: Instant,
    ) -> UnseatOutcome {
        let handle = read_u32_safe(ped + ENTITY_HANDLE_OFF).unwrap_or(0);
        let (outcome, from_veh) =
            unsafe { engine_unseat_ped_now(base, ext, cv, ped, handle, |v| v == veh) };
        if from_veh != 0 {
            self.note_local_seat_warp(ped, from_veh, now);
        }
        outcome
    }

    unsafe fn flush_seat_fence(&mut self, base: usize, ws: &ResolvedWorldSync, now: Instant) {
        self.seat_fence.expire(self.tick_counter, now);
        if self.seat_fence.is_idle() {
            return;
        }
        for d in self.seat_fence.take_released() {
            let alive = match d.kind {
                DeferredKind::Ped => is_valid_ped_entity(d.ptr, d.handle, d.vtable),
                DeferredKind::Vehicle => is_valid_vehicle_entity(d.ptr, d.handle, d.vtable),
            };
            if alive {
                match d.kind {
                    DeferredKind::Ped => unsafe { engine_destroy_ped(base, ws, d.ptr) },
                    DeferredKind::Vehicle => unsafe { engine_destroy_vehicle(base, ws, d.ptr) },
                }
            }
            crate::diag_log::log(
                "deferred_destroy",
                &format!(
                    "kind={} handle=0x{:08x} alive={}",
                    match d.kind {
                        DeferredKind::Ped => "ped",
                        DeferredKind::Vehicle => "vehicle",
                    },
                    d.handle,
                    alive
                ),
            );
        }
    }

    /// Deletes a remote vehicle now, or parks it while a seat change on it is still settling.
    ///
    /// # Safety
    /// Must run on the main script tick thread with a vehicle that passed its handle check.
    unsafe fn destroy_vehicle_fenced(
        &mut self,
        base: usize,
        ws: &ResolvedWorldSync,
        rv: &RemoteVehicle,
    ) {
        let parked = self.seat_fence.park_if_held(DeferredDestroy {
            kind: DeferredKind::Vehicle,
            ptr: rv.veh_ptr,
            handle: rv.handle,
            vtable: rv.vtable,
        });
        if !parked {
            unsafe { engine_destroy_vehicle(base, ws, rv.veh_ptr) };
        }
    }

    /// Deletes a remote avatar's ped, taking it out of its vehicle first: a ped deleted while
    /// seated left the vehicle's seat pointing at freed memory. After an engine seat change the
    /// ped is parked for a few frames instead (see [`SEAT_CHANGE_FENCE_TICKS`]).
    ///
    /// # Safety
    /// Must run on the main script tick thread.
    #[allow(clippy::too_many_arguments)]
    unsafe fn despawn_avatar_ped(
        &mut self,
        base: usize,
        ws: &ResolvedWorldSync,
        ext: &ResolvedExtendedSync,
        cv: &ResolvedCombatVehicleSync,
        local_veh_ptr: Option<usize>,
        pid: PlayerId,
        av: &RemoteAvatar,
        now: Instant,
    ) {
        if !is_valid_ped_entity(av.ped_ptr, av.handle, av.vtable) {
            return;
        }
        let (outcome, from_veh) = unsafe {
            engine_unseat_ped_now(base, ext, cv, av.ped_ptr, av.handle, |veh| {
                is_known_live_vehicle(&self.vehicles, local_veh_ptr, veh)
            })
        };
        if from_veh != 0 {
            self.seat_fence
                .record(av.ped_ptr, from_veh, self.tick_counter, now);
        }
        if !matches!(outcome, UnseatOutcome::OnFoot | UnseatOutcome::Unknown) {
            crate::diag_log::log(
                "remote_ped_unseat",
                &format!(
                    "pid={} reason=despawn outcome={}",
                    pid.raw(),
                    outcome.as_str()
                ),
            );
        }
        let parked = self.seat_fence.park_if_held(DeferredDestroy {
            kind: DeferredKind::Ped,
            ptr: av.ped_ptr,
            handle: av.handle,
            vtable: av.vtable,
        });
        if !parked {
            unsafe { engine_destroy_ped(base, ws, av.ped_ptr) };
        }
    }

    /// Clears Rust tracking tables without calling into game memory (used during process exit).
    pub fn clear_tracking(&mut self) {
        self.avatars.clear();
        self.vehicles.clear();
        self.seat_fence.clear();
        self.pending_ped_models.clear();
        self.ped_spawn_cooldown.clear();
        self.pending_veh_models.clear();
        self.veh_spawn_cooldown.clear();
        self.promoted_local_vehs.clear();
        self.ambient_prev_pos.clear();
        self.last_local_veh_ptr = None;
        self.pending_local_swap = None;
        self.stale_local_reqs.clear();
        self.last_local_swap_at = None;
        self.pending_doors.clear();
        self.applied_doors.clear();
        self.pending_remote_shots.clear();
        self.remote_shot_counts.clear();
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

    /// Takes every remote ped warped into `veh_ptr` out of it before the vehicle is destroyed, so
    /// no ped keeps pointing at a freed vehicle. The caller has just checked `veh_ptr` is alive.
    #[allow(clippy::too_many_arguments)]
    unsafe fn unseat_avatars_from(
        &mut self,
        base: usize,
        ext: &ResolvedExtendedSync,
        cv: &ResolvedCombatVehicleSync,
        vid: NetEntityId,
        veh_ptr: usize,
        now: Instant,
    ) {
        for (pid, av) in &mut self.avatars {
            let tracked = av.seated_veh.is_some_and(|(_, _, v)| v == veh_ptr);
            if tracked {
                av.seated_veh = None;
            }
            if av.seat_try.is_some_and(|t| t.target.2 == veh_ptr) {
                av.seat_try = None;
            }
            if !is_valid_ped_entity(av.ped_ptr, av.handle, av.vtable) {
                continue;
            }
            // Goes by the ped's live seat, not only our bookkeeping: it acts only on a ped that
            // sits in `veh_ptr`, and leaves peds in other vehicles alone.
            let (outcome, from_veh) = unsafe {
                engine_unseat_ped_now(base, ext, cv, av.ped_ptr, av.handle, |v| v == veh_ptr)
            };
            if from_veh != 0 {
                self.seat_fence
                    .record(av.ped_ptr, from_veh, self.tick_counter, now);
            }
            if !tracked
                && !matches!(
                    outcome,
                    UnseatOutcome::Unseated
                        | UnseatOutcome::StillSeated
                        | UnseatOutcome::Unavailable
                )
            {
                continue;
            }
            crate::diag_log::log(
                "remote_ped_unseat",
                &format!(
                    "pid={} vid={} reason=vehicle_removed outcome={}",
                    pid.raw(),
                    vid.raw(),
                    outcome.as_str()
                ),
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn sync_remote_peds(
        &mut self,
        base: usize,
        core: &ResolvedHostCore,
        ws: &ResolvedWorldSync,
        ext: &ResolvedExtendedSync,
        cv: &ResolvedCombatVehicleSync,
        w3d: &ResolvedWorld3dSync,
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
                unsafe { self.despawn_avatar_ped(base, ws, ext, cv, local_veh_ptr, pid, &av, now) };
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
                        || av.outfit != self.remote_outfits.get(&pid).copied().unwrap_or(0)
                }
                None => true,
            };
            if need_respawn {
                if let Some(old) = self.avatars.remove(&pid) {
                    self.wardrobe_mgr.cancel_ped(u64::from(pid.raw()));
                    self.applied_appearances.remove(&pid);
                    unsafe {
                        self.despawn_avatar_ped(base, ws, ext, cv, local_veh_ptr, pid, &old, now);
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
                    unsafe { self.try_spawn_remote_ped(base, core, ws, ext, w3d, pid, st, now) }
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
                            outfit: self.remote_outfits.get(&pid).copied().unwrap_or(0),
                            last_pos: st.pos,
                            last_heading: st.heading,
                            last_portal_pos: st.pos,
                            last_net_pos: st.pos,
                            loco: crate::locomotion::RemotePedLocoState::with_initial_heading(
                                st.heading,
                            ),
                            height: PedHeightFollow::default(),
                            missing_comps: 0,
                            anim_graph_loco: AnimGraphLocoState::new(),
                            spawned_at: now,
                            ticks_since_spawn: 0,
                            last_update: now,
                            ai_configured,
                            equipped_weapon: 0,
                            item_try: None,
                            weapon_comps: false,
                            seated_veh: None,
                            seat_try: None,
                            face_talking: false,
                            face_at: None,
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
            // A far, simplified ped lacks components that the engine calls below use without
            // checking (atlas 16.2): leave it alone until it has them again. Checked every
            // PED_GUARD_EVERY ticks, staggered by player.
            if (self.tick_counter.wrapping_add(u64::from(pid.raw())))
                .is_multiple_of(PED_GUARD_EVERY)
                && let Some(missing) = missing_ped_guard_slots(base, ext, av.handle)
                && missing != av.missing_comps
            {
                crate::diag_log::log(
                    "remote_ped_comps",
                    &format!(
                        "pid={} handle=0x{:08x} missing=[{}]",
                        pid.raw(),
                        av.handle,
                        ped_guard_slot_names(missing)
                    ),
                );
                av.missing_comps = missing;
            }
            if av.missing_comps != 0 {
                av.last_update = now;
                continue;
            }
            if !av.ai_configured {
                av.ai_configured = unsafe { configure_remote_ped_combat_ai(base, ext, av.handle) };
            }

            // Equip remote ped weapon on change (`weapon_hash`).
            let desired_weapon = normalize_weapon_hash(st.weapon_hash);
            if av.equipped_weapon != desired_weapon {
                // Avatars are created without an inventory or a weapon manager, and the engine's
                // equip and fire calls do nothing without them.
                if desired_weapon != 0 && !av.weapon_comps {
                    av.weapon_comps = true;
                    let manager = unsafe { engine_ensure_ped_weapon_comps(base, cv, av.ped_ptr) };
                    crate::diag_log::log(
                        "avatar_weapon_comps",
                        &format!(
                            "pid={} handle=0x{:08x} manager=0x{:x}",
                            pid.raw(),
                            av.handle,
                            manager.unwrap_or(0)
                        ),
                    );
                }
                av.item_try = None;
                if americasm_proto::game_weapons::is_handheld_item(desired_weapon) {
                    let allow = unsafe {
                        engine_allow_item_in_hand(
                            base,
                            cv,
                            av.ped_ptr,
                            av.handle,
                            desired_weapon,
                            false,
                        )
                    };
                    let hand = unsafe {
                        engine_prepare_avatar_hand(base, cv, av.ped_ptr, av.handle, desired_weapon)
                    };
                    crate::diag_log::log(
                        "remote_ped_item_allow",
                        &format!(
                            "pid={} hash=0x{desired_weapon:08x} {allow:?} {hand:x?}",
                            pid.raw()
                        ),
                    );
                    let via = unsafe {
                        engine_hold_item(base, cv, av.ped_ptr, desired_weapon, HoldMethod::Draw)
                    };
                    crate::diag_log::log(
                        "remote_ped_item",
                        &format!("pid={} hash=0x{desired_weapon:08x} via={via:?}", pid.raw()),
                    );
                    av.item_try = Some(ItemHoldTry::new(desired_weapon, now));
                } else {
                    let ok =
                        unsafe { engine_equip_ped_weapon(base, cv, av.ped_ptr, desired_weapon) };
                    crate::diag_log::log(
                        "remote_ped_weapon",
                        &format!("pid={} hash=0x{desired_weapon:08x} ok={ok}", pid.raw()),
                    );
                }
                av.equipped_weapon = desired_weapon;
            }
            // The give is async: draw the item once it is owned, and check that it is held.
            if let Some(t) = av.item_try
                && now >= t.next_at
            {
                let held = unsafe { engine_ped_holds_item(base, cv, av.handle, t.item) };
                av.item_try = next_hold_try(t, held, now).map(|(next, method)| {
                    let allow = unsafe {
                        engine_allow_item_in_hand(
                            base,
                            cv,
                            av.ped_ptr,
                            av.handle,
                            t.item,
                            next.tries >= 2,
                        )
                    };
                    let hand = unsafe {
                        engine_prepare_avatar_hand(base, cv, av.ped_ptr, av.handle, t.item)
                    };
                    let via = unsafe { engine_hold_item(base, cv, av.ped_ptr, t.item, method) };
                    crate::diag_log::log(
                        "remote_ped_item_retry",
                        &format!(
                            "pid={} hash=0x{:08x} try={} held={held:?} via={via:?} {allow:?}                              {hand:x?}",
                            pid.raw(),
                            t.item,
                            next.tries
                        ),
                    );
                    next
                });
                if held == Some(true) {
                    crate::diag_log::log(
                        "remote_ped_item_held",
                        &format!("pid={} hash=0x{:08x} tries={}", pid.raw(), t.item, t.tries),
                    );
                }
            }

            // Out of the vehicle (or the vehicle is gone here): take the ped out at once, or it
            // stays in the seat while its on-foot movement is applied.
            if desired_seat.is_none()
                && let Some((vid, _, _)) = av
                    .seated_veh
                    .take()
                    .or(av.seat_try.take().map(|t| t.target))
            {
                let (outcome, from_veh) = unsafe {
                    engine_unseat_ped_now(base, ext, cv, av.ped_ptr, av.handle, |veh| {
                        is_known_live_vehicle(&self.vehicles, local_veh_ptr, veh)
                    })
                };
                if from_veh != 0 {
                    self.seat_fence
                        .record(av.ped_ptr, from_veh, self.tick_counter, now);
                }
                crate::diag_log::log(
                    "remote_ped_unseat",
                    &format!(
                        "pid={} vid={} reason=left_vehicle outcome={}",
                        pid.raw(),
                        vid.raw(),
                        outcome.as_str()
                    ),
                );
            }

            // Mirror remote downed/dead state cleanly.
            let is_dead = (st.flags & player_flags::DEAD) != 0;
            let just_downed = is_dead && !av.downed;
            if av.downed != is_dead {
                let _ = unsafe { engine_set_ped_downed(base, cv, av.ped_ptr, is_dead) };
                if !is_dead {
                    // Ends the downed ragdoll and gets the ped up the engine's way.
                    let _ = unsafe { engine_revive_ped(base, ext, cv, av.ped_ptr) };
                }
                av.downed = is_dead;
            }
            if av.downed && desired_seat.is_none() {
                // Lying on the floor on everyone's screen, like the local player: a ragdoll
                // renewed before it settles, and no movement tasks or position snaps.
                if just_downed
                    || (self.tick_counter.wrapping_add(u64::from(pid.raw()))).is_multiple_of(90)
                {
                    let _ = unsafe { engine_request_ped_ragdoll(base, cv, av.handle, 4000, -1, 0) };
                }
                av.last_update = now;
                continue;
            }

            // Multi-passenger seat warp: when seated in a tracked vehicle, warp into `seat_idx` and
            // skip on-foot position writes so driver and passengers ride together. The engine
            // refuses the warp until the vehicle has its seat component, so it is retried.
            if let Some(target) = desired_seat {
                let (veh_nid, seat_idx, veh_ptr) = target;
                if av.seated_veh == Some(target) {
                    // The engine can put the ped out on its own: check about once a second and
                    // warp it back.
                    if (self.tick_counter.wrapping_add(u64::from(pid.raw()))).is_multiple_of(60) {
                        let now_state = read_ped_seat_state(base, ext, av.ped_ptr, av.handle);
                        let still = matches!(now_state, PedSeatState::InVehicle { veh, .. }
                            if veh == veh_ptr);
                        if !still && now_state != PedSeatState::Unknown {
                            av.seated_veh = None;
                            crate::diag_log::log(
                                "remote_ped_seat_lost",
                                &format!("pid={} vid={}", pid.raw(), veh_nid.raw()),
                            );
                        }
                    }
                } else {
                    let mut t = match av.seat_try {
                        Some(t) if t.target == target => t,
                        _ => SeatTry::new(target, now),
                    };
                    if now >= t.next_at {
                        // The engine first takes the ped out of the vehicle it sits in, which
                        // reads that vehicle: never warp out of one this client no longer knows
                        // is alive.
                        let before = read_ped_seat_state(base, ext, av.ped_ptr, av.handle);
                        let blocked = matches!(before, PedSeatState::InVehicle { veh, .. }
                            if veh != veh_ptr
                                && !is_known_live_vehicle(&self.vehicles, local_veh_ptr, veh));
                        let warped = !blocked
                            && unsafe {
                                engine_warp_ped_into_vehicle_seat(
                                    base, cv, av.ped_ptr, veh_ptr, seat_idx,
                                )
                            };
                        if warped {
                            // A seated warp queues an engine job that reads both a frame later.
                            self.seat_fence
                                .record(av.ped_ptr, veh_ptr, self.tick_counter, now);
                        }
                        let after = read_ped_seat_state(base, ext, av.ped_ptr, av.handle);
                        let seated = matches!(after, PedSeatState::InVehicle { veh, .. }
                            if veh == veh_ptr);
                        let attempt = t.tries.saturating_add(1);
                        if seated || should_log_seat_attempt(attempt) {
                            crate::diag_log::log(
                                "remote_ped_seat",
                                &format!(
                                    "pid={} vid={} seat={} warped={} blocked={} seated={} tries={} after_ms={}",
                                    pid.raw(),
                                    veh_nid.raw(),
                                    seat_idx,
                                    warped,
                                    blocked,
                                    seated,
                                    attempt,
                                    now.saturating_duration_since(t.first_at).as_millis(),
                                ),
                            );
                        }
                        if seated {
                            av.seated_veh = Some(target);
                        } else {
                            t.refused(now);
                        }
                    }
                    av.seat_try = (av.seated_veh != Some(target)).then_some(t);
                }
                av.last_pos = st.pos;
                av.last_heading = sanitize_f32(st.heading);
                av.last_update = now;
                continue;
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

            // Jason (male) / Lucia (female) movement instead of the generic NPC set.
            let _ = unsafe {
                crate::loco_archetype::apply_loco_group_override(
                    base,
                    ext.ped_comp_loco_archetype_get,
                    ext.loco_archetype_group_find,
                    av.handle,
                    av.ped_ptr,
                    crate::loco_archetype::protagonist_loco_group(matches!(
                        crate::metaped_wardrobe::model_gender(av.ped_model),
                        crate::metaped_wardrobe::WardrobeGender::Female
                    )),
                )
            };

            // Height: the engine's ground height keeps the feet planted, except on a car roof or
            // a ledge (the network height stays off), and a snap beyond 2.5 m.
            let engine_pos = read_entity_pos(av.ped_ptr).unwrap_or(av.last_pos);
            let was_jumping = av.height.is_jumping();
            let was_blocked = av.height.up_blocked(now);
            let (final_z, height_action) = av.height.step(engine_pos[2], st.pos[2], st.vel[2], now);
            let z_snapped = height_action == PedHeightAction::Snap;
            self.feel.ped_max_height_off_m = self
                .feel
                .ped_max_height_off_m
                .max((st.pos[2] - final_z).abs());
            let jumped = !was_jumping && av.height.is_jumping();
            let no_surface = !was_blocked && av.height.up_blocked(now);
            if jumped {
                self.feel.ped_jumps = self.feel.ped_jumps.saturating_add(1);
            }
            if no_surface {
                self.feel.ped_height_no_surface = self.feel.ped_height_no_surface.saturating_add(1);
            }
            if height_action == PedHeightAction::Place {
                self.feel.ped_height_places = self.feel.ped_height_places.saturating_add(1);
            }
            if jumped || no_surface || height_action == PedHeightAction::Place {
                let n = AVATAR_HEIGHT_EVENTS.fetch_add(1, Ordering::Relaxed) + 1;
                if n <= 40 || n.is_multiple_of(50) {
                    crate::diag_log::log(
                        "remote_ped_height",
                        &format!(
                            "pid={} n={n} {} engine_z={:.2} net_z={:.2} vz={:.2}",
                            pid.raw(),
                            if jumped {
                                "jump"
                            } else if no_surface {
                                "no_surface"
                            } else {
                                "place"
                            },
                            engine_pos[2],
                            st.pos[2],
                            st.vel[2]
                        ),
                    );
                }
            }
            let target_pos = [st.pos[0], st.pos[1], final_z];
            let drift_sq = dist_sq_3d(engine_pos, target_pos);
            let force_snap = z_snapped || drift_sq > LOCO_HARD_SNAP_DIST_SQ;
            self.feel.ped_max_drift_m = self.feel.ped_max_drift_m.max(drift_sq.sqrt());
            // How far the engine walked the ped on its own since our last write, against how far
            // the network position moved: below 100 % the legs run slower than the body moves.
            let (engine_step, net_step) =
                engine_walk_step(av.last_pos, engine_pos, av.last_net_pos, st.pos);
            av.last_net_pos = st.pos;
            if st.vel[0].hypot(st.vel[1]) >= 0.5 && net_step < 2.0 && engine_step < 2.0 {
                self.feel.ped_engine_walk_m += engine_step;
                self.feel.ped_net_walk_m += net_step;
            }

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
            // The engine's own heading: the last one we asked for is not always where the ped
            // ended up facing.
            let engine_heading = read_entity_heading(av.ped_ptr).unwrap_or(av.last_heading);
            let cmd = crate::locomotion::plan_remote_ped_locomotion(
                &mut av.loco,
                engine_pos,
                engine_heading,
                target_pos,
                st.heading,
                st.vel,
                dt_s,
                force_snap,
                now,
            );
            match cmd {
                crate::locomotion::LocomotionCommand::HardSnap { pos, heading } => {
                    self.feel.ped_snaps = self.feel.ped_snaps.saturating_add(1);
                    unsafe {
                        engine_set_ped_pos(base, ws, av.ped_ptr, pos, true, true);
                        engine_set_ped_heading(base, ws, av.ped_ptr, heading);
                        let _ = crate::locomotion::issue_go_to_point_task(
                            base, ext, av.handle, pos, 1.0,
                        );
                    }
                    write_ped_velocity(base, ext, av.handle, [0.0, 0.0, 0.0], true);
                    av.anim_graph_loco.reset();
                    apply_anim_graph_locomotion_fallback(&mut av.anim_graph_loco, st.vel, dt_s);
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
                            unsafe {
                                engine_set_ped_heading(base, ws, av.ped_ptr, desired_heading)
                            };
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
                            write_ped_velocity(base, ext, av.handle, blended_net_vel, write_vel_z);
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
                            write_ped_velocity(base, ext, av.handle, blended_net_vel, write_vel_z);
                        }
                        apply_anim_graph_locomotion_fallback(
                            &mut av.anim_graph_loco,
                            blended_net_vel,
                            dt_s,
                        );
                        av.last_pos = fallback_pos;
                        if update_portal {
                            av.last_portal_pos = fallback_pos;
                        }
                        av.last_heading = desired_heading;
                    }
                }
                crate::locomotion::LocomotionCommand::StopAt { heading } => {
                    let _ =
                        unsafe { crate::locomotion::clear_primary_move_task(base, ext, av.handle) };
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
                crate::locomotion::LocomotionCommand::AchieveHeading { heading, snap } => {
                    if snap {
                        unsafe { engine_set_ped_heading(base, ws, av.ped_ptr, heading) };
                        let n = AVATAR_TURN_SNAPS.fetch_add(1, Ordering::Relaxed) + 1;
                        if n <= 20 || n.is_multiple_of(50) {
                            crate::diag_log::log(
                                "avatar_turn_snap",
                                &format!(
                                    "pid={} n={n} engine={engine_heading:.2} want={heading:.2}",
                                    pid.raw()
                                ),
                            );
                        }
                    }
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
                            unsafe {
                                engine_set_ped_heading(base, ws, av.ped_ptr, desired_heading)
                            };
                        }
                        av.last_heading = desired_heading;
                    }
                }
            }
            // The move above may not have written a position (a standing ped is left where the
            // engine holds it): a roof or a ledge still needs its height, written once.
            if height_action == PedHeightAction::Place
                && let Some(now_pos) = read_entity_pos(av.ped_ptr)
                && (now_pos[2] - final_z).abs() > PED_HEIGHT_WRITE_EPS_M
            {
                let pos = [now_pos[0], now_pos[1], final_z];
                unsafe { engine_set_ped_pos(base, ws, av.ped_ptr, pos, false, false) };
                av.last_pos = pos;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn try_spawn_remote_ped(
        &mut self,
        base: usize,
        core: &ResolvedHostCore,
        ws: &ResolvedWorldSync,
        ext: &ResolvedExtendedSync,
        w3d: &ResolvedWorld3dSync,
        pid: PlayerId,
        st: &PlayerState,
        now: Instant,
    ) -> Option<(usize, u32, usize)> {
        let model_hash = st.ped_model;
        // One model request per model and outfit: players in the same model but another outfit
        // must not share its streamed variation.
        let outfit = self.remote_outfits.get(&pid).copied().unwrap_or(0);
        let req_key = (model_hash, outfit);
        if let Some(pending) = self.pending_ped_models.get(&req_key) {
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
                if let Some(mut req) = self.pending_ped_models.remove(&req_key) {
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
        let fallback = crate::overlay_ui::DEFAULT_RP_PED_MODEL;
        let resolved = unsafe { engine_get_model_info_from_hash(base, ws, model_hash) }
            .filter(|&(_, _, mt)| mt == MODEL_TYPE_PED)
            .map(|r| (r, model_hash))
            .or_else(|| {
                (model_hash != fallback)
                    .then(|| unsafe { engine_get_model_info_from_hash(base, ws, fallback) })
                    .flatten()
                    .filter(|&(_, _, mt)| mt == MODEL_TYPE_PED)
                    .map(|r| (r, fallback))
            });
        let ((_, fw_model_id, _), resolved_key) = resolved?;
        // The outfit the player's own client wears (synced), else the same pinned preset as
        // the player's own client, so everyone sees the same look.
        let var12 = (resolved_key == model_hash)
            .then(|| unsafe { engine_outfit_ped_variation(base, w3d, fw_model_id, outfit) })
            .flatten()
            .unwrap_or_else(|| unsafe {
                engine_start_ped_variation(
                    base,
                    ws,
                    ext.ped_gen_random_variation,
                    w3d,
                    fw_model_id,
                    resolved_key,
                )
            });
        let mut req = Box::new(PedModelRequestBuf::zeroed());
        unsafe { engine_ped_model_request_async(base, ws, &mut req, fw_model_id, &var12) };
        self.pending_ped_models.insert(
            req_key,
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
        ext: &ResolvedExtendedSync,
        cv: &ResolvedCombatVehicleSync,
        mut local_veh_ptr: Option<usize>,
        local_is_driver: bool,
        local_pos: [f32; 3],
        local_veh_net_id: NetEntityId,
        local_player_id: Option<PlayerId>,
        remote_vehicles: &[(NetEntityId, VehicleState)],
        state_bags: &StateBagStore,
        now: Instant,
    ) -> Option<usize> {
        self.scratch_live_vehs.clear();
        if let Some(h) = local_veh_ptr.and_then(|p| read_u32_safe(p + ENTITY_HANDLE_OFF)) {
            note_recent_local_vehicle(&mut self.recent_local_vehs, h);
        }
        let car_physics = car_physics_mode(state_bags);
        // Stream remote vehicles by distance (with hysteresis). The engine deletes vehicles created
        // in terrain it has not streamed in, so spawning far ones re-created them every second.
        let stream_by_distance = is_valid_world_pos(local_pos);
        for &(id, ref st) in remote_vehicles {
            let tracked = self.vehicles.contains_key(&id);
            let radius = match (is_idle_server_vehicle(st), tracked) {
                (true, true) => IDLE_VEH_STREAM_OUT_RADIUS_M,
                (true, false) => IDLE_VEH_STREAM_IN_RADIUS_M,
                (false, true) => VEH_STREAM_OUT_RADIUS_M,
                (false, false) => VEH_STREAM_IN_RADIUS_M,
            };
            if !stream_by_distance
                || id == local_veh_net_id
                || dist_sq_2d(st.pos, local_pos) <= radius * radius
            {
                self.scratch_live_vehs.insert(id);
            }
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
                unsafe {
                    self.unseat_avatars_from(base, ext, cv, vid, rv.veh_ptr, now);
                    self.destroy_vehicle_fenced(base, ws, &rv);
                }
                let listed = remote_vehicles.iter().any(|&(id, _)| id == vid);
                log_remote_veh_despawn(
                    vid,
                    &rv,
                    if listed { "out_of_range" } else { "gone" },
                    now,
                    self.vehicles.len(),
                );
            }
        }

        self.pending_veh_models
            .retain(|_, started| now.saturating_duration_since(*started) < MODEL_REQ_TIMEOUT);

        let mut respawn_us = 0u64;
        for &(vid, ref st) in remote_vehicles {
            if !is_valid_world_pos(st.pos) || !self.scratch_live_vehs.contains(&vid) {
                continue;
            }
            // The car the local player drives, listed by the server: bound as itself, never
            // copied. A car with someone in it is not adopted, so the driven car got a copy
            // spawned on top of it and posed onto it every frame; both were thrown around and
            // the driver died (12:54Z). A copy made before is removed.
            if local_is_driver
                && let Some(own) = local_veh_ptr
                && !self.vehicles.values().any(|rv| rv.veh_ptr == own)
                && is_own_driven_vehicle(
                    vid,
                    st,
                    local_veh_net_id,
                    local_player_id,
                    read_vehicle_model_hash(own),
                    read_entity_pos(own),
                )
            {
                unsafe { self.bind_own_vehicle(base, ws, ext, cv, vid, st, own, state_bags, now) };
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
                let _respawn_timer = ElapsedUs::start(&mut respawn_us);
                if let Some(old) = self.vehicles.remove(&vid) {
                    let was_valid = is_valid_vehicle_entity(old.veh_ptr, old.handle, old.vtable);
                    log_remote_veh_despawn(
                        vid,
                        &old,
                        if was_valid {
                            "model_change"
                        } else {
                            "engine_deleted"
                        },
                        now,
                        self.vehicles.len(),
                    );
                    if was_valid {
                        forget_if_same(&mut local_veh_ptr, old.veh_ptr);
                        unsafe {
                            self.unseat_avatars_from(base, ext, cv, vid, old.veh_ptr, now);
                            self.destroy_vehicle_fenced(base, ws, &old);
                        }
                    } else if now.saturating_duration_since(old.spawned_at) < VEH_EARLY_EVICT_WINDOW
                    {
                        // The engine deleted it soon after creation (overlap eviction, or terrain
                        // not streamed in yet): wait before re-creating it, or it respawns every
                        // few seconds while the area loads.
                        self.veh_spawn_cooldown
                            .insert(vid, now + VEH_EARLY_EVICT_COOLDOWN);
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
                // on the server's spot (e.g. just promoted by this client), adopt it directly
                // instead of spawning a duplicate on top of it.
                if let Some((veh_ptr, handle, vtable)) = unsafe {
                    self.try_adopt_matching_local_vehicle(
                        base,
                        cv,
                        base + core.veh_pool,
                        st.model,
                        st.pos,
                    )
                } {
                    self.veh_spawn_cooldown.remove(&vid);
                    let (pop_before, pop_after) = unsafe {
                        self.track_bound_vehicle(
                            base, cv, vid, st, veh_ptr, handle, vtable, state_bags, now,
                        )
                    };
                    crate::diag_log::log(
                        "remote_veh_adopt",
                        &format!(
                            "vid={} handle=0x{handle:08x} pop={pop_before:?}->{pop_after:?} active={}",
                            vid.raw(),
                            self.vehicles.len()
                        ),
                    );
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
                        &format!(
                            "vid={} model=0x{:016x} type={model_type}",
                            vid.raw(),
                            st.model
                        ),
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
                // The game's new-vehicle table deadlocks at its 101st entry: make no car while it
                // is filling (ours leave it at once; anything else filling it is held off too).
                let table = unsafe { read_new_vehicle_table(base, cv) };
                if !new_vehicle_table_has_room(table) {
                    if !self.new_veh_table_holding {
                        self.new_veh_table_holding = true;
                        crate::diag_log::log(
                            "veh_spawn_hold",
                            &format!("new_vehicle_table={table:?} vid={}", vid.raw()),
                        );
                    }
                    continue;
                }
                if std::mem::take(&mut self.new_veh_table_holding) {
                    crate::diag_log::log(
                        "veh_spawn_resume",
                        &format!("new_vehicle_table={table:?}"),
                    );
                }
                unsafe {
                    self.remove_spawn_blockers(
                        base,
                        ws,
                        cv,
                        base + core.veh_pool,
                        vid,
                        st.model,
                        st.pos,
                        local_veh_ptr,
                    );
                }
                let heading = heading_from_quat(st.rot_quat);
                if let Some((veh_ptr, handle, vtable)) =
                    unsafe { engine_spawn_vehicle(base, core, ws, fw_model_id, st.pos, heading) }
                {
                    crate::diag_log::log(
                        "remote_veh_spawn",
                        &format!(
                            "vid={} handle=0x{:08x} model=0x{:016x} pos=[{:.1},{:.1},{:.1}] active={} table={}",
                            vid.raw(),
                            handle,
                            st.model,
                            st.pos[0],
                            st.pos[1],
                            st.pos[2],
                            self.vehicles.len() + 1,
                            table.map_or_else(|| "?".to_owned(), |c| c.to_string()),
                        ),
                    );
                    self.veh_spawn_cooldown.remove(&vid);
                    let mut interp = VehicleInterpBuffer::new(st.rot_quat);
                    let stamp = self.veh_timeline.stamps.get(&vid).copied();
                    let interval = Duration::from_millis(self.veh_timeline.interval_ms);
                    match stamp {
                        Some(ms) if self.veh_timeline.render_ms.is_some() => {
                            let at = self.veh_timeline.at(ms);
                            interp.push_server_sample(
                                at,
                                st.pos,
                                st.rot_quat,
                                st.vel,
                                st.ang_vel,
                                st.steer_angle,
                                interval,
                            );
                        }
                        _ => interp.push(
                            now,
                            st.pos,
                            st.rot_quat,
                            st.vel,
                            st.ang_vel,
                            st.steer_angle,
                        ),
                    }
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
                            steer_seen: false,
                            last_plate: String::new(),
                            last_color_primary: None,
                            last_color_secondary: None,
                            last_body_hp: None,
                            last_engine_hp: None,
                            spawned_at: now,
                            was_local_driver: false,
                            driver_exit_grace_until: None,
                            physics_fed_at: None,
                            physics_checked: false,
                            damage_proof: false,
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

            if self
                .own_veh_place
                .as_ref()
                .is_some_and(|p| p.vid == Some(vid) && p.spot.is_some())
                && !(local_is_driver && local_veh_net_id == vid)
            {
                // Held at its new spot by `place_own_vehicle` until we sit in it.
                continue;
            }
            let Some(rv) = self.vehicles.get_mut(&vid) else {
                continue;
            };

            // Never overwrite transform while the local player is the DRIVER (`seat_idx == 0`) of
            // this exact synced vehicle! Passengers (`seat_idx > 0`) MUST receive driver updates.
            if local_is_driver && local_veh_ptr == Some(rv.veh_ptr) {
                if rv.damage_proof {
                    // Our car now: the engine's own damage applies again.
                    // SAFETY: live tracked car on the script thread; verified RVA.
                    unsafe { engine_set_ped_invincible(base, cv, rv.veh_ptr, false) };
                    rv.damage_proof = false;
                    crate::diag_log::log("car_damage_proof", &format!("vid={} on=false", vid.0));
                }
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
                let anchor_at = match self.veh_timeline.render_ms {
                    Some(ms) => self.veh_timeline.at(ms),
                    None => now,
                };
                rv.interp.reset_to(
                    anchor_at,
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

            // Server timeline: stamp each snapshot with the server time it was relayed at and
            // render at the transport's smooth render clock (no frame-time jitter, no rotation
            // deadzone steps). Falls back to the local timeline before the first stamp.
            let stamp = self.veh_timeline.stamps.get(&vid).copied();
            let sampled = match (stamp, self.veh_timeline.render_ms) {
                (Some(ms), Some(render_ms)) => {
                    let at = self.veh_timeline.at(ms);
                    let render_at = self.veh_timeline.at(render_ms);
                    rv.interp.push_server_sample(
                        at,
                        st.pos,
                        st.rot_quat,
                        st.vel,
                        st.ang_vel,
                        st.steer_angle,
                        Duration::from_millis(self.veh_timeline.interval_ms),
                    );
                    rv.interp.sample_at(render_at, 0.0)
                }
                _ => {
                    rv.interp
                        .push(now, st.pos, st.rot_quat, st.vel, st.ang_vel, st.steer_angle);
                    rv.interp.sample(now)
                }
            };
            let moving = st.vel.iter().map(|v| v * v).sum::<f32>() > 0.5 * 0.5;
            if moving {
                self.feel.veh_frames = self.feel.veh_frames.saturating_add(1);
                if sampled.is_some_and(|p| p.dead_reckoned) {
                    self.feel.veh_dead_reckoned = self.feel.veh_dead_reckoned.saturating_add(1);
                }
            }
            self.feel.veh_max_correction_m = self
                .feel
                .veh_max_correction_m
                .max(rv.interp.take_max_correction());
            let sampled = sampled.unwrap_or(VehicleSampledPose {
                pos: st.pos,
                rot_quat: quat_normalize(st.rot_quat),
                steer_angle: st.steer_angle,
                dead_reckoned: false,
            });
            let mut smoothed_st = st.clone();
            smoothed_st.steer_angle = sampled.steer_angle;
            unsafe { engine_apply_vehicle_visuals(base, cv, rv, &smoothed_st, state_bags) };

            let orient_delta = quat_angle_between_rad(rv.last_rot_quat, sampled.rot_quat);
            let warp = match plan_vehicle_pose_write(
                rv.last_pos,
                sampled.pos,
                orient_delta,
                read_entity_pos(rv.veh_ptr),
            ) {
                VehPoseWrite::Skip => continue,
                VehPoseWrite::Move => false,
                VehPoseWrite::Warp => {
                    self.feel.veh_warps = self.feel.veh_warps.saturating_add(1);
                    true
                }
                VehPoseWrite::Resync => {
                    self.feel.veh_resyncs = self.feel.veh_resyncs.saturating_add(1);
                    true
                }
            };
            let write_started = Instant::now();
            let old_w = read_entity_mat_w_lanes(rv.veh_ptr);
            if sampled.rot_quat.iter().all(|v| v.is_finite())
                && quat_norm_sq(sampled.rot_quat) > 0.25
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
            let write_us = write_started
                .elapsed()
                .as_micros()
                .min(u128::from(u64::MAX)) as u64;
            if car_physics == CarPhysicsMode::Wake && moving {
                // SAFETY: live remote car on the script thread; verified RVAs.
                match unsafe { drive_car_physics(base, cv, vid, rv, st.vel, st.ang_vel, now) } {
                    CarFeed::Fed => {
                        self.feel.veh_body_fed = self.feel.veh_body_fed.saturating_add(1);
                    }
                    CarFeed::Refused => {
                        self.feel.veh_body_refused = self.feel.veh_body_refused.saturating_add(1);
                    }
                    CarFeed::NoBody => {}
                }
            }
            self.feel.veh_pose_writes = self.feel.veh_pose_writes.saturating_add(1);
            self.feel.veh_pose_write_us = self.feel.veh_pose_write_us.saturating_add(write_us);
            rv.last_pos = sampled.pos;
            rv.last_rot_quat = sampled.rot_quat;
        }
        self.feel.veh_respawn_us = self.feel.veh_respawn_us.saturating_add(respawn_us);
        local_veh_ptr
    }

    /// Tracks a car that already exists in the game as server vehicle `vid` (no copy is made)
    /// and makes it a mission vehicle so the game keeps it. Returns its population type before
    /// and after.
    ///
    /// # Safety
    /// Must run on the main script tick thread with a live `veh_ptr`.
    #[allow(clippy::too_many_arguments)]
    unsafe fn track_bound_vehicle(
        &mut self,
        base: usize,
        cv: &ResolvedCombatVehicleSync,
        vid: NetEntityId,
        st: &VehicleState,
        veh_ptr: usize,
        handle: u32,
        vtable: usize,
        state_bags: &StateBagStore,
        now: Instant,
    ) -> (Option<u32>, Option<u32>) {
        let mut interp = VehicleInterpBuffer::new(st.rot_quat);
        let stamp = self.veh_timeline.stamps.get(&vid).copied();
        let interval = Duration::from_millis(self.veh_timeline.interval_ms);
        match stamp {
            Some(ms) if self.veh_timeline.render_ms.is_some() => {
                let at = self.veh_timeline.at(ms);
                interp.push_server_sample(
                    at,
                    st.pos,
                    st.rot_quat,
                    st.vel,
                    st.ang_vel,
                    st.steer_angle,
                    interval,
                );
            }
            _ => interp.push(now, st.pos, st.rot_quat, st.vel, st.ang_vel, st.steer_angle),
        }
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
                steer_seen: false,
                last_plate: String::new(),
                last_color_primary: None,
                last_color_secondary: None,
                last_body_hp: None,
                last_engine_hp: None,
                spawned_at: now,
                was_local_driver: false,
                driver_exit_grace_until: None,
                physics_fed_at: None,
                physics_checked: false,
                damage_proof: false,
            },
        );
        if let Some(rv) = self.vehicles.get_mut(&vid) {
            unsafe { engine_apply_vehicle_visuals(base, cv, rv, st, state_bags) };
        }
        unsafe { engine_make_mission_vehicle(base, cv, veh_ptr) }
    }

    /// Binds server vehicle `vid` to the car the local player drives, removing a copy of it.
    ///
    /// # Safety
    /// Must run on the main script tick thread with the live car the local player drives.
    #[allow(clippy::too_many_arguments)]
    unsafe fn bind_own_vehicle(
        &mut self,
        base: usize,
        ws: &ResolvedWorldSync,
        ext: &ResolvedExtendedSync,
        cv: &ResolvedCombatVehicleSync,
        vid: NetEntityId,
        st: &VehicleState,
        own: usize,
        state_bags: &StateBagStore,
        now: Instant,
    ) {
        let Some(handle) = read_u32_safe(own + ENTITY_HANDLE_OFF) else {
            return;
        };
        let Some(vtable) = read_usize_safe(own).filter(|&v| v >= MIN_USER_ADDR) else {
            return;
        };
        if let Some(copy) = self.vehicles.remove(&vid) {
            if is_valid_vehicle_entity(copy.veh_ptr, copy.handle, copy.vtable) {
                unsafe {
                    self.unseat_avatars_from(base, ext, cv, vid, copy.veh_ptr, now);
                    self.destroy_vehicle_fenced(base, ws, &copy);
                }
            }
            log_remote_veh_despawn(vid, &copy, "copy_of_own", now, self.vehicles.len());
        }
        self.veh_spawn_cooldown.remove(&vid);
        let (pop_before, pop_after) = unsafe {
            self.track_bound_vehicle(base, cv, vid, st, own, handle, vtable, state_bags, now)
        };
        crate::diag_log::log(
            "own_veh_bind",
            &format!(
                "vid={} handle=0x{handle:08x} pop={pop_before:?}->{pop_after:?} active={}",
                vid.raw(),
                self.vehicles.len()
            ),
        );
    }

    ///
    /// A car with someone in it is never bound: its game driver would keep pulling it away from
    /// the server's pose.
    ///
    /// # Safety
    /// Must run on the main script tick thread.
    unsafe fn try_adopt_matching_local_vehicle(
        &self,
        base: usize,
        cv: &ResolvedCombatVehicleSync,
        veh_pool_global: usize,
        model_hash: u64,
        pos: [f32; 3],
    ) -> Option<(usize, u32, usize)> {
        let mut near: Vec<(f32, usize)> = scan_veh_pool_live(veh_pool_global)
            .into_iter()
            .filter(|&(veh_ptr, m, _, _)| {
                m == model_hash && !self.vehicles.values().any(|rv| rv.veh_ptr == veh_ptr)
            })
            .map(|(veh_ptr, _, vpos, _)| (dist_sq_3d(vpos, pos), veh_ptr))
            .filter(|&(d2, _)| d2 <= ADOPT_MATCH_RADIUS_M * ADOPT_MATCH_RADIUS_M)
            .collect();
        near.sort_by(|a, b| a.0.total_cmp(&b.0));
        let veh_ptr = near.into_iter().map(|(_, p)| p).find(|&p| {
            // Seats that cannot be read (signature missing) keep the old behaviour.
            let occupied = unsafe { read_vehicle_seat_occupants(base, cv, p) }
                .is_some_and(|seats| !seats_all_empty(&seats));
            if occupied {
                crate::diag_log::log(
                    "remote_veh_adopt_skip",
                    &format!(
                        "handle=0x{:08x} reason=occupied",
                        read_u32_safe(p + ENTITY_HANDLE_OFF).unwrap_or(0)
                    ),
                );
            }
            !occupied
        })?;
        let handle = read_u32_safe(veh_ptr + ENTITY_HANDLE_OFF)?;
        let vtable = read_usize_safe(veh_ptr).filter(|&v| v >= MIN_USER_ADDR)?;
        Some((veh_ptr, handle, vtable))
    }

    /// Removes cars of another model that stand on a server car's spot with nobody in them, so
    /// its copy does not spawn inside one and pop up (v10.16). Spares the local player's car, its
    /// last [`RECENT_LOCAL_VEHICLES`] cars, every car we track or just shared, and mission cars.
    ///
    /// # Safety
    /// Must run on the main script tick thread.
    #[allow(clippy::too_many_arguments)]
    unsafe fn remove_spawn_blockers(
        &mut self,
        base: usize,
        ws: &ResolvedWorldSync,
        cv: &ResolvedCombatVehicleSync,
        veh_pool_global: usize,
        vid: NetEntityId,
        model_hash: u64,
        pos: [f32; 3],
        local_veh_ptr: Option<usize>,
    ) {
        let cars: Vec<(usize, u64, [f32; 3])> = scan_veh_pool_live(veh_pool_global)
            .into_iter()
            .map(|(p, m, vpos, _)| (p, m, vpos))
            .collect();
        let blockers = spawn_blockers(&cars, model_hash, pos, |p| {
            local_veh_ptr == Some(p)
                || self.vehicles.values().any(|rv| rv.veh_ptr == p)
                || self.promoted_local_vehs.contains_key(&p)
                || self.seat_fence.holds(p)
                || self.seat_fence.is_parked(p)
                || read_u32_safe(p + ENTITY_HANDLE_OFF)
                    .is_none_or(|h| self.recent_local_vehs.contains(&h))
        });
        for (veh_ptr, model, dist) in blockers.into_iter().take(SPAWN_BLOCKERS_MAX) {
            let pop = read_u32_safe(veh_ptr + ENTITY_POP_FLAGS_OFF).map(entity_pop_type);
            let empty = unsafe { read_vehicle_seat_occupants(base, cv, veh_ptr) }
                .is_some_and(|seats| seats_all_empty(&seats));
            if !empty || pop.is_none_or(|p| p == VEH_POP_TYPE_MISSION) {
                continue;
            }
            let handle = read_u32_safe(veh_ptr + ENTITY_HANDLE_OFF).unwrap_or(0);
            unsafe { engine_destroy_vehicle(base, ws, veh_ptr) };
            crate::diag_log::log(
                "remote_veh_blocker_removed",
                &format!(
                    "vid={} handle=0x{handle:08x} model=0x{model:016x} pop={pop:?} dist={dist:.1}",
                    vid.raw()
                ),
            );
        }
    }
}

/// A car of another model this close to a server car's spot blocks its copy (vimp: the copy
/// spawns inside it and pops up about 1 m).
pub const SPAWN_BLOCKER_RADIUS_M: f32 = 3.0;
/// At most this many blockers are removed for one copy.
const SPAWN_BLOCKERS_MAX: usize = 2;
/// The local player's last cars kept safe from every removal.
pub const RECENT_LOCAL_VEHICLES: usize = 8;

/// The cars (`ptr, model, pos`) of another model than `model` within [`SPAWN_BLOCKER_RADIUS_M`]
/// of `pos` that `spare` does not keep, nearest first, with their distance.
pub fn spawn_blockers(
    cars: &[(usize, u64, [f32; 3])],
    model: u64,
    pos: [f32; 3],
    spare: impl Fn(usize) -> bool,
) -> Vec<(usize, u64, f32)> {
    let mut out: Vec<(usize, u64, f32)> = cars
        .iter()
        .filter(|&&(_, m, _)| m != model)
        .map(|&(p, m, vpos)| (p, m, dist_sq_3d(vpos, pos).sqrt()))
        .filter(|&(p, _, d)| d <= SPAWN_BLOCKER_RADIUS_M && !spare(p))
        .collect();
    out.sort_by(|a, b| a.2.total_cmp(&b.2));
    out
}

/// Puts `handle` first in the local player's recent cars, keeping [`RECENT_LOCAL_VEHICLES`].
pub fn note_recent_local_vehicle(ring: &mut VecDeque<u32>, handle: u32) {
    if handle == 0 || ring.front() == Some(&handle) {
        return;
    }
    ring.retain(|&h| h != handle);
    ring.push_front(handle);
    ring.truncate(RECENT_LOCAL_VEHICLES);
}

/// The game's new-vehicle table: offset in the world entity manager, its size on this build, and
/// the count at which new remote cars wait (vimp holds at 60 of 100).
const NEW_VEH_TABLE_OFF: usize = 0x3290;
const NEW_VEH_TABLE_CAPACITY: u32 = 100;
pub const NEW_VEH_TABLE_HOLD_AT: u32 = 60;

/// How many vehicles the game's new-vehicle table lists; None when the manager is unknown,
/// unreadable or not laid out as on this build.
///
/// # Safety
/// Reads game memory through guarded reads only.
unsafe fn read_new_vehicle_table(base: usize, cv: &ResolvedCombatVehicleSync) -> Option<u32> {
    let mgr = read_usize_safe(base + cv.world_entity_mgr?)?;
    if !is_plausible_user_ptr(mgr) {
        return None;
    }
    let cap = read_u32_safe(mgr + NEW_VEH_TABLE_OFF)?;
    let count = read_u32_safe(mgr + NEW_VEH_TABLE_OFF + 4)?;
    (cap == NEW_VEH_TABLE_CAPACITY && count <= cap).then_some(count)
}

/// A new car may be made: the table is unknown, or holds fewer than [`NEW_VEH_TABLE_HOLD_AT`].
pub fn new_vehicle_table_has_room(count: Option<u32>) -> bool {
    count.is_none_or(|c| c < NEW_VEH_TABLE_HOLD_AT)
}

/// The longest a teleport's landing is watched.
pub const LANDING_GUARD_MAX: Duration = Duration::from_secs(20);
/// The player counts as landed once it has stayed up this long.
pub const LANDING_SETTLE: Duration = Duration::from_secs(3);
/// Dropping this far below the spot (and the ground under it) is a fall through the world.
pub const LANDING_FALL_M: f32 = 3.0;
/// Standing this far above the spot means the engine pushed the player out of something it
/// overlapped, up onto a roof (seen live at the airport on 2026-12-11: z 15.6 for a spot at 10.2).
pub const LANDING_RISE_M: f32 = 2.0;
/// How many times a player pushed up onto a roof is moved to the fallback spot. More than once:
/// the model swap that follows the Creator recreated the ped where it stood, on the roof (19:12Z).
pub const LANDING_RISE_TRIES: u32 = 3;

/// After a teleport the area may not be streamed in yet: a respawn 2 km away fell through the
/// world and kept falling until the anticheat kicked the player (12:59Z). Until the player has
/// stood for [`LANDING_SETTLE`], a fall below the spot puts it back there with no speed, which
/// gives the streaming time to load the ground.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LandingGuard {
    pub target: [f32; 3],
    pub heading: f32,
    pub started: Instant,
    pub stable_since: Option<Instant>,
    pub put_backs: u32,
    /// A spot known to be clear, used if the player ends up on top of something.
    pub fallback: Option<([f32; 3], f32)>,
    /// Moves to the fallback spot so far (at most [`LANDING_RISE_TRIES`]).
    pub rise_put_backs: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LandingAction {
    /// Fell through: put the player back on the spot.
    PutBack,
    Wait,
    /// Stood long enough: landed.
    Done,
    /// Watched too long: stop.
    GiveUp,
}

impl LandingGuard {
    pub fn new(target: [f32; 3], heading: f32, now: Instant) -> Self {
        Self {
            target,
            heading,
            started: now,
            stable_since: None,
            put_backs: 0,
            fallback: None,
            rise_put_backs: 0,
        }
    }

    /// One tick: the player's height and the ground the engine finds under the spot, if any.
    pub fn step(&mut self, ped_z: f32, ground_z: Option<f32>, now: Instant) -> LandingAction {
        if now.saturating_duration_since(self.started) >= LANDING_GUARD_MAX {
            return LandingAction::GiveUp;
        }
        // Ground above the spot is a roof or a floor over it: the spot itself is the floor.
        let floor = ground_z.map_or(self.target[2], |g| g.min(self.target[2])) - LANDING_FALL_M;
        if ped_z.is_finite()
            && ped_z > self.target[2] + LANDING_RISE_M
            && self.rise_put_backs < LANDING_RISE_TRIES
            && let Some((spot, heading)) = self.fallback
        {
            self.target = spot;
            self.heading = heading;
            self.stable_since = None;
            self.rise_put_backs += 1;
            self.put_backs = self.put_backs.saturating_add(1);
            return LandingAction::PutBack;
        }
        if !ped_z.is_finite() || ped_z < floor {
            self.stable_since = None;
            self.put_backs = self.put_backs.saturating_add(1);
            return LandingAction::PutBack;
        }
        let since = *self.stable_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= LANDING_SETTLE {
            LandingAction::Done
        } else {
            LandingAction::Wait
        }
    }
}

/// The model hash of a live vehicle (`0` reads as none).
fn read_vehicle_model_hash(veh: usize) -> Option<u64> {
    let model_info = read_usize_safe(veh + 0x20)
        .map(|p| untag_ptr(p as u64))
        .filter(|&p| p >= MIN_USER_ADDR && is_readable_range(p + 0x60, 8))?;
    let hash = unsafe { std::ptr::read_unaligned((model_info + 0x60) as *const u64) };
    (hash != 0).then_some(hash)
}

/// Whether server vehicle `vid` is the car the local player drives (`car_model`, `car_pos`):
/// the id it drives under, or a car this player owns of that model right there (the server
/// made it from this client's state before the client learnt its id).
pub fn is_own_driven_vehicle(
    vid: NetEntityId,
    st: &VehicleState,
    local_veh_net_id: NetEntityId,
    local_player_id: Option<PlayerId>,
    car_model: Option<u64>,
    car_pos: Option<[f32; 3]>,
) -> bool {
    if st.model == 0 || car_model != Some(st.model) {
        return false;
    }
    (vid.is_valid() && vid == local_veh_net_id)
        || (local_player_id.is_some_and(|p| p.is_valid() && p == st.owner)
            && car_pos.is_some_and(|p| {
                dist_sq_3d(p, st.pos) <= OWN_VEH_BIND_RADIUS_M * OWN_VEH_BIND_RADIUS_M
            }))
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
        let Some(model_hash) = read_vehicle_model_hash(veh) else {
            continue;
        };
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
#[allow(clippy::too_many_arguments)]
pub fn should_sweep_ambient_vehicle(
    veh_ptr: usize,
    local_veh_ptr: Option<usize>,
    last_local_veh: Option<(usize, Instant)>,
    is_tracked_remote: bool,
    is_recently_promoted: bool,
    is_recent_local: bool,
    dist_sq_to_local: f32,
    now: Instant,
) -> bool {
    const LOCAL_EXIT_SWEEP_GRACE: Duration = Duration::from_secs(5);
    if local_veh_ptr == Some(veh_ptr)
        || is_tracked_remote
        || is_recently_promoted
        || is_recent_local
    {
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

/// A remote walker whose network height stays this far (m) from where the engine holds it is moved
/// to the network height: a car roof or a ledge its copy did not climb (v10.17).
pub const PED_HEIGHT_OFF_M: f32 = 0.45;
/// How long the height must stay off before the ped is moved.
const PED_HEIGHT_OFF_FOR: Duration = Duration::from_millis(400);
/// A second move up this soon after the last one means this client has no surface there (the
/// engine dropped the ped again) ...
const PED_HEIGHT_NO_SURFACE_WINDOW: Duration = Duration::from_secs(2);
/// ... and the ped stays on this client's ground that long. Holding it in the air instead was
/// tried (live 2026-12-10): the engine plays its fall and lands it in a ragdoll.
const PED_HEIGHT_NO_SURFACE_HOLD: Duration = Duration::from_secs(10);
/// A move down (the copy stands on something the sender does not) at most this often: the engine
/// pushes a ped out of whatever it is placed in.
const PED_HEIGHT_DOWN_EVERY: Duration = Duration::from_secs(2);
/// Upward speed (m/s) that marks a jump. Walking up stairs stays well below it. A jump's height
/// is not copied (written heights made the engine play a fall and a ragdoll landing, live
/// 2026-12-10); it only keeps the rules above from moving the ped mid-jump.
pub const PED_JUMP_UP_SPEED_MPS: f32 = 2.5;
/// A jump counts as landed once its vertical speed is this small (m/s) again ...
const PED_JUMP_LANDED_VZ_MPS: f32 = 0.5;
/// ... after it fell faster than this (m/s), or once it is this old (a jump onto a ledge barely
/// falls).
const PED_JUMP_FELL_VZ_MPS: f32 = -1.0;
const PED_JUMP_LEDGE_AFTER: Duration = Duration::from_millis(800);
/// The first frames of a jump can still read a small speed: never landed sooner.
const PED_JUMP_MIN: Duration = Duration::from_millis(250);
/// The longest a jump lasts.
const PED_JUMP_MAX: Duration = Duration::from_millis(1500);
/// A placed height is written only when the engine has the ped further off than this (m).
const PED_HEIGHT_WRITE_EPS_M: f32 = 0.03;

/// How a remote walker's height is drawn this frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PedHeightAction {
    /// Keep the height the engine gives it, so its feet stay on this client's ground.
    Ground,
    /// Move it to the network height once (the height stayed off).
    Place,
    /// More than [`GROUND_Z_PRESERVE_THRESHOLD_M`] off: snap there (a teleport, a fall).
    Snap,
}

/// Height rules for one remote walker (v10.17). The engine keeps a ped on the ground it stands
/// on here, and our ground rule kept that height up to 2.5 m away from the network one, so a
/// player standing on a car roof was drawn on the ground beside it.
#[derive(Clone, Copy, Debug, Default)]
pub struct PedHeightFollow {
    off_since: Option<Instant>,
    last_up_place: Option<Instant>,
    last_down_place: Option<Instant>,
    /// No surface on this client where the sender stands: no move up until then.
    up_blocked_until: Option<Instant>,
    /// A jump in progress: when it started, and whether it fell yet.
    jump: Option<(Instant, bool)>,
}

impl PedHeightFollow {
    pub fn is_jumping(&self) -> bool {
        self.jump.is_some()
    }

    /// Whether moves up are held off because this client has no surface there.
    pub fn up_blocked(&self, now: Instant) -> bool {
        self.up_blocked_until.is_some_and(|t| now < t)
    }

    /// The height to draw the ped at this frame and how. `engine_z` is where the engine has it,
    /// `net_z` / `net_vz` the network height and vertical speed.
    pub fn step(
        &mut self,
        engine_z: f32,
        net_z: f32,
        net_vz: f32,
        now: Instant,
    ) -> (f32, PedHeightAction) {
        let (ground_z, snapped) = resolve_on_foot_ground_z(engine_z, net_z);
        if snapped {
            *self = Self::default();
            return (ground_z, PedHeightAction::Snap);
        }
        let vz = if net_vz.is_finite() { net_vz } else { 0.0 };

        if vz > PED_JUMP_UP_SPEED_MPS && !matches!(self.jump, Some((_, false))) {
            self.jump = Some((now, false));
        }
        if let Some((started, fell)) = self.jump.as_mut() {
            if vz < PED_JUMP_FELL_VZ_MPS {
                *fell = true;
            }
            let age = now.saturating_duration_since(*started);
            let landed = age >= PED_JUMP_MIN
                && vz.abs() < PED_JUMP_LANDED_VZ_MPS
                && (*fell || age >= PED_JUMP_LEDGE_AFTER);
            if landed || age >= PED_JUMP_MAX {
                self.jump = None;
            }
            self.off_since = None;
            return (engine_z, PedHeightAction::Ground);
        }

        let off = net_z - engine_z;
        if off.abs() <= PED_HEIGHT_OFF_M {
            self.off_since = None;
            return (engine_z, PedHeightAction::Ground);
        }
        let since = *self.off_since.get_or_insert(now);
        if now.saturating_duration_since(since) < PED_HEIGHT_OFF_FOR {
            return (engine_z, PedHeightAction::Ground);
        }
        if off > 0.0 {
            self.off_since = None;
            if self.up_blocked(now) {
                return (engine_z, PedHeightAction::Ground);
            }
            let again = self
                .last_up_place
                .is_some_and(|t| now.saturating_duration_since(t) < PED_HEIGHT_NO_SURFACE_WINDOW);
            if again {
                self.up_blocked_until = Some(now + PED_HEIGHT_NO_SURFACE_HOLD);
                return (engine_z, PedHeightAction::Ground);
            }
            self.last_up_place = Some(now);
            return (net_z, PedHeightAction::Place);
        }
        let due = self
            .last_down_place
            .is_none_or(|t| now.saturating_duration_since(t) >= PED_HEIGHT_DOWN_EVERY);
        if due {
            self.off_since = None;
            self.last_down_place = Some(now);
            return (net_z, PedHeightAction::Place);
        }
        (engine_z, PedHeightAction::Ground)
    }
}

/// How a remote car's pose is written this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VehPoseWrite {
    /// Nothing moved and the engine still has the car where we left it.
    Skip,
    /// A normal move from where the car is.
    Move,
    /// A teleport: the target jumped more than 4 m in one frame.
    Warp,
    /// A teleport: the engine moved the car's body more than 1 m away from our last write.
    Resync,
}

/// Plans a remote car's pose write from where we last put it (`last_written`), where it should be
/// now (`target`), its turn since then, and where the engine has it right now (`engine_pos`).
#[inline]
pub fn plan_vehicle_pose_write(
    last_written: [f32; 3],
    target: [f32; 3],
    orient_delta_rad: f32,
    engine_pos: Option<[f32; 3]>,
) -> VehPoseWrite {
    let step_sq = dist_sq_3d(last_written, target);
    let parked = step_sq < 0.0001 && orient_delta_rad < 0.001;
    let body_off = engine_pos.is_some_and(|live| {
        let off_sq = dist_sq_3d(live, last_written);
        if !off_sq.is_finite() || off_sq <= VEH_BODY_RESYNC_DIST_SQ {
            return false;
        }
        // A parked car settling onto the ground below (or out of it above) where it was stored
        // is not stuck: only a sideways push or a fall without end is.
        let side_sq = dist_sq_2d(live, last_written);
        !(parked
            && side_sq <= VEH_BODY_RESYNC_DIST_SQ
            && (live[2] - last_written[2]).abs() <= VEH_PARKED_SETTLE_DZ_M)
    });
    if step_sq > PED_PORTAL_WARP_DIST_SQ {
        VehPoseWrite::Warp
    } else if body_off {
        VehPoseWrite::Resync
    } else if parked {
        VehPoseWrite::Skip
    } else {
        VehPoseWrite::Move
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

/// An entity's heading from its matrix, with the formula the sender uses for its own ped.
fn read_entity_heading(entity: usize) -> Option<f32> {
    if entity < MIN_USER_ADDR {
        return None;
    }
    let m44 = read_f32_safe(entity + 0x44)?;
    let m54 = read_f32_safe(entity + 0x54)?;
    let heading = m44.atan2(m54);
    heading.is_finite().then_some(heading)
}

/// Standing avatars whose heading was set directly because turn tasks left them facing away.
static AVATAR_TURN_SNAPS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Remote walker height events logged so far (jumps, pins, places).
static AVATAR_HEIGHT_EVENTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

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

/// What the Creator and the QA model sweep read about a ped model from its model record,
/// without creating a ped.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PedModelProbe {
    /// The record is a ped model (not a vehicle or an object).
    pub is_ped: bool,
    /// The record's gender hash is not the male one.
    pub female: bool,
    /// Enabled outfit presets the model ships with.
    pub outfit_presets: usize,
    /// `+0x110` locomotion archetype group (`0x257E5BAC` jason, `0x900743E9` generic male).
    pub loco_group: u32,
    /// `+0x118` character identity (`jason`, `lucia`, `gen_male`, ...).
    pub identity: u32,
}

/// Reads [`PedModelProbe`] for `model_key`; `None` when the game has no such model.
///
/// # Safety
/// Main script tick thread only, while `title` is valid.
pub unsafe fn probe_ped_model(title: DiscoveredTitle, model_key: u64) -> Option<PedModelProbe> {
    const GENDER_OFF: usize = 0x264;
    const GENDER_MALE: u32 = 0xF6A7_0676;
    const IDENTITY_GEN_FEMALE: u32 = 0x8543_9F41;
    const IDENTITY_LUCIA: u32 = 0x2FE5_AF54;
    let ws = title.world_sync?;
    let (info, _fw, mtype) =
        unsafe { engine_get_model_info_from_hash(title.base, &ws, model_key) }?;
    let mut probe = PedModelProbe {
        is_ped: mtype == MODEL_TYPE_PED,
        ..PedModelProbe::default()
    };
    if !probe.is_ped {
        return Some(probe);
    }
    let gender = read_u32_safe(info + GENDER_OFF).unwrap_or(0);
    probe.loco_group = read_u32_safe(info + 0x110).unwrap_or(0);
    probe.identity = read_u32_safe(info + 0x118).unwrap_or(0);
    // Game characters carry `gen_female` / `lucia` as identity; the gender hash is 0 on them.
    probe.female = matches!(probe.identity, IDENTITY_GEN_FEMALE | IDENTITY_LUCIA)
        || (gender != 0 && gender != GENDER_MALE);
    if let Some(list_rva) = title.world_3d_sync.metaped_model_outfit_list {
        probe.outfit_presets =
            unsafe { engine_model_outfit_hashes(title.base, list_rva, model_key) }.len();
    }
    Some(probe)
}

/// Enabled outfit preset hashes of a ped model, in engine order.
///
/// # Safety
/// `base + list_rva` must be the resolved `metaped_model_outfit_list` function. Main thread only.
unsafe fn engine_model_outfit_hashes(base: usize, list_rva: usize, model_key: u64) -> Vec<u32> {
    type ListFn = unsafe extern "C" fn(u64) -> *const u8;
    let f: ListFn = unsafe { std::mem::transmute(base + list_rva) };
    let list = untag_ptr(unsafe { f(model_key) } as u64);
    if !is_plausible_user_ptr(list) {
        return Vec::new();
    }
    let Some(count) = read_u32_safe(list + 0x04).filter(|&n| n > 0 && n <= 64) else {
        return Vec::new();
    };
    let Some(entries) = read_usize_safe(list + 0x08)
        .map(|p| untag_ptr(p as u64))
        .filter(|&p| is_plausible_user_ptr(p))
    else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count as usize {
        let entry = entries + i * 0x20;
        let enabled = read_u8_safe(entry + 0x18).unwrap_or(0) != 0;
        if let Some(hash) = read_u32_safe(entry).filter(|&h| h != 0)
            && enabled
        {
            out.push(hash);
        }
    }
    out
}

/// Builds the var12 key for a fixed outfit preset of `model_key` instead of letting the engine
/// roll a random one on every spawn (random clothes, sunglasses, a different look on rejoin, and
/// a different look for the same player on every client). `preset_index` wraps.
///
/// # Safety
/// Main thread only. `fw_model_id` must belong to `model_key`.
unsafe fn engine_pinned_ped_variation(
    base: usize,
    w3d: &ResolvedWorld3dSync,
    fw_model_id: u32,
    model_key: u64,
    preset_index: usize,
) -> Option<[u8; 12]> {
    let list_rva = w3d.metaped_model_outfit_list?;
    let outfits = unsafe { engine_model_outfit_hashes(base, list_rva, model_key) };
    if outfits.is_empty() {
        return None;
    }
    let outfit_hash = outfits[preset_index % outfits.len()];
    unsafe { engine_outfit_ped_variation(base, w3d, fw_model_id, outfit_hash) }
}

/// The variation of `fw_model_id` dressed in `outfit_hash` (a preset, or the outfit a random
/// variation picked): the same key the engine's own picker builds, so every client that builds
/// it from the synced hash sees the same clothes.
///
/// # Safety
/// Main thread only.
unsafe fn engine_outfit_ped_variation(
    base: usize,
    w3d: &ResolvedWorld3dSync,
    fw_model_id: u32,
    outfit_hash: u32,
) -> Option<[u8; 12]> {
    let build_rva = w3d.metaped_build_var12_outfit?;
    if outfit_hash == 0 {
        return None;
    }
    type BuildFn = unsafe extern "C" fn(*mut u8, u32, u32) -> *mut u8;
    let build: BuildFn = unsafe { std::mem::transmute(base + build_rva) };
    let mut key = Var12Aligned([0u8; 16]);
    unsafe { build(key.0.as_mut_ptr(), fw_model_id, outfit_hash) };
    // Same post-step the engine's own picker performs after building the key.
    key.0[9] |= 2;
    let mut var12 = [0u8; 12];
    var12.copy_from_slice(&key.0[..12]);
    Some(var12)
}

/// Pinned preset 0 of `model_key`, falling back to the engine's default/random variation.
///
/// # Safety
/// Main thread only. `fw_model_id` must belong to `model_key`.
unsafe fn engine_start_ped_variation(
    base: usize,
    ws: &ResolvedWorldSync,
    ext_random_rva: Option<usize>,
    w3d: &ResolvedWorld3dSync,
    fw_model_id: u32,
    model_key: u64,
) -> [u8; 12] {
    if let Some(var12) =
        unsafe { engine_pinned_ped_variation(base, w3d, fw_model_id, model_key, 0) }
    {
        return var12;
    }
    let mut var12 = unsafe { engine_gen_default_ped_variation(base, ws, fw_model_id) };
    if var12_needs_random_outfit(&var12)
        && let Some(rand_rva) = ext_random_rva
    {
        var12 = unsafe { engine_gen_random_ped_variation(base, rand_rva, fw_model_id) };
    }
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
    resolve_ped_comp(
        base,
        ext,
        ped_handle,
        PED_COMP_PHYSICS_SLOT,
        PED_PHYSICS_VEL_OFF + 16,
    )
}

/// Resolves the ped's ECS component in `slot` whose pool elements are at least `min_elem_size`
/// bytes.
fn resolve_ped_comp(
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
    if stride <= slot || map_ptr < MIN_USER_ADDR || pools_ptr < MIN_USER_ADDR {
        return None;
    }
    let slot_addr = map_ptr.saturating_add((ped_idx * stride + slot) * 2);
    let comp_idx = read_u16_safe(slot_addr).filter(|&idx| idx != 0xffff)?;
    let pool_base = read_usize_safe(pools_ptr + slot * 16)
        .map(|p| untag_ptr(p as u64))
        .unwrap_or(0);
    let elem_size = read_usize_safe(pools_ptr + slot * 16 + 8).unwrap_or(0);
    if pool_base < MIN_USER_ADDR || elem_size < min_elem_size {
        return None;
    }
    Some(pool_base.saturating_add(usize::from(comp_idx) * elem_size))
}

/// Reads live `[vx, vy, vz]` velocity from `PED_COMP_PHYSICS` (`0x32`, `+0x620`) so FiveM
/// `NetBlenderPedNetworkVelocity` can preserve live engine `curVel.z` (gravity/stairs/curbs).
fn read_ped_velocity(base: usize, ext: &ResolvedExtendedSync, ped_handle: u32) -> Option<[f32; 3]> {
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

/// Component slots the engine uses without checking in the calls we make on remote peds (atlas
/// 16.2, vimp item 4): task giving (0x03, 0x40), clearing tasks (0x12), clothing (0x07), health
/// (0x18: the ped type's slot byte at +0x4D of its entry in the type table, read live) and the
/// task part behind knock-outs and ragdolls (0x46). Far, simplified peds lack some of them, and
/// those calls then crash. Live scan 2026-12-10: ambient peds 20-360 m away lacked 0x40 and 0x46
/// (and physics, 0x32); our avatars had all of them.
pub const PED_GUARD_SLOTS: [(usize, &str); 6] = [
    (0x03, "task"),
    (0x07, "clothing"),
    (0x12, "clear_tasks"),
    (0x18, "health"),
    (0x40, "config"),
    (0x46, "task_part"),
];
/// How often (ticks) each remote ped's guard components are checked.
const PED_GUARD_EVERY: u64 = 15;

/// Which [`PED_GUARD_SLOTS`] `ped_handle` lacks (bit `i` = slot `i`); `None` when the component
/// tables are not resolved or not readable (never blocks then).
fn missing_ped_guard_slots(base: usize, ext: &ResolvedExtendedSync, ped_handle: u32) -> Option<u8> {
    let (Some(stride_rva), Some(map_rva)) = (ext.ped_comp_stride, ext.ped_comp_map) else {
        return None;
    };
    let stride = read_u32_safe(base + stride_rva)? as usize;
    let map = untag_ptr(read_u64_safe(base + map_rva)?);
    if map == 0 || PED_GUARD_SLOTS.iter().any(|&(slot, _)| slot >= stride) {
        return None;
    }
    let row = map.checked_add((ped_handle & 0x1_ffff) as usize * stride * 2)?;
    let mut missing = 0u8;
    for (bit, &(slot, _)) in PED_GUARD_SLOTS.iter().enumerate() {
        if read_u16_safe(row + slot * 2)? == 0xffff {
            missing |= 1 << bit;
        }
    }
    Some(missing)
}

/// The names of the guard components in `missing`, for the log.
pub fn ped_guard_slot_names(missing: u8) -> String {
    PED_GUARD_SLOTS
        .iter()
        .enumerate()
        .filter(|(bit, _)| missing & (1 << bit) != 0)
        .map(|(_, (_, name))| *name)
        .collect::<Vec<_>>()
        .join(",")
}

unsafe fn engine_destroy_ped(base: usize, ws: &ResolvedWorldSync, ped: usize) {
    // An emote clip helper bound to this ped must stop before the ped goes away.
    unsafe { crate::emote_clip::release_for_ped(ped) };
    type DestroyFn = unsafe extern "C" fn(*mut u8);
    let f: DestroyFn = unsafe { std::mem::transmute(base + ws.ped_destroy_wrapper) };
    unsafe { f(ped as *mut u8) };
}

/// Engine-walk share for one frame: how far the engine moved the ped along the direction its
/// network position moved since our last write, and how far that network position moved (m).
/// Only forward progress counts, so collision push-back out of a wall the network path runs
/// through no longer reads as walking.
fn engine_walk_step(
    last_written: [f32; 3],
    engine_pos: [f32; 3],
    last_net: [f32; 3],
    net_pos: [f32; 3],
) -> (f32, f32) {
    let net = [net_pos[0] - last_net[0], net_pos[1] - last_net[1]];
    let eng = [
        engine_pos[0] - last_written[0],
        engine_pos[1] - last_written[1],
    ];
    let net_step = net[0].hypot(net[1]);
    if !net_step.is_finite() || net_step < 1e-4 {
        return (0.0, 0.0);
    }
    let forward = ((eng[0] * net[0] + eng[1] * net[1]) / net_step).max(0.0);
    (if forward.is_finite() { forward } else { 0.0 }, net_step)
}

/// Where a ped sits, read from its vehicle component (`PED_COMP_VEHICLE_SLOT`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PedSeatState {
    /// The component could not be read, or it does not belong to this ped.
    Unknown,
    OnFoot,
    /// Seated in `veh`; `comp` is the ped's vehicle component.
    InVehicle {
        comp: usize,
        veh: usize,
    },
}

/// Classifies raw ped vehicle-component fields: the back pointer to the ped (`+0x8`), the flags
/// byte (`+0x10`) and the vehicle pointer (`+0x898`).
pub fn classify_ped_seat(
    comp: usize,
    ped_back_ptr: u64,
    ped_ptr: usize,
    flags: u8,
    veh_raw: u64,
) -> PedSeatState {
    if comp < MIN_USER_ADDR || untag_ptr(ped_back_ptr) != ped_ptr {
        return PedSeatState::Unknown;
    }
    let veh = untag_ptr(veh_raw);
    if flags & PED_IN_VEHICLE_BIT == 0 || veh < MIN_USER_ADDR {
        return PedSeatState::OnFoot;
    }
    PedSeatState::InVehicle { comp, veh }
}

fn read_ped_seat_state(
    base: usize,
    ext: &ResolvedExtendedSync,
    ped_ptr: usize,
    ped_handle: u32,
) -> PedSeatState {
    let Some(comp) = resolve_ped_comp(
        base,
        ext,
        ped_handle,
        PED_COMP_VEHICLE_SLOT,
        PED_VEHICLE_COMP_MIN_SIZE,
    ) else {
        return PedSeatState::Unknown;
    };
    match (
        read_u64_safe(comp + 8),
        read_u8_safe(comp + PED_VEHICLE_FLAGS_OFF),
        read_u64_safe(comp + PED_VEHICLE_PTR_OFF),
    ) {
        (Some(back), Some(flags), Some(veh)) => classify_ped_seat(comp, back, ped_ptr, flags, veh),
        _ => PedSeatState::Unknown,
    }
}

/// What [`engine_unseat_ped_now`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnseatOutcome {
    /// The ped was not in a vehicle.
    OnFoot,
    /// Taken out of its vehicle.
    Unseated,
    /// The engine call ran but the ped still sits in the vehicle.
    StillSeated,
    /// Seated in a vehicle not known to be alive; left alone, since the call reads the vehicle.
    VehicleGone,
    /// The ped's vehicle component could not be read.
    Unknown,
    /// `ped_set_out_of_vehicle` is missing from the signatures file.
    Unavailable,
}

impl UnseatOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OnFoot => "on_foot",
            Self::Unseated => "unseated",
            Self::StillSeated => "still_seated",
            Self::VehicleGone => "vehicle_gone",
            Self::Unknown => "unknown",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Decides whether the instant warp-out may run, returning the ped's vehicle component.
pub fn plan_unseat(
    state: PedSeatState,
    vehicle_alive: bool,
    have_fn: bool,
) -> Result<usize, UnseatOutcome> {
    match state {
        PedSeatState::Unknown => Err(UnseatOutcome::Unknown),
        PedSeatState::OnFoot => Err(UnseatOutcome::OnFoot),
        PedSeatState::InVehicle { .. } if !vehicle_alive => Err(UnseatOutcome::VehicleGone),
        PedSeatState::InVehicle { .. } if !have_fn => Err(UnseatOutcome::Unavailable),
        PedSeatState::InVehicle { comp, .. } => Ok(comp),
    }
}

/// Takes a ped out of its vehicle at once with the engine's own instant warp-out, the way the
/// game does it: seat-change state reset to `-1`, then `SetPedOutOfVehicle(comp, 0x4_0004_0038)`.
/// `vehicle_alive` vets the vehicle the ped sits in, since the engine call reads it. Also returns
/// the vehicle the ped was taken out of when the engine call ran (`0` otherwise): the call queues
/// a job that reads both a frame later, so neither may be deleted before [`SEAT_CHANGE_FENCE`].
///
/// # Safety
/// Must run on the main script tick thread with a valid live `ped_ptr`.
unsafe fn engine_unseat_ped_now(
    base: usize,
    ext: &ResolvedExtendedSync,
    cv: &ResolvedCombatVehicleSync,
    ped_ptr: usize,
    ped_handle: u32,
    vehicle_alive: impl Fn(usize) -> bool,
) -> (UnseatOutcome, usize) {
    let state = read_ped_seat_state(base, ext, ped_ptr, ped_handle);
    let alive = matches!(state, PedSeatState::InVehicle { veh, .. } if vehicle_alive(veh));
    let comp = match plan_unseat(state, alive, cv.ped_set_out_of_vehicle.is_some()) {
        Ok(comp) => comp,
        Err(outcome) => return (outcome, 0),
    };
    let PedSeatState::InVehicle { veh, .. } = state else {
        return (UnseatOutcome::Unknown, 0);
    };
    let Some(rva) = cv.ped_set_out_of_vehicle else {
        return (UnseatOutcome::Unavailable, 0);
    };
    if !write_i32_safe(comp + PED_VEHICLE_SEAT_STATE_OFF, -1) {
        return (UnseatOutcome::Unknown, 0);
    }
    type SetPedOutOfVehicleFn = unsafe extern "C" fn(*mut u8, u64);
    let f: SetPedOutOfVehicleFn = unsafe { std::mem::transmute(base + rva) };
    unsafe { f(comp as *mut u8, PED_LEAVE_VEHICLE_INSTANT_FLAGS) };
    let outcome = match read_ped_seat_state(base, ext, ped_ptr, ped_handle) {
        PedSeatState::InVehicle { .. } => UnseatOutcome::StillSeated,
        _ => UnseatOutcome::Unseated,
    };
    (outcome, veh)
}

/// One `remote_veh_despawn` line per remote vehicle that leaves this client, so the time from a
/// server-side delete to the car vanishing can be measured.
fn log_remote_veh_despawn(
    vid: NetEntityId,
    rv: &RemoteVehicle,
    reason: &str,
    now: Instant,
    active: usize,
) {
    crate::diag_log::log(
        "remote_veh_despawn",
        &format!(
            "vid={} handle=0x{:08x} reason={} age_ms={} active={}",
            vid.raw(),
            rv.handle,
            reason,
            now.saturating_duration_since(rv.spawned_at).as_millis(),
            active
        ),
    );
}

/// Whether `veh_ptr` is a vehicle this client knows is alive right now: a tracked remote vehicle
/// that passes its handle/vtable check, or the local player's vehicle.
fn is_known_live_vehicle(
    vehicles: &HashMap<NetEntityId, RemoteVehicle>,
    local_veh_ptr: Option<usize>,
    veh_ptr: usize,
) -> bool {
    veh_ptr >= MIN_USER_ADDR
        && (local_veh_ptr == Some(veh_ptr)
            || vehicles.values().any(|rv| {
                rv.veh_ptr == veh_ptr && is_valid_vehicle_entity(rv.veh_ptr, rv.handle, rv.vtable)
            }))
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

/// Population type for remote cars (`CVehicleCreationParams + 0x638`, stored in the entity's flags at
/// `+0xE8` bits 18..21). `5` (random ambient, what engine parked cars use) let the population manager
/// delete server cars on its own: a parked server car vanished 3 s after the join in 3 of 7 joins
/// and came back 8 s later, and the parked cars went when the local player fell under the map or
/// died. The engine's create path special-cases `7` (mission) and the population manager leaves
/// those alone; we delete remote cars ourselves.
const VEH_POP_TYPE_MISSION: u32 = 7;

/// Entity flags word holding the population type in bits 18..21 (the previous type in 22..25).
const ENTITY_POP_FLAGS_OFF: usize = 0xE8;

/// Population type stored in an entity's `+0xE8` flags word.
#[inline]
fn entity_pop_type(flags: u32) -> u32 {
    (flags >> 18) & 0xF
}

/// Makes an engine car we bind to a server vehicle a mission car, with the game's own setter (which
/// also updates its per-type counters). Without this, a parked car the game generated at a server
/// car's spot is bound on join and then deleted by the game ~3.5 s later as its own ambient car.
/// Returns the population type before and after.
///
/// # Safety
/// Must run on the main script tick thread; `veh_ptr` was just validated as a live vehicle.
unsafe fn engine_make_mission_vehicle(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    veh_ptr: usize,
) -> (Option<u32>, Option<u32>) {
    let read = || read_u32_safe(veh_ptr + ENTITY_POP_FLAGS_OFF).map(entity_pop_type);
    let before = read();
    if before.is_none_or(|p| p == VEH_POP_TYPE_MISSION) {
        return (before, before);
    }
    let Some(rva) = cv.entity_set_pop_type else {
        return (before, before);
    };
    type SetPopTypeFn = unsafe extern "C" fn(*mut u8, u32);
    let f: SetPopTypeFn = unsafe { std::mem::transmute(base + rva) };
    unsafe { f(veh_ptr as *mut u8, VEH_POP_TYPE_MISSION) };
    (before, read())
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
    params.write_u32(0x638, VEH_POP_TYPE_MISSION);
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

/// How remote cars' physics bodies are driven (the `car_physics` switch, v10.20).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CarPhysicsMode {
    /// Pose writes only: the body sleeps and the wheels never turn.
    Off,
    /// After each pose write a moving remote car's body is woken and handed its network velocity
    /// and spin, so the engine's own physics turns its wheels and reacts to hits (vimp item 1).
    Wake,
}

fn parse_car_physics_mode(s: &str) -> Option<CarPhysicsMode> {
    match s.trim().to_ascii_lowercase().as_str() {
        "wake" | "on" => Some(CarPhysicsMode::Wake),
        "off" => Some(CarPhysicsMode::Off),
        _ => None,
    }
}

/// The `car_physics` switch: the replicated convar, else `AMERICASM_CAR_PHYSICS` (a test
/// override read once), else off.
fn car_physics_mode(state_bags: &StateBagStore) -> CarPhysicsMode {
    if let Some(BagValue::Str(s)) = state_bags.get(BagTarget::Global, "__convar:car_physics")
        && let Some(mode) = parse_car_physics_mode(s)
    {
        return mode;
    }
    static ENV: std::sync::OnceLock<Option<CarPhysicsMode>> = std::sync::OnceLock::new();
    ENV.get_or_init(|| {
        std::env::var("AMERICASM_CAR_PHYSICS")
            .ok()
            .and_then(|s| parse_car_physics_mode(&s))
    })
    .unwrap_or(CarPhysicsMode::Off)
}

/// A car's physics body as the engine keeps it: the physical component, the body, its level
/// state (`+0x156`: 1 active, 2 asleep, 3 fixed) and its collider (`+0x20`, set only while
/// active; it holds the body's velocity at `+0xD0`).
#[derive(Debug, Clone, Copy)]
struct CarBody {
    comp: usize,
    body: usize,
    state: u8,
    collider: usize,
}

const CAR_BODY_STATE_OFF: usize = 0x156;
/// A body's own collision filter: what it collides with (include flags, u32).
const CAR_BODY_INCLUDE_FLAGS_OFF: usize = 0x100;
/// Include bits an awake remote car must not have: movable props (13), plants and palms (19)
/// and a special prop group (26). Roads, buildings, cars and peds stay in.
const REMOTE_CAR_SKIP_INCLUDE: u32 = (1 << 13) | (1 << 19) | (1 << 26);

/// Takes props and plants out of a remote car body's own collision filter, so an awake copy
/// cannot knock palms and poles over. Returns the include flags before, when the body is found.
/// The model's shared filter (`[body+8]`) is left alone.
///
/// # Safety
/// Script thread; `cv.physical_comp_by_id` is the verified lookup of the running image.
unsafe fn trim_remote_car_filter(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    handle: u32,
) -> Option<u32> {
    let body = unsafe { read_car_body(base, cv, handle) }?.body;
    let at = body + CAR_BODY_INCLUDE_FLAGS_OFF;
    if !is_readable_range(at, 4) || !is_writable_range(at, 4) {
        return None;
    }
    // SAFETY: 4 bytes of the live body, checked readable and writable just above.
    let before = unsafe { (at as *const u32).read_volatile() };
    if before & REMOTE_CAR_SKIP_INCLUDE != 0 {
        // SAFETY: same field as the read above.
        unsafe { (at as *mut u32).write_volatile(before & !REMOTE_CAR_SKIP_INCLUDE) };
    }
    Some(before)
}
const CAR_BODY_COLLIDER_OFF: usize = 0x20;
const CAR_COLLIDER_VEL_OFF: usize = 0xD0;

/// # Safety
/// Script thread; `cv.physical_comp_by_id` is the verified lookup of the running image.
unsafe fn read_car_body(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    handle: u32,
) -> Option<CarBody> {
    let rva = cv.physical_comp_by_id?;
    type CompFn = unsafe extern "C" fn(u32) -> usize;
    let lookup: CompFn = unsafe { std::mem::transmute(base + rva) };
    let comp = unsafe { lookup(handle) };
    if !is_plausible_user_ptr(comp) {
        return None;
    }
    let inst = read_usize_safe(comp + 8)? & !0xF;
    if !is_plausible_user_ptr(inst) {
        return None;
    }
    let body = read_usize_safe(inst + 0x38)?;
    if !is_plausible_user_ptr(body) {
        return None;
    }
    Some(CarBody {
        comp,
        body,
        state: read_u8_safe(body + CAR_BODY_STATE_OFF)?,
        collider: read_usize_safe(body + CAR_BODY_COLLIDER_OFF).unwrap_or(0),
    })
}

/// The velocity an awake body's collider holds.
fn collider_velocity(collider: usize) -> Option<[f32; 3]> {
    if !is_plausible_user_ptr(collider) || !is_readable_range(collider + CAR_COLLIDER_VEL_OFF, 12) {
        return None;
    }
    // SAFETY: 12 bytes checked readable just above.
    Some(unsafe { std::ptr::read_unaligned((collider + CAR_COLLIDER_VEL_OFF) as *const [f32; 3]) })
}

/// Most entities of each kind one F9 capture logs.
const CAPTURE_MAX: usize = 48;

fn fmt_pos(p: Option<[f32; 3]>) -> String {
    p.map_or_else(
        || "?".to_owned(),
        |p| format!("[{:.2},{:.2},{:.2}]", p[0], p[1], p[2]),
    )
}

/// How far the engine has an entity from where we last put it (m), if both are known.
fn capture_offset(engine: Option<[f32; 3]>, written: [f32; 3]) -> String {
    engine.map_or_else(
        || "?".to_owned(),
        |e| format!("{:.2}", dist_sq_3d(e, written).sqrt()),
    )
}

impl StandaloneWorldSync {
    /// F9 capture (vimp extra 9): one log line per other player and remote car this client holds,
    /// with where we last put it against where the engine has it now and how far it is from us,
    /// so a stuck, sunk or missing copy can be told apart afterwards. Returns the lines written.
    ///
    /// # Safety
    /// Script thread, attached title; `cv` belongs to the running image.
    pub unsafe fn log_capture(
        &self,
        base: usize,
        cv: &ResolvedCombatVehicleSync,
        local_pos: Option<[f32; 3]>,
    ) -> usize {
        let dist = |p: Option<[f32; 3]>| match (p, local_pos) {
            (Some(p), Some(l)) => format!("{:.1}", dist_sq_3d(p, l).sqrt()),
            _ => "?".to_owned(),
        };
        crate::diag_log::log(
            "capture",
            &format!(
                "begin local={} players={} cars={}",
                fmt_pos(local_pos),
                self.avatars.len(),
                self.vehicles.len()
            ),
        );
        let mut lines = 1;
        let mut ids: Vec<PlayerId> = self.avatars.keys().copied().collect();
        ids.sort_by_key(|id| id.0);
        for id in ids.into_iter().take(CAPTURE_MAX) {
            let av = &self.avatars[&id];
            let engine = read_entity_pos(av.ped_ptr);
            crate::diag_log::log(
                "capture",
                &format!(
                    "player id={} handle=0x{:08x} model=0x{:x} written={} engine={} off={}m dist={}m seated={} missing_comps=0x{:x}",
                    id.0,
                    av.handle,
                    av.ped_model,
                    fmt_pos(Some(av.last_pos)),
                    fmt_pos(engine),
                    capture_offset(engine, av.last_pos),
                    dist(engine),
                    av.seated_veh.map_or_else(
                        || "no".to_owned(),
                        |(vid, seat, _)| format!("vid{}:{seat}", vid.0)
                    ),
                    av.missing_comps,
                ),
            );
            lines += 1;
        }
        let mut vids: Vec<NetEntityId> = self.vehicles.keys().copied().collect();
        vids.sort_by_key(|v| v.0);
        for vid in vids.into_iter().take(CAPTURE_MAX) {
            let rv = &self.vehicles[&vid];
            let engine = read_entity_pos(rv.veh_ptr);
            // SAFETY: script thread, verified lookup of the running image.
            let body = unsafe { read_car_body(base, cv, rv.handle) };
            let (state, vel) = body.map_or((None, None), |b| {
                (Some(b.state), collider_velocity(b.collider))
            });
            crate::diag_log::log(
                "capture",
                &format!(
                    "car vid={} handle=0x{:08x} model=0x{:x} written={} engine={} off={}m dist={}m body_state={} body_vel={}",
                    vid.0,
                    rv.handle,
                    rv.model_hash,
                    fmt_pos(Some(rv.last_pos)),
                    fmt_pos(engine),
                    capture_offset(engine, rv.last_pos),
                    dist(engine),
                    state.map_or_else(|| "?".to_owned(), |s| s.to_string()),
                    fmt_pos(vel),
                ),
            );
            lines += 1;
        }
        lines
    }
}

/// What happened when a remote car was handed its network motion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CarFeed {
    /// Body awake, velocity and spin set.
    Fed,
    /// The engine refused the wake or only queued it this frame (tried again next frame).
    Refused,
    /// No body or a missing signature.
    NoBody,
}

/// Wakes a remote car's body the way the engine does before a velocity change
/// (`phys_activate_get_collider`), and only when it is awake sets its velocity and spin through
/// the setters behind the velocity natives: a velocity given to a sleeping body is dropped.
///
/// # Safety
/// Script thread, live remote car, verified RVAs.
unsafe fn wake_and_feed_car(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    handle: u32,
    vel: [f32; 3],
    ang_vel: [f32; 3],
) -> (CarFeed, Option<CarBody>) {
    let (Some(wake), Some(reason), Some(set_vel), Some(set_spin)) = (
        cv.phys_activate_get_collider,
        cv.phys_activate_reason_default,
        cv.physical_set_velocity,
        cv.physical_set_angular_velocity,
    ) else {
        return (CarFeed::NoBody, None);
    };
    let Some(before) = (unsafe { read_car_body(base, cv, handle) }) else {
        return (CarFeed::NoBody, None);
    };
    type WakeFn = unsafe extern "C" fn(usize, usize) -> usize;
    let wake: WakeFn = unsafe { std::mem::transmute(base + wake) };
    let collider = unsafe { wake(before.body, base + reason) };
    if !is_plausible_user_ptr(collider) {
        return (CarFeed::Refused, Some(before));
    }
    type SetVecFn = unsafe extern "C" fn(usize, *const Vec4Aligned);
    let v = Vec4Aligned([
        sanitize_f32(vel[0]),
        sanitize_f32(vel[1]),
        sanitize_f32(vel[2]),
        0.0,
    ]);
    let w = Vec4Aligned([
        sanitize_f32(ang_vel[0]),
        sanitize_f32(ang_vel[1]),
        sanitize_f32(ang_vel[2]),
        0.0,
    ]);
    unsafe {
        let f: SetVecFn = std::mem::transmute(base + set_vel);
        f(before.comp, &v);
        let g: SetVecFn = std::mem::transmute(base + set_spin);
        g(before.comp, &w);
    }
    (CarFeed::Fed, Some(before))
}

/// `car_physics = wake` for one moving remote car this frame, with its log lines: the first
/// feed (body state before, the result) and a check one second later (state, collider velocity
/// against the network one).
///
/// # Safety
/// Script thread, live remote car, verified RVAs.
unsafe fn drive_car_physics(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    vid: NetEntityId,
    rv: &mut RemoteVehicle,
    vel: [f32; 3],
    ang_vel: [f32; 3],
    now: Instant,
) -> CarFeed {
    if !rv.damage_proof {
        // An awake copy collides for real; only its owner's game may damage it.
        // SAFETY: live remote car on the script thread; verified RVA.
        let ok = unsafe { engine_set_ped_invincible(base, cv, rv.veh_ptr, true) };
        rv.damage_proof = true;
        crate::diag_log::log(
            "car_damage_proof",
            &format!("vid={} on=true call={ok}", vid.0),
        );
    }
    let (feed, before) = unsafe { wake_and_feed_car(base, cv, rv.handle, vel, ang_vel) };
    // Every frame: the engine may rebuild the filter when the body changes level state.
    let include_before = unsafe { trim_remote_car_filter(base, cv, rv.handle) };
    match rv.physics_fed_at {
        None if feed != CarFeed::NoBody => {
            rv.physics_fed_at = Some(now);
            crate::diag_log::log(
                "car_physics_wake",
                &format!(
                    "vid={} state_before={} collider_before=0x{:X} include_before={} result={:?} vel=[{:.1},{:.1},{:.1}]",
                    vid.0,
                    before.map_or(0, |b| b.state),
                    before.map_or(0, |b| b.collider),
                    include_before.map_or_else(|| "?".to_owned(), |f| format!("0x{f:08X}")),
                    feed,
                    vel[0],
                    vel[1],
                    vel[2],
                ),
            );
        }
        Some(t)
            if !rv.physics_checked
                && now.saturating_duration_since(t) >= Duration::from_secs(1) =>
        {
            rv.physics_checked = true;
            let after = unsafe { read_car_body(base, cv, rv.handle) };
            let body_vel = after.and_then(|b| collider_velocity(b.collider));
            crate::diag_log::log(
                "car_physics_check",
                &format!(
                    "vid={} state={} collider=0x{:X} vel_net=[{:.1},{:.1},{:.1}] vel_body={} last={:?}",
                    vid.0,
                    after.map_or(0, |b| b.state),
                    after.map_or(0, |b| b.collider),
                    vel[0],
                    vel[1],
                    vel[2],
                    body_vel.map_or_else(
                        || "none".to_owned(),
                        |r| format!("[{:.1},{:.1},{:.1}]", r[0], r[1], r[2])
                    ),
                    feed,
                ),
            );
        }
        _ => {}
    }
    feed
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
pub fn normalize_weapon_hash(raw: u32) -> u32 {
    if americasm_proto::game_weapons::is_unarmed(raw) {
        0
    } else {
        americasm_proto::game_weapons::game_item_for(raw)
    }
}

/// Engine health of a downed ped above its dead threshold (half of a 100-point bar).
pub const DOWNED_ENGINE_HEALTH_ABOVE_THRESHOLD: f32 = 50.0;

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
    // Downed peds stay alive (the engine keeps the local player above its dead threshold
    // anyway); a renewed ragdoll holds them on the floor instead. Their engine health sits well
    // above the threshold: one point above it is the engine's dying band, where the ped keeps
    // groaning and breathing hard. The HUD shows the server's 0, not this value.
    if downed {
        return thresh + DOWNED_ENGINE_HEALTH_ABOVE_THRESHOLD;
    }
    if !server_health.is_finite() || server_health <= 0.0 {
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

/// How a car's seat entries list the ped with entity handle `ped_handle`.
pub fn seat_entry_of_handle(ped_handle: u32) -> u32 {
    ((ped_handle >> HANDLE_GENERATION_SHIFT) << HANDLE_INDEX_MASK.count_ones())
        | (ped_handle & HANDLE_INDEX_MASK)
}

/// The seat a ped with entity handle `ped_handle` holds in a car's seat entries, if any.
pub fn seat_of_handle(seats: &[u32], ped_handle: u32) -> Option<i8> {
    if ped_handle & HANDLE_INDEX_MASK == HANDLE_INDEX_MASK {
        return None;
    }
    let needle = seat_entry_of_handle(ped_handle);
    seats
        .iter()
        .take((MAX_VEHICLE_SEAT_IDX as usize) + 1)
        .position(|&s| s == needle)
        .and_then(|i| i8::try_from(i).ok())
}

/// Whether no seat of a car holds anyone.
pub fn seats_all_empty(seats: &[u32]) -> bool {
    seats
        .iter()
        .all(|&s| s & HANDLE_INDEX_MASK == HANDLE_INDEX_MASK)
}

/// The seat entries of `veh_ptr`, or `None` when its seat component cannot be read.
///
/// # Safety
/// Must run on the main script tick thread with a valid live `veh_ptr`.
unsafe fn read_vehicle_seat_occupants(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    veh_ptr: usize,
) -> Option<[u32; VEH_SEAT_COUNT]> {
    let rva = cv.veh_comp_seats_get?;
    if !is_plausible_user_ptr(base) || !is_plausible_user_ptr(veh_ptr) {
        return None;
    }
    let veh_handle = read_u32_safe(veh_ptr + ENTITY_HANDLE_OFF)?;
    type GetSeatsFn = unsafe extern "C" fn(u32) -> *const u8;
    let get_seats: GetSeatsFn = unsafe { std::mem::transmute(base + rva) };
    let comp = untag_ptr(unsafe { get_seats(veh_handle) } as u64);
    if !is_plausible_user_ptr(comp)
        || !is_readable_range(comp + VEH_SEAT_OCCUPANTS_OFF, VEH_SEAT_COUNT * 4)
    {
        return None;
    }
    let mut seats = [HANDLE_INDEX_MASK; VEH_SEAT_COUNT];
    for (i, seat) in seats.iter_mut().enumerate() {
        *seat = read_u32_safe(comp + VEH_SEAT_OCCUPANTS_OFF + i * 4)?;
    }
    Some(seats)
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
/// Where a local shot goes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LocalShotPlan {
    /// Chest height of the shooter.
    pub origin: [f32; 3],
    /// Unit aim direction from `origin`.
    pub dir: [f32; 3],
    /// The remote player hit, where, and whether in the head.
    pub hit: Option<(PlayerId, [f32; 3], bool)>,
    /// `true` when the camera gave the aim, `false` when the body's facing did.
    pub camera_aim: bool,
}

/// Plans a local shot. With a weapon the camera is the aim, up and down included: the shot goes
/// from the shooter's chest toward what the centre of the camera looks at (the first remote
/// player along the camera ray, else a point far down it). A punch, or a shot without a usable
/// camera, goes level the way the body faces.
pub fn plan_local_shot(
    ped_pos: [f32; 3],
    heading: f32,
    weapon_hash: u32,
    camera: Option<([f32; 3], [f32; 3])>,
    max_range: f32,
    remote_players: &[(PlayerId, PlayerState)],
) -> LocalShotPlan {
    let origin = [ped_pos[0], ped_pos[1], ped_pos[2] + 0.6];
    let body = || {
        let (sin_h, cos_h) = heading.sin_cos();
        let dir = [-sin_h, cos_h, 0.0];
        LocalShotPlan {
            origin,
            dir,
            hit: find_shot_target_hit(origin, dir, max_range, remote_players),
            camera_aim: false,
        }
    };
    let armed = !americasm_proto::game_weapons::is_close_range(weapon_hash);
    let Some((cam_pos, cam_fwd)) = camera.filter(|_| armed) else {
        return body();
    };
    let fwd_len = (cam_fwd[0].powi(2) + cam_fwd[1].powi(2) + cam_fwd[2].powi(2)).sqrt();
    if !fwd_len.is_finite() || fwd_len < 0.5 || !is_valid_world_pos(cam_pos) {
        return body();
    }
    let fwd = [
        cam_fwd[0] / fwd_len,
        cam_fwd[1] / fwd_len,
        cam_fwd[2] / fwd_len,
    ];
    // The camera sits behind the shooter: reach as far past it as the weapon reaches.
    let cam_reach = max_range + dist_sq_3d(cam_pos, origin).sqrt();
    let aim_point = find_shot_target_hit(cam_pos, fwd, cam_reach, remote_players).map_or(
        [
            cam_pos[0] + fwd[0] * cam_reach,
            cam_pos[1] + fwd[1] * cam_reach,
            cam_pos[2] + fwd[2] * cam_reach,
        ],
        |(_, at, _)| at,
    );
    let to = [
        aim_point[0] - origin[0],
        aim_point[1] - origin[1],
        aim_point[2] - origin[2],
    ];
    let len = (to[0].powi(2) + to[1].powi(2) + to[2].powi(2)).sqrt();
    // Aiming at something behind the shooter's chest (camera looking back past them).
    if !len.is_finite() || len < 0.05 || to[0] * fwd[0] + to[1] * fwd[1] + to[2] * fwd[2] <= 0.0 {
        return body();
    }
    let dir = [to[0] / len, to[1] / len, to[2] / len];
    LocalShotPlan {
        origin,
        dir,
        hit: find_shot_target_hit(origin, dir, max_range, remote_players),
        camera_aim: true,
    }
}

/// The inverse of [`clamp_safe_ped_health`]: an engine health back on the server's scale
/// (`100` = full).
pub fn engine_to_server_health(engine_health: f32, dead_threshold: f32) -> f32 {
    let thresh = if dead_threshold.is_finite() {
        dead_threshold.clamp(0.0, 150.0)
    } else {
        100.0
    };
    if !engine_health.is_finite() {
        return 0.0;
    }
    let hp = if thresh >= 99.0 {
        engine_health - thresh
    } else {
        engine_health
    };
    hp.clamp(0.0, 200.0)
}

/// The local player's health on the server's scale, taken as the engine's own change since the
/// server's value was last written: the engine does not read back what is written (85 written
/// read back as 65 live, the spawn reads 130), so the raw engine value cannot be sent as is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HealthRef {
    /// The server health written (or assumed, at spawn).
    pub server: f32,
    /// What the engine read once the write had settled.
    pub engine: Option<f32>,
    pub set_at: Instant,
}

impl HealthRef {
    /// How long after a write the engine value is taken as the new reference.
    pub const SETTLE: Duration = Duration::from_millis(150);

    pub fn new(server: f32, now: Instant) -> Self {
        Self {
            server,
            engine: None,
            set_at: now,
        }
    }

    /// Takes the engine's reading once the last write has settled.
    pub fn capture(&mut self, engine: f32, now: Instant) {
        if self.engine.is_none()
            && engine.is_finite()
            && now.saturating_duration_since(self.set_at) >= Self::SETTLE
        {
            self.engine = Some(engine);
        }
    }

    pub fn captured(&self) -> bool {
        self.engine.is_some()
    }

    /// The server health now: the written value plus the engine's change since then.
    pub fn server_health(&self, engine: f32, full: f32) -> f32 {
        let hp = match self.engine {
            Some(at_set) if engine.is_finite() => self.server - (at_set - engine),
            _ => self.server,
        };
        hp.clamp(0.0, full)
    }
}

/// How long a ped must stay within [`FOOT_STILL_RADIUS_M`] before its walk velocity is
/// treated as blocked.
pub const FOOT_STILL_AFTER: Duration = Duration::from_millis(150);
/// Movement below this counts as standing still.
pub const FOOT_STILL_RADIUS_M: f32 = 0.03;

/// The on-foot velocity to send. A ped walking into a wall or a door keeps its walk velocity
/// (1.2 m/s seen live) while its position does not change; sent as is, the other players' copy
/// walked off to find a way round and was pulled back every frame. Once the ped has stayed
/// within [`FOOT_STILL_RADIUS_M`] for [`FOOT_STILL_AFTER`], the horizontal velocity is zero.
/// Returns the velocity and the new anchor (where the ped last moved, and when).
pub fn blocked_foot_velocity(
    pos: [f32; 3],
    engine_vel: [f32; 3],
    anchor: Option<([f32; 3], Instant)>,
    now: Instant,
) -> ([f32; 3], ([f32; 3], Instant)) {
    let anchor = match anchor {
        Some((at_pos, since))
            if (pos[0] - at_pos[0]).hypot(pos[1] - at_pos[1]) <= FOOT_STILL_RADIUS_M =>
        {
            (at_pos, since)
        }
        _ => (pos, now),
    };
    let still = now.saturating_duration_since(anchor.1) >= FOOT_STILL_AFTER;
    let vel = if still {
        [0.0, 0.0, engine_vel[2]]
    } else {
        engine_vel
    };
    (vel, anchor)
}

/// The raw seat entries of `veh_ptr` (for the log).
///
/// # Safety
/// Must run on the main script tick thread with a valid live `veh_ptr`.
pub unsafe fn debug_vehicle_seat_entries(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    veh_ptr: usize,
) -> Option<[u32; VEH_SEAT_COUNT]> {
    unsafe { read_vehicle_seat_occupants(base, cv, veh_ptr) }
}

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
        if (ray_pt[2] - st.pos[2]).abs() > SHOT_HIT_VERTICAL_TOLERANCE_M {
            // Over the head or under the feet: the server refuses it.
            continue;
        }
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

/// Reads the weapon a ped holds (`0` = unarmed) the way the engine's own equip request does:
/// `ped_get_equipped_weapon_in_slot(manager + 5136, hand)`, hand 1 first, then hand 0.
///
/// # Safety
/// Must run on the main script tick thread with a valid `base` and `ped_handle`.
pub unsafe fn engine_read_ped_weapon_hash(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped_handle: u32,
) -> u32 {
    let Some(mgr_rva) = cv.ped_weapon_manager_get.or(cv.ped_comp_weapon_get) else {
        return 0;
    };
    if !is_plausible_user_ptr(base) || !is_valid_ped_handle(ped_handle) {
        return 0;
    }
    type GetManagerFn = unsafe extern "C" fn(u32) -> *mut u8;
    let get_manager: GetManagerFn = unsafe { std::mem::transmute(base + mgr_rva) };
    let manager = untag_ptr(unsafe { get_manager(ped_handle) } as u64);
    if !is_plausible_user_ptr(manager) {
        return 0;
    }
    // The item hash, read from the hand slots' entries: `ped_get_equipped_weapon_in_slot`
    // returns another id (the weapon info's), which no other client could give.
    let slots = manager + WEAPON_MANAGER_SLOTS_OFF;
    let Some(entries) =
        read_usize_safe(slots + EQUIP_SLOT_ENTRIES_OFF).map(|p| untag_ptr(p as u64))
    else {
        return 0;
    };
    EQUIP_HAND_SLOTS
        .into_iter()
        .filter_map(|slot| {
            let idx = read_u8_safe(slots + EQUIP_SLOT_INDEX_OFF + slot)?;
            if idx == 0xFF || !is_plausible_user_ptr(entries) {
                return None;
            }
            let entry = untag_ptr(read_u64_safe(entries + 8 * usize::from(idx))?);
            if !is_plausible_user_ptr(entry) {
                return None;
            }
            read_u32_safe(entry + EQUIP_SLOT_ENTRY_ITEM_OFF)
        })
        .map(normalize_weapon_hash)
        .find(|&h| h != 0)
        .unwrap_or(0)
}

/// Request block of `ped_equip_weapon_request` (12 bytes).
#[repr(C)]
struct EquipWeaponRequest {
    weapon_hash: u32,
    variant: u32,
    flags: u8,
    flags2: u8,
    _pad: u16,
}

/// Gives a ped `weapon_hash` and puts it in its hand (`0` = put away what it holds) with the
/// engine's own `ped_equip_weapon_request`. A weapon the ped does not own is added to its
/// inventory first and can appear a few frames later while its assets load. Works on remote
/// avatars too. (The old path wrote a weapon info over a vtable pointer in the weapon manager.)
///
/// # Safety
/// Must run on the main script tick thread with a valid live `ped`.
pub unsafe fn engine_equip_ped_weapon(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
    weapon_hash: u32,
) -> bool {
    let Some(rva) = cv.ped_equip_weapon_request else {
        return false;
    };
    if !is_plausible_user_ptr(base) || !is_plausible_user_ptr(ped) {
        return false;
    }
    let norm = normalize_weapon_hash(weapon_hash);
    let req = EquipWeaponRequest {
        weapon_hash: norm,
        variant: 0,
        flags: if norm == 0 {
            EQUIP_FLAGS_HOLSTER
        } else {
            EQUIP_FLAGS_DRAW
        },
        flags2: 0,
        _pad: 0,
    };
    type EquipFn = unsafe extern "C" fn(*mut u8, *const EquipWeaponRequest);
    let f: EquipFn = unsafe { std::mem::transmute(base + rva) };
    unsafe { f(ped as *mut u8, &raw const req) };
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

/// Advances the remote ped's smoothed animation-graph speed when task allocation fails or after a
/// hard snap. It writes nothing to the engine: live reads showed motion component `+0x18` is not
/// a move-blend ratio (it stays 0.0 with no engine writes), so the old write there was dropped.
fn apply_anim_graph_locomotion_fallback(
    anim_state: &mut AnimGraphLocoState,
    target_vel: [f32; 3],
    dt_s: f32,
) {
    let _ = anim_state.step(target_vel[0].hypot(target_vel[1]), dt_s);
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
        && read_ped_ecs_death_flag(
            &crate::process_mem::SelfProcessMemory::new(),
            base,
            ext,
            handle,
        ) == Some(true)
    {
        return true;
    }
    unsafe { engine_is_ped_dead_or_fatal(base, cv, ped) }
}

/// One ped's health scale in the engine: its dead threshold and its full health. On the player
/// model full is 100 and the threshold 80, so only the top 20 points are alive (2026-12-10 RE);
/// the server's `0..=100` maps onto that alive band.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EngineHealthScale {
    pub dead_threshold: f32,
    pub max: f32,
}

impl EngineHealthScale {
    /// Narrowest alive band that is mapped onto; a thinner one keeps the old mapping.
    const MIN_BAND: f32 = 1.0;
    /// Server `0` without the downed state stays this far up the alive band (just alive).
    const FLOOR_FRACTION: f32 = 0.01;

    fn band(self) -> Option<f32> {
        let band = self.max - self.dead_threshold;
        (self.dead_threshold.is_finite() && band.is_finite() && band >= Self::MIN_BAND)
            .then_some(band)
    }

    /// Server health on this scale. A downed ped sits halfway up the alive band (the server's
    /// downed state holds it on the floor, the HUD shows `0`).
    pub fn to_engine(self, server_health: f32, downed: bool) -> f32 {
        let Some(band) = self.band() else {
            return clamp_safe_ped_health(server_health, self.dead_threshold, downed);
        };
        let frac = if downed {
            0.5
        } else if server_health.is_finite() {
            (server_health / SERVER_HEALTH_FULL).clamp(Self::FLOOR_FRACTION, 1.0)
        } else {
            Self::FLOOR_FRACTION
        };
        self.dead_threshold + band * frac
    }

    /// Engine health back on the server's scale.
    pub fn to_server(self, engine_health: f32) -> f32 {
        let Some(band) = self.band() else {
            return engine_to_server_health(engine_health, self.dead_threshold);
        };
        if !engine_health.is_finite() {
            return 0.0;
        }
        ((engine_health - self.dead_threshold) / band * SERVER_HEALTH_FULL)
            .clamp(0.0, SERVER_HEALTH_FULL)
    }
}

/// A ped's full health from its health pools (`ped_health_pools_get`, `+56`). `None` while it
/// has no health component: a ped never damaged or set reads its model's full health then.
///
/// # Safety
/// Must run on the main script tick thread with a valid `ped` pointer.
pub unsafe fn engine_read_ped_max_health(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
) -> Option<f32> {
    let rva = cv.ped_health_pools_get?;
    if !is_plausible_user_ptr(base) || !is_plausible_user_ptr(ped) {
        return None;
    }
    type GetPoolsFn = unsafe extern "C" fn(*mut u8, bool) -> *mut u8;
    let get_pools: GetPoolsFn = unsafe { std::mem::transmute(base + rva) };
    let pools = untag_ptr(unsafe { get_pools(ped as *mut u8, false) } as u64);
    if !is_plausible_user_ptr(pools) {
        return None;
    }
    read_f32_safe(pools + HEALTH_POOLS_MAX_OFF).filter(|m| m.is_finite() && *m > 0.0)
}

/// What [`engine_fix_ped_health_max`] did.
#[derive(Debug, Clone, Copy)]
pub struct HealthMaxFix {
    /// Full health before.
    pub old_max: f32,
    /// Full health read right after (`None` when nothing was called).
    pub after: Option<f32>,
    /// Left alone: the pools are linked to another object.
    pub linked: bool,
}

/// Puts the local player's full health back to [`PLAYER_FULL_HEALTH`] when the engine's stat
/// callback took it to its dead line (see there): every pool's multiplier back to 1, then a
/// refill. `create` makes the health component first. `None` when it was already right; the
/// caller writes the player's health again after a fix.
///
/// # Safety
/// Must run on the main script tick thread with a valid `ped` pointer.
pub unsafe fn engine_fix_ped_health_max(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
    create: bool,
) -> Option<HealthMaxFix> {
    let (get_rva, set_rva) = (cv.ped_health_pools_get?, cv.health_pool_set_multiplier?);
    if !is_plausible_user_ptr(base) || !is_plausible_user_ptr(ped) {
        return None;
    }
    type GetPoolsFn = unsafe extern "C" fn(*mut u8, bool) -> *mut u8;
    let get_pools: GetPoolsFn = unsafe { std::mem::transmute(base + get_rva) };
    let pools = untag_ptr(unsafe { get_pools(ped as *mut u8, create) } as u64);
    if !is_plausible_user_ptr(pools) {
        return None;
    }
    let max = read_f32_safe(pools + HEALTH_POOLS_MAX_OFF)?;
    if !max.is_finite() || (max - PLAYER_FULL_HEALTH).abs() <= 0.01 {
        return None;
    }
    if read_u32_safe(pools + HEALTH_POOLS_LINK_OFF)? != 0 {
        return Some(HealthMaxFix {
            old_max: max,
            after: None,
            linked: true,
        });
    }
    type SetMultFn = unsafe extern "C" fn(*mut u8, f32, u32);
    let set_mult: SetMultFn = unsafe { std::mem::transmute(base + set_rva) };
    for id in HEALTH_POOL_IDS {
        unsafe { set_mult(pools as *mut u8, 1.0, id) };
    }
    if let Some(rva) = cv.ped_health_refill {
        type RefillFn = unsafe extern "C" fn(*mut u8);
        let refill: RefillFn = unsafe { std::mem::transmute(base + rva) };
        unsafe { refill(ped as *mut u8) };
    }
    Some(HealthMaxFix {
        old_max: max,
        after: read_f32_safe(pools + HEALTH_POOLS_MAX_OFF),
        linked: false,
    })
}

/// The target of the `E8 rel32` call at `at`, if that is one.
fn rel32_call_target(at: usize) -> Option<usize> {
    if read_u8_safe(at)? != 0xE8 {
        return None;
    }
    let rel = read_i32_safe(at + 1)?;
    let target = (at as i64 + 5 + i64::from(rel)) as usize;
    is_plausible_user_ptr(target).then_some(target)
}

/// Gives a ped we created an inventory and a weapon manager, as the engine's own arming code
/// does (inventory first), so `ped_equip_weapon_request` and `weapon_fire` work on it. Returns
/// the weapon manager.
///
/// # Safety
/// Must run on the main script tick thread with a valid `ped` pointer.
pub unsafe fn engine_ensure_ped_weapon_comps(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
) -> Option<usize> {
    let ensure_rva = cv.ped_ensure_weapon_manager?;
    if !is_plausible_user_ptr(base) || !is_plausible_user_ptr(ped) {
        return None;
    }
    let handle = read_u32_safe(ped + ENTITY_HANDLE_OFF)?;
    // The inventory: set it up only when the getter (the first call inside the engine's own
    // "ensure inventory") says it is missing, so an existing one is left as it is.
    if let (Some(inv_rva), Some(setup_rva)) =
        (cv.ped_ensure_inventory_component, cv.ped_inventory_setup)
        && let Some(getter) = rel32_call_target(base + inv_rva + INVENTORY_ENSURE_GETTER_CALL_OFF)
    {
        type GetCompFn = unsafe extern "C" fn(u32) -> *mut u8;
        let get: GetCompFn = unsafe { std::mem::transmute(getter) };
        if !is_plausible_user_ptr(untag_ptr(unsafe { get(handle) } as u64)) {
            type SetupFn = unsafe extern "C" fn(*mut u8, u8, u32, u32);
            let setup: SetupFn = unsafe { std::mem::transmute(base + setup_rva) };
            unsafe { setup(ped as *mut u8, 0, 0, 0) };
        }
    }
    type EnsureFn = unsafe extern "C" fn(*mut u8) -> *mut u8;
    let ensure: EnsureFn = unsafe { std::mem::transmute(base + ensure_rva) };
    let manager = untag_ptr(unsafe { ensure(ped as *mut u8) } as u64);
    is_plausible_user_ptr(manager).then_some(manager)
}

/// Whether `ped` has an inventory, and whether it owns `item` (`None` = unknown: no signature).
///
/// # Safety
/// Must run on the main script tick thread with a valid `ped` pointer.
pub unsafe fn engine_ped_inventory_check(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
    item: u32,
) -> (Option<bool>, Option<bool>) {
    if !is_plausible_user_ptr(base) || !is_plausible_user_ptr(ped) {
        return (None, None);
    }
    let Some(handle) = read_u32_safe(ped + ENTITY_HANDLE_OFF) else {
        return (None, None);
    };
    let has_inventory = cv
        .ped_ensure_inventory_component
        .and_then(|rva| rel32_call_target(base + rva + INVENTORY_ENSURE_GETTER_CALL_OFF))
        .map(|getter| {
            type GetCompFn = unsafe extern "C" fn(u32) -> *mut u8;
            let get: GetCompFn = unsafe { std::mem::transmute(getter) };
            is_plausible_user_ptr(untag_ptr(unsafe { get(handle) } as u64))
        });
    let owns = cv.ped_inventory_find_weapon.map(|rva| {
        type FindFn = unsafe extern "C" fn(u32, u32) -> *mut u8;
        let find: FindFn = unsafe { std::mem::transmute(base + rva) };
        !unsafe { find(handle, item) }.is_null()
    });
    (has_inventory, owns)
}

/// Lowercase name of a weapon group, as the weapon wheel shows it.
fn weapon_group_name(group: americasm_proto::game_weapons::WeaponGroup) -> &'static str {
    use americasm_proto::game_weapons::WeaponGroup as G;
    match group {
        G::Unarmed => "unarmed",
        G::Melee => "melee",
        G::Pistol => "pistol",
        G::Revolver => "revolver",
        G::Smg => "smg",
        G::Rifle => "rifle",
        G::Shotgun => "shotgun",
        G::Sniper => "sniper",
        G::Launcher => "launcher",
        G::Heavy => "heavy",
        G::Thrown => "thrown",
        G::StunGun => "stungun",
    }
}

/// Display names of the handheld items, in [`americasm_proto::game_weapons::HANDHELD_ITEMS`] order.
fn handheld_label(name: &str) -> &'static str {
    match name {
        "rod" => "Fishing rod",
        "binoculars" => "Binoculars",
        "flashlight" => "Flashlight",
        _ => "Item",
    }
}

/// What the weapon wheel lists for `ped`: every weapon item it owns (the inventory lookup the
/// draw code uses), by group, then the handheld items it owns. A new player owns none of them:
/// `/gadget` (or a server) gives one, and it is listed from then on.
///
/// # Safety
/// Must run on the main script tick thread with a valid `ped` pointer.
pub unsafe fn engine_owned_weapons(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
) -> Vec<americasm_scripting::OwnedWeapon> {
    use americasm_proto::game_weapons::{GROUP_ITEMS, HANDHELD_ITEMS, WeaponGroup};
    let mut out = Vec::new();
    if let (Some(rva), true) = (cv.ped_inventory_find_weapon, is_plausible_user_ptr(base))
        && let Some(handle) = read_u32_safe(ped + ENTITY_HANDLE_OFF)
        && is_valid_ped_handle(handle)
    {
        type FindFn = unsafe extern "C" fn(u32, u32) -> *mut u8;
        let find: FindFn = unsafe { std::mem::transmute(base + rva) };
        let owns =
            |item: u32| is_plausible_user_ptr(untag_ptr(unsafe { find(handle, item) } as u64));
        for &(group, items) in GROUP_ITEMS {
            if group == WeaponGroup::Unarmed {
                continue;
            }
            for &item in items {
                if owns(item) {
                    out.push(americasm_scripting::OwnedWeapon {
                        hash: item,
                        group: weapon_group_name(group).to_owned(),
                        label: String::new(),
                    });
                }
            }
        }
        out.extend(
            HANDHELD_ITEMS
                .iter()
                .filter(|&&(_, hash)| owns(hash))
                .map(|&(name, hash)| americasm_scripting::OwnedWeapon {
                    hash,
                    group: "gadget".to_owned(),
                    label: handheld_label(name).to_owned(),
                }),
        );
    }
    out
}

/// Whether the local player may hold `item`: empty hands, a handheld item (rod, binoculars,
/// flashlight), or a weapon the server gave this session. Anything else came with the body (a
/// game character's own loadout: 1.2.0 police and gang models started with a rifle or pistol).
pub fn weapon_allowed(item: u32, granted: &std::collections::HashSet<u32>) -> bool {
    use americasm_proto::game_weapons::{game_item_for, is_handheld_item};
    item == 0
        || is_handheld_item(item)
        || granted.contains(&item)
        || granted.iter().any(|&g| game_item_for(g) == item)
}

/// Length of the game's give-item request (`ScriptGiveReq`).
pub const GIVE_REQ_LEN: usize = 48;
/// Ammo for items that have none (rod, binoculars, flashlight): the game refuses a count.
pub const GIVE_AMMO_NONE: i32 = -1;
/// Ammo mode 1 at `+0x18`: give exactly the count at `+0x1C`.
const GIVE_AMMO_MODE_EXACT: u32 = 1;
/// Reason hash the game's scripts pass at `+0x24`.
const GIVE_REASON_SCRIPT: u32 = 0xE4DF_46D5;
/// The inventory request `give_req_build` fills: 0x88 bytes, zeroed, with the tag at `+0x78`.
const INV_REQUEST_LEN: usize = 0x88;
const INV_REQUEST_TAG_OFF: usize = 0x78;
const INV_REQUEST_TAG: u64 = 0xA121_2100;

/// The 48-byte give request: `item` at `+0x10`, exact ammo (mode 1 at `+0x18`, count at
/// `+0x1C`), the scripts' reason at `+0x24`, and `+0x28` 1 = put it in the hand, 0 = stow it.
pub fn build_give_request(item: u32, ammo: i32, in_hand: bool) -> [u8; GIVE_REQ_LEN] {
    let mut q = [0u8; GIVE_REQ_LEN];
    q[0x10..0x14].copy_from_slice(&item.to_le_bytes());
    q[0x18..0x1C].copy_from_slice(&GIVE_AMMO_MODE_EXACT.to_le_bytes());
    q[0x1C..0x20].copy_from_slice(&ammo.to_le_bytes());
    q[0x24..0x28].copy_from_slice(&GIVE_REASON_SCRIPT.to_le_bytes());
    q[0x28..0x2C].copy_from_slice(&u32::from(in_hand).to_le_bytes());
    q
}

/// `InvRequest`, initialised as the game's give native does it.
#[repr(C, align(16))]
struct InvRequest([u8; INV_REQUEST_LEN]);

impl InvRequest {
    fn new() -> Self {
        let mut r = Self([0; INV_REQUEST_LEN]);
        r.0[INV_REQUEST_TAG_OFF..INV_REQUEST_TAG_OFF + 8]
            .copy_from_slice(&INV_REQUEST_TAG.to_le_bytes());
        r
    }
}

/// An entity's 16-byte script reference (`GameRef`).
#[repr(C, align(16))]
struct GameRef([u64; 2]);

/// What [`engine_give_item`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GiveItemOutcome {
    /// A signature is missing, or the ped or item is invalid.
    Unsupported,
    /// The ped has no script reference.
    NoRef,
    /// `give_req_build` refused: unknown ped, no inventory, or unknown item.
    Refused,
    /// The inventory add refused the request.
    Failed,
    /// The add started; the item shows up a few frames later (its assets stream in).
    Submitted(u32),
}

/// Gives `ped` an item with the game's own give request, the way its give native does, without
/// the script await (which needs a script thread): inside the script lock, take the ped's script
/// reference, build the inventory request, and submit it. `ammo` is the exact count
/// ([`GIVE_AMMO_NONE`] for the rod, binoculars and flashlight); `in_hand` puts it in the hand.
///
/// # Safety
/// Must run on the main script tick thread with a valid live `ped`.
pub unsafe fn engine_give_item(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
    item: u32,
    ammo: i32,
    in_hand: bool,
) -> GiveItemOutcome {
    let (
        Some(lock_rva),
        Some(enter_rva),
        Some(leave_rva),
        Some(ref_rva),
        Some(build_rva),
        Some(submit_rva),
    ) = (
        cv.script_lock_object,
        cv.script_lock_enter,
        cv.script_lock_leave,
        cv.entity_get_script_ref,
        cv.give_req_build,
        cv.give_req_submit,
    )
    else {
        return GiveItemOutcome::Unsupported;
    };
    if item == 0 || !is_plausible_user_ptr(base) || !is_plausible_user_ptr(ped) {
        return GiveItemOutcome::Unsupported;
    }
    type LockFn = unsafe extern "C" fn(*mut u8);
    type GetRefFn = unsafe extern "C" fn(*mut u8, *mut GameRef);
    type BuildFn = unsafe extern "C" fn(*const GameRef, *const u8, *mut InvRequest) -> u8;
    type SubmitFn = unsafe extern "C" fn(*mut u32, *const GameRef, *mut u32, *mut InvRequest);
    let lock = (base + lock_rva) as *mut u8;
    let enter: LockFn = unsafe { std::mem::transmute(base + enter_rva) };
    let leave: LockFn = unsafe { std::mem::transmute(base + leave_rva) };
    let get_ref: GetRefFn = unsafe { std::mem::transmute(base + ref_rva) };
    let build: BuildFn = unsafe { std::mem::transmute(base + build_rva) };
    let submit: SubmitFn = unsafe { std::mem::transmute(base + submit_rva) };
    let failed_id = cv
        .give_request_failed_id
        .and_then(|rva| read_u32_safe(base + rva));
    let req = build_give_request(item, ammo, in_hand);
    unsafe { enter(lock) };
    let mut script_ref = GameRef([0; 2]);
    unsafe { get_ref(ped as *mut u8, &raw mut script_ref) };
    let outcome = if script_ref.0[0] == 0 {
        GiveItemOutcome::NoRef
    } else {
        let mut inv = InvRequest::new();
        if unsafe { build(&raw const script_ref, req.as_ptr(), &raw mut inv) } == 0 {
            GiveItemOutcome::Refused
        } else {
            let (mut req_id, mut owner) = (0u32, 0u32);
            unsafe {
                submit(
                    &raw mut req_id,
                    &raw const script_ref,
                    &raw mut owner,
                    &raw mut inv,
                )
            };
            if failed_id == Some(req_id) {
                GiveItemOutcome::Failed
            } else {
                GiveItemOutcome::Submitted(req_id)
            }
        }
    };
    unsafe { leave(lock) };
    outcome
}

/// How an owned handheld item is drawn: SET_CURRENT_PED_WEAPON's core with the game's own
/// "can equip" test, the same without it, or the equip request (which may draw it on peds the
/// core leaves empty-handed, such as remote avatars).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldMethod {
    Draw,
    DrawSkipCheck,
    Equip,
}

/// How [`engine_hold_item`] put a handheld item in the hand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldItemVia {
    /// Already owned: drawn with SET_CURRENT_PED_WEAPON's core (`skip_check` as passed).
    Draw { skip_check: bool },
    /// Already owned: the equip request (also when the draw signature is missing).
    Equip(bool),
    /// Not owned yet: given in the hand with the give request (drawn by a later try).
    Give(GiveItemOutcome),
}

/// Draws an owned item into `ped`'s hand with the core of SET_CURRENT_PED_WEAPON, the way the
/// game's scripts call it (`now` 1, attach point 0, `a7` 4), inside the script lock. With
/// `skip_check` it skips the "can equip" test, which can refuse.
///
/// # Safety
/// Must run on the main script tick thread with a valid live `ped`.
pub unsafe fn engine_draw_item(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
    item: u32,
    skip_check: bool,
) -> bool {
    let (Some(lock_rva), Some(enter_rva), Some(leave_rva), Some(draw_rva)) = (
        cv.script_lock_object,
        cv.script_lock_enter,
        cv.script_lock_leave,
        cv.set_current_ped_weapon_core,
    ) else {
        return false;
    };
    if item == 0 || !is_plausible_user_ptr(base) || !is_plausible_user_ptr(ped) {
        return false;
    }
    type LockFn = unsafe extern "C" fn(*mut u8);
    type DrawFn = unsafe extern "C" fn(*mut u8, u32, u8, u32, u8, u8, i32);
    let lock = (base + lock_rva) as *mut u8;
    let enter: LockFn = unsafe { std::mem::transmute(base + enter_rva) };
    let leave: LockFn = unsafe { std::mem::transmute(base + leave_rva) };
    let draw: DrawFn = unsafe { std::mem::transmute(base + draw_rva) };
    unsafe {
        enter(lock);
        draw(ped as *mut u8, item, 1, 0, 0, u8::from(skip_check), 4);
        leave(lock);
    }
    true
}

/// Hands component entries: one per hand attach point (0, 1, 2, 3, 9, 10), 40 bytes each.
const HANDS_ENTRIES_OFF: usize = 136;
const HANDS_ENTRY_STRIDE: usize = 40;
const HANDS_ENTRY_COUNT: usize = 6;
/// Pointer to the held item's 16-byte key in a hands entry.
const HANDS_ENTRY_KEY_PTR_OFF: usize = 8;
/// An owned inventory item's 16-byte key (what the hands entry points at when it is held).
const INVENTORY_ITEM_KEY_OFF: usize = 32;

/// Whether `ped_handle`'s hands hold the owned `item`: the hands entries' item keys compared
/// with the inventory item's own key (what native 0x650F4A03C4C6F56C does). The weapon
/// manager's slot table ([`engine_read_ped_weapon_hash`]) misses items drawn straight into
/// the hand. `None` when it cannot tell (signature missing).
///
/// # Safety
/// Must run on the main script tick thread.
pub unsafe fn engine_ped_holds_item(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped_handle: u32,
    item: u32,
) -> Option<bool> {
    let (Some(hands_rva), Some(find_rva)) = (cv.ped_hands_get, cv.ped_inventory_find_weapon) else {
        return None;
    };
    if item == 0 || !is_plausible_user_ptr(base) || !is_valid_ped_handle(ped_handle) {
        return None;
    }
    type HandsFn = unsafe extern "C" fn(u32) -> *mut u8;
    type FindFn = unsafe extern "C" fn(u32, u32) -> *mut u8;
    let get_hands: HandsFn = unsafe { std::mem::transmute(base + hands_rva) };
    let find: FindFn = unsafe { std::mem::transmute(base + find_rva) };
    let owned = untag_ptr(unsafe { find(ped_handle, item) } as u64);
    if !is_plausible_user_ptr(owned) {
        return Some(false);
    }
    let hands = untag_ptr(unsafe { get_hands(ped_handle) } as u64);
    if !is_plausible_user_ptr(hands) {
        return Some(false);
    }
    let read_key = |at: usize| Some((read_u64_safe(at)?, read_u64_safe(at + 8)?));
    let key = read_key(owned + INVENTORY_ITEM_KEY_OFF)?;
    if key == (0, 0) {
        return Some(false);
    }
    Some((0..HANDS_ENTRY_COUNT).any(|hs| {
        let entry = hands + HANDS_ENTRIES_OFF + HANDS_ENTRY_STRIDE * hs;
        read_u64_safe(entry + HANDS_ENTRY_KEY_PTR_OFF)
            .map(untag_ptr)
            .filter(|&kp| is_plausible_user_ptr(kp))
            .and_then(read_key)
            == Some(key)
    }))
}

/// Puts a handheld item (rod, binoculars, flashlight) in `ped`'s hand. A first time goes through
/// the give request with no ammo count (the equip call would add it with ammo, which the game
/// refuses for these); once owned, it is drawn with `method` (the equip request when the draw
/// signature is missing). The give is async, so callers retry with [`next_hold_try`] until
/// [`engine_ped_holds_item`] sees it.
///
/// # Safety
/// Must run on the main script tick thread with a valid live `ped`.
pub unsafe fn engine_hold_item(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
    item: u32,
    method: HoldMethod,
) -> HoldItemVia {
    let (_, owned) = unsafe { engine_ped_inventory_check(base, cv, ped, item) };
    if owned != Some(true) {
        return HoldItemVia::Give(unsafe {
            engine_give_item(base, cv, ped, item, GIVE_AMMO_NONE, true)
        });
    }
    let skip_check = match method {
        HoldMethod::Draw => false,
        HoldMethod::DrawSkipCheck => true,
        HoldMethod::Equip => {
            return HoldItemVia::Equip(unsafe { engine_equip_ped_weapon(base, cv, ped, item) });
        }
    };
    if cv.set_current_ped_weapon_core.is_some() {
        unsafe { engine_draw_item(base, cv, ped, item, skip_check) };
        HoldItemVia::Draw { skip_check }
    } else {
        HoldItemVia::Equip(unsafe { engine_equip_ped_weapon(base, cv, ped, item) })
    }
}

/// A handheld item on its way into a ped's hand: the give is async and the draw can be refused,
/// so it is checked again after [`ITEM_HOLD_RETRY`], up to [`ITEM_HOLD_MAX_TRIES`] times.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ItemHoldTry {
    pub item: u32,
    pub tries: u8,
    pub next_at: Instant,
}

pub const ITEM_HOLD_RETRY: Duration = Duration::from_millis(1500);
pub const ITEM_HOLD_MAX_TRIES: u8 = 4;

impl ItemHoldTry {
    pub fn new(item: u32, now: Instant) -> Self {
        Self {
            item,
            tries: 0,
            next_at: now + ITEM_HOLD_RETRY,
        }
    }
}

/// The next try after a check that found `held`: `None` once it is in the hand or the tries
/// are used up, else the re-armed try and how that try draws it: the core with its check
/// first, then without it (the check can refuse), then the equip request.
pub fn next_hold_try(
    t: ItemHoldTry,
    held: Option<bool>,
    now: Instant,
) -> Option<(ItemHoldTry, HoldMethod)> {
    if held == Some(true) || t.tries >= ITEM_HOLD_MAX_TRIES {
        return None;
    }
    let method = match t.tries {
        0 => HoldMethod::Draw,
        1 => HoldMethod::DrawSkipCheck,
        _ => HoldMethod::Equip,
    };
    Some((
        ItemHoldTry {
            item: t.item,
            tries: t.tries + 1,
            next_at: now + ITEM_HOLD_RETRY,
        },
        method,
    ))
}

/// An owned item's info pointer, and the info's flags (atlas 16.5d).
const OWNED_ITEM_INFO_OFF: usize = 120;
const ITEM_INFO_FLAGS_OFF: usize = 0x8C;
/// Item flag 195: the hand attach check refuses the item on a non-player ped without an allow bit.
pub const ITEM_FLAG_PLAYER_ONLY_IN_HAND: u32 = 1 << 3;
/// Allow bits in the ped flags component that let a non-player ped hold flag-195 items.
const PED_FLAGS_HAND_ALLOW_A_OFF: usize = 0x4C;
const PED_FLAGS_HAND_ALLOW_B_OFF: usize = 0xD8;
const PED_FLAGS_HAND_ALLOW_BIT: u8 = 2;

/// The info flags of an item `ped` owns (`None` when it is not owned or a signature is missing).
///
/// # Safety
/// Must run on the main script tick thread with a valid live `ped`.
pub unsafe fn engine_owned_item_flags(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
    item: u32,
) -> Option<u32> {
    let (lock_rva, enter_rva, leave_rva, find_rva) = (
        cv.script_lock_object?,
        cv.script_lock_enter?,
        cv.script_lock_leave?,
        cv.inventory_find_owned_item?,
    );
    if item == 0 || !is_plausible_user_ptr(base) || !is_plausible_user_ptr(ped) {
        return None;
    }
    type LockFn = unsafe extern "C" fn(*mut u8);
    type FindFn = unsafe extern "C" fn(*mut u8, u32) -> *mut u8;
    let lock = (base + lock_rva) as *mut u8;
    let enter: LockFn = unsafe { std::mem::transmute(base + enter_rva) };
    let leave: LockFn = unsafe { std::mem::transmute(base + leave_rva) };
    let find: FindFn = unsafe { std::mem::transmute(base + find_rva) };
    unsafe { enter(lock) };
    let owned = untag_ptr(unsafe { find(ped as *mut u8, item) } as u64);
    unsafe { leave(lock) };
    if !is_plausible_user_ptr(owned) {
        return None;
    }
    let info = read_u64_safe(owned + OWNED_ITEM_INFO_OFF).map(untag_ptr)?;
    if !is_plausible_user_ptr(info) {
        return None;
    }
    read_u32_safe(info + ITEM_INFO_FLAGS_OFF)
}

/// What [`engine_prepare_avatar_hand`] saw and did, for the log.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AvatarHand {
    /// Weapon manager before and after the ensure (0 = none).
    pub mgr_before: usize,
    pub mgr_after: usize,
    /// `inventory_find_owned_item` hit, and `ped_inventory_find_weapon`'s item (0 = none).
    pub owned: bool,
    pub found_item: usize,
    /// `set_current_ped_item_core` was called with the found item.
    pub item_core: bool,
    /// The hand-attach checks and the attach itself, for handheld items.
    pub checks: Option<HandChecks>,
}

/// The game's hand-attach checks for one item, in the order it runs them (script RE, atlas
/// 16.5f): `class` (0 = refused), `inv_block` (nonzero = refused), `ped` and, for avatars only,
/// `attach` (the real attach to the hand). `None` where a pointer was missing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HandChecks {
    pub class: Option<u64>,
    pub inv_block: Option<u64>,
    pub ped: Option<u64>,
    pub attach: Option<u64>,
}

/// Whether the local player's hand-attach checks are logged (`AMERICASM_HAND_CHECKS=1`).
pub fn hand_checks_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("AMERICASM_HAND_CHECKS").is_ok_and(|v| v.trim() == "1"))
}

/// The attach options the checks take: 48 bytes, u32[1] = 3, bytes 13 and 14 = 1.
fn hand_attach_opts() -> [u32; 12] {
    let mut o = [0u32; 12];
    o[1] = 3;
    o[3] = 0x0001_0100;
    o
}

fn read_u64_plain(addr: usize) -> Option<u64> {
    is_readable_range(addr, 8).then(|| {
        // SAFETY: the 8 bytes were checked readable just above.
        unsafe { (addr as *const u64).read_unaligned() }
    })
}

/// Runs the hand-attach checks for `item` (an inventory item from `ped_inventory_find_weapon`).
///
/// # Safety
/// Main script tick thread, inside the script lock, with a valid live `ped`.
unsafe fn hand_checks_locked(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
    ped_handle: u32,
    item: usize,
    attach: bool,
) -> HandChecks {
    type InvGetFn = unsafe extern "C" fn(u32) -> *mut u8;
    type ClassFn = unsafe extern "C" fn(u32, u64, *const u8) -> u64;
    type BlockFn = unsafe extern "C" fn(*mut u8, *const u8) -> u64;
    type PedFn = unsafe extern "C" fn(*mut u8, *const u8, u64, u64, u64, *const u8) -> u64;
    type AttachFn = unsafe extern "C" fn(*mut u8, *const u8, u64, *const u8) -> u64;
    type HandsFn = unsafe extern "C" fn(u32) -> *mut u8;
    let mut out = HandChecks::default();
    if !is_plausible_user_ptr(item) || !is_readable_range(item + 32, 16) {
        return out;
    }
    let key = (item + 32) as *const u8;
    let opts = hand_attach_opts();
    let comp = cv.ped_inventory_comp_get.map(|rva| {
        let get: InvGetFn = unsafe { std::mem::transmute(base + rva) };
        (unsafe { get(ped_handle) }) as usize
    });
    let inv = comp
        .filter(|&c| is_plausible_user_ptr(c))
        .and_then(|c| read_u64_plain(c + 0x18))
        .map(untag_ptr)
        .filter(|&v| is_plausible_user_ptr(v));
    if let (Some(inv), Some(rva)) = (inv, cv.hand_check_item_class)
        && let Some(x) = read_u64_plain(inv + 16)
            .map(|v| v as usize)
            .filter(|&v| is_plausible_user_ptr(v))
        && let (Some(class), Some(info)) = (read_u64_plain(x + 96), read_u64_plain(x + 104))
    {
        let f: ClassFn = unsafe { std::mem::transmute(base + rva) };
        out.class = Some(unsafe { f(class as u32, info, key) });
    }
    if let (Some(inv), Some(rva)) = (inv, cv.hand_check_inventory_block) {
        let f: BlockFn = unsafe { std::mem::transmute(base + rva) };
        out.inv_block = Some(unsafe { f((inv + 400) as *mut u8, key) });
    }
    if let (Some(rva), Some(extra)) = (cv.hand_check_ped, read_u64_plain(item + 120)) {
        let f: PedFn = unsafe { std::mem::transmute(base + rva) };
        out.ped = Some(unsafe { f(ped as *mut u8, key, extra, 0, 0, opts.as_ptr().cast()) });
    }
    if attach && let (Some(hands_rva), Some(rva)) = (cv.ped_hands_get, cv.hands_attach_item) {
        let hands_get: HandsFn = unsafe { std::mem::transmute(base + hands_rva) };
        let hands = untag_ptr(unsafe { hands_get(ped_handle) } as u64);
        if is_plausible_user_ptr(hands) {
            let f: AttachFn = unsafe { std::mem::transmute(base + rva) };
            out.attach = Some(unsafe { f((hands + 16) as *mut u8, key, 0, opts.as_ptr().cast()) });
        }
    }
    out
}

/// The hand-attach checks for the local player's own item (no attach), for comparison with the
/// avatars'. Takes the script lock.
///
/// # Safety
/// Main script tick thread, with the live local `ped`.
pub unsafe fn engine_local_hand_checks(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
    ped_handle: u32,
    item_hash: u32,
) -> Option<HandChecks> {
    let (lock_rva, enter_rva, leave_rva, find_rva) = (
        cv.script_lock_object?,
        cv.script_lock_enter?,
        cv.script_lock_leave?,
        cv.ped_inventory_find_weapon?,
    );
    if !hand_checks_on() || item_hash == 0 || !is_plausible_user_ptr(ped) {
        return None;
    }
    type LockFn = unsafe extern "C" fn(*mut u8);
    type FindWeaponFn = unsafe extern "C" fn(u32, u32) -> *mut u8;
    let lock = (base + lock_rva) as *mut u8;
    let enter: LockFn = unsafe { std::mem::transmute(base + enter_rva) };
    let leave: LockFn = unsafe { std::mem::transmute(base + leave_rva) };
    let find: FindWeaponFn = unsafe { std::mem::transmute(base + find_rva) };
    unsafe { enter(lock) };
    let item = untag_ptr(unsafe { find(ped_handle, item_hash) } as u64);
    let checks = unsafe { hand_checks_locked(base, cv, ped, ped_handle, item, false) };
    unsafe { leave(lock) };
    Some(checks)
}

/// Makes sure an avatar we created has a weapon manager (comp 75), inside the script lock and
/// before every draw, since the draw silently does nothing without one. When the owned-item
/// lookup misses but the inventory has the item, draws it through `set_current_ped_item_core`.
///
/// # Safety
/// Must run on the main script tick thread with a valid `ped` pointer.
pub unsafe fn engine_prepare_avatar_hand(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
    ped_handle: u32,
    item: u32,
) -> Option<AvatarHand> {
    let (lock_rva, enter_rva, leave_rva, mgr_rva, ensure_rva) = (
        cv.script_lock_object?,
        cv.script_lock_enter?,
        cv.script_lock_leave?,
        cv.weapon_manager_get?,
        cv.ped_ensure_weapon_manager?,
    );
    if item == 0 || !is_plausible_user_ptr(base) || !is_plausible_user_ptr(ped) {
        return None;
    }
    type LockFn = unsafe extern "C" fn(*mut u8);
    type ByIdFn = unsafe extern "C" fn(u32) -> *mut u8;
    type ByPedFn = unsafe extern "C" fn(*mut u8) -> *mut u8;
    type FindOwnedFn = unsafe extern "C" fn(*mut u8, u32) -> *mut u8;
    type FindWeaponFn = unsafe extern "C" fn(u32, u32) -> *mut u8;
    type ItemCoreFn = unsafe extern "C" fn(*mut u8, *mut u8, u8, u8, u8, u8, u8) -> u64;
    let lock = (base + lock_rva) as *mut u8;
    let enter: LockFn = unsafe { std::mem::transmute(base + enter_rva) };
    let leave: LockFn = unsafe { std::mem::transmute(base + leave_rva) };
    let mgr_get: ByIdFn = unsafe { std::mem::transmute(base + mgr_rva) };
    let ensure: ByPedFn = unsafe { std::mem::transmute(base + ensure_rva) };
    let mut out = AvatarHand::default();
    unsafe { enter(lock) };
    out.mgr_before = untag_ptr(unsafe { mgr_get(ped_handle) } as u64);
    if !is_plausible_user_ptr(out.mgr_before) {
        unsafe { ensure(ped as *mut u8) };
    }
    out.mgr_after = untag_ptr(unsafe { mgr_get(ped_handle) } as u64);
    if let Some(rva) = cv.inventory_find_owned_item {
        let find: FindOwnedFn = unsafe { std::mem::transmute(base + rva) };
        out.owned = is_plausible_user_ptr(untag_ptr(unsafe { find(ped as *mut u8, item) } as u64));
    }
    if let Some(rva) = cv.ped_inventory_find_weapon {
        let find: FindWeaponFn = unsafe { std::mem::transmute(base + rva) };
        out.found_item = untag_ptr(unsafe { find(ped_handle, item) } as u64);
    }
    if !out.owned
        && is_plausible_user_ptr(out.found_item)
        && let Some(rva) = cv.set_current_ped_item_core
    {
        let core: ItemCoreFn = unsafe { std::mem::transmute(base + rva) };
        unsafe { core(ped as *mut u8, out.found_item as *mut u8, 1, 0, 0, 1, 0) };
        out.item_core = true;
    }
    // Handheld items (binoculars, rod, flashlight) only reach an avatar's hand through the game's
    // own hand-attach call: run its checks and the attach, as the game does (live-tested).
    if americasm_proto::game_weapons::is_handheld_item(item)
        && is_plausible_user_ptr(out.found_item)
    {
        out.checks =
            Some(unsafe { hand_checks_locked(base, cv, ped, ped_handle, out.found_item, true) });
    }
    unsafe { leave(lock) };
    Some(out)
}

/// What [`engine_allow_item_in_hand`] found and changed: the item's flags and each allow byte
/// (before, after); `None` where nothing was read or written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HandAllow {
    pub item_flags: Option<u32>,
    pub allow_a: Option<(u8, u8)>,
    pub allow_b: Option<(u8, u8)>,
}

/// Lets a remote avatar (a non-player ped) hold a player-only item (flag 195: binoculars and
/// the like): sets the allow bit at ped flags `+0x4C`, and with `also_b` the one at `+0xD8`
/// (set right before the draw, in case the game copies it each frame). Only when the item has
/// flag 195; never used on the local player.
///
/// # Safety
/// Must run on the main script tick thread with a valid live avatar `ped`.
pub unsafe fn engine_allow_item_in_hand(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
    ped_handle: u32,
    item: u32,
    also_b: bool,
) -> HandAllow {
    let mut out = HandAllow {
        item_flags: unsafe { engine_owned_item_flags(base, cv, ped, item) },
        ..HandAllow::default()
    };
    let Some(flags_rva) = cv.ped_flags_comp_get else {
        return out;
    };
    if out
        .item_flags
        .is_none_or(|f| f & ITEM_FLAG_PLAYER_ONLY_IN_HAND == 0)
        || !is_valid_ped_handle(ped_handle)
    {
        return out;
    }
    type FlagsFn = unsafe extern "C" fn(u32) -> *mut u8;
    let get_flags: FlagsFn = unsafe { std::mem::transmute(base + flags_rva) };
    let comp = untag_ptr(unsafe { get_flags(ped_handle) } as u64);
    if !is_plausible_user_ptr(comp) {
        return out;
    }
    let set = |off: usize| {
        let at = (comp + off) as *mut u8;
        let before = read_u8_safe(comp + off)?;
        unsafe { at.write_volatile(before | PED_FLAGS_HAND_ALLOW_BIT) };
        Some((before, read_u8_safe(comp + off)?))
    };
    out.allow_a = set(PED_FLAGS_HAND_ALLOW_A_OFF);
    if also_b {
        out.allow_b = set(PED_FLAGS_HAND_ALLOW_B_OFF);
    }
    out
}

/// The handheld item the local player chose with `/gadget` (0 = none). While set, the state
/// sent to the server reports it when the hands hold it.
static LOCAL_GADGET: AtomicU32 = AtomicU32::new(0);

pub fn set_local_gadget(item: u32) {
    LOCAL_GADGET.store(item, Ordering::Relaxed);
}

pub fn local_gadget() -> u32 {
    LOCAL_GADGET.load(Ordering::Relaxed)
}

/// Applies the server's health to `ped`. Full health is the engine's own refill; any other value
/// moves the ped's health pools to the server value mapped onto its alive band
/// ([`EngineHealthScale`]) with the engine's own `health_pools_add`, which skips the tier clamp
/// `ped_set_health` applies (85 written there read back as 65). Without those signatures it
/// falls back to `ped_set_health` with the old `dead_threshold + 1.0` clamp.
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
    if !is_plausible_user_ptr(base) || !is_plausible_user_ptr(ped) {
        return false;
    }
    if !downed
        && server_health >= SERVER_HEALTH_FULL
        && let Some(rva) = cv.ped_health_refill
    {
        // No-op on a ped without a health component, which is at full health anyway.
        type RefillFn = unsafe extern "C" fn(*mut u8);
        let refill: RefillFn = unsafe { std::mem::transmute(base + rva) };
        unsafe { refill(ped as *mut u8) };
        return true;
    }
    if let (Some(get_rva), Some(add_rva)) = (cv.ped_health_pools_get, cv.health_pools_add) {
        type GetPoolsFn = unsafe extern "C" fn(*mut u8, bool) -> *mut u8;
        let get_pools: GetPoolsFn = unsafe { std::mem::transmute(base + get_rva) };
        let pools = untag_ptr(unsafe { get_pools(ped as *mut u8, true) } as u64);
        if is_plausible_user_ptr(pools)
            && let Some(max) = read_f32_safe(pools + HEALTH_POOLS_MAX_OFF)
            && let Some(cur) = read_f32_safe(pools + HEALTH_POOLS_CUR_OFF)
            && max.is_finite()
            && cur.is_finite()
            && max > 0.0
        {
            // Read after the component exists: creating it can move the threshold (80 -> 65).
            let dead_threshold = unsafe { engine_read_ped_dead_threshold(base, cv, ped) };
            let target = EngineHealthScale {
                dead_threshold,
                max,
            }
            .to_engine(server_health, downed);
            let delta = target - cur;
            if delta.abs() > 0.01 {
                type AddFn = unsafe extern "C" fn(*mut u8, f32, u32);
                let add: AddFn = unsafe { std::mem::transmute(base + add_rva) };
                unsafe { add(pools as *mut u8, delta, 0) };
            }
            return true;
        }
    }
    let Some(rva) = cv.ped_set_health else {
        return false;
    };
    let thresh = unsafe { engine_read_ped_dead_threshold(base, cv, ped) };
    let safe_hp = clamp_safe_ped_health(server_health, thresh, downed);
    type SetHealthFn = unsafe extern "C" fn(*mut u8, f32, u32);
    let f: SetHealthFn = unsafe { std::mem::transmute(base + rva) };
    unsafe { f(ped as *mut u8, safe_hp, 0) };
    true
}

/// Where the local player's new `/veh` car goes. `ground(x, y)` is the topmost surface there
/// (indoors that is the roof). The server's spot is kept when its surface is near the player's
/// feet; otherwise the first open spot [`OWN_VEH_SPOT_DIST_M`] ahead (toward the server's spot),
/// right, left or behind the player is used, else the player's own position.
pub fn own_vehicle_spot(
    player: [f32; 3],
    spawn: [f32; 3],
    ground: impl Fn(f32, f32) -> Option<f32>,
) -> OwnVehSpot {
    let feet = player[2] - PED_ROOT_ABOVE_GROUND_M;
    let open = |x: f32, y: f32| {
        ground(x, y)
            .filter(|&gz| gz <= feet + OWN_VEH_ROOF_MARGIN_M && gz >= feet - OWN_VEH_DROP_MARGIN_M)
    };
    if ground(spawn[0], spawn[1]).is_none() || open(spawn[0], spawn[1]).is_some() {
        return OwnVehSpot::Keep;
    }
    let (dx, dy) = (spawn[0] - player[0], spawn[1] - player[1]);
    let len = (dx * dx + dy * dy).sqrt();
    let (ax, ay) = if len > 0.1 {
        (dx / len, dy / len)
    } else {
        (0.0, 1.0)
    };
    let tries = [
        ("ahead", ax, ay),
        ("right", ay, -ax),
        ("left", -ay, ax),
        ("behind", -ax, -ay),
    ];
    for (dir, ux, uy) in tries {
        let (x, y) = (
            player[0] + ux * OWN_VEH_SPOT_DIST_M,
            player[1] + uy * OWN_VEH_SPOT_DIST_M,
        );
        if let Some(gz) = open(x, y) {
            return OwnVehSpot::Move {
                pos: [x, y, gz + OWN_VEH_SPAWN_CLEARANCE_M],
                dir,
            };
        }
    }
    OwnVehSpot::Move {
        pos: [player[0], player[1], feet + OWN_VEH_SPAWN_CLEARANCE_M],
        dir: "player",
    }
}

/// What a ped's talking face needs now: `Some(true)` to request it (again, every
/// [`VOICE_FACE_REFRESH`] while the player talks), `Some(false)` to release it, `None` to leave it.
pub fn voice_face_action(
    talking: bool,
    was_talking: bool,
    last_request: Option<Instant>,
    now: Instant,
) -> Option<bool> {
    match (talking, was_talking) {
        (true, false) => Some(true),
        (true, true) => last_request
            .is_none_or(|t| now.saturating_duration_since(t) >= VOICE_FACE_REFRESH)
            .then_some(true),
        (false, true) => Some(false),
        (false, false) => None,
    }
}

/// Holds (`talking`) or releases the engine's talking face on a ped: `MoodTalking` requested
/// with our owner tag, or the tag released (the ambient mood then returns by itself). Turns the
/// face animation on first where it is off. `None` when the calls are missing or the ped has no
/// facial component, else whether the engine took the request.
///
/// # Safety
/// Must run on the main script tick thread with a valid `base`.
pub unsafe fn engine_set_ped_talking_face(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped_handle: u32,
    talking: bool,
) -> Option<bool> {
    let (Some(get_rva), Some(req_rva), Some(rel_rva)) = (
        cv.ped_comp_facial_requests_get,
        cv.ped_facial_mood_request_owned,
        cv.ped_facial_mood_release_owner,
    ) else {
        return None;
    };
    if !is_plausible_user_ptr(base) || !is_valid_ped_handle(ped_handle) {
        return None;
    }
    type GetCompFn = unsafe extern "C" fn(u32) -> *mut u8;
    let get_comp: GetCompFn = unsafe { std::mem::transmute(base + get_rva) };
    let comp = untag_ptr(unsafe { get_comp(ped_handle) } as u64);
    if !is_plausible_user_ptr(comp) {
        return None;
    }
    if !talking {
        type ReleaseFn = unsafe extern "C" fn(*mut u8, u32);
        let release: ReleaseFn = unsafe { std::mem::transmute(base + rel_rva) };
        unsafe { release(comp as *mut u8, VOICE_FACE_TAG) };
        return Some(true);
    }
    if let Some(rva) = cv.ped_facial_set_enabled
        && read_u8_safe(comp + FACIAL_REQ_FLAGS_OFF)
            .is_some_and(|f| f & FACIAL_REQ_ENABLED_BIT == 0)
    {
        type SetEnabledFn = unsafe extern "C" fn(*mut u8, u8);
        let set_enabled: SetEnabledFn = unsafe { std::mem::transmute(base + rva) };
        unsafe { set_enabled(comp as *mut u8, 1) };
    }
    type RequestFn = unsafe extern "C" fn(*mut u8, u32, i32, u32, u8) -> u8;
    let request: RequestFn = unsafe { std::mem::transmute(base + req_rva) };
    let took = unsafe {
        request(
            comp as *mut u8,
            MOOD_TALKING,
            VOICE_FACE_PRIORITY,
            VOICE_FACE_TAG,
            0,
        )
    };
    Some(took != 0)
}

/// The armor bar `0..=100` from the six armor pieces `(item, current, max)`: the worn pieces'
/// current over their max. `None` when the ped wears none.
pub fn armor_fraction(pieces: &[(u64, f32, f32)]) -> Option<f32> {
    let (cur, max) = pieces
        .iter()
        .filter(|&&(item, cur, max)| item != 0 && cur.is_finite() && max.is_finite() && max > 0.0)
        .fold((0.0f32, 0.0f32), |(c, m), &(_, cur, max)| {
            (c + cur.clamp(0.0, max), m + max)
        });
    (max > 0.0).then(|| (cur / max * 100.0).clamp(0.0, 100.0))
}

/// A ped's armor bar (see [`armor_fraction`]), read from its health-and-armor component.
///
/// # Safety
/// Must run on the main script tick thread with a valid `base`.
pub unsafe fn engine_read_ped_armor(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped_handle: u32,
) -> Option<f32> {
    let rva = cv.ped_comp_armor_get?;
    if !is_plausible_user_ptr(base) || !is_valid_ped_handle(ped_handle) {
        return None;
    }
    type GetCompFn = unsafe extern "C" fn(u32) -> *mut u8;
    let get_comp: GetCompFn = unsafe { std::mem::transmute(base + rva) };
    let comp = untag_ptr(unsafe { get_comp(ped_handle) } as u64);
    if !is_plausible_user_ptr(comp) {
        return None;
    }
    let block = untag_ptr(read_u64_safe(comp + ARMOR_BLOCK_OFF)?);
    if !is_plausible_user_ptr(block) {
        return None;
    }
    let pieces: [(u64, f32, f32); ARMOR_PIECES] = std::array::from_fn(|i| {
        let at = block + i * ARMOR_PIECE_STRIDE;
        (
            read_u64_safe(at + ARMOR_ITEM_OFF).unwrap_or(0),
            read_f32_safe(at + ARMOR_CUR_OFF).unwrap_or(0.0),
            read_f32_safe(at + ARMOR_MAX_OFF).unwrap_or(0.0),
        )
    });
    armor_fraction(&pieces)
}

/// Where the copy of another player's shot ends: at its target, or short of the local player
/// when the line passes within [`COSMETIC_SHOT_LOCAL_CLEARANCE_M`] of them.
pub fn cosmetic_shot_end(origin: [f32; 3], target: [f32; 3], local: Option<[f32; 3]>) -> [f32; 3] {
    let Some(p) = local else {
        return target;
    };
    let d = [
        target[0] - origin[0],
        target[1] - origin[1],
        target[2] - origin[2],
    ];
    let len2 = d[0] * d[0] + d[1] * d[1] + d[2] * d[2];
    if !len2.is_finite() || len2 < 1e-6 {
        return target;
    }
    let t = (((p[0] - origin[0]) * d[0] + (p[1] - origin[1]) * d[1] + (p[2] - origin[2]) * d[2])
        / len2)
        .clamp(0.0, 1.0);
    let closest = [
        origin[0] + d[0] * t,
        origin[1] + d[1] * t,
        origin[2] + d[2] * t,
    ];
    if dist_sq_3d(closest, p).sqrt() > COSMETIC_SHOT_LOCAL_CLEARANCE_M {
        return target;
    }
    let len = len2.sqrt();
    let stop = (t * len - COSMETIC_SHOT_LOCAL_CLEARANCE_M).max(0.0) / len;
    [
        origin[0] + d[0] * stop,
        origin[1] + d[1] * stop,
        origin[2] + d[2] * stop,
    ]
}

/// `weapon_fire`'s parameters for one shot by `ped` toward the vec4 at `end` (which must outlive
/// the call), filled the way an in-game caller (`0x143C6DCE0`) fills them, with the damage
/// override at `0.0` (2026-12-10 weapon RE).
fn cosmetic_fire_params(ped: usize, end: *const [f32; 4]) -> [u8; FIRE_PARAMS_LEN] {
    let mut p = [0u8; FIRE_PARAMS_LEN];
    let mut put = |off: usize, bytes: &[u8]| p[off..off + bytes.len()].copy_from_slice(bytes);
    put(0x24, &1.0f32.to_le_bytes());
    put(0x28, &(-1.0f32).to_le_bytes());
    put(0x2C, &0xFFFF_FFFF_0000_0000u64.to_le_bytes());
    put(0x38, &u64::MAX.to_le_bytes());
    put(0x48, &2u16.to_le_bytes());
    put(0x50, &(ped as u64).to_le_bytes());
    put(0x78, &(end as usize as u64).to_le_bytes());
    put(0xC4, &(-1i64).to_le_bytes());
    put(0xD0, &(-1i32).to_le_bytes());
    put(0xD4, &0x0000_0010_003F_FFFFu64.to_le_bytes());
    put(0xDC, &[1]);
    // Damage override: none (a negative value takes the ammo's own damage).
    put(0xE8, &0.0f32.to_le_bytes());
    put(0xEC, &(-1.0f32).to_le_bytes());
    put(0xF0, &(-f32::MAX).to_le_bytes());
    put(0xF8, &1.0f32.to_le_bytes());
    put(0xFC, &(-1.0f32).to_le_bytes());
    put(0x100, &(-1.0f32).to_le_bytes());
    put(0x109, &0x101u32.to_le_bytes());
    p
}

/// Plays another player's shot on their avatar with the engine's own `weapon_fire`: flash, sound
/// and tracer from the avatar's gun toward `end`. The clip is topped up first so the copy never
/// runs dry. `None` when the calls are missing or the avatar holds no weapon, else whether the
/// engine fired.
///
/// # Safety
/// Must run on the main script tick thread with a valid live `ped`.
pub unsafe fn engine_fire_cosmetic_shot(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
    ped_handle: u32,
    end: [f32; 3],
) -> Option<bool> {
    let (Some(mgr_rva), Some(get_rva), Some(fire_rva)) = (
        cv.ped_weapon_manager_get.or(cv.ped_comp_weapon_get),
        cv.weapon_manager_get_weapon,
        cv.weapon_fire,
    ) else {
        return None;
    };
    if !is_plausible_user_ptr(base)
        || !is_plausible_user_ptr(ped)
        || !is_valid_ped_handle(ped_handle)
    {
        return None;
    }
    type GetManagerFn = unsafe extern "C" fn(u32) -> *mut u8;
    type GetWeaponFn = unsafe extern "C" fn(*mut u8, u32) -> *mut u8;
    let get_manager: GetManagerFn = unsafe { std::mem::transmute(base + mgr_rva) };
    let manager = untag_ptr(unsafe { get_manager(ped_handle) } as u64);
    if !is_plausible_user_ptr(manager) {
        return None;
    }
    let get_weapon: GetWeaponFn = unsafe { std::mem::transmute(base + get_rva) };
    let slots = (manager + WEAPON_MANAGER_SLOTS_OFF) as *mut u8;
    let weapon = [0u32, 1]
        .into_iter()
        .map(|hand| untag_ptr(unsafe { get_weapon(slots, hand) } as u64))
        .find(|&w| is_plausible_user_ptr(w))?;
    if let Some(rva) = cv.weapon_set_clip_ammo {
        type SetClipFn = unsafe extern "C" fn(*mut u8, i32, i32);
        let set_clip: SetClipFn = unsafe { std::mem::transmute(base + rva) };
        unsafe { set_clip(weapon as *mut u8, REMOTE_SHOT_CLIP_TOPUP, -1) };
    }
    let end4 = [end[0], end[1], end[2], 0.0];
    let params = cosmetic_fire_params(ped, &raw const end4);
    type FireFn = unsafe extern "C" fn(*mut u8, *const u8, *mut u64, u32) -> u8;
    let fire: FireFn = unsafe { std::mem::transmute(base + fire_rva) };
    let fired = unsafe { fire(weapon as *mut u8, params.as_ptr(), std::ptr::null_mut(), 0) };
    Some(fired != 0)
}

/// The seat to move the local player to when another player holds the one the game put it in
/// (pressing F at a car someone drives makes the game pull them out on this screen, while the
/// server keeps them in the seat): the `attempt`-th passenger seat that no other player holds
/// and the car's seat list does not show taken. `None` once none is left.
pub fn local_seat_yield_target(
    held_by_others: &[i8],
    occupied: &[bool],
    attempt: u8,
) -> Option<i8> {
    (1..=LOCAL_SEAT_YIELD_MAX_SEAT)
        .filter(|s| !held_by_others.contains(s))
        .filter(|&s| !occupied.get(s as usize).copied().unwrap_or(false))
        .nth(usize::from(attempt))
}

/// Runs the engine's own revive on `ped` (health refilled, dead bits cleared, default task
/// restored) and gives it the get-up task the engine builds. A plain health write leaves the
/// dead bits of a ped that has been engine-dead for a while set.
///
/// # Safety
/// Main script tick thread only, with a valid live `ped`.
pub unsafe fn engine_revive_ped(
    base: usize,
    ext: &ResolvedExtendedSync,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
) -> bool {
    let Some(rva) = cv.ped_revive_response else {
        return false;
    };
    if !is_plausible_user_ptr(base) || !is_plausible_user_ptr(ped) {
        return false;
    }
    // `this` is never read by the routine.
    type ReviveFn = unsafe extern "C" fn(*mut u8, *mut u8) -> *mut u8;
    let f: ReviveFn = unsafe { std::mem::transmute(base + rva) };
    let task = unsafe { f(std::ptr::null_mut(), ped as *mut u8) };
    if is_plausible_user_ptr(task as usize) {
        match read_u32_safe(ped + ENTITY_HANDLE_OFF) {
            // Deletes the task itself when it cannot be given.
            Some(handle) => {
                let _ =
                    unsafe { crate::locomotion::submit_primary_ped_task(base, ext, handle, task) };
            }
            None => unsafe { crate::locomotion::engine_delete_task_safe(task) },
        }
    }
    true
}

/// Queues an engine ragdoll on `ped_handle` (`max_ms = -1` lets the ragdoll run until it settles).
///
/// # Safety
/// Main script tick thread only, with a live ped handle.
pub unsafe fn engine_request_ped_ragdoll(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped_handle: u32,
    min_ms: i32,
    max_ms: i32,
    flags: u8,
) -> bool {
    let Some(rva) = cv.ped_ragdoll_request else {
        return false;
    };
    if !is_plausible_user_ptr(base) || !is_valid_ped_handle(ped_handle) {
        return false;
    }
    type RagdollFn = unsafe extern "C" fn(u32, i32, i32, u8) -> *mut u8;
    let f: RagdollFn = unsafe { std::mem::transmute(base + rva) };
    !unsafe { f(ped_handle, min_ms, max_ms, flags) }.is_null()
}

/// Makes the engine leave an entity's health alone (`entity_set_invincible`; a ped, or a remote
/// car under `car_physics = wake`). Returns whether the call is there.
///
/// # Safety
/// Must run on the main script tick thread with a valid `ped` pointer.
pub unsafe fn engine_set_ped_invincible(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
    on: bool,
) -> bool {
    let Some(rva) = cv.entity_set_invincible else {
        return false;
    };
    if !is_plausible_user_ptr(base) || !is_plausible_user_ptr(ped) {
        return false;
    }
    type SetInvFn = unsafe extern "C" fn(*mut u8, u8);
    let f: SetInvFn = unsafe { std::mem::transmute(base + rva) };
    unsafe { f(ped as *mut u8, u8::from(on)) };
    true
}

/// Whether the engine's health leaves no room above the dead line (`max - dead_threshold`), so
/// any damage it does kills.
pub fn health_band_is_zero(max: f32, dead_threshold: f32) -> bool {
    max - dead_threshold <= HEALTH_BAND_ZERO_M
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
    if !is_plausible_user_ptr(ped_ptr) {
        return 0;
    }
    let (Some(seats), Some(ped_handle)) = (
        unsafe { read_vehicle_seat_occupants(base, cv, veh_ptr) },
        read_u32_safe(ped_ptr + ENTITY_HANDLE_OFF),
    ) else {
        return 0;
    };
    let driver_idx = unsafe { read_vehicle_driver_seat_index(base, cv, veh_ptr) };
    local_seat_from_entries(&seats, ped_handle, driver_idx)
}

/// The seat-list index of a car's driver's seat, or `None` when it cannot be read.
///
/// # Safety
/// Must run on the main script tick thread.
unsafe fn read_vehicle_driver_seat_index(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    veh_ptr: usize,
) -> Option<i8> {
    let rva = cv.veh_comp_seats_get?;
    if !is_plausible_user_ptr(base) || !is_plausible_user_ptr(veh_ptr) {
        return None;
    }
    let veh_handle = read_u32_safe(veh_ptr + ENTITY_HANDLE_OFF)?;
    type GetSeatsFn = unsafe extern "C" fn(u32) -> *const u8;
    let get_seats: GetSeatsFn = unsafe { std::mem::transmute(base + rva) };
    let comp = untag_ptr(unsafe { get_seats(veh_handle) } as u64);
    if !is_plausible_user_ptr(comp) || !is_readable_range(comp + VEH_SEAT_DRIVER_IDX_OFF, 4) {
        return None;
    }
    let idx = (read_u32_safe(comp + VEH_SEAT_DRIVER_IDX_OFF)? & 0xFF) as u8 as i8;
    (0..VEH_SEAT_COUNT as i8).contains(&idx).then_some(idx)
}

/// The local player's seat (`0` = driver) from a car's seat entries and the index of its driver's
/// seat in them (`driver_idx`, read from the car).
///
/// A list index is not a seat number: a Karin Sultan lists its driver at 2, so the player sat at
/// the wheel as a "passenger" and the car could not be driven (14:05Z). The player drives when
/// listed in the driver's seat, or when alone in the car (F takes the driver's seat whenever it
/// is free; no passenger key is bound). Otherwise a passenger, never seat 0. Not listed yet
/// (getting in or out): the driver's seat when nobody else is in, else a passenger seat, so a
/// passenger never drives the car.
fn local_seat_from_entries(seats: &[u32], ped_handle: u32, driver_idx: Option<i8>) -> i8 {
    let occupants = seats
        .iter()
        .filter(|&&s| s & HANDLE_INDEX_MASK != HANDLE_INDEX_MASK)
        .count();
    match seat_of_handle(seats, ped_handle) {
        Some(idx) if occupants == 1 || driver_idx == Some(idx) => 0,
        Some(idx) if driver_idx.is_some() => idx.max(1),
        Some(idx) => idx,
        None if occupants == 0 => 0,
        None => 1,
    }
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
    type WarpSeatFn = unsafe extern "C" fn(*const WarpSeatArgs);
    let f: WarpSeatFn = unsafe { std::mem::transmute(base + warp_rva) };
    let args = WarpSeatArgs {
        ped: ped_ptr,
        veh: veh_ptr,
        seat: i32::from(seat_idx),
        _pad: 0,
    };
    unsafe { f(&args) };
    true
}

/// Argument block of `ped_warp_into_vehicle_seat`, as the game's own caller fills it. The seat is
/// read from `+0x10`; before v9 it was passed in a register the function ignores, so the engine
/// read whatever was on our stack there.
#[repr(C)]
struct WarpSeatArgs {
    ped: usize,
    veh: usize,
    seat: i32,
    _pad: u32,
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

    // 2. Front-wheel angle, written on every frame so it follows the driver's wheels.
    let steer = steer_to_apply(st.steer_angle);
    if unsafe { apply_vehicle_steer_angle(base, cv, rv.veh_ptr, steer) }
        && !rv.steer_seen
        && steer.abs() >= VEH_STEER_LOG_RAD
    {
        rv.steer_seen = true;
        crate::diag_log::log(
            "remote_veh_steer",
            &format!("vid={} steer={steer:+.3}", st.net_id.raw()),
        );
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
            if chain.len() >= MAX_ATTACHMENT_DEPTH || visited[..visited_len].contains(&cur) {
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
            siren_stage_changed: (next.siren_stage != prev.siren_stage).then_some(next.siren_stage),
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

/// Front-wheel angle (radians, positive turns left) in the vehicle component that the signatures
/// file resolves as `veh_comp_siren_get` (component slot `0x0C`, `0x160` bytes). On moving
/// traffic it follows `3.0 m x` path curvature, the wheelbase (read-only fit over ~700 samples
/// of 7 cars), and a parked car keeps its turned wheels there. On cars we pose it reads 0.
const VEH_STEER_ANGLE_OFF: usize = 0x148;
/// Largest wheel angle applied (beyond the full lock of road cars, ~0.6-0.7 rad).
const VEH_MAX_STEER_RAD: f32 = 0.9;
/// Wheels turned at least this far are logged once per remote car.
const VEH_STEER_LOG_RAD: f32 = 0.05;

/// Address of a vehicle's front-wheel angle, or `None` when the component is missing.
///
/// # Safety
/// Must run on the main script tick thread with a valid live `veh_ptr`.
unsafe fn vehicle_steer_angle_addr(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    veh_ptr: usize,
) -> Option<usize> {
    let rva = cv.veh_comp_siren_get?;
    if !is_plausible_user_ptr(base)
        || !is_plausible_user_ptr(veh_ptr)
        || (veh_ptr & 0x07) != 0
        || !crate::discovery::is_readable_range(veh_ptr + VEH_ECS_ENTITY_ID_OFF, 4)
    {
        return None;
    }
    let entity_id = unsafe { ((veh_ptr + VEH_ECS_ENTITY_ID_OFF) as *const u32).read_unaligned() };
    if entity_id == 0 {
        return None;
    }
    type GetCompFn = unsafe extern "C" fn(u32) -> *mut u8;
    let get_comp: GetCompFn = unsafe { std::mem::transmute(base + rva) };
    let comp_ptr = untag_ptr(unsafe { get_comp(entity_id) } as u64);
    (is_plausible_user_ptr(comp_ptr)
        && crate::discovery::is_writable_range(comp_ptr + VEH_STEER_ANGLE_OFF, 4))
    .then_some(comp_ptr + VEH_STEER_ANGLE_OFF)
}

/// The front-wheel angle of a car the game drives (the local player's), for sending.
///
/// # Safety
/// Must run on the main script tick thread with a valid live `veh_ptr`.
pub unsafe fn read_vehicle_steer_angle(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    veh_ptr: usize,
) -> Option<f32> {
    let addr = unsafe { vehicle_steer_angle_addr(base, cv, veh_ptr) }?;
    let raw = unsafe { (addr as *const f32).read_unaligned() };
    Some(steer_to_apply(raw))
}

/// A wheel angle made safe to send or apply: finite and within the full lock.
fn steer_to_apply(raw: f32) -> f32 {
    sanitize_f32(raw).clamp(-VEH_MAX_STEER_RAD, VEH_MAX_STEER_RAD)
}

/// Turns a remote car's front wheels to `steer` radians.
///
/// # Safety
/// Must run on the main script tick thread with a valid live `veh_ptr`.
unsafe fn apply_vehicle_steer_angle(
    base: usize,
    cv: &ResolvedCombatVehicleSync,
    veh_ptr: usize,
    steer: f32,
) -> bool {
    let Some(addr) = (unsafe { vehicle_steer_angle_addr(base, cv, veh_ptr) }) else {
        return false;
    };
    unsafe { (addr as *mut f32).write_unaligned(steer) };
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

    #[test]
    fn only_granted_weapons_are_allowed() {
        let mut granted = std::collections::HashSet::new();
        // A game character's own rifle, and the binoculars nobody gave.
        assert!(!weapon_allowed(0x298D_4E30, &granted));
        assert!(weapon_allowed(0, &granted));
        assert!(weapon_allowed(0xA120_AF7B, &granted));
        granted.insert(0x298D_4E30);
        assert!(weapon_allowed(0x298D_4E30, &granted));
        assert!(!weapon_allowed(0xA0F6_D6A7, &granted));
    }

    use super::*;

    #[test]
    fn held_items_are_retried_until_in_hand_then_dropped() {
        let t0 = Instant::now();
        let t = ItemHoldTry::new(0xA120_AF7B, t0);
        assert_eq!(t.next_at, t0 + ITEM_HOLD_RETRY);
        assert_eq!(next_hold_try(t, Some(true), t0), None, "held: done");
        let (t1, how) = next_hold_try(t, Some(false), t0).expect("first retry");
        assert_eq!(
            (t1.tries, how),
            (1, HoldMethod::Draw),
            "the first draw keeps the check"
        );
        let (t2, how) = next_hold_try(t1, None, t0).expect("second retry");
        assert_eq!((t2.tries, how), (2, HoldMethod::DrawSkipCheck));
        let (t3, how) = next_hold_try(t2, Some(false), t0).expect("third retry");
        assert_eq!(
            (t3.tries, how),
            (3, HoldMethod::Equip),
            "then the equip request"
        );
        let mut last = t3;
        while let Some((next, _)) = next_hold_try(last, Some(false), t0) {
            last = next;
        }
        assert_eq!(
            last.tries, ITEM_HOLD_MAX_TRIES,
            "gives up after the last try"
        );
        assert_eq!(
            HANDS_ENTRIES_OFF + HANDS_ENTRY_STRIDE * (HANDS_ENTRY_COUNT - 1),
            336
        );
        assert_eq!(
            ITEM_FLAG_PLAYER_ONLY_IN_HAND, 8,
            "flag 195 is bit 3 of info+0x8C"
        );
        assert_eq!(
            HandAllow::default().allow_a,
            None,
            "nothing written by default"
        );
    }

    #[test]
    fn give_request_matches_the_game_layout() {
        let q = build_give_request(0xA120_AF7B, GIVE_AMMO_NONE, true);
        let u32_at = |o: usize| u32::from_le_bytes(q[o..o + 4].try_into().unwrap());
        assert_eq!(u32_at(0x10), 0xA120_AF7B);
        assert_eq!(u32_at(0x18), 1);
        assert_eq!(u32_at(0x1C), u32::MAX);
        assert_eq!(u32_at(0x24), 0xE4DF_46D5);
        assert_eq!(u32_at(0x28), 1);
        assert_eq!(
            u32::from_le_bytes(
                build_give_request(1, 9, false)[0x28..0x2C]
                    .try_into()
                    .unwrap()
            ),
            0
        );
        let inv = InvRequest::new();
        assert_eq!(std::mem::align_of::<InvRequest>(), 16);
        assert_eq!(
            u64::from_le_bytes(inv.0[0x78..0x80].try_into().unwrap()),
            0xA121_2100
        );
        assert!(inv.0[..0x78].iter().chain(&inv.0[0x80..]).all(|&b| b == 0));
        assert_eq!(std::mem::size_of::<GameRef>(), 16);
    }

    #[test]
    fn combat_shot_aims_with_the_camera_when_armed() {
        let pistol = 0x1b06_d571;
        let bob = PlayerId(2);
        // Bob stands 10 m north, his chest 1 m above the shooter's feet.
        let remote = vec![(
            bob,
            PlayerState {
                pos: [0.0, 10.0, 1.0],
                ..PlayerState::default()
            },
        )];
        // Body faces east, the camera looks north from over the shoulder: the camera wins.
        let east = -std::f32::consts::FRAC_PI_2;
        let cam = Some(([0.5, -3.0, 1.7], [0.0, 1.0, -0.05]));
        let plan = plan_local_shot([0.0, 0.0, 0.0], east, pistol, cam, 250.0, &remote);
        assert!(plan.camera_aim);
        assert_eq!(plan.hit.map(|(p, _, _)| p), Some(bob));
        assert!(plan.dir[1] > 0.9, "aims north: {:?}", plan.dir);
        // Looking up at the sky: the shot goes up, not level.
        let up = Some(([0.0, -3.0, 1.7], [0.0, 0.6, 0.8]));
        let plan = plan_local_shot([0.0, 0.0, 0.0], 0.0, pistol, up, 250.0, &remote);
        assert!(plan.camera_aim && plan.dir[2] > 0.5 && plan.hit.is_none());
        // A punch ignores the camera and goes the way the body faces.
        let plan = plan_local_shot([0.0, 0.0, 0.0], east, 0, cam, 3.0, &remote);
        assert!(!plan.camera_aim);
        assert!(plan.dir[0] > 0.99 && plan.dir[2] == 0.0);
        // An unreadable camera (no forward vector) falls back to the body.
        let broken = Some(([0.0, -3.0, 1.7], [0.0, 0.0, 0.0]));
        let plan = plan_local_shot([0.0, 0.0, 0.0], 0.0, pistol, broken, 250.0, &remote);
        assert!(!plan.camera_aim && plan.dir[1] > 0.99);
    }

    #[test]
    fn health_is_the_engine_change_since_the_last_write() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        // Spawn: the engine reads 130, the server's full is 100.
        let mut r = HealthRef::new(100.0, t0);
        assert_eq!(r.server_health(130.0, 100.0), 100.0);
        r.capture(130.0, ms(50));
        assert!(!r.captured(), "waits for the write to settle");
        r.capture(130.0, ms(200));
        assert_eq!(r.server_health(130.0, 100.0), 100.0);
        // A fall takes 30 in the engine: 70 on the server's scale.
        assert_eq!(r.server_health(100.0, 100.0), 70.0);
        // Regen past the spawn value never reads above full.
        assert_eq!(r.server_health(150.0, 100.0), 100.0);
        // The server set 85 after a hit; the engine reads that back as 65.
        let mut r = HealthRef::new(85.0, ms(1000));
        assert_eq!(r.server_health(65.0, 100.0), 85.0);
        r.capture(65.0, ms(1200));
        assert_eq!(r.server_health(65.0, 100.0), 85.0);
        assert_eq!(r.server_health(55.0, 100.0), 75.0);
        assert_eq!(r.server_health(-30.0, 100.0), 0.0);
    }

    #[test]
    fn walking_into_a_wall_sends_no_walk_velocity() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let walk = [0.0, 1.2, 0.0];
        let at = [10.0, 20.0, 1.0];
        // Just stopped: the engine velocity still goes out.
        let (v, a) = blocked_foot_velocity(at, walk, None, ms(0));
        assert_eq!(v, walk);
        let (v, a) = blocked_foot_velocity([10.0, 20.01, 1.0], walk, Some(a), ms(100));
        assert_eq!(v, walk);
        // Pinned against the door for 150 ms: zero, keeping any vertical speed.
        let (v, a) = blocked_foot_velocity([10.01, 20.0, 1.0], [0.0, 1.2, -0.3], Some(a), ms(160));
        assert_eq!(v, [0.0, 0.0, -0.3]);
        // Really walking (5 cm per 33 ms): the engine velocity goes out every time.
        let mut a = a;
        for i in 1..20u64 {
            let p = [10.0, 20.0 + 0.05 * i as f32, 1.0];
            let (v, na) = blocked_foot_velocity(p, walk, Some(a), ms(160 + 33 * i));
            assert_eq!(v, walk, "step {i}");
            a = na;
        }
    }

    #[test]
    fn server_health_maps_onto_the_alive_band() {
        let close = |a: f32, b: f32| (a - b).abs() < 1e-3;
        // The player model: full 100, dead line 80 (2026-12-10 RE).
        let s = EngineHealthScale {
            dead_threshold: 80.0,
            max: 100.0,
        };
        assert!(close(s.to_engine(100.0, false), 100.0));
        assert!(close(s.to_engine(85.0, false), 97.0));
        assert!(
            close(s.to_engine(0.0, false), 80.2),
            "server 0 stays just alive"
        );
        assert!(close(s.to_engine(f32::NAN, false), 80.2));
        assert!(close(s.to_engine(40.0, true), 90.0), "downed: halfway up");
        assert!(close(s.to_engine(250.0, false), 100.0));
        for hp in [1.0f32, 37.0, 85.0, 100.0] {
            let back = s.to_server(s.to_engine(hp, false));
            assert!(close(back, hp), "{hp} -> {back}");
        }
        assert!(close(s.to_server(80.0), 0.0));
        assert!(close(s.to_server(70.0), 0.0), "under the dead line is 0");
        assert!(close(s.to_server(130.0), 100.0));
        assert!(close(s.to_server(f32::NAN), 0.0));
        // The threshold moved at the first set (80 -> 65 live): the band follows it.
        let moved = EngineHealthScale {
            dead_threshold: 65.0,
            max: 100.0,
        };
        assert!(close(moved.to_engine(50.0, false), 82.5));
        assert!(close(moved.to_server(82.5), 50.0));
        // No alive band left: the old mapping.
        let thin = EngineHealthScale {
            dead_threshold: 65.0,
            max: 65.0,
        };
        assert!(close(
            thin.to_engine(85.0, false),
            clamp_safe_ped_health(85.0, 65.0, false)
        ));
        assert!(close(
            thin.to_server(70.0),
            engine_to_server_health(70.0, 65.0)
        ));
    }

    #[test]
    fn a_shot_over_the_head_is_no_hit_as_on_the_server() {
        let bob = PlayerId(2);
        let remote = vec![(
            bob,
            PlayerState {
                pos: [0.0, 10.0, 1.0],
                ..PlayerState::default()
            },
        )];
        // Level shots past Bob 10 m north: 0.9 m above his pelvis is his head.
        assert!(find_shot_target_hit([0.0, 0.0, 1.9], [0.0, 1.0, 0.0], 50.0, &remote).is_some());
        // 1.1 m above was inside the old capsule, but the server refuses it.
        assert!(find_shot_target_hit([0.0, 0.0, 2.1], [0.0, 1.0, 0.0], 50.0, &remote).is_none());
        assert!(find_shot_target_hit([0.0, 0.0, -0.1], [0.0, 1.0, 0.0], 50.0, &remote).is_none());
    }

    #[test]
    fn a_band_of_zero_is_seen() {
        assert!(health_band_is_zero(65.0, 65.0));
        assert!(health_band_is_zero(65.2, 65.0));
        assert!(!health_band_is_zero(100.0, 80.0));
    }

    #[test]
    fn the_driven_car_is_known_as_the_servers_own_vehicle() {
        let me = PlayerId(17);
        let st = VehicleState {
            net_id: NetEntityId(11),
            owner: me,
            model: 0x72ff_33cb_56cb_afcb,
            pos: [-5291.2, 3508.4, 65.7],
            ..VehicleState::default()
        };
        let car = Some([-5291.0, 3508.0, 65.8]);
        let model = Some(st.model);
        let vid = NetEntityId(11);
        // Owned, same model, right there: ours, even before the client knows the id (12:54Z).
        assert!(is_own_driven_vehicle(
            vid,
            &st,
            NetEntityId::NONE,
            Some(me),
            model,
            car
        ));
        // The id it drives under.
        let other = VehicleState {
            owner: PlayerId(3),
            ..st.clone()
        };
        assert!(is_own_driven_vehicle(
            vid,
            &other,
            vid,
            Some(me),
            model,
            car
        ));
        // Someone else's car of that model, or ours elsewhere, or another model: not ours.
        assert!(!is_own_driven_vehicle(
            vid,
            &other,
            NetEntityId::NONE,
            Some(me),
            model,
            car
        ));
        let far = Some([-5200.0, 3508.0, 65.8]);
        assert!(!is_own_driven_vehicle(
            vid,
            &st,
            NetEntityId::NONE,
            Some(me),
            model,
            far
        ));
        assert!(!is_own_driven_vehicle(
            vid,
            &st,
            vid,
            Some(me),
            Some(1),
            car
        ));
        assert!(!is_own_driven_vehicle(
            vid,
            &st,
            NetEntityId::NONE,
            None,
            model,
            car
        ));
    }

    #[test]
    fn car_physics_follows_the_replicated_switch() {
        let mut bags = StateBagStore::new();
        for (value, mode) in [
            ("off", CarPhysicsMode::Off),
            ("wake", CarPhysicsMode::Wake),
            (" On ", CarPhysicsMode::Wake),
            ("OFF", CarPhysicsMode::Off),
        ] {
            bags.apply_authoritative_if_changed(
                BagTarget::Global,
                "__convar:car_physics",
                BagValue::Str(value.to_owned()),
                true,
            );
            assert_eq!(car_physics_mode(&bags), mode, "{value}");
        }
        assert_eq!(parse_car_physics_mode("probe"), None);
    }

    #[test]
    fn only_still_unclaimed_cars_count_as_idle_and_only_still_cars_are_shared() {
        let parked = VehicleState {
            owner: PlayerId::NONE,
            ..VehicleState::default()
        };
        assert!(is_idle_server_vehicle(&parked));
        // Rolling, driven or owned cars stream at the full radius.
        assert!(!is_idle_server_vehicle(&VehicleState {
            vel: [3.0, 0.0, 0.0],
            ..parked.clone()
        }));
        assert!(!is_idle_server_vehicle(&VehicleState {
            seat_occupants: vec![(0, PlayerId(4))],
            ..parked.clone()
        }));
        assert!(!is_idle_server_vehicle(&VehicleState {
            owner: PlayerId(4),
            ..parked.clone()
        }));
        // A street car is shared only after it was seen standing on the same spot.
        assert!(!ambient_car_stood_still(None, [10.0, 0.0, 0.0]));
        assert!(ambient_car_stood_still(
            Some([10.0, 0.0, 0.0]),
            [10.1, 0.05, 0.0]
        ));
        assert!(!ambient_car_stood_still(
            Some([10.0, 0.0, 0.0]),
            [14.0, 0.0, 0.0]
        ));
    }

    // A car of the same model passing 4 m from a server car is not bound to it, and idle cars
    // stream closer than driven ones, with hysteresis.
    const _: () = assert!(ADOPT_MATCH_RADIUS_M < 4.0);
    const _: () = assert!(IDLE_VEH_STREAM_IN_RADIUS_M < IDLE_VEH_STREAM_OUT_RADIUS_M);
    const _: () = assert!(IDLE_VEH_STREAM_OUT_RADIUS_M < VEH_STREAM_IN_RADIUS_M);

    #[test]
    fn a_fall_through_the_world_after_a_teleport_is_put_back() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut g = LandingGuard::new([-5329.7, 3437.0, 67.0], 0.0, t0);
        // No ground streamed in yet: the player falls and is put back until it stands.
        assert_eq!(g.step(66.8, None, at(100)), LandingAction::Wait);
        assert_eq!(g.step(62.0, None, at(900)), LandingAction::PutBack);
        assert_eq!(g.step(66.9, Some(65.7), at(1_000)), LandingAction::Wait);
        assert_eq!(g.step(66.7, Some(65.7), at(3_500)), LandingAction::Wait);
        assert_eq!(g.step(66.7, Some(65.7), at(4_100)), LandingAction::Done);
        assert_eq!(g.put_backs, 1);
        // A spot high above the ground (a script finding the ground from the sky): the player
        // falls to the ground and lands; only a fall below the ground is put back.
        let mut sky = LandingGuard::new([0.0, 0.0, 1000.0], 0.0, t0);
        assert_eq!(sky.step(400.0, Some(65.0), at(500)), LandingAction::Wait);
        assert_eq!(sky.step(66.0, Some(65.0), at(9_000)), LandingAction::Done);
        assert_eq!(
            sky.step(-300.0, Some(65.0), at(9_100)),
            LandingAction::PutBack
        );
        // A roof over the spot does not lift the floor.
        let mut inside = LandingGuard::new([0.0, 0.0, 30.0], 0.0, t0);
        assert_eq!(inside.step(29.5, Some(42.0), at(100)), LandingAction::Wait);
        assert_eq!(
            inside.step(20.0, Some(42.0), at(200)),
            LandingAction::PutBack
        );
        // Watched no longer than the limit.
        assert_eq!(inside.step(-300.0, None, at(20_000)), LandingAction::GiveUp);
        // Pushed up onto a roof: moved to the fallback spot, again if something puts it back up
        // (a model swap recreating the ped where it stood), then lands there.
        let mut slot = LandingGuard::new([-2311.0, -719.5, 10.25], 0.0, t0);
        slot.fallback = Some(([-2309.5, -718.0, 10.25], 0.0));
        assert_eq!(slot.step(15.6, Some(18.4), at(500)), LandingAction::PutBack);
        assert_eq!(slot.target, [-2309.5, -718.0, 10.25]);
        assert_eq!(slot.step(15.6, Some(18.4), at(550)), LandingAction::PutBack);
        assert_eq!(slot.step(10.2, Some(18.4), at(600)), LandingAction::Wait);
        assert_eq!(slot.step(10.2, Some(18.4), at(3_700)), LandingAction::Done);
        assert_eq!(slot.rise_put_backs, 2);
        // Not more than the limit: a spot that keeps pushing the player up is left.
        let mut roof = LandingGuard::new([0.0, 0.0, 10.0], 0.0, t0);
        roof.fallback = Some(([1.0, 0.0, 10.0], 0.0));
        for ms in 1..=LANDING_RISE_TRIES {
            assert_eq!(
                roof.step(15.0, None, at(u64::from(ms))),
                LandingAction::PutBack
            );
        }
        assert_eq!(roof.step(15.0, None, at(100)), LandingAction::Wait);
        // Without a fallback, standing higher is left alone (a server spot on a slope).
        let mut plain = LandingGuard::new([0.0, 0.0, 30.0], 0.0, t0);
        assert_eq!(plain.step(36.0, Some(35.0), at(100)), LandingAction::Wait);
    }

    #[test]
    fn rel32_call_targets_are_decoded() {
        let mut code = [0x90u8; 32];
        code[8] = 0xE8;
        code[9..13].copy_from_slice(&16i32.to_le_bytes());
        let at = code.as_ptr() as usize + 8;
        assert_eq!(rel32_call_target(at), Some(at + 5 + 16));
        assert_eq!(rel32_call_target(at + 1), None);
    }

    #[test]
    fn a_veh_car_inside_a_building_moves_to_open_ground_around_the_player() {
        // The player stands at z 66 (feet 65) facing north; a building with its roof at z 75
        // covers y > 3.
        let building = |_: f32, y: f32| Some(if y > 3.0 { 75.0 } else { 65.0 });
        let player = [0.0, 0.0, 66.0];
        // Spot 4.8 m ahead is inside: the right side (east) is open.
        assert_eq!(
            own_vehicle_spot(player, [0.0, 4.8, 66.35], building),
            OwnVehSpot::Move {
                pos: [4.8, 0.0, 65.6],
                dir: "right"
            }
        );
        // Open ground: the server's spot is kept, and also when the ground cannot be probed.
        assert_eq!(
            own_vehicle_spot(player, [0.0, 4.8, 66.35], |_, _| Some(65.2)),
            OwnVehSpot::Keep
        );
        assert_eq!(
            own_vehicle_spot(player, [0.0, 4.8, 66.35], |_, _| None),
            OwnVehSpot::Keep
        );
        // Walls north, east and west: behind is open.
        let alley = |x: f32, y: f32| Some(if y > 3.0 || x.abs() > 3.0 { 75.0 } else { 65.0 });
        assert_eq!(
            own_vehicle_spot(player, [0.0, 4.8, 66.35], alley),
            OwnVehSpot::Move {
                pos: [0.0, -4.8, 65.6],
                dir: "behind"
            }
        );
        // Nothing open anywhere: the car goes where the player stands (they get in it).
        let inside = |x: f32, y: f32| Some(if x.abs() + y.abs() > 1.0 { 75.0 } else { 65.0 });
        assert_eq!(
            own_vehicle_spot(player, [0.0, 4.8, 66.35], inside),
            OwnVehSpot::Move {
                pos: [0.0, 0.0, 65.6],
                dir: "player"
            }
        );
        // A drop of 4 m ahead counts as closed too.
        let ledge = |_: f32, y: f32| Some(if y > 3.0 { 61.0 } else { 65.0 });
        assert!(matches!(
            own_vehicle_spot(player, [0.0, 4.8, 66.35], ledge),
            OwnVehSpot::Move { dir: "right", .. }
        ));
    }

    #[test]
    fn a_talking_face_is_held_while_voice_comes_in_and_released_after() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        assert_eq!(voice_face_action(false, false, None, t0), None);
        assert_eq!(voice_face_action(true, false, None, t0), Some(true));
        assert_eq!(
            voice_face_action(true, true, Some(t0), ms(50)),
            None,
            "held by the tag"
        );
        assert_eq!(voice_face_action(true, true, Some(t0), ms(100)), Some(true));
        assert_eq!(
            voice_face_action(false, true, Some(t0), ms(30)),
            Some(false)
        );
        assert_eq!(voice_face_action(true, false, Some(t0), ms(10)), Some(true));
    }

    #[test]
    fn the_armor_bar_is_the_worn_pieces_share() {
        let close = |a: Option<f32>, b: f32| a.is_some_and(|a| (a - b).abs() < 1e-3);
        assert_eq!(armor_fraction(&[(0, 0.0, 0.0); 6]), None);
        assert!(close(
            armor_fraction(&[(1, 50.0, 100.0), (0, 90.0, 100.0)]),
            50.0
        ));
        assert!(close(
            armor_fraction(&[(1, 30.0, 40.0), (2, 60.0, 60.0)]),
            90.0
        ));
        assert!(close(armor_fraction(&[(1, 500.0, 100.0)]), 100.0));
        assert_eq!(armor_fraction(&[(1, f32::NAN, 100.0)]), None);
    }

    #[test]
    fn a_relayed_shot_stops_short_of_the_local_player() {
        let close = |a: [f32; 3], b: [f32; 3]| dist_sq_3d(a, b) < 1e-6;
        let o = [0.0, 0.0, 1.0];
        let t = [20.0, 0.0, 1.0];
        // Nobody near the line: the full shot.
        assert!(close(cosmetic_shot_end(o, t, Some([10.0, 5.0, 1.0])), t));
        assert!(close(cosmetic_shot_end(o, t, None), t));
        // Aimed at us 10 m away: it ends 1.5 m before us.
        assert!(close(
            cosmetic_shot_end(o, [10.0, 0.0, 1.0], Some([10.0, 0.0, 1.0])),
            [8.5, 0.0, 1.0]
        ));
        // Passing 1 m beside us on the way to something else: also short.
        assert!(close(
            cosmetic_shot_end(o, t, Some([10.0, 1.0, 1.0])),
            [8.5, 0.0, 1.0]
        ));
        // Point blank: nothing left of the line.
        assert!(close(
            cosmetic_shot_end(o, [1.0, 0.0, 1.0], Some([1.0, 0.0, 1.0])),
            o
        ));
    }

    #[test]
    fn the_fire_parameters_match_the_engine_callers_layout() {
        let end = [1.0f32, 2.0, 3.0, 0.0];
        let p = cosmetic_fire_params(0x1234_5678, &raw const end);
        let u64_at = |o: usize| u64::from_le_bytes(p[o..o + 8].try_into().unwrap());
        let f32_at = |o: usize| f32::from_le_bytes(p[o..o + 4].try_into().unwrap());
        assert_eq!(u64_at(0x50), 0x1234_5678, "firer");
        assert_eq!(u64_at(0x78), &raw const end as usize as u64, "end point");
        assert_eq!(u64_at(0x68), 0, "the weapon's own muzzle");
        assert_eq!(u64_at(0x70), 0);
        assert_eq!(f32_at(0xE8), 0.0, "no damage");
        assert_eq!(f32_at(0x24), 1.0);
        assert_eq!(u64_at(0x2C), 0xFFFF_FFFF_0000_0000);
        assert_eq!(u64_at(0x38), u64::MAX);
        assert_eq!(u64_at(0x40), 0);
        assert_eq!(p[0x48], 2);
        assert_eq!(p[0xDC], 1);
        assert_eq!(u64_at(0xD4), 0x0000_0010_003F_FFFF);
        assert_eq!(f32_at(0xF0), -f32::MAX);
        assert_eq!(
            u32::from_le_bytes(p[0x109..0x10D].try_into().unwrap()),
            0x101
        );
    }

    #[test]
    fn a_player_put_in_a_held_seat_moves_to_the_first_free_one() {
        let mut occupied = [false; VEH_SEAT_COUNT];
        occupied[0] = true; // us, in the driver seat another player holds
        assert_eq!(local_seat_yield_target(&[0], &occupied, 0), Some(1));
        assert_eq!(local_seat_yield_target(&[0], &occupied, 1), Some(2));
        occupied[1] = true;
        assert_eq!(local_seat_yield_target(&[0, 2], &occupied, 0), Some(3));
        assert_eq!(local_seat_yield_target(&[0, 2], &occupied, 1), Some(4));
        assert_eq!(
            local_seat_yield_target(&[0], &[true; VEH_SEAT_COUNT], 0),
            None
        );
        assert_eq!(local_seat_yield_target(&[0], &occupied, 6), None);
    }

    #[test]
    fn combat_engine_health_maps_back_to_the_server_scale() {
        for hp in [0.0f32, 1.0, 37.0, 100.0] {
            let engine = clamp_safe_ped_health(hp, 100.0, false);
            let back = engine_to_server_health(engine, 100.0);
            assert!(
                (back - hp.max(1.0)).abs() < 0.01,
                "{hp} -> {engine} -> {back}"
            );
        }
        assert_eq!(engine_to_server_health(150.0, 0.0), 150.0);
        assert_eq!(engine_to_server_health(f32::NAN, 100.0), 0.0);
        assert_eq!(engine_to_server_health(50.0, 100.0), 0.0);
    }

    #[test]
    fn v9_seat_warp_args_carry_the_seat_at_0x10() {
        assert_eq!(std::mem::offset_of!(WarpSeatArgs, ped), 0);
        assert_eq!(std::mem::offset_of!(WarpSeatArgs, veh), 8);
        assert_eq!(std::mem::offset_of!(WarpSeatArgs, seat), 0x10);
        assert_eq!(std::mem::size_of::<WarpSeatArgs>(), 0x18);
    }

    #[test]
    fn v9_ped_seat_state_reads_the_vehicle_component() {
        let (comp, ped, veh) = (0x2_6c28_b670usize, 0x2_6268_e4c0usize, 0x2_62d6_eb40usize);
        // The engine tags pointers in their low bits.
        let back = ped as u64 | 0x3;
        assert_eq!(
            classify_ped_seat(comp, back, ped, PED_IN_VEHICLE_BIT, veh as u64 | 1),
            PedSeatState::InVehicle { comp, veh }
        );
        // Flag clear: on foot, even with a stale vehicle pointer left behind.
        assert_eq!(
            classify_ped_seat(comp, back, ped, 0, veh as u64),
            PedSeatState::OnFoot
        );
        assert_eq!(
            classify_ped_seat(comp, back, ped, PED_IN_VEHICLE_BIT, 0),
            PedSeatState::OnFoot
        );
        // A component that belongs to another ped is never used.
        assert_eq!(
            classify_ped_seat(comp, 0x2_6268_d4c0, ped, PED_IN_VEHICLE_BIT, veh as u64),
            PedSeatState::Unknown
        );
    }

    #[test]
    fn v9_unseat_runs_only_for_a_live_vehicle_with_the_signature() {
        let seated = PedSeatState::InVehicle {
            comp: 0x1_0000_0000,
            veh: 0x2_0000_0000,
        };
        assert_eq!(plan_unseat(seated, true, true), Ok(0x1_0000_0000));
        assert_eq!(
            plan_unseat(seated, false, true),
            Err(UnseatOutcome::VehicleGone)
        );
        assert_eq!(
            plan_unseat(seated, true, false),
            Err(UnseatOutcome::Unavailable)
        );
        assert_eq!(
            plan_unseat(PedSeatState::OnFoot, true, true),
            Err(UnseatOutcome::OnFoot)
        );
        assert_eq!(
            plan_unseat(PedSeatState::Unknown, true, true),
            Err(UnseatOutcome::Unknown)
        );
        // Bit 34 set (finish inside the call), bit 4 set as in the game's own instant exit.
        assert_eq!(
            PED_LEAVE_VEHICLE_INSTANT_FLAGS & 0x4_0000_0010,
            0x4_0000_0010
        );
    }

    #[test]
    fn v9_engine_walk_counts_forward_progress_not_wall_pushback() {
        let o = [0.0, 0.0, 0.0];
        // Network moved 1 m along +x; the engine walked the ped 0.9 m the same way.
        let (eng, net) = engine_walk_step(o, [0.9, 0.0, 0.0], o, [1.0, 0.0, 0.0]);
        assert!((eng - 0.9).abs() < 1e-6 && (net - 1.0).abs() < 1e-6);
        // Written into a wall, the engine pushed the ped 0.8 m back: no walking counted.
        let (eng, _) = engine_walk_step(o, [-0.8, 0.0, 0.0], o, [1.0, 0.0, 0.0]);
        assert_eq!(eng, 0.0);
        // Sideways push-out along the wall counts nothing either.
        let (eng, _) = engine_walk_step(o, [0.0, 0.7, 0.0], o, [1.0, 0.0, 0.0]);
        assert!(eng.abs() < 1e-6);
        // Standing network position: no sample.
        assert_eq!(engine_walk_step(o, [0.5, 0.0, 0.0], o, o), (0.0, 0.0));
    }

    #[test]
    fn v9_1_seat_warp_retries_until_the_vehicle_has_its_seat_component() {
        // Measured in game: a new vehicle gets its seat component 75–810 ms after it appears,
        // and every warp before that is refused.
        let t0 = Instant::now();
        let target = (NetEntityId(7), 0i8, 0x1000usize);
        let mut t = SeatTry::new(target, t0);
        assert_eq!(t.next_at, t0, "the first attempt runs at once");
        // Attempts keep coming every 100 ms well past the slowest measured vehicle.
        let mut now = t0;
        while now.duration_since(t0) < Duration::from_millis(1300) {
            t.refused(now);
            assert!(t.next_at.duration_since(now) <= Duration::from_millis(100));
            now = t.next_at;
        }
        assert_eq!(t.tries, 13);
        let fast: Duration = (1..=20).map(seat_retry_delay).sum();
        assert_eq!(fast, Duration::from_secs(2));
        assert_eq!(seat_retry_delay(21), Duration::from_millis(500));
        assert_eq!(seat_retry_delay(41), Duration::from_secs(2));
        assert_eq!(seat_retry_delay(u16::MAX), Duration::from_secs(2));
        // A ped stuck outside a vehicle logs a handful of lines, not one per attempt.
        let logged: Vec<u16> = (1..=100).filter(|&a| should_log_seat_attempt(a)).collect();
        assert_eq!(logged, [1, 2, 4, 8, 16, 32, 64]);
    }

    #[test]
    fn v9_6_wheel_angles_pass_through_within_the_full_lock() {
        // A drive bot's 15 m circle (2.9 m wheelbase) and a road car's full lock pass unchanged.
        for angle in [(2.9f32 / 15.0).atan(), -0.19, 0.7, -0.7, 0.0] {
            assert_eq!(steer_to_apply(angle), angle);
        }
        assert_eq!(steer_to_apply(5.0), VEH_MAX_STEER_RAD);
        assert_eq!(steer_to_apply(-5.0), -VEH_MAX_STEER_RAD);
        assert_eq!(steer_to_apply(f32::NAN), 0.0);
        // The wire keeps i8 steps of 1/64 rad, so the largest angle still fits and a bot's
        // circle arrives within half a step.
        let wire = |a: f32| f32::from((a * 64.0).round() as i8) / 64.0;
        assert_eq!(
            wire(VEH_MAX_STEER_RAD),
            (VEH_MAX_STEER_RAD * 64.0).round() / 64.0
        );
        let circle = (2.9f32 / 15.0).atan();
        assert!((wire(circle) - circle).abs() <= 0.5 / 64.0);
        assert!(wire(circle).abs() >= VEH_STEER_LOG_RAD);
    }

    #[test]
    fn v9_5_seat_entries_hold_index_and_generation_without_the_type() {
        // Pairs read live: ped handle -> its entry in the car's seat list.
        for (ped, entry) in [
            (0x0046_009D, 0x2_009D),
            (0x0046_003E, 0x2_003E),
            (0x0086_009A, 0x4_009A),
            (0x0086_0014, 0x4_0014),
        ] {
            assert_eq!(seat_entry_of_handle(ped), entry, "{ped:08x}");
        }
        let mut seats = [HANDLE_INDEX_MASK; VEH_SEAT_COUNT];
        seats[1] = 0x2_003E;
        assert_eq!(seat_of_handle(&seats, 0x0046_003E), Some(1));
        // Same index, other generation: a different ped.
        assert_eq!(seat_of_handle(&seats, 0x0086_003E), None);
        assert_eq!(seat_of_handle(&seats, 0xFFFF_FFFF), None);
        assert!(!seats_all_empty(&seats));
        assert!(seats_all_empty(&[HANDLE_INDEX_MASK; VEH_SEAT_COUNT]));
        // Alone in the car at any list index: the driver (a Sultan lists its driver at 2).
        assert_eq!(local_seat_from_entries(&seats, 0x0046_003E, None), 0);
        let mut sultan = [HANDLE_INDEX_MASK; VEH_SEAT_COUNT];
        sultan[2] = seat_entry_of_handle(0x0086_0000);
        assert_eq!(local_seat_from_entries(&sultan, 0x0086_0000, Some(0)), 0);
        // Not listed yet (getting in): the driver's seat only when nobody else is in.
        assert_eq!(
            local_seat_from_entries(&[HANDLE_INDEX_MASK; VEH_SEAT_COUNT], 0x0086_0000, None),
            0
        );
        assert_eq!(local_seat_from_entries(&seats, 0x0086_0000, None), 1);
        // Two in a Sultan: the one in the driver's seat (list index 2) drives, the other one is a
        // passenger even at list index 0.
        sultan[0] = seat_entry_of_handle(0x0046_003E);
        assert_eq!(local_seat_from_entries(&sultan, 0x0086_0000, Some(2)), 0);
        assert_eq!(local_seat_from_entries(&sultan, 0x0046_003E, Some(2)), 1);
        // With someone else in the car and no driver index read, the listed index stands.
        seats[0] = 0x4_0014;
        assert_eq!(local_seat_from_entries(&seats, 0x0086_0000, None), 1);
        assert_eq!(local_seat_from_entries(&seats, 0x0086_0014, None), 0);
        assert_eq!(local_seat_from_entries(&seats, 0x0046_003E, None), 1);
        assert_eq!(local_seat_from_entries(&seats, 0x0046_003E, Some(0)), 1);
        assert_eq!(local_seat_from_entries(&seats, 0x0086_0014, Some(0)), 0);
    }

    #[test]
    fn v9_4_adopted_engine_cars_read_their_population_type() {
        // An engine parked car (type 5) next to the old previous-type bits and unrelated flags.
        let parked = (5 << 18) | (2 << 22) | 0x8000_0001;
        assert_eq!(entity_pop_type(parked), 5);
        assert_eq!(
            entity_pop_type(VEH_POP_TYPE_MISSION << 18),
            VEH_POP_TYPE_MISSION
        );
        assert_eq!(entity_pop_type(0xFFFF_FFFF), 0xF);
    }

    #[test]
    fn v9_3_remote_cars_are_created_as_mission_cars() {
        // 5 (random ambient) let the engine's population manager delete server cars by itself.
        assert_eq!(VEH_POP_TYPE_MISSION, 7);
    }

    #[test]
    fn v9_2_seat_change_keeps_ped_and_vehicle_alive_until_the_engine_job_ran() {
        // The instant warp-out queues a job that reads the ped and its vehicle about one frame
        // later; deleting either first crashed the client on `bot clear`.
        let t0 = Instant::now();
        let (ped, veh, other) = (0x1000usize, 0x2000usize, 0x3000usize);
        let d = |kind, ptr| DeferredDestroy {
            kind,
            ptr,
            handle: 1,
            vtable: 2,
        };
        let mut f = SeatChangeFence::default();
        f.record(ped, veh, 10, t0);
        assert!(f.park_if_held(d(DeferredKind::Ped, ped)));
        assert!(f.park_if_held(d(DeferredKind::Vehicle, veh)));
        assert!(
            !f.park_if_held(d(DeferredKind::Vehicle, other)),
            "unrelated: deleted now"
        );
        assert!(!f.park_if_held(d(DeferredKind::Ped, 0)));
        assert!(f.park_if_held(d(DeferredKind::Ped, ped)));
        assert_eq!(f.parked.len(), 2, "parking twice keeps one entry");
        assert!(f.is_parked(veh) && !f.is_parked(other));
        // Frames alone, or time alone, do not end the fence.
        f.expire(10 + SEAT_CHANGE_FENCE_TICKS, t0 + Duration::from_millis(16));
        assert!(f.take_released().is_empty());
        f.expire(11, t0 + Duration::from_secs(1));
        assert!(f.take_released().is_empty());
        // Both: the ped and its vehicle are released together.
        f.expire(10 + SEAT_CHANGE_FENCE_TICKS, t0 + SEAT_CHANGE_FENCE);
        let mut released = f.take_released();
        released.sort_by_key(|x| x.ptr);
        assert_eq!(
            released,
            [d(DeferredKind::Ped, ped), d(DeferredKind::Vehicle, veh)]
        );
        assert!(f.is_idle() && !f.holds(veh));
    }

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
            assert!(!apply_vehicle_lights_comp(
                0,
                &cv,
                0,
                vehicle_flags::HEADLIGHTS
            ));
            assert!(!apply_vehicle_lights_comp(
                0x1000_0000,
                &empty,
                0x2000_0000,
                0xFF
            ));
            assert!(!apply_vehicle_siren_active(0, &cv, 0, true));
            assert!(!apply_vehicle_siren_active(
                0x1000_0000,
                &cv,
                0x2000_0003,
                true
            ));
            assert!(!apply_vehicle_door_state(
                0x1000_0000,
                &cv,
                0x2000_0000,
                9,
                false,
                true
            ));
            assert!(!apply_vehicle_tyre_burst(
                0x1000_0000,
                &cv,
                0x2000_0000,
                9,
                true,
                true
            ));
            assert!(!apply_vehicle_window_state(
                0x1000_0000,
                &cv,
                0x2000_0000,
                9,
                true,
                true
            ));
        }
    }

    #[test]
    fn v3_local_swap_preload_bypass_injects_var12_zeroes_req_and_skips_sync_flush() {
        assert!(var12_needs_random_outfit(&[0u8; 12]));
        assert!(!var12_needs_random_outfit(&[
            0x78, 0x56, 0x34, 0x12, 0, 0, 0, 0, 0x14, 0, 1, 0xff
        ]));

        let expected_var12 = [
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x14, 0x00, 0x01, 0xff,
        ];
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
        buf.push(
            t0,
            [0.0, 0.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
            [30.0, 0.0, 0.0],
            [0.0; 3],
            0.0,
        );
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
        buf.push(
            t0,
            [10.0, 0.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
            [20.0, 0.0, 0.0],
            [0.0; 3],
            0.0,
        );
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
            veh_ptr, None, None, false, true, false, 100.0, t0,
        ));
        // Recently exited local car must be protected for 5 seconds.
        assert!(!should_sweep_ambient_vehicle(
            veh_ptr,
            None,
            Some((veh_ptr, t0)),
            false,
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
            false,
            100.0,
            t0 + Duration::from_secs(6),
        ));
        // One of the player's last cars is never swept, however long ago they left it.
        assert!(!should_sweep_ambient_vehicle(
            veh_ptr,
            None,
            Some((veh_ptr, t0)),
            false,
            false,
            true,
            100.0,
            t0 + Duration::from_secs(600),
        ));
    }

    #[test]
    fn recent_local_cars_keep_the_last_eight_newest_first() {
        let mut ring = VecDeque::new();
        for h in 1..=10u32 {
            note_recent_local_vehicle(&mut ring, h);
        }
        assert_eq!(
            ring.iter().copied().collect::<Vec<_>>(),
            vec![10, 9, 8, 7, 6, 5, 4, 3]
        );
        // Sitting in an older car again moves it to the front without a duplicate.
        note_recent_local_vehicle(&mut ring, 5);
        assert_eq!(
            ring.iter().copied().collect::<Vec<_>>(),
            vec![5, 10, 9, 8, 7, 6, 4, 3]
        );
        note_recent_local_vehicle(&mut ring, 0);
        assert_eq!(ring.len(), RECENT_LOCAL_VEHICLES);
    }

    #[test]
    fn only_other_models_on_the_spot_that_are_not_spared_block_a_spawn() {
        let spot = [100.0, 200.0, 30.0];
        let cars = [
            (0x10, 0xAA, [101.0, 200.0, 30.0]), // same model: adopted elsewhere, never a blocker
            (0x20, 0xBB, [102.5, 200.0, 30.0]), // other model 2.5 m away
            (0x30, 0xBB, [100.0, 200.5, 30.0]), // other model 0.5 m away
            (0x40, 0xCC, [104.0, 200.0, 30.0]), // 4 m away: not on the spot
            (0x50, 0xDD, [100.0, 201.0, 30.0]), // spared (the player's own / a tracked car)
        ];
        let got = spawn_blockers(&cars, 0xAA, spot, |p| p == 0x50);
        assert_eq!(
            got.iter().map(|b| b.0).collect::<Vec<_>>(),
            vec![0x30, 0x20]
        );
        assert!((got[0].2 - 0.5).abs() < 1e-4);
    }

    #[test]
    fn new_cars_wait_while_the_games_vehicle_table_fills() {
        assert!(
            new_vehicle_table_has_room(None),
            "unknown table: never block"
        );
        assert!(new_vehicle_table_has_room(Some(0)));
        assert!(new_vehicle_table_has_room(Some(NEW_VEH_TABLE_HOLD_AT - 1)));
        assert!(!new_vehicle_table_has_room(Some(NEW_VEH_TABLE_HOLD_AT)));
        assert!(!new_vehicle_table_has_room(Some(NEW_VEH_TABLE_CAPACITY)));
        const _: () = assert!(NEW_VEH_TABLE_HOLD_AT < NEW_VEH_TABLE_CAPACITY);
    }

    #[test]
    fn a_walker_stays_on_the_ground_for_small_height_differences() {
        let t0 = Instant::now();
        let mut h = PedHeightFollow::default();
        // A curb or a slope: the engine's ground wins, however long it lasts.
        for i in 0..50 {
            let now = t0 + Duration::from_millis(i * 20);
            assert_eq!(
                h.step(10.0, 10.3, 0.0, now),
                (10.0, PedHeightAction::Ground)
            );
        }
        // Walking up stairs is no jump.
        assert_eq!(
            h.step(10.0, 10.2, 1.8, t0 + Duration::from_secs(2)),
            (10.0, PedHeightAction::Ground)
        );
        // A teleport or a fall: snap, as before.
        assert_eq!(
            h.step(10.0, 14.0, 0.0, t0 + Duration::from_secs(3)),
            (14.0, PedHeightAction::Snap)
        );
        assert_eq!(
            h.step(f32::NAN, 14.0, 0.0, t0 + Duration::from_secs(3)).1,
            PedHeightAction::Snap
        );
    }

    #[test]
    fn a_jump_is_never_copied_nor_mistaken_for_a_ledge() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut h = PedHeightFollow::default();
        assert_eq!(h.step(10.0, 10.0, 0.0, at(0)).1, PedHeightAction::Ground);
        // Take-off, the top and the fall: the ped stays on this client's ground throughout,
        // although the jump is higher than the ledge rule's 0.45 m for longer than 0.4 s.
        assert_eq!(
            h.step(10.0, 10.05, 4.0, at(20)),
            (10.0, PedHeightAction::Ground)
        );
        assert!(h.is_jumping());
        for ms in [150, 300, 420, 550, 650] {
            assert_eq!(h.step(10.0, 10.8, -0.1, at(ms)).1, PedHeightAction::Ground);
        }
        assert_eq!(h.step(10.0, 10.3, -3.5, at(700)).1, PedHeightAction::Ground);
        assert_eq!(
            h.step(10.0, 10.0, 0.0, at(840)),
            (10.0, PedHeightAction::Ground)
        );
        assert!(!h.is_jumping());
        // A jump that never reports falling ends on its own.
        h.step(10.0, 10.1, 3.0, at(2000));
        assert!(h.is_jumping());
        h.step(10.0, 10.6, 1.0, at(3000));
        assert!(h.is_jumping());
        h.step(10.0, 10.0, 1.0, at(3600));
        assert!(!h.is_jumping());
    }

    #[test]
    fn a_player_on_a_roof_is_placed_once_and_left_on_the_ground_where_this_client_has_none() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut h = PedHeightFollow::default();
        // Stood up on a roof 1.4 m up: drawn on the ground for 0.4 s, then placed.
        assert_eq!(
            h.step(10.0, 11.4, 0.0, at(0)),
            (10.0, PedHeightAction::Ground)
        );
        assert_eq!(
            h.step(10.0, 11.4, 0.0, at(300)),
            (10.0, PedHeightAction::Ground)
        );
        assert_eq!(
            h.step(10.0, 11.4, 0.0, at(400)),
            (11.4, PedHeightAction::Place)
        );
        // The roof is there: the engine keeps it up, nothing more to do.
        assert_eq!(
            h.step(11.4, 11.4, 0.0, at(500)),
            (11.4, PedHeightAction::Ground)
        );
        assert!(!h.up_blocked(at(500)));
        // No roof here: the engine dropped it; a second move within 2 s is not made, and none
        // for 10 s.
        assert_eq!(h.step(10.0, 11.4, 0.0, at(700)).1, PedHeightAction::Ground);
        assert_eq!(
            h.step(10.0, 11.4, 0.0, at(1100)),
            (10.0, PedHeightAction::Ground)
        );
        assert!(h.up_blocked(at(1100)));
        assert_eq!(h.step(10.0, 11.4, 0.0, at(6000)).1, PedHeightAction::Ground);
        // After the hold, the usual 0.4 s first.
        h.step(10.0, 11.4, 0.0, at(11_000));
        assert_eq!(
            h.step(10.0, 11.4, 0.0, at(11_200)).1,
            PedHeightAction::Ground
        );
        assert_eq!(
            h.step(10.0, 11.4, 0.0, at(11_600)).1,
            PedHeightAction::Place
        );
        // A later roof somewhere else is placed as usual.
        let mut h = PedHeightFollow::default();
        h.step(10.0, 11.4, 0.0, at(0));
        assert_eq!(h.step(10.0, 11.4, 0.0, at(400)).1, PedHeightAction::Place);
        h.step(11.4, 11.4, 0.0, at(500));
        h.step(11.4, 12.4, 0.0, at(3000));
        assert_eq!(h.step(11.4, 12.4, 0.0, at(3400)).1, PedHeightAction::Place);
    }

    #[test]
    fn a_copy_standing_on_something_the_sender_does_not_is_moved_down_at_most_every_2_s() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut h = PedHeightFollow::default();
        assert_eq!(h.step(11.0, 10.0, 0.0, at(0)).1, PedHeightAction::Ground);
        assert_eq!(
            h.step(11.0, 10.0, 0.0, at(400)),
            (10.0, PedHeightAction::Place)
        );
        // The engine pushed it back up: never held inside whatever it stands on.
        assert_eq!(h.step(11.0, 10.0, 0.0, at(500)).1, PedHeightAction::Ground);
        assert_eq!(h.step(11.0, 10.0, 0.0, at(900)).1, PedHeightAction::Ground);
        assert!(!h.up_blocked(at(900)));
        assert_eq!(
            h.step(11.0, 10.0, 0.0, at(2400)),
            (10.0, PedHeightAction::Place)
        );
    }

    #[test]
    fn missing_guard_components_are_named_for_the_log() {
        assert_eq!(ped_guard_slot_names(0), "");
        assert_eq!(ped_guard_slot_names(0b10_0001), "task,task_part");
        assert_eq!(
            ped_guard_slot_names(0xFF),
            "task,clothing,clear_tasks,health,config,task_part"
        );
        assert!(PED_GUARD_SLOTS.len() <= 8, "the mask is a u8");
    }
}
