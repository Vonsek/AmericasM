//! Pure-Rust AmericasM Setup Wizard state machine, shortcut specification formatting,
//! launcher preferences, and isolated multiplayer launch command builder.
//!
//! 100% safe Rust (`#![forbid(unsafe_code)]`) — fully unit-testable on all platforms.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::{
    DATA_MP_SUBDIR, InstallerError, SETUP_EXE_FILENAME, SP_DATA_SUBDIR, atomic_write,
    ensure_outside_sp_data, inspect_install, is_likely_host_runtime_dir,
    is_symlink_or_reparse_point, validate_target_dir,
};

/// Shortcut filename placed on Desktop, Start Menu, and `<target>\Play AmericasM.lnk`.
pub const PLAY_SHORTCUT_FILENAME: &str = "Play AmericasM.lnk";
/// Optional Quick-Play Server Hub shortcut filename.
pub const HUB_SHORTCUT_FILENAME: &str = "AmericasM Quick-Play Hub.lnk";
/// Start Menu subfolder under `%APPDATA%\Microsoft\Windows\Start Menu\Programs`.
pub const START_MENU_SUBDIR: &str = "AmericasM";
/// Launcher preferences stored inside `<target>\data-mp\config\launcher.ini`.
pub const LAUNCHER_CONFIG_REL: &str = "config/launcher.ini";
/// Maximum bytes read from `game-dir.txt`, `options.ini`, or `launcher.ini`.
const MAX_TEXT_CONFIG_BYTES: u64 = 16 * 1024;

/// High-level setup mode derived from inspecting the candidate/remembered target folder.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WizardMode {
    FreshInstall,
    ExistingInstall {
        installed_version: Option<String>,
        signature_valid: Option<bool>,
    },
}

/// Operation chosen by the user in the wizard.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WizardAction {
    Install,
    Update,
    Repair,
    Uninstall,
}

impl WizardAction {
    pub fn primary_verb(self) -> &'static str {
        match self {
            Self::Install => "Install AmericasM",
            Self::Update => "Update AmericasM",
            Self::Repair => "Repair AmericasM",
            Self::Uninstall => "Uninstall AmericasM",
        }
    }

    pub fn progress_heading(self) -> &'static str {
        match self {
            Self::Install => "Installing AmericasM...",
            Self::Update => "Updating AmericasM...",
            Self::Repair => "Repairing AmericasM...",
            Self::Uninstall => "Uninstalling AmericasM...",
        }
    }

    pub fn is_uninstall(self) -> bool {
        matches!(self, Self::Uninstall)
    }
}

/// The 5 ordered pages of the native Flat Industrial Setup Wizard.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WizardPage {
    Welcome = 0,
    InstallFolder = 1,
    Options = 2,
    Progress = 3,
    Complete = 4,
}

impl WizardPage {
    pub const ALL: [WizardPage; 5] = [
        WizardPage::Welcome,
        WizardPage::InstallFolder,
        WizardPage::Options,
        WizardPage::Progress,
        WizardPage::Complete,
    ];

    pub fn index(self) -> usize {
        self as usize
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Welcome => "1 Welcome",
            Self::InstallFolder => "2 Folder",
            Self::Options => "3 Options",
            Self::Progress => "4 Install",
            Self::Complete => "5 Done",
        }
    }
}

/// User-configurable installation & launcher options (all enabled by default).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstallOptions {
    pub create_desktop_shortcut: bool,
    pub create_start_menu_shortcut: bool,
    pub auto_update_on_launch: bool,
    pub purge_data_mp_on_uninstall: bool,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            create_desktop_shortcut: true,
            create_start_menu_shortcut: true,
            auto_update_on_launch: true,
            purge_data_mp_on_uninstall: false,
        }
    }
}

/// Live validation result for the selected install folder.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FolderValidation {
    /// Host runtime files (`bin\larp.exe` and/or `game-dir.txt` or existing install) found.
    Valid {
        has_larp_exe: bool,
        has_game_dir_txt: bool,
        existing_version: Option<String>,
        summary: String,
    },
    /// Directory exists and is writable/isolated, but host runtime files were not detected yet.
    NeedsAttention { summary: String },
    /// Empty, missing, not a directory, or points inside singleplayer `data\`.
    Invalid { summary: String },
}

