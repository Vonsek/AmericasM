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
    DATA_MP_SUBDIR, InstallerError, SP_DATA_SUBDIR, atomic_write, ensure_outside_sp_data,
    inspect_install, is_likely_host_runtime_dir, is_symlink_or_reparse_point, validate_target_dir,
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
            Self::Install => "Install",
            Self::Update => "Update",
            Self::Repair => "Repair",
            Self::Uninstall => "Uninstall",
        }
    }

    pub fn progress_heading(self) -> &'static str {
        match self {
            Self::Install => "Installing AmericasM",
            Self::Update => "Updating AmericasM",
            Self::Repair => "Repairing AmericasM",
            Self::Uninstall => "Removing AmericasM",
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

/// Result of inspecting a candidate install folder off the UI thread.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FolderInspection {
    pub target_dir: PathBuf,
    pub validation: FolderValidation,
    pub mode: WizardMode,
    pub auto_update_on_launch: Option<bool>,
}

/// Evaluates folder validation, existing install status, and saved launcher preferences in one
/// pass (safe to run on a background worker thread so the UI thread never blocks on disk I/O).
pub fn inspect_folder_for_wizard(dir: &Path) -> FolderInspection {
    let validation = validate_install_folder(dir);
    let existing_status = if dir.is_dir() {
        inspect_install(dir, None).ok()
    } else {
        None
    };

    if let FolderValidation::Valid {
        existing_version: Some(ver),
        ..
    } = &validation
    {
        let installed_version = Some(ver.clone());
        let sig_ok = existing_status.as_ref().and_then(|st| st.signature_valid);
        let auto_update = read_launcher_config(dir)
            .ok()
            .map(|cfg| cfg.auto_update_on_launch);
        FolderInspection {
            target_dir: dir.to_path_buf(),
            validation,
            mode: WizardMode::ExistingInstall {
                installed_version,
                signature_valid: sig_ok,
            },
            auto_update_on_launch: auto_update,
        }
    } else if let Some(st) = existing_status.filter(|s| s.installed) {
        FolderInspection {
            target_dir: dir.to_path_buf(),
            validation,
            mode: WizardMode::ExistingInstall {
                installed_version: st.version,
                signature_valid: st.signature_valid,
            },
            auto_update_on_launch: None,
        }
    } else {
        FolderInspection {
            target_dir: dir.to_path_buf(),
            validation,
            mode: WizardMode::FreshInstall,
            auto_update_on_launch: None,
        }
    }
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

        let mut state = Self::new_unvalidated(target_dir.clone(), detected_candidates);
        state.set_target_dir(target_dir);
        state
    }

    /// Initializes wizard state without blocking on filesystem/host inspection so GUI startup
    /// can show the window immediately and validate on a background worker thread.
    pub fn new_unvalidated(target_dir: PathBuf, detected_candidates: Vec<PathBuf>) -> Self {
        Self {
            page: WizardPage::Welcome,
            mode: WizardMode::FreshInstall,
            action: WizardAction::Install,
            target_dir,
            detected_candidates,
            validation: FolderValidation::Invalid {
                summary: NO_FOLDER_SUMMARY.to_owned(),
            },
            options: InstallOptions::default(),
            progress_pct: 0,
            status_headline: String::new(),
            log_lines: Vec::new(),
            outcome: None,
            operation_running: false,
        }
    }

    /// Applies an off-thread [`FolderInspection`] result without performing any disk I/O.
    pub fn apply_folder_inspection(&mut self, inspection: FolderInspection) {
        self.target_dir = inspection.target_dir;
        self.validation = inspection.validation;
        self.mode = inspection.mode;
        match self.mode {
            WizardMode::ExistingInstall { .. } => {
                if self.action == WizardAction::Install {
                    self.action = WizardAction::Update;
                }
                if let Some(auto_update) = inspection.auto_update_on_launch {
                    self.options.auto_update_on_launch = auto_update;
                }
            }
            WizardMode::FreshInstall => {
                if matches!(
                    self.action,
                    WizardAction::Update | WizardAction::Repair | WizardAction::Uninstall
                ) {
                    self.action = WizardAction::Install;
                }
            }
        }
    }

    /// Updates the target folder, re-runs live validation, and updates `mode` / default `action`.
    pub fn set_target_dir(&mut self, dir: PathBuf) {
        let inspection = inspect_folder_for_wizard(&dir);
        self.apply_folder_inspection(inspection);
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

    /// One-click path: starts the selected action straight from the first page when the folder
    /// is usable (options are shown on that page). Returns `true` when the operation started, so
    /// the caller kicks off the worker.
    pub fn start_now(&mut self) -> bool {
        if self.operation_running
            || !matches!(self.page, WizardPage::Welcome | WizardPage::Options)
            || !self.validation.can_proceed()
        {
            return false;
        }
        self.begin_operation();
        true
    }

    /// Opens the folder page from the first page ("Change folder").
    pub fn open_folder_page(&mut self) {
        if !self.operation_running {
            self.page = WizardPage::InstallFolder;
        }
    }

    /// Returns from the folder page to the first page, keeping the chosen folder. Returns `false`
    /// when the folder cannot be used.
    pub fn confirm_folder(&mut self) -> bool {
        if self.page != WizardPage::InstallFolder || !self.validation.can_proceed() {
            return false;
        }
        self.page = WizardPage::Welcome;
        true
    }

    /// Runs the same action again after a failure ("Try again"). Returns `true` when started.
    pub fn retry(&mut self) -> bool {
        if self.page != WizardPage::Complete
            || !matches!(self.outcome, Some(WizardOutcome::Failed { .. }))
            || !self.validation.can_proceed()
        {
            return false;
        }
        self.begin_operation();
        true
    }
}

