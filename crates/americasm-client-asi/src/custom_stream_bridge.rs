//! Live AOB-resolved bridge between `DiscoveredTitle` and `custom_stream_ext`.
//! Zero hardcoded RVAs: every function pointer comes exclusively from `americasm-signatures.toml`.
#![allow(clippy::collapsible_if)]

use std::collections::BTreeMap;
use std::ffi::CString;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use crate::discovery::{DiscoveredTitle, is_readable_range, is_writable_range};
use crate::engine_stream::PROOF_PREFIX;
use crate::runtime::untag_ptr;
use crate::custom_stream_ext::{
    CustomStreamBackend, DATA_FILE_TYPE_DLC_ITYP_REQUEST, PendingSpawnKind, REGISTER_FAILED_INDEX,
    ResourceV4Report, StreamExtSignatures, V4CustomStreamExt, VehicleZtypMountState,
    normalize_model_stem, spawn_pos_in_front,
};

/// Distance ahead of the local player where F8 `p1spawn` places a converted prop (metres).
const P1_SPAWN_DISTANCE_M: f32 = 12.0;

/// Persistent heap-allocated `strModelRequest` blocks passed to `model_request_generic`
/// (`sub_141F6C460`) so the embedded `strRequest` at `+0x14` never moves or frees while
/// the engine streamer services the request.
static GENERIC_MODEL_REQUESTS: OnceLock<Mutex<BTreeMap<u32, Box<[u8; 0x40]>>>> = OnceLock::new();

/// Persistent heap-allocated `strRequest` pins passed to `str_request_pin` (`0x4FEFC40`)
/// so `CStreaming` never evicts mounted custom vehicle `.ztyp` buffers while `CVehicleModelInfo`
/// holds pointers into them.
static PINNED_ZTYP_REQUESTS: OnceLock<Mutex<BTreeMap<u32, Box<[u32; 4]>>>> = OnceLock::new();

const MIN_USER_ADDR: usize = 0x1_0000;
const WORLD_SECTOR_SCALE: f32 = 32.0;
const ENTITY_HANDLE_OFF: usize = 0x9C;
const ENTITY_TYPE_OFF: usize = 0x30;
const ENTITY_TYPE_VEHICLE: u8 = 2;
const ENTITY_TYPE_OBJECT: u8 = 4;
const OBJ_OWNED_BY_SCRIPT: u32 = 4;
const VEH_POP_TYPE_MISSION: u32 = 7;

#[repr(C, align(16))]
struct Mat34V {
    col0: [f32; 4],
    col1: [f32; 4],
    col2: [f32; 4],
    col3: [f32; 4],
}

impl Mat34V {
    fn from_pos_heading(pos: [f32; 3], heading: f32) -> Self {
        let h = if heading.is_finite() { heading } else { 0.0 };
        let (s, c) = h.sin_cos();
        let x = if pos[0].is_finite() { pos[0] } else { 0.0 };
        let y = if pos[1].is_finite() { pos[1] } else { 0.0 };
        let z = if pos[2].is_finite() { pos[2] } else { 0.0 };
        Self {
            col0: [c, s, 0.0, 0.0],
            col1: [-s, c, 0.0, 0.0],
            col2: [0.0, 0.0, 1.0, 0.0],
            col3: [x, y, z, 0.0],
        }
    }
}

#[repr(C, align(16))]
struct AlignedBuf<const N: usize>([u8; N]);

impl<const N: usize> AlignedBuf<N> {
    const fn zeroed() -> Self {
        Self([0u8; N])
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
        let bytes = unsafe {
            std::slice::from_raw_parts((mat as *const Mat34V).cast::<u8>(), std::mem::size_of::<Mat34V>())
        };
        self.0[off..off + bytes.len()].copy_from_slice(bytes);
    }
}

/// RAGE9 16-byte `atString` in non-SSO pointer mode (`byte[15] == 0`).
#[repr(C)]
struct RageAtString {
    ptr: *const std::ffi::c_char,
    len: u16,
    cap: u16,
    _pad: [u8; 4],
}

pub fn signatures_from_title(title: &DiscoveredTitle) -> StreamExtSignatures {
    let sc = &title.stream_content;
    let ws = title.world_sync.as_ref();
    StreamExtSignatures {
        str_register_individual_file: sc.str_register_individual_file.map(|r| title.base + r),
        ttpf_register_pool: sc.ttpf_register_pool.map(|r| title.base + r),
        data_file_load: sc.data_file_load.map(|r| title.base + r),
        model_info_from_hash: ws.map(|w| title.base + w.get_base_model_info_from_hash),
        g_archetype_registry: sc.g_archetype_registry.map(|r| title.base + r),
        archetype_from_index: sc.archetype_from_index.map(|r| title.base + r),
        archetype_queue_register: sc.archetype_queue_register.map(|r| title.base + r),
        extra_content_add_content: sc.extra_content_add_content.map(|r| title.base + r),
        extra_content_mount_all: sc.extra_content_mount_all.map(|r| title.base + r),
        g_extra_content_manager: sc.g_extra_content_manager.map(|r| title.base + r),
        object_creation_params_ctor: sc.object_creation_params_ctor.map(|r| title.base + r),
        object_factory_create: sc.object_factory_create.map(|r| title.base + r),
        object_init_phys: sc.object_init_phys.map(|r| title.base + r),
        object_create_drawable: sc.object_create_drawable.map(|r| title.base + r),
        game_world_add_exterior: sc.game_world_add_exterior.map(|r| title.base + r),
        entity_portal_rescan: sc.entity_portal_rescan.map(|r| title.base + r),
        have_assets_loaded: ws.map(|w| title.base + w.have_assets_loaded),
        request_model: ws.map(|w| title.base + w.request_vehicle_model),
        model_request_generic: sc.model_request_generic.map(|r| title.base + r),
        g_map_types_store: sc.g_map_types_store.map(|r| title.base + r),
        vehicle_model_info_factory_create: sc
            .vehicle_model_info_factory_create
            .map(|r| title.base + r),
        g_ttpf_pool_count: sc.g_ttpf_pool_count.map(|r| title.base + r),
        g_ttpf_pools: sc.g_ttpf_pools.map(|r| title.base + r),
        g_ttpf_hash_valid: sc.g_ttpf_hash_valid.map(|r| title.base + r),
        str_request_pin: sc.str_request_pin.map(|r| title.base + r),
        g_veh_meta_table: sc.g_veh_meta_table.map(|r| title.base + r),
        g_veh_meta_base: sc.g_veh_meta_base.map(|r| title.base + r),
    }
}