impl FolderValidation {
    pub fn can_proceed(&self) -> bool {
        !matches!(self, Self::Invalid { .. })
    }

    pub fn summary(&self) -> &str {
        match self {
            Self::Valid { summary, .. }
            | Self::NeedsAttention { summary }
            | Self::Invalid { summary } => summary,
        }
    }
}

/// Final outcome displayed on Page 5 (`Complete`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WizardOutcome {
    Installed {
        version: String,
        blake3_short: String,
        already_up_to_date: bool,
        shortcuts_created: usize,
    },
    Uninstalled {
        removed_asi: bool,
        purged_data_mp: bool,
    },
    Failed {
        message: String,
    },
}

/// Deterministic, UI-framework-independent state machine for the 5-page Setup Wizard.
#[derive(Clone, Debug)]
pub struct WizardState {
    pub page: WizardPage,
    pub mode: WizardMode,
    pub action: WizardAction,
    pub target_dir: PathBuf,
    pub detected_candidates: Vec<PathBuf>,
    pub validation: FolderValidation,
    pub options: InstallOptions,
    pub progress_pct: u8,
    pub status_headline: String,
    pub log_lines: Vec<String>,
    pub outcome: Option<WizardOutcome>,
    pub operation_running: bool,
}

impl WizardState {
    /// Initializes wizard state from optional remembered path and auto-detected candidates.
    pub fn new(initial_dir: Option<PathBuf>, detected_candidates: Vec<PathBuf>) -> Self {
        let target_dir = initial_dir
            .or_else(|| detected_candidates.first().cloned())
            .unwrap_or_default();

        let mut state = Self {
            page: WizardPage::Welcome,
            mode: WizardMode::FreshInstall,
            action: WizardAction::Install,
            target_dir: PathBuf::new(),
            detected_candidates,
            validation: FolderValidation::Invalid {
                summary: "Select your host runtime folder (containing bin\\larp.exe).".to_owned(),
            },
            options: InstallOptions::default(),
            progress_pct: 0,
            status_headline: String::new(),
            log_lines: Vec::new(),
            outcome: None,
            operation_running: false,
        };
        state.set_target_dir(target_dir);
        state
    }

    /// Updates the target folder, re-runs live validation, and updates `mode` / default `action`.
    pub fn set_target_dir(&mut self, dir: PathBuf) {
        self.target_dir = dir;
        self.validation = validate_install_folder(&self.target_dir);

        if let FolderValidation::Valid {
            existing_version: Some(ver),
            ..
        } = &self.validation
        {
            let sig_ok = inspect_install(&self.target_dir, None)
                .ok()
                .and_then(|st| st.signature_valid);
            self.mode = WizardMode::ExistingInstall {
                installed_version: Some(ver.clone()),
                signature_valid: sig_ok,
            };
            if self.action == WizardAction::Install {
                self.action = WizardAction::Update;
            }
            if let Ok(cfg) = read_launcher_config(&self.target_dir) {
                self.options.auto_update_on_launch = cfg.auto_update_on_launch;
            }
        } else if self.target_dir.is_dir()
            && inspect_install(&self.target_dir, None)
                .map(|s| s.installed)
                .unwrap_or(false)
        {
            let st = inspect_install(&self.target_dir, None).ok();
            self.mode = WizardMode::ExistingInstall {
                installed_version: st.as_ref().and_then(|s| s.version.clone()),
                signature_valid: st.and_then(|s| s.signature_valid),
            };
            if self.action == WizardAction::Install {
                self.action = WizardAction::Update;
            }
        } else {
            self.mode = WizardMode::FreshInstall;
            if matches!(
                self.action,
                WizardAction::Update | WizardAction::Repair | WizardAction::Uninstall
            ) {
                self.action = WizardAction::Install;
            }
        }
    }

    pub fn select_action(&mut self, action: WizardAction) {
        self.action = action;
    }

    pub fn can_go_back(&self) -> bool {
        match self.page {
            WizardPage::Welcome | WizardPage::Progress => false,
            WizardPage::InstallFolder | WizardPage::Options => true,
            WizardPage::Complete => matches!(self.outcome, Some(WizardOutcome::Failed { .. })),
        }
    }

