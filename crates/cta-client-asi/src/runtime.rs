//! Self-contained multiplayer runtime core for `cta_mp.asi`.
//!
//! Uses only `cta_aob`, `cta_hook`, and `larp_mp_proto`. Host signatures and optional
//! script-hash filters are supplied at runtime via a user-provided TOML [`SignatureProfile`]
//! (`CTA_SIGNATURES_PATH` or `cta-signatures.toml` beside the DLL). If no profile file is
//! present, the client logs cleanly and remains safely dormant without crashing.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use cta_aob::SignatureProfile;
use cta_hook::{CallSiteHook, EntryDetour, HookRegs};
use larp_mp_proto::{ClientTransport, MpConfig, WorldSyncEvent};

use crate::discovery::{DiscoveredHost, DiscoverySource};
use crate::isolation::{
    is_mp_enabled, resolve_config_path, resolve_identity_key_path, resolve_identity_key_path_for,
    resolve_signatures_path,
};

/// Fast-path lock-free flag checked by an optional `create_thread` detour.
static BLOCK_DENIED_SCRIPTS: AtomicBool = AtomicBool::new(false);

/// Fast-path lock-free stop signal for the background discovery thread.
static DETACHING: AtomicBool = AtomicBool::new(false);

static DENY_HASHES: OnceLock<Mutex<Vec<u32>>> = OnceLock::new();
static RUNTIME: OnceLock<Mutex<AsiRuntime>> = OnceLock::new();

fn deny_hashes_lock() -> &'static Mutex<Vec<u32>> {
    DENY_HASHES.get_or_init(|| Mutex::new(Vec::new()))
}

pub struct AsiRuntime {
    dll_dir: Option<PathBuf>,
    enabled: bool,
    host: Option<DiscoveredHost>,
    config_path: Option<PathBuf>,
    config: MpConfig,
    transport: ClientTransport,
    tick_hook: Option<CallSiteHook>,
    script_hook: Option<EntryDetour>,
    character_locked: bool,
    last_error: Option<String>,
}

// SAFETY: `AsiRuntime` is strictly synchronized behind the global `RUNTIME` `Mutex`.
unsafe impl Send for AsiRuntime {}

impl AsiRuntime {
    fn new() -> Self {
        Self {
            dll_dir: None,
            enabled: false,
            host: None,
            config_path: None,
            config: MpConfig::default(),
            transport: ClientTransport::new(),
            tick_hook: None,
            script_hook: None,
            character_locked: false,
            last_error: None,
        }
    }

    pub fn is_attached(&self) -> bool {
        self.host.is_some()
    }

    pub fn status_json(&self) -> String {
        let sum = self.transport.summary();
        let identity = self
            .transport
            .identity_id()
            .map_or("", |id| id.as_str());
        let source = self
            .host
            .as_ref()
            .map_or("none", |h| h.source.as_str());
        let base = self.host.as_ref().map_or(0, |h| h.base);
        let resolved_symbols = self.host.as_ref().map_or(0, |h| h.resolved.len());
        let local_id = sum.local_player_id.map_or(0, |p| p.raw());
        let err = sum
            .last_error
            .as_deref()
            .or(self.last_error.as_deref())
            .unwrap_or("");
        format!(
            r#"{{"enabled":{},"attached":{},"discovery_source":"{}","host_base":"0x{:016x}","resolved_symbols":{},"status":"{}","encrypted":{},"identity_id":"{}","character_locked":{},"local_player_id":{},"player_count":{},"max_players":{},"server_profile":"{}","rtt_ms":{},"rx_packets_per_sec":{},"server":"{}","last_error":"{}"}}"#,
            self.enabled,
            self.host.is_some(),
            source,
            base,
            resolved_symbols,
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
            escape_json(err),
        )
    }

    fn ensure_identity_loaded(&mut self) -> Result<(), String> {
        if self.transport.identity_id().is_some() {
            return Ok(());
        }
        let key_path = match self.config_path.as_deref() {
            Some(cfg) => resolve_identity_key_path_for(cfg),
            None => resolve_identity_key_path(self.dll_dir.as_deref()),
        };
        if let Err(err) = self.transport.load_or_create_identity(&key_path) {
            let msg = format!(
                "failed to load or create persistent identity at '{}': {err}",
                key_path.display()
            );
            tracing::error!(%err, path = %key_path.display(), "cta-mp: aborting connect after identity.key load failure");
            self.last_error = Some(msg.clone());
            return Err(msg);
        }
        let known_path = key_path.with_file_name("known_servers.json");
        self.transport.set_known_servers_path(&known_path);
        Ok(())
    }
}