/// Validates that a stock vehicle's variation list (`var_cnt` @ `+0x44`, `var_ptr` @ `+0x48`)
/// contains a Pass-1 eligible entry in `0x3815b13..0x3815ba1` (`(*(u8*)(*(sub+0x10)+0x80) & 1) == 0`
/// and non-zero `*(u32*)(sub+0x20)`). Pass-1 hits return the variation hash immediately without
/// Pass-2 `model_key` matching, guaranteeing `0x3304a9..0x33058b` resolves a live `r14` variation!
fn find_pass1_variation_hash(vcnt: u32, vptr: u64) -> Option<u32> {
    let base = untag_ptr(vptr);
    let n = vcnt as usize;
    if base < MIN_USER_ADDR || n == 0 || n > 64 || !is_readable_range(base, n * 8) {
        return None;
    }
    for i in 0..n {
        let grp = untag_ptr(unsafe { std::ptr::read_unaligned((base + i * 8) as *const u64) });
        if grp < MIN_USER_ADDR || !is_readable_range(grp, 0x38) {
            continue;
        }
        let sub_cnt = unsafe { std::ptr::read_unaligned((grp + 0x2C) as *const u32) } as usize;
        let sub_ptr = untag_ptr(unsafe { std::ptr::read_unaligned((grp + 0x30) as *const u64) });
        if sub_cnt == 0
            || sub_cnt > 256
            || sub_ptr < MIN_USER_ADDR
            || !is_readable_range(sub_ptr, sub_cnt * 8)
        {
            continue;
        }
        for j in 0..sub_cnt {
            let sub = untag_ptr(unsafe {
                std::ptr::read_unaligned((sub_ptr + j * 8) as *const u64)
            });
            if sub < MIN_USER_ADDR || !is_readable_range(sub, 0x24) {
                continue;
            }
            let meta = untag_ptr(unsafe { std::ptr::read_unaligned((sub + 0x10) as *const u64) });
            if meta < MIN_USER_ADDR || !is_readable_range(meta + 0x80, 1) {
                continue;
            }
            let flag = unsafe { std::ptr::read_unaligned((meta + 0x80) as *const u8) };
            if (flag & 1) == 0 {
                let hash = unsafe { std::ptr::read_unaligned((sub + 0x20) as *const u32) };
                if hash != 0 {
                    return Some(hash);
                }
            }
        }
    }
    None
}

fn joaat_lower(s: &str) -> u32 {
    let mut hash: u32 = 0;
    for b in s.bytes() {
        let c = if b == b'\\' { b'/' } else { b.to_ascii_lowercase() };
        hash = hash.wrapping_add(u32::from(c));
        hash = hash.wrapping_add(hash << 10);
        hash ^= hash >> 6;
    }
    hash = hash.wrapping_add(hash << 3);
    hash ^= hash >> 11;
    hash = hash.wrapping_add(hash << 15);
    hash
}

fn read_ttpf_pool_count(sigs: &StreamExtSignatures) -> Option<u32> {
    let addr = sigs.g_ttpf_pool_count?;
    if !is_readable_range(addr, 4) {
        return None;
    }
    Some(unsafe { std::ptr::read_unaligned(addr as *const u32) })
}

fn find_existing_ttpf_pool_slot(
    sigs: &StreamExtSignatures,
    path_with_ext: &str,
    pool_count: u32,
) -> Option<i32> {
    let pools_addr = sigs.g_ttpf_pools?;
    let n = pool_count as usize;
    if n == 0 || n > 256 || !is_readable_range(pools_addr, n * 8) {
        return None;
    }
    let want_hash = joaat_lower(path_with_ext);
    for s in 0..n {
        let pool = untag_ptr(unsafe { std::ptr::read_unaligned((pools_addr + s * 8) as *const u64) });
        if pool < MIN_USER_ADDR || !is_readable_range(pool, 0x28) {
            continue;
        }
        let hash = unsafe { std::ptr::read_unaligned((pool + 0x24) as *const u32) };
        if hash == want_hash {
            return Some(s as i32);
        }
    }
    None
}

unsafe fn fi_get_device_raw(title: &DiscoveredTitle, path: &str) -> Option<usize> {
    let rva = title.stream_content.fi_device_get_device?;
    let c_path = CString::new(path).ok()?;
    type GetDeviceFn = unsafe extern "C" fn(*const std::ffi::c_char, bool) -> *mut u8;
    let f: GetDeviceFn = unsafe { std::mem::transmute::<usize, GetDeviceFn>(title.base + rva) };
    let dev = untag_ptr(unsafe { f(c_path.as_ptr(), true) } as u64);
    (dev >= MIN_USER_ADDR).then_some(dev)
}


fn read_local_player_pose(title: &DiscoveredTitle) -> Option<([f32; 3], f32)> {
    let ptr_addr = title.base + title.resolved.local_player;
    if !is_readable_range(ptr_addr, 8) {
        return None;
    }
    let raw_ped = unsafe { std::ptr::read_unaligned(ptr_addr as *const u64) };
    let ped = untag_ptr(raw_ped);
    measured_pose(ped)
}
fn measured_pose(ped:usize) -> Option<([f32;3], f32)> {
    if ped < MIN_USER_ADDR || !is_readable_range(ped + 0x40, 0x40) {
        return None;
    }
    let lx = unsafe { std::ptr::read_unaligned((ped + 0x70) as *const f32) };
    let ly = unsafe { std::ptr::read_unaligned((ped + 0x74) as *const f32) };
    let z = unsafe { std::ptr::read_unaligned((ped + 0x78) as *const f32) };
    let raw_sec = unsafe { std::ptr::read_unaligned((ped + 0x7C) as *const u32) };
    let sx = (raw_sec & 0xFFFF) as u16 as i16;
    let sy = ((raw_sec >> 16) & 0xFFFF) as u16 as i16;
    let wx = lx + f32::from(sx) * WORLD_SECTOR_SCALE;
    let wy = ly + f32::from(sy) * WORLD_SECTOR_SCALE;
    let m44 = unsafe { std::ptr::read_unaligned((ped + 0x44) as *const f32) };
    let m54 = unsafe { std::ptr::read_unaligned((ped + 0x54) as *const f32) };
    let heading = m44.atan2(m54);
    if wx.is_finite() && wy.is_finite() && z.is_finite() && heading.is_finite() {
        Some(([wx, wy, z], heading))
    } else {
        None
    }
}

struct LiveStreamBackend<'a> {
    title: &'a DiscoveredTitle,
    sigs: &'a StreamExtSignatures,
}