    pub fn can_go_next(&self) -> bool {
        match self.page {
            WizardPage::Welcome => true,
            WizardPage::InstallFolder => self.validation.can_proceed(),
            WizardPage::Options => self.validation.can_proceed(),
            WizardPage::Progress | WizardPage::Complete => false,
        }
    }

    /// Advances to the next wizard page when allowed. Returns `true` if `Progress` was entered
    /// (meaning the caller should kick off the background worker thread).
    pub fn advance(&mut self) -> bool {
        if !self.can_go_next() {
            return false;
        }
        match self.page {
            WizardPage::Welcome => {
                self.page = WizardPage::InstallFolder;
                false
            }
            WizardPage::InstallFolder => {
                self.page = WizardPage::Options;
                false
            }
            WizardPage::Options => {
                self.begin_operation();
                true
            }
            WizardPage::Progress | WizardPage::Complete => false,
        }
    }

    pub fn back(&mut self) -> bool {
        if !self.can_go_back() {
            return false;
        }
        self.page = match self.page {
            WizardPage::InstallFolder => WizardPage::Welcome,
            WizardPage::Options => WizardPage::InstallFolder,
            WizardPage::Complete => WizardPage::Options,
            WizardPage::Welcome | WizardPage::Progress => self.page,
        };
        true
    }

    /// Transitions to the Progress page and clears prior progress/log state.
    pub fn begin_operation(&mut self) {
        self.page = WizardPage::Progress;
        self.operation_running = true;
        self.progress_pct = 5;
        self.status_headline = self.action.progress_heading().to_owned();
        self.log_lines.clear();
        self.outcome = None;
    }

    /// Appends a readable progress step from the worker thread.
    pub fn push_progress(&mut self, pct: u8, message: impl Into<String>) {
        let msg = message.into();
        self.progress_pct = pct.min(100);
        self.status_headline = msg.clone();
        self.log_lines.push(msg);
        if self.log_lines.len() > 64 {
            let excess = self.log_lines.len() - 64;
            self.log_lines.drain(0..excess);
        }
    }

    /// Completes the operation and advances to Page 5 (`Complete`).
    pub fn finish(&mut self, outcome: WizardOutcome) {
        self.operation_running = false;
        self.progress_pct = match &outcome {
            WizardOutcome::Failed { .. } => self.progress_pct.max(10),
            _ => 100,
        };
        self.outcome = Some(outcome);
        self.page = WizardPage::Complete;
        // Refresh mode & validation after install/uninstall so Repair/Uninstall state is accurate.
        let dir = self.target_dir.clone();
        self.validation = validate_install_folder(&dir);
        if let Ok(st) = inspect_install(&dir, None) {
            if st.installed {
                self.mode = WizardMode::ExistingInstall {
                    installed_version: st.version,
                    signature_valid: st.signature_valid,
                };
            } else {
                self.mode = WizardMode::FreshInstall;
            }
        }
    }

    /// Returns to Page 1 in management mode when the user clicks "Repair / Uninstall" on Complete.
    pub fn return_to_manage(&mut self) {
        self.page = WizardPage::Welcome;
        self.outcome = None;
        self.operation_running = false;
    }
}

