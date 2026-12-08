//! Zero-CLI installation locator, remembered path persistence, native Windows Folder Picker,
//! built-in pinned release public key, and `Play-AmericasM.cmd` launcher generator.
//!
//! 100% safe Rust (`#![forbid(unsafe_code)]` compatible) — never modifies singleplayer `data/`.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use americasm_proto::decode_ed25519_pubkey_hex;

use crate::{
    DATA_MP_SUBDIR, ENABLED_MARKER_FILENAME, InstallerError, MODS_SUBDIR, VERSION_FILENAME,
    atomic_write, ensure_outside_sp_data, is_symlink_or_reparse_point, validate_target_dir,
};

/// Official AmericasM Ed25519 release signing public key (64 lowercase hex characters),
/// compiled into `AmericasM-Setup.exe` so double-clicking requires zero CLI flags.
///
/// Build pipelines may inject a rotated release signing key at compile time via
/// `AMERICASM_RELEASE_PUBKEY_HEX`, and users/self-hosters may override at runtime via `--pubkey`.
pub const OFFICIAL_RELEASE_PUBKEY_HEX: &str = match option_env!("AMERICASM_RELEASE_PUBKEY_HEX") {
    Some(v) => v,
    // Nothing-up-my-sleeve Ed25519 public key placeholder (overridden at release build time via
    // `AMERICASM_RELEASE_PUBKEY_HEX` or at runtime via `--pubkey`).
    None => "5e8c2f41a7d39b6012c4e89f3a71d0b5c8e24a961f3074d8b92c6a05e14f83d2",
};

/// Subdirectory under `%LOCALAPPDATA%` where `AmericasM-Setup.exe` remembers the chosen folder.
pub const SAVED_PATH_DIR: &str = "AmericasM";
/// Persisted install directory file (`%LOCALAPPDATA%\AmericasM\install_path.txt`).
pub const SAVED_PATH_FILENAME: &str = "install_path.txt";
/// Generated one-click launcher script written into `<target>/Play-AmericasM.cmd`.
pub const LAUNCHER_CMD_FILENAME: &str = "Play-AmericasM.cmd";
/// Maximum bytes read from `install_path.txt` (prevents unbounded reads).
const MAX_SAVED_PATH_BYTES: u64 = 1024;
/// Maximum immediate subdirectories inspected per root during bounded shallow auto-detection.
const MAX_SUBDIRS_PER_ROOT: usize = 64;

/// System directories skipped during bounded shallow drive-root auto-detection.
const IGNORED_ROOT_DIRS: &[&str] = &[
    "$recycle.bin",
    "system volume information",
    "windows",
    "programdata",
    "perflogs",
    "recovery",
    "msocache",
    "users",
    "documents and settings",
    "intel",
    "amd",
    "nvidia",
    "onedrivetemp",
];

/// Utility/non-game executables ignored when checking whether a directory holds a host runtime.
const IGNORED_EXES: &[&str] = &[
    "americasm-setup.exe",
    "americasm-diag.exe",
    "americasm-masterlist.exe",
    "americasm-webpanel.exe",
    "americasm-server.exe",
    "unins000.exe",
];

/// Resolves the Ed25519 release signing public key: uses `cli_override` when supplied,
/// otherwise falls back cleanly to [`OFFICIAL_RELEASE_PUBKEY_HEX`].
pub fn resolve_release_pubkey(cli_override: Option<&str>) -> Result<String, InstallerError> {
    let raw = cli_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(OFFICIAL_RELEASE_PUBKEY_HEX)
        .trim();
    if decode_ed25519_pubkey_hex(raw).is_none() {
        return Err(InstallerError::InvalidPublicKeyHex);
    }
    Ok(raw.to_ascii_lowercase())
}

/// Returns the default persistence file `%LOCALAPPDATA%\AmericasM\install_path.txt`
/// (falling back to `%APPDATA%` or `$HOME/.local/share` on non-Windows hosts).
pub fn default_saved_path_file() -> Option<PathBuf> {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        let trimmed = local_app_data.trim();
        if !trimmed.is_empty() {
            return Some(
                PathBuf::from(trimmed)
                    .join(SAVED_PATH_DIR)
                    .join(SAVED_PATH_FILENAME),
            );
        }
    }
    if let Ok(app_data) = std::env::var("APPDATA") {
        let trimmed = app_data.trim();
        if !trimmed.is_empty() {
            return Some(
                PathBuf::from(trimmed)
                    .join(SAVED_PATH_DIR)
                    .join(SAVED_PATH_FILENAME),
            );
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return Some(
                PathBuf::from(trimmed)
                    .join(".local")
                    .join("share")
                    .join(SAVED_PATH_DIR)
                    .join(SAVED_PATH_FILENAME),
            );
        }
    }
    None
}

