//! Clean-room V4 extension to `engine_stream.rs` for:
//! 1. `TILED_TEXTURE_FILE` (`.ttpf`, data-file type 491) texture pool registration
//!    with automatic `.ttpf` suffix stripping and strict 198-pool budget cap.
//! 2. `.ztyp` archetype loading via `CDataFileMgr` `DLC_ITYP_REQUEST` (type 213) +
//!    optional `extra_content_add_content` DLC folder fallback (`setup2.xml`), with
//!    non-blocking per-tick polling (never calls synchronous `LoadAllRequestedObjects`
//!    inside `on_script_tick` to avoid Scarlett's `0x01e10090` `int3` assertion).
//! 3. Auto-streaming `.ttpf` + `.ztyp` for ALL server-streamed resources (`amres_<res>:/`)
//!    so both Client 1 and Client 2 load custom vehicles, props, weapons, clothes, and maps
//!    automatically on join.
//! 4. F8 live proof & spawn commands:
//!    - `p1proof [stem]` — registers `<stem>.zdr` + `<stem>.ztyp`, loads via `DLC_ITYP_REQUEST`
//!      (213), verifies `get_base_model_info_from_hash` FOUND (immediate or async poll).
//!    - `p1spawn [model_name]` — requests model assets and spawns a `CObject` ~4m ahead of
//!      the local player via `CObjectCreationParams` + `object_factory_create`.
//!    - `r4proof [veh_name]` — logs real vehicle census (`before -> after`), registers
//!      `.ttpf` + `.zft` (+ `_hi`/`_mid` if present) + loads `.ztyp` via `DLC_ITYP_REQUEST` (213),
//!      verifies `after > before` AND `get_base_model_info_from_hash` FOUND.
//!    - `r4spawn [veh_name]` — spawns `<veh_name>` in front of the local player (server-synced
//!      `/veh <veh_name>` when connected so Client 2 also sees it; local `engine_spawn_vehicle`
//!      fallback when offline).
//!
//! # Rules Enforced
//! - **Zero hardcoded RVAs:** every engine address is supplied via `StreamExtSignatures`
//!   populated from `americasm-signatures.toml`.
//! - **Fail-safe:** missing signatures or invalid paths log and return `Err`, never crash.
//! - **Zero external dependencies:** clean-room `murmur3_x64_128_lo` included inline.
//! - **Standalone-testable:** `rustc --edition 2024 --test patches/custom_stream_ext.rs -D warnings`

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

/// Sentinel written by `str_register_individual_file` when registration fails.
pub const REGISTER_FAILED_INDEX: u32 = 0x0FFF_FFFF;

/// Maximum custom `.ttpf` pools allowed (255 total engine slots - 57 retail pools = 198 free).
pub const MAX_CUSTOM_TTPF_POOLS: usize = 198;

/// Global loose-file cap across all custom resources (guards the shared `u16` streaming index space).
pub const MAX_GLOBAL_CUSTOM_LOOSE_FILES: usize = 8_192;

/// Expected stock vehicle archetype count in the 2026-11-23 build (for R4 census diffing).
pub const STOCK_VEHICLE_ARCHETYPE_COUNT: usize = 327;

/// `CDataFileMgr` enum value for `DLC_ITYP_REQUEST` (queues `.ztyp` streaming into `g_archetype_registry`).
pub const DATA_FILE_TYPE_DLC_ITYP_REQUEST: u32 = 213;

/// Maximum script ticks to poll for an async `DLC_ITYP_REQUEST` `.ztyp` to populate `g_archetype_registry`.
/// Raised to 360 (Run 3 finding: boot-time streaming of auto-streamed `.ztyp` can take ~30+ ticks).
pub const MAX_ARCHETYPE_POLL_TICKS: u32 = 360;

/// Maximum script ticks to wait for model assets (`have_assets_loaded`) before timing out a spawn.
pub const MAX_SPAWN_WAIT_TICKS: u32 = 180;

/// Signature-resolved addresses for V4 custom streaming & spawning extensions.
/// Every field is `Option<usize>` populated by AOB scan — NEVER hardcoded RVAs.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StreamExtSignatures {
    pub str_register_individual_file: Option<usize>,
    pub ttpf_register_pool: Option<usize>,
    pub data_file_load: Option<usize>,
    pub model_info_from_hash: Option<usize>,
    pub g_archetype_registry: Option<usize>,
    pub archetype_from_index: Option<usize>,
    pub archetype_queue_register: Option<usize>,
    pub extra_content_add_content: Option<usize>,
    pub extra_content_mount_all: Option<usize>,
    pub g_extra_content_manager: Option<usize>,
    pub object_creation_params_ctor: Option<usize>,
    pub object_factory_create: Option<usize>,
    pub object_init_phys: Option<usize>,
    pub object_create_drawable: Option<usize>,
    pub game_world_add_exterior: Option<usize>,
    pub entity_portal_rescan: Option<usize>,
    pub have_assets_loaded: Option<usize>,
    pub request_model: Option<usize>,
    pub model_request_generic: Option<usize>,
    pub g_map_types_store: Option<usize>,
    pub vehicle_model_info_factory_create: Option<usize>,
    pub g_ttpf_pool_count: Option<usize>,
    pub g_ttpf_pools: Option<usize>,
    pub g_ttpf_hash_valid: Option<usize>,
    pub str_request_pin: Option<usize>,
    pub g_veh_meta_table: Option<usize>,
    pub g_veh_meta_base: Option<usize>,
}

impl StreamExtSignatures {
    pub const fn can_register_loose(&self) -> bool {
        self.str_register_individual_file.is_some()
    }

    pub const fn can_register_ttpf(&self) -> bool {
        self.ttpf_register_pool.is_some()
    }

    pub const fn can_load_data_file(&self) -> bool {
        self.data_file_load.is_some()
    }

    pub const fn can_lookup_archetype(&self) -> bool {
        self.model_info_from_hash.is_some()
    }

    pub const fn can_mount_dlc_folder(&self) -> bool {
        self.extra_content_add_content.is_some() && self.g_extra_content_manager.is_some()
    }

    pub const fn can_mount_vehicle_ztyp(&self) -> bool {
        self.g_map_types_store.is_some() && self.vehicle_model_info_factory_create.is_some()
    }

    pub const fn can_patch_veh_variations(&self) -> bool {
        self.g_veh_meta_table.is_some() && self.g_veh_meta_base.is_some()
    }

    pub const fn can_tombstone_ttpf_overlays(&self) -> bool {
        self.g_ttpf_pool_count.is_some()
            && self.g_ttpf_pools.is_some()
            && self.g_ttpf_hash_valid.is_some()
    }

    pub const fn can_spawn_object(&self) -> bool {
        self.model_info_from_hash.is_some()
            && self.have_assets_loaded.is_some()
            && (self.model_request_generic.is_some() || self.request_model.is_some())
            && self.object_creation_params_ctor.is_some()
            && self.object_factory_create.is_some()
    }

    pub const fn can_activate_object(&self) -> bool {
        self.object_init_phys.is_some()
            && self.object_create_drawable.is_some()
            && self.game_world_add_exterior.is_some()
            && self.entity_portal_rescan.is_some()
    }

    /// Formats signature resolution diagnostics for F8 `p1proof` / `r4proof`.
    pub fn diagnostic_lines(&self) -> Vec<String> {
        let entries: [(&str, Option<usize>); 27] = [
            ("str_register_individual_file", self.str_register_individual_file),
            ("ttpf_register_pool", self.ttpf_register_pool),
            ("data_file_load", self.data_file_load),
            ("model_info_from_hash", self.model_info_from_hash),
            ("g_archetype_registry", self.g_archetype_registry),
            ("archetype_from_index", self.archetype_from_index),
            ("archetype_queue_register", self.archetype_queue_register),
            ("extra_content_add_content", self.extra_content_add_content),
            ("extra_content_mount_all", self.extra_content_mount_all),
            ("g_extra_content_manager", self.g_extra_content_manager),
            ("object_creation_params_ctor", self.object_creation_params_ctor),
            ("object_factory_create", self.object_factory_create),
            ("object_init_phys", self.object_init_phys),
            ("object_create_drawable", self.object_create_drawable),
            ("game_world_add_exterior", self.game_world_add_exterior),
            ("entity_portal_rescan", self.entity_portal_rescan),
            ("have_assets_loaded", self.have_assets_loaded),
            ("request_model", self.request_model),
            ("model_request_generic", self.model_request_generic),
            ("g_map_types_store", self.g_map_types_store),
            ("vehicle_model_info_factory_create", self.vehicle_model_info_factory_create),
            ("g_ttpf_pool_count", self.g_ttpf_pool_count),
            ("g_ttpf_pools", self.g_ttpf_pools),
            ("g_ttpf_hash_valid", self.g_ttpf_hash_valid),
            ("str_request_pin", self.str_request_pin),
            ("g_veh_meta_table", self.g_veh_meta_table),
            ("g_veh_meta_base", self.g_veh_meta_base),
        ];
        entries
            .into_iter()
            .map(|(name, addr)| match addr {
                Some(a) => format!("SIG {name} resolved=0x{a:X}"),
                None => format!("SIG {name} NOT RESOLVED"),
            })
            .collect()
    }
}