/// Validates a candidate installation directory for the Install Folder wizard page.
pub fn validate_install_folder(dir: &Path) -> FolderValidation {
    if dir.as_os_str().is_empty() {
        return FolderValidation::Invalid {
            summary: "Select your host runtime folder (containing bin\\larp.exe).".to_owned(),
        };
    }

    // Never allow selecting a directory named `data` that is inside a host runtime folder.
    if let Some(name) = dir.file_name().and_then(|n| n.to_str())
        && name.eq_ignore_ascii_case(SP_DATA_SUBDIR)
        && let Some(parent) = dir.parent()
        && is_likely_host_runtime_dir(parent)
    {
        return FolderValidation::Invalid {
            summary:
                "Refusing singleplayer data\\ folder — select the parent host runtime folder instead."
                    .to_owned(),
        };
    }

    let Ok(meta) = fs::symlink_metadata(dir) else {
        return FolderValidation::Invalid {
            summary: "Folder does not exist. Click Browse... to choose an existing folder."
                .to_owned(),
        };
    };
    if is_symlink_or_reparse_point(&meta) {
        return FolderValidation::Invalid {
            summary: "Refusing symlink or junction folder for security.".to_owned(),
        };
    }
    if !meta.is_dir() {
        return FolderValidation::Invalid {
            summary: "Selected path is not a directory.".to_owned(),
        };
    }

    let has_larp_exe = dir.join("bin").join("larp.exe").is_file() || dir.join("larp.exe").is_file();
    let has_game_dir_txt = dir.join("game-dir.txt").is_file();
    let existing_status = inspect_install(dir, None).ok();
    let existing_version = existing_status
        .as_ref()
        .filter(|s| s.installed)
        .and_then(|s| s.version.clone())
        .or_else(|| {
            existing_status
                .as_ref()
                .filter(|s| s.installed)
                .map(|_| crate::read_installed_version(dir))
        });

    if has_larp_exe && has_game_dir_txt {
        let summary = match &existing_version {
            Some(v) => format!(
                "Host runtime verified (larp.exe + game-dir.txt). AmericasM v{v} is installed."
            ),
            None => {
                "Host runtime verified (bin\\larp.exe and game-dir.txt found). Ready to install."
                    .to_owned()
            }
        };
        return FolderValidation::Valid {
            has_larp_exe,
            has_game_dir_txt,
            existing_version,
            summary,
        };
    }

    if has_larp_exe || is_likely_host_runtime_dir(dir) {
        let summary = if let Some(v) = &existing_version {
            format!("Existing AmericasM v{v} installation found.")
        } else if has_larp_exe {
            "Host runtime found (larp.exe detected; game-dir.txt not configured yet).".to_owned()
        } else {
            "Compatible host runtime directory detected.".to_owned()
        };
        return FolderValidation::Valid {
            has_larp_exe,
            has_game_dir_txt,
            existing_version,
            summary,
        };
    }

    FolderValidation::NeedsAttention {
        summary: "bin\\larp.exe or game-dir.txt not found here — click Browse... or proceed if installing to a custom folder."
            .to_owned(),
    }
}

// -----------------------------------------------------------------------------
// Shortcut Specification & Formatting
// -----------------------------------------------------------------------------

/// Fully-resolved Windows `.lnk` shortcut specification created via COM `IShellLinkW`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShortcutSpec {
    pub link_path: PathBuf,
    pub target_exe: PathBuf,
    pub arguments: String,
    pub working_dir: PathBuf,
    pub icon_path: PathBuf,
    pub icon_index: i32,
    pub description: String,
}

/// Formats command-line arguments for a silent launcher shortcut:
/// `--launch --target "<target_dir>"` (stripping trailing backslashes that would escape `"`).
pub fn format_launch_shortcut_args(target_dir: &Path) -> String {
    let raw = target_dir.to_string_lossy();
    let trimmed = raw.trim();
    // Preserve drive roots like `K:\` as `K:\` only when len <= 3; otherwise strip trailing `\`
    // so Windows CommandLineToArgvW never treats `\"` as an escaped quote.
    let safe = if trimmed.len() > 3 {
        trimmed.trim_end_matches(['\\', '/'])
    } else {
        trimmed
    };
    let sanitized = safe.replace('"', "");
    format!("--launch --target \"{sanitized}\"")
}

/// Formats command-line arguments for a Quick-Play Server Hub shortcut:
/// `--hub --target "<target_dir>"`.
pub fn format_hub_shortcut_args(target_dir: &Path) -> String {
    let raw = target_dir.to_string_lossy();
    let trimmed = raw.trim();
    let safe = if trimmed.len() > 3 {
        trimmed.trim_end_matches(['\\', '/'])
    } else {
        trimmed
    };
    let sanitized = safe.replace('"', "");
    format!("--hub --target \"{sanitized}\"")
}

