//! Standalone AOB-resolved world synchronization for `americasm.asi`:
//! - Remote player ped lifecycle (`CreatePed`, `PostCreate`, valid handle/vtable guard,
//!   ground-Z preservation, fast `r9b = 0` step, idle-skip + distance cadence, clean despawn)
//! - Remote vehicle 6-DOF lifecycle (`CreateVehicle`, `PostCreateFinalize`, `QueueAdd`,
//!   `CVehicle::SetMatrix` / `SetPosition`, clean despawn)
//! - Server-authoritative clock & weather sync (`CClock::SetTime`, `g_ClockScriptPaused`,
//!   `CWeather::FindIndex` / `ForceNow` / `SetOverTime`, clean release on disconnect)

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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

use americasm_proto::{NetEntityId, PlayerId, PlayerState, VehicleState, WorldEnvState};

use crate::discovery::{
    DiscoveredTitle, ResolvedExtendedSync, ResolvedHostCore, ResolvedWorldSync, is_readable_range,
    is_writable_range,
};
use crate::runtime::untag_ptr;

const MIN_USER_ADDR: usize = 0x1_0000;
const MAX_USER_ADDR: usize = 0x0000_7fff_ffff_ffff;
const WORLD_SECTOR_SCALE: f32 = 32.0;
const INVALID_MODEL_ID: u32 = 0x3fff_ffff;
const ENTITY_TYPE_VEHICLE: u8 = 3;
const ENTITY_TYPE_PED: u8 = 4;
const ENTITY_TYPE_OFF: usize = 0x0a;
const ENTITY_HANDLE_OFF: usize = 0x9c;
const MODEL_INFO_TYPE_OFF: usize = 0x99;
const MODEL_TYPE_MASK: u8 = 0x07;
const MODEL_TYPE_VEHICLE: u8 = 5;
const MODEL_TYPE_PED: u8 = 6;
const MODEL_REQ_TIMEOUT: Duration = Duration::from_secs(10);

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
    track_vel_xy: [f32; 2],
    smoothed_heading: f32,
    last_update: Instant,
    ai_configured: bool,
}

struct RemoteVehicle {
    veh_ptr: usize,
    handle: u32,
    vtable: usize,
    model_hash: u64,
    last_pos: [f32; 3],
    last_rot_quat: [f32; 4],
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
#[derive(Default)]
pub struct StandaloneWorldSync {
    avatars: HashMap<PlayerId, RemoteAvatar>,
    vehicles: HashMap<NetEntityId, RemoteVehicle>,
    pending_ped_models: HashMap<u64, PendingPedModel>,
    pending_veh_models: HashMap<u64, Instant>,
    promoted_local_vehs: HashMap<usize, Instant>,
    pending_local_swap: Option<PendingLocalModelSwap>,
    env: EnvSyncState,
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
        self.pending_local_swap = Some(PendingLocalModelSwap {
            model_hash,
            fw_model_id: INVALID_MODEL_ID,
            req: Box::new(PedModelRequestBuf::zeroed()),
            started: Instant::now(),
        });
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
            return false;
        };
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
            let var12 = unsafe { engine_gen_default_ped_variation(title.base, &ws, fw_id) };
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
        unsafe { engine_destroy_ped(title.base, &ws, old_player) };
        if read_usize_safe(local_player_addr).unwrap_or(1) != 0 {
            unsafe { engine_ped_model_release(title.base, &ws, &mut swap.req) };
            return true;
        }

