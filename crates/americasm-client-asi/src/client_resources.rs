//! Client-side LMP2-Authenticated BLAKE3 Resource Sync, PSO-safe `americasm-vfs` Mounting,
//! and Sandboxed Lua 5.4 Script Execution for standalone `americasm.asi`.
//!
//! - Consumes resource file hashes strictly from encrypted LMP2 `ResourceManifest` packets
//!   (`ClientTransport::authenticated_manifests()`), never trusting unauthenticated HTTP `/manifest`.
//! - Downloads asset bytes (`/asset/<blake3>`) on a non-blocking background thread so game FPS
//!   never stalls, verifying every payload against LMP2-authenticated `(blake3, size)`.
//! - Stores verified assets exclusively inside `<data-mp>\resource-cache\<blake3>`.
//! - Runs client & shared Lua 5.4 scripts inside `LuaScriptRuntime` with a strict `< 0.5 ms` tick
//!   watchdog (`warn_budget_us = 250`, `hard_budget_us = 480`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::{BagTarget, BagValue, PlayerId, ServerProfile, ShopZone, StateBagStore};
use americasm_resources::{
    FileKind, IndexedFile, NuiManifest, ResourceBundle, ResourceManifest, ResourceMeta,
    ScriptsManifest, StreamManifest, parse_resource_toml, validate_relative_path,
};
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::{DEFAULT_MEMORY_LIMIT_BYTES, LuaSandboxConfig};
use americasm_scripting::{
    InMemoryHostApi, OutboundEvent, ScriptEvent, ScriptRuntime, ScriptSide, ScriptValue,
    decode_script_args, encode_script_args,
};
use americasm_vfs::{MountTable, ResourceCacheStore, vfs_budget_bytes};

pub const EVENT_RESOURCE_HOT_RELOAD: &str = "cta:resource_hot_reload";
pub const MAX_TOAST_TEXT_CHARS: usize = 180;
pub const MAX_HELP_TEXT_CHARS: usize = 160;

const NATIVE_EV_NOTIFY: &str = "__cta_native:notify";
const NATIVE_EV_HELP_TEXT: &str = "__cta_native:help_text";

const CLIENT_NATIVES_PRELUDE_LUA: &str = r#"
local __cta_orig_get_player_coords = GetPlayerCoords

function GetPlayerCoords(playerId)
    if playerId == nil then
        local x = GlobalState.__cta_lp_x
        if x == nil then return nil end
        return x, GlobalState.__cta_lp_y or 0.0, GlobalState.__cta_lp_z or 0.0
    end
    if __cta_orig_get_player_coords then
        return __cta_orig_get_player_coords(playerId)
    end
    return nil
end

function GetPlayerHeading()
    return GlobalState.__cta_lp_heading or 0.0
end

function GetPlayerHealth()
    return GlobalState.__cta_lp_health or 200.0
end

function IsPlayerInVehicle()
    return GlobalState.__cta_lp_in_veh == true
end

function GetCurrentShopZone()
    local id = GlobalState.__cta_lp_shop_id
    if id == nil then return nil end
    return {
        id = id,
        name = GlobalState.__cta_lp_shop_name or "",
        kind = GlobalState.__cta_lp_shop_kind or "clothing",
        x = GlobalState.__cta_lp_shop_x or 0.0,
        y = GlobalState.__cta_lp_shop_y or 0.0,
        z = GlobalState.__cta_lp_shop_z or 0.0,
        radius = GlobalState.__cta_lp_shop_radius or 0.0,
    }
end

function AddBlipForCoord(x, y, z, label)
    return nil
end

function RemoveBlip(id)
    return false
end

function ShowNotification(text)
    if text == nil then return end
    TriggerEvent("__cta_native:notify", tostring(text))
end

function ShowHelpText(text)
    if text == nil then return end
    TriggerEvent("__cta_native:help_text", tostring(text))
end
"#;

#[derive(Clone, Debug)]
pub struct LocalPlayerNativeState {
    pub pos: [f32; 3],
    pub heading_deg: f32,
    pub health: f32,
    pub in_vehicle: bool,
    pub current_shop: Option<ShopZone>,
}

impl Default for LocalPlayerNativeState {
    fn default() -> Self {
        Self {
            pos: [0.0; 3],
            heading_deg: 0.0,
            health: 200.0,
            in_vehicle: false,
            current_shop: None,
        }
    }
}

pub type AuthenticatedManifestMap = BTreeMap<String, BTreeMap<String, ([u8; 32], u64)>>;

