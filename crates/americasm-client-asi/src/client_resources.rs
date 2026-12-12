//! Client-side LMP2-Authenticated BLAKE3 Resource Sync, PSO-safe `americasm-vfs` Mounting,
//! and Sandboxed Lua 5.4 Script Execution for standalone `americasm.asi`.
//!
//! - Consumes resource file hashes strictly from encrypted LMP2 `ResourceManifest` packets
//!   (`ClientTransport::authenticated_manifests()`), never trusting unauthenticated HTTP `/manifest`.
//! - Downloads asset bytes (`/asset/<blake3>`) on a non-blocking background thread so game FPS
//!   never stalls, verifying every payload against LMP2-authenticated `(blake3, size)`.
//! - Stores verified assets exclusively inside `<data-mp>\resource-cache\<blake3>`.
//! - Feeds live `LocalPlayerSnapshot` directly into `InMemoryHostApi` + `LuaScriptRuntime`
//!   (zero fake Lua prelude shims, real Rust `ScriptBlip` handles, native `__am:rpc:*` RPC,
//!   static `@dep/path` imports, and deterministic `ResourceOwnershipRegistry` teardown).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use americasm_nui::{
    AssetResolver, NuiError, NuiFocusState, NuiManager, VIRTUAL_HOST_PREFIX, VirtualHostMapper,
};
use americasm_proto::{BagTarget, BagValue, PlayerId, ServerProfile, ShopZone, StateBagStore};
use americasm_resources::{
    CapabilitiesManifest, ExportsManifest, FileKind, ImportsManifest, IndexedFile, NuiLayer,
    NuiManifest, ResourceBundle, ResourceManifest, ResourceMeta, ScriptsManifest, StreamManifest,
    parse_resource_toml, validate_relative_path,
};
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::{DEFAULT_MEMORY_LIMIT_BYTES, LuaSandboxConfig};
use americasm_scripting::{
    CONVAR_STATE_BAG_PREFIX, ClientWorldOp, ConVarScope, EVENT_RPC_RESPONSE, InMemoryHostApi,
    KvpBridge, KvpValue, LocalPlayerSnapshot, MAX_CLIENT_KVP_BYTES_PER_RESOURCE,
    MAX_CLIENT_KVP_KEYS_PER_RESOURCE, MAX_NUI_CALLBACKS_PER_TICK, OutboundEvent, OwnedKind,
    OwnedWeapon, ResourceMetrics, ScriptBlip, ScriptError, ScriptEvent, ScriptHostApi,
    ScriptRuntime, ScriptSide, ScriptValue, ScriptWorldMarker, ScriptWorldText, decode_script_args,
    encode_script_args, validate_kvp_key, validate_kvp_prefix, validate_kvp_resource,
    validate_kvp_value,
};
use americasm_vfs::{
    MountTable, ResourceCacheStore, ResourceVramBudgetTracker, StreamingManifest, vfs_budget_bytes,
};

pub const EVENT_RESOURCE_HOT_RELOAD: &str = "cta:resource_hot_reload";
pub const EVENT_RESOURCE_STOPPED: &str = "cta:resource_stopped";
pub const MAX_TOAST_TEXT_CHARS: usize = 180;
pub const MAX_HELP_TEXT_CHARS: usize = 160;

#[derive(Clone, Debug)]
pub struct LocalPlayerNativeState {
    pub pos: [f32; 3],
    pub heading_deg: f32,
    pub health: f32,
    pub in_vehicle: bool,
    pub current_shop: Option<ShopZone>,
    /// What the weapon wheel lists (`GetOwnedWeapons`).
    pub weapons: Vec<OwnedWeapon>,
    /// The item in the hands (0 = empty hands).
    pub held_weapon: u32,
}

impl Default for LocalPlayerNativeState {
    fn default() -> Self {
        Self {
            pos: [0.0; 3],
            heading_deg: 0.0,
            health: 200.0,
            in_vehicle: false,
            current_shop: None,
            weapons: Vec::new(),
            held_weapon: 0,
        }
    }
}

pub type AuthenticatedManifestMap = BTreeMap<String, BTreeMap<String, ([u8; 32], u64)>>;

const MAX_ASSET_BYTES: usize = 64 * 1024 * 1024;
/// Same limits as the transport's manifest table (`americasm-proto` client.rs
/// `MAX_MANIFEST_RESOURCES` / `MAX_MANIFEST_FILES_PER_RESOURCE`); `MAX_TOTAL_SYNC_BYTES` still
/// bounds the work per job.
const MAX_SYNC_RESOURCES: usize = 128;
const MAX_FILES_PER_RESOURCE: usize = 1024;
const MAX_TOTAL_SYNC_BYTES: u64 = 256 * 1024 * 1024;
const CLIENT_LUA_TICK_INTERVAL: Duration = Duration::from_millis(50);
const CLIENT_LUA_HARD_BUDGET_US: u64 = 480;
const CLIENT_LUA_WARN_BUDGET_US: u64 = 250;

// ---------------------------------------------------------------------------
// Live download progress (for the loading screen)
// ---------------------------------------------------------------------------

/// What the running download batch is doing, so a long download shows movement on the loading
/// screen instead of a frozen bar. Written by the resource-sync thread at each file and read by
/// the game thread through [`live_sync_progress`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SyncLiveProgress {
    /// Files and bytes in the batch; files already in the cache count as done at once.
    pub files_total: usize,
    pub files_done: usize,
    pub bytes_total: u64,
    pub bytes_done: u64,
    /// `resource/file` being fetched now and its size; empty between files.
    pub current: String,
    pub current_bytes: u64,
    /// Bytes received from the network in this batch (cached files add nothing), for the speed.
    pub net_bytes: u64,
}

static LIVE_SYNC: Mutex<Option<SyncLiveProgress>> = Mutex::new(None);
/// Generation of the last batch the sync worker finished; `u64::MAX` before the first.
static SYNC_DONE_GENERATION: AtomicU64 = AtomicU64::new(u64::MAX);
/// Bytes of the current file received so far, bumped by the HTTP read loops.
static LIVE_FILE_RECEIVED: AtomicU64 = AtomicU64::new(0);

/// The running batch's progress, with the part of the current file received so far counted in
/// `bytes_done`. `None` before the first batch.
pub fn live_sync_progress() -> Option<SyncLiveProgress> {
    let mut p = LIVE_SYNC.lock().ok()?.clone()?;
    let got = LIVE_FILE_RECEIVED.load(Ordering::Relaxed);
    p.net_bytes = p.net_bytes.saturating_add(got);
    if !p.current.is_empty() {
        p.bytes_done = p
            .bytes_done
            .saturating_add(got.min(p.current_bytes))
            .min(p.bytes_total);
    }
    Some(p)
}

fn live_update(f: impl FnOnce(&mut SyncLiveProgress)) {
    if let Ok(mut guard) = LIVE_SYNC.lock() {
        f(guard.get_or_insert_with(SyncLiveProgress::default));
    }
}

fn live_close_file(p: &mut SyncLiveProgress) {
    if !p.current.is_empty() {
        p.files_done = (p.files_done + 1).min(p.files_total);
        p.bytes_done = p
            .bytes_done
            .saturating_add(p.current_bytes)
            .min(p.bytes_total);
        p.current.clear();
        p.current_bytes = 0;
    }
}

/// Starts a batch of `files` files holding `bytes` bytes.
fn live_begin_batch(files: usize, bytes: u64) {
    LIVE_FILE_RECEIVED.store(0, Ordering::Relaxed);
    live_update(|p| {
        *p = SyncLiveProgress {
            files_total: files,
            bytes_total: bytes,
            ..SyncLiveProgress::default()
        };
    });
}

/// Moves on to the next file; the previous one counts as done.
fn live_begin_file(resource: &str, path: &str, bytes: u64) {
    let got = LIVE_FILE_RECEIVED.swap(0, Ordering::Relaxed);
    live_update(|p| {
        p.net_bytes = p.net_bytes.saturating_add(got);
        live_close_file(p);
        p.current = format!("{resource}/{path}");
        p.current_bytes = bytes;
    });
}

/// Ends the batch: every file counts as handled (failures are reported per resource).
fn live_end_batch() {
    let got = LIVE_FILE_RECEIVED.swap(0, Ordering::Relaxed);
    live_update(|p| {
        p.net_bytes = p.net_bytes.saturating_add(got);
        live_close_file(p);
        p.files_done = p.files_total;
        p.bytes_done = p.bytes_total;
    });
}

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
    if lower.starts_with('@') || lower.starts_with("shared/") || lower.ends_with(".shared.lua") {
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
    /// BLAKE3 hashes of files used by running resources; the worker never evicts them.
    keep_hashes: Vec<String>,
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
    pub nui_focus: Option<NuiFocusState>,
    pub nui_callbacks_processed: usize,
    pub client_world_ops: Vec<ClientWorldOp>,
}