        type CreatePlayerFn = unsafe extern "C" fn(*mut Vec4Aligned, u64);
        let create_player: CreatePlayerFn =
            unsafe { std::mem::transmute(title.base + title.resolved.create_player) };
        unsafe {
            create_player(&mut pos16, swap.model_hash);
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
            crate::diag_log::log(
                "local_swap_ok",
                &format!("model=0x{:016x}", swap.model_hash),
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
        local_ped: usize,
        local_pos: [f32; 3],
        local_veh_ptr: Option<usize>,
        remote_players: &[(PlayerId, PlayerState)],
        remote_vehicles: &[(NetEntityId, VehicleState)],
        control_env: bool,
        now: Instant,
    ) {
        let Some(ws) = title.world_sync else {
            return;
        };
        let ext = title.extended_sync;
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

        // 2. Reconcile remote player avatars (SmoothDamp, bUpdatePhysics=1, punchable physics, despawn).
        unsafe {
            self.sync_remote_peds(
                title.base,
                &title.resolved,
                &ws,
                &ext,
                local_pos,
                remote_players,
                now,
            );
        }

        // 3. Reconcile remote vehicles (adopt existing local match or CreateVehicle + 6-DOF SetMatrix).
        unsafe {
            self.sync_remote_vehicles(
                title.base,
                &title.resolved,
                &ws,
                local_veh_ptr,
                remote_vehicles,
                now,
            );
        }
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
                if local_veh_ptr == Some(veh_ptr)
                    || self.vehicles.values().any(|rv| rv.veh_ptr == veh_ptr)
                {
                    continue;
                }
                if dist_sq_3d(local_pos, pos) > 220.0 * 220.0 {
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
        self.pending_veh_models.clear();
        self.last_friendly_attack_local_ped = 0;
        release_world_env(title.base, &ws, &title.extended_sync, &mut self.env);
    }

    /// Clears Rust tracking tables without calling into game memory (used during process exit).
    pub fn clear_tracking(&mut self) {
        self.avatars.clear();
        self.vehicles.clear();
        self.pending_ped_models.clear();
        self.pending_veh_models.clear();
        self.promoted_local_vehs.clear();
        self.pending_local_swap = None;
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
        local_pos: [f32; 3],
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
            if let Some(av) = self.avatars.remove(&pid)
                && is_valid_ped_entity(av.ped_ptr, av.handle, av.vtable)
            {
                unsafe { engine_destroy_ped(base, ws, av.ped_ptr) };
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
                if let Some(old) = self.avatars.remove(&pid)
                    && is_valid_ped_entity(old.ped_ptr, old.handle, old.vtable)
                {
                    unsafe { engine_destroy_ped(base, ws, old.ped_ptr) };
                }
                if st.ped_model == 0 || self.avatars.len() >= MAX_REMOTE_PEDS {
                    continue;
                }
                if let Some((ped_ptr, handle, vtable)) =
                    unsafe { self.try_spawn_remote_ped(base, core, ws, st, now) }
                {
                    let ai_configured =
                        unsafe { configure_remote_ped_combat_ai(base, ext, handle) };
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
                            track_vel_xy: [0.0; 2],
                            smoothed_heading: sanitize_f32(st.heading),
                            last_update: now,
                            ai_configured,
                        },
                    );
                }
                continue;
            }

            let Some(av) = self.avatars.get_mut(&pid) else {
                continue;
            };
            if !av.ai_configured {
                av.ai_configured = unsafe { configure_remote_ped_combat_ai(base, ext, av.handle) };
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
                continue;
            }

            if force_snap {
                av.track_vel_xy = [0.0; 2];
                av.smoothed_heading = sanitize_f32(st.heading);
                unsafe {
                    engine_set_ped_pos(base, ws, av.ped_ptr, target_pos, true, true);
                    engine_set_ped_heading(base, ws, av.ped_ptr, av.smoothed_heading);
                }
                av.last_pos = target_pos;
                av.last_heading = av.smoothed_heading;
                av.last_portal_pos = target_pos;
                continue;
            }

            // Smooth critically-damped position tracking (`0.18 s` smooth time, `14 m/s` max catch-up).
            let (damped_pos, _) = compute_critically_damped_tracking(
                engine_pos,
                target_pos,
                st.vel,
                &mut av.track_vel_xy,
                dt_s,
            );
            let next_heading = slerp_heading(av.smoothed_heading, st.heading, dt_s);
            av.smoothed_heading = next_heading;

            let move_target = damped_pos.unwrap_or(av.last_pos);
            if damped_pos.is_none()
                && is_remote_ped_stationary(av.last_pos, av.last_heading, move_target, next_heading)
            {
                continue;
            }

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
            }
            if angle_delta_rad(next_heading, av.last_heading).abs() >= 0.005 {
                unsafe {
                    engine_set_ped_heading(base, ws, av.ped_ptr, next_heading);
                }
                av.last_heading = next_heading;
            }
        }
    }

    unsafe fn try_spawn_remote_ped(
        &mut self,
        base: usize,
        core: &ResolvedHostCore,
        ws: &ResolvedWorldSync,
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
            if spawned.is_some()
                && let Some(mut req) = self.pending_ped_models.remove(&model_hash)
            {
                unsafe { engine_ped_model_release(base, ws, &mut req.req) };
            }
            return spawned;
        }

        if self.pending_ped_models.len() >= MAX_PENDING_MODEL_REQUESTS {
            return None;
        }
        let (_, fw_model_id, model_type) =
            unsafe { engine_get_model_info_from_hash(base, ws, model_hash) }?;
        if model_type != MODEL_TYPE_PED {
            return None;
        }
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

    unsafe fn sync_remote_vehicles(
        &mut self,
        base: usize,
        core: &ResolvedHostCore,
        ws: &ResolvedWorldSync,
        local_veh_ptr: Option<usize>,
        remote_vehicles: &[(NetEntityId, VehicleState)],
        now: Instant,
    ) {
        self.scratch_live_vehs.clear();
        for &(id, _) in remote_vehicles {
            self.scratch_live_vehs.insert(id);
        }
        self.scratch_stale_vehs.clear();
        for &id in self.vehicles.keys() {
            if !self.scratch_live_vehs.contains(&id) {
                self.scratch_stale_vehs.push(id);
            }
        }
        for i in 0..self.scratch_stale_vehs.len() {
            let vid = self.scratch_stale_vehs[i];
            if let Some(rv) = self.vehicles.remove(&vid)
                && is_valid_vehicle_entity(rv.veh_ptr, rv.handle, rv.vtable)
            {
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
                if let Some(old) = self.vehicles.remove(&vid)
                    && is_valid_vehicle_entity(old.veh_ptr, old.handle, old.vtable)
                {
                    unsafe { engine_destroy_vehicle(base, ws, old.veh_ptr) };
                }
                if st.model == 0 || self.vehicles.len() >= MAX_REMOTE_VEHICLES {
                    continue;
                }
                // Zero-flicker OneSync bind: if an untracked local vehicle with matching model sits
                // within 4.5 m (e.g. just promoted by this client!), adopt it directly instead of
                // spawning a duplicate on top of it!
                if let Some((veh_ptr, handle, vtable)) =
                    self.try_adopt_matching_local_vehicle(base + core.veh_pool, st.model, st.pos)
                {
                    self.vehicles.insert(
                        vid,
                        RemoteVehicle {
                            veh_ptr,
                            handle,
                            vtable,
                            model_hash: st.model,
                            last_pos: st.pos,
                            last_rot_quat: st.rot_quat,
                        },
                    );
                    continue;
                }
                let Some((_, fw_model_id, model_type)) =
                    (unsafe { engine_get_model_info_from_hash(base, ws, st.model) })
                else {
                    continue;
                };
                if model_type != MODEL_TYPE_VEHICLE {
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
                    self.vehicles.insert(
                        vid,
                        RemoteVehicle {
                            veh_ptr,
                            handle,
                            vtable,
                            model_hash: st.model,
                            last_pos: st.pos,
                            last_rot_quat: st.rot_quat,
                        },
                    );
                }
                continue;
            }

            let Some(rv) = self.vehicles.get_mut(&vid) else {
                continue;
            };
            // Never overwrite transform while the local player is driving this exact synced vehicle!
            if local_veh_ptr == Some(rv.veh_ptr) {
                rv.last_pos = st.pos;
                rv.last_rot_quat = st.rot_quat;
                continue;
            }
            let pos_delta_sq = dist_sq_3d(rv.last_pos, st.pos);
            let quat_dot = (rv.last_rot_quat[0] * st.rot_quat[0]
                + rv.last_rot_quat[1] * st.rot_quat[1]
                + rv.last_rot_quat[2] * st.rot_quat[2]
                + rv.last_rot_quat[3] * st.rot_quat[3])
                .abs();
            if pos_delta_sq < 0.0001 && quat_dot > 0.9999 {
                continue;
            }
            let warp = pos_delta_sq > PED_PORTAL_WARP_DIST_SQ;
            let old_w = read_entity_mat_w_lanes(rv.veh_ptr);
            if st.rot_quat.iter().all(|v| v.is_finite()) && quat_norm_sq(st.rot_quat) > 0.25 {
                unsafe {
                    engine_set_veh_matrix(base, ws, rv.veh_ptr, st.pos, st.rot_quat, old_w, warp);
                }
            } else {
                unsafe { engine_set_veh_pos(base, ws, rv.veh_ptr, st.pos, warp) };
            }
            rv.last_pos = st.pos;
            rv.last_rot_quat = st.rot_quat;
        }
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
    params.write_u8(0x08, 6);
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
    if ped < MIN_USER_ADDR || read_u8_safe(ped + ENTITY_TYPE_OFF) != Some(ENTITY_TYPE_PED) {
        return None;
    }
    unsafe { post_create(ped as *mut u8, 0, 1) };
    let handle = read_u32_safe(ped + ENTITY_HANDLE_OFF)?;
    let vtable = read_usize_safe(ped).filter(|&v| v >= MIN_USER_ADDR)?;
    Some((ped, handle, vtable))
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
    if veh < MIN_USER_ADDR || read_u8_safe(veh + ENTITY_TYPE_OFF) != Some(ENTITY_TYPE_VEHICLE) {
        return None;
    }
    unsafe {
        finalize(veh as *mut u8, params.0.as_mut_ptr());
        queue_add(veh as *mut u8, 0);
    }
    let handle = read_u32_safe(veh + ENTITY_HANDLE_OFF)?;
    let vtable = read_usize_safe(veh).filter(|&v| v >= MIN_USER_ADDR)?;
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

#[cfg(test)]
mod layout_tests {
    use super::*;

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
}