/// Result of inspecting a `MapTypesStore` slot after an async `DLC_ITYP_REQUEST` (213) completes
/// to check whether the deserialized `.ztyp` root is a `0xD25FFB01` vehicle definition that needs
/// `root->vtable[4](root, 0)` (`sub_140A79100`) to register its `CVehicleModelInfo`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VehicleZtypMountState {
    /// Slot contents are still null (async `DLC_ITYP_REQUEST` streaming in progress).
    Pending,
    /// Verified `0xD25FFB01` / `0xE59AA857` vehicle `.ztyp` and invoked `root->vtable[4](root, 0)`.
    MountedVehicle,
    /// Slot loaded, but root is a standard `CMapTypes` prop/map archetype (no vehicle mount needed).
    NotVehicleZtyp,
}

/// Abstract engine backend called on the main script thread (mockable for offline unit tests).
pub trait CustomStreamBackend {
    /// Calls `str_register_individual_file(&idx, full_path)` -> streaming index (`!= 0x0FFFFFFF`).
    fn register_individual_file(&self, full_engine_path: &str) -> Result<u32, String>;

    /// Calls `ttpf_register_pool(path_without_ttpf_ext)` -> pool slot id (`>= 0`).
    fn register_ttpf_pool(&self, engine_path_no_ext: &str) -> Result<i32, String>;

    /// Pins a registered `.ztyp` streaming index via `str_request_pin` (`0x4FEFC40`) IMMEDIATELY
    /// AFTER `DLC_ITYP_REQUEST` (213) fires on the same main-thread tick, so `sub_145807DB0`
    /// sets `[slot+0x0C] |= 1`, registers `local_idx` in `xmmword_1477E6ED8`, and creates the
    /// initial `CStreaming` request (`refcount 0 -> 1`) first, then `pin_ztyp_request` hits
    /// `sub_144E4F4F0 != NULL` -> `sub_142576970(r15, 1)` (`refcount 1 -> 2`). When
    /// `STREAMING_LOAD_COMPLETE` (`sub_14274B730`) later unpins the temporary `DLC_ITYP_REQUEST`
    /// request, refcount drops `2 -> 1` instead of `1 -> 0` and `MapTypesStore::Remove`
    /// (`sub_14555C800` -> `sub_140108000`) never destroys the `0xD25FFB01` / `0xE59AA857` PSO
    /// buffer while `CVehicleMetaRecord+0x10` points into it.
    fn pin_ztyp_request(&self, _ztyp_str_idx: u32) -> Result<bool, String> {
        Ok(false)
    }

    /// Calls `data_file_load` with `CDataFile { filename[0x80] @ +0x00, fileType = 213 @ +0x90 }`
    /// (`DLC_ITYP_REQUEST`), which queues async streaming of the registered `.ztyp` into `g_archetype_registry`.
    fn load_dlc_ityp_request(&self, full_engine_path: &str) -> Result<(), String>;

    /// Fallback: calls `extra_content_add_content(CExtraContentManager*, atString* folder_prefix, &1u8, null, 0)`
    /// when a resource folder ships a `setup2.xml` + `content.xml` DLC descriptor.
    fn mount_extra_content_folder(&self, folder_prefix: &str) -> Result<bool, String>;

    /// Calls `model_info_from_hash(model_key, &out_idx, false)` -> `Some(fw_model_id)` if found.
    fn lookup_model_info(&self, model_key: u64) -> Option<u32>;

    /// Counts live vehicle archetypes in `g_archetype_registry` (or `None` if unavailable).
    fn count_vehicle_archetypes(&self) -> Option<usize>;

    /// Calls `have_assets_loaded(fw_model_id)` -> `true` when geometry/textures are resident.
    fn have_assets_loaded(&self, fw_model_id: u32) -> bool;

    /// Calls `request_model(fw_model_id, 0, 0)` to stream model assets asynchronously.
    fn request_model(&self, fw_model_id: u32) -> Result<(), String>;

    /// Spawns a `CObject` at `(pos, heading)` via `object_creation_params_ctor` + `object_factory_create`.
    /// Returns the entity handle (`u32`).
    fn spawn_object(&self, fw_model_id: u32, pos: [f32; 3], heading: f32) -> Result<u32, String>;

    /// Spawns a `CVehicle` locally at `(pos, heading)` (offline fallback when not connected to server).
    /// Returns the entity handle (`u32`).
    fn spawn_vehicle_local(
        &self,
        fw_model_id: u32,
        pos: [f32; 3],
        heading: f32,
    ) -> Result<u32, String>;

    /// Inspects `g_map_types_store` for `ztyp_str_idx` after `DLC_ITYP_REQUEST` (213) streams the
    /// `.ztyp` into memory; if its root is a `0xD25FFB01` vehicle `.ztyp` (guarded by
    /// `veh_def->vtable[4] == vehicle_model_info_factory_create`), calls `root->vtable[4](root, 0)`
    /// (`sub_140A79100`) to register the `CVehicleModelInfo` (`327 -> 328`) and bind `.zft`.
    fn try_mount_vehicle_ztyp_slot(
        &self,
        _ztyp_str_idx: u32,
    ) -> Result<VehicleZtypMountState, String> {
        Ok(VehicleZtypMountState::NotVehicleZtyp)
    }

    /// Optional diagnostics helper returning `(flags_at_0x84, model_type_at_0x99)` from
    /// `archetype_from_index(fw_model_id)` when a spawn is waiting on `have_assets_loaded`.
    fn debug_model_flags(&self, _fw_model_id: u32) -> Option<(u8, u8)> {
        None
    }
}

/// Normalizes a loose engine path (`amproof:/am_proofprop.zdr`, `amres_x:/am_v4car.zft`) to its
/// lowercased base filename (`am_proofprop.zdr`) — the exact asset key RAGE9 hashes internally
/// inside `str_register_individual_file`. Deduplicating on this key prevents Scarlett's fatal
/// duplicate-registration assertion (`title+0x0258e3b2`).
pub fn loose_asset_dedup_key(full_engine_path: &str) -> String {
    full_engine_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(full_engine_path)
        .trim()
        .to_ascii_lowercase()
}

/// Tombstones any stock keys in an earlier sorted `.ttpf` pool (`old_keys`) that match any key
/// in a newly registered custom `.ttpf` pool (`custom_keys`) so RAGE9's first-pool-wins lookup
/// (`sub_144F66AC0`) falls through to the custom texture pool.
///
/// Each matched entry is perturbed by `^ 1` (or opposite `+/-1` if needed), strictly preserving
/// both ascending sort order for binary search and the top 10-bit bucket (`key >> 54`).
/// Returns the number of stock keys tombstoned (caller must clear `*g_ttpf_hash_valid = 0` when `> 0`).
pub fn tombstone_matching_ttpf_keys(old_keys: &mut [u64], custom_keys: &[u64]) -> usize {
    if old_keys.is_empty() || custom_keys.is_empty() {
        return 0;
    }
    let mut tombstoned = 0usize;
    let n = old_keys.len();
    for &key in custom_keys {
        if let Ok(j) = old_keys.binary_search(&key) {
            let bucket = key >> 54;
            let primary = key ^ 1;
            let alt = if primary > key {
                key.wrapping_sub(1)
            } else {
                key.wrapping_add(1)
            };
            let fits = |cand: u64| -> bool {
                if (cand >> 54) != bucket || cand == key {
                    return false;
                }
                let ok_prev = j == 0 || old_keys[j - 1] < cand;
                let ok_next = j + 1 == n || cand < old_keys[j + 1];
                ok_prev && ok_next
            };
            if fits(primary) {
                old_keys[j] = primary;
                tombstoned += 1;
            } else if fits(alt) {
                old_keys[j] = alt;
                tombstoned += 1;
            }
        }
    }
    tombstoned
}

/// Computes a world spawn position `distance_m` meters in front of `(pos, heading)` using
/// RAGE9's heading convention (`forward = [-sin(hdg), cos(hdg)]`).
pub fn spawn_pos_in_front(pos: [f32; 3], heading: f32, distance_m: f32, z_offset: f32) -> [f32; 3] {
    let (s, c) = heading.sin_cos();
    [pos[0] - s * distance_m, pos[1] + c * distance_m, pos[2] + z_offset]
}

/// Clean-room RAGE9 model key: low 64 bits of `MurmurHash3_x64_128(lowercase(name), seed = 0)`.
pub fn rage9_model_key_u64(name: &str) -> u64 {
    let lower: Vec<u8> = name.bytes().map(|b| b.to_ascii_lowercase()).collect();
    murmur3_x64_128_lo(&lower, 0)
}