/// A failure explained for players: what happened and what to do. The raw error stays available
/// as details.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FriendlyError {
    pub title: &'static str,
    pub hint: &'static str,
}

/// Turns an installer or launcher error message into a short explanation with a next step.
/// Matching is on the error text, so it works for every error source (I/O, WinHTTP, signature
/// checks, host detection).
pub fn friendly_error(message: &str) -> FriendlyError {
    let m = message.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| m.contains(n));
    if has(&["vodka runtimes missing"]) {
        FriendlyError {
            title: "VODKA needs its runtimes",
            hint: "Open vodka-launcher.exe once and install the runtimes (or run scripts\\get-runtimes.ps1), then try again.",
        }
    } else if has(&["hyperport runtimes missing"]) {
        FriendlyError {
            title: "Hyperport needs its runtimes",
            hint: "Install the D3D12 runtime beside hyperport.exe (D3D12\\D3D12Core.dll) via the host launcher, then try again.",
        }
    } else if has(&[
        "missing required americasm.asi",
        "missing detached signature",
        "contains unsigned",
    ]) {
        FriendlyError {
            title: "The download isn't ready yet",
            hint: "The newest AmericasM release is missing files Setup needs. Try again later. Nothing on your PC was changed.",
        }
    } else if has(&["refusing signed downgrade"]) {
        FriendlyError {
            title: "You already have a newer version",
            hint: "This folder has a newer AmericasM than the one available to download. Nothing was changed.",
        }
    } else if has(&[
        "signature verification",
        "blake3",
        "signature mismatch",
        "invalid ed25519",
    ]) {
        FriendlyError {
            title: "The download failed the security check",
            hint: "Setup only installs files signed by AmericasM, so nothing was changed. Try again; if it keeps failing, download Setup again from the official page.",
        }
    } else if has(&[
        "os error 32",
        "being used by another process",
        "sharing violation",
    ]) {
        FriendlyError {
            title: "A file is in use",
            hint: "Close the game and any other AmericasM window, then try again.",
        }
    } else if has(&["os error 5", "access is denied", "permission denied"]) {
        FriendlyError {
            title: "Windows blocked the change",
            hint: "Close the game, then try again. If the launcher folder is inside Program Files, move it to another folder or run Setup as administrator.",
        }
    } else if has(&["os error 112", "not enough space", "disk full"]) {
        FriendlyError {
            title: "Your disk is full",
            hint: "Free up some space on the drive with the launcher folder, then try again.",
        }
    } else if has(&["game executable not found"]) {
        FriendlyError {
            title: "The game wasn't found",
            hint: "In game-dir.txt, set the first line to the folder containing game_scarlett_master.exe. Leave out the file name.",
        }
    } else if has(&["game-dir.txt"]) {
        FriendlyError {
            title: "The game location isn't set",
            hint: "Save game-dir.txt next to AmericasM.exe. On line 1, enter the full path to the folder containing game_scarlett_master.exe.",
        }
    } else if has(&["no host runtime", "no host program"]) {
        FriendlyError {
            title: "The launcher wasn't found",
            hint: "Pick your launcher folder: the one with bin\\larp.exe, vodka.exe, ... and game-dir.txt.",
        }
    } else if has(&[
        "winhttp",
        "https request failed",
        "https response failed",
        "https endpoint returned http",
        "body read failed",
        "timed out",
        "connection",
        "network",
    ]) {
        FriendlyError {
            title: "Couldn't reach the download server",
            hint: "Check your internet connection, then try again. If you're offline, your installed version still works.",
        }
    } else if has(&[
        "does not exist or is not a directory",
        "refusing unsafe path",
        "symlink",
    ]) {
        FriendlyError {
            title: "That folder can't be used",
            hint: "Pick a normal folder on your PC (not a shortcut or a link), then try again.",
        }
    } else if has(&["unusable game folder"]) {
        FriendlyError {
            title: "That game files folder can't be used",
            hint: "Its path is not a normal Windows path (for example D:\\Games\\GTA). Choose the game files folder again.",
        }
    } else {
        FriendlyError {
            title: "Something went wrong",
            hint: "Nothing in your singleplayer saves was changed. Try again, or copy the details below when asking for help.",
        }
    }
}

