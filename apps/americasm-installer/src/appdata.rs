//! Canonical Single-EXE `%LOCALAPPDATA%\AmericasM\` AppData layout, bootstrap, legacy migration,
//! and launcher configuration persistence.
//!
//! Layout under `%LOCALAPPDATA%\AmericasM\` (or `AMERICASM_APPDATA_DIR` override):
//! - `AmericasM.app\` — self-installed single executable (`AmericasM.exe`), `launcher-config.json`,
//!   `americasm_version.txt`, `americasm-signatures.toml`
//! - `data-mp\` — `known_servers.json`, `keybinds.json`, `kvp\`, `stream-cache\`, `nui-cache\`,
//!   `resource-cache\`, `netdumps\`, `identity.key`, `7952987A\settings.ini`
//! - `logs\` — `americasm.log`, `americasm-play.log`, `asi-crash.log`
//!
//! 100% safe Rust (`#![forbid(unsafe_code)]`) with zero heavy dependencies.
//! Singleplayer `<target>\data\` is NEVER modified.

#![forbid(unsafe_code)]

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::{
    DATA_MP_SUBDIR, InstallOptions, InstallerError, KNOWN_SERVERS_FILENAME, PLAY_SHORTCUT_FILENAME,
    ProtocolRegistrationSpec, SIGNATURES_TOML_FILENAME, START_MENU_SUBDIR, ShortcutSpec,
    VERSION_FILENAME, atomic_write, build_hkcu_protocol_spec, escape_json,
    guard_installer_mp_write_path, is_symlink_or_reparse_point, parse_flat_json_strings,
    register_americasm_url_protocol_hkcu, validate_target_dir,
};

/// Environment variable overriding the root AppData directory (defaults to `%LOCALAPPDATA%\AmericasM`).
pub const AMERICASM_APPDATA_DIR_ENV: &str = "AMERICASM_APPDATA_DIR";
/// Environment variable forcing portable `<target>\data-mp\` mode when truthy (`1`/`true`/`yes`/`on`).
pub const AMERICASM_PORTABLE_ENV: &str = "AMERICASM_PORTABLE";

/// Root folder name under `%LOCALAPPDATA%`.
pub const APPDATA_ROOT_SUBDIR: &str = "AmericasM";
/// Self-installed application subdirectory (`<root>\AmericasM.app`).
pub const APP_SUBDIR: &str = "AmericasM.app";
/// Logs subdirectory (`<root>\logs`).
pub const LOGS_SUBDIR: &str = "logs";
/// Client KVP storage subdirectory (`<root>\data-mp\kvp`).
pub const KVP_SUBDIR: &str = "kvp";
/// Stream cache subdirectory (`<root>\data-mp\stream-cache`).
pub const STREAM_CACHE_SUBDIR: &str = "stream-cache";
/// NUI cache subdirectory (`<root>\data-mp\nui-cache`).
pub const NUI_CACHE_SUBDIR: &str = "nui-cache";
/// Resource cache subdirectory (`<root>\data-mp\resource-cache`).
pub const RESOURCE_CACHE_SUBDIR: &str = "resource-cache";
/// Netdump capture subdirectory (`<root>\data-mp\netdumps`).
pub const NETDUMPS_SUBDIR: &str = "netdumps";
/// Title profile subdirectory (`<root>\data-mp\7952987A`).
pub const TITLE_PROFILE_SUBDIR: &str = "7952987A";

/// Self-installed single-executable filename inside `AmericasM.app\`.
pub const SINGLE_EXE_FILENAME: &str = "AmericasM.exe";
/// JSON launcher configuration filename inside `AmericasM.app\`.
pub const LAUNCHER_CONFIG_JSON_FILENAME: &str = "launcher-config.json";
/// Client keybinds filename inside `data-mp\`.
pub const KEYBINDS_FILENAME: &str = "keybinds.json";
/// Persistent Ed25519 player identity key filename inside `data-mp\`.
pub const IDENTITY_KEY_FILENAME: &str = "identity.key";
/// Settings INI filename inside `data-mp\7952987A\`.
pub const SETTINGS_INI_FILENAME: &str = "settings.ini";
/// Diagnostic log filename inside `logs\`.
pub const DIAG_LOG_FILENAME: &str = "americasm.log";
/// Launcher stdout/stderr log filename inside `logs\`.
pub const PLAY_LOG_FILENAME: &str = "americasm-play.log";
/// ASI crash log filename inside `logs\`.
pub const ASI_CRASH_LOG_FILENAME: &str = "asi-crash.log";