/// Clean-room MurmurHash3_x64_128 returning the low 64-bit lane (`h1`).
pub fn murmur3_x64_128_lo(data: &[u8], seed: u64) -> u64 {
    const C1: u64 = 0x87c3_7b91_1142_53d5;
    const C2: u64 = 0x4cf5_ad43_2745_937f;

    let mut h1 = seed;
    let mut h2 = seed;
    let nblocks = data.len() / 16;

    for i in 0..nblocks {
        let base = i * 16;
        let mut k1 = u64::from_le_bytes(data[base..base + 8].try_into().unwrap());
        let mut k2 = u64::from_le_bytes(data[base + 8..base + 16].try_into().unwrap());

        k1 = k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        h1 ^= k1;
        h1 = h1.rotate_left(27).wrapping_add(h2).wrapping_mul(5).wrapping_add(0x52dc_e729);

        k2 = k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
        h2 ^= k2;
        h2 = h2.rotate_left(31).wrapping_add(h1).wrapping_mul(5).wrapping_add(0x3849_5ab5);
    }

    let tail = &data[nblocks * 16..];
    let mut k1 = 0u64;
    let mut k2 = 0u64;
    let len = tail.len();
    if len >= 15 { k2 ^= (tail[14] as u64) << 48; }
    if len >= 14 { k2 ^= (tail[13] as u64) << 40; }
    if len >= 13 { k2 ^= (tail[12] as u64) << 32; }
    if len >= 12 { k2 ^= (tail[11] as u64) << 24; }
    if len >= 11 { k2 ^= (tail[10] as u64) << 16; }
    if len >= 10 { k2 ^= (tail[9] as u64) << 8; }
    if len >= 9 {
        k2 ^= tail[8] as u64;
        k2 = k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
        h2 ^= k2;
    }
    if len >= 8 { k1 ^= (tail[7] as u64) << 56; }
    if len >= 7 { k1 ^= (tail[6] as u64) << 48; }
    if len >= 6 { k1 ^= (tail[5] as u64) << 40; }
    if len >= 5 { k1 ^= (tail[4] as u64) << 32; }
    if len >= 4 { k1 ^= (tail[3] as u64) << 24; }
    if len >= 3 { k1 ^= (tail[2] as u64) << 16; }
    if len >= 2 { k1 ^= (tail[1] as u64) << 8; }
    if len >= 1 {
        k1 ^= tail[0] as u64;
        k1 = k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        h1 ^= k1;
    }

    let total = data.len() as u64;
    h1 ^= total;
    h2 ^= total;
    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);
    h1 = fmix64(h1);
    h2 = fmix64(h2);
    h1 = h1.wrapping_add(h2);
    h1
}

#[inline]
const fn fmix64(mut k: u64) -> u64 {
    k ^= k >> 33;
    k = k.wrapping_mul(0xff51_afd7_ed55_8ccd);
    k ^= k >> 33;
    k = k.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    k ^= k >> 33;
    k
}

/// Normalizes a `.ttpf` engine path for `ttpf_register_pool`: strips the `.ttpf` suffix
/// (case-insensitive) because `ttpf_load_pool_file` appends `.ttpf` internally.
pub fn normalize_ttpf_engine_path(engine_path: &str) -> Result<String, String> {
    let trimmed = engine_path.trim();
    if trimmed.is_empty() || !trimmed.is_ascii() || trimmed.contains('\0') || trimmed.contains("..")
    {
        return Err("invalid engine path for .ttpf pool".to_owned());
    }
    if !trimmed.contains(":/") {
        return Err("engine path must include a mounted device prefix (e.g. amres_x:/...)".to_owned());
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(stem_len) = lower.strip_suffix(".ttpf").map(str::len) {
        Ok(trimmed[..stem_len].to_owned())
    } else {
        Ok(trimmed.to_owned())
    }
}

/// Strips a `.zdr`/`.zft`/`.ztyp` suffix if present, returning a clean lowercase model stem.
pub fn normalize_model_stem(raw: &str, fallback: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return fallback.to_owned();
    }
    Path::new(trimmed)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_ascii_lowercase()
}

/// Summary of V4 `.ttpf` + `.ztyp` (+ optional `setup2.xml` DLC fallback) auto-streaming
/// applied to one mounted server resource (`amres_<res>:/`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ResourceV4Report {
    pub prefix: String,
    pub ttpf_registered: Vec<(String, i32)>,
    pub ztyp_ityp_requested: Vec<String>,
    pub dlc_folder_mounted: bool,
    pub failed: Vec<(String, String)>,
}

impl ResourceV4Report {
    pub fn summary(&self) -> String {
        format!(
            "prefix={} ttpf={} ztyp_ityp={} dlc_fallback={} failed={}",
            self.prefix,
            self.ttpf_registered.len(),
            self.ztyp_ityp_requested.len(),
            self.dlc_folder_mounted,
            self.failed.len()
        )
    }
}

/// Pending non-blocking archetype verification queued after an async `DLC_ITYP_REQUEST` (213).
#[derive(Clone, Debug)]
struct PendingArchetypePoll {
    tag: &'static str,
    model_name: String,
    model_key: u64,
    before_census: Option<usize>,
    ticks_elapsed: u32,
}

/// Kind of in-world entity queued for non-blocking model-load + spawn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PendingSpawnKind {
    PropObject,
    VehicleLocal,
}

/// Pending non-blocking in-world spawn waiting for archetype + model assets to load.
#[derive(Clone, Debug)]
struct PendingSpawnRequest {
    kind: PendingSpawnKind,
    model_name: String,
    model_key: u64,
    pos: [f32; 3],
    heading: f32,
    requested_assets: bool,
    ticks_elapsed: u32,
}

/// Pending non-blocking `MapTypesStore` bridge for `0xD25FFB01` vehicle `.ztyp` files loaded
/// asynchronously via `DLC_ITYP_REQUEST` (213).
#[derive(Clone, Debug)]
struct PendingVehicleZtypMount {
    ztyp_path: String,
    ztyp_str_idx: u32,
    ticks_elapsed: u32,
}

/// Runtime state tracking V4 custom `.ttpf` pools, `.ztyp` archetype registrations,
/// async `0xD25FFB01` vehicle `.ztyp` mounts, archetype verification polls, and pending
/// in-world prop/vehicle spawns.
#[derive(Debug, Default)]
pub struct V4CustomStreamExt {
    /// Engine path (without `.ttpf`) -> assigned pool slot id.
    ttpf_pools: BTreeMap<String, i32>,
    /// Lowercased loose asset key (`am_proofprop.zdr`) -> streaming index (dedups across paths).
    loose_file_indices: BTreeMap<String, u32>,
    /// Engine path (`amres_x:/file.ztyp`) -> streaming index.
    ztyp_files: BTreeMap<String, u32>,
    /// `.ztyp` engine paths for which `DLC_ITYP_REQUEST` (213) was already submitted.
    ityp_requested: BTreeSet<String>,
    /// `ztyp_str_idx` values whose `0xD25FFB01` vehicle root was already mounted via `vtable[4]`.
    mounted_vehicle_ztyps: BTreeSet<u32>,
    /// Strict FIFO queue of registered `.ztyp` `(engine_path, ztyp_str_idx)` waiting to be
    /// submitted to `DLC_ITYP_REQUEST` (213) one at a time so concurrent boot mounts never
    /// saturate `MapTypesStore` / `CStreaming`.
    queued_ztyp_requests: VecDeque<(String, u32)>,
    /// The single currently active `DLC_ITYP_REQUEST` `.ztyp` being polled in `MapTypesStore`.
    active_ztyp_mount: Option<PendingVehicleZtypMount>,
    /// Pending async `DLC_ITYP_REQUEST` verification polls.
    pending_polls: Vec<PendingArchetypePoll>,
    /// Pending async model-load + in-world spawns (`p1spawn` / offline `r4spawn`).
    pending_spawns: Vec<PendingSpawnRequest>,
}

impl V4CustomStreamExt {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn ttpf_pool_count(&self) -> usize {
        self.ttpf_pools.len()
    }

    pub fn ztyp_count(&self) -> usize {
        self.ztyp_files.len()
    }

    pub fn loose_file_count(&self) -> usize {
        self.loose_file_indices.len()
    }

    pub fn has_pending(&self) -> bool {
        self.active_ztyp_mount.is_some()
            || !self.queued_ztyp_requests.is_empty()
            || !self.pending_polls.is_empty()
            || !self.pending_spawns.is_empty()
    }

    /// Registers one loose file with strict base-filename deduplication so the engine's
    /// `str_register_individual_file` is never invoked twice for the same asset key.
    pub fn register_loose_file<B: CustomStreamBackend>(
        &mut self,
        sigs: &StreamExtSignatures,
        backend: &B,
        full_engine_path: &str,
    ) -> Result<u32, String> {
        if !sigs.can_register_loose() {
            return Err("str_register_individual_file signature not resolved".to_owned());
        }
        let dedup_key = loose_asset_dedup_key(full_engine_path);
        if let Some(&existing) = self.loose_file_indices.get(&dedup_key) {
            return Ok(existing);
        }
        if self.loose_file_indices.len() >= MAX_GLOBAL_CUSTOM_LOOSE_FILES {
            return Err(format!(
                "global loose-file budget exhausted ({MAX_GLOBAL_CUSTOM_LOOSE_FILES} max)"
            ));
        }
        let idx = backend.register_individual_file(full_engine_path)?;
        if idx == REGISTER_FAILED_INDEX {
            return Err(format!("streamer rejected '{full_engine_path}'"));
        }
        self.loose_file_indices.insert(dedup_key, idx);
        Ok(idx)
    }