pub fn runtime_lock() -> &'static Mutex<AsiRuntime> {
    RUNTIME.get_or_init(|| Mutex::new(AsiRuntime::new()))
}

/// Initializes `dll_dir` and evaluates the singleplayer isolation gate.
pub fn init_isolation(dll_dir: Option<PathBuf>) -> bool {
    let enabled = is_mp_enabled(dll_dir.as_deref());
    if let Ok(mut rt) = runtime_lock().lock() {
        rt.dll_dir = dll_dir;
        rt.enabled = enabled;
    }
    enabled
}

/// Loads the user-supplied TOML [`SignatureProfile`] from `CTA_SIGNATURES_PATH` or
/// `cta-signatures.toml` beside the DLL. Logs cleanly and returns `None` if absent or invalid.
pub fn load_runtime_signature_profile() -> Option<SignatureProfile> {
    let dll_dir = runtime_lock()
        .lock()
        .ok()
        .and_then(|rt| rt.dll_dir.clone());
    let path = resolve_signatures_path(dll_dir.as_deref());
    load_signature_profile_from_path(&path)
}

/// Loads a [`SignatureProfile`] from `path`, logging cleanly and returning `None` if absent.
pub fn load_signature_profile_from_path(path: &Path) -> Option<SignatureProfile> {
    if !path.is_file() {
        tracing::info!(
            path = %path.display(),
            "cta-mp: no signature profile found; remaining unattached"
        );
        return None;
    }
    match SignatureProfile::from_toml_file(path) {
        Ok(profile) => Some(profile),
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                %err,
                "cta-mp: failed to parse signature profile; remaining unattached"
            );
            None
        }
    }
}

/// Attaches the standalone runtime to a discovered host PE module using symbols resolved
/// from `profile`, installs optional `cta_hook` hooks, loads isolated `multiplayer.ini` +
/// `identity.key`, and optionally auto-connects over LMP2 encrypted UDP.
pub fn attach_discovered(host: DiscoveredHost, profile: &SignatureProfile) -> bool {
    let Ok(mut rt) = runtime_lock().lock() else {
        return false;
    };
    if !rt.enabled {
        rt.enabled = is_mp_enabled(rt.dll_dir.as_deref());
        if !rt.enabled {
            return false;
        }
    }
    if rt.host.is_some() {
        return true;
    }

    let ini_path = resolve_config_path(rt.dll_dir.as_deref());
    rt.config = MpConfig::load_or_default(&ini_path);
    rt.config_path = Some(ini_path);
    let identity_ready = rt.ensure_identity_loaded().is_ok();

    let tick_hook = if let Some(tick_rva) = host.resolved.get("script_tick_call_site") {
        // SAFETY: `tick_rva` was uniquely resolved by the user-supplied signature profile.
        match unsafe { CallSiteHook::install_after(host.base + tick_rva, on_script_tick, 0) } {
            Ok(h) => Some(h),
            Err(err) => {
                rt.last_error = Some(format!("tick hook failed: {err}"));
                return false;
            }
        }
    } else {
        None
    };

    let script_hook = if let Some(create_rva) = host.resolved.get("create_thread") {
        if let Ok(mut hashes) = deny_hashes_lock().lock() {
            *hashes = profile.deny_hashes.clone();
        }
        // SAFETY: `create_rva` was uniquely resolved by the user-supplied signature profile.
        match unsafe { EntryDetour::install(host.base + create_rva, on_create_thread, 0) } {
            Ok(h) => Some(h),
            Err(err) => {
                tracing::warn!(%err, "optional create_thread detour failed; continuing");
                None
            }
        }
    } else {
        None
    };

    BLOCK_DENIED_SCRIPTS.store(
        rt.config.switches.disable_story_missions && !profile.deny_hashes.is_empty(),
        Ordering::Relaxed,
    );
    crate::pause_ui::sync_switches(true, &rt.config.switches);
    rt.host = Some(host);
    rt.tick_hook = tick_hook;
    rt.script_hook = script_hook;
    rt.character_locked = false;
    rt.last_error = None;

    if rt.config.auto_connect && identity_ready {
        let server = rt.config.server.clone();
        let nick = rt.config.nickname.clone();
        let model = rt.config.ped_model;
        if let Err(err) = rt.transport.connect(&server, nick, model) {
            rt.last_error = Some(err.to_string());
        }
    }
    true
}