/// Maximum executable size copied during single-exe AppData bootstrap (`128 MiB`).
const MAX_SINGLE_EXE_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum file size migrated from legacy `<target>\data-mp\` (`4 MiB`).
const MAX_MIGRATE_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum size of `launcher-config.json` (`32 KiB`).
const MAX_LAUNCHER_CONFIG_JSON_BYTES: u64 = 32 * 1024;

/// Legacy user-data files migrated read-only from `<target>\data-mp\` into `<appdata>\data-mp\`.
const LEGACY_MIGRATION_FILES: &[&str] = &[
    KNOWN_SERVERS_FILENAME,
    KEYBINDS_FILENAME,
    IDENTITY_KEY_FILENAME,
];

/// Canonical `%LOCALAPPDATA%\AmericasM\` directory layout.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppDataLayout {
    pub root: PathBuf,
    pub app_dir: PathBuf,
    pub data_mp_dir: PathBuf,
    pub logs_dir: PathBuf,
}

impl AppDataLayout {
    /// Constructs a canonical layout anchored at `root`.
    pub fn from_root(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let app_dir = root.join(APP_SUBDIR);
        let data_mp_dir = root.join(DATA_MP_SUBDIR);
        let logs_dir = root.join(LOGS_SUBDIR);
        Self {
            root,
            app_dir,
            data_mp_dir,
            logs_dir,
        }
    }

    /// Resolves the canonical AppData layout from environment variables:
    /// `AMERICASM_APPDATA_DIR` -> `%LOCALAPPDATA%\AmericasM` -> `%APPDATA%\AmericasM` -> `$HOME/.local/share/AmericasM`.
    pub fn resolve() -> Option<Self> {
        let appdata_override = std::env::var(AMERICASM_APPDATA_DIR_ENV).ok();
        let local_appdata = std::env::var("LOCALAPPDATA").ok();
        let appdata = std::env::var("APPDATA").ok();
        let home = std::env::var("HOME").ok();
        Self::resolve_with_env(
            appdata_override.as_deref(),
            local_appdata.as_deref(),
            appdata.as_deref(),
            home.as_deref(),
        )
    }

    /// Deterministic testable core of [`AppDataLayout::resolve`].
    pub fn resolve_with_env(
        appdata_override: Option<&str>,
        local_appdata: Option<&str>,
        appdata: Option<&str>,
        home: Option<&str>,
    ) -> Option<Self> {
        if let Some(root) = appdata_override.map(str::trim).filter(|s| !s.is_empty()) {
            return Some(Self::from_root(PathBuf::from(root)));
        }
        if let Some(lad) = local_appdata.map(str::trim).filter(|s| !s.is_empty()) {
            return Some(Self::from_root(
                PathBuf::from(lad).join(APPDATA_ROOT_SUBDIR),
            ));
        }
        if let Some(ad) = appdata.map(str::trim).filter(|s| !s.is_empty()) {
            return Some(Self::from_root(PathBuf::from(ad).join(APPDATA_ROOT_SUBDIR)));
        }
        if let Some(h) = home.map(str::trim).filter(|s| !s.is_empty()) {
            return Some(Self::from_root(
                PathBuf::from(h)
                    .join(".local")
                    .join("share")
                    .join(APPDATA_ROOT_SUBDIR),
            ));
        }
        None
    }

    /// Returns `true` when this AppData layout has been bootstrapped or populated on disk.
    pub fn is_initialized(&self) -> bool {
        self.launcher_config_json_path().is_file()
            || self.app_exe_path().is_file()
            || self.data_mp_dir.is_dir()
    }

    pub fn app_exe_path(&self) -> PathBuf {
        self.app_dir.join(SINGLE_EXE_FILENAME)
    }

    pub fn launcher_config_json_path(&self) -> PathBuf {
        self.app_dir.join(LAUNCHER_CONFIG_JSON_FILENAME)
    }

    pub fn version_file_path(&self) -> PathBuf {
        self.app_dir.join(VERSION_FILENAME)
    }

    pub fn signatures_toml_path(&self) -> PathBuf {
        self.app_dir.join(SIGNATURES_TOML_FILENAME)
    }

    pub fn known_servers_path(&self) -> PathBuf {
        self.data_mp_dir.join(KNOWN_SERVERS_FILENAME)
    }

    pub fn keybinds_path(&self) -> PathBuf {
        self.data_mp_dir.join(KEYBINDS_FILENAME)
    }

    pub fn kvp_dir(&self) -> PathBuf {
        self.data_mp_dir.join(KVP_SUBDIR)
    }

    pub fn stream_cache_dir(&self) -> PathBuf {
        self.data_mp_dir.join(STREAM_CACHE_SUBDIR)
    }

    pub fn nui_cache_dir(&self) -> PathBuf {
        self.data_mp_dir.join(NUI_CACHE_SUBDIR)
    }

    pub fn resource_cache_dir(&self) -> PathBuf {
        self.data_mp_dir.join(RESOURCE_CACHE_SUBDIR)
    }

    pub fn netdumps_dir(&self) -> PathBuf {
        self.data_mp_dir.join(NETDUMPS_SUBDIR)
    }

    pub fn identity_key_path(&self) -> PathBuf {
        self.data_mp_dir.join(IDENTITY_KEY_FILENAME)
    }

    pub fn settings_ini_path(&self) -> PathBuf {
        self.data_mp_dir
            .join(TITLE_PROFILE_SUBDIR)
            .join(SETTINGS_INI_FILENAME)
    }

    pub fn americasm_log_path(&self) -> PathBuf {
        self.logs_dir.join(DIAG_LOG_FILENAME)
    }

    pub fn play_log_path(&self) -> PathBuf {
        self.logs_dir.join(PLAY_LOG_FILENAME)
    }

    pub fn asi_crash_log_path(&self) -> PathBuf {
        self.logs_dir.join(ASI_CRASH_LOG_FILENAME)
    }
}

/// Launcher configuration persisted in `<appdata>\AmericasM.app\launcher-config.json`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppDataLauncherConfig {
    pub target_runtime_dir: Option<PathBuf>,
    pub auto_update_on_launch: bool,
    pub series_s_mode: bool,
}

impl Default for AppDataLauncherConfig {
    fn default() -> Self {
        Self {
            target_runtime_dir: None,
            auto_update_on_launch: true,
            series_s_mode: false,
        }
    }
}

/// Result summary returned by [`bootstrap_single_exe_appdata`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppDataBootstrapReport {
    pub layout: AppDataLayout,
    pub copied_exe: bool,
    pub skipped_same_exe: bool,
    pub migrated_files: Vec<String>,
    pub persisted_target_dir: Option<PathBuf>,
    pub protocol_registered: bool,
    pub protocol_spec: ProtocolRegistrationSpec,
}

/// Inspection summary returned by [`inspect_appdata_status`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppDataStatus {
    pub layout: AppDataLayout,
    pub initialized: bool,
    pub app_exe_present: bool,
    pub data_mp_present: bool,
    pub kvp_dir_present: bool,
    pub logs_dir_present: bool,
    pub target_runtime_dir: Option<PathBuf>,
    pub known_servers_present: bool,
    pub keybinds_present: bool,
    pub identity_key_present: bool,
    pub portable_mode_env: bool,
}

/// Returns `true` when `AMERICASM_PORTABLE` is set to a truthy value (`1`/`true`/`yes`/`on`).
pub fn is_portable_mode_enabled() -> bool {
    std::env::var(AMERICASM_PORTABLE_ENV)
        .ok()
        .is_some_and(|v| is_truthy(&v))
}

/// Resolves whether a launch/hub operation should use the `%LOCALAPPDATA%\AmericasM\` AppData layout
/// instead of portable `<target>\data-mp\`.
///
/// Precedence:
/// 1. If `AMERICASM_PORTABLE` is truthy -> `None` (portable mode).
/// 2. If the resolved `AppDataLayout` is already initialized -> `Some(layout)`.
/// 3. If `<target>\data-mp\` already exists -> `None` (full backward compatibility with portable installs).
/// 4. If `default_appdata_when_no_portable` is true (e.g. `--hub` / `--connect-uri`) -> `Some(layout)`.
pub fn resolve_active_appdata_for_target(
    target_dir: &Path,
    default_appdata_when_no_portable: bool,
) -> Option<AppDataLayout> {
    if is_portable_mode_enabled() {
        return None;
    }
    let layout = AppDataLayout::resolve()?;
    if layout.is_initialized() {
        return Some(layout);
    }
    if target_dir.join(DATA_MP_SUBDIR).is_dir() {
        return None;
    }
    if default_appdata_when_no_portable {
        return Some(layout);
    }
    None
}

/// Reads `<appdata>\AmericasM.app\launcher-config.json` (returns defaults if missing or symlinked).
pub fn read_appdata_launcher_config(
    layout: &AppDataLayout,
) -> Result<AppDataLauncherConfig, InstallerError> {
    let path = layout.launcher_config_json_path();
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return Ok(AppDataLauncherConfig::default());
    };
    if is_symlink_or_reparse_point(&meta) || !meta.is_file() {
        return Ok(AppDataLauncherConfig::default());
    }
    let f = File::open(&path)?;
    let mut raw_bytes = Vec::new();
    f.take(MAX_LAUNCHER_CONFIG_JSON_BYTES.saturating_add(1))
        .read_to_end(&mut raw_bytes)?;
    if raw_bytes.len() as u64 > MAX_LAUNCHER_CONFIG_JSON_BYTES {
        return Err(InstallerError::Manifest(
            "launcher-config.json exceeds maximum allowed size".to_owned(),
        ));
    }
    let raw = String::from_utf8(raw_bytes).map_err(|_| {
        InstallerError::Manifest("launcher-config.json is not valid UTF-8".to_owned())
    })?;
    let fields = parse_flat_json_strings(&raw)?;

    let mut cfg = AppDataLauncherConfig::default();
    if let Some(dir) = fields.get("target_runtime_dir") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            cfg.target_runtime_dir = Some(PathBuf::from(trimmed));
        }
    }
    if let Some(v) = fields.get("auto_update_on_launch") {
        cfg.auto_update_on_launch = is_truthy(v);
    }
    if let Some(v) = fields.get("series_s_mode") {
        cfg.series_s_mode = is_truthy(v);
    }
    Ok(cfg)
}

/// Atomically writes `<appdata>\AmericasM.app\launcher-config.json` after validating through
/// [`guard_installer_mp_write_path`].
pub fn write_appdata_launcher_config(
    layout: &AppDataLayout,
    cfg: &AppDataLauncherConfig,
) -> Result<PathBuf, InstallerError> {
    let path = layout.launcher_config_json_path();
    guard_installer_mp_write_path(&path)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let target_str = cfg
        .target_runtime_dir
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let json = format!(
        "{{\n  \"target_runtime_dir\": \"{}\",\n  \"auto_update_on_launch\": \"{}\",\n  \"series_s_mode\": \"{}\"\n}}\n",
        escape_json(&target_str),
        if cfg.auto_update_on_launch {
            "true"
        } else {
            "false"
        },
        if cfg.series_s_mode { "true" } else { "false" },
    );
    atomic_write(&path, json.as_bytes())?;
    Ok(path)
}

/// Bootstraps the canonical single-EXE `%LOCALAPPDATA%\AmericasM\` layout (hermetic, zero registry writes):
/// 1. Validates and creates `AmericasM.app\`, `data-mp\`, `data-mp\kvp\`, and `logs\`.
/// 2. Atomically copies `current_exe` into `AmericasM.app\AmericasM.exe` (skipping cleanly when
///    already running from that exact path).
/// 3. Migrates existing `known_servers.json`, `keybinds.json`, and `identity.key` read-only from
///    legacy `<target>\data-mp\` into `<appdata>\data-mp\` (only if not yet present in AppData;
///    never deletes legacy user data and NEVER touches SP `data\`).
/// 4. Persists `target_runtime_dir` into `AmericasM.app\launcher-config.json`.
/// 5. Builds the `americasm://connect/` HKCU protocol specification pointing to
///    `AmericasM.app\AmericasM.exe --connect-uri "%1"`.
pub fn bootstrap_single_exe_appdata(
    current_exe: &Path,
    target_runtime_dir: Option<&Path>,
    layout: &AppDataLayout,
) -> Result<AppDataBootstrapReport, InstallerError> {
    // 1. Validate every target path through the SP write-guard BEFORE creating any directory.
    let dest_exe = layout.app_exe_path();
    let cfg_path = layout.launcher_config_json_path();
    let kvp_probe = layout.kvp_dir().join(".probe");
    let play_log_probe = layout.play_log_path();
    guard_installer_mp_write_path(&dest_exe)?;
    guard_installer_mp_write_path(&cfg_path)?;
    guard_installer_mp_write_path(&kvp_probe)?;
    guard_installer_mp_write_path(&play_log_probe)?;

    fs::create_dir_all(&layout.app_dir)?;
    fs::create_dir_all(&layout.data_mp_dir)?;
    fs::create_dir_all(layout.kvp_dir())?;
    fs::create_dir_all(&layout.logs_dir)?;

    // 2. Copy running single-exe atomically into `AmericasM.app\AmericasM.exe` (skip if same file).
    let same_file = match (fs::canonicalize(current_exe), fs::canonicalize(&dest_exe)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    let (copied_exe, skipped_same_exe) = if same_file {
        (false, true)
    } else {
        let exe_meta = fs::symlink_metadata(current_exe)
            .map_err(|_| InstallerError::InvalidAsiFile(current_exe.to_path_buf()))?;
        if is_symlink_or_reparse_point(&exe_meta) || !exe_meta.is_file() {
            return Err(InstallerError::UnsafePath(format!(
                "refusing non-regular or symlinked executable '{}'",
                current_exe.display()
            )));
        }
        let exe_file = File::open(current_exe)?;
        let mut bytes = Vec::new();
        exe_file
            .take(MAX_SINGLE_EXE_BYTES.saturating_add(1))
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_SINGLE_EXE_BYTES {
            return Err(InstallerError::Manifest(
                "single-exe binary exceeds maximum bootstrap size".to_owned(),
            ));
        }
        atomic_write(&dest_exe, &bytes)?;
        (true, false)
    };

    // 3. Migrate legacy `<target>\data-mp\{known_servers.json,keybinds.json,identity.key}` read-only.
    let mut migrated_files = Vec::new();
    let mut persisted_target_dir = None;
    if let Some(target_dir) = target_runtime_dir {
        validate_target_dir(target_dir)?;
        let legacy_data_mp = target_dir.join(DATA_MP_SUBDIR);
        if let Ok(meta) = fs::symlink_metadata(&legacy_data_mp)
            && !is_symlink_or_reparse_point(&meta)
            && meta.is_dir()
        {
            for &filename in LEGACY_MIGRATION_FILES {
                let src = legacy_data_mp.join(filename);
                let dst = layout.data_mp_dir.join(filename);
                guard_installer_mp_write_path(&dst)?;
                if dst.exists() {
                    continue;
                }
                let Ok(src_meta) = fs::symlink_metadata(&src) else {
                    continue;
                };
                if is_symlink_or_reparse_point(&src_meta)
                    || !src_meta.is_file()
                    || src_meta.len() > MAX_MIGRATE_FILE_BYTES
                {
                    continue;
                }
                let f = File::open(&src)?;
                let mut buf = Vec::new();
                f.take(MAX_MIGRATE_FILE_BYTES.saturating_add(1))
                    .read_to_end(&mut buf)?;
                if buf.len() as u64 <= MAX_MIGRATE_FILE_BYTES {
                    atomic_write(&dst, &buf)?;
                    migrated_files.push(filename.to_owned());
                }
            }
        }
        persisted_target_dir = Some(target_dir.to_path_buf());
    }

    // 4. Persist `target_runtime_dir` in `AmericasM.app\launcher-config.json` (preserving existing prefs).
    let mut launcher_cfg = read_appdata_launcher_config(layout).unwrap_or_default();
    if let Some(ref target) = persisted_target_dir {
        launcher_cfg.target_runtime_dir = Some(target.clone());
    } else if launcher_cfg.target_runtime_dir.is_some() {
        persisted_target_dir = launcher_cfg.target_runtime_dir.clone();
    }
    write_appdata_launcher_config(layout, &launcher_cfg)?;

    // 5. Build HKCU `americasm://connect/` protocol specification pointing to `AmericasM.app\AmericasM.exe`.
    let protocol_spec = build_hkcu_protocol_spec(&dest_exe).map_err(InstallerError::UnsafePath)?;

    Ok(AppDataBootstrapReport {
        layout: layout.clone(),
        copied_exe,
        skipped_same_exe,
        migrated_files,
        persisted_target_dir,
        protocol_registered: false,
        protocol_spec,
    })
}

/// Runs [`bootstrap_single_exe_appdata`] and optionally registers `americasm://connect/` in HKCU.
pub fn bootstrap_single_exe_appdata_with_registration(
    current_exe: &Path,
    target_runtime_dir: Option<&Path>,
    layout: &AppDataLayout,
    register_protocol: bool,
) -> Result<AppDataBootstrapReport, InstallerError> {
    let mut report = bootstrap_single_exe_appdata(current_exe, target_runtime_dir, layout)?;
    if register_protocol {
        register_americasm_url_protocol_hkcu(&layout.app_exe_path())?;
        report.protocol_registered = true;
    }
    Ok(report)
}

/// Inspects the current state of `layout` without modifying any files on disk.
pub fn inspect_appdata_status(layout: &AppDataLayout) -> AppDataStatus {
    let target_runtime_dir = read_appdata_launcher_config(layout)
        .ok()
        .and_then(|c| c.target_runtime_dir);
    AppDataStatus {
        initialized: layout.is_initialized(),
        app_exe_present: layout.app_exe_path().is_file(),
        data_mp_present: layout.data_mp_dir.is_dir(),
        kvp_dir_present: layout.kvp_dir().is_dir(),
        logs_dir_present: layout.logs_dir.is_dir(),
        target_runtime_dir,
        known_servers_present: layout.known_servers_path().is_file(),
        keybinds_present: layout.keybinds_path().is_file(),
        identity_key_present: layout.identity_key_path().is_file(),
        portable_mode_env: is_portable_mode_enabled(),
        layout: layout.clone(),
    }
}

/// Builds Desktop and Start Menu `.lnk` shortcut specifications pointing to
/// `<appdata>\AmericasM.app\AmericasM.exe --hub` with the embedded A1 icon (`index 0`).
pub fn build_appdata_shortcut_specs(
    layout: &AppDataLayout,
    options: &InstallOptions,
    desktop_dir: Option<&Path>,
    start_menu_programs_dir: Option<&Path>,
) -> Vec<ShortcutSpec> {
    let app_exe = layout.app_exe_path();
    let make_spec = |link_path: PathBuf| ShortcutSpec {
        link_path,
        target_exe: app_exe.clone(),
        arguments: "--hub".to_owned(),
        working_dir: layout.app_dir.clone(),
        icon_path: app_exe.clone(),
        icon_index: 0,
        description: "Launch AmericasM Multiplayer Hub".to_owned(),
    };

    let mut specs = Vec::new();
    if options.create_desktop_shortcut
        && let Some(desktop) = desktop_dir
    {
        specs.push(make_spec(desktop.join(PLAY_SHORTCUT_FILENAME)));
    }
    if options.create_start_menu_shortcut
        && let Some(programs) = start_menu_programs_dir
    {
        specs.push(make_spec(
            programs
                .join(START_MENU_SUBDIR)
                .join(PLAY_SHORTCUT_FILENAME),
        ));
    }
    specs
}

#[inline]
fn is_truthy(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}