/// What Setup calls the folder it installs into: the host runtime (VODKA, larp, ...) that holds
/// `game-dir.txt`. The folder with `game_scarlett_master.exe` is the game files folder.
pub const LAUNCHER_FOLDER_LABEL: &str = "Launcher folder";

/// One line telling players which folder that is.
pub const LAUNCHER_FOLDER_HINT: &str =
    "The VODKA, larp, Hyperport, OceanDrive or Ravana folder, not the game files folder.";

/// Shown while no launcher folder is chosen.
pub const NO_FOLDER_SUMMARY: &str =
    "Choose your VODKA, larp, Hyperport, OceanDrive or Ravana folder.";

/// How a detected host is named to players.
pub fn host_display_name(name: &str) -> String {
    match name.to_ascii_lowercase().as_str() {
        "larp" => "larp".to_owned(),
        "vodka" => "VODKA".to_owned(),
        "oceandrive" => "OceanDrive".to_owned(),
        "hyperport" => "Hyperport".to_owned(),
        "ravana" => "Ravana".to_owned(),
        _ => name.to_owned(),
    }
}

/// Validates a candidate installation directory for the Install Folder wizard page.
pub fn validate_install_folder(dir: &Path) -> FolderValidation {
    if dir.as_os_str().is_empty() {
        return FolderValidation::Invalid {
            summary: NO_FOLDER_SUMMARY.to_owned(),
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
                "This is your singleplayer save folder. Choose the launcher folder one level up."
                    .to_owned(),
        };
    }

    let Ok(meta) = fs::symlink_metadata(dir) else {
        return FolderValidation::Invalid {
            summary: "This folder doesn't exist. Choose another one.".to_owned(),
        };
    };
    if is_symlink_or_reparse_point(&meta) {
        return FolderValidation::Invalid {
            summary: "This is a link to another folder. Choose the real folder instead.".to_owned(),
        };
    }
    if !meta.is_dir() {
        return FolderValidation::Invalid {
            summary: "This is a file, not a folder.".to_owned(),
        };
    }

    // Any host runtime counts: profile file, built-in, or recognised by content (`host.rs`).
    let host = crate::host::detect_host(dir);
    let host_label = host
        .as_ref()
        .map(|h| format!("Found your launcher ({})", host_display_name(&h.name)))
        .unwrap_or_else(|| "Found your launcher".to_owned());
    let has_larp_exe = host.is_some();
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
            Some(v) => format!("{host_label}. AmericasM {v} is installed here."),
            None => format!("{host_label}. Ready to install."),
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
            format!("AmericasM {v} is installed here.")
        } else if has_larp_exe {
            format!("{host_label}. Ready to install.")
        } else {
            "This looks like a launcher folder. Ready to install.".to_owned()
        };
        return FolderValidation::Valid {
            has_larp_exe,
            has_game_dir_txt,
            existing_version,
            summary,
        };
    }

    if crate::game_dir::is_game_dir(dir) {
        return FolderValidation::NeedsAttention {
            summary: "This is the game files folder (it holds game_scarlett_master.exe). Pick your launcher folder (VODKA, larp, ...) instead."
                .to_owned(),
        };
    }

    FolderValidation::NeedsAttention {
        summary: "No launcher was found in this folder. You can still install here, but multiplayer may not start."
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

/// `true` when the shortcut file at `link` launches AmericasM for `target_dir`: its target or
/// arguments name that folder. A `.lnk` stores both as UTF-16 text, so the file is searched for
/// the folder path (ignoring case). Missing or unreadable files answer `false`.
///
/// Setup uses this so that updating, repairing or uninstalling one game folder never rewrites
/// or deletes the Desktop / Start menu shortcut of another AmericasM install.
pub fn shortcut_belongs_to(link: &Path, target_dir: &Path) -> bool {
    const MAX_LNK_BYTES: u64 = 64 * 1024;
    let Ok(meta) = fs::metadata(link) else {
        return false;
    };
    if !meta.is_file() || meta.len() > MAX_LNK_BYTES {
        return false;
    }
    let Ok(bytes) = fs::read(link) else {
        return false;
    };
    let needle = target_dir
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_lowercase();
    if needle.is_empty() {
        return false;
    }
    // Strings may start at an odd offset, so both alignments are decoded.
    (0..2).any(|start| {
        let units: Vec<u16> = bytes[start.min(bytes.len())..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let text = String::from_utf16_lossy(&units).to_lowercase();
        text.match_indices(&needle).any(|(at, _)| {
            // The folder itself, not a longer folder name that starts the same way.
            text[at + needle.len()..]
                .chars()
                .next()
                .is_none_or(|c| matches!(c, '\\' | '/' | '"' | '\0'))
        })
    })
}

/// Whether Update / Repair (and the silent self-update) writes `spec` for the install in
/// `target_dir`: a shortcut that already starts this folder is refreshed, and the Start menu
/// entry is brought back when nothing is at its path. Without that entry Windows Search can't
/// find the game, so an update must not leave it missing; a Desktop shortcut the player
/// deleted stays deleted, and a shortcut of another install is never taken over.
pub fn refresh_keeps_shortcut(
    spec: &ShortcutSpec,
    target_dir: &Path,
    start_menu_programs_dir: Option<&Path>,
) -> bool {
    let link = &spec.link_path;
    if link.starts_with(target_dir) || shortcut_belongs_to(link, target_dir) {
        return true;
    }
    start_menu_programs_dir
        .is_some_and(|programs| link.starts_with(programs.join(START_MENU_SUBDIR)))
        && fs::symlink_metadata(link).is_err()
}

/// Builds the Desktop and Start menu shortcuts to create for `target_dir` given user options
/// and known Desktop / Start Menu roots. Each starts `<target>\AmericasM.exe`, the program in
/// the game folder (no shortcut is made inside the folder: the program sits there).
pub fn build_shortcut_specs(
    target_dir: &Path,
    options: &InstallOptions,
    desktop_dir: Option<&Path>,
    start_menu_programs_dir: Option<&Path>,
) -> Vec<ShortcutSpec> {
    let program_exe = target_dir.join(crate::program::PROGRAM_EXE_FILENAME);
    // The launcher opens on its own; the game starts only when the player joins a server.
    let arguments = format_hub_shortcut_args(target_dir);
    let make_spec = |link_path: PathBuf| ShortcutSpec {
        link_path,
        target_exe: program_exe.clone(),
        arguments: arguments.clone(),
        working_dir: target_dir.to_path_buf(),
        icon_path: program_exe.clone(),
        icon_index: 0,
        description: "Play AmericasM multiplayer".to_owned(),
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
    /// Prefix of the host's own environment variables (`LARP`, `VICTORY`, ...): the one
    /// [`is_inherited_env_to_strip`] drops from the shell's environment besides `LARP_*`.
    pub env_prefix: String,
}

/// Set by a host build that runs its own multiplayer (the old CTA build of larp): AmericasM then
/// switches every hook off. AmericasM's own launches must never pass it on.
pub const HOST_UI_ACTIVE_ENV: &str = "CTA_MP_HOST_UI_ACTIVE";

/// Whether an inherited environment variable is dropped before a multiplayer launch: the shell's
/// `LARP_*` settings and the host's own `<env_prefix>_*` settings (singleplayer settings never
/// leak into multiplayer, whatever the host calls its variables) and [`HOST_UI_ACTIVE_ENV`],
/// which would leave the game with no multiplayer at all.
pub fn is_inherited_env_to_strip(name: &str, env_prefix: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    let host_prefix =
        (!env_prefix.is_empty()).then(|| format!("{}_", env_prefix.to_ascii_uppercase()));
    upper.starts_with("LARP_")
        || host_prefix.is_some_and(|p| upper.starts_with(&p))
        || name.eq_ignore_ascii_case(HOST_UI_ACTIVE_ENV)
}

/// Builds the exact command line and isolated MP environment for launching AmericasM standalone
/// (`americasm.asi`) through `larp.exe` with ZERO console window.
///
/// Critical invariants:
/// - `LARP_MP=0` (prevents host-emulator MP from conflicting with standalone `americasm.asi`)
/// - `AMERICASM_MP=1`, `CTA_MP=1`
/// - `LARP_DATA_DIR=<target>\data-mp`, `AMERICASM_DATA_DIR=<target>\data-mp`
/// - Never writes into `<target>\data\`.
/// - A host that takes it gets `--console series-x` (the Series S switch is off here).
pub fn build_game_launch_spec(target_dir: &Path) -> Result<GameLaunchSpec, InstallerError> {
    build_game_launch_spec_with_appdata(target_dir, None, false, None)
}

/// The launch spec with the console the title should see (`--console series-s` when
/// `series_s_mode`, else `--console series-x`, for hosts that take the flag), and the host it
/// was built for: the caller adds the host's `extra_env` once the environment is final.
fn build_game_launch_spec_for_console(
    target_dir: &Path,
    series_s_mode: bool,
    appdata_layout: Option<&crate::AppDataLayout>,
) -> Result<(GameLaunchSpec, crate::host::HostProfile), InstallerError> {
    validate_target_dir(target_dir)?;

    let bin_dir = target_dir.join("bin");
    let Some(host) = crate::host::detect_host(target_dir) else {
        return Err(InstallerError::Manifest(format!(
            "no host runtime found in '{}' or '{}': describe it in americasm-hosts.toml",
            bin_dir.display(),
            target_dir.display()
        )));
    };
    let larp_exe = host.exe.clone();

    let game_dir_file = target_dir.join("game-dir.txt");
    if !game_dir_file.is_file() {
        return Err(InstallerError::Manifest(format!(
            "game-dir.txt not found in '{}'. Create it there and enter the full path to the \
             folder containing game_scarlett_master.exe on the first line.",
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

    // Pick the save root before the host derives its aliases and per-user folders.
    // The shader cache remains shared with the runtime in both layouts.
    let (data_mp_dir, log_file) = if let Some(layout) = appdata_layout {
        let play_log = layout.play_log_path();
        crate::guard_installer_mp_write_path(&layout.data_mp_dir.join(".probe"))?;
        crate::guard_installer_mp_write_path(&play_log)?;
        (layout.data_mp_dir.clone(), play_log)
    } else {
        let data_mp = target_dir.join(DATA_MP_SUBDIR);
        let logs = target_dir.join("logs");
        ensure_outside_sp_data(target_dir, &data_mp)?;
        ensure_outside_sp_data(target_dir, &logs)?;
        (data_mp, logs.join("americasm-play.log"))
    };
    let cache_dir = launch_cache_dir(target_dir, Some(host.name.as_str()), appdata_layout);
    check_launch_cache_dir(target_dir, &cache_dir)?;
    adopt_old_host_cache(target_dir, &cache_dir);

    let data_mp_str = data_mp_dir.to_string_lossy().into_owned();
    let mut env = BTreeMap::new();
    // Each host reads its own variable names (`LARP_*` or `VICTORY_*`): see `host.rs`. The
    // `LARP_*` entries below stay for the larp family and are ignored by other hosts.
    host.apply_launch_env(&mut env, target_dir, &data_mp_dir, &cache_dir, &frame_rate);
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
    // The upscaler folders (`<PREFIX>_DLSS_PATH`, `<PREFIX>_FSR_PATH`) and the controller
    // options (`<PREFIX>_DS_TRIGGERS`, `<PREFIX>_PROMPTS`) come from `apply_launch_env`, under
    // the host's prefix and the `LARP_` names. The upscaler folders sit next to the host
    // program: `bin\` for larp, the folder root for VODKA, whose zip puts `vodka.exe` there.
    // Unarmed on foot, left click punches (the emulator default leaves melee unbound).
    env.insert("LARP_LMB_MELEE".to_owned(), "1".to_owned());

    let mut args = vec![
        "run".to_owned(),
        game_exe.to_string_lossy().into_owned(),
        "--execute".to_owned(),
    ];
    // larp reads the console only from its command line (or its own settings menu), so the
    // Series S switch has to travel here; Series X is the default when it is off.
    let flags = crate::host::run_flags(&larp_exe);
    if flags.console {
        args.push("--console".to_owned());
        args.push(
            if series_s_mode {
                "series-s"
            } else {
                "series-x"
            }
            .to_owned(),
        );
    }
    if stream_budget != "default" && flags.stream_budget {
        args.push("--stream-budget".to_owned());
        args.push(stream_budget);
    }
    args.push("--".to_owned());
    args.push("-skipToIIS".to_owned());
    // A profile file may give a host that is not of the larp line its own command line.
    if let Some(custom) = host.custom_launch_args_for(&game_exe, target_dir, series_s_mode) {
        args = custom;
    }

    let env_prefix = host.env_prefix.clone();
    Ok((
        GameLaunchSpec {
            larp_exe,
            game_exe,
            working_dir: target_dir.to_path_buf(),
            args,
            env,
            log_file,
            env_prefix,
        },
        host,
    ))
}

/// Hosts that refuse caches inside their own folder. VODKA (build 926b76cb0a93 and later) and
/// Hyperport, which is built on it, exit at start with "refusing to use ...\cache\images for
/// game-derived data: it is inside the larp source tree" when `<PREFIX>_CACHE_DIR` points
/// under the folder that holds the host program.
const HOSTS_WITH_CACHE_OUTSIDE: [&str; 2] = ["vodka", "hyperport"];

/// The host cache folder for a launch. Most hosts keep `<target>\cache\`, shared with
/// singleplayer for pre-warmed shaders. Hosts in [`HOSTS_WITH_CACHE_OUTSIDE`] get
/// `<AppData>\data-mp\host-cache\<host>\` instead (the active layout, else the default
/// `%LOCALAPPDATA%\AmericasM\`), and fall back to `<target>\cache\` only when no AppData
/// folder can be found or it sits inside the target folder.
pub(crate) fn launch_cache_dir(
    target_dir: &Path,
    host_name: Option<&str>,
    appdata_layout: Option<&crate::AppDataLayout>,
) -> PathBuf {
    let inside = target_dir.join("cache");
    let Some(name) = host_name.filter(|n| HOSTS_WITH_CACHE_OUTSIDE.contains(n)) else {
        return inside;
    };
    let data_mp = match appdata_layout {
        Some(layout) => Some(layout.data_mp_dir.clone()),
        None => crate::AppDataLayout::resolve().map(|l| l.data_mp_dir),
    };
    match data_mp {
        Some(root) if !root.starts_with(target_dir) => root.join("host-cache").join(name),
        _ => inside,
    }
}

/// Whether `dir` is missing or holds nothing.
fn dir_is_empty(dir: &Path) -> bool {
    fs::read_dir(dir).map_or(true, |mut it| it.next().is_none())
}

/// Moves the graphics cache a host built in `<target>\cache\` into its new folder outside the
/// target, once, when the new folder is still empty. Up to 3.1.1 VODKA kept its cache there;
/// 3.1.2 moved it out (newer VODKA builds refuse it inside their folder), which left players
/// with a fresh, empty cache: the next join rebuilt every pipeline (about 80,000, from minutes
/// to hours, longer on a PC short of memory) and looked stuck at 94%. Each entry is renamed,
/// which is instant on the same drive; an entry that cannot be renamed (another drive, a file
/// in use) stays where it is and that part is built again.
pub(crate) fn adopt_old_host_cache(target_dir: &Path, cache_dir: &Path) -> usize {
    let old = target_dir.join("cache");
    if cache_dir == old || cache_dir.starts_with(target_dir) || dir_is_empty(&old) {
        return 0;
    }
    if !dir_is_empty(cache_dir) {
        return 0;
    }
    if fs::create_dir_all(cache_dir).is_err() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(&old) else {
        return 0;
    };
    let mut moved = 0;
    for entry in entries.flatten() {
        let to = cache_dir.join(entry.file_name());
        if fs::rename(entry.path(), &to).is_ok() {
            moved += 1;
        }
    }
    if moved > 0 {
        let _ = fs::remove_dir(&old);
    }
    moved
}

/// Runs the singleplayer-data guard for a cache folder inside the target, and the general
/// write guard for one outside it.
fn check_launch_cache_dir(target_dir: &Path, cache_dir: &Path) -> Result<(), InstallerError> {
    if cache_dir.starts_with(target_dir) {
        ensure_outside_sp_data(target_dir, cache_dir)
    } else {
        crate::guard_installer_mp_write_path(&cache_dir.join(".probe"))
    }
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
/// optional **Series S Mode** (`--console series-s`, else `--console series-x`, plus
/// `AMERICASM_SERIES_S=1`), and optional `%LOCALAPPDATA%\AmericasM\` AppData isolation (still sharing `<target>\cache\` for pre-warmed
/// shaders and never touching SP `data\`).
pub fn build_game_launch_spec_with_appdata(
    target_dir: &Path,
    connect_target: Option<&crate::ConnectTarget>,
    series_s_mode: bool,
    appdata_layout: Option<&crate::AppDataLayout>,
) -> Result<GameLaunchSpec, InstallerError> {
    let (mut spec, host) =
        build_game_launch_spec_for_console(target_dir, series_s_mode, appdata_layout)?;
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
    // The player's launcher choices (Graphics and Performance pages) win over the host's own
    // settings; the host's extra variables still come last.
    let config_dir = match appdata_layout {
        Some(layout) => layout.data_mp_dir.join("config"),
        None => target_dir.join(DATA_MP_SUBDIR).join("config"),
    };
    crate::launch_settings::LaunchSettings::load(&config_dir).apply_env(
        &mut spec.env,
        &spec.env_prefix,
        None,
    );
    // Which game build the dump is, for the mod's environment report (best effort: a launch
    // never fails because the hash couldn't be read).
    let cache_dir = spec.env.get("AMERICASM_DATA_DIR").map(PathBuf::from);
    if let Ok(fp) = crate::title_build::fingerprint(
        &spec.game_exe,
        cache_dir.as_deref().filter(|d| d.is_dir()),
        &crate::title_build::table_for_install(target_dir),
    ) {
        crate::title_build::apply_env(&fp, &mut spec.env);
    }
    crate::host_version::apply_env(
        &spec.larp_exe,
        cache_dir.as_deref().filter(|d| d.is_dir()),
        &mut spec.env,
    );
    // The mode the launcher asked for, so the mod can report it even on hosts whose command
    // line doesn't carry `--console` (the title's own flag still wins in the mod).
    spec.env.insert(
        americasm_proto::CONSOLE_ENV.to_owned(),
        if series_s_mode { "series-s" } else { "series-x" }.to_owned(),
    );
    // Last, so the host's extra variables can only add to the final environment.
    host.apply_extra_env(&mut spec.env);
    Ok(spec)
}

/// Builds a [`GameLaunchSpec`] with optional `AMERICASM_SERVER` direct-connect target and
/// optional **Series S Mode** (`--console series-s` on the host's command line), automatically using
/// `%LOCALAPPDATA%\AmericasM\` when AppData mode is active and never touching SP `data\`.
pub fn build_game_launch_spec_with_options(
    target_dir: &Path,
    connect_target: Option<&crate::ConnectTarget>,
    series_s_mode: bool,
) -> Result<GameLaunchSpec, InstallerError> {
    let appdata = crate::resolve_active_appdata_for_target(target_dir, connect_target.is_some());
    build_game_launch_spec_with_appdata(target_dir, connect_target, series_s_mode, appdata.as_ref())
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
    let host = crate::host::detect_host(target_dir);
    let cache_dir = launch_cache_dir(
        target_dir,
        host.as_ref().map(|h| h.name.as_str()),
        appdata_layout,
    );
    check_launch_cache_dir(target_dir, &cache_dir)?;
    adopt_old_host_cache(target_dir, &cache_dir);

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
        (
            layout.data_mp_dir.clone(),
            layout.logs_dir.clone(),
            settings_path,
        )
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
    String::from_utf8(buf).map_err(|_| {
        InstallerError::Manifest(format!("file '{}' is not valid UTF-8", path.display()))
    })
}

#[cfg(test)]
mod cache_dir_tests {
    use super::launch_cache_dir;
    use crate::AppDataLayout;
    use std::path::Path;

    #[test]
    fn vodka_cache_goes_outside_its_folder() {
        let target = Path::new("/u/AppData/Local/AmericasLauncher/sources/vodka");
        let layout = AppDataLayout::from_root("/u/AppData/Local/AmericasM");
        let dir = launch_cache_dir(target, Some("vodka"), Some(&layout));
        assert_eq!(dir, Path::new("/u/AppData/Local/AmericasM/data-mp/host-cache/vodka"));
        assert!(!dir.starts_with(target));
        let dir = launch_cache_dir(target, Some("hyperport"), Some(&layout));
        assert!(!dir.starts_with(target));
    }

    #[test]
    fn the_old_vodka_cache_moves_to_the_new_folder_once() {
        let root = std::env::temp_dir().join(format!("am-cache-adopt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let target = root.join("sources").join("vodka");
        let new_dir = root.join("AmericasM").join("data-mp").join("host-cache").join("vodka");
        std::fs::create_dir_all(target.join("cache").join("pipelines")).unwrap();
        std::fs::write(target.join("cache").join("pipelines").join("p.bin"), b"x").unwrap();
        std::fs::write(target.join("cache").join("manifest"), b"m").unwrap();

        assert_eq!(super::adopt_old_host_cache(&target, &new_dir), 2);
        assert!(new_dir.join("pipelines").join("p.bin").is_file());
        assert!(new_dir.join("manifest").is_file());
        assert!(!target.join("cache").exists());

        // A new folder that already has a cache is left alone.
        std::fs::create_dir_all(target.join("cache")).unwrap();
        std::fs::write(target.join("cache").join("stale"), b"s").unwrap();
        assert_eq!(super::adopt_old_host_cache(&target, &new_dir), 0);
        assert!(target.join("cache").join("stale").is_file());
        // A cache inside the target is never moved onto itself.
        assert_eq!(super::adopt_old_host_cache(&target, &target.join("cache")), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn other_hosts_keep_the_shared_cache() {
        let target = Path::new("/games/larp");
        let layout = AppDataLayout::from_root("/u/AmericasM");
        assert_eq!(
            launch_cache_dir(target, Some("larp"), Some(&layout)),
            target.join("cache")
        );
        // A layout inside the target folder never wins over the target cache.
        let inner = AppDataLayout::from_root("/games/larp/appdata");
        assert_eq!(
            launch_cache_dir(target, Some("vodka"), Some(&inner)),
            target.join("cache")
        );
    }
}