/// Reads the remembered game/build directory from `state_file`, returning `Some(path)` ONLY
/// if the saved path is still an existing non-symlink directory.
pub fn load_saved_install_path(state_file: &Path) -> Option<PathBuf> {
    let meta = fs::symlink_metadata(state_file).ok()?;
    if is_symlink_or_reparse_point(&meta) || !meta.is_file() {
        return None;
    }
    let f = File::open(state_file).ok()?;
    let mut buf = Vec::new();
    f.take(MAX_SAVED_PATH_BYTES).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8(buf).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    validate_target_dir(&path).ok()?;
    Some(path)
}

/// Persists `install_dir` atomically to `state_file` (creating parent directory if needed).
pub fn save_install_path(state_file: &Path, install_dir: &Path) -> Result<(), InstallerError> {
    validate_target_dir(install_dir)?;
    if let Some(parent) = state_file.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let content = format!("{}\n", install_dir.display());
    atomic_write(state_file, content.as_bytes())?;
    Ok(())
}

/// Returns `true` if `dir` looks like a valid game / host emulator build folder (contains
/// `mods/`, `mods-optional/`, `bin/<host>.exe`, existing AmericasM markers, or a host `.exe`
/// alongside `data/`). Strictly non-recursive and symlink-safe.
pub fn is_likely_host_runtime_dir(dir: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    if is_symlink_or_reparse_point(&meta) || !meta.is_dir() {
        return false;
    }

    // 1. Existing AmericasM marker or version file -> immediate positive.
    if dir.join(ENABLED_MARKER_FILENAME).is_file()
        || dir.join(VERSION_FILENAME).is_file()
        || dir.join(DATA_MP_SUBDIR).is_dir()
    {
        return true;
    }

    // 2. Standard `mods/` or `mods-optional/` directory alongside `bin/` or `data/`.
    let has_mods = dir.join(MODS_SUBDIR).is_dir() || dir.join("mods-optional").is_dir();
    let has_bin = dir.join("bin").is_dir();
    let has_data = dir.join("data").is_dir();
    if has_mods && (has_bin || has_data || dir_has_host_exe(dir)) {
        return true;
    }

    // 3. `bin/` folder containing a host emulator `.exe`.
    if has_bin && dir_has_host_exe(&dir.join("bin")) {
        return true;
    }

    // 4. Direct host `.exe` alongside `data/` (single-folder emulator build layout).
    if has_data && dir_has_host_exe(dir) {
        return true;
    }

    false
}

fn dir_has_host_exe(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.take(MAX_SUBDIRS_PER_ROOT).flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".exe") && !IGNORED_EXES.contains(&lower.as_str()) && path.is_file() {
            return true;
        }
    }
    false
}

/// Performs a bounded shallow scan (each root + at most 1 immediate subdirectory level, capped at
/// [`MAX_SUBDIRS_PER_ROOT`] entries per root) returning candidate host runtime directories.
/// Designed to finish in `< 100 ms` across all mounted drives without ever recursing deeply.
pub fn scan_shallow_candidates(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut results = Vec::new();
    let mut seen = HashSet::new();

    let mut push_unique = |p: PathBuf| {
        let key = p.to_string_lossy().to_ascii_lowercase();
        if seen.insert(key) {
            results.push(p);
        }
    };

    for root in roots {
        if is_likely_host_runtime_dir(root) {
            push_unique(root.clone());
        }
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.take(MAX_SUBDIRS_PER_ROOT).flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if IGNORED_ROOT_DIRS.contains(&name.to_ascii_lowercase().as_str()) {
                continue;
            }
            if is_likely_host_runtime_dir(&path) {
                push_unique(path);
            }
        }
    }
    results
}

/// Auto-scans current executable directory, parent directory, current working directory, and
/// top-level folders on mounted drive roots (`C:\`..`Z:\`) in `< 100 ms`.
pub fn auto_detect_install_dirs() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        roots.push(dir.to_path_buf());
        if let Some(parent) = dir.parent() {
            roots.push(parent.to_path_buf());
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }

    #[cfg(windows)]
    {
        for letter in b'C'..=b'Z' {
            let root = PathBuf::from(format!("{}:\\", letter as char));
            if root.is_dir() {
                roots.push(root);
            }
        }
    }

    scan_shallow_candidates(&roots)
}