impl CustomStreamBackend for LiveStreamBackend<'_> {
    fn register_individual_file(&self, full_engine_path: &str) -> Result<u32, String> {
        // Delegates to engine_stream::register_individual_file so apply(), streamproof,
        // p1proof, and r4proof share ONE process-global base-filename deduplication table.
        unsafe { crate::engine_stream::register_individual_file(self.title, full_engine_path) }
    }

    fn register_ttpf_pool(&self, engine_path_no_ext: &str) -> Result<i32, String> {
        let addr = self
            .sigs
            .ttpf_register_pool
            .ok_or_else(|| "ttpf_register_pool not resolved".to_owned())?;
        let c_path = CString::new(engine_path_no_ext).map_err(|_| "NUL in path".to_owned())?;
        let path_with_ext = format!("{engine_path_no_ext}.ttpf");

        let count_before = read_ttpf_pool_count(self.sigs).unwrap_or(0);

        // Stock .ttpf pools require fiDeviceDirectStorage (&qword_1478F5E80, returned by
        // fiDevice::GetDevice("g:/", true)) to unwrap outer RDS5 headers so sub_143BDD340
        // reads inner "ETPF" at virtual offset 0. Temporarily point rel_dev+0x08 to it
        // across the synchronous registration call, then restore orig_parent immediately
        // so loose .zft/.zdr/.ztyp streaming remains on fiDeviceLocal.
        let mut swapped_dev: Option<(usize, usize)> = None;
        if let (Some(dstorage), Some(rel_dev)) = (
            unsafe { fi_get_device_raw(self.title, "g:/") },
            unsafe { fi_get_device_raw(self.title, &path_with_ext) },
        ) {
            if rel_dev != dstorage
                && is_writable_range(rel_dev + 8, 8)
                && is_readable_range(rel_dev + 0x10, 4)
            {
                let orig_parent =
                    untag_ptr(unsafe { std::ptr::read_unaligned((rel_dev + 8) as *const u64) });
                let b0 = unsafe { std::ptr::read_unaligned((rel_dev + 0x10) as *const u8) };
                let b1 = unsafe { std::ptr::read_unaligned((rel_dev + 0x11) as *const u8) };
                if orig_parent >= MIN_USER_ADDR
                    && orig_parent != dstorage
                    && b0.is_ascii_alphabetic()
                    && b1 == b':'
                {
                    unsafe { std::ptr::write_unaligned((rel_dev + 8) as *mut usize, dstorage) };
                    swapped_dev = Some((rel_dev, orig_parent));
                }
            }
        }

        // sub_141ACD760 returns bool in AL ((raw & 0xFF) != 0 = ok, 0 = FAILED), NOT a slot index!
        type RegisterTtpfFn = unsafe extern "C" fn(*const std::ffi::c_char) -> u32;
        let f: RegisterTtpfFn = unsafe { std::mem::transmute::<usize, RegisterTtpfFn>(addr) };
        let raw_ret = unsafe { f(c_path.as_ptr()) };

        if let Some((rel_dev, orig_parent)) = swapped_dev {
            unsafe { std::ptr::write_unaligned((rel_dev + 8) as *mut usize, orig_parent) };
        }

        let ok = (raw_ret & 0xFF) != 0;
        let count_after = read_ttpf_pool_count(self.sigs).unwrap_or(count_before);
        if !ok {
            return Err(format!(
                "ttpf_register_pool('{engine_path_no_ext}') failed (ret=0x{raw_ret:X} count={count_before}->{count_after} dstorage_swapped={})",
                swapped_dev.is_some()
            ));
        }

        let new_slot = if count_after > count_before {
            (count_after - 1) as i32
        } else {
            find_existing_ttpf_pool_slot(self.sigs, &path_with_ext, count_after).unwrap_or_default()
        };

        if count_after <= count_before {
            return Err("pool count did not grow".into());
        }
        let tombstoned = 0;
        crate::diag_log::log(
            "v4_ttpf_register",
            &format!(
                "path={engine_path_no_ext} ok=true count={count_before}->{count_after} slot={new_slot} tombstoned={tombstoned} dstorage_swapped={}",
                swapped_dev.is_some()
            ),
        );
        Ok(new_slot)
    }

    fn pin_ztyp_request(&self, ztyp_str_idx: u32) -> Result<bool, String> {
        let Some(pin_addr) = self.sigs.str_request_pin else {
            return Ok(false);
        };
        let map = PINNED_ZTYP_REQUESTS.get_or_init(|| Mutex::new(BTreeMap::new()));
        let mut guard = map
            .lock()
            .map_err(|_| "PINNED_ZTYP_REQUESTS lock poisoned".to_owned())?;
        if guard.contains_key(&ztyp_str_idx) {
            return Ok(true);
        }
        let mut pin_slot = Box::new([ztyp_str_idx, REGISTER_FAILED_INDEX, 0, 0]);
        // sub_144FEFC40 reads full 32-bit r8d (mov edi, r8d) for streaming priority flags.
        type StrRequestPinFn = unsafe extern "C" fn(*mut u32, u32, u32);
        let pin_fn: StrRequestPinFn =
            unsafe { std::mem::transmute::<usize, StrRequestPinFn>(pin_addr) };
        // Called immediately AFTER DLC_ITYP_REQUEST (213) on the same main-thread tick:
        // sub_140136980 hits existing request (sub_144E4F4F0 != NULL) and increments refcount
        // 1 -> 2 via sub_142576970, so STREAMING_LOAD_COMPLETE (sub_14274B730) drops 2 -> 1
        // instead of 1 -> 0 (preventing MapTypesStore::Remove UAF on 0xE59AA857 at 0x140E49375).
        unsafe { pin_fn(&mut pin_slot[1] as *mut u32, ztyp_str_idx, 2u32) };
        let pin_state = pin_slot[1];
        guard.insert(ztyp_str_idx, pin_slot);
        crate::diag_log::log(
            "v4_ztyp_pin",
            &format!("str=0x{ztyp_str_idx:X} pin_state=0x{pin_state:X}"),
        );
        Ok(true)
    }

    fn load_dlc_ityp_request(&self, full_engine_path: &str) -> Result<(), String> {
        let addr = self
            .sigs
            .data_file_load
            .ok_or_else(|| "data_file_load not resolved".to_owned())?;
        let bytes = full_engine_path.as_bytes();
        if bytes.is_empty() || bytes.len() >= 0x80 || bytes.contains(&0) {
            return Err("path too long or invalid for CDataFile".to_owned());
        }
        // Verified via IDA (sub_1419F2320 -> sub_145807D90 -> sub_145807DB0):
        // CDataFile { char filename[0x80] @ +0x00, u32 fileType @ +0x90 = 213 (DLC_ITYP_REQUEST) }.
        // sub_145807DB0 strips directory prefix + extension and queues async streaming (flags = 2).
        let mut df = [0u8; 0x100];
        df[..bytes.len()].copy_from_slice(bytes);
        df[0x90..0x94].copy_from_slice(&DATA_FILE_TYPE_DLC_ITYP_REQUEST.to_le_bytes());
        type DataFileLoadFn = unsafe extern "C" fn(*const u8);
        let f: DataFileLoadFn = unsafe { std::mem::transmute::<usize, DataFileLoadFn>(addr) };
        unsafe { f(df.as_ptr()) };
        Ok(())
    }

    fn mount_extra_content_folder(&self, folder_prefix: &str) -> Result<bool, String> {
        let fn_addr = self
            .sigs
            .extra_content_add_content
            .ok_or_else(|| "extra_content_add_content not resolved".to_owned())?;
        let mgr_global = self
            .sigs
            .g_extra_content_manager
            .ok_or_else(|| "g_extra_content_manager not resolved".to_owned())?;
        if !is_readable_range(mgr_global, 8) {
            return Err("g_extra_content_manager unreadable".to_owned());
        }
        let mgr = unsafe { std::ptr::read_unaligned(mgr_global as *const usize) };
        if mgr < MIN_USER_ADDR {
            return Err("CExtraContentManager instance is null".to_owned());
        }
        let c_path = CString::new(folder_prefix).map_err(|_| "NUL in folder prefix".to_owned())?;
        let len = folder_prefix.len();
        if len >= u16::MAX as usize {
            return Err("folder prefix too long".to_owned());
        }
        let at_str = RageAtString {
            ptr: c_path.as_ptr(),
            len: len as u16,
            cap: (len + 1) as u16,
            _pad: [0; 4],
        };
        // Verified via IDA (sub_14275AB10): flags bit 0 triggers extra_content_mount_all(mgr, 0, 0).
        let flags: u8 = 1;
        type AddContentFn =
            unsafe extern "C" fn(usize, *const RageAtString, *const u8, *const u8, usize) -> u8;
        let f: AddContentFn = unsafe { std::mem::transmute::<usize, AddContentFn>(fn_addr) };
        let ok = unsafe { f(mgr, &at_str, &flags, std::ptr::null(), 0) } != 0;
        Ok(ok)
    }

    fn lookup_model_info(&self, model_key: u64) -> Option<u32> {
        let addr = self.sigs.model_info_from_hash?;
        type LookupFn = unsafe extern "C" fn(u64, *mut u32, u8) -> *mut u8;
        let f: LookupFn = unsafe { std::mem::transmute::<usize, LookupFn>(addr) };
        let mut idx: u32 = 0x003F_FFFF;
        let rec = unsafe { f(model_key, &mut idx, 0) };
        if rec.is_null() || (idx & 0x003F_FFFF) == 0x003F_FFFF {
            None
        } else {
            Some(idx)
        }
    }

    fn count_vehicle_archetypes(&self) -> Option<usize> {
        let reg = self.sigs.g_archetype_registry?;
        let from_idx_addr = self.sigs.archetype_from_index?;
        if !is_readable_range(reg, 8) {
            return None;
        }
        let nb = unsafe { std::ptr::read_unaligned((reg + 4) as *const u32) } as usize;
        if nb == 0 || nb > 32_768 {
            return None;
        }
        let buckets_base = reg + 8;
        let buckets_bytes = nb.checked_mul(0x58)?;
        if !is_readable_range(buckets_base, buckets_bytes) {
            return None;
        }
        type ArchFromIdxFn = unsafe extern "C" fn(u32) -> *const u8;
        let arch_from_idx: ArchFromIdxFn =
            unsafe { std::mem::transmute::<usize, ArchFromIdxFn>(from_idx_addr) };

        let mut vehicles = 0usize;
        for b in 0..nb {
            let entry = buckets_base + b * 0x58;
            let cnt = unsafe { std::ptr::read_unaligned((entry + 4) as *const u32) } as usize;
            if cnt == 0 || cnt > 1024 {
                continue;
            }
            let idxs_ptr = unsafe { std::ptr::read_unaligned((entry + 0x18) as *const u64) } as usize;
            if idxs_ptr == 0 || !is_readable_range(idxs_ptr, cnt * 4) {
                continue;
            }
            for i in 0..cnt {
                let ix = unsafe { std::ptr::read_unaligned((idxs_ptr + i * 4) as *const u32) };
                let rec = unsafe { arch_from_idx(ix) } as usize;
                if rec != 0 && is_readable_range(rec, 0xA0) {
                    let kind = unsafe { std::ptr::read_unaligned((rec + 0x99) as *const u8) } & 7;
                    if kind == 5 {
                        vehicles += 1;
                    }
                }
            }
        }
        Some(vehicles)
    }

    fn have_assets_loaded(&self, fw_model_id: u32) -> bool {
        let Some(addr) = self.sigs.have_assets_loaded else {
            return false;
        };
        type HaveLoadedFn = unsafe extern "C" fn(u32) -> u8;
        let f: HaveLoadedFn = unsafe { std::mem::transmute::<usize, HaveLoadedFn>(addr) };
        unsafe { f(fw_model_id) != 0 }
    }

    fn request_model(&self, fw_model_id: u32) -> Result<(), String> {
        // Prefer model_request_generic (sub_141F6C460) which works for ALL model types
        // (props kind=1, vehicles kind=5, peds kind=6). request_vehicle_model (sub_1409ABBA0)
        // rejects non-vehicle models immediately.
        if let Some(addr) = self.sigs.model_request_generic {
            let map = GENERIC_MODEL_REQUESTS.get_or_init(|| Mutex::new(BTreeMap::new()));
            let mut guard = map
                .lock()
                .map_err(|_| "GENERIC_MODEL_REQUESTS lock poisoned".to_owned())?;
            let buf = guard.entry(fw_model_id).or_insert_with(|| {
                let mut b = Box::new([0u8; 0x40]);
                b[0x10..0x14].copy_from_slice(&fw_model_id.to_le_bytes());
                b[0x14..0x18].copy_from_slice(&REGISTER_FAILED_INDEX.to_le_bytes());
                b
            });
            type GenericReqFn = unsafe extern "C" fn(*mut u8, u32);
            let f: GenericReqFn = unsafe { std::mem::transmute::<usize, GenericReqFn>(addr) };
            unsafe { f(buf.as_mut_ptr(), 0) };
            return Ok(());
        }
        let addr = self
            .sigs
            .request_model
            .ok_or_else(|| "model_request_generic and request_model not resolved".to_owned())?;
        type ReqFn = unsafe extern "C" fn(u32, u32, u32) -> u8;
        let f: ReqFn = unsafe { std::mem::transmute::<usize, ReqFn>(addr) };
        let _ = unsafe { f(fw_model_id, 0, 0) };
        Ok(())
    }

    fn try_mount_vehicle_ztyp_slot(&self, ztyp_str_idx: u32) -> Result<VehicleZtypMountState, String> {
        let store = self
            .sigs
            .g_map_types_store
            .ok_or_else(|| "g_map_types_store not resolved".to_owned())?;
        let factory_create = self
            .sigs
            .vehicle_model_info_factory_create
            .ok_or_else(|| "vehicle_model_info_factory_create not resolved".to_owned())?;
        if !is_readable_range(store, 0x68) {
            return Err("g_map_types_store unreadable".to_owned());
        }
        // Verified via IDA (sub_144DA24A0 / sub_144D9EDB0 / sub_144ED7EA0):
        // +0x08 base_str_idx, +0x38 pool_data, +0x40 slot_stride, +0x60 occupancy_bitmap.
        let base_str_idx = unsafe { std::ptr::read_unaligned((store + 0x08) as *const u32) };
        let Some(diff) = ztyp_str_idx.checked_sub(base_str_idx) else {
            return Err(format!(
                "ztyp_str_idx 0x{ztyp_str_idx:X} < g_map_types_store.base 0x{base_str_idx:X}"
            ));
        };
        let local_idx = diff & 0x003F_FFFF;
        if local_idx == 0x003F_FFFF {
            return Err("invalid MapTypesStore local_idx 0x3FFFFF".to_owned());
        }
        let bitmap = untag_ptr(unsafe { std::ptr::read_unaligned((store + 0x60) as *const u64) });
        let stride = unsafe { std::ptr::read_unaligned((store + 0x40) as *const u32) } as usize;
        let pool_data = untag_ptr(unsafe { std::ptr::read_unaligned((store + 0x38) as *const u64) });
        if bitmap < MIN_USER_ADDR || pool_data < MIN_USER_ADDR || stride == 0 || stride > 0x1000 {
            return Err("g_map_types_store pool metadata invalid".to_owned());
        }
        let byte_off = (local_idx >> 3) as usize;
        if !is_readable_range(bitmap + byte_off, 1) {
            return Err("g_map_types_store occupancy bitmap unreadable".to_owned());
        }
        let bits = unsafe { std::ptr::read_unaligned((bitmap + byte_off) as *const u8) };
        if ((bits >> (local_idx & 7)) & 1) == 0 {
            return Ok(VehicleZtypMountState::Pending);
        }
        let slot_ptr = pool_data
            .checked_add((local_idx as usize).saturating_mul(stride))
            .ok_or_else(|| "MapTypesStore slot_ptr overflow".to_owned())?;
        if !is_readable_range(slot_ptr, 8) {
            return Err("MapTypesStore slot_ptr unreadable".to_owned());
        }
        let contents = untag_ptr(unsafe { std::ptr::read_unaligned(slot_ptr as *const u64) });
        if contents == 0 {
            return Ok(VehicleZtypMountState::Pending);
        }
        if contents < MIN_USER_ADDR || !is_readable_range(contents, 0x10) {
            return Err(format!("MapTypesStore contents invalid ptr 0x{contents:X}"));
        }
        // fwMapTypesContents* (+0x08 -> PSO root) -> 0xD25FFB01:
        //   either single +0x38 -> 0xE59AA857 veh_def, OR 274-item archetype array
        //   (+0x2C count, +0x30 ptr) containing the 0xE59AA857 veh_def whose
        //   vtable[4] == vehicle_model_info_factory_create (0x32E4A80).
        let root = untag_ptr(unsafe { std::ptr::read_unaligned((contents + 0x08) as *const u64) });
        if root == 0 {
            return Ok(VehicleZtypMountState::Pending);
        }
        if root < MIN_USER_ADDR || !is_readable_range(root, 0x40) {
            return Ok(VehicleZtypMountState::NotVehicleZtyp);
        }
        let root_vt = untag_ptr(unsafe { std::ptr::read_unaligned(root as *const u64) });
        let is_veh_def = |ptr: usize| -> (bool, usize) {
            if ptr < MIN_USER_ADDR || !is_readable_range(ptr, 8) {
                return (false, 0);
            }
            let vt = untag_ptr(unsafe { std::ptr::read_unaligned(ptr as *const u64) });
            if vt < MIN_USER_ADDR || !is_readable_range(vt + 0x20, 8) {
                return (false, 0);
            }
            let fac = untag_ptr(unsafe { std::ptr::read_unaligned((vt + 0x20) as *const u64) });
            (fac == factory_create, fac)
        };

        let veh_def_38 = untag_ptr(unsafe { std::ptr::read_unaligned((root + 0x38) as *const u64) });
        let mut veh_defs: Vec<usize> = Vec::new();
        let (ok38, mut matched_fac) = is_veh_def(veh_def_38);
        if ok38 {
            veh_defs.push(veh_def_38);
        }
        let arr_cnt = unsafe { std::ptr::read_unaligned((root + 0x2C) as *const u32) } as usize;
        let arr_ptr = untag_ptr(unsafe { std::ptr::read_unaligned((root + 0x30) as *const u64) });
        if arr_cnt > 0
            && arr_cnt <= 4096
            && arr_ptr >= MIN_USER_ADDR
            && is_readable_range(arr_ptr, arr_cnt * 8)
        {
            for i in 0..arr_cnt {
                let item =
                    untag_ptr(unsafe { std::ptr::read_unaligned((arr_ptr + i * 8) as *const u64) });
                let (ok, fac) = is_veh_def(item);
                if fac != 0 && matched_fac == 0 {
                    matched_fac = fac;
                }
                if ok && !veh_defs.contains(&item) {
                    veh_defs.push(item);
                    matched_fac = fac;
                }
            }
        }
        crate::diag_log::log(
            "v4_ztyp_probe",
            &format!(
                "str=0x{ztyp_str_idx:X} local=0x{local_idx:X} root=0x{root:X} root_vt_rva=0x{:X} veh38=0x{veh_def_38:X} arr_cnt={arr_cnt} veh_defs={} fac_rva=0x{:X} expect_rva=0x{:X}",
                root_vt.saturating_sub(self.title.base),
                veh_defs.len(),
                matched_fac.saturating_sub(self.title.base),
                factory_create.saturating_sub(self.title.base),
            ),
        );
        if veh_defs.is_empty() {
            return Ok(VehicleZtypMountState::NotVehicleZtyp);
        }
        // Pin MapTypesStore slot (+0x0C |= 1) AND ensure our idempotent str_request_pin
        // (0x4FEFC40) is held so CStreaming never evicts the .ztyp buffer while
        // CVehicleModelInfo / CVehicleMetaRecord hold pointers into it.
        let mut pinned_flags = 0u8;
        if is_writable_range(slot_ptr + 0x0C, 1) {
            let cur = unsafe { std::ptr::read_unaligned((slot_ptr + 0x0C) as *const u8) };
            pinned_flags = cur | 1;
            unsafe { std::ptr::write_unaligned((slot_ptr + 0x0C) as *mut u8, pinned_flags) };
        }
        let str_pinned = self.pin_ztyp_request(ztyp_str_idx).unwrap_or(false);
        // Surgically invoke ONLY the 0xE59AA857 vehicle_model_info_factory_create item(s)
        // (avoids duplicate-registration assert 0x22106e0 on the ~273 stock tuning sub-items),
        // synchronously run cvi->vtable[4](cvi, 0) (0x32E56F0), clear *(u8*)(cvi + 0x1A) = 0,
        // and clone a Pass-1 eligible stock variation list into cvi+0x44/+0x48 (fixes 0x33058b!).
        type VehFactoryCreateFn = unsafe extern "C" fn(usize) -> usize;
        type CviInitFn = unsafe extern "C" fn(usize, u32);
        let create_fn: VehFactoryCreateFn =
            unsafe { std::mem::transmute::<usize, VehFactoryCreateFn>(factory_create) };
        let mut created_any = 0usize;
        let mut last_item_arr_cnt = 0u32;
        let mut last_item_arr_ptr = 0u64;
        for item in veh_defs {
            if is_readable_range(item + 0x44, 12) {
                last_item_arr_cnt = unsafe { std::ptr::read_unaligned((item + 0x44) as *const u32) };
                last_item_arr_ptr = unsafe { std::ptr::read_unaligned((item + 0x48) as *const u64) };
            }
            let cvi = untag_ptr(unsafe { create_fn(item) } as u64);
            let mut init_rva = 0usize;
            if cvi >= MIN_USER_ADDR && is_readable_range(cvi, 8) {
                let cvi_vt = untag_ptr(unsafe { std::ptr::read_unaligned(cvi as *const u64) });
                if cvi_vt >= MIN_USER_ADDR && is_readable_range(cvi_vt + 0x20, 8) {
                    let init_fn =
                        untag_ptr(unsafe { std::ptr::read_unaligned((cvi_vt + 0x20) as *const u64) });
                    if (self.title.base..self.title.base + self.title.size).contains(&init_fn) {
                        init_rva = init_fn - self.title.base;
                        let f: CviInitFn = unsafe { std::mem::transmute::<usize, CviInitFn>(init_fn) };
                        unsafe { f(cvi, 0) };
                    }
                }
                if is_writable_range(cvi + 0x1A, 1) {
                    unsafe { std::ptr::write_unaligned((cvi + 0x1A) as *mut u8, 0u8) };
                }
                let cur_var_cnt = if is_readable_range(cvi + 0x44, 4) {
                    unsafe { std::ptr::read_unaligned((cvi + 0x44) as *const u32) }
                } else {
                    0
                };
                let mut donor_var_cnt = cur_var_cnt;
                let mut donor_key = 0u64;
                let mut donor_pass1_hash = 0u32;
                let mut tbl_cnt = 0usize;
                if cur_var_cnt == 0 {
                    if let (Some(tbl_addr), Some(base_addr)) =
                        (self.sigs.g_veh_meta_table, self.sigs.g_veh_meta_base)
                    {
                        if is_readable_range(tbl_addr, 8) && is_readable_range(base_addr, 8) {
                            let tbl = untag_ptr(unsafe {
                                std::ptr::read_unaligned(tbl_addr as *const u64)
                            });
                            let pool_base = untag_ptr(unsafe {
                                std::ptr::read_unaligned(base_addr as *const u64)
                            });
                            if tbl >= MIN_USER_ADDR
                                && pool_base >= MIN_USER_ADDR
                                && is_readable_range(tbl, 0x24)
                            {
                                let cnt = unsafe {
                                    std::ptr::read_unaligned((tbl + 0x14) as *const u32)
                                } as usize;
                                tbl_cnt = cnt;
                                let offs = untag_ptr(unsafe {
                                    std::ptr::read_unaligned((tbl + 0x18) as *const u64)
                                });
                                if cnt > 0
                                    && cnt <= 8192
                                    && offs >= MIN_USER_ADDR
                                    && is_readable_range(offs, cnt * 4)
                                {
                                    let dom_key =
                                        crate::custom_stream_ext::rage9_model_key_u64("dominator");
                                    let mut chosen_donor: Option<(u32, u64, u64, u32)> = None;
                                    let mut fallback_pass1: Option<(u32, u64, u64, u32)> = None;
                                    let mut fallback_any: Option<(u32, u64, u64, u32)> = None;
                                    for i in 0..cnt {
                                        let rel = unsafe {
                                            std::ptr::read_unaligned((offs + i * 4) as *const u32)
                                        } as usize;
                                        if rel == 0 {
                                            continue;
                                        }
                                        let ent = pool_base.wrapping_add(rel);
                                        if ent == cvi
                                            || ent < MIN_USER_ADDR
                                            || !is_readable_range(ent, 0x50)
                                        {
                                            continue;
                                        }
                                        let ready = unsafe {
                                            std::ptr::read_unaligned((ent + 0x19) as *const u8)
                                        };
                                        let vcnt = unsafe {
                                            std::ptr::read_unaligned((ent + 0x44) as *const u32)
                                        };
                                        let vptr = unsafe {
                                            std::ptr::read_unaligned((ent + 0x48) as *const u64)
                                        };
                                        if ready == 1
                                            && vcnt > 0
                                            && vcnt <= 64
                                            && untag_ptr(vptr) >= MIN_USER_ADDR
                                        {
                                            let key = unsafe {
                                                std::ptr::read_unaligned((ent + 0x20) as *const u64)
                                            };
                                            if let Some(p1_hash) =
                                                find_pass1_variation_hash(vcnt, vptr)
                                            {
                                                if key == dom_key {
                                                    chosen_donor = Some((vcnt, vptr, key, p1_hash));
                                                    break;
                                                }
                                                if fallback_pass1.is_none() {
                                                    fallback_pass1 =
                                                        Some((vcnt, vptr, key, p1_hash));
                                                }
                                            } else if fallback_any.is_none() {
                                                fallback_any = Some((vcnt, vptr, key, 0));
                                            }
                                        }
                                    }
                                    if let Some((vcnt, vptr, dkey, p1_hash)) =
                                        chosen_donor.or(fallback_pass1).or(fallback_any)
                                    {
                                        if is_writable_range(cvi + 0x44, 12) {
                                            unsafe {
                                                std::ptr::write_unaligned(
                                                    (cvi + 0x44) as *mut u32,
                                                    vcnt,
                                                );
                                                std::ptr::write_unaligned(
                                                    (cvi + 0x48) as *mut u64,
                                                    vptr,
                                                );
                                            }
                                            donor_var_cnt = vcnt;
                                            donor_key = dkey;
                                            donor_pass1_hash = p1_hash;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                created_any += 1;
                crate::diag_log::log(
                    "v4_veh_factory",
                    &format!(
                        "str=0x{ztyp_str_idx:X} slot_flags=0x{pinned_flags:02X} str_pinned={str_pinned} item=0x{item:X} item_arr=({last_item_arr_cnt},0x{last_item_arr_ptr:X}) cvi=0x{cvi:X} sync_init_rva=0x{init_rva:X} tbl_cnt={tbl_cnt} donor_key=0x{donor_key:016X} var_cnt={cur_var_cnt}->{donor_var_cnt} pass1_hash=0x{donor_pass1_hash:08X}"
                    ),
                );
            } else {
                crate::diag_log::log(
                    "v4_veh_factory",
                    &format!(
                        "str=0x{ztyp_str_idx:X} slot_flags=0x{pinned_flags:02X} str_pinned={str_pinned} item=0x{item:X} cvi=0x{cvi:X} sync_init_rva=0x{init_rva:X}"
                    ),
                );
            }
        }
        if created_any == 0 {
            return Err("vehicle_model_info_factory_create returned null".to_owned());
        }
        // Layer-2 UAF guard (100% IDA-verified in sub_14555C800 -> sub_140108000):
        // When fwMapTypesContents+0x8C (CBaseArchetypeDef count) == 0, detach PSO ownership
        // (+0x08 root = 0, +0x28 pso_buf = 0, +0x80 pso_mode = 0) so even if MapTypesStore
        // evicts/removes the slot later, sub_140108000 skips sub_140C10480 destructors and
        // operator delete — keeping [cvi+0x10] (0xE59AA857) permanently alive for sub_140E49260!
        let mut contents_arch_cnt = u32::MAX;
        let mut pso_detached = false;
        if is_readable_range(contents, 0x90) && is_writable_range(contents, 0x90) {
            contents_arch_cnt = unsafe { std::ptr::read_unaligned((contents + 0x8C) as *const u32) };
            if contents_arch_cnt == 0 {
                unsafe {
                    std::ptr::write_unaligned((contents + 0x08) as *mut u64, 0u64);
                    std::ptr::write_unaligned((contents + 0x28) as *mut u64, 0u64);
                    std::ptr::write_unaligned((contents + 0x80) as *mut u8, 0u8);
                }
                pso_detached = true;
            }
        }
        crate::diag_log::log(
            "v4_veh_pso_detach",
            &format!(
                "str=0x{ztyp_str_idx:X} contents=0x{contents:X} arch_cnt={contents_arch_cnt} pso_detached={pso_detached} created={created_any}"
            ),
        );
        Ok(VehicleZtypMountState::MountedVehicle)
    }

    fn debug_model_flags(&self, fw_model_id: u32) -> Option<(u8, u8)> {
        let addr = self.sigs.archetype_from_index?;
        type ArchFromIdxFn = unsafe extern "C" fn(u32) -> *const u8;
        let f: ArchFromIdxFn = unsafe { std::mem::transmute::<usize, ArchFromIdxFn>(addr) };
        let rec = untag_ptr(unsafe { f(fw_model_id) } as u64);
        if rec < MIN_USER_ADDR || !is_readable_range(rec, 0xA0) {
            return None;
        }
        let flags_84 = unsafe { std::ptr::read_unaligned((rec + 0x84) as *const u8) };
        let type_99 = unsafe { std::ptr::read_unaligned((rec + 0x99) as *const u8) };
        Some((flags_84, type_99))
    }

    fn spawn_object(&self, fw_model_id: u32, pos: [f32; 3], heading: f32) -> Result<u32, String> {
        let ctor_addr = self
            .sigs
            .object_creation_params_ctor
            .ok_or_else(|| "object_creation_params_ctor not resolved".to_owned())?;
        let create_addr = self
            .sigs
            .object_factory_create
            .ok_or_else(|| "object_factory_create not resolved".to_owned())?;
        // Verified via IDA (sub_14068DE80 -> sub_140343680 -> sub_140BE1DF0 -> sub_145149B20
        // ENTITY_TYPE_OBJECT=4 -> sub_140BA2920 -> CGameWorld::Add sub_140F8E6A0):
        //   ctor(params: *mut u8, fw_model_id: u32, owned_by: u32) -> *mut u8
        //   owned_by = 4 (ENTITY_OWNEDBY_SCRIPT) so ([obj+0xB4] & 0x3E) == 8, ensuring
        //   sub_140BA2920 calls CGameWorld::Add (owned_by=3 skips CGameWorld::Add!).
        type ObjParamsCtorFn = unsafe extern "C" fn(*mut u8, u32, u32) -> *mut u8;
        type ObjCreateFn = unsafe extern "C" fn(*mut u8) -> u64;
        let ctor: ObjParamsCtorFn = unsafe { std::mem::transmute::<usize, ObjParamsCtorFn>(ctor_addr) };
        let create: ObjCreateFn = unsafe { std::mem::transmute::<usize, ObjCreateFn>(create_addr) };

        let mat = Mat34V::from_pos_heading(pos, heading);
        let mut params = AlignedBuf::<0x100>::zeroed();
        unsafe { ctor(params.0.as_mut_ptr(), fw_model_id, OBJ_OWNED_BY_SCRIPT) };
        params.write_mat34v(0x00, &mat);

        let obj = untag_ptr(unsafe { create(params.0.as_mut_ptr()) });
        if obj < MIN_USER_ADDR || !is_readable_range(obj + ENTITY_HANDLE_OFF, 4) {
            return Err("object_factory_create returned null/invalid entity".to_owned());
        }
        let ent_type = unsafe { std::ptr::read_unaligned((obj + ENTITY_TYPE_OFF) as *const u8) };
        if ent_type != ENTITY_TYPE_OBJECT {
            return Err(format!(
                "object_factory_create returned non-object entity type {ent_type} (expected {ENTITY_TYPE_OBJECT})"
            ));
        }

        if !is_readable_range(obj + 0xA4,4) || (unsafe { std::ptr::read_unaligned((obj + 0xA4) as *const u32) } & 0xFFFE) != 0x7FFE {
            return Err("unavailable or populated object world slot".to_owned());
        }
        let init_phys_ret = if let Some(addr) = self.sigs.object_init_phys {
            type InitPhysFn = unsafe extern "C" fn(*mut u8) -> u32;
            let f: InitPhysFn = unsafe { std::mem::transmute::<usize, InitPhysFn>(addr) };
            Some(unsafe { f(obj as *mut u8) })
        } else {
            None
        };
        let create_drawable_ret = if let Some(addr) = self.sigs.object_create_drawable {
            type CreateDrawableFn = unsafe extern "C" fn(*mut u8, u8) -> u8;
            let f: CreateDrawableFn = unsafe { std::mem::transmute::<usize, CreateDrawableFn>(addr) };
            Some(unsafe { f(obj as *mut u8, 3u8) })
        } else {
            None
        };
        let world_added = if let Some(addr) = self.sigs.game_world_add_exterior {
            type WorldAddExtFn = unsafe extern "C" fn(*mut u8, u8, u8);
            let f: WorldAddExtFn = unsafe { std::mem::transmute::<usize, WorldAddExtFn>(addr) };
            unsafe { f(obj as *mut u8, 0u8, 0u8) };
            true
        } else {
            false
        };
        let world_queued = if let Some(ws) = self.title.world_sync.as_ref() {
            type QueueAddFn = unsafe extern "C" fn(*mut u8, u8);
            let f: QueueAddFn = unsafe {
                std::mem::transmute::<usize, QueueAddFn>(self.title.base + ws.game_world_queue_add)
            };
            unsafe { f(obj as *mut u8, 0u8) };
            true
        } else {
            false
        };
        let portal_rescanned = if let Some(addr) = self.sigs.entity_portal_rescan {
            type PortalRescanFn = unsafe extern "C" fn(*mut u8, u8, u8, u8);
            let f: PortalRescanFn = unsafe { std::mem::transmute::<usize, PortalRescanFn>(addr) };
            unsafe { f(obj as *mut u8, 0u8, 0u8, 0u8) };
            true
        } else {
            false
        };

        let handle = unsafe { std::ptr::read_unaligned((obj + ENTITY_HANDLE_OFF) as *const u32) };
        let draw_handler = if is_readable_range(obj + 0x28, 8) {
            untag_ptr(unsafe { std::ptr::read_unaligned((obj + 0x28) as *const u64) })
        } else {
            0
        };
        let ph_inst = if is_readable_range(obj + 0x38, 8) {
            untag_ptr(unsafe { std::ptr::read_unaligned((obj + 0x38) as *const u64) })
        } else {
            0
        };
        let flags_34 = if is_readable_range(obj + 0x34, 4) {
            unsafe { std::ptr::read_unaligned((obj + 0x34) as *const u32) }
        } else {
            0
        };
        let int_loc = if is_readable_range(obj + 0xA0, 4) {
            unsafe { std::ptr::read_unaligned((obj + 0xA0) as *const u32) }
        } else {
            0
        };
        let world_slot = if is_readable_range(obj + 0xA4, 4) {
            (unsafe { std::ptr::read_unaligned((obj + 0xA4) as *const u32) }) & 0xFFFE
        } else {
            0x7FFE
        };
        let b4 = if is_readable_range(obj + 0xB4, 4) {
            unsafe { std::ptr::read_unaligned((obj + 0xB4) as *const u32) }
        } else {
            0
        };
        crate::diag_log::log(
            "v4_obj_spawn",
            &format!(
                "model=0x{fw_model_id:X} obj=0x{obj:X} handle=0x{handle:08X} init_phys={init_phys_ret:?} drawable={create_drawable_ret:?} world_add={world_added} queue={world_queued} portal={portal_rescanned} draw_handler=0x{draw_handler:X} ph_inst=0x{ph_inst:X} world_slot=0x{world_slot:04X} int_loc=0x{int_loc:08X} flags_34=0x{flags_34:08X} b4=0x{b4:08X}"
            ),
        );
        Ok(handle)
    }

    fn spawn_vehicle_local(
        &self,
        fw_model_id: u32,
        pos: [f32; 3],
        heading: f32,
    ) -> Result<u32, String> {
        let ws = self
            .title
            .world_sync
            .as_ref()
            .ok_or_else(|| "world_sync signatures not resolved".to_owned())?;
        let base = self.title.base;
        let core = &self.title.resolved;
        type CtorFn = unsafe extern "C" fn(*mut u8) -> *mut u8;
        type CreateFn = unsafe extern "C" fn(*mut u8) -> u64;
        type FinalizeFn = unsafe extern "C" fn(*mut u8, *mut u8);
        type QueueAddFn = unsafe extern "C" fn(*mut u8, u8);
        let ctor: CtorFn = unsafe { std::mem::transmute(base + core.veh_creation_params_ctor) };
        let create: CreateFn = unsafe { std::mem::transmute(base + core.create_vehicle) };
        let finalize: FinalizeFn = unsafe { std::mem::transmute(base + ws.veh_post_create_finalize) };
        let queue_add: QueueAddFn = unsafe { std::mem::transmute(base + ws.game_world_queue_add) };

        let mat = Mat34V::from_pos_heading(pos, heading);
        let mut params = AlignedBuf::<0x800>::zeroed();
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
        params.write_u8(0x6C4, 1);
        params.write_u8(0x6C5, 1);
        params.write_u8(0x6E0, 0x0A);
        params.write_u16(0x730, 0x10);

        let veh = untag_ptr(unsafe { create(params.0.as_mut_ptr()) });
        if veh < MIN_USER_ADDR || !is_readable_range(veh + ENTITY_HANDLE_OFF, 4) {
            return Err("create_vehicle returned null".to_owned());
        }
        let ent_type = unsafe { std::ptr::read_unaligned((veh + ENTITY_TYPE_OFF) as *const u8) };
        if ent_type != ENTITY_TYPE_VEHICLE {
            return Err(format!("create_vehicle returned non-vehicle type {ent_type}"));
        }
        unsafe {
            finalize(veh as *mut u8, params.0.as_mut_ptr());
            queue_add(veh as *mut u8, 0);
        }
        let handle = unsafe { std::ptr::read_unaligned((veh + ENTITY_HANDLE_OFF) as *const u32) };
        Ok(handle)
    }
}

/// Auto-streams `.ttpf` + `.ztyp` (+ optional `setup2.xml` DLC fallback) for a mounted resource.
/// # Safety
/// Main script thread only; `title` must be the live discovered game image.
pub unsafe fn apply_resource_v4_assets(
    ext: &mut V4CustomStreamExt,
    title: &DiscoveredTitle,
    prefix: &str,
    staged_files: &[String],
    has_setup2_xml: bool,
) -> ResourceV4Report {
    let sigs = signatures_from_title(title);
    let backend = LiveStreamBackend { title, sigs: &sigs };
    ext.apply_resource_v4_assets(&sigs, &backend, prefix, staged_files, has_setup2_xml)
}

/// Runs F8 `p1proof [stem]` on the main script thread.
/// # Safety
/// Main script thread only; `title` must be the live discovered game image.
pub unsafe fn run_p1_proof(
    ext: &mut V4CustomStreamExt,
    title: &DiscoveredTitle,
    stem_or_zdr: &str,
) -> Vec<String> {
    let sigs = signatures_from_title(title);
    let backend = LiveStreamBackend { title, sigs: &sigs };
    match ext.register_ttpf(&sigs, &backend, &format!("{PROOF_PREFIX}{stem_or_zdr}.ttpf")) {
        Err(err) => vec![format!("pool FAILED {err}")],
        Ok(slot) => {
            let mut lines = vec![format!("registered pool slot {slot}")];
            lines.extend(ext.run_p1_proof(&sigs, &backend, PROOF_PREFIX, stem_or_zdr));
            lines
        }
    }
}

/// Queues F8 `p1spawn [model_name]` ~4m ahead of the local player.
/// # Safety
/// Main script thread only; `title` must be the live discovered game image.
pub unsafe fn queue_p1_spawn(
    ext: &mut V4CustomStreamExt,
    title: &DiscoveredTitle,
    model_name: &str,
    distance_m: Option<f32>,
) -> String {
    let Some((pos, heading)) = read_local_player_pose(title) else {
        return "P1SPAWN ABORTED: local player pose unavailable".to_owned();
    };
    let distance = distance_m.unwrap_or(P1_SPAWN_DISTANCE_M);
    let target = spawn_pos_in_front(pos, heading, distance, 0.0);
    ext.queue_spawn(PendingSpawnKind::PropObject, model_name, target, heading)
}

/// Runs F8 `r4proof [veh_name]` on the main script thread, auto-detecting optional `.ttpf`,
/// `_hi.zft`, and `_mid.zft` files in `proof_dir`.
/// # Safety
/// Main script thread only; `title` must be the live discovered game image.
pub unsafe fn run_r4_proof(
    ext: &mut V4CustomStreamExt,
    title: &DiscoveredTitle,
    proof_dir: &Path,
    vehicle_name: &str,
) -> Vec<String> {
    let sigs = signatures_from_title(title);
    let backend = LiveStreamBackend { title, sigs: &sigs };
    let stem = normalize_model_stem(vehicle_name, "am_proofcar");
    let has_ttpf = proof_dir.join(format!("{stem}.ttpf")).is_file();
    let mut lods: Vec<&str> = Vec::new();
    if proof_dir.join(format!("{stem}_hi.zft")).is_file() {
        lods.push("_hi");
    }
    if proof_dir.join(format!("{stem}_mid.zft")).is_file() {
        lods.push("_mid");
    }
    ext.run_r4_proof(&sigs, &backend, PROOF_PREFIX, &stem, has_ttpf, &lods)
}

/// Queues F8 `r4spawn [veh_name]` locally ~4.8m ahead of the local player (offline fallback).
/// # Safety
/// Main script thread only; `title` must be the live discovered game image.
pub unsafe fn queue_r4_spawn_local(
    ext: &mut V4CustomStreamExt,
    title: &DiscoveredTitle,
    vehicle_name: &str,
) -> String {
    let Some((pos, heading)) = read_local_player_pose(title) else {
        return "R4SPAWN ABORTED: local player pose unavailable".to_owned();
    };
    let target = spawn_pos_in_front(pos, heading, 4.8, 0.35);
    ext.queue_spawn(
        PendingSpawnKind::VehicleLocal,
        vehicle_name,
        target,
        heading + std::f32::consts::FRAC_PI_2,
    )
}

/// Polls pending async `DLC_ITYP_REQUEST` archetype checks and queued in-world spawns.
/// # Safety
/// Main script thread only; `title` must be the live discovered game image.
pub unsafe fn poll_pending(
    ext: &mut V4CustomStreamExt,
    title: &DiscoveredTitle,
) -> Vec<String> {
    let sigs = signatures_from_title(title);
    let backend = LiveStreamBackend { title, sigs: &sigs };
    ext.poll_pending(&sigs, &backend)
}