    /// Registers a `.ttpf` texture pool via `ttpf_register_pool` (data-file type 491).
    pub fn register_ttpf<B: CustomStreamBackend>(
        &mut self,
        sigs: &StreamExtSignatures,
        backend: &B,
        engine_path: &str,
    ) -> Result<i32, String> {
        if !sigs.can_register_ttpf() {
            return Err("ttpf_register_pool signature not resolved".to_owned());
        }
        let no_ext = normalize_ttpf_engine_path(engine_path)?;
        if let Some(&slot) = self.ttpf_pools.get(&no_ext) {
            return Ok(slot);
        }
        if self.ttpf_pools.len() >= MAX_CUSTOM_TTPF_POOLS {
            return Err(format!(
                "custom .ttpf pool budget exhausted ({MAX_CUSTOM_TTPF_POOLS} free slots max)"
            ));
        }
        let slot = backend.register_ttpf_pool(&no_ext)?;
        if slot < 0 {
            return Err(format!("ttpf_register_pool('{no_ext}') returned error {slot}"));
        }
        self.ttpf_pools.insert(no_ext, slot);
        Ok(slot)
    }

    /// Registers a loose `.ztyp` archetype file with the engine streamer (deduplicated).
    pub fn register_ztyp<B: CustomStreamBackend>(
        &mut self,
        sigs: &StreamExtSignatures,
        backend: &B,
        full_engine_path: &str,
    ) -> Result<u32, String> {
        if !full_engine_path.to_ascii_lowercase().ends_with(".ztyp") {
            return Err(format!("expected .ztyp file, got '{full_engine_path}'"));
        }
        if let Some(&idx) = self.ztyp_files.get(full_engine_path) {
            return Ok(idx);
        }
        let idx = self.register_loose_file(sigs, backend, full_engine_path)?;
        self.ztyp_files.insert(full_engine_path.to_owned(), idx);
        Ok(idx)
    }

    /// Dispatches one `.ztyp` immediately: submits `DLC_ITYP_REQUEST` (213) FIRST (so
    /// `sub_145807DB0` sets `[slot+0x0C] |= 1`, records `local_idx` in `xmmword_1477E6ED8`,
    /// and creates the initial `CStreaming` request `refcount 0 -> 1`), then calls
    /// `pin_ztyp_request(idx)` IMMEDIATELY AFTER on the same main-thread tick (`refcount 1 -> 2`
    /// via `sub_144E4F4F0 != NULL` -> `sub_142576970`, preventing `0x140E49375` UAF when
    /// `sub_14274B730` drops `2 -> 1`). Sets `active_ztyp_mount` when the slot is still streaming.
    fn dispatch_ztyp_now<B: CustomStreamBackend>(
        &mut self,
        sigs: &StreamExtSignatures,
        backend: &B,
        ztyp_path: String,
        idx: u32,
    ) -> Result<Option<String>, String> {
        backend.load_dlc_ityp_request(&ztyp_path)?;
        let _ = backend.pin_ztyp_request(idx);
        if sigs.can_mount_vehicle_ztyp() && !self.mounted_vehicle_ztyps.contains(&idx) {
            match backend.try_mount_vehicle_ztyp_slot(idx) {
                Ok(VehicleZtypMountState::Pending) => {
                    self.active_ztyp_mount = Some(PendingVehicleZtypMount {
                        ztyp_path,
                        ztyp_str_idx: idx,
                        ticks_elapsed: 0,
                    });
                }
                Ok(VehicleZtypMountState::MountedVehicle) => {
                    self.mounted_vehicle_ztyps.insert(idx);
                    return Ok(Some(format!(
                        "VEHICLE_ZTYP_MOUNTED(tick=0) path='{ztyp_path}' str_idx=0x{idx:X} (0xD25FFB01 root->vtable[4] ok)"
                    )));
                }
                Ok(VehicleZtypMountState::NotVehicleZtyp) => {}
                Err(e) => {
                    return Ok(Some(format!(
                        "VEHICLE_ZTYP_MOUNT_ERR(tick=0) path='{ztyp_path}' str_idx=0x{idx:X}: {e}"
                    )));
                }
            }
        }
        Ok(None)
    }

    /// Pumps the strict FIFO `.ztyp` queue whenever no `.ztyp` request is currently active.
    fn pump_next_queued_ztyp<B: CustomStreamBackend>(
        &mut self,
        sigs: &StreamExtSignatures,
        backend: &B,
        lines: &mut Vec<String>,
    ) {
        while self.active_ztyp_mount.is_none() {
            let Some((ztyp_path, idx)) = self.queued_ztyp_requests.pop_front() else {
                break;
            };
            match self.dispatch_ztyp_now(sigs, backend, ztyp_path.clone(), idx) {
                Ok(Some(msg)) => lines.push(msg),
                Ok(None) => {}
                Err(e) => {
                    self.ityp_requested.remove(&ztyp_path);
                    lines.push(format!(
                        "ZTYP_QUEUE_ERR path='{ztyp_path}' str_idx=0x{idx:X}: {e}"
                    ));
                }
            }
        }
    }

    /// Registers a `.ztyp` with the streamer and schedules its `DLC_ITYP_REQUEST` (type 213)
    /// plus post-request `pin_ztyp_request` and the `MapTypesStore` vehicle-mount bridge
    /// (`0xD25FFB01`, then `root->vtable[4](root, 0)`). Multiple `.ztyp`s are strictly serialized FIFO (1 active
    /// at a time) so boot mounting never saturates `MapTypesStore`.
    pub fn load_ztyp_archetypes<B: CustomStreamBackend>(
        &mut self,
        sigs: &StreamExtSignatures,
        backend: &B,
        full_engine_path: &str,
    ) -> Result<(u32, bool), String> {
        let idx = self.register_ztyp(sigs, backend, full_engine_path)?;
        if !sigs.can_load_data_file() {
            return Ok((idx, false));
        }
        if self.ityp_requested.insert(full_engine_path.to_owned()) {
            if self.active_ztyp_mount.is_none() && self.queued_ztyp_requests.is_empty() {
                if let Err(e) =
                    self.dispatch_ztyp_now(sigs, backend, full_engine_path.to_owned(), idx)
                {
                    self.ityp_requested.remove(full_engine_path);
                    return Err(e);
                }
            } else {
                self.queued_ztyp_requests
                    .push_back((full_engine_path.to_owned(), idx));
            }
        }
        Ok((idx, true))
    }

    /// Auto-streams `.ttpf` pools and `.ztyp` archetypes for a mounted server resource
    /// (`amres_<res>:/`) so BOTH Client 1 and Client 2 load custom vehicles/props/clothes/weapons
    /// automatically on join.
    ///
    /// Order is deliberate:
    /// 1. `.ttpf` texture pools first (textures indexed + stock key overlays tombstoned before
    ///    drawables/fragments resolve them).
    /// 2. `.ztyp` files via `DLC_ITYP_REQUEST` (213) + async `MapTypesStore` vehicle-mount bridge
    ///    (after `EngineStreamState::apply` registered `.zft`/`.zdr`/`.zbn`/`.zmap`/`.ztyp` loose
    ///    files via the shared dedup gate).
    /// 3. Optional `extra_content_add_content` folder mount fallback if `setup2.xml` is present.
    pub fn apply_resource_v4_assets<B: CustomStreamBackend>(
        &mut self,
        sigs: &StreamExtSignatures,
        backend: &B,
        prefix: &str,
        staged_files: &[String],
        has_setup2_xml: bool,
    ) -> ResourceV4Report {
        let mut report = ResourceV4Report {
            prefix: prefix.to_owned(),
            ..ResourceV4Report::default()
        };

        // Pass 1: register .ttpf texture pools first.
        for name in staged_files {
            if name.to_ascii_lowercase().ends_with(".ttpf") {
                let full = format!("{prefix}{name}");
                match self.register_ttpf(sigs, backend, &full) {
                    Ok(slot) => report.ttpf_registered.push((name.clone(), slot)),
                    Err(e) => report.failed.push((name.clone(), e)),
                }
            }
        }

        // Pass 2: submit DLC_ITYP_REQUEST (213) + vehicle .ztyp mount bridge for every .ztyp.
        for name in staged_files {
            if name.to_ascii_lowercase().ends_with(".ztyp") {
                let full = format!("{prefix}{name}");
                if !sigs.can_load_data_file() {
                    report
                        .failed
                        .push((name.clone(), "data_file_load signature not resolved".to_owned()));
                    continue;
                }
                let already_requested = self.ityp_requested.contains(&full);
                match self.load_ztyp_archetypes(sigs, backend, &full) {
                    Ok((_idx, true)) => {
                        if !already_requested {
                            report.ztyp_ityp_requested.push(name.clone());
                        }
                    }
                    Ok((_idx, false)) => report
                        .failed
                        .push((name.clone(), "data_file_load signature not resolved".to_owned())),
                    Err(e) => report.failed.push((name.clone(), e)),
                }
            }
        }

        // Pass 3: optional folder DLC fallback when setup2.xml is shipped in the resource folder.
        if has_setup2_xml && sigs.can_mount_dlc_folder() {
            match backend.mount_extra_content_folder(prefix) {
                Ok(ok) => report.dlc_folder_mounted = ok,
                Err(e) => report.failed.push(("setup2.xml".to_owned(), e)),
            }
        }

        report
    }