/// Builds the list of `.lnk` shortcuts to create for `target_dir` given user options and known
/// Desktop / Start Menu roots.
pub fn build_shortcut_specs(
    target_dir: &Path,
    options: &InstallOptions,
    desktop_dir: Option<&Path>,
    start_menu_programs_dir: Option<&Path>,
) -> Vec<ShortcutSpec> {
    let setup_exe = target_dir.join(SETUP_EXE_FILENAME);
    let arguments = format_launch_shortcut_args(target_dir);
    let make_spec = |link_path: PathBuf| ShortcutSpec {
        link_path,
        target_exe: setup_exe.clone(),
        arguments: arguments.clone(),
        working_dir: target_dir.to_path_buf(),
        icon_path: setup_exe.clone(),
        icon_index: 0,
        description: "Launch AmericasM Multiplayer".to_owned(),
    };

    let mut specs = vec![make_spec(target_dir.join(PLAY_SHORTCUT_FILENAME))];
    if options.create_desktop_shortcut
        && let Some(desktop) = desktop_dir
    {
        specs.push(make_spec(desktop.join(PLAY_SHORTCUT_FILENAME)));
    }
    if options.create_start_menu_shortcut
        && let Some(programs) = start_menu_programs_dir
    {
        specs.push(make_spec(
            programs.join(START_MENU_SUBDIR).join(PLAY_SHORTCUT_FILENAME),
        ));
    }
    specs
}

// -----------------------------------------------------------------------------
// Launcher Preferences & Silent Isolated Game Launch Specification
// -----------------------------------------------------------------------------

/// Persisted launcher preferences in `<target>\data-mp\config\launcher.ini`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LauncherConfig {
    pub auto_update_on_launch: bool,
    pub series_s_mode: bool,
}

impl Default for LauncherConfig {
    fn default() -> Self {
        Self {
            auto_update_on_launch: true,
            series_s_mode: false,
        }
    }
}

/// Reads `<target>\data-mp\config\launcher.ini` (defaults to `auto_update_on_launch = true`).
pub fn read_launcher_config(target_dir: &Path) -> Result<LauncherConfig, InstallerError> {
    let path = target_dir.join(DATA_MP_SUBDIR).join(LAUNCHER_CONFIG_REL);
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return Ok(LauncherConfig::default());
    };
    if is_symlink_or_reparse_point(&meta) || !meta.is_file() {
        return Ok(LauncherConfig::default());
    }
    let text = read_bounded_utf8(&path, MAX_TEXT_CONFIG_BYTES)?;
    let mut cfg = LauncherConfig::default();
    for line in text.lines() {
        let stripped = line.split(['#', ';']).next().unwrap_or("").trim();
        if let Some((k, v)) = stripped.split_once('=') {
            let key = k.trim();
            let val = v.trim();
            let truthy = matches!(
                val.to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            );
            if key.eq_ignore_ascii_case("auto_update_on_launch") {
                cfg.auto_update_on_launch = truthy;
            } else if key.eq_ignore_ascii_case("series_s_mode") {
                cfg.series_s_mode = truthy;
            }
        }
    }
    Ok(cfg)
}

/// Atomically writes `<target>\data-mp\config\launcher.ini` (strictly outside SP `data\`).
pub fn write_launcher_config(
    target_dir: &Path,
    cfg: &LauncherConfig,
) -> Result<PathBuf, InstallerError> {
    validate_target_dir(target_dir)?;
    let path = target_dir.join(DATA_MP_SUBDIR).join(LAUNCHER_CONFIG_REL);
    ensure_outside_sp_data(target_dir, &path)?;
    crate::guard_installer_mp_write_path(&path)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let content = format!(
        "# AmericasM Launcher Preferences (isolated in data-mp/)\r\nauto_update_on_launch={}\r\nseries_s_mode={}\r\n",
        if cfg.auto_update_on_launch { "1" } else { "0" },
        if cfg.series_s_mode { "1" } else { "0" }
    );
    atomic_write(&path, content.as_bytes())?;
    Ok(path)
}

/// Complete, pure-Rust launch command + isolated environment for spawning `larp.exe`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GameLaunchSpec {
    pub larp_exe: PathBuf,
    pub game_exe: PathBuf,
    pub working_dir: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub log_file: PathBuf,
}