const MAX_ASSET_BYTES: usize = 64 * 1024 * 1024;
const MAX_SYNC_RESOURCES: usize = 64;
const MAX_FILES_PER_RESOURCE: usize = 512;
const MAX_TOTAL_SYNC_BYTES: u64 = 256 * 1024 * 1024;
const CLIENT_LUA_TICK_INTERVAL: Duration = Duration::from_millis(50);
const CLIENT_LUA_HARD_BUDGET_US: u64 = 480;
const CLIENT_LUA_WARN_BUDGET_US: u64 = 250;

pub fn verify_authenticated_asset_bytes(
    auth_manifests: &AuthenticatedManifestMap,
    resource: &str,
    path: &str,
    bytes: &[u8],
) -> bool {
    let Some((expected_hash, expected_size)) = auth_manifests
        .get(resource)
        .and_then(|files| files.get(path))
    else {
        return false;
    };
    if bytes.len() as u64 != *expected_size {
        return false;
    }
    blake3::hash(bytes) == blake3::Hash::from_bytes(*expected_hash)
}

pub fn infer_file_kind_from_path(rel_path: &str) -> FileKind {
    let lower = rel_path.to_ascii_lowercase();
    if lower.starts_with("shared/") || lower.ends_with(".shared.lua") {
        FileKind::SharedScript
    } else if lower.starts_with("stream/") {
        FileKind::StreamAsset
    } else if lower.starts_with("ui/")
        || lower.starts_with("nui/")
        || lower.ends_with(".html")
        || lower.ends_with(".css")
        || lower.ends_with(".js")
        || lower.ends_with(".svg")
        || lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".webp")
        || lower.ends_with(".woff2")
    {
        FileKind::NuiFile
    } else if lower.ends_with(".lua") {
        FileKind::ClientScript
    } else {
        FileKind::StreamAsset
    }
}