    /// F8 `p1proof [stem]` — registers `<stem>.zdr` + `<stem>.ztyp`, loads `<stem>.ztyp` via
    /// `DLC_ITYP_REQUEST` (213), and verifies `get_base_model_info_from_hash` FOUND (immediate
    /// or via async per-tick poll).
    pub fn run_p1_proof<B: CustomStreamBackend>(
        &mut self,
        sigs: &StreamExtSignatures,
        backend: &B,
        proof_prefix: &str,
        stem_or_zdr: &str,
    ) -> Vec<String> {
        let mut lines = sigs.diagnostic_lines();
        if !sigs.can_register_loose() {
            lines.push("P1PROOF ABORTED: str_register_individual_file not resolved".to_owned());
            return lines;
        }
        let stem = normalize_model_stem(stem_or_zdr, "am_proofprop");
        let zdr_full = format!("{proof_prefix}{stem}.zdr");
        match self.register_loose_file(sigs, backend, &zdr_full) {
            Ok(idx) => lines.push(format!("P1 ZDR {zdr_full} idx=0x{idx:X} ok=true")),
            Err(e) => lines.push(format!("P1 ZDR {zdr_full} FAILED: {e}")),
        }

        let ztyp_full = format!("{proof_prefix}{stem}.ztyp");
        match self.load_ztyp_archetypes(sigs, backend, &ztyp_full) {
            Ok((idx, ityp_loaded)) => lines.push(format!(
                "P1 ZTYP {ztyp_full} idx=0x{idx:X} dlc_ityp_request={ityp_loaded} ok=true"
            )),
            Err(e) => lines.push(format!("P1 ZTYP {ztyp_full} FAILED: {e}")),
        }

        let key = rage9_model_key_u64(&stem);
        lines.push(format!("P1 MODEL_KEY name='{stem}' key=0x{key:016X}"));
        if sigs.can_lookup_archetype() {
            match backend.lookup_model_info(key) {
                Some(arch_idx) => lines.push(format!(
                    "P1 ARCHETYPE lookup=FOUND idx=0x{arch_idx:X} (ready for p1spawn {stem})"
                )),
                None => {
                    self.pending_polls.push(PendingArchetypePoll {
                        tag: "P1",
                        model_name: stem.clone(),
                        model_key: key,
                        before_census: None,
                        ticks_elapsed: 0,
                    });
                    lines.push(format!(
                        "P1 ARCHETYPE lookup=PENDING (async DLC_ITYP_REQUEST streaming; polling up to {MAX_ARCHETYPE_POLL_TICKS} ticks)"
                    ));
                }
            }
        }
        lines
    }

    /// F8 `r4proof [vehicle_name]` — verifies Proof R4 (cloned stock car `.ttpf` + `.zft`
    /// (+ optional `_hi.zft` / `_mid.zft`) + `.ztyp` via `DLC_ITYP_REQUEST` (213) + `0xD25FFB01`
    /// `MapTypesStore` vehicle mount and vehicle archetype census `before -> after`).
    pub fn run_r4_proof<B: CustomStreamBackend>(
        &mut self,
        sigs: &StreamExtSignatures,
        backend: &B,
        proof_prefix: &str,
        vehicle_name: &str,
        has_ttpf: bool,
        lod_suffixes: &[&str],
    ) -> Vec<String> {
        let mut lines = sigs.diagnostic_lines();
        if !sigs.can_register_loose() {
            lines.push("R4PROOF ABORTED: str_register_individual_file not resolved".to_owned());
            return lines;
        }
        let stem = normalize_model_stem(vehicle_name, "am_proofcar");
        let before_census = backend.count_vehicle_archetypes();
        lines.push(format!(
            "R4 CENSUS before={}",
            before_census.map_or("?".to_owned(), |c| c.to_string())
        ));

        if has_ttpf {
            let ttpf_path = format!("{proof_prefix}{stem}.ttpf");
            match self.register_ttpf(sigs, backend, &ttpf_path) {
                Ok(slot) => lines.push(format!("R4 TTPF {ttpf_path} pool_slot={slot} ok=true")),
                Err(e) => lines.push(format!("R4 TTPF {ttpf_path} FAILED: {e}")),
            }
        }

        let zft_path = format!("{proof_prefix}{stem}.zft");
        match self.register_loose_file(sigs, backend, &zft_path) {
            Ok(idx) => lines.push(format!("R4 ZFT {zft_path} idx=0x{idx:X} ok=true")),
            Err(e) => lines.push(format!("R4 ZFT {zft_path} FAILED: {e}")),
        }

        for suffix in lod_suffixes {
            let lod_path = format!("{proof_prefix}{stem}{suffix}.zft");
            match self.register_loose_file(sigs, backend, &lod_path) {
                Ok(idx) => lines.push(format!("R4 ZFT_LOD {lod_path} idx=0x{idx:X} ok=true")),
                Err(e) => lines.push(format!("R4 ZFT_LOD {lod_path} FAILED: {e}")),
            }
        }

        let ztyp_path = format!("{proof_prefix}{stem}.ztyp");
        match self.load_ztyp_archetypes(sigs, backend, &ztyp_path) {
            Ok((idx, ityp_loaded)) => lines.push(format!(
                "R4 ZTYP {ztyp_path} idx=0x{idx:X} dlc_ityp_request={ityp_loaded} vehicle_bridge={} ok=true",
                sigs.can_mount_vehicle_ztyp()
            )),
            Err(e) => lines.push(format!("R4 ZTYP {ztyp_path} FAILED: {e}")),
        }

        let after_census = backend.count_vehicle_archetypes();
        let grew = matches!((before_census, after_census), (Some(b), Some(a)) if a > b);
        let key = rage9_model_key_u64(&stem);
        let found_now = if sigs.can_lookup_archetype() {
            backend.lookup_model_info(key)
        } else {
            None
        };

        lines.push(format!(
            "R4 CENSUS after={} grew={grew} (expected {} -> {})",
            after_census.map_or("?".to_owned(), |c| c.to_string()),
            STOCK_VEHICLE_ARCHETYPE_COUNT,
            STOCK_VEHICLE_ARCHETYPE_COUNT + 1,
        ));

        if let Some(idx) = found_now {
            lines.push(format!(
                "R4 ARCHETYPE name='{stem}' key=0x{key:016X} FOUND idx=0x{idx:X} (ready for /veh {stem} or r4spawn {stem})"
            ));
        } else if sigs.can_lookup_archetype() {
            self.pending_polls.push(PendingArchetypePoll {
                tag: "R4",
                model_name: stem.clone(),
                model_key: key,
                before_census,
                ticks_elapsed: 0,
            });
            lines.push(format!(
                "R4 ARCHETYPE name='{stem}' key=0x{key:016X} PENDING (async DLC_ITYP_REQUEST streaming; polling up to {MAX_ARCHETYPE_POLL_TICKS} ticks)"
            ));
        }
        lines
    }

    /// Queues a non-blocking in-world prop (`p1spawn`) or local vehicle (`r4spawn` offline fallback)
    /// spawn at `(pos, heading)`.
    pub fn queue_spawn(
        &mut self,
        kind: PendingSpawnKind,
        model_name: &str,
        pos: [f32; 3],
        heading: f32,
    ) -> String {
        let fallback = match kind {
            PendingSpawnKind::PropObject => "am_proofprop",
            PendingSpawnKind::VehicleLocal => "am_proofcar",
        };
        let stem = normalize_model_stem(model_name, fallback);
        let key = rage9_model_key_u64(&stem);
        self.pending_spawns.push(PendingSpawnRequest {
            kind,
            model_name: stem.clone(),
            model_key: key,
            pos,
            heading,
            requested_assets: false,
            ticks_elapsed: 0,
        });
        let label = match kind {
            PendingSpawnKind::PropObject => "P1SPAWN",
            PendingSpawnKind::VehicleLocal => "R4SPAWN",
        };
        format!(
            "{label} QUEUED model='{stem}' key=0x{key:016X} pos=[{:.1},{:.1},{:.1}]",
            pos[0], pos[1], pos[2]
        )
    }