/// Builds the exact command line and isolated MP environment for launching AmericasM standalone
/// (`americasm.asi`) through `larp.exe` with ZERO console window.
///
/// Critical invariants:
/// - `LARP_MP=0` (prevents host-emulator MP from conflicting with standalone `americasm.asi`)
/// - `AMERICASM_MP=1`, `CTA_MP=1`
/// - `LARP_DATA_DIR=<target>\data-mp`, `AMERICASM_DATA_DIR=<target>\data-mp`
/// - Never writes into `<target>\data\`.
pub fn build_game_launch_spec(target_dir: &Path) -> Result<GameLaunchSpec, InstallerError> {
    validate_target_dir(target_dir)?;

    let bin_dir = target_dir.join("bin");
    let larp_exe = if bin_dir.join("larp.exe").is_file() {
        bin_dir.join("larp.exe")
    } else if target_dir.join("larp.exe").is_file() {
        target_dir.join("larp.exe")
    } else {
        return Err(InstallerError::Manifest(format!(
            "larp.exe not found in '{}' or '{}'",
            bin_dir.display(),
            target_dir.display()
        )));
    };

    let game_dir_file = target_dir.join("game-dir.txt");
    if !game_dir_file.is_file() {
        return Err(InstallerError::Manifest(format!(
            "game-dir.txt not found in '{}': run configure.cmd first",
            target_dir.display()
        )));
    }
    let game_dir_text = read_bounded_utf8(&game_dir_file, MAX_TEXT_CONFIG_BYTES)?;
    let game_dir_line = game_dir_text
        .trim_start_matches('\u{FEFF}')
        .lines()
        .next()
        .map(|s| s.trim().trim_start_matches('\u{FEFF}'))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| InstallerError::Manifest("game-dir.txt is empty".to_owned()))?;
    let game_exe = PathBuf::from(game_dir_line).join("game_scarlett_master.exe");
    if !game_exe.is_file() {
        return Err(InstallerError::Manifest(format!(
            "game executable not found at '{}': check game-dir.txt",
            game_exe.display()
        )));
    }

    // Parse optional `options.ini` (`frame_rate` and `stream_budget`).
    let mut frame_rate = "60".to_owned();
    let mut stream_budget = "default".to_owned();
    let options_ini = target_dir.join("options.ini");
    if let Ok(meta) = fs::symlink_metadata(&options_ini)
        && !is_symlink_or_reparse_point(&meta)
        && meta.is_file()
        && let Ok(text) = read_bounded_utf8(&options_ini, MAX_TEXT_CONFIG_BYTES)
    {
        for line in text.trim_start_matches('\u{FEFF}').lines() {
            let clean = line.split(['#', ';']).next().unwrap_or("").trim();
            if let Some((k, v)) = clean.split_once('=') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim().to_ascii_lowercase();
                match key.as_str() {
                    "frame_rate" if matches!(val.as_str(), "30" | "40" | "60") => {
                        frame_rate = val;
                    }
                    "stream_budget" if is_valid_stream_budget(&val) => {
                        stream_budget = val;
                    }
                    _ => {}
                }
            }
        }
    }

    let data_mp_dir = target_dir.join(DATA_MP_SUBDIR);
    let cache_dir = target_dir.join("cache");
    let logs_dir = target_dir.join("logs");
    let log_file = logs_dir.join("americasm-play.log");
    ensure_outside_sp_data(target_dir, &data_mp_dir)?;
    ensure_outside_sp_data(target_dir, &cache_dir)?;
    ensure_outside_sp_data(target_dir, &logs_dir)?;

    let data_mp_str = data_mp_dir.to_string_lossy().into_owned();
    let mut env = BTreeMap::new();
    env.insert("LARP_MP".to_owned(), "0".to_owned());
    env.insert("AMERICASM_MP".to_owned(), "1".to_owned());
    env.insert("CTA_MP".to_owned(), "1".to_owned());
    env.insert("LARP_DATA_DIR".to_owned(), data_mp_str.clone());
    env.insert("AMERICASM_DATA_DIR".to_owned(), data_mp_str);
    env.insert(
        "LARP_CACHE_DIR".to_owned(),
        cache_dir.to_string_lossy().into_owned(),
    );
    env.insert("LARP_FRAME_RATE".to_owned(), frame_rate);
    env.insert(
        "LARP_DLSS_PATH".to_owned(),
        bin_dir.join("dlss").to_string_lossy().into_owned(),
    );
    env.insert(
        "LARP_FSR_PATH".to_owned(),
        bin_dir.join("fsr").to_string_lossy().into_owned(),
    );
    env.insert("LARP_DS_TRIGGERS".to_owned(), "1".to_owned());
    env.insert("LARP_PROMPTS".to_owned(), "auto".to_owned());

    let mut args = vec![
        "run".to_owned(),
        game_exe.to_string_lossy().into_owned(),
        "--execute".to_owned(),
    ];
    if stream_budget != "default" {
        args.push("--stream-budget".to_owned());
        args.push(stream_budget);
    }
    args.push("--".to_owned());
    args.push("-skipToIIS".to_owned());

    Ok(GameLaunchSpec {
        larp_exe,
        game_exe,
        working_dir: target_dir.to_path_buf(),
        args,
        env,
        log_file,
    })
}