pub struct ClientResourceManager {
    runtime: LuaScriptRuntime,
    host: InMemoryHostApi,
    /// Which engine ground probe `GetGroundZAt` uses (see `ensure_ground_probe`).
    ground_probe_key: Option<(usize, usize)>,
    vfs: MountTable,
    vfs_cache: Option<ResourceCacheStore>,
    nui: NuiManager,
    nui_attached_hwnd: usize,
    nui_attached_dir: Option<PathBuf>,
    /// The last failed attach (window, profile dir, when to try again, failures so far). Only a
    /// live attachment is cached in `nui_attached_*`; a failure is retried with backoff.
    nui_attach_retry: Option<(usize, PathBuf, Instant, u32)>,
    shared_bundles: Arc<RwLock<BTreeMap<String, ResourceBundle>>>,
    active_bundles: BTreeMap<String, ResourceBundle>,
    last_auth_manifest: AuthenticatedManifestMap,
    asset_http_addr: Option<SocketAddr>,
    /// The game server this session's resources come from (for the advertised asset port).
    server_udp_addr: Option<SocketAddr>,
    cache_dir: PathBuf,
    profile: ServerProfile,
    generation: u64,
    // A newer worker job replaces the previous one, even if it targeted another resource.
    pending_sync: BTreeSet<String>,
    sync_job_tx: Option<Sender<SyncJob>>,
    sync_rx: Option<Receiver<SyncBatchResult>>,
    syncing: bool,
    last_lua_tick: Option<Instant>,
    downloaded_count: usize,
    cached_hit_count: usize,
    pending_notifications: Vec<String>,
    pending_help_text: Option<String>,
    /// A stopped resource took the NUI focus with it: the next flush tells the overlay.
    nui_focus_released: bool,
    /// Server events a resource sent from its start handlers, sent with the next flush.
    pending_server_events: Vec<(String, Vec<u8>)>,
    /// Engine-loadable stream files of loaded resources, for [`crate::engine_stream`].
    pending_stream_plans: Vec<crate::engine_stream::StreamPlan>,
    /// Resources of this connection that did not download or start, with the first reason.
    failed_resources: BTreeMap<String, String>,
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
            ground_probe_key: None,
            vfs: MountTable::new(),
            vfs_cache: None,
            nui: NuiManager::new_headless(),
            nui_attached_hwnd: 0,
            nui_attached_dir: None,
            nui_attach_retry: None,
            shared_bundles: Arc::new(RwLock::new(BTreeMap::new())),
            active_bundles: BTreeMap::new(),
            last_auth_manifest: BTreeMap::new(),
            asset_http_addr: None,
            server_udp_addr: None,
            cache_dir: PathBuf::new(),
            profile: ServerProfile::default(),
            generation: 0,
            pending_sync: BTreeSet::new(),
            sync_job_tx: None,
            sync_rx: None,
            syncing: false,
            last_lua_tick: None,
            downloaded_count: 0,
            cached_hit_count: 0,
            pending_notifications: Vec::new(),
            pending_help_text: None,
            nui_focus_released: false,
            pending_server_events: Vec::new(),
            pending_stream_plans: Vec::new(),
            failed_resources: BTreeMap::new(),
        }
    }

    /// Stream files of resources loaded since the last call (engine registration happens on the
    /// main thread once the world is up; see [`crate::engine_stream`]).
    pub fn take_stream_plans(&mut self) -> Vec<crate::engine_stream::StreamPlan> {
        std::mem::take(&mut self.pending_stream_plans)
    }

    pub fn loaded_count(&self) -> usize {
        self.active_bundles.len()
    }

    /// Returns `(synced_resources, total_authenticated_resources)` for the loading progress screen.
    pub fn sync_progress(&self) -> (usize, usize) {
        (self.active_bundles.len(), self.last_auth_manifest.len())
    }

    /// Returns `true` while a background BLAKE3 resource sync batch is actively downloading.
    pub fn is_syncing(&self) -> bool {
        self.syncing
    }

    /// The running batch has finished downloading and waits to be applied: that happens on the
    /// next in-world tick (`poll_and_tick`), which does not run on the loading screen.
    pub fn sync_downloaded(&self) -> bool {
        self.syncing && SYNC_DONE_GENERATION.load(Ordering::Acquire) == self.generation
    }

    /// Files across the server's resource list (with the resource count, a change means the list
    /// is still arriving).
    pub fn manifest_file_count(&self) -> usize {
        self.last_auth_manifest.values().map(BTreeMap::len).sum()
    }

    /// Resources in the server's list that are not running, with why (`"did not start"` when no
    /// download error was seen). Only meaningful while nothing is downloading.
    pub fn failed_resources(&self) -> Vec<(String, String)> {
        self.last_auth_manifest
            .keys()
            .filter(|name| !self.active_bundles.contains_key(*name))
            .map(|name| {
                let why = self
                    .failed_resources
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| "did not start".to_owned());
                (name.clone(), why)
            })
            .collect()
    }

    /// Fetches every resource that is not running again on the next sync (the loading screen's
    /// Retry). Running resources are left alone.
    pub fn retry_failed(&mut self) {
        let missing: Vec<String> = self
            .last_auth_manifest
            .keys()
            .filter(|name| !self.active_bundles.contains_key(*name))
            .cloned()
            .collect();
        for name in &missing {
            self.last_auth_manifest.remove(name);
        }
        self.failed_resources.clear();
        crate::diag_log::log(
            "resource_sync_retry",
            &format!("resources={}", missing.join(",")),
        );
    }

    pub fn loaded_resources(&self) -> Vec<String> {
        self.runtime.loaded_resources()
    }

    /// Returns a read-only reference to the PSO-safe `stream/` VFS [`MountTable`].
    pub fn vfs(&self) -> &MountTable {
        &self.vfs
    }

    /// Returns the number of currently mounted PSO-safe `stream/` VFS assets.
    pub fn vfs_mounted_count(&self) -> usize {
        self.vfs.len()
    }

    /// Returns the deterministic `CStreaming` manifest of all mounted `stream/` assets.
    pub fn vfs_streaming_manifest(&self) -> StreamingManifest {
        self.vfs.streaming_manifest()
    }

    /// Returns live per-resource client Lua metrics `(name, metrics, owned_handles)` for `F8 resmon`.
    pub fn resource_metrics_snapshot(&self) -> Vec<(String, ResourceMetrics, usize)> {
        let mut names: Vec<String> = self.active_bundles.keys().cloned().collect();
        for loaded in self.runtime.loaded_resources() {
            if !names.contains(&loaded) {
                names.push(loaded);
            }
        }
        names.sort();
        names
            .into_iter()
            .map(|name| {
                let metrics = self.runtime.metrics(&name).unwrap_or_default();
                let handles = self.host.owned_handle_count(&name);
                (name, metrics, handles)
            })
            .collect()
    }

    /// Returns all active resource-owned coordinate blips registered via native `AddBlipForCoord`.
    pub fn active_blips(&self) -> Vec<ScriptBlip> {
        self.host.blips()
    }

    /// Returns all active resource-owned 3D ground markers registered via `RegisterWorldMarker`.
    pub fn active_world_markers(&self) -> Vec<ScriptWorldMarker> {
        self.host.world_markers()
    }

    /// Returns all active resource-owned floating 3D world prompts registered via `RegisterWorldText`.
    pub fn active_world_texts(&self) -> Vec<ScriptWorldText> {
        self.host.world_texts()
    }

    /// Returns the `RegisterKeyMapping` entries of the loaded client resources.
    pub fn script_key_mappings(&self) -> Vec<americasm_scripting::ScriptKeyMapping> {
        self.host.key_mappings()
    }

    /// Updates the current tick's edge-triggered gameplay control state and focus suppression flag
    /// consulted by client Lua `IsControlJustPressed(controlName)`.
    pub fn set_control_input_state(&self, pressed: BTreeSet<String>, suppressed: bool) {
        self.host
            .set_control_input_state(pressed.clone(), suppressed);
        self.runtime.sync_control_input_state(pressed, suppressed);
    }

    /// Returns active owned handle count for `resource` in the client `ResourceOwnershipRegistry`.
    pub fn owned_handle_count(&self, resource: &str) -> usize {
        self.host.owned_handle_count(resource)
    }

    /// Returns total pending client RPC waiters across loaded VMs.
    pub fn pending_rpc_count(&self) -> usize {
        self.runtime.pending_rpc_count()
    }

    /// Reads a State Bag entry from the client's host snapshot (useful for diagnostics & tests).
    pub fn get_state_bag(&self, target: BagTarget, key: &str) -> Option<BagValue> {
        self.host.get_state_bag(target, key)
    }

    /// Returns a read-only reference to the client's [`NuiManager`].
    pub fn nui(&self) -> &NuiManager {
        &self.nui
    }

    /// Returns a mutable reference to the client's [`NuiManager`].
    pub fn nui_mut(&mut self) -> &mut NuiManager {
        &mut self.nui
    }

    /// Attaches the live WebView2 NUI compositor to `parent_hwnd` with isolated profile directory
    /// `<data-mp>\nui-cache\` (never touching Singleplayer `data\`). Automatically degrades to
    /// `HeadlessFallback` if WebView2 runtime is absent.
    pub fn attach_nui_hwnd(&mut self, parent_hwnd: usize, nui_cache_dir: PathBuf) -> bool {
        self.attach_nui_hwnd_with_dir(parent_hwnd, nui_cache_dir, None)
    }

    /// Attaches the live WebView2 NUI compositor to `parent_hwnd`, also checking `asi_dll_dir`
    /// for a bundled `WebView2Loader.dll` before direct Edge WebView2 Runtime discovery.
    pub fn attach_nui_hwnd_with_dir(
        &mut self,
        parent_hwnd: usize,
        nui_cache_dir: PathBuf,
        asi_dll_dir: Option<PathBuf>,
    ) -> bool {
        if parent_hwnd == 0
            || (self.nui_attached_hwnd == parent_hwnd
                && self.nui_attached_dir.as_deref() == Some(nui_cache_dir.as_path()))
        {
            return self.nui_attached_hwnd != 0;
        }
        let now = Instant::now();
        if let Some((hwnd, dir, retry_at, _)) = &self.nui_attach_retry
            && *hwnd == parent_hwnd
            && *dir == nui_cache_dir
            && now < *retry_at
        {
            return false;
        }
        if self.nui_attached_hwnd != 0
            && self.nui_attached_dir.as_deref() != Some(nui_cache_dir.as_path())
        {
            // Another server's profile: close the old browser before opening the new one.
            self.nui.detach_live_webview2();
            self.nui_attached_hwnd = 0;
            self.nui_attached_dir = None;
        }
        let requested_dir = nui_cache_dir.clone();
        // The WebView2 user-data folder receives a full browser profile: SP-isolation guard it.
        let nui_cache_dir = match crate::sp_isolation::guard_mp_write_path(&nui_cache_dir) {
            Ok(p) => p,
            Err(e) => {
                crate::diag_log::log("nui_attach", &format!("nui-cache path rejected: {e}"));
                self.note_nui_attach_failure(parent_hwnd, requested_dir, now);
                return false;
            }
        };
        let bundles_arc = Arc::clone(&self.shared_bundles);
        let resolver: AssetResolver = Arc::new(move |url: &str| {
            let guard = bundles_arc
                .read()
                .map_err(|_| NuiError::AssetNotFound(url.to_owned()))?;
            VirtualHostMapper::resolve_bundle_map(&guard, url)
        });
        let attached = self.nui.try_attach_live_webview2_with_dir(
            parent_hwnd,
            nui_cache_dir,
            asi_dll_dir,
            resolver,
        );
        crate::diag_log::log(
            "nui_attach",
            &format!(
                "hwnd=0x{parent_hwnd:x} live={attached} mode={:?} detail={}",
                self.nui.backend_mode(),
                self.nui.last_attach_detail(),
            ),
        );
        if attached {
            self.nui_attached_hwnd = parent_hwnd;
            self.nui_attached_dir = Some(requested_dir);
            self.nui_attach_retry = None;
        } else {
            self.note_nui_attach_failure(parent_hwnd, requested_dir, now);
        }
        attached
    }

    /// Schedules the next attach attempt for a window and profile that just failed: 2 s, then
    /// doubling up to a minute, so a transient WebView2 fault heals without retrying every tick.
    fn note_nui_attach_failure(&mut self, hwnd: usize, dir: PathBuf, now: Instant) {
        let failures = match &self.nui_attach_retry {
            Some((h, d, _, n)) if *h == hwnd && *d == dir => n.saturating_add(1),
            _ => 1,
        };
        let backoff = Duration::from_secs(2)
            .saturating_mul(1 << failures.saturating_sub(1).min(5))
            .min(Duration::from_secs(60));
        self.nui_attach_retry = Some((hwnd, dir, now + backoff, failures));
    }

    /// Forwards `WM_SIZE` / `WM_MOVE` dimensions to [`NuiManager::resize`].
    pub fn resize_nui(&mut self, width: u32, height: u32) {
        self.nui.resize(width, height);
    }

    /// Executes the unblockable `Shift+Esc` emergency escape hatch releasing NUI focus & cursor.
    pub fn emergency_release_nui_focus(&mut self) {
        if let Some(owner) = self.host.nui_focus_owner() {
            let _ = self.host.release_nui_focus(&owner);
        }
        self.nui.user_emergency_release_focus_at(Instant::now());
    }

    /// Unloads a single client resource cleanly: fires `onClientResourceStop`, disposes all
    /// `ResourceOwnershipRegistry` handles, unmounts VFS, and unregisters its NUI frame/focus lease.
    pub fn unload_resource(&mut self, name: &str) {
        let _ = self.runtime.dispatch_event(
            &ScriptEvent {
                name: "onClientResourceStop".to_owned(),
                source: None,
                args: vec![ScriptValue::Str(name.to_owned())],
            },
            &self.host,
        );
        if self
            .runtime
            .unload_resource_with_host(name, &self.host)
            .is_err()
        {
            let _ = self.host.dispose_resource(name);
        }
        let focus_released = self.nui.unregister_resource(name);
        if let Some(cache) = &mut self.vfs_cache {
            self.vfs.unmount_resource_with_cache(name, cache);
        } else {
            self.vfs.unmount_resource(name);
        }
        self.active_bundles.remove(name);
        if let Ok(mut guard) = self.shared_bundles.write() {
            guard.remove(name);
        }
        let _ = self.drain_flush();
        self.nui_focus_released |= focus_released;
    }

    /// Handles a server-originated `cta:resource_stopped` event by deterministically stopping and
    /// disposing ONLY `resource` without disconnecting or disturbing other running resources.
    pub fn handle_resource_stopped(&mut self, resource: &str) -> bool {
        let was_tracked = self.last_auth_manifest.remove(resource).is_some()
            || self.active_bundles.contains_key(resource)
            || self
                .runtime
                .loaded_resources()
                .iter()
                .any(|r| r == resource);
        if was_tracked {
            self.pending_sync.remove(resource);
            self.failed_resources.remove(resource);
            self.unload_resource(resource);
            crate::diag_log::log("resource_stopped_live", &format!("resource={resource}"));
        }
        was_tracked
    }

    /// Handles a server-originated `cta:resource_hot_reload` event by unloading ONLY `resource`
    /// and queueing it alongside any pending downloads. Other running VMs stay live.
    pub fn handle_resource_hot_reload(
        &mut self,
        resource: &str,
        auth_manifests: &AuthenticatedManifestMap,
    ) -> bool {
        let Some(files) = auth_manifests.get(resource) else {
            return false;
        };
        let Some(asset_addr) = self.asset_http_addr else {
            return false;
        };
        if self.cache_dir.as_os_str().is_empty() {
            return false;
        }
        if self.active_bundles.contains_key(resource) {
            self.unload_resource(resource);
        }
        self.last_auth_manifest
            .insert(resource.to_owned(), files.clone());
        self.pending_sync.insert(resource.to_owned());
        if self.queue_pending_sync(asset_addr) {
            crate::diag_log::log(
                "resource_hot_reload_start",
                &format!("resource={resource} files={}", files.len()),
            );
            return true;
        }
        false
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
        self.server_udp_addr = Some(server_udp_addr);
        // SP-isolation guard: a rejected path leaves `cache_dir` empty, which disables resource
        // sync and every later `ResourceCacheStore::open` on it.
        let cache_dir = match crate::sp_isolation::guard_mp_write_path(&cache_dir) {
            Ok(p) => p,
            Err(e) => {
                crate::diag_log::log("resource_sync_arm", &format!("cache path rejected: {e}"));
                PathBuf::new()
            }
        };
        self.vfs_cache = if cache_dir.as_os_str().is_empty() {
            None
        } else {
            ResourceCacheStore::open(&cache_dir, vfs_budget_bytes(profile)).ok()
        };
        if !cache_dir.as_os_str().is_empty() {
            let kvp_dir = cache_dir
                .parent()
                .map(|p| p.join("kvp"))
                .unwrap_or_else(|| cache_dir.join("kvp"));
            self.configure_kvp_dir(kvp_dir);
        }
        self.cache_dir = cache_dir;
        self.profile = profile;
        self.last_auth_manifest.clear();
        self.failed_resources.clear();
        self.generation = self.generation.wrapping_add(1);
        crate::diag_log::log("resource_sync_arm", &format!("asset_http={asset_addr}"));
    }

    /// Configures the isolated per-resource client KVP directory (`<data-mp>\kvp\`).
    ///
    /// Every write is strictly validated through `crate::sp_isolation::guard_mp_write_path`
    /// so SP `data\` can NEVER be touched.
    /// Attaches the engine's ground probe behind client `GetGroundZAt` once (`key` identifies it:
    /// the game base and the probe's address).
    pub fn ensure_ground_probe(
        &mut self,
        key: (usize, usize),
        probe: impl Fn(f32, f32) -> Option<f32> + Send + Sync + 'static,
    ) {
        if self.ground_probe_key == Some(key) {
            return;
        }
        self.ground_probe_key = Some(key);
        self.runtime.set_ground_probe(Some(Arc::new(probe)));
    }

    pub fn configure_kvp_dir(&mut self, kvp_dir: PathBuf) {
        let store: Arc<dyn KvpBridge> = Arc::new(ClientJsonKvpStore::new(kvp_dir));
        self.host.set_kvp_bridge(Some(store.clone()));
        self.runtime.set_kvp_bridge(Some(store));
    }

    /// Uses the resource HTTP port the server advertised (custom `asset_http_bind`) instead of
    /// the UDP port + 2 guess. The `AMERICASM_ASSET_HTTP` override still wins.
    pub fn note_advertised_asset_port(&mut self, advertised: Option<&BagValue>) {
        let Some(server) = self.server_udp_addr else {
            return;
        };
        if asset_http_env_override().is_some() {
            return;
        }
        let Some(addr) = advertised_asset_http_addr(server, advertised) else {
            return;
        };
        if self.asset_http_addr != Some(addr) {
            crate::diag_log::log("resource_sync_arm", &format!("asset_http={addr} (advertised)"));
            self.asset_http_addr = Some(addr);
        }
    }

    pub fn sync_from_authenticated_manifests(&mut self, auth_manifests: &AuthenticatedManifestMap) {
        if self.cache_dir.as_os_str().is_empty() {
            return;
        }
        let Some(asset_addr) = self.asset_http_addr else {
            return;
        };
        // 1. Unload any resource removed from the authenticated manifest table without touching others.
        let removed: Vec<String> = self
            .last_auth_manifest
            .keys()
            .filter(|name| !auth_manifests.contains_key(*name))
            .cloned()
            .collect();
        for name in removed {
            self.handle_resource_stopped(&name);
        }
        if auth_manifests.is_empty() || auth_manifests == &self.last_auth_manifest {
            return;
        }
        // 2. Compute strictly the changed/new resources so unchanged VMs & NUI frames stay live!
        let mut changed = false;
        for (name, files) in auth_manifests {
            let unchanged = self.last_auth_manifest.get(name) == Some(files)
                && self.active_bundles.contains_key(name);
            if !unchanged {
                self.pending_sync.insert(name.clone());
                changed = true;
            }
        }
        self.last_auth_manifest = auth_manifests.clone();
        if changed && self.queue_pending_sync(asset_addr) {
            crate::diag_log::log(
                "resource_sync_start",
                &format!(
                    "resources={} total={} asset_http={asset_addr}",
                    self.pending_sync.len(),
                    auth_manifests.len()
                ),
            );
        }
    }

    fn queue_pending_sync(&mut self, asset_addr: SocketAddr) -> bool {
        // Only the newest generation can be applied. Carry forward unapplied resources
        // using the current authenticated files, never a superseded manifest.
        let auth_manifests = self
            .pending_sync
            .iter()
            .filter_map(|name| {
                self.last_auth_manifest
                    .get(name)
                    .map(|files| (name.clone(), files.clone()))
            })
            .collect();
        self.generation = self.generation.wrapping_add(1);
        let job = SyncJob {
            asset_addr,
            cache_dir: self.cache_dir.clone(),
            profile: self.profile,
            generation: self.generation,
            auth_manifests,
            keep_hashes: bundle_file_hashes(self.active_bundles.values()),
        };
        if let Some(tx) = self.ensure_sync_worker()
            && tx.send(job).is_ok()
        {
            self.syncing = true;
            return true;
        }
        self.sync_job_tx = None;
        self.sync_rx = None;
        self.syncing = false;
        false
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
                    let generation = job.generation;
                    let res = run_sync_job(
                        job.asset_addr,
                        job.cache_dir,
                        job.profile,
                        job.generation,
                        job.auth_manifests,
                        job.keep_hashes,
                    );
                    SYNC_DONE_GENERATION.store(generation, Ordering::Release);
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
        self.pending_sync.clear();
        self.generation = self.generation.wrapping_add(1);
        self.syncing = false;
        let _ = self
            .runtime
            .fail_pending_callbacks("disconnected", &self.host);
        let names: Vec<String> = self.active_bundles.keys().cloned().collect();
        for name in names {
            self.unload_resource(&name);
        }
        self.nui.emergency_release_focus();
        self.active_bundles.clear();
        if let Ok(mut guard) = self.shared_bundles.write() {
            guard.clear();
        }
        self.last_auth_manifest.clear();
        self.failed_resources.clear();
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
            self.pending_sync.clear();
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

        // Drain up to MAX_NUI_CALLBACKS_PER_TICK (8) inbound JS->Lua NUI callbacks per 20 Hz tick,
        // each executed inside the 480 us client Lua watchdog budget so excess traffic backpressures cleanly.
        let inbound_nui = self.nui.drain_inbound_callbacks(MAX_NUI_CALLBACKS_PER_TICK);
        let nui_callbacks_processed = inbound_nui.len();
        for req in inbound_nui {
            let res_filter = (!req.resource.is_empty()).then_some(req.resource.as_str());
            let (ok, reply_json) = match self.runtime.dispatch_nui_callback(
                res_filter,
                &req.callback,
                &req.payload_json,
                &self.host,
            ) {
                Ok((ok, json)) => (ok, json),
                Err(_) => (
                    false,
                    r#"{"ok":false,"error":"dispatch_failed"}"#.to_owned(),
                ),
            };
            let _ = self
                .nui
                .reply_to_callback(&req.resource, req.req_id, ok, &reply_json);
        }

        let _ = self.runtime.tick(dt_ms, &self.host);
        let mut flush = self.drain_flush();
        flush.nui_callbacks_processed = nui_callbacks_processed;
        flush
    }

    /// Fires a client-local event (no source player) at every loaded client resource, for
    /// built-in client state changes such as `americasm:photoMode`.
    pub fn dispatch_local_event(
        &mut self,
        name: &str,
        args: Vec<ScriptValue>,
    ) -> ClientScriptFlush {
        if self.active_bundles.is_empty() {
            return ClientScriptFlush::default();
        }
        let ev = ScriptEvent {
            name: name.to_owned(),
            source: None,
            args,
        };
        let _ = self.runtime.dispatch_event(&ev, &self.host);
        self.drain_flush()
    }

    pub fn dispatch_server_net_event(
        &mut self,
        sender_id: PlayerId,
        name: &str,
        payload: &[u8],
    ) -> ClientScriptFlush {
        if sender_id == PlayerId::SERVER && name == EVENT_RESOURCE_STOPPED {
            if let Some(res_name) = parse_resource_event_name(payload) {
                self.handle_resource_stopped(&res_name);
            }
            return self.drain_flush();
        }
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
        if name == EVENT_RPC_RESPONSE && sender_id == PlayerId::SERVER {
            if args.len() >= 2
                && let (ScriptValue::Int(req_i64), ScriptValue::Bool(ok)) = (&args[0], &args[1])
                && let Ok(req_id) = u32::try_from(*req_i64)
            {
                let res_val = args.get(2).cloned().unwrap_or(ScriptValue::Null);
                let _ = self
                    .runtime
                    .dispatch_server_callback_response(req_id, *ok, res_val, &self.host);
            }
            return self.drain_flush();
        }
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
        // Why each resource of the batch failed, for the loading screen ("res: why"; an error
        // without a resource name applies to all of them).
        let mut failed: BTreeMap<String, String> = BTreeMap::new();
        for err in &batch.errors {
            crate::diag_log::log("resource_sync_warn", err);
            match err.split_once(": ") {
                Some((res, why)) if batch.verified_auth.contains_key(res) => {
                    failed
                        .entry(res.to_owned())
                        .or_insert_with(|| why.to_owned());
                }
                _ => {
                    for res in batch.verified_auth.keys() {
                        failed.entry(res.clone()).or_insert_with(|| err.clone());
                    }
                }
            }
        }
        let mut loaded_names = Vec::new();
        for bundle in batch.bundles {
            let name = bundle.name().to_owned();
            // Stop can arrive while a batch is downloading, even for its last resource.
            let Some(expected) = self.last_auth_manifest.get(&name) else {
                continue;
            };
            let valid = bundle
                .files
                .iter()
                .chain(bundle.resolved_imports.iter())
                .all(|(rel, idx)| {
                    expected.get(rel).is_some_and(|&(exp_hash, exp_size)| {
                        exp_size == idx.size_bytes
                            && blake3::Hash::from_bytes(exp_hash).to_hex().as_str()
                                == idx.blake3_hex
                    })
                });
            if !valid {
                continue;
            }
            match self.load_verified_bundle(bundle) {
                Ok(()) => loaded_names.push(name),
                Err(e) => {
                    failed.entry(name).or_insert(e);
                }
            }
        }
        for name in batch.verified_auth.keys() {
            if !self.last_auth_manifest.contains_key(name) {
                continue;
            }
            if self.active_bundles.contains_key(name) {
                self.failed_resources.remove(name);
            } else if let Some(why) = failed.remove(name) {
                self.failed_resources.insert(name.clone(), why);
            }
        }
        crate::diag_log::log(
            "resource_sync_ready",
            &format!(
                "loaded={} downloaded={} cached={} nui_frames={} names=[{}]",
                self.active_bundles.len(),
                batch.downloaded_files,
                batch.cached_hits,
                self.nui.mounted_frames().len(),
                loaded_names.join(",")
            ),
        );
    }

    /// Loads a verified [`ResourceBundle`] directly into the client runtime (resolving any static
    /// `@<dep>/<path>` imports against already-loaded client bundles and verifying BLAKE3 hashes).
    pub fn load_verified_bundle(&mut self, mut bundle: ResourceBundle) -> Result<(), String> {
        let name = bundle.name().to_owned();
        if self.active_bundles.contains_key(&name) {
            self.unload_resource(&name);
        }

        // Resolve any manifest `[imports]` that were not already embedded in `bundle.resolved_imports`
        // strictly against already-active verified dependency bundles.
        let needs_import_resolve = !bundle.manifest.imports.shared.is_empty()
            || !bundle.manifest.imports.client.is_empty();
        if needs_import_resolve {
            let missing_any = bundle
                .manifest
                .imports
                .shared
                .iter()
                .chain(bundle.manifest.imports.client.iter())
                .any(|spec| !bundle.resolved_imports.contains_key(spec));
            if missing_any {
                bundle
                    .resolve_imports_from(&self.active_bundles)
                    .map_err(|e| e.to_string())?;
            }
        }

        let stream_allowed =
            bundle.manifest.resource.api_version < 2 || bundle.manifest.capabilities.stream;
        if stream_allowed {
            if self.vfs_cache.is_none() && !self.cache_dir.as_os_str().is_empty() {
                self.vfs_cache =
                    ResourceCacheStore::open(&self.cache_dir, vfs_budget_bytes(self.profile)).ok();
            }
            for file in bundle.files.values() {
                if file.kind == FileKind::StreamAsset {
                    let res = if let Some(cache) = &mut self.vfs_cache {
                        self.vfs.mount_file_pinned(
                            &name,
                            &file.rel_path,
                            &file.blake3_hex,
                            file.size_bytes,
                            file.disk_path.clone(),
                            cache,
                        )
                    } else if !self.cache_dir.as_os_str().is_empty() {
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
                    if let Err(err) = res {
                        crate::diag_log::log(
                            "vfs_mount_rejected",
                            &format!("resource={name} path={} err={err}", file.rel_path),
                        );
                    }
                }
            }
            let mut engine_files: Vec<crate::engine_stream::StreamFile> = bundle
                .files
                .values()
                .filter(|f| f.kind == FileKind::StreamAsset)
                .filter(|f| {
                    let base = f.rel_path.rsplit('/').next().unwrap_or(&f.rel_path);
                    crate::engine_stream::is_engine_stream_file(base)
                        || crate::engine_stream::is_gta5_stream_file(base)
                })
                .map(|f| crate::engine_stream::StreamFile {
                    rel_path: f.rel_path.clone(),
                    source: f.disk_path.clone(),
                    blake3_hex: f.blake3_hex.clone(),
                    size_bytes: f.size_bytes,
                })
                .collect();
            if !engine_files.is_empty() {
                engine_files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
                self.pending_stream_plans.retain(|p| p.resource != name);
                self.pending_stream_plans
                    .push(crate::engine_stream::StreamPlan {
                        resource: name.clone(),
                        files: engine_files,
                    });
            }
        }

        let has_scripts = !bundle.manifest.scripts.shared.is_empty()
            || !bundle.manifest.scripts.client.is_empty()
            || !bundle.manifest.imports.shared.is_empty()
            || !bundle.manifest.imports.client.is_empty();
        if has_scripts {
            for file in bundle
                .files
                .values()
                .chain(bundle.resolved_imports.values())
            {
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
            self.host.register_resource_capabilities(
                &name,
                bundle.manifest.resource.api_version,
                bundle.manifest.capabilities,
            );
            self.runtime
                .load_resource(&bundle, &self.host)
                .map_err(|e| {
                    let _ = self.host.dispose_resource(&name);
                    e.to_string()
                })?;
        }
        let nui_allowed =
            bundle.manifest.resource.api_version < 2 || bundle.manifest.capabilities.nui;
        let nui_mount_spec = if nui_allowed {
            bundle.manifest.nui.page.as_ref().map(|page| {
                (
                    format!("{VIRTUAL_HOST_PREFIX}{name}/{page}"),
                    bundle.manifest.nui.layer,
                )
            })
        } else {
            None
        };

        if let Ok(mut guard) = self.shared_bundles.write() {
            guard.insert(name.clone(), bundle.clone());
        }
        self.active_bundles.insert(name.clone(), bundle);

        if let Some((url, layer)) = nui_mount_spec {
            let _ = self
                .host
                .register_owned_handle(&name, OwnedKind::NuiFrame(name.clone()));
            if let Err(e) = self.nui.mount_frame(&name, &url, layer) {
                crate::diag_log::log(
                    "nui_mount_err",
                    &format!("resource={name} url={url} err={e}"),
                );
            }
        }

        // Start events run after the resource's NUI frame exists so start-time `SendNUIMessage`
        // calls reach it. Bundled client scripts listen for the shared `onResourceStart` name
        // (same as the server side); `onClientResourceStart` is kept for FiveM-style scripts.
        if has_scripts {
            for event in ["onClientResourceStart", "onResourceStart"] {
                let _ = self.runtime.dispatch_event(
                    &ScriptEvent {
                        name: event.to_owned(),
                        source: None,
                        args: vec![ScriptValue::Str(name.clone())],
                    },
                    &self.host,
                );
            }
            let startup = self.drain_flush();
            self.pending_notifications.extend(startup.notifications);
            self.pending_server_events.extend(startup.server_events);
            if let Some(h) = startup.help_text {
                self.pending_help_text = Some(h);
            }
        }
        Ok(())
    }

    fn sync_host_snapshot(
        &self,
        players: BTreeMap<PlayerId, [f32; 3]>,
        state_bags: &StateBagStore,
        shop_zones: &[ShopZone],
        local_native: Option<&LocalPlayerNativeState>,
    ) {
        let local_pid = players.keys().next().copied().unwrap_or(PlayerId::SERVER);
        let player_map: HashMap<PlayerId, [f32; 3]> =
            players.iter().map(|(&id, &p)| (id, p)).collect();
        self.host.set_player_snapshot(players);
        self.host.set_shop_zones(shop_zones.to_vec());
        self.host.sync_state_bags_from(state_bags);

        // Sync replicated ConVars from GlobalState (`__convar:<key>`, with V2 `convar:<key>` fallback)
        // into the read-only client ConVar cache so client Lua `GetConvar` / `GetConvarInt` stays live.
        for delta in state_bags.all_entries_snapshot() {
            if delta.target != BagTarget::Global {
                continue;
            }
            let BagValue::Str(val) = delta.value else {
                continue;
            };
            if let Some(cv_key) = delta.key.strip_prefix(CONVAR_STATE_BAG_PREFIX) {
                let _ = self
                    .host
                    .set_convar_scoped_value(cv_key, &val, ConVarScope::Replicated);
            } else if let Some(cv_key) = delta.key.strip_prefix("convar:") {
                let _ = self
                    .host
                    .set_convar_scoped_value(cv_key, &val, ConVarScope::Replicated);
            }
        }

        if let Some(lp) = local_native {
            let snap = LocalPlayerSnapshot {
                player_id: local_pid,
                pos: lp.pos,
                heading: lp.heading_deg.to_radians(),
                health: lp.health,
                in_vehicle: lp.in_vehicle,
                current_shop_zone: lp.current_shop.clone(),
                weapons: lp.weapons.clone(),
                held_weapon: lp.held_weapon,
            };
            self.host.set_local_player_snapshot(snap.clone());
            self.runtime.sync_local_player_snapshot(snap);
        }

        let bag_entries: Vec<(BagTarget, String, BagValue)> = state_bags
            .replicated_snapshot()
            .into_iter()
            .map(|d| (d.target, d.key, d.value))
            .collect();
        self.runtime.sync_host_cache(player_map, bag_entries);
    }

    fn drain_flush(&mut self) -> ClientScriptFlush {
        let mut flush = ClientScriptFlush {
            logs: self.host.drain_logs(),
            notifications: std::mem::take(&mut self.pending_notifications),
            help_text: self.pending_help_text.take(),
            server_events: std::mem::take(&mut self.pending_server_events),
            ..Default::default()
        };
        for notice in self.host.drain_hud_notices() {
            let limit = if notice.is_help {
                MAX_HELP_TEXT_CHARS
            } else {
                MAX_TOAST_TEXT_CHARS
            };
            let clean = sanitize_hud_text(&notice.text, limit);
            if !clean.is_empty() {
                if notice.is_help {
                    flush.help_text = Some(clean);
                } else {
                    flush.notifications.push(clean);
                }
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
                    let _ = self.runtime.dispatch_event(
                        &ScriptEvent {
                            name,
                            source: None,
                            args,
                        },
                        &self.host,
                    );
                }
                OutboundEvent::Client { .. } => {}
            }
        }
        for notice in self.host.drain_hud_notices() {
            let limit = if notice.is_help {
                MAX_HELP_TEXT_CHARS
            } else {
                MAX_TOAST_TEXT_CHARS
            };
            let clean = sanitize_hud_text(&notice.text, limit);
            if !clean.is_empty() {
                if notice.is_help {
                    flush.help_text = Some(clean);
                } else {
                    flush.notifications.push(clean);
                }
            }
        }
        for ev in self.host.drain_outbound_events() {
            if let OutboundEvent::Server { name, args, .. } = ev
                && let Ok(encoded) = encode_script_args(&args)
            {
                flush.server_events.push((name, encoded));
            }
        }
        flush.state_bag_writes = self.host.drain_dirty_state_bags();
        flush.client_world_ops = self.host.drain_client_world_ops();
        flush.logs.extend(self.host.drain_logs());

        // Forward Lua NUI outbound messages, focus lease updates, and keep-input flags to NuiManager.
        for msg in self.host.drain_nui_messages() {
            let _ = self
                .nui
                .send_nui_message_to(&msg.resource, &msg.payload_json);
        }
        let mut focus_changed = std::mem::take(&mut self.nui_focus_released);
        for upd in self.host.drain_nui_focus_updates() {
            self.nui
                .set_nui_focus_for(&upd.resource, upd.has_focus, upd.has_cursor);
            focus_changed = true;
        }
        for ki in self.host.drain_nui_keep_input_updates() {
            self.nui.set_nui_focus_keep_input(ki.keep_input);
            focus_changed = true;
        }
        if focus_changed {
            flush.nui_focus = Some(self.nui.focus());
        }
        flush
    }
}