    /// Advances all pending `0xD25FFB01` vehicle `.ztyp` mounts, async archetype polls, and
    /// in-world spawn requests by one script tick. Returns log lines to emit to `diag_log` and F8.
    pub fn poll_pending<B: CustomStreamBackend>(
        &mut self,
        sigs: &StreamExtSignatures,
        backend: &B,
    ) -> Vec<String> {
        let mut lines = Vec::new();

        // 0. Poll the single active MapTypesStore -> 0xD25FFB01 vehicle .ztyp mount FIRST so
        //    archetypes become visible in g_archetype_registry before step 1/2 check lookup_model_info,
        //    then advance strict FIFO queue to the next .ztyp once the active slot resolves.
        if let Some(mut mount) = self.active_ztyp_mount.take() {
            mount.ticks_elapsed += 1;
            if !self.mounted_vehicle_ztyps.contains(&mount.ztyp_str_idx) {
                match backend.try_mount_vehicle_ztyp_slot(mount.ztyp_str_idx) {
                    Ok(VehicleZtypMountState::MountedVehicle) => {
                        self.mounted_vehicle_ztyps.insert(mount.ztyp_str_idx);
                        lines.push(format!(
                            "VEHICLE_ZTYP_MOUNTED(tick={}) path='{}' str_idx=0x{:X} (0xD25FFB01 root->vtable[4] ok)",
                            mount.ticks_elapsed, mount.ztyp_path, mount.ztyp_str_idx
                        ));
                    }
                    Ok(VehicleZtypMountState::NotVehicleZtyp) => {
                        // Normal CMapTypes prop/map .ztyp — already processed by PlaceResource.
                    }
                    Ok(VehicleZtypMountState::Pending) => {
                        if mount.ticks_elapsed >= MAX_ARCHETYPE_POLL_TICKS {
                            lines.push(format!(
                                "VEHICLE_ZTYP_MOUNT_TIMEOUT(ticks={}) path='{}' str_idx=0x{:X}: MapTypesStore slot contents still null",
                                mount.ticks_elapsed, mount.ztyp_path, mount.ztyp_str_idx
                            ));
                        } else {
                            self.active_ztyp_mount = Some(mount);
                        }
                    }
                    Err(e) => {
                        lines.push(format!(
                            "VEHICLE_ZTYP_MOUNT_ERR(tick={}) path='{}' str_idx=0x{:X}: {e}",
                            mount.ticks_elapsed, mount.ztyp_path, mount.ztyp_str_idx
                        ));
                    }
                }
            }
        }
        self.pump_next_queued_ztyp(sigs, backend, &mut lines);

        // 1. Poll pending DLC_ITYP_REQUEST archetype checks.
        let mut remaining_polls = Vec::with_capacity(self.pending_polls.len());
        for mut poll in self.pending_polls.drain(..) {
            poll.ticks_elapsed += 1;
            if let Some(idx) = backend.lookup_model_info(poll.model_key) {
                if let Some(before) = poll.before_census {
                    let after = backend.count_vehicle_archetypes();
                    let grew = matches!(after, Some(a) if a > before);
                    lines.push(format!(
                        "{} CENSUS(async tick={}) before={before} after={} grew={grew}",
                        poll.tag,
                        poll.ticks_elapsed,
                        after.map_or("?".to_owned(), |c| c.to_string())
                    ));
                }
                lines.push(format!(
                    "{} ARCHETYPE(async tick={}) name='{}' key=0x{:016X} FOUND idx=0x{idx:X}",
                    poll.tag, poll.ticks_elapsed, poll.model_name, poll.model_key
                ));
            } else if poll.ticks_elapsed >= MAX_ARCHETYPE_POLL_TICKS {
                lines.push(format!(
                    "{} ARCHETYPE(timeout after {} ticks) name='{}' key=0x{:016X} NOT FOUND",
                    poll.tag, poll.ticks_elapsed, poll.model_name, poll.model_key
                ));
            } else {
                remaining_polls.push(poll);
            }
        }
        self.pending_polls = remaining_polls;

        // 2. Poll pending in-world prop/vehicle spawns.
        let mut remaining_spawns = Vec::with_capacity(self.pending_spawns.len());
        for mut req in self.pending_spawns.drain(..) {
            req.ticks_elapsed += 1;
            let label = match req.kind {
                PendingSpawnKind::PropObject => "P1SPAWN",
                PendingSpawnKind::VehicleLocal => "R4SPAWN",
            };
            if req.kind == PendingSpawnKind::PropObject && !sigs.can_spawn_object() {
                lines.push(format!(
                    "{label} ABORTED model='{}': object spawn signatures not resolved",
                    req.model_name
                ));
                continue;
            }
            let Some(fw_model_id) = backend.lookup_model_info(req.model_key) else {
                if req.ticks_elapsed >= MAX_SPAWN_WAIT_TICKS {
                    lines.push(format!(
                        "{label} TIMEOUT model='{}' key=0x{:016X}: archetype not found (run p1proof/r4proof first)",
                        req.model_name, req.model_key
                    ));
                } else {
                    remaining_spawns.push(req);
                }
                continue;
            };

            if !backend.have_assets_loaded(fw_model_id) {
                if !req.requested_assets {
                    if let Err(e) = backend.request_model(fw_model_id) {
                        lines.push(format!(
                            "{label} FAILED model='{}' request_model: {e}",
                            req.model_name
                        ));
                        continue;
                    }
                    req.requested_assets = true;
                }
                if req.ticks_elapsed >= MAX_SPAWN_WAIT_TICKS {
                    let diag = match backend.debug_model_flags(fw_model_id) {
                        Some((flags_84, type_99)) => format!(
                            " (flags_84=0x{flags_84:02X} type_99=0x{type_99:02X} kind={})",
                            type_99 & 7
                        ),
                        None => String::new(),
                    };
                    lines.push(format!(
                        "{label} TIMEOUT model='{}' fw_model_id=0x{fw_model_id:X}: assets never loaded{diag}",
                        req.model_name
                    ));
                } else {
                    remaining_spawns.push(req);
                }
                continue;
            }

            let spawn_res = match req.kind {
                PendingSpawnKind::PropObject => {
                    backend.spawn_object(fw_model_id, req.pos, req.heading)
                }
                PendingSpawnKind::VehicleLocal => {
                    backend.spawn_vehicle_local(fw_model_id, req.pos, req.heading)
                }
            };
            match spawn_res {
                Ok(handle) => lines.push(format!(
                    "{label} OK model='{}' fw_model_id=0x{fw_model_id:X} handle=0x{handle:08X} pos=[{:.1},{:.1},{:.1}] ticks={}",
                    req.model_name, req.pos[0], req.pos[1], req.pos[2], req.ticks_elapsed
                )),
                Err(e) => lines.push(format!(
                    "{label} FAILED model='{}' fw_model_id=0x{fw_model_id:X}: {e}",
                    req.model_name
                )),
            }
        }
        self.pending_spawns = remaining_spawns;

        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct MockStreamBackend {
        next_idx: RefCell<u32>,
        next_pool: RefCell<i32>,
        vehicle_count: RefCell<usize>,
        archetypes: RefCell<BTreeMap<u64, u32>>,
        loaded_models: RefCell<BTreeSet<u32>>,
        requested_models: RefCell<BTreeSet<u32>>,
        registered_loose_calls: RefCell<Vec<String>>,
        registered_by_path: RefCell<BTreeMap<String, u32>>,
        registered_ttpfs: RefCell<Vec<String>>,
        dlc_folders: RefCell<Vec<String>>,
        async_delay_ticks: RefCell<u32>,
        delayed_archetypes: RefCell<Vec<(u64, u32, bool)>>,
        /// Simulates MapTypesStore vehicle .ztyp slots: `str_idx -> (model_key, ready_for_mount)`.
        vehicle_ztyp_slots: RefCell<BTreeMap<u32, (u64, bool)>>,
        /// Ordered log of `pin:<idx>` and `ityp:<path>` calls to verify pre-pinning.
        ztyp_events: RefCell<Vec<String>>,
    }

    impl Default for MockStreamBackend {
        fn default() -> Self {
            Self {
                next_idx: RefCell::new(0x1000),
                next_pool: RefCell::new(57),
                vehicle_count: RefCell::new(STOCK_VEHICLE_ARCHETYPE_COUNT),
                archetypes: RefCell::new(BTreeMap::new()),
                loaded_models: RefCell::new(BTreeSet::new()),
                requested_models: RefCell::new(BTreeSet::new()),
                registered_loose_calls: RefCell::new(Vec::new()),
                registered_by_path: RefCell::new(BTreeMap::new()),
                registered_ttpfs: RefCell::new(Vec::new()),
                dlc_folders: RefCell::new(Vec::new()),
                async_delay_ticks: RefCell::new(0),
                delayed_archetypes: RefCell::new(Vec::new()),
                vehicle_ztyp_slots: RefCell::new(BTreeMap::new()),
                ztyp_events: RefCell::new(Vec::new()),
            }
        }
    }

    impl MockStreamBackend {
        fn flush_delayed(&self) {
            for (k, id, is_veh) in self.delayed_archetypes.borrow_mut().drain(..) {
                self.archetypes.borrow_mut().insert(k, id);
                if is_veh {
                    *self.vehicle_count.borrow_mut() += 1;
                }
            }
        }

        fn mark_vehicle_ztyp_streamed(&self, str_idx: u32) {
            if let Some(entry) = self.vehicle_ztyp_slots.borrow_mut().get_mut(&str_idx) {
                entry.1 = true;
            }
        }
    }

    impl CustomStreamBackend for MockStreamBackend {
        fn register_individual_file(&self, full_engine_path: &str) -> Result<u32, String> {
            self.registered_loose_calls
                .borrow_mut()
                .push(full_engine_path.to_owned());
            let mut idx = self.next_idx.borrow_mut();
            let out = *idx;
            *idx += 1;
            self.registered_by_path
                .borrow_mut()
                .insert(full_engine_path.to_owned(), out);
            Ok(out)
        }

        fn pin_ztyp_request(&self, ztyp_str_idx: u32) -> Result<bool, String> {
            self.ztyp_events
                .borrow_mut()
                .push(format!("pin:0x{ztyp_str_idx:X}"));
            Ok(true)
        }

        fn load_dlc_ityp_request(&self, full_engine_path: &str) -> Result<(), String> {
            self.ztyp_events
                .borrow_mut()
                .push(format!("ityp:{full_engine_path}"));
            let stem = full_engine_path
                .rsplit('/')
                .next()
                .unwrap()
                .trim_end_matches(".ztyp");
            let is_veh = stem.contains("car");
            let key = rage9_model_key_u64(stem);
            if *self.async_delay_ticks.borrow() > 0 {
                if is_veh && *self.async_delay_ticks.borrow() == 2 {
                    // Simulate 0xD25FFB01 vehicle .ztyp that ONLY registers via MapTypesStore bridge!
                    let slot_idx = self
                        .registered_by_path
                        .borrow()
                        .get(full_engine_path)
                        .copied()
                        .unwrap_or_else(|| *self.next_idx.borrow() - 1);
                    self.vehicle_ztyp_slots.borrow_mut().insert(slot_idx, (key, false));
                } else {
                    self.delayed_archetypes.borrow_mut().push((key, 0x2001, is_veh));
                }
            } else {
                if is_veh {
                    *self.vehicle_count.borrow_mut() += 1;
                }
                self.archetypes.borrow_mut().insert(key, 0x2000);
            }
            Ok(())
        }

        fn try_mount_vehicle_ztyp_slot(
            &self,
            ztyp_str_idx: u32,
        ) -> Result<VehicleZtypMountState, String> {
            let slot = self.vehicle_ztyp_slots.borrow().get(&ztyp_str_idx).copied();
            match slot {
                None => Ok(VehicleZtypMountState::NotVehicleZtyp),
                Some((_, false)) => Ok(VehicleZtypMountState::Pending),
                Some((key, true)) => {
                    *self.vehicle_count.borrow_mut() += 1;
                    self.archetypes.borrow_mut().insert(key, 0x3000);
                    Ok(VehicleZtypMountState::MountedVehicle)
                }
            }
        }

        fn debug_model_flags(&self, _fw_model_id: u32) -> Option<(u8, u8)> {
            Some((0x02, 0x01))
        }

        fn mount_extra_content_folder(&self, folder_prefix: &str) -> Result<bool, String> {
            self.dlc_folders.borrow_mut().push(folder_prefix.to_owned());
            Ok(true)
        }

        fn register_ttpf_pool(&self, engine_path_no_ext: &str) -> Result<i32, String> {
            assert!(!engine_path_no_ext.ends_with(".ttpf"));
            self.registered_ttpfs
                .borrow_mut()
                .push(engine_path_no_ext.to_owned());
            let mut p = self.next_pool.borrow_mut();
            let out = *p;
            *p += 1;
            Ok(out)
        }

        fn lookup_model_info(&self, model_key: u64) -> Option<u32> {
            self.archetypes.borrow().get(&model_key).copied()
        }

        fn count_vehicle_archetypes(&self) -> Option<usize> {
            Some(*self.vehicle_count.borrow())
        }

        fn have_assets_loaded(&self, fw_model_id: u32) -> bool {
            self.loaded_models.borrow().contains(&fw_model_id)
        }

        fn request_model(&self, fw_model_id: u32) -> Result<(), String> {
            self.requested_models.borrow_mut().insert(fw_model_id);
            // Simulate model streaming in on the next tick.
            self.loaded_models.borrow_mut().insert(fw_model_id);
            Ok(())
        }

        fn spawn_object(&self, _fw_model_id: u32, _pos: [f32; 3], _heading: f32) -> Result<u32, String> {
            Ok(0x0010_0042)
        }

        fn spawn_vehicle_local(
            &self,
            _fw_model_id: u32,
            _pos: [f32; 3],
            _heading: f32,
        ) -> Result<u32, String> {
            Ok(0x0020_0099)
        }
    }

    fn full_sigs() -> StreamExtSignatures {
        StreamExtSignatures {
            str_register_individual_file: Some(0x1111),
            ttpf_register_pool: Some(0x2222),
            data_file_load: Some(0x2888),
            model_info_from_hash: Some(0x3333),
            g_archetype_registry: Some(0x4444),
            archetype_from_index: Some(0x4888),
            archetype_queue_register: Some(0x5555),
            extra_content_add_content: Some(0x6666),
            extra_content_mount_all: Some(0x6888),
            g_extra_content_manager: Some(0x7777),
            object_creation_params_ctor: Some(0x8888),
            object_factory_create: Some(0x9999),
            object_init_phys: Some(0x9A01),
            object_create_drawable: Some(0x9A02),
            game_world_add_exterior: Some(0x9A03),
            entity_portal_rescan: Some(0x9A04),
            have_assets_loaded: Some(0xAAAA),
            request_model: Some(0xBBBB),
            model_request_generic: Some(0xCCCC),
            g_map_types_store: Some(0xDDDD),
            vehicle_model_info_factory_create: Some(0xEEEE),
            g_ttpf_pool_count: Some(0xF111),
            g_ttpf_pools: Some(0xF222),
            g_ttpf_hash_valid: Some(0xF333),
            str_request_pin: Some(0xF444),
            g_veh_meta_table: Some(0xF555),
            g_veh_meta_base: Some(0xF666),
        }
    }

    #[test]
    fn ttpf_suffix_strip_and_pool_cap() {
        assert_eq!(
            normalize_ttpf_engine_path("amres_cars:/am_proofcar.TTPF").unwrap(),
            "amres_cars:/am_proofcar"
        );
        assert!(normalize_ttpf_engine_path("relative/no_device.ttpf").is_err());

        let sigs = full_sigs();
        let backend = MockStreamBackend::default();
        let mut ext = V4CustomStreamExt::new();
        for i in 0..MAX_CUSTOM_TTPF_POOLS {
            let slot = ext
                .register_ttpf(&sigs, &backend, &format!("amres_p:/pool_{i}.ttpf"))
                .unwrap();
            assert_eq!(slot, 57 + i as i32);
        }
        assert_eq!(
            ext.register_ttpf(&sigs, &backend, "amres_p:/pool_0.ttpf").unwrap(),
            57
        );
        assert!(ext
            .register_ttpf(&sigs, &backend, "amres_p:/pool_overflow.ttpf")
            .is_err());
    }

    #[test]
    fn p1proof_r4proof_and_auto_stream_resource() {
        let sigs = full_sigs();
        let backend = MockStreamBackend::default();
        let mut ext = V4CustomStreamExt::new();

        let p1 = ext.run_p1_proof(&sigs, &backend, "amproof:/", "am_proofprop");
        assert!(p1.iter().any(|l| l.contains("P1 ZDR amproof:/am_proofprop.zdr") && l.contains("ok=true")));
        assert!(p1.iter().any(|l| l.contains("P1 ZTYP amproof:/am_proofprop.ztyp") && l.contains("dlc_ityp_request=true")));
        assert!(p1.iter().any(|l| l.contains("P1 ARCHETYPE lookup=FOUND")));

        let r4 = ext.run_r4_proof(&sigs, &backend, "amproof:/", "am_proofcar", true, &["_hi"]);
        assert!(r4.iter().any(|l| l.contains("R4 TTPF amproof:/am_proofcar.ttpf") && l.contains("ok=true")));
        assert!(r4.iter().any(|l| l.contains("R4 ZFT_LOD amproof:/am_proofcar_hi.zft") && l.contains("ok=true")));
        assert!(r4.iter().any(|l| l.contains("R4 CENSUS before=327")));
        assert!(r4.iter().any(|l| l.contains("R4 CENSUS after=328 grew=true")));
        assert!(r4.iter().any(|l| l.contains("FOUND") && l.contains("/veh am_proofcar")));

        let rep = ext.apply_resource_v4_assets(
            &sigs,
            &backend,
            "amres_v4car:/",
            &[
                "am_v4car.ttpf".to_owned(),
                "am_v4car.zft".to_owned(),
                "am_v4car.ztyp".to_owned(),
            ],
            true,
        );
        assert_eq!(rep.ttpf_registered.len(), 1);
        assert_eq!(rep.ztyp_ityp_requested, vec!["am_v4car.ztyp"]);
        assert!(rep.dlc_folder_mounted);
        assert!(rep.failed.is_empty());
    }

    #[test]
    fn async_poll_and_p1spawn_r4spawn_flow() {
        let sigs = full_sigs();
        let backend = MockStreamBackend::default();
        *backend.async_delay_ticks.borrow_mut() = 1;
        let mut ext = V4CustomStreamExt::new();

        let p1 = ext.run_p1_proof(&sigs, &backend, "amproof:/", "am_proofprop");
        assert!(p1.iter().any(|l| l.contains("lookup=PENDING")));
        assert!(ext.has_pending());

        // Tick 1: still streaming.
        let tick1 = ext.poll_pending(&sigs, &backend);
        assert!(tick1.is_empty());

        // Archetype finishes streaming; tick 2 logs FOUND.
        backend.flush_delayed();
        let tick2 = ext.poll_pending(&sigs, &backend);
        assert!(tick2.iter().any(|l| l.contains("P1 ARCHETYPE(async tick=2)") && l.contains("FOUND")));

        // Queue p1spawn -> tick 1 requests model, tick 2 spawns object.
        let pos = spawn_pos_in_front([10.0, 20.0, 30.0], 0.0, 4.0, 0.25);
        assert!((pos[0] - 10.0).abs() < 1e-4 && (pos[1] - 24.0).abs() < 1e-4);
        let q = ext.queue_spawn(PendingSpawnKind::PropObject, "am_proofprop", pos, 0.0);
        assert!(q.contains("P1SPAWN QUEUED"));
        assert!(ext.poll_pending(&sigs, &backend).is_empty());
        let spawned = ext.poll_pending(&sigs, &backend);
        assert!(spawned.iter().any(|l| l.contains("P1SPAWN OK") && l.contains("0x00100042")));
    }

    #[test]
    fn missing_signatures_fail_safely() {
        let sigs = StreamExtSignatures::default();
        let backend = MockStreamBackend::default();
        let mut ext = V4CustomStreamExt::new();
        assert!(ext.register_ttpf(&sigs, &backend, "amproof:/x.ttpf").is_err());
        assert!(ext.register_ztyp(&sigs, &backend, "amproof:/x.ztyp").is_err());
        let p1 = ext.run_p1_proof(&sigs, &backend, "amproof:/", "am_proofprop.zdr");
        assert!(p1.iter().any(|l| l.contains("P1PROOF ABORTED")));
    }

    #[test]
    fn loose_file_dedup_never_calls_engine_twice() {
        let sigs = full_sigs();
        let backend = MockStreamBackend::default();
        let mut ext = V4CustomStreamExt::new();

        let idx1 = ext
            .register_loose_file(&sigs, &backend, "amproof:/am_proofprop.zdr")
            .unwrap();
        // Same base filename under a different mount prefix or mixed case must reuse idx1.
        let idx2 = ext
            .register_loose_file(&sigs, &backend, "amres_step1:/AM_PROOFPROP.ZDR")
            .unwrap();
        assert_eq!(idx1, idx2);
        assert_eq!(backend.registered_loose_calls.borrow().len(), 1);
    }

    #[test]
    fn vehicle_ztyp_async_map_types_store_mount_grows_census() {
        let sigs = full_sigs();
        let backend = MockStreamBackend::default();
        *backend.async_delay_ticks.borrow_mut() = 2; // requires MapTypesStore vehicle mount
        let mut ext = V4CustomStreamExt::new();

        let r4 = ext.run_r4_proof(&sigs, &backend, "amproof:/", "am_proofcar", true, &[]);
        assert!(r4.iter().any(|l| l.contains("vehicle_bridge=true")));
        assert!(r4.iter().any(|l| l.contains("PENDING")));
        assert!(ext.has_pending());

        // Tick 1: MapTypesStore slot contents still null -> still pending.
        let t1 = ext.poll_pending(&sigs, &backend);
        assert!(t1.is_empty());

        // DLC_ITYP_REQUEST finishes streaming -> mark slot ready; Tick 2 mounts 0xD25FFB01
        // and immediately resolves census 327 -> 328 + ARCHETYPE FOUND in the same tick!
        let ztyp_idx = *ext.ztyp_files.get("amproof:/am_proofcar.ztyp").unwrap();
        backend.mark_vehicle_ztyp_streamed(ztyp_idx);
        let t2 = ext.poll_pending(&sigs, &backend);
        assert!(t2.iter().any(|l| l.contains("VEHICLE_ZTYP_MOUNTED")));
        assert!(t2.iter().any(|l| l.contains("before=327 after=328 grew=true")));
        assert!(t2.iter().any(|l| l.contains("R4 ARCHETYPE(async tick=2)") && l.contains("FOUND")));
        assert!(!ext.has_pending());
    }

    #[test]
    fn ttpf_overlay_tombstoner_preserves_order_and_bucket() {
        let mut stock = vec![
            0x0400_0000_0000_0010u64,
            0x0400_0000_0000_0020u64,
            0x0400_0000_0000_0021u64, // adjacent to 0x20 -> tests alt (-1) fallback!
            0x0800_0000_1234_5679u64,
        ];
        let custom = vec![0x0400_0000_0000_0020u64, 0x0800_0000_1234_5679u64, 0x9999u64];
        let count = tombstone_matching_ttpf_keys(&mut stock, &custom);
        assert_eq!(count, 2);
        // 0x20 couldn't become 0x21 (collision with next element), so it became 0x1F (same bucket, sorted!).
        assert_eq!(stock[1], 0x0400_0000_0000_001Fu64);
        assert_eq!(stock[3], 0x0800_0000_1234_5678u64);
        // Strictly ascending order and top 10-bit buckets preserved.
        assert!(stock.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(stock[1] >> 54, 0x0400_0000_0000_0020u64 >> 54);
        assert_eq!(stock[3] >> 54, 0x0800_0000_1234_5679u64 >> 54);
        // Searching for the original stock keys now misses so custom pool wins!
        assert!(stock.binary_search(&0x0400_0000_0000_0020u64).is_err());
        assert!(stock.binary_search(&0x0800_0000_1234_5679u64).is_err());
    }

    #[test]
    fn ztyp_dlc_ityp_precedes_pin_and_serializes_fifo() {
        let sigs = full_sigs();
        let backend = MockStreamBackend::default();
        *backend.async_delay_ticks.borrow_mut() = 2; // async MapTypesStore slots
        let mut ext = V4CustomStreamExt::new();

        // Queue 3 vehicle .ztyp files in the same boot tick: ONLY the 1st dispatches now!
        let (idx1, req1) = ext
            .load_ztyp_archetypes(&sigs, &backend, "amres_r4_car:/am_proofcar.ztyp")
            .unwrap();
        let (idx2, req2) = ext
            .load_ztyp_archetypes(&sigs, &backend, "amres_r5_gltf_car:/am_v4car.ztyp")
            .unwrap();
        let (idx3, req3) = ext
            .load_ztyp_archetypes(&sigs, &backend, "amres_r6_car:/am_car3.ztyp")
            .unwrap();
        assert!(req1 && req2 && req3);

        // Verify DLC_ITYP_REQUEST strictly precedes pin_ztyp_request and ONLY idx1 dispatched!
        assert_eq!(
            backend.ztyp_events.borrow().clone(),
            vec![
                "ityp:amres_r4_car:/am_proofcar.ztyp".to_owned(),
                format!("pin:0x{idx1:X}"),
            ]
        );

        // Tick 1: idx1 still pending -> idx2 must NOT dispatch yet.
        assert!(ext.poll_pending(&sigs, &backend).is_empty());
        assert_eq!(backend.ztyp_events.borrow().len(), 2);

        // idx1 finishes streaming -> Tick 2 mounts idx1 and immediately dispatches idx2 ONLY!
        backend.mark_vehicle_ztyp_streamed(idx1);
        let t2 = ext.poll_pending(&sigs, &backend);
        assert!(t2.iter().any(|l| l.contains("VEHICLE_ZTYP_MOUNTED") && l.contains("am_proofcar")));
        assert_eq!(
            backend.ztyp_events.borrow().clone(),
            vec![
                "ityp:amres_r4_car:/am_proofcar.ztyp".to_owned(),
                format!("pin:0x{idx1:X}"),
                "ityp:amres_r5_gltf_car:/am_v4car.ztyp".to_owned(),
                format!("pin:0x{idx2:X}"),
            ]
        );

        // idx2 finishes -> Tick 3 mounts idx2 and dispatches idx3.
        backend.mark_vehicle_ztyp_streamed(idx2);
        let t3 = ext.poll_pending(&sigs, &backend);
        assert!(t3.iter().any(|l| l.contains("VEHICLE_ZTYP_MOUNTED") && l.contains("am_v4car")));
        assert_eq!(backend.ztyp_events.borrow().len(), 6);
        assert_eq!(
            backend.ztyp_events.borrow()[4..],
            [
                "ityp:amres_r6_car:/am_car3.ztyp".to_owned(),
                format!("pin:0x{idx3:X}"),
            ]
        );

        // idx3 finishes -> queue empty, all 3 mounted!
        backend.mark_vehicle_ztyp_streamed(idx3);
        let t4 = ext.poll_pending(&sigs, &backend);
        assert!(t4.iter().any(|l| l.contains("VEHICLE_ZTYP_MOUNTED") && l.contains("am_car3")));
        assert!(!ext.has_pending());
    }
}