/// Builds a [`GameLaunchSpec`] and optionally attaches a validated `americasm://connect/`
/// server address via the `AMERICASM_SERVER` environment variable (never touching SP `data\`).
pub fn build_game_launch_spec_with_server(
    target_dir: &Path,
    connect_target: Option<&crate::ConnectTarget>,
) -> Result<GameLaunchSpec, InstallerError> {
    build_game_launch_spec_with_options(target_dir, connect_target, false)
}

/// Builds a [`GameLaunchSpec`] with optional `AMERICASM_SERVER` direct-connect target,
/// optional **Series S Mode** (`LARP_SERIES_S=1`, `AMERICASM_SERIES_S=1`), and optional
/// `%LOCALAPPDATA%\AmericasM\` AppData isolation (still sharing `<target>\cache\` for pre-warmed
/// shaders and never touching SP `data\`).
pub fn build_game_launch_spec_with_appdata(
    target_dir: &Path,
    connect_target: Option<&crate::ConnectTarget>,
    series_s_mode: bool,
    appdata_layout: Option<&crate::AppDataLayout>,
) -> Result<GameLaunchSpec, InstallerError> {
    let mut spec = build_game_launch_spec(target_dir)?;
    if let Some(layout) = appdata_layout {
        let data_mp_probe = layout.data_mp_dir.join(".probe");
        let play_log = layout.play_log_path();
        crate::guard_installer_mp_write_path(&data_mp_probe)?;
        crate::guard_installer_mp_write_path(&play_log)?;

        let data_mp_str = layout.data_mp_dir.to_string_lossy().into_owned();
        spec.env.insert("LARP_DATA_DIR".to_owned(), data_mp_str.clone());
        spec.env.insert("AMERICASM_DATA_DIR".to_owned(), data_mp_str);
        spec.log_file = play_log;
    }
    if let Some(target) = connect_target {
        spec.env.insert(
            crate::AMERICASM_SERVER_ENV.to_owned(),
            target.to_server_addr(),
        );
    }
    if series_s_mode {
        spec.env
            .insert(crate::LARP_SERIES_S_ENV.to_owned(), "1".to_owned());
        spec.env
            .insert(crate::AMERICASM_SERIES_S_ENV.to_owned(), "1".to_owned());
    }
    Ok(spec)
}

/// Builds a [`GameLaunchSpec`] with optional `AMERICASM_SERVER` direct-connect target and
/// optional **Series S Mode** (`LARP_SERIES_S=1`, `AMERICASM_SERIES_S=1`), automatically using
/// `%LOCALAPPDATA%\AmericasM\` when AppData mode is active and never touching SP `data\`.
pub fn build_game_launch_spec_with_options(
    target_dir: &Path,
    connect_target: Option<&crate::ConnectTarget>,
    series_s_mode: bool,
) -> Result<GameLaunchSpec, InstallerError> {
    let appdata = crate::resolve_active_appdata_for_target(target_dir, connect_target.is_some());
    build_game_launch_spec_with_appdata(
        target_dir,
        connect_target,
        series_s_mode,
        appdata.as_ref(),
    )
}