/// Opens a native Windows Folder Picker dialog (`System.Windows.Forms.FolderBrowserDialog`)
/// titled `"Select your game / build folder for AmericasM"` using zero `unsafe` code.
/// Returns `None` if the user cancels or if unavailable on non-Windows platforms.
#[cfg(windows)]
pub fn pick_folder_dialog(initial_dir: Option<&Path>) -> Option<PathBuf> {
    use std::process::Command;

    let script = concat!(
        "Add-Type -AssemblyName System.Windows.Forms; ",
        "$d = New-Object System.Windows.Forms.FolderBrowserDialog; ",
        "$d.Description = 'Select your game / build folder for AmericasM'; ",
        "$d.UseDescriptionForTitle = $true; ",
        "$d.ShowNewFolderButton = $false; ",
        "if ($env:CTA_PICKER_INIT -and (Test-Path -LiteralPath $env:CTA_PICKER_INIT)) { ",
        "  $d.SelectedPath = $env:CTA_PICKER_INIT ",
        "}; ",
        "if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { ",
        "  [Console]::Out.Write($d.SelectedPath) ",
        "}"
    );

    let mut cmd = Command::new("powershell.exe");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-Sta",
        "-WindowStyle",
        "Hidden",
        "-Command",
        script,
    ]);
    if let Some(init) = initial_dir {
        cmd.env("CTA_PICKER_INIT", init);
    }
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let chosen = String::from_utf8(output.stdout).ok()?;
    let trimmed = chosen.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    path.is_dir().then_some(path)
}

#[cfg(not(windows))]
pub fn pick_folder_dialog(_initial_dir: Option<&Path>) -> Option<PathBuf> {
    None
}

/// Writes a clean one-click launcher `<target>/Play-AmericasM.cmd` that checks for signed updates
/// (when `AmericasM-Setup.exe` is present) and launches the host runtime with `CTA_MP=1` /
/// `LARP_MP=1` without ever modifying singleplayer `<target>/data/`.
pub fn write_launcher_script(target_dir: &Path) -> Result<PathBuf, InstallerError> {
    validate_target_dir(target_dir)?;
    let launcher_path = target_dir.join(LAUNCHER_CMD_FILENAME);
    ensure_outside_sp_data(target_dir, &launcher_path)?;

    let script = "@echo off\r\n\
setlocal\r\n\
set \"TARGET_DIR=%~dp0\"\r\n\
if \"%TARGET_DIR:~-1%\"==\"\\\" set \"TARGET_DIR=%TARGET_DIR:~0,-1%\"\r\n\
cd /d \"%TARGET_DIR%\"\r\n\
set CTA_MP=1\r\n\
set AMERICASM_MP=1\r\n\
set LARP_MP=1\r\n\
if exist \"%TARGET_DIR%\\AmericasM-Setup.exe\" (\r\n\
  echo [AmericasM] Checking for signed updates...\r\n\
  \"%TARGET_DIR%\\AmericasM-Setup.exe\" --update --target \"%TARGET_DIR%\"\r\n\
)\r\n\
if exist \"%TARGET_DIR%\\bin\\launch-mp.ps1\" (\r\n\
  powershell -NoProfile -ExecutionPolicy Bypass -File \"%TARGET_DIR%\\bin\\launch-mp.ps1\" %*\r\n\
  if errorlevel 1 pause\r\n\
  exit /b %errorlevel%\r\n\
)\r\n\
if exist \"%TARGET_DIR%\\bin\\launch.ps1\" (\r\n\
  powershell -NoProfile -ExecutionPolicy Bypass -File \"%TARGET_DIR%\\bin\\launch.ps1\" %*\r\n\
  if errorlevel 1 pause\r\n\
  exit /b %errorlevel%\r\n\
)\r\n\
if exist \"%TARGET_DIR%\\series-x.cmd\" (\r\n\
  call \"%TARGET_DIR%\\series-x.cmd\" %*\r\n\
  exit /b %errorlevel%\r\n\
)\r\n\
if exist \"%TARGET_DIR%\\bin\\larp.exe\" (\r\n\
  if exist \"%TARGET_DIR%\\game-dir.txt\" (\r\n\
    set /p GAME_DIR=<\"%TARGET_DIR%\\game-dir.txt\"\r\n\
    \"%TARGET_DIR%\\bin\\larp.exe\" run \"%GAME_DIR%\\game_scarlett_master.exe\" --execute -- -skipToIIS\r\n\
    if errorlevel 1 pause\r\n\
    exit /b %errorlevel%\r\n\
  )\r\n\
)\r\n\
echo Could not find host runtime launcher in \"%TARGET_DIR%\" or \"%TARGET_DIR%\\bin\\\".\r\n\
pause\r\n\
exit /b 1\r\n";

    atomic_write(&launcher_path, script.as_bytes())?;
    Ok(launcher_path)
}