/// Connects `ClientTransport` to `server_addr` over LMP2 encrypted UDP, ensuring the
/// persistent Ed25519 `identity.key` is loaded before handshake.
pub fn connect(server_addr: &str, nickname: &str, ped_model: u64) -> bool {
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
    if rt.ensure_identity_loaded().is_err() {
        return false;
    }
    rt.config.server = server_addr.to_owned();
    rt.config.nickname = nickname.to_owned();
    rt.config.ped_model = ped_model;
    rt.character_locked = false;
    match rt.transport.connect(server_addr, nickname, ped_model) {
        Ok(()) => {
            rt.last_error = None;
            true
        }
        Err(err) => {
            rt.last_error = Some(err.to_string());
            false
        }
    }
}

/// Disconnects the active LMP2 session cleanly.
pub fn disconnect(reason: &str) -> bool {
    let Ok(mut rt) = runtime_lock().lock() else {
        return false;
    };
    rt.transport.disconnect(reason);
    rt.character_locked = false;
    true
}

/// Lock-free teardown signal used when `DLL_PROCESS_DETACH` fires during process exit.
pub fn mark_detaching() {
    DETACHING.store(true, Ordering::SeqCst);
    BLOCK_DENIED_SCRIPTS.store(false, Ordering::SeqCst);
    crate::pause_ui::deactivate();
}

/// Cleanly disconnects and unhooks all `cta_hook` trampolines.
pub fn detach() {
    mark_detaching();
    if let Ok(mut rt) = runtime_lock().lock() {
        rt.transport.disconnect("dll detach");
        rt.tick_hook = None;
        rt.script_hook = None;
        rt.host = None;
        rt.character_locked = false;
    }
}

pub fn is_detaching() -> bool {
    DETACHING.load(Ordering::Relaxed)
}

/// Layer 1 host attach helper using the runtime TOML signature profile.
pub fn try_attach_host(base: usize, size: usize) -> bool {
    if let Ok(mut rt) = runtime_lock().lock()
        && !rt.enabled
    {
        rt.enabled = is_mp_enabled(rt.dll_dir.as_deref());
        if !rt.enabled {
            return false;
        }
    }
    let Some(profile) = load_runtime_signature_profile() else {
        return false;
    };
    // SAFETY: `validate_mapped_candidate` checks `VirtualQuery` readability before reading PE headers.
    let Some(host) = (unsafe {
        crate::discovery::validate_mapped_candidate(base, size, DiscoverySource::HostExport, &profile)
    }) else {
        return false;
    };
    attach_discovered(host, &profile)
}

/// Generic main-thread tick callback polling the encrypted LMP2 transport.
extern "C" fn on_script_tick(_regs: *mut HookRegs, _user: usize) {
    if DETACHING.load(Ordering::Relaxed) {
        return;
    }
    let Ok(mut rt) = runtime_lock().try_lock() else {
        return;
    };
    if rt.host.is_none() {
        return;
    }
    let _ = rt.transport.poll();
    for ev in rt.transport.drain_world_events() {
        if let WorldSyncEvent::CharacterResult(res) = ev {
            rt.character_locked = res.locked;
        }
    }
}

/// Generic entry detour filtering profile-configured script hashes.
extern "C" fn on_create_thread(regs: *mut HookRegs, _user: usize) {
    if !BLOCK_DENIED_SCRIPTS.load(Ordering::Relaxed) {
        return;
    }
    // SAFETY: `regs` is our valid 16-byte aligned HookRegs frame.
    let r = unsafe { &mut *regs };
    let prog_hash = r.rcx as u32;
    if let Ok(hashes) = deny_hashes_lock().try_lock()
        && hashes.contains(&prog_hash)
    {
        r.rcx = 0;
    }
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