/// Ensures isolated `data-mp/`, `cache/`, and `logs/` directories exist before launch (using
/// `appdata_layout` when provided, or portable `<target>\data-mp\` when `None`), and performs
/// a one-time read-only copy of display/controller `settings.ini` from SP `data\` if
/// `7952987A\settings.ini` does not exist yet (never writes to SP `data\`, `options.ini`, or
/// `controls.ini`).
pub fn prepare_isolated_launch_dirs_with_appdata(
    target_dir: &Path,
    appdata_layout: Option<&crate::AppDataLayout>,
) -> Result<(), InstallerError> {
    validate_target_dir(target_dir)?;
    let cache_dir = target_dir.join("cache");
    ensure_outside_sp_data(target_dir, &cache_dir)?;

    let (data_mp, logs_dir, mp_settings) = if let Some(layout) = appdata_layout {
        let data_mp_probe = layout.data_mp_dir.join(".probe");
        let kvp_probe = layout.kvp_dir().join(".probe");
        let play_log = layout.play_log_path();
        let settings_path = layout.settings_ini_path();
        crate::guard_installer_mp_write_path(&data_mp_probe)?;
        crate::guard_installer_mp_write_path(&kvp_probe)?;
        crate::guard_installer_mp_write_path(&play_log)?;
        crate::guard_installer_mp_write_path(&settings_path)?;

        fs::create_dir_all(&layout.data_mp_dir)?;
        fs::create_dir_all(layout.kvp_dir())?;
        fs::create_dir_all(&layout.logs_dir)?;
        fs::create_dir_all(&cache_dir)?;
        (layout.data_mp_dir.clone(), layout.logs_dir.clone(), settings_path)
    } else {
        let data_mp = target_dir.join(DATA_MP_SUBDIR);
        let logs_dir = target_dir.join("logs");
        ensure_outside_sp_data(target_dir, &data_mp)?;
        ensure_outside_sp_data(target_dir, &logs_dir)?;

        fs::create_dir_all(&data_mp)?;
        fs::create_dir_all(&cache_dir)?;
        fs::create_dir_all(&logs_dir)?;
        let mp_settings = data_mp.join("7952987A").join("settings.ini");
        ensure_outside_sp_data(target_dir, &mp_settings)?;
        (data_mp, logs_dir, mp_settings)
    };
    let _ = (&data_mp, &logs_dir);

    let sp_settings = target_dir
        .join(SP_DATA_SUBDIR)
        .join("7952987A")
        .join("settings.ini");
    if !mp_settings.is_file()
        && let Ok(meta) = fs::symlink_metadata(&sp_settings)
        && !is_symlink_or_reparse_point(&meta)
        && meta.is_file()
        && meta.len() <= 256 * 1024
        && let Ok(bytes) = fs::read(&sp_settings)
    {
        if let Some(parent) = mp_settings.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = atomic_write(&mp_settings, &bytes);
    }
    Ok(())
}

/// Ensures isolated `data-mp/`, `cache/`, and `logs/` directories exist before launch, and
/// performs a one-time read-only copy of display/controller `settings.ini` from SP `data\` if
/// `data-mp\7952987A\settings.ini` does not exist yet (never writes to SP `data\`).
pub fn prepare_isolated_launch_dirs(target_dir: &Path) -> Result<(), InstallerError> {
    let appdata = crate::resolve_active_appdata_for_target(target_dir, false);
    prepare_isolated_launch_dirs_with_appdata(target_dir, appdata.as_ref())
}

/// Ensures `<target>\AmericasM-Setup.exe` exists so shortcuts & `Play-AmericasM.cmd` can invoke
/// `--launch` directly from the install folder (skips copy if already running from the same path).
pub fn ensure_setup_exe_in_target(target_dir: &Path) -> Result<PathBuf, InstallerError> {
    validate_target_dir(target_dir)?;
    let dest = target_dir.join(SETUP_EXE_FILENAME);
    ensure_outside_sp_data(target_dir, &dest)?;

    let current_exe = std::env::current_exe()?;
    let same_file = match (fs::canonicalize(&current_exe), fs::canonicalize(&dest)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if same_file || dest.is_file() {
        return Ok(dest);
    }

    let bytes = fs::read(&current_exe)?;
    atomic_write(&dest, &bytes)?;
    Ok(dest)
}

fn is_valid_stream_budget(val: &str) -> bool {
    if val == "default" {
        return true;
    }
    !val.is_empty()
        && val.len() <= 7
        && val.bytes().all(|b| b.is_ascii_digit())
        && !val.starts_with('0')
}

fn read_bounded_utf8(path: &Path, max_bytes: u64) -> Result<String, InstallerError> {
    let f = File::open(path)?;
    let mut buf = Vec::new();
    f.take(max_bytes.saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(InstallerError::Manifest(format!(
            "file '{}' exceeds maximum allowed size",
            path.display()
        )));
    }
    String::from_utf8(buf)
        .map_err(|_| InstallerError::Manifest(format!("file '{}' is not valid UTF-8", path.display())))
}