pub fn parse_resource_event_name(payload: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(payload).ok()?;
    let key = "\"resource\":\"";
    let start = text.find(key)? + key.len();
    let rest = &text[start..];
    let end = rest.find('"')?;
    let name = rest[..end].trim();
    if name.is_empty() || name.len() > 64 {
        return None;
    }
    Some(name.to_owned())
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
    asset_http_env_override().unwrap_or_else(|| {
        SocketAddr::new(
            server_udp_addr.ip(),
            server_udp_addr.port().saturating_add(2),
        )
    })
}

/// Global bag in which the server advertises the port its resource HTTP server is bound to.
pub const ASSET_HTTP_PORT_BAG: &str = "__americasm:asset_http_port";

fn asset_http_env_override() -> Option<SocketAddr> {
    let raw = std::env::var("AMERICASM_ASSET_HTTP")
        .or_else(|_| std::env::var("LARP_MP_ASSET_HTTP"))
        .ok()?;
    raw.trim().parse::<SocketAddr>().ok()
}

/// The resource HTTP address a server advertises in [`ASSET_HTTP_PORT_BAG`]: its own address
/// with the advertised port. `None` (keep the default, UDP port + 2) when the bag is missing,
/// malformed or 0 (the server runs no resource HTTP server).
pub fn advertised_asset_http_addr(
    server_udp_addr: SocketAddr,
    advertised: Option<&BagValue>,
) -> Option<SocketAddr> {
    match advertised {
        Some(BagValue::Int(p)) if (1..=65_535).contains(p) => {
            Some(SocketAddr::new(server_udp_addr.ip(), *p as u16))
        }
        _ => None,
    }
}

