//! Self-contained multiplayer runtime core for `americasm.asi`.
//!
//! Uses ONLY `americasm_aob`, `americasm_hook`, and `americasm_proto` (zero dependency on `larp-hle` or
//! `larp-loader`). Installs AOB-resolved `CTheScripts::UpdateAll` + `scrThread::CreateThread`
//! hooks, streams local player state over LMP2 encrypted UDP, sweeps story blips on
//! `g_BlipPool`, and unhooks cleanly on `DLL_PROCESS_DETACH`.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use americasm_hook::{CallSiteHook, EntryDetour, HookRegs, ffi_guard};
use americasm_proto::{
    BagTarget, BagValue, ClientEvent, ClientTransport, ConnectionStatus, KnownServersStore,
    MpConfig, NetEntityId, PlayerId, PlayerState, VehicleState, VoiceRange, WorldSyncEvent,
    normalize_server_endpoint,
};
use americasm_voice::{AudioBackendMode, ListenerPose, LiveAudioConfig, LiveAudioEngine};

use crate::discovery::{
    DiscoveredTitle, DiscoverySource, default_masterlist_url, is_readable_range, is_writable_range,
};
use crate::host_abi::{ValidatedHostAbi, is_host_ui_active};
use crate::isolation::{is_mp_enabled, resolve_config_path, resolve_identity_key_path_for};
use crate::overlay_ui::{InWorldHudSnapshot, LoadingStage, OverlayCommand};
use crate::pause_ui::{PauseUiHooks, pause_ui_hooks_enabled};
use crate::world_sync::StandaloneWorldSync;

/// host engine world sector scale (`32.0f` per sector).
const WORLD_SECTOR_SCALE: f32 = 32.0;

/// Compass N/S/E/W blip hash preserved by the story-blip sweeper.
const BLIP_COMPASS_HASH: u32 = 0xd981_9535;
const BLIP_STRIDE: usize = 0x150;

/// Minimum occupied entries in `PED_POOL` before considering the world loaded (avoids
/// triggering story-block on loading screens per `#77`).
const WORLD_READY_MIN_PEDS: u32 = 4;

/// Default story/mission/prologue script program hashes blocked once
/// `world_ready` is true and `switches.disable_story_missions` is enabled.
pub const STORY_DENY_HASHES: &[u32] = &[
    0xf024_c932,
    0xb5dd_d565,
    0x71bd_9cf7,
    0x2163_727e,
    0xf7ca_b3c1,
    0x72e7_3a29,
    0x41b6_3fe9,
];

/// Strips low 4-bit host engine pointer tags (`ptr & !0x0f`).
#[inline]
pub const fn untag_ptr(ptr: u64) -> usize {
    (ptr & !0x0f) as usize
}

/// Fast-path lock-free flag checked by `scrThread::CreateThread` detour.
static BLOCK_STORY_SCRIPTS: AtomicBool = AtomicBool::new(false);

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
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(meta) = fs::metadata(path)
        && meta.len() >= MAX_DIAG_LOG_BYTES
    {
        return;
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "[americasm.asi] {milestone}: {detail}");
    }
}