fn is_symlink_or_reparse_point(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

struct SyncJob {
    asset_addr: SocketAddr,
    cache_dir: PathBuf,
    profile: ServerProfile,
    generation: u64,
    auth_manifests: AuthenticatedManifestMap,
}

struct SyncBatchResult {
    generation: u64,
    verified_auth: AuthenticatedManifestMap,
    bundles: Vec<ResourceBundle>,
    downloaded_files: usize,
    cached_hits: usize,
    errors: Vec<String>,
}

#[derive(Default, Debug)]
pub struct ClientScriptFlush {
    pub server_events: Vec<(String, Vec<u8>)>,
    pub state_bag_writes: Vec<(BagTarget, String, BagValue, bool)>,
    pub logs: Vec<(String, String)>,
    pub notifications: Vec<String>,
    pub help_text: Option<String>,
}

pub struct ClientResourceManager {
    runtime: LuaScriptRuntime,
    host: InMemoryHostApi,
    vfs: MountTable,
    active_bundles: BTreeMap<String, ResourceBundle>,
    last_auth_manifest: AuthenticatedManifestMap,
    asset_http_addr: Option<SocketAddr>,
    cache_dir: PathBuf,
    profile: ServerProfile,
    generation: u64,
    sync_job_tx: Option<Sender<SyncJob>>,
    sync_rx: Option<Receiver<SyncBatchResult>>,
    syncing: bool,
    last_lua_tick: Option<Instant>,
    downloaded_count: usize,
    cached_hit_count: usize,
    pending_notifications: Vec<String>,
    pending_help_text: Option<String>,
    prelude_path: Option<PathBuf>,
}

impl Default for ClientResourceManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientResourceManager {
    pub fn new() -> Self {
        let sandbox = LuaSandboxConfig {
            memory_limit_bytes: DEFAULT_MEMORY_LIMIT_BYTES,
            warn_budget_us: CLIENT_LUA_WARN_BUDGET_US,
            hard_budget_us: CLIENT_LUA_HARD_BUDGET_US,
            gc_step_kb: 8,
        };
        Self {
            runtime: LuaScriptRuntime::new(ScriptSide::Client, sandbox),
            host: InMemoryHostApi::new(),
            vfs: MountTable::new(),
            active_bundles: BTreeMap::new(),
            last_auth_manifest: BTreeMap::new(),
            asset_http_addr: None,
            cache_dir: PathBuf::new(),
            profile: ServerProfile::default(),
            generation: 0,
            sync_job_tx: None,
            sync_rx: None,
            syncing: false,
            last_lua_tick: None,
            downloaded_count: 0,
            cached_hit_count: 0,
            pending_notifications: Vec::new(),
            pending_help_text: None,
            prelude_path: None,
        }
    }

    pub fn loaded_count(&self) -> usize {
        self.active_bundles.len()
    }

    pub fn loaded_resources(&self) -> Vec<String> {
        self.runtime.loaded_resources()
    }

    pub fn start_connect_sync(
        &mut self,
        server_udp_addr: SocketAddr,
        cache_dir: PathBuf,
        profile: ServerProfile,
    ) {
        self.unload_all();
        let asset_addr = resolve_asset_http_addr(server_udp_addr);
        self.asset_http_addr = Some(asset_addr);
        self.cache_dir = cache_dir;
        self.profile = profile;
        self.last_auth_manifest.clear();
        self.generation = self.generation.wrapping_add(1);
        crate::diag_log::log("resource_sync_arm", &format!("asset_http={asset_addr}"));
    }

    pub fn sync_from_authenticated_manifests(&mut self, auth_manifests: &AuthenticatedManifestMap) {
        if auth_manifests.is_empty() || self.cache_dir.as_os_str().is_empty() {
            return;
        }
        let Some(asset_addr) = self.asset_http_addr else {
            return;
        };
        if auth_manifests == &self.last_auth_manifest {
            return;
        }
        self.last_auth_manifest = auth_manifests.clone();
        self.generation = self.generation.wrapping_add(1);
        let job = SyncJob {
            asset_addr,
            cache_dir: self.cache_dir.clone(),
            profile: self.profile,
            generation: self.generation,
            auth_manifests: auth_manifests.clone(),
        };
        if let Some(tx) = self.ensure_sync_worker()
            && tx.send(job).is_ok()
        {
            self.syncing = true;
            crate::diag_log::log(
                "resource_sync_start",
                &format!("resources={} asset_http={asset_addr}", auth_manifests.len()),
            );
            return;
        }
        self.sync_job_tx = None;
        self.sync_rx = None;
        self.syncing = false;
    }

    fn ensure_sync_worker(&mut self) -> Option<&Sender<SyncJob>> {
        if self.sync_job_tx.is_some() && self.sync_rx.is_some() {
            return self.sync_job_tx.as_ref();
        }
        let (job_tx, job_rx): (Sender<SyncJob>, Receiver<SyncJob>) = mpsc::channel();
        let (res_tx, res_rx): (Sender<SyncBatchResult>, Receiver<SyncBatchResult>) =
            mpsc::channel();
        let spawned = thread::Builder::new()
            .name("asi-resource-sync".to_owned())
            .spawn(move || {
                while let Ok(mut job) = job_rx.recv() {
                    while let Ok(newer) = job_rx.try_recv() {
                        job = newer;
                    }
                    let res = run_sync_job(
                        job.asset_addr,
                        job.cache_dir,
                        job.profile,
                        job.generation,
                        job.auth_manifests,
                    );
                    if res_tx.send(res).is_err() {
                        break;
                    }
                }
            });
        if spawned.is_ok() {
            self.sync_job_tx = Some(job_tx);
            self.sync_rx = Some(res_rx);
            self.sync_job_tx.as_ref()
        } else {
            None
        }
    }

    pub fn unload_all(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.syncing = false;
        let names: Vec<String> = self.active_bundles.keys().cloned().collect();
        for name in names {
            let _ = self.runtime.dispatch_event(
                &ScriptEvent {
                    name: "onClientResourceStop".to_owned(),
                    source: None,
                    args: vec![ScriptValue::Str(name.clone())],
                },
                &self.host,
            );
            let _ = self.runtime.unload_resource(&name);
            self.host.clear_resource_registrations(&name);
            self.vfs.unmount_resource(&name);
        }
        self.active_bundles.clear();
        self.last_auth_manifest.clear();
        self.last_lua_tick = None;
    }

    pub fn poll_and_tick(
        &mut self,
        now: Instant,
        players: BTreeMap<PlayerId, [f32; 3]>,
        state_bags: &StateBagStore,
        shop_zones: &[ShopZone],
        local_native: Option<&LocalPlayerNativeState>,
    ) -> ClientScriptFlush {
        let mut completed: Option<SyncBatchResult> = None;
        let mut disconnected = false;
        if let Some(rx) = &self.sync_rx {
            loop {
                match rx.try_recv() {
                    Ok(batch) => {
                        if batch.generation == self.generation {
                            completed = Some(batch);
                            self.syncing = false;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            self.sync_job_tx = None;
            self.sync_rx = None;
            self.syncing = false;
        }
        if let Some(batch) = completed {
            self.apply_sync_batch(batch);
        }

        if self.active_bundles.is_empty() {
            if self.pending_notifications.is_empty() && self.pending_help_text.is_none() {
                return ClientScriptFlush::default();
            }
            return self.drain_flush();
        }

        let should_tick = self
            .last_lua_tick
            .is_none_or(|last| now.duration_since(last) >= CLIENT_LUA_TICK_INTERVAL);
        if !should_tick {
            if self.pending_notifications.is_empty() && self.pending_help_text.is_none() {
                return ClientScriptFlush::default();
            }
            return self.drain_flush();
        }
        let dt_ms = self
            .last_lua_tick
            .map(|last| now.duration_since(last).as_millis().min(250) as u32)
            .unwrap_or(50);
        self.last_lua_tick = Some(now);

        self.sync_host_snapshot(players, state_bags, shop_zones, local_native);
        let _ = self.runtime.tick(dt_ms, &self.host);
        self.drain_flush()
    }

    pub fn dispatch_server_net_event(
        &mut self,
        sender_id: PlayerId,
        name: &str,
        payload: &[u8],
    ) -> ClientScriptFlush {
        if self.active_bundles.is_empty() {
            return ClientScriptFlush::default();
        }
        let args = match decode_script_args(payload) {
            Ok(decoded) => decoded,
            Err(_) => {
                if payload.is_empty() {
                    Vec::new()
                } else if let Ok(s) = std::str::from_utf8(payload) {
                    vec![ScriptValue::Str(s.to_owned())]
                } else {
                    vec![ScriptValue::Bytes(payload.to_vec())]
                }
            }
        };
        let _ = self.runtime.dispatch_event(
            &ScriptEvent {
                name: name.to_owned(),
                source: Some(sender_id),
                args,
            },
            &self.host,
        );
        self.drain_flush()
    }

    pub fn dispatch_chat_command(
        &mut self,
        local_player: PlayerId,
        cmd: &str,
        args: &[String],
        raw: &str,
    ) -> (bool, ClientScriptFlush) {
        if self.active_bundles.is_empty() {
            return (false, ClientScriptFlush::default());
        }
        match self
            .runtime
            .dispatch_command(local_player, cmd, args, raw, &self.host)
        {
            Ok(handled) => (handled, self.drain_flush()),
            Err(_) => (true, self.drain_flush()),
        }
    }

    fn apply_sync_batch(&mut self, batch: SyncBatchResult) {
        self.downloaded_count = self.downloaded_count.saturating_add(batch.downloaded_files);
        self.cached_hit_count = self.cached_hit_count.saturating_add(batch.cached_hits);
        for err in &batch.errors {
            crate::diag_log::log("resource_sync_warn", err);
        }
        let mut loaded_names = Vec::new();
        for bundle in batch.bundles {
            let name = bundle.name().to_owned();
            let valid = {
                let expected_auth = if self.last_auth_manifest.is_empty() {
                    &batch.verified_auth
                } else {
                    &self.last_auth_manifest
                };
                bundle.files.iter().all(|(rel, idx)| {
                    expected_auth
                        .get(&name)
                        .and_then(|files| files.get(rel))
                        .is_some_and(|&(exp_hash, exp_size)| {
                            exp_size == idx.size_bytes
                                && blake3::Hash::from_bytes(exp_hash).to_hex().as_str()
                                    == idx.blake3_hex
                        })
                })
            };
            if !valid {
                continue;
            }
            if self.load_verified_bundle(bundle).is_ok() {
                loaded_names.push(name);
            }
        }
        crate::diag_log::log(
            "resource_sync_ready",
            &format!(
                "loaded={} downloaded={} cached={} names=[{}]",
                self.active_bundles.len(),
                batch.downloaded_files,
                batch.cached_hits,
                loaded_names.join(",")
            ),
        );
    }

    fn load_verified_bundle(&mut self, bundle: ResourceBundle) -> Result<(), String> {
        let name = bundle.name().to_owned();
        if self.active_bundles.contains_key(&name) {
            let _ = self.runtime.unload_resource(&name);
            self.host.clear_resource_registrations(&name);
            self.vfs.unmount_resource(&name);
        }
        for file in bundle.files.values() {
            if file.kind == FileKind::StreamAsset {
                let _ = if !self.cache_dir.as_os_str().is_empty() {
                    self.vfs.mount_file_in_root(
                        &name,
                        &file.rel_path,
                        &file.blake3_hex,
                        file.size_bytes,
                        file.disk_path.clone(),
                        &self.cache_dir,
                    )
                } else {
                    self.vfs.mount_file(
                        &name,
                        &file.rel_path,
                        &file.blake3_hex,
                        file.size_bytes,
                        file.disk_path.clone(),
                    )
                };
            }
        }
        let has_scripts = !bundle.manifest.scripts.shared.is_empty()
            || !bundle.manifest.scripts.client.is_empty();
        if has_scripts {
            for file in bundle.files.values() {
                if !matches!(file.kind, FileKind::ClientScript | FileKind::SharedScript) {
                    continue;
                }
                let meta = std::fs::symlink_metadata(&file.disk_path)
                    .map_err(|e| format!("stat failed: {e}"))?;
                if is_symlink_or_reparse_point(&meta) || !meta.is_file() {
                    return Err("symlink rejected".to_owned());
                }
                let bytes =
                    std::fs::read(&file.disk_path).map_err(|e| format!("read failed: {e}"))?;
                let actual = blake3::hash(&bytes).to_hex().to_string();
                if actual != file.blake3_hex || bytes.len() as u64 != file.size_bytes {
                    return Err("hash mismatch".to_owned());
                }
            }
            let instrumented = self.with_client_natives_prelude(&bundle)?;
            self.runtime
                .load_resource(&instrumented, &self.host)
                .map_err(|e| e.to_string())?;
            let _ = self.runtime.dispatch_event(
                &ScriptEvent {
                    name: "onClientResourceStart".to_owned(),
                    source: None,
                    args: vec![ScriptValue::Str(name.clone())],
                },
                &self.host,
            );
            let startup = self.drain_flush();
            self.pending_notifications.extend(startup.notifications);
            if let Some(h) = startup.help_text {
                self.pending_help_text = Some(h);
            }
        }
        self.active_bundles.insert(name, bundle);
        Ok(())
    }

    fn ensure_prelude_file(&mut self) -> Result<PathBuf, String> {
        let expected_hash = blake3::hash(CLIENT_NATIVES_PRELUDE_LUA.as_bytes());
        let expected_hex = expected_hash.to_hex().to_string();
        if let Some(ref p) = self.prelude_path
            && std::fs::read(p)
                .ok()
                .is_some_and(|b| blake3::hash(&b) == expected_hash)
        {
            return Ok(p.clone());
        }
        let base_dir = if !self.cache_dir.as_os_str().is_empty() {
            self.cache_dir.clone()
        } else {
            std::env::temp_dir().join(format!("asi-client-natives-{}", std::process::id()))
        };
        std::fs::create_dir_all(&base_dir).map_err(|e| e.to_string())?;
        let path = base_dir.join(format!("__asi_natives_{}.lua", &expected_hex[..16]));
        if !std::fs::read(&path)
            .ok()
            .is_some_and(|b| blake3::hash(&b) == expected_hash)
        {
            std::fs::write(&path, CLIENT_NATIVES_PRELUDE_LUA.as_bytes())
                .map_err(|e| e.to_string())?;
        }
        self.prelude_path = Some(path.clone());
        Ok(path)
    }

    fn with_client_natives_prelude(
        &mut self,
        bundle: &ResourceBundle,
    ) -> Result<ResourceBundle, String> {
        const PRELUDE_REL: &str = "__asi_client_natives.lua";
        let prelude_disk = self.ensure_prelude_file()?;
        let mut cloned = bundle.clone();
        let blake3_hex = blake3::hash(CLIENT_NATIVES_PRELUDE_LUA.as_bytes())
            .to_hex()
            .to_string();
        cloned.files.insert(
            PRELUDE_REL.to_owned(),
            IndexedFile {
                rel_path: PRELUDE_REL.to_owned(),
                blake3_hex,
                size_bytes: CLIENT_NATIVES_PRELUDE_LUA.len() as u64,
                kind: FileKind::SharedScript,
                disk_path: prelude_disk,
            },
        );
        cloned
            .manifest
            .scripts
            .shared
            .insert(0, PRELUDE_REL.to_owned());
        Ok(cloned)
    }

    fn sync_host_snapshot(
        &self,
        players: BTreeMap<PlayerId, [f32; 3]>,
        state_bags: &StateBagStore,
        shop_zones: &[ShopZone],
        local_native: Option<&LocalPlayerNativeState>,
    ) {
        let player_map: HashMap<PlayerId, [f32; 3]> =
            players.iter().map(|(&id, &p)| (id, p)).collect();
        self.host.set_player_snapshot(players);
        self.host.set_shop_zones(shop_zones.to_vec());
        self.host.sync_state_bags_from(state_bags);

        let mut bag_entries: Vec<(BagTarget, String, BagValue)> = state_bags
            .replicated_snapshot()
            .into_iter()
            .map(|d| (d.target, d.key, d.value))
            .collect();

        if let Some(lp) = local_native {
            bag_entries.push((
                BagTarget::Global,
                "__cta_lp_x".to_owned(),
                BagValue::Float(f64::from(lp.pos[0])),
            ));
            bag_entries.push((
                BagTarget::Global,
                "__cta_lp_y".to_owned(),
                BagValue::Float(f64::from(lp.pos[1])),
            ));
            bag_entries.push((
                BagTarget::Global,
                "__cta_lp_z".to_owned(),
                BagValue::Float(f64::from(lp.pos[2])),
            ));
            bag_entries.push((
                BagTarget::Global,
                "__cta_lp_heading".to_owned(),
                BagValue::Float(f64::from(lp.heading_deg)),
            ));
            bag_entries.push((
                BagTarget::Global,
                "__cta_lp_health".to_owned(),
                BagValue::Float(f64::from(lp.health)),
            ));
            bag_entries.push((
                BagTarget::Global,
                "__cta_lp_in_veh".to_owned(),
                BagValue::Bool(lp.in_vehicle),
            ));
            if let Some(shop) = &lp.current_shop {
                bag_entries.push((
                    BagTarget::Global,
                    "__cta_lp_shop_id".to_owned(),
                    BagValue::Str(shop.id.clone()),
                ));
                bag_entries.push((
                    BagTarget::Global,
                    "__cta_lp_shop_name".to_owned(),
                    BagValue::Str(shop.name.clone()),
                ));
                bag_entries.push((
                    BagTarget::Global,
                    "__cta_lp_shop_kind".to_owned(),
                    BagValue::Str(shop.kind.as_str().to_owned()),
                ));
                bag_entries.push((
                    BagTarget::Global,
                    "__cta_lp_shop_x".to_owned(),
                    BagValue::Float(f64::from(shop.pos[0])),
                ));
                bag_entries.push((
                    BagTarget::Global,
                    "__cta_lp_shop_y".to_owned(),
                    BagValue::Float(f64::from(shop.pos[1])),
                ));
                bag_entries.push((
                    BagTarget::Global,
                    "__cta_lp_shop_z".to_owned(),
                    BagValue::Float(f64::from(shop.pos[2])),
                ));
                bag_entries.push((
                    BagTarget::Global,
                    "__cta_lp_shop_radius".to_owned(),
                    BagValue::Float(f64::from(shop.radius)),
                ));
            } else {
                bag_entries.push((
                    BagTarget::Global,
                    "__cta_lp_shop_id".to_owned(),
                    BagValue::Null,
                ));
            }
        }
        self.runtime.sync_host_cache(player_map, bag_entries);
    }

    fn handle_native_local_event(
        &mut self,
        name: &str,
        args: &[ScriptValue],
        flush: &mut ClientScriptFlush,
    ) -> bool {
        match name {
            NATIVE_EV_NOTIFY => {
                if let Some(ScriptValue::Str(raw)) = args.first() {
                    let clean = sanitize_hud_text(raw, MAX_TOAST_TEXT_CHARS);
                    if !clean.is_empty() {
                        flush.notifications.push(clean);
                    }
                }
                true
            }
            NATIVE_EV_HELP_TEXT => {
                if let Some(ScriptValue::Str(raw)) = args.first() {
                    let clean = sanitize_hud_text(raw, MAX_HELP_TEXT_CHARS);
                    if !clean.is_empty() {
                        flush.help_text = Some(clean);
                    }
                }
                true
            }
            _ => false,
        }
    }

    fn drain_flush(&mut self) -> ClientScriptFlush {
        let mut flush = ClientScriptFlush {
            logs: self.host.drain_logs(),
            notifications: std::mem::take(&mut self.pending_notifications),
            help_text: self.pending_help_text.take(),
            ..Default::default()
        };
        for ev in self.host.drain_outbound_events() {
            match ev {
                OutboundEvent::Server { name, args, .. } => {
                    if let Ok(encoded) = encode_script_args(&args) {
                        flush.server_events.push((name, encoded));
                    }
                }
                OutboundEvent::Local { name, args, .. } => {
                    if !self.handle_native_local_event(&name, &args, &mut flush) {
                        let _ = self.runtime.dispatch_event(
                            &ScriptEvent {
                                name,
                                source: None,
                                args,
                            },
                            &self.host,
                        );
                    }
                }
                OutboundEvent::Client { .. } => {}
            }
        }
        for ev in self.host.drain_outbound_events() {
            match ev {
                OutboundEvent::Server { name, args, .. } => {
                    if let Ok(encoded) = encode_script_args(&args) {
                        flush.server_events.push((name, encoded));
                    }
                }
                OutboundEvent::Local { name, args, .. } => {
                    let _ = self.handle_native_local_event(&name, &args, &mut flush);
                }
                OutboundEvent::Client { .. } => {}
            }
        }
        flush.state_bag_writes = self
            .host
            .drain_dirty_state_bags()
            .into_iter()
            .filter(|(_, key, _, _)| !key.starts_with("__cta_lp_"))
            .collect();
        flush.logs.extend(self.host.drain_logs());
        flush
    }
}

pub fn sanitize_hud_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars));
    let mut count = 0usize;
    let mut prev_space = false;
    for ch in raw.trim().chars() {
        let mapped = match ch {
            '\n' | '\r' | '\t' => ' ',
            c if c.is_control() => continue,
            c => c,
        };
        if mapped == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if count >= max_chars {
            break;
        }
        out.push(mapped);
        count += 1;
    }
    out.trim().to_owned()
}

pub fn resolve_asset_http_addr(server_udp_addr: SocketAddr) -> SocketAddr {
    if let Ok(raw) =
        std::env::var("AMERICASM_ASSET_HTTP").or_else(|_| std::env::var("LARP_MP_ASSET_HTTP"))
        && let Ok(parsed) = raw.trim().parse::<SocketAddr>()
    {
        return parsed;
    }
    SocketAddr::new(
        server_udp_addr.ip(),
        server_udp_addr.port().saturating_add(2),
    )
}

fn run_sync_job(
    asset_addr: SocketAddr,
    cache_dir: PathBuf,
    profile: ServerProfile,
    generation: u64,
    auth_manifests: AuthenticatedManifestMap,
) -> SyncBatchResult {
    let mut result = SyncBatchResult {
        generation,
        verified_auth: auth_manifests.clone(),
        bundles: Vec::new(),
        downloaded_files: 0,
        cached_hits: 0,
        errors: Vec::new(),
    };
    if auth_manifests.is_empty() || auth_manifests.len() > MAX_SYNC_RESOURCES {
        return result;
    }
    let mut cache = match ResourceCacheStore::open(&cache_dir, vfs_budget_bytes(profile)) {
        Ok(c) => c,
        Err(e) => {
            result.errors.push(format!("cache open failed: {e}"));
            return result;
        }
    };
    let mut cumulative_bytes: u64 = 0;

    for (res_name, auth_files) in &auth_manifests {
        if auth_files.len() > MAX_FILES_PER_RESOURCE {
            continue;
        }
        let mut files = BTreeMap::new();
        let mut shared = Vec::new();
        let mut client = Vec::new();
        let mut nui_files = Vec::new();
        let mut stream_assets = Vec::new();
        let mut parsed_toml: Option<ResourceManifest> = None;
        let mut res_ok = true;

        for (raw_path, &(expected_blake3, expected_size)) in auth_files {
            if cumulative_bytes.saturating_add(expected_size) > MAX_TOTAL_SYNC_BYTES {
                res_ok = false;
                break;
            }
            cumulative_bytes = cumulative_bytes.saturating_add(expected_size);
            let Ok(norm_path) = validate_relative_path(raw_path) else {
                res_ok = false;
                continue;
            };
            if expected_size as usize > MAX_ASSET_BYTES {
                res_ok = false;
                continue;
            }
            let expected_hex = blake3::Hash::from_bytes(expected_blake3)
                .to_hex()
                .to_string();
            let is_toml = norm_path.eq_ignore_ascii_case("resource.toml");
            let kind = infer_file_kind_from_path(&norm_path);

            let cached = if cache.contains(&expected_hex) {
                cache.get_path(&expected_hex).ok().and_then(|p| {
                    let bytes = std::fs::read(&p).ok()?;
                    verify_authenticated_asset_bytes(&auth_manifests, res_name, raw_path, &bytes)
                        .then_some((p, bytes))
                })
            } else {
                None
            };

            let (disk_path, verified_bytes) = if let Some((p, bytes)) = cached {
                result.cached_hits += 1;
                (p, bytes)
            } else {
                let url_path = format!("/asset/{expected_hex}");
                match http_get_bounded(asset_addr, &url_path, MAX_ASSET_BYTES) {
                    Ok((200, bytes))
                        if verify_authenticated_asset_bytes(
                            &auth_manifests,
                            res_name,
                            raw_path,
                            &bytes,
                        ) =>
                    {
                        match cache.put_verified(&expected_hex, &bytes) {
                            Ok(p) => {
                                result.downloaded_files += 1;
                                (p, bytes)
                            }
                            Err(e) => {
                                result
                                    .errors
                                    .push(format!("{res_name}: cache write failed: {e}"));
                                res_ok = false;
                                continue;
                            }
                        }
                    }
                    Ok((status, _)) => {
                        result
                            .errors
                            .push(format!("{res_name}: HTTP {status} for {norm_path}"));
                        res_ok = false;
                        continue;
                    }
                    Err(e) => {
                        result
                            .errors
                            .push(format!("{res_name}: download error for {norm_path}: {e}"));
                        res_ok = false;
                        continue;
                    }
                }
            };

            if is_toml {
                if let Ok(text) = std::str::from_utf8(&verified_bytes)
                    && let Ok(parsed) = parse_resource_toml(text)
                {
                    parsed_toml = Some(parsed);
                }
                continue;
            }
            match kind {
                FileKind::SharedScript => shared.push(norm_path.clone()),
                FileKind::ClientScript => client.push(norm_path.clone()),
                FileKind::NuiFile => nui_files.push(norm_path.clone()),
                FileKind::StreamAsset => stream_assets.push(norm_path.clone()),
                FileKind::ServerScript => continue,
            }
            files.insert(
                norm_path.clone(),
                IndexedFile {
                    rel_path: norm_path,
                    blake3_hex: expected_hex,
                    size_bytes: expected_size,
                    kind,
                    disk_path,
                },
            );
        }

        if res_ok {
            let (version, author, dependencies, ordered_shared, ordered_client) =
                if let Some(decl) = parsed_toml {
                    let keep_declared =
                        |decl_list: &[String], fallback: &[String]| -> Vec<String> {
                            let mut out = Vec::new();
                            for p in decl_list {
                                if let Ok(norm) = validate_relative_path(p)
                                    && files.contains_key(&norm)
                                    && !out.contains(&norm)
                                {
                                    out.push(norm);
                                }
                            }
                            for p in fallback {
                                if !out.contains(p) {
                                    out.push(p.clone());
                                }
                            }
                            out
                        };
                    (
                        decl.resource.version,
                        decl.resource.author,
                        decl.resource.dependencies,
                        keep_declared(&decl.scripts.shared, &shared),
                        keep_declared(&decl.scripts.client, &client),
                    )
                } else {
                    (
                        "1.0.0".to_owned(),
                        String::new(),
                        Vec::new(),
                        shared,
                        client,
                    )
                };
            result.bundles.push(ResourceBundle {
                root_dir: cache_dir.clone(),
                manifest: ResourceManifest {
                    resource: ResourceMeta {
                        name: res_name.clone(),
                        version,
                        author,
                        dependencies,
                    },
                    scripts: ScriptsManifest {
                        shared: ordered_shared,
                        server: Vec::new(),
                        client: ordered_client,
                    },
                    nui: NuiManifest {
                        page: None,
                        files: nui_files,
                    },
                    stream: StreamManifest {
                        assets: stream_assets,
                    },
                },
                files,
            });
        }
    }

    if result.bundles.len() > 1 {
        let mut remaining = std::mem::take(&mut result.bundles);
        let mut loaded_names: HashSet<String> = HashSet::new();
        while !remaining.is_empty() {
            let mut progressed = false;
            let mut next_round = Vec::new();
            for b in remaining {
                if b.manifest
                    .resource
                    .dependencies
                    .iter()
                    .all(|d| loaded_names.contains(d))
                {
                    loaded_names.insert(b.name().to_owned());
                    result.bundles.push(b);
                    progressed = true;
                } else {
                    next_round.push(b);
                }
            }
            if !progressed {
                result.bundles.extend(next_round);
                break;
            }
            remaining = next_round;
        }
    }
    result
}

fn http_get_bounded(
    addr: SocketAddr,
    path: &str,
    max_body_bytes: usize,
) -> io::Result<(u16, Vec<u8>)> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let max_total = max_body_bytes.saturating_add(16 * 1024);
    let mut resp = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if resp.len().saturating_add(n) > max_total {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "response too large",
                    ));
                }
                resp.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed HTTP response"))?;
    let header_str = std::str::from_utf8(&resp[..split])
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let status = header_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing HTTP status"))?;
    let body = resp[split + 4..].to_vec();
    if body.len() > max_body_bytes {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "body too large"));
    }
    Ok((status, body))
}