/// BLAKE3 hashes of every file (own files and resolved imports) of `bundles`.
fn bundle_file_hashes<'a>(bundles: impl IntoIterator<Item = &'a ResourceBundle>) -> Vec<String> {
    bundles
        .into_iter()
        .flat_map(|b| b.files.values().chain(b.resolved_imports.values()))
        .map(|f| f.blake3_hex.clone())
        .collect()
}

fn run_sync_job(
    asset_addr: SocketAddr,
    cache_dir: PathBuf,
    profile: ServerProfile,
    generation: u64,
    auth_manifests: AuthenticatedManifestMap,
    keep_hashes: Vec<String>,
) -> SyncBatchResult {
    let mut result = SyncBatchResult {
        generation,
        verified_auth: auth_manifests.clone(),
        bundles: Vec::new(),
        downloaded_files: 0,
        cached_hits: 0,
        errors: Vec::new(),
    };
    if auth_manifests.is_empty() {
        return result;
    }
    if auth_manifests.len() > MAX_SYNC_RESOURCES {
        result.errors.push(format!(
            "too many resources: {} (client limit {MAX_SYNC_RESOURCES})",
            auth_manifests.len()
        ));
        return result;
    }
    let safe_cache_dir = match crate::sp_isolation::guard_mp_write_path(&cache_dir) {
        Ok(p) => p,
        Err(e) => {
            result.errors.push(format!("cache path rejected: {e}"));
            return result;
        }
    };
    let mut cache = match ResourceCacheStore::open(&safe_cache_dir, vfs_budget_bytes(profile)) {
        Ok(c) => c,
        Err(e) => {
            result.errors.push(format!("cache open failed: {e}"));
            return result;
        }
    };
    // Never evict files of resources that are running now: their stream files are mounted, and
    // the manager's own store instance does not see this instance's evictions (cache-pin-instances-01).
    for hash in &keep_hashes {
        cache.pin(hash);
    }
    let mut cumulative_bytes: u64 = 0;
    let mut vram_budget = ResourceVramBudgetTracker::default();
    live_begin_batch(
        auth_manifests.values().map(BTreeMap::len).sum(),
        auth_manifests
            .values()
            .flat_map(BTreeMap::values)
            .fold(0u64, |acc, &(_, size)| acc.saturating_add(size)),
    );

    for (res_name, auth_files) in &auth_manifests {
        if auth_files.len() > MAX_FILES_PER_RESOURCE {
            result.errors.push(format!(
                "{res_name}: too many files: {} (client limit {MAX_FILES_PER_RESOURCE})",
                auth_files.len()
            ));
            continue;
        }
        let mut files = BTreeMap::new();
        let mut resolved_imports = BTreeMap::new();
        let mut import_shared = Vec::new();
        let mut shared = Vec::new();
        let mut client = Vec::new();
        let mut nui_files = Vec::new();
        let mut stream_assets = Vec::new();
        let mut parsed_toml: Option<ResourceManifest> = None;
        let mut res_ok = true;

        for (raw_path, &(expected_blake3, expected_size)) in auth_files {
            live_begin_file(res_name, raw_path, expected_size);
            if cumulative_bytes.saturating_add(expected_size) > MAX_TOTAL_SYNC_BYTES {
                result.errors.push(format!(
                    "{res_name}: over the {} MB download limit",
                    MAX_TOTAL_SYNC_BYTES / (1024 * 1024)
                ));
                res_ok = false;
                break;
            }
            cumulative_bytes = cumulative_bytes.saturating_add(expected_size);
            let Ok(norm_path) = validate_relative_path(raw_path) else {
                result
                    .errors
                    .push(format!("{res_name}: file path not allowed: {raw_path}"));
                res_ok = false;
                continue;
            };
            if expected_size as usize > MAX_ASSET_BYTES {
                result.errors.push(format!(
                    "{res_name}: {norm_path} is over the {} MB file limit",
                    MAX_ASSET_BYTES / (1024 * 1024)
                ));
                res_ok = false;
                continue;
            }
            let expected_hex = blake3::Hash::from_bytes(expected_blake3)
                .to_hex()
                .to_string();
            let is_toml = norm_path.eq_ignore_ascii_case("resource.toml");
            let kind = infer_file_kind_from_path(&norm_path);

            let is_stream_asset = matches!(kind, FileKind::StreamAsset);
            // Stream assets live in the resource cache too, so `load_verified_bundle` can mount
            // and pin them against that cache's root (vfs-cache-roots-01).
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
                let fetch = fetch_with_throttle_retry(
                    || {
                        if is_stream_asset {
                            http_get_with_range_resume(
                                asset_addr,
                                &url_path,
                                expected_size as usize,
                                MAX_ASSET_BYTES,
                            )
                        } else {
                            http_get_bounded(asset_addr, &url_path, MAX_ASSET_BYTES)
                        }
                    },
                    std::thread::sleep,
                );
                match fetch {
                    Ok((200 | 206, bytes))
                        if verify_authenticated_asset_bytes(
                            &auth_manifests,
                            res_name,
                            raw_path,
                            &bytes,
                        ) =>
                    {
                        let stored = cache
                            .put_verified(&expected_hex, &bytes)
                            .map_err(|e| e.to_string());
                        match stored {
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
                    Ok((200 | 206, _)) => {
                        result.errors.push(format!(
                            "{res_name}: {norm_path} did not match the server's checksum"
                        ));
                        res_ok = false;
                        continue;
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

            // Content check (path, forbidden magic, DDS/OGG/WAV headers, per-resource VRAM budget)
            // for every stream asset, cached or freshly downloaded, before it can reach a mount.
            if is_stream_asset
                && let Err(e) =
                    vram_budget.validate_and_reserve(res_name, &norm_path, &verified_bytes)
            {
                result.errors.push(format!(
                    "{res_name}: stream asset {norm_path} rejected: {e}"
                ));
                res_ok = false;
                continue;
            }

            // Keep this job's own files: a later file of the same job must not evict them before
            // `load_verified_bundle` reads or mounts them (cache-pin-instances-01).
            cache.pin(&expected_hex);
            if is_toml {
                if let Ok(text) = std::str::from_utf8(&verified_bytes)
                    && let Ok(parsed) = parse_resource_toml(text)
                {
                    parsed_toml = Some(parsed);
                }
                continue;
            }
            if norm_path.starts_with('@') {
                import_shared.push(norm_path.clone());
                resolved_imports.insert(
                    norm_path.clone(),
                    IndexedFile {
                        rel_path: norm_path,
                        blake3_hex: expected_hex,
                        size_bytes: expected_size,
                        kind: FileKind::SharedScript,
                        disk_path,
                    },
                );
                continue;
            }
            match kind {
                FileKind::SharedScript => shared.push(norm_path.clone()),
                FileKind::ClientScript => client.push(norm_path.clone()),
                FileKind::NuiFile => nui_files.push(norm_path.clone()),
                FileKind::StreamAsset => stream_assets.push(norm_path.clone()),
                FileKind::ServerScript | FileKind::Manifest => continue,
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
            let manifest = if let Some(decl) = parsed_toml {
                let keep_declared = |decl_list: &[String], fallback: &[String]| -> Vec<String> {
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
                let mut ordered_import_shared = decl.imports.shared.clone();
                for imp in &import_shared {
                    if !ordered_import_shared.contains(imp) && !decl.imports.client.contains(imp) {
                        ordered_import_shared.push(imp.clone());
                    }
                }
                ResourceManifest {
                    resource: ResourceMeta {
                        api_version: decl.resource.api_version,
                        name: res_name.clone(),
                        version: decl.resource.version,
                        author: decl.resource.author,
                        description: decl.resource.description,
                        dependencies: decl.resource.dependencies,
                    },
                    capabilities: decl.capabilities,
                    imports: ImportsManifest {
                        shared: ordered_import_shared,
                        server: Vec::new(),
                        client: decl.imports.client,
                    },
                    scripts: ScriptsManifest {
                        shared: keep_declared(&decl.scripts.shared, &shared),
                        server: Vec::new(),
                        client: keep_declared(&decl.scripts.client, &client),
                    },
                    nui: NuiManifest {
                        page: decl.nui.page,
                        loadscreen: decl.nui.loadscreen,
                        loadscreen_manual_shutdown: decl.nui.loadscreen_manual_shutdown,
                        layer: decl.nui.layer,
                        cursor_allowed: decl.nui.cursor_allowed,
                        files: nui_files,
                    },
                    stream: StreamManifest {
                        assets: stream_assets,
                        dirs: Vec::new(),
                    },
                    exports: decl.exports,
                }
            } else {
                ResourceManifest {
                    resource: ResourceMeta {
                        api_version: 1,
                        name: res_name.clone(),
                        version: "1.0.0".to_owned(),
                        author: String::new(),
                        description: String::new(),
                        dependencies: Vec::new(),
                    },
                    capabilities: CapabilitiesManifest::default(),
                    imports: ImportsManifest {
                        shared: import_shared,
                        server: Vec::new(),
                        client: Vec::new(),
                    },
                    scripts: ScriptsManifest {
                        shared,
                        server: Vec::new(),
                        client,
                    },
                    nui: NuiManifest {
                        page: None,
                        loadscreen: None,
                        loadscreen_manual_shutdown: false,
                        layer: NuiLayer::Modal,
                        cursor_allowed: false,
                        files: nui_files,
                    },
                    stream: StreamManifest {
                        assets: stream_assets,
                        dirs: Vec::new(),
                    },
                    exports: ExportsManifest::default(),
                }
            };
            result.bundles.push(ResourceBundle {
                root_dir: cache_dir.clone(),
                manifest,
                files,
                resolved_imports,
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
                    .all(|d| loaded_names.contains(&d.name))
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
    live_end_batch();
    result
}

/// Waits between retries of an asset fetch the server throttled. A first join asks for every
/// file of every resource at once, past the asset server's per-IP burst (60 requests, 30 a
/// second after that), and a file given up on leaves its resource half-loaded: the NUI pages
/// then show as raw, unstyled HTML over the game.
const THROTTLE_RETRY_DELAYS_MS: [u64; 6] = [250, 500, 1000, 1500, 2000, 3000];

/// Runs `fetch`, again after a short wait while the server answers `429` (throttled) or `503`
/// (busy), up to [`THROTTLE_RETRY_DELAYS_MS`]. Runs on the resource-sync thread, never the game's.
fn fetch_with_throttle_retry(
    mut fetch: impl FnMut() -> io::Result<(u16, Vec<u8>)>,
    mut sleep: impl FnMut(Duration),
) -> io::Result<(u16, Vec<u8>)> {
    let mut delays = THROTTLE_RETRY_DELAYS_MS.iter();
    loop {
        let answer = fetch();
        match (&answer, delays.next()) {
            (Ok((429 | 503, _)), Some(ms)) => sleep(Duration::from_millis(*ms)),
            _ => return answer,
        }
    }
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
                LIVE_FILE_RECEIVED.fetch_add(n as u64, Ordering::Relaxed);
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

/// Fetches `path` from `addr` with RFC 9110 `Range: bytes=<offset>-` resume fallback when an
/// initial transfer is truncated short of `expected_size` (bounded to 4 resume attempts and
/// `max_body_bytes`).
pub fn http_get_with_range_resume(
    addr: SocketAddr,
    path: &str,
    expected_size: usize,
    max_body_bytes: usize,
) -> io::Result<(u16, Vec<u8>)> {
    let (status, mut body) = http_get_bounded(addr, path, max_body_bytes)?;
    if (status != 200 && status != 206) || body.len() >= expected_size {
        return Ok((status, body));
    }
    for _ in 0..4 {
        let offset = body.len();
        if offset >= expected_size || offset >= max_body_bytes {
            break;
        }
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nRange: bytes={offset}-\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes())?;
        stream.flush()?;

        let max_total = max_body_bytes
            .saturating_sub(offset)
            .saturating_add(16 * 1024);
        let mut resp = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if resp.len().saturating_add(n) > max_total {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "range response too large",
                        ));
                    }
                    resp.extend_from_slice(&chunk[..n]);
                    LIVE_FILE_RECEIVED.fetch_add(n as u64, Ordering::Relaxed);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        let Some(split) = resp.windows(4).position(|w| w == b"\r\n\r\n") else {
            break;
        };
        let header_str = std::str::from_utf8(&resp[..split])
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let part_status = header_str
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(0);
        let part_body = &resp[split + 4..];
        if part_status == 206 && !part_body.is_empty() {
            if body.len().saturating_add(part_body.len()) > max_body_bytes {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "body too large"));
            }
            body.extend_from_slice(part_body);
            if body.len() >= expected_size {
                return Ok((200, body));
            }
        } else if part_status == 200 && part_body.len() == expected_size {
            return Ok((200, part_body.to_vec()));
        } else {
            break;
        }
    }
    Ok((status, body))
}

// ============================================================================
// Client-Side Isolated Per-Resource Persistent KVP Store (<data-mp>\kvp\<res>.json)
// ============================================================================

/// Sanitizes a resource name into a flat, traversal-proof `<name>.json` filename.
pub fn sanitize_client_kvp_filename(resource: &str) -> Result<String, ScriptError> {
    let valid = validate_kvp_resource(resource)?;
    let mut out = String::with_capacity(valid.len().min(64) + 5);
    for ch in valid.chars().take(64) {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('_');
        }
    }
    if out.is_empty() || out.chars().all(|c| c == '_') {
        return Err(ScriptError::InvalidPayload(format!(
            "invalid resource name for client KVP filename: '{resource}'"
        )));
    }
    out.push_str(".json");
    Ok(out)
}

/// Persistent per-resource client KVP store backed by `<data-mp>\kvp\<sanitized_resource>.json`.
///
/// - Every write is validated through `crate::sp_isolation::guard_mp_write_path` (NEVER touches SP `data\`).
/// - Strictly bounded to [`MAX_CLIENT_KVP_KEYS_PER_RESOURCE`] (512) keys and
///   [`MAX_CLIENT_KVP_BYTES_PER_RESOURCE`] (512 KiB) serialized JSON per resource.
/// - Writes atomically via temp file + rename.
pub struct ClientJsonKvpStore {
    kvp_dir: PathBuf,
    cache: std::sync::Mutex<HashMap<String, BTreeMap<String, KvpValue>>>,
}

impl ClientJsonKvpStore {
    pub fn new(kvp_dir: PathBuf) -> Self {
        Self {
            kvp_dir,
            cache: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn resource_path(&self, resource: &str) -> Result<PathBuf, ScriptError> {
        let fname = sanitize_client_kvp_filename(resource)?;
        Ok(self.kvp_dir.join(fname))
    }

    fn load_resource_from_disk(
        &self,
        resource: &str,
    ) -> Result<BTreeMap<String, KvpValue>, ScriptError> {
        let path = self.resource_path(resource)?;
        if !path.is_file() {
            return Ok(BTreeMap::new());
        }
        let meta = std::fs::symlink_metadata(&path).map_err(|e| ScriptError::Runtime {
            resource: resource.to_owned(),
            message: format!("failed to stat client KVP file: {e}"),
        })?;
        if is_symlink_or_reparse_point(&meta) {
            return Err(ScriptError::SandboxViolation(
                "refusing to read client KVP through symlink/reparse point".to_owned(),
            ));
        }
        if meta.len() as usize > MAX_CLIENT_KVP_BYTES_PER_RESOURCE {
            return Err(ScriptError::PayloadTooLarge {
                got: meta.len() as usize,
                max: MAX_CLIENT_KVP_BYTES_PER_RESOURCE,
            });
        }
        let text = std::fs::read_to_string(&path).map_err(|e| ScriptError::Runtime {
            resource: resource.to_owned(),
            message: format!("failed to read client KVP file: {e}"),
        })?;
        Ok(parse_client_kvp_json(&text))
    }

    fn save_resource_to_disk(
        &self,
        resource: &str,
        entries: &BTreeMap<String, KvpValue>,
    ) -> Result<(), ScriptError> {
        if entries.len() > MAX_CLIENT_KVP_KEYS_PER_RESOURCE {
            return Err(ScriptError::SandboxViolation(format!(
                "client KVP key limit ({MAX_CLIENT_KVP_KEYS_PER_RESOURCE}) reached for '{resource}'"
            )));
        }
        let json = serialize_client_kvp_json(entries);
        if json.len() > MAX_CLIENT_KVP_BYTES_PER_RESOURCE {
            return Err(ScriptError::PayloadTooLarge {
                got: json.len(),
                max: MAX_CLIENT_KVP_BYTES_PER_RESOURCE,
            });
        }

        let safe_dir = crate::sp_isolation::guard_mp_write_path(&self.kvp_dir)
            .map_err(ScriptError::PermissionDenied)?;
        std::fs::create_dir_all(&safe_dir).map_err(|e| ScriptError::Runtime {
            resource: resource.to_owned(),
            message: format!("failed to create client KVP directory: {e}"),
        })?;

        let raw_target = self.resource_path(resource)?;
        let safe_target = crate::sp_isolation::guard_mp_write_path(&raw_target)
            .map_err(ScriptError::PermissionDenied)?;
        let raw_tmp = safe_target.with_extension("json.tmp");
        let safe_tmp = crate::sp_isolation::guard_mp_write_path(&raw_tmp)
            .map_err(ScriptError::PermissionDenied)?;

        {
            let mut f = std::fs::File::create(&safe_tmp).map_err(|e| ScriptError::Runtime {
                resource: resource.to_owned(),
                message: format!("failed to create client KVP temp file: {e}"),
            })?;
            f.write_all(json.as_bytes())
                .map_err(|e| ScriptError::Runtime {
                    resource: resource.to_owned(),
                    message: format!("failed to write client KVP temp file: {e}"),
                })?;
            f.sync_all().map_err(|e| ScriptError::Runtime {
                resource: resource.to_owned(),
                message: format!("failed to sync client KVP temp file: {e}"),
            })?;
        }
        // Atomic temp + rename (on Windows, remove existing target only if rename fails with AlreadyExists).
        if let Err(err) = std::fs::rename(&safe_tmp, &safe_target) {
            if safe_target.exists() {
                let _ = std::fs::remove_file(&safe_target);
                std::fs::rename(&safe_tmp, &safe_target).map_err(|e| ScriptError::Runtime {
                    resource: resource.to_owned(),
                    message: format!("failed to atomically replace client KVP file: {e}"),
                })?;
            } else {
                return Err(ScriptError::Runtime {
                    resource: resource.to_owned(),
                    message: format!("failed to rename client KVP temp file: {err}"),
                });
            }
        }
        Ok(())
    }

    fn with_resource_map<T>(
        &self,
        resource: &str,
        f: impl FnOnce(&mut BTreeMap<String, KvpValue>) -> Result<T, ScriptError>,
    ) -> Result<T, ScriptError> {
        let res = validate_kvp_resource(resource)?;
        let mut guard = self.cache.lock().expect("client kvp lock");
        if !guard.contains_key(&res) {
            let loaded = self.load_resource_from_disk(&res)?;
            guard.insert(res.clone(), loaded);
        }
        let map = guard.get_mut(&res).expect("resource map inserted");
        f(map)
    }
}

impl KvpBridge for ClientJsonKvpStore {
    fn get_kvp(&self, resource: &str, key: &str) -> Result<Option<KvpValue>, ScriptError> {
        let k = validate_kvp_key(key)?;
        self.with_resource_map(resource, |map| Ok(map.get(&k).cloned()))
    }

    fn set_kvp(&self, resource: &str, key: &str, value: KvpValue) -> Result<(), ScriptError> {
        let k = validate_kvp_key(key)?;
        validate_kvp_value(&value)?;
        self.with_resource_map(resource, |map| {
            if !map.contains_key(&k) && map.len() >= MAX_CLIENT_KVP_KEYS_PER_RESOURCE {
                return Err(ScriptError::SandboxViolation(format!(
                    "client KVP key limit ({MAX_CLIENT_KVP_KEYS_PER_RESOURCE}) reached for '{resource}'"
                )));
            }
            let prev = map.insert(k.clone(), value);
            if let Err(err) = self.save_resource_to_disk(resource, map) {
                match prev {
                    Some(old) => {
                        map.insert(k, old);
                    }
                    None => {
                        map.remove(&k);
                    }
                }
                return Err(err);
            }
            Ok(())
        })
    }

    fn delete_kvp(&self, resource: &str, key: &str) -> Result<bool, ScriptError> {
        let k = validate_kvp_key(key)?;
        self.with_resource_map(resource, |map| {
            let Some(prev) = map.remove(&k) else {
                return Ok(false);
            };
            if let Err(err) = self.save_resource_to_disk(resource, map) {
                map.insert(k, prev);
                return Err(err);
            }
            Ok(true)
        })
    }

    fn list_kvp_keys(&self, resource: &str, prefix: &str) -> Result<Vec<String>, ScriptError> {
        let pref = validate_kvp_prefix(prefix)?;
        self.with_resource_map(resource, |map| {
            Ok(map
                .keys()
                .filter(|k| k.starts_with(pref.as_str()))
                .cloned()
                .collect())
        })
    }
}

fn escape_kvp_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

fn serialize_client_kvp_json(entries: &BTreeMap<String, KvpValue>) -> String {
    let mut out = String::from("{\"entries\":[");
    for (idx, (k, v)) in entries.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str("{\"k\":\"");
        out.push_str(&escape_kvp_json_str(k));
        out.push_str("\",\"kind\":\"");
        out.push_str(v.kind().as_str());
        out.push_str("\",\"v\":\"");
        out.push_str(&escape_kvp_json_str(&v.to_storage_string()));
        out.push_str("\"}");
    }
    out.push_str("]}");
    out
}

fn parse_json_string_at(bytes: &[u8], start: usize) -> Option<(String, usize)> {
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    let mut out = String::new();
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Some((out, i + 1)),
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    return None;
                }
                match bytes[i] {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'u' if i + 4 < bytes.len() => {
                        let hex = std::str::from_utf8(&bytes[i + 1..i + 5]).ok()?;
                        let code = u32::from_str_radix(hex, 16).ok()?;
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                        }
                        i += 4;
                    }
                    other => out.push(other as char),
                }
                i += 1;
            }
            _ => {
                let rest = std::str::from_utf8(&bytes[i..]).ok()?;
                let ch = rest.chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    None
}

fn parse_client_kvp_json(text: &str) -> BTreeMap<String, KvpValue> {
    let mut map = BTreeMap::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let mut k: Option<String> = None;
            let mut kind: Option<String> = None;
            let mut v: Option<String> = None;
            i += 1;
            while i < bytes.len() && bytes[i] != b'}' {
                if bytes[i] == b'"' {
                    let Some((field, next_i)) = parse_json_string_at(bytes, i) else {
                        break;
                    };
                    i = next_i;
                    while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b':') {
                        i += 1;
                    }
                    if bytes.get(i) == Some(&b'"') {
                        let Some((val, after_val)) = parse_json_string_at(bytes, i) else {
                            break;
                        };
                        i = after_val;
                        match field.as_str() {
                            "k" => k = Some(val),
                            "kind" => kind = Some(val),
                            "v" => v = Some(val),
                            _ => {}
                        }
                        continue;
                    }
                }
                i += 1;
            }
            if let (Some(key), Some(kind_s), Some(raw_v)) = (k, kind, v)
                && let Some(parsed) = KvpValue::from_storage(&kind_s, &raw_v)
                && map.len() < MAX_CLIENT_KVP_KEYS_PER_RESOURCE
            {
                map.insert(key, parsed);
            }
        }
        i += 1;
    }
    map
}

#[cfg(test)]
mod asset_port_tests {
    use super::*;

    #[test]
    fn the_advertised_resource_port_replaces_the_guess() {
        let server: SocketAddr = "10.0.0.5:30120".parse().unwrap();
        assert_eq!(
            advertised_asset_http_addr(server, Some(&BagValue::Int(8080))),
            Some("10.0.0.5:8080".parse().unwrap())
        );
        // No resource HTTP server, a missing bag or junk: keep the default (UDP port + 2).
        assert_eq!(advertised_asset_http_addr(server, Some(&BagValue::Int(0))), None);
        assert_eq!(advertised_asset_http_addr(server, Some(&BagValue::Int(70_000))), None);
        assert_eq!(advertised_asset_http_addr(server, None), None);
        assert_eq!(
            advertised_asset_http_addr(server, Some(&BagValue::Str("8080".into()))),
            None
        );
    }
}

#[cfg(test)]
mod nui_attach_tests {
    use super::*;

    #[test]
    fn a_failed_nui_attach_is_not_reported_as_attached_and_backs_off() {
        let mut mgr = ClientResourceManager::new();
        // The isolation guard rejects the singleplayer data folder before any WebView2 work.
        let sp_dir = PathBuf::from(r"K:\Larp Game\data\nui-cache");
        assert!(!mgr.attach_nui_hwnd(0x1234, sp_dir.clone()));
        // Before the fix the second call found the window cached and answered "attached".
        assert!(!mgr.attach_nui_hwnd(0x1234, sp_dir.clone()));
        let (hwnd, dir, retry_at, failures) = mgr.nui_attach_retry.clone().unwrap();
        assert_eq!((hwnd, dir.as_path(), failures), (0x1234, sp_dir.as_path(), 1));
        assert!(retry_at > Instant::now());
        assert_eq!(mgr.nui_attached_hwnd, 0);
        // Backoff doubles per failure and stops at a minute.
        let now = Instant::now();
        for _ in 0..10 {
            mgr.note_nui_attach_failure(0x1234, sp_dir.clone(), now);
        }
        let (_, _, retry_at, failures) = mgr.nui_attach_retry.clone().unwrap();
        assert_eq!(failures, 11);
        assert_eq!(retry_at - now, Duration::from_secs(60));
    }
}

#[cfg(test)]
mod kvp_tests {
    use super::*;

    #[test]
    fn client_json_kvp_persists_isolates_and_rejects_sp_data() {
        let tmp =
            std::env::temp_dir().join(format!("americasm_client_kvp_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let kvp_dir = tmp.join("data-mp").join("kvp");

        {
            let store = ClientJsonKvpStore::new(kvp_dir.clone());
            store
                .set_kvp(
                    "hud_res",
                    "theme",
                    KvpValue::String("dark\n\"pro\"".to_owned()),
                )
                .unwrap();
            store
                .set_kvp("hud_res", "scale_int", KvpValue::Int(125))
                .unwrap();
            store
                .set_kvp("hud_res", "alpha", KvpValue::Float(0.85))
                .unwrap();
            store
                .set_kvp("other_res", "theme", KvpValue::String("light".to_owned()))
                .unwrap();

            // Resource A vs Resource B isolation
            assert_eq!(
                store.get_kvp("hud_res", "theme").unwrap(),
                Some(KvpValue::String("dark\n\"pro\"".to_owned()))
            );
            assert_eq!(
                store.get_kvp("other_res", "theme").unwrap(),
                Some(KvpValue::String("light".to_owned()))
            );
            assert_eq!(store.get_kvp("other_res", "scale_int").unwrap(), None);
        }

        // Re-open from disk to verify persistence across restarts
        {
            let reopened = ClientJsonKvpStore::new(kvp_dir.clone());
            assert_eq!(
                reopened.get_kvp("hud_res", "theme").unwrap(),
                Some(KvpValue::String("dark\n\"pro\"".to_owned()))
            );
            assert_eq!(
                reopened.get_kvp("hud_res", "scale_int").unwrap(),
                Some(KvpValue::Int(125))
            );
            assert_eq!(
                reopened.get_kvp("hud_res", "alpha").unwrap(),
                Some(KvpValue::Float(0.85))
            );
            assert_eq!(
                reopened.list_kvp_keys("hud_res", "s").unwrap(),
                vec!["scale_int".to_owned()]
            );
            assert!(reopened.delete_kvp("hud_res", "scale_int").unwrap());
            assert_eq!(reopened.get_kvp("hud_res", "scale_int").unwrap(), None);
        }

        // SP `data\` path MUST be rejected by guard_mp_write_path!
        let sp_bad_dir = tmp.join("Larp Game").join("data").join("kvp");
        let bad_store = ClientJsonKvpStore::new(sp_bad_dir);
        let err = bad_store
            .set_kvp("hud_res", "x", KvpValue::Int(1))
            .unwrap_err();
        assert!(matches!(err, ScriptError::PermissionDenied(_)));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sync_rejects_stream_asset_failing_content_validation() {
        let root = std::env::temp_dir().join(format!(
            "am_sync_validator_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let cache_dir = root.join("resource-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        // PE executable smuggled under a texture name.
        let mut bytes = b"MZ".to_vec();
        bytes.resize(256, 0);
        let hash = blake3::hash(&bytes);
        ResourceCacheStore::open(&cache_dir, vfs_budget_bytes(ServerProfile::default()))
            .unwrap()
            .put_verified(&hash.to_hex(), &bytes)
            .unwrap();

        let mut files = BTreeMap::new();
        files.insert(
            "stream/evil.dds".to_owned(),
            (*hash.as_bytes(), bytes.len() as u64),
        );
        let mut auth = AuthenticatedManifestMap::new();
        auth.insert("evilres".to_owned(), files);

        let res = run_sync_job(
            "127.0.0.1:1".parse().unwrap(),
            cache_dir,
            ServerProfile::default(),
            1,
            auth,
            Vec::new(),
        );
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(res.cached_hits, 1, "errors: {:?}", res.errors);
        assert!(
            res.bundles.is_empty(),
            "invalid stream asset must fail the resource"
        );
        assert!(
            res.errors
                .iter()
                .any(|e| e.contains("stream/evil.dds rejected")),
            "errors: {:?}",
            res.errors
        );
    }
}

#[cfg(test)]
mod audit_sync_tests {
    use super::*;

    fn unique_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "am_audit_sync_{label}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ))
    }

    // Use the real cache, job and VM paths. Hold the worker channels so the two
    // restarts always arrive before the first result can be applied.
    fn overlapping_reloads(stop_all: bool) -> Vec<String> {
        let root = unique_dir("reload");
        let cache_dir = root.join("resource-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let mut manager = ClientResourceManager::new();
        manager.cache_dir = cache_dir.clone();
        manager.asset_http_addr = Some("127.0.0.1:1".parse().unwrap());
        let (jobs, queued) = mpsc::channel();
        let (results, done) = mpsc::channel();
        manager.sync_job_tx = Some(jobs);
        manager.sync_rx = Some(done);

        let lua = b"RegisterCommand(GetCurrentResourceName(), function() end, false)";
        let hash = blake3::hash(lua);
        ResourceCacheStore::open(&cache_dir, vfs_budget_bytes(ServerProfile::default()))
            .unwrap()
            .put_verified(&hash.to_hex(), lua)
            .unwrap();
        let files = BTreeMap::from([(
            "client.lua".to_owned(),
            (*hash.as_bytes(), lua.len() as u64),
        )]);
        let auth = BTreeMap::from([("one".to_owned(), files.clone()), ("two".to_owned(), files)]);
        for name in auth.keys() {
            assert!(manager.handle_resource_hot_reload(name, &auth));
        }
        let job = queued.try_iter().last().unwrap();
        let batch = run_sync_job(
            job.asset_addr,
            job.cache_dir,
            job.profile,
            job.generation,
            job.auth_manifests,
            job.keep_hashes,
        );
        assert!(batch.errors.is_empty(), "{:?}", batch.errors);
        if stop_all {
            for name in auth.keys() {
                assert!(manager.handle_resource_stopped(name));
            }
        }
        results.send(batch).unwrap();
        manager.poll_and_tick(
            Instant::now(),
            BTreeMap::new(),
            &StateBagStore::default(),
            &[],
            None,
        );
        let names = manager.active_bundles.keys().cloned().collect();
        drop(manager);
        std::fs::remove_dir_all(root).unwrap();
        names
    }

    #[test]
    fn overlapping_reloads_keep_both_resources_running() {
        assert_eq!(overlapping_reloads(false), ["one", "two"]);
    }

    #[test]
    fn overlapping_reloads_cannot_restart_a_stopped_resource() {
        assert!(overlapping_reloads(true).is_empty());
    }

    #[test]
    fn sync_reports_resources_and_files_over_the_client_limit() {
        let root = unique_dir("limits");
        let cache_dir = root.join("resource-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();

        let mut too_many_resources = AuthenticatedManifestMap::new();
        for i in 0..=MAX_SYNC_RESOURCES {
            let mut files = BTreeMap::new();
            files.insert("client.lua".to_owned(), ([0u8; 32], 1u64));
            too_many_resources.insert(format!("res{i}"), files);
        }
        let res = run_sync_job(
            "127.0.0.1:1".parse().unwrap(),
            cache_dir.clone(),
            ServerProfile::default(),
            1,
            too_many_resources,
            Vec::new(),
        );
        assert!(res.bundles.is_empty());
        assert!(
            res.errors.iter().any(|e| e.contains("too many resources")),
            "errors: {:?}",
            res.errors
        );

        let mut files = BTreeMap::new();
        for i in 0..=MAX_FILES_PER_RESOURCE {
            files.insert(format!("f{i}.lua"), ([0u8; 32], 1u64));
        }
        let mut too_many_files = AuthenticatedManifestMap::new();
        too_many_files.insert("bigres".to_owned(), files);
        let res = run_sync_job(
            "127.0.0.1:1".parse().unwrap(),
            cache_dir,
            ServerProfile::default(),
            2,
            too_many_files,
            Vec::new(),
        );
        let _ = std::fs::remove_dir_all(&root);
        assert!(res.bundles.is_empty());
        assert!(
            res.errors
                .iter()
                .any(|e| e.contains("bigres: too many files")),
            "errors: {:?}",
            res.errors
        );
    }

    #[test]
    fn sync_job_keeps_files_of_active_bundles() {
        let dir = unique_dir("keep_hashes");
        std::fs::create_dir_all(dir.join("client")).unwrap();
        let manifest = "[resource]\nname = \"keep-test\"\nversion = \"1.0.0\"\n\n[scripts]\nclient = [\"client/main.lua\"]\n";
        std::fs::write(dir.join("resource.toml"), manifest).unwrap();
        std::fs::write(dir.join("client/main.lua"), "print('keep')\n").unwrap();
        let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
        let hashes = bundle_file_hashes([&bundle]);
        let _ = std::fs::remove_dir_all(&dir);
        // The client downloads the resource's own manifest too (for its NUI page, script order
        // and capabilities), so it is kept alongside the script.
        assert_eq!(
            hashes,
            vec![
                blake3::hash(b"print('keep')\n").to_hex().to_string(),
                blake3::hash(manifest.as_bytes()).to_hex().to_string(),
            ]
        );
    }

    #[test]
    fn stream_asset_is_stored_in_resource_cache_and_mounts() {
        let root = unique_dir("stream_mount");
        let cache_dir = root.join("resource-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let bytes = vec![0x11u8; 512];
        let hash = blake3::hash(&bytes);
        ResourceCacheStore::open(&cache_dir, vfs_budget_bytes(ServerProfile::default()))
            .unwrap()
            .put_verified(&hash.to_hex(), &bytes)
            .unwrap();
        let mut files = BTreeMap::new();
        files.insert(
            "stream/car.yft".to_owned(),
            (*hash.as_bytes(), bytes.len() as u64),
        );
        let mut auth = AuthenticatedManifestMap::new();
        auth.insert("carres".to_owned(), files);

        let res = run_sync_job(
            "127.0.0.1:1".parse().unwrap(),
            cache_dir.clone(),
            ServerProfile::default(),
            1,
            auth,
            Vec::new(),
        );
        assert_eq!(res.bundles.len(), 1, "errors: {:?}", res.errors);
        let file = &res.bundles[0].files["stream/car.yft"];
        let mut cache =
            ResourceCacheStore::open(&cache_dir, vfs_budget_bytes(ServerProfile::default()))
                .unwrap();
        let mount = MountTable::new();
        let mounted = mount.mount_file_pinned(
            "carres",
            &file.rel_path,
            &file.blake3_hex,
            file.size_bytes,
            file.disk_path.clone(),
            &mut cache,
        );
        let pinned = cache.is_pinned(&file.blake3_hex);
        drop(cache);
        let _ = std::fs::remove_dir_all(&root);
        assert!(mounted.is_ok(), "mount failed: {:?}", mounted.err());
        assert!(pinned);
    }
}

#[cfg(test)]
mod throttle_retry_tests {
    use super::*;

    #[test]
    fn throttled_asset_fetches_are_retried_then_given_up() {
        let mut calls = 0;
        let mut waited = Vec::new();
        let got = fetch_with_throttle_retry(
            || {
                calls += 1;
                Ok(if calls < 3 {
                    (429, Vec::new())
                } else {
                    (200, b"ok".to_vec())
                })
            },
            |d| waited.push(d.as_millis()),
        );
        assert_eq!(got.unwrap(), (200, b"ok".to_vec()));
        assert_eq!(waited, vec![250, 500]);

        let mut calls = 0;
        let got = fetch_with_throttle_retry(
            || {
                calls += 1;
                Ok((429, Vec::new()))
            },
            |_| {},
        );
        assert_eq!(got.unwrap().0, 429);
        assert_eq!(calls, THROTTLE_RETRY_DELAYS_MS.len() + 1);

        let mut calls = 0;
        let got = fetch_with_throttle_retry(
            || {
                calls += 1;
                Ok((404, Vec::new()))
            },
            |_| panic!("no wait for a final answer"),
        );
        assert_eq!((got.unwrap().0, calls), (404, 1));
    }
}