/// Truncates `<data-mp>/americasm_asi.log` cleanly on attach and writes the opening milestone.
pub fn reset_diag_log(path: &Path, detail: &str) {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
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

/// Spawns a lightweight 20 ms (`50 Hz`) background transport poll thread that keeps `ClientTransport`
/// handshaking and pumping whenever `tick_hook` is unavailable OR has not fired within the last
/// 100 ms (e.g. during boot / loading screens on unmodified third-party forks).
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
                let should_bg_poll = runtime_lock().try_lock().is_ok_and(|rt| {
                    rt.enabled
                        && (rt.tick_hook.is_none()
                            || rt
                                .last_script_tick
                                .is_none_or(|t| t.elapsed() >= Duration::from_millis(100)))
                });
                if !should_bg_poll {
                    continue;
                }
                drain_overlay_commands();
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    poll_transport_and_events(&mut rt);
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
    pending_despawn_all: bool,
    tick_hook: Option<CallSiteHook>,
    script_hook: Option<EntryDetour>,
    pause_ui_hooks: Option<PauseUiHooks>,
    last_state_send: Instant,
    last_voice_mix: Instant,
    last_blip_sweep: Instant,
    last_script_tick: Option<Instant>,
    connected_at: Option<Instant>,
    entered_world_notified: bool,
    world_ready: bool,
    character_locked: bool,
    last_error: Option<String>,
    scratch_remote_peds: Vec<(PlayerId, PlayerState)>,
    scratch_remote_vehs: Vec<(NetEntityId, VehicleState)>,
    scratch_speaker_positions: HashMap<PlayerId, [f32; 3]>,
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
            pending_despawn_all: false,
            tick_hook: None,
            script_hook: None,
            pause_ui_hooks: None,
            last_state_send: now,
            last_voice_mix: now,
            last_blip_sweep: now,
            last_script_tick: None,
            connected_at: None,
            entered_world_notified: false,
            world_ready: false,
            character_locked: false,
            last_error: None,
            scratch_remote_peds: Vec::new(),
            scratch_remote_vehs: Vec::new(),
            scratch_speaker_positions: HashMap::new(),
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
            r#"{{"enabled":{},"attached":{},"discovery_source":"{}","title_base":"0x{:016x}","status":"{}","encrypted":{},"identity_id":"{}","character_locked":{},"local_player_id":{},"player_count":{},"max_players":{},"server_profile":"{}","rtt_ms":{},"rx_packets_per_sec":{},"server":"{}","masterlist_url":"{}","host_ui_active":{},"overlay_active":{},"voice_enabled":{},"voice_live":{},"voice_headless":{},"voice_ptt":{},"blips_swept":{},"world_sync_ready":{},"remote_peds":{},"remote_vehicles":{},"pause_ui_hooks":{},"pause_tabs_hidden":{},"map_rails_hidden":{},"pause_apps_blocked":{},"last_error":"{}"}}"#,
            self.enabled,
            self.title.is_some(),
            source,
            base,
            sum.status.as_str(),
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
        let key_path = self.resolved_identity_path();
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
    let normalized = normalize_server_endpoint(server_addr);
    let mut transport = ClientTransport::new();
    if let Err(err) = transport.load_or_create_identity(key_path) {
        tracing::error!(%err, path = %key_path.display(), "asi: aborting connect after identity.key load failure");
        return Err(format!(
            "failed to load or create persistent identity at '{}': {err}",
            key_path.display()
        ));
    }
    let known_path = key_path.with_file_name("known_servers.json");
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
/// - Records optional `data_mp_dir`, `near_alloc`, and `register_tick_cb`.
/// - Installs the MP-only VEH crash handler into `<data_mp_dir>/asi-crash.log` when MP is enabled.
/// - If `module_base` & `module_size` were provided, attaches immediately via Layer 1; otherwise
///   leaves PEB/VAD discovery active as fallback and returns `true`.
pub fn init_host_abi(abi: ValidatedHostAbi) -> bool {
    ensure_initialized_from_hinst();
    let module_span = abi.module_base;
    let register_tick = abi.register_tick_cb;
    // Wire `HostAbi::near_alloc` directly into `cta-hook`'s ±2 GiB trampoline allocator!
    americasm_hook::register_near_allocator(abi.near_alloc);
    let crash_dir = {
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
            cfg_path.parent().map(Path::to_path_buf)
        } else {
            None
        }
    };

    if let Some(dir) = crash_dir {
        let _ = crate::crash::install_veh_crash_handler(&dir);
    }
    if let Some(reg_fn) = register_tick {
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
                "tick_rva=0x{:x} create_thread_rva=0x{:x} pause_ui={}",
                title.resolved.script_tick_call_site,
                title.resolved.scr_create_thread,
                title.pause_ui.is_some()
            ),
        );

        if let Some(mp_dir) = ini_path.parent() {
            let _ = crate::crash::install_veh_crash_handler(mp_dir);
        }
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
            match unsafe { CallSiteHook::install_after(tick_site, on_script_tick, 0) } {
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

        BLOCK_STORY_SCRIPTS.store(false, Ordering::Relaxed);
        rt.title = Some(title);
        rt.tick_hook = tick_hook;
        rt.script_hook = script_hook;
        rt.pause_ui_hooks = pause_ui_hooks;
        rt.pending_despawn_all = false;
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
        let res = connect_transport_unlocked(&key_path, &server, &nick, model);
        if let Ok(mut rt) = runtime_lock().lock() {
            match res {
                Ok(connected) => {
                    rt.transport.disconnect("reconnecting");
                    rt.transport = connected;
                    rt.last_error = None;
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
    rt.character_locked = false;
    match res {
        Ok(connected) => {
            rt.transport.disconnect("switching server");
            rt.transport = connected;
            rt.last_error = None;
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

/// Disconnects the active LMP2 session cleanly.
pub fn disconnect(reason: &str) -> bool {
    crate::diag_log::log("disconnect", &format!("reason={reason}"));
    let Ok(mut rt) = runtime_lock().lock() else {
        return false;
    };
    rt.transport.disconnect(reason);
    rt.voice = None;
    rt.pending_despawn_all = true;
    rt.world_sync.queue_env_release();
    rt.character_locked = false;
    true
}

/// Lock-free teardown signal used when `DLL_PROCESS_DETACH` fires during process exit
/// (`reserved != null`), avoiding any risk of deadlocking on killed threads holding `RUNTIME`.
pub fn mark_detaching() {
    DETACHING.store(true, Ordering::SeqCst);
    BLOCK_STORY_SCRIPTS.store(false, Ordering::SeqCst);
    crate::pause_ui::deactivate();
}

/// Cleanly disconnects and unhooks all `americasm_hook` trampolines (called ONLY on explicit
/// `FreeLibrary` `DLL_PROCESS_DETACH` where `reserved == null`).
pub fn detach() {
    mark_detaching();
    crate::overlay_d3d12::uninstall_overlay_hooks();
    crate::crash::uninstall_veh_crash_handler();
    if let Ok(mut rt) = runtime_lock().lock() {
        rt.transport.disconnect("dll detach");
        rt.voice = None;
        rt.world_sync.clear_tracking();
        rt.pause_ui_hooks = None;
        rt.tick_hook = None;
        rt.script_hook = None;
        rt.title = None;
        rt.world_ready = false;
        rt.pending_despawn_all = false;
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

/// Main-thread script tick callback (`CTheScripts::Process->UpdateAll` after-hook).
///
/// Inspects `cl = (regs.rcx & 0xff)`: when `cl != 0` (game paused / loading screen), keeps the
/// UDP transport alive via `poll()` but skips all host engine entity mutations.
extern "C" fn on_script_tick(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_script_tick", (), || {
        // SAFETY: `regs` is our 16-byte aligned HookRegs frame (or null if invoked synthetically).
        let paused = !regs.is_null() && ((unsafe { (*regs).rcx } & 0xff) != 0);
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
            OverlayCommand::Connect { endpoint, .. } => {
                let (nick, model) = runtime_lock()
                    .try_lock()
                    .map(|rt| (rt.config.nickname.clone(), rt.config.ped_model))
                    .unwrap_or_else(|_| ("Player".to_owned(), 0));
                crate::overlay_d3d12::notify_loading_stage(LoadingStage::SecuringSession);
                let _ = std::thread::Builder::new()
                    .name("cta-asi-connect".to_owned())
                    .spawn(move || {
                        if !connect(&endpoint, &nick, model) {
                            crate::overlay_d3d12::notify_disconnected(Some(format!(
                                "Failed to connect to {endpoint}"
                            )));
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
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    let _ = rt.transport.send_chat(&text);
                }
            }
            OverlayCommand::SetPtt(active) => {
                let _ = set_push_to_talk(active);
            }
            OverlayCommand::RefreshDirectory => {
                crate::overlay_d3d12::trigger_directory_refresh();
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
                rt.connected_at = Some(Instant::now());
                rt.entered_world_notified = false;
                rt.ensure_voice_initialized();
                crate::overlay_d3d12::notify_loading_stage(LoadingStage::SyncingWorld);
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
            ClientEvent::Disconnected { reason } => {
                let log_path = rt.diag_log_path();
                append_diag_log(&log_path, "disconnected", &reason);
                crate::diag_log::log("disconnected", &format!("reason={reason}"));
                rt.voice = None;
                rt.connected_at = None;
                rt.entered_world_notified = false;
                rt.pending_despawn_all = true;
                rt.world_sync.queue_env_release();
                crate::overlay_d3d12::notify_disconnected(Some(reason));
            }
            _ => {}
        }
    }
    for ev in rt.transport.drain_world_events() {
        match ev {
            WorldSyncEvent::CharacterResult(res) => {
                rt.character_locked = res.locked;
            }
            WorldSyncEvent::WorldEnvState(env) => {
                if rt.config.switches.server_controls_time_weather {
                    rt.world_sync.queue_env_state(env);
                }
            }
            _ => {}
        }
    }

    // Never trap upstream-fork players indefinitely on opaque `3/4 Synchronizing World State`:
    // on upstream forks without built-in boot auto-skip, the game underneath may be waiting on
    // its Account Picker / Press A / Title screen for keyboard or pad input! Once connected,
    // release the opaque loading cover after 800 ms (or immediately once `world_ready`) so the
    // player sees and controls the game while live world sync finishes in the background.
    if rt.transport.status() == ConnectionStatus::Connected
        && !rt.entered_world_notified
        && (rt.world_ready
            || rt
                .connected_at
                .is_some_and(|t| t.elapsed() >= Duration::from_millis(800)))
    {
        rt.entered_world_notified = true;
        if crate::overlay_d3d12::is_overlay_active() {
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
                local_nickname: rt.config.nickname.clone(),
                cash: None,
                bank: None,
                voice_enabled: rt.enable_voice,
                voice_ptt: rt.voice_ptt,
                voice_range: rt.voice_range,
                peers,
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

    drain_overlay_commands();

    let Ok(mut rt) = runtime_lock().try_lock() else {
        return;
    };
    rt.last_script_tick = Some(Instant::now());
    let Some(title) = rt.title else {
        return;
    };

    // Refresh per-tick VirtualQuery PageCache epoch so reprotected pages are never stale across ticks.
    crate::discovery::bump_page_cache_epoch();

    poll_transport_and_events(&mut rt);

    // Never read/mutate live host engine entities while paused or on loading screens (`cl != 0`).
    if paused {
        return;
    }

    let now = Instant::now();
    // Safely read LOCAL_PLAYER (untagged) and verify `in_play` (present in `PED_POOL` + occupancy >= 4).
    let local_ped = read_u64_safe(title.base + title.resolved.local_player)
        .map(untag_ptr)
        .unwrap_or(0);
    let ped_pool_global = title.base + title.resolved.ped_pool;
    let in_play = local_ped != 0 && compute_local_ped_slot(ped_pool_global, local_ped).is_some();
    if in_play
        && !rt.world_ready
        && ped_pool_occupied_count(ped_pool_global) >= WORLD_READY_MIN_PEDS
    {
        rt.world_ready = true;
        crate::diag_log::log("world_ready", "local_ped_active=true");
        BLOCK_STORY_SCRIPTS.store(rt.config.switches.disable_story_missions, Ordering::Relaxed);
        crate::pause_ui::sync_switches(true, &rt.config.switches);
    }

    let local_state = if in_play {
        read_local_player_state(local_ped)
    } else {
        None
    };

    if let Some(ref state) = local_state
        && rt.transport.status() == ConnectionStatus::Connected
        && now.saturating_duration_since(rt.last_state_send) >= Duration::from_millis(33)
    {
        rt.last_state_send = now;
        let _ = rt.transport.send_local_state(state);
    }

    // Standalone AOB-resolved remote-ped, remote-vehicle 6-DOF, and server clock/weather sync!
    if rt.world_ready && in_play {
        if rt.pending_despawn_all {
            rt.pending_despawn_all = false;
            // SAFETY: running on main script tick thread with valid `title`.
            unsafe { rt.world_sync.despawn_all(title) };
        } else if rt.transport.status() == ConnectionStatus::Connected
            && let Some(ref lp) = local_state
        {
            let rt_ref = &mut *rt;
            rt_ref.scratch_remote_peds.clear();
            for (&pid, rp) in rt_ref.transport.remote_players() {
                if let Some(st) = rp.latest_state() {
                    rt_ref.scratch_remote_peds.push((pid, st.clone()));
                }
            }
            rt_ref.scratch_remote_vehs.clear();
            for (&vid, vst) in rt_ref.transport.vehicles() {
                rt_ref.scratch_remote_vehs.push((vid, vst.clone()));
            }
            let control_env = rt_ref.config.switches.server_controls_time_weather;
            if crate::overlay_d3d12::is_overlay_active() {
                crate::overlay_d3d12::notify_entered_world();
                let sum = rt_ref.transport.summary();
                let local_target = sum.local_player_id.map(BagTarget::Player);
                let bag_i64 = |keys: &[&str]| -> Option<i64> {
                    let tgt = local_target?;
                    keys.iter()
                        .find_map(|&k| match rt_ref.transport.get_state_bag(tgt, k) {
                            Some(BagValue::Int(v)) => Some(*v),
                            _ => None,
                        })
                };
                let peers = rt_ref
                    .transport
                    .remote_players()
                    .iter()
                    .map(|(&pid, rp)| (pid.raw(), rp.nickname.clone()))
                    .collect();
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
                    local_nickname: rt_ref.config.nickname.clone(),
                    cash: bag_i64(&["economy:cash", "cash"]),
                    bank: bag_i64(&["economy:bank", "bank"]),
                    voice_enabled: rt_ref.enable_voice,
                    voice_ptt: rt_ref.voice_ptt,
                    voice_range: rt_ref.voice_range,
                    peers,
                });
            }
            // SAFETY: running on main script tick thread with valid `title`.
            unsafe {
                rt_ref.world_sync.step_main_thread(
                    title,
                    local_ped,
                    lp.pos,
                    &rt_ref.scratch_remote_peds,
                    &rt_ref.scratch_remote_vehs,
                    control_env,
                    now,
                );
            }

            // 48 kHz Opus voice TX/RX proximity spatial pump (strictly MP-connected, graceful headless).
            if rt_ref.enable_voice {
                rt_ref.ensure_voice_initialized();
                let local_id = rt_ref.transport.local_player_id();
                let incoming_voice = rt_ref.transport.drain_voice_frames();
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
                        let (sin_h, cos_h) = lp.heading.sin_cos();
                        let listener = ListenerPose {
                            pos: lp.pos,
                            forward: [-sin_h, cos_h, 0.0],
                            right: [cos_h, sin_h, 0.0],
                        };
                        let _ = voice.step_rx_mix(listener, &rt_ref.scratch_speaker_positions, now);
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

    #[test]
    fn attach_discovered_yields_all_hooks_when_host_ui_is_active() {
        use crate::discovery::{ResolvedExtendedSync, ResolvedHostCore};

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
