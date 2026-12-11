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
    // The public key that signs the published releases (it is public, so it lives in the
    // source): every build, CI included, then verifies real releases without extra setup.
    // Before, the default was a placeholder, and a build made without the variable rejected
    // every signed release.
    // New key for the 1.0.0 fresh start (2026-12-11): the key behind 017f1a59... was lost.
    None => "dbcc7b2b3a2d5cda645c04c7f73132f406e714e7910f0a7185c89ea4bbc7ffea",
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

    // 3. `bin/` folder containing a known host program, or any program when the folder also has
    //    the game path file (`game-dir.txt`). A `bin/` of programs alone is not enough: plenty
    //    of unrelated tools (build agents, SDKs) are laid out that way.
    if has_bin
        && (dir_has_known_host_exe(&dir.join("bin"))
            || (dir.join("game-dir.txt").is_file() && dir_has_host_exe(&dir.join("bin"))))
    {
        return true;
    }

    // 4. Host `.exe` alongside `data/` (single-folder emulator build layout). Same rule as 3: a
    //    known host program, or any program plus `game-dir.txt`. Any program next to a `data`
    //    folder alone also matches ordinary tools (screen recorders, launchers).
    if has_data
        && (dir_has_known_host_exe(dir)
            || (dir.join("game-dir.txt").is_file() && dir_has_host_exe(dir)))
    {
        return true;
    }

    false
}

/// `true` when `dir` holds a program named like one of the built-in host profiles (`host.rs`).
fn dir_has_known_host_exe(dir: &Path) -> bool {
    crate::host::builtin_specs()
        .iter()
        .flat_map(|spec| spec.exe_names.iter())
        .any(|name| dir.join(name).is_file())
}

/// Orders detected folders so the one most likely to be the player's game comes first: a host
/// folder Setup was started from (`preferred`), then an existing AmericasM install, then a
/// configured host (program + `game-dir.txt`), then the rest. The order within each group is
/// kept.
pub fn rank_install_candidates(mut found: Vec<PathBuf>, preferred: &[PathBuf]) -> Vec<PathBuf> {
    let score = |dir: &Path| -> u8 {
        let installed = dir.join(MODS_SUBDIR).join(crate::ASI_FILENAME).is_file()
            || dir.join(VERSION_FILENAME).is_file();
        let configured = dir.join("game-dir.txt").is_file();
        let known_host = dir_has_known_host_exe(&dir.join("bin")) || dir_has_known_host_exe(dir);
        let base = match (installed, configured, known_host) {
            (true, _, _) => 3,
            (false, true, true) => 2,
            (false, _, true) | (false, true, false) => 1,
            _ => 0,
        };
        if base > 0 && preferred.iter().any(|p| p == dir) {
            4
        } else {
            base
        }
    };
    found.sort_by_key(|dir| std::cmp::Reverse(score(dir)));
    found
}

/// Per-user folders where people commonly unpack games (`Downloads`, `Desktop`, `Documents`,
/// `Games`), searched one level deep like the drive roots.
fn user_game_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
        let home = PathBuf::from(home);
        for sub in [
            "Downloads",
            "Desktop",
            "Documents",
            "Games",
            "OneDrive\\Desktop",
        ] {
            let dir = home.join(sub);
            if dir.is_dir() {
                roots.push(dir);
            }
        }
    }
    roots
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
    let mut preferred = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        roots.push(dir.to_path_buf());
        preferred.push(dir.to_path_buf());
        if let Some(parent) = dir.parent() {
            roots.push(parent.to_path_buf());
            // Setup copied into `<game>\bin\` belongs to `<game>`.
            if dir
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("bin"))
            {
                preferred.push(parent.to_path_buf());
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        preferred.push(cwd.clone());
        roots.push(cwd);
    }
    roots.extend(user_game_roots());

    #[cfg(windows)]
    {
        for letter in b'C'..=b'Z' {
            let root = PathBuf::from(format!("{}:\\", letter as char));
            if root.is_dir() {
                roots.push(root.join("Games"));
                roots.push(root);
            }
        }
    }

    rank_install_candidates(scan_shallow_candidates(&roots), &preferred)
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

/// Generated isolated MP PowerShell launcher written into `<target>/bin/launch-americasm.ps1`
/// so upstream host forks never fall back to singleplayer `bin/launch.ps1` (`LARP_DATA_DIR = data`).
pub const LAUNCHER_PS1_FILENAME: &str = "launch-americasm.ps1";

/// Writes a clean one-click launcher `<target>/Play-AmericasM.cmd` (and isolated
/// `<target>/bin/launch-americasm.ps1` when `bin/` exists) that delegates to the silent GUI
/// launcher `AmericasM-Setup.exe --launch --target "<target>"` (with zero console flash when
/// present) or launches the host runtime with `LARP_MP=0`, `AMERICASM_MP=1`, `CTA_MP=1`, and
/// **`LARP_DATA_DIR = <target>\data-mp`** without ever modifying or loading singleplayer
/// `<target>/data/`.
pub fn write_launcher_script(target_dir: &Path) -> Result<PathBuf, InstallerError> {
    validate_target_dir(target_dir)?;
    let launcher_path = target_dir.join(LAUNCHER_CMD_FILENAME);
    ensure_outside_sp_data(target_dir, &launcher_path)?;

    let bin_dir = target_dir.join("bin");
    if bin_dir.is_dir() {
        let ps1_path = bin_dir.join(LAUNCHER_PS1_FILENAME);
        ensure_outside_sp_data(target_dir, &ps1_path)?;
        let ps1 = concat!(
            "# AmericasM Isolated Multiplayer Launcher (leaves singleplayer data\\ 100% untouched).\r\n",
            "param([switch]$Intro, [switch]$SeriesS)\r\n",
            "$ErrorActionPreference = 'Stop'\r\n",
            "$bin = $PSScriptRoot\r\n",
            "$here = Split-Path -Parent $bin\r\n",
            "\r\n",
            "$gameFile = Join-Path $here 'game-dir.txt'\r\n",
            "if (-not (Test-Path $gameFile)) { throw 'no game-dir.txt: run configure.cmd first' }\r\n",
            "$gameDir = (Get-Content $gameFile -TotalCount 1).Trim()\r\n",
            "$title = Join-Path $gameDir 'game_scarlett_master.exe'\r\n",
            "if (-not (Test-Path $title)) { throw \"no game at ${title}: run configure.cmd again\" }\r\n",
            "\r\n",
            "$ini = Join-Path $here 'options.ini'\r\n",
            "$opt = @{ frame_rate = '60'; stream_budget = 'default' }\r\n",
            "if (Test-Path $ini) {\r\n",
            "    foreach ($line in Get-Content $ini) {\r\n",
            "        $t = ($line -replace '[;#].*$', '').Trim()\r\n",
            "        if (-not $t) { continue }\r\n",
            "        $k, $v = $t -split '=', 2 | ForEach-Object { $_.Trim().ToLowerInvariant() }\r\n",
            "        if ($null -ne $v -and $opt.ContainsKey($k)) { $opt[$k] = $v }\r\n",
            "    }\r\n",
            "}\r\n",
            "if ($opt['frame_rate'] -notin '30', '40', '60') { $opt['frame_rate'] = '60' }\r\n",
            "if ($opt['stream_budget'] -notmatch '^(default|[1-9][0-9]{0,6})$') { $opt['stream_budget'] = 'default' }\r\n",
            "\r\n",
            "Get-ChildItem env:LARP_* -ErrorAction SilentlyContinue | ForEach-Object { Remove-Item \"env:$($_.Name)\" }\r\n",
            "# Set only for a larp build with its own multiplayer; here it would switch AmericasM off.\r\n",
            "Remove-Item env:CTA_MP_HOST_UI_ACTIVE -ErrorAction SilentlyContinue\r\n",
            "$env:LARP_CACHE_DIR = Join-Path $here 'cache'\r\n",
            "$env:LARP_DATA_DIR = Join-Path $here 'data-mp'\r\n",
            "$env:AMERICASM_DATA_DIR = $env:LARP_DATA_DIR\r\n",
            "$env:LARP_FRAME_RATE = $opt['frame_rate']\r\n",
            "$env:LARP_DLSS_PATH = Join-Path $bin 'dlss'\r\n",
            "$env:LARP_FSR_PATH = Join-Path $bin 'fsr'\r\n",
            "$env:LARP_DS_TRIGGERS = '1'\r\n",
            "$env:LARP_PROMPTS = 'auto'\r\n",
            "$env:LARP_LMB_MELEE = '1'\r\n",
            "$env:AMERICASM_MP = '1'\r\n",
            "$env:CTA_MP = '1'\r\n",
            "$env:LARP_MP = '0'\r\n",
            "\r\n",
            "$logs = Join-Path $here 'logs'\r\n",
            "New-Item -ItemType Directory -Force $env:LARP_CACHE_DIR, $env:LARP_DATA_DIR, $logs | Out-Null\r\n",
            "$spSettings = Join-Path $here 'data\\7952987A\\settings.ini'\r\n",
            "$mpSettings = Join-Path $env:LARP_DATA_DIR '7952987A\\settings.ini'\r\n",
            "if ((-not (Test-Path $mpSettings)) -and (Test-Path $spSettings)) {\r\n",
            "    New-Item -ItemType Directory -Force (Split-Path -Parent $mpSettings) | Out-Null\r\n",
            "    Copy-Item -Path $spSettings -Destination $mpSettings -Force -ErrorAction SilentlyContinue\r\n",
            "}\r\n",
            "$log = Join-Path $logs 'americasm-play.log'\r\n",
            "Set-Location $here\r\n",
            "$args_ = @('run', \"`\"$title`\"\", '--execute')\r\n",
            "if ($opt['stream_budget'] -ne 'default') { $args_ += @('--stream-budget', $opt['stream_budget']) }\r\n",
            "$args_ += '--'\r\n",
            "if (-not $Intro) { $args_ += '-skipToIIS' }\r\n",
            "Write-Host \"[AmericasM] Isolated MP data: $($env:LARP_DATA_DIR) (SP data\\ untouched)\"\r\n",
            "$hostExe = 'larp.exe', 'vodka.exe', 'victory.exe' | ForEach-Object { Join-Path $bin $_ } | Where-Object { Test-Path $_ } | Select-Object -First 1\r\n",
            "if (-not $hostExe) { throw \"no host runtime (larp.exe, vodka.exe or victory.exe) in $bin\" }\r\n",
            "# Hosts that take --console pick Series X or Series S from it (Series X unless -SeriesS).\r\n",
            "if ([Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($hostExe)).Contains('--console series-s')) {\r\n",
            "    $console = if ($SeriesS) { 'series-s' } else { 'series-x' }\r\n",
            "    $args_ = @($args_[0..2]) + @('--console', $console) + @($args_[3..($args_.Count - 1)])\r\n",
            "}\r\n",
            "if ((Split-Path -Leaf $hostExe) -eq 'victory.exe') {\r\n",
            "    $env:VICTORY_DATA_DIR = $env:LARP_DATA_DIR\r\n",
            "    $env:VICTORY_CACHE_DIR = $env:LARP_CACHE_DIR\r\n",
            "    $env:VICTORY_FRAME_RATE = $env:LARP_FRAME_RATE\r\n",
            "}\r\n",
            "$p = Start-Process -FilePath $hostExe -ArgumentList $args_ -NoNewWindow -PassThru `\r\n",
            "    -RedirectStandardOutput $log -RedirectStandardError \"$log.err\"\r\n",
            "$null = $p.Handle\r\n",
            "$p.WaitForExit()\r\n",
            "if (Test-Path \"$log.err\") {\r\n",
            "    Get-Content \"$log.err\" | Add-Content $log\r\n",
            "    Remove-Item -LiteralPath \"$log.err\" -ErrorAction SilentlyContinue\r\n",
            "}\r\n",
            "exit $p.ExitCode\r\n",
        );
        atomic_write(&ps1_path, ps1.as_bytes())?;
    }

    let script = "@echo off\r\n\
setlocal\r\n\
set \"TARGET_DIR=%~dp0\"\r\n\
if \"%TARGET_DIR:~-1%\"==\"\\\" set \"TARGET_DIR=%TARGET_DIR:~0,-1%\"\r\n\
cd /d \"%TARGET_DIR%\"\r\n\
set CTA_MP=1\r\n\
set AMERICASM_MP=1\r\n\
set \"CTA_MP_HOST_UI_ACTIVE=\"\r\n\
set LARP_MP=0\r\n\
set \"LARP_DATA_DIR=%TARGET_DIR%\\data-mp\"\r\n\
set \"AMERICASM_DATA_DIR=%TARGET_DIR%\\data-mp\"\r\n\
set \"VICTORY_DATA_DIR=%TARGET_DIR%\\data-mp\"\r\n\
if exist \"%TARGET_DIR%\\AmericasM-Setup.exe\" (\r\n\
  start \"\" \"%TARGET_DIR%\\AmericasM-Setup.exe\" --launch --target \"%TARGET_DIR%\"\r\n\
  exit /b 0\r\n\
)\r\n\
if exist \"%TARGET_DIR%\\bin\\launch-americasm.ps1\" (\r\n\
  powershell -NoProfile -ExecutionPolicy Bypass -File \"%TARGET_DIR%\\bin\\launch-americasm.ps1\" %*\r\n\
  if errorlevel 1 pause\r\n\
  exit /b %errorlevel%\r\n\
)\r\n\
set \"HOST_EXE=\"\r\n\
for %%H in (bin\\larp.exe bin\\vodka.exe bin\\victory.exe larp.exe vodka.exe victory.exe) do (\r\n\
  if not defined HOST_EXE if exist \"%TARGET_DIR%\\%%H\" set \"HOST_EXE=%TARGET_DIR%\\%%H\"\r\n\
)\r\n\
if defined HOST_EXE if exist \"%TARGET_DIR%\\game-dir.txt\" (\r\n\
  set /p GAME_DIR=<\"%TARGET_DIR%\\game-dir.txt\"\r\n\
  call \"%%HOST_EXE%%\" run \"%%GAME_DIR%%\\game_scarlett_master.exe\" --execute -- -skipToIIS\r\n\
  if errorlevel 1 pause\r\n\
  exit /b %errorlevel%\r\n\
)\r\n\
echo Could not find host runtime launcher in \"%TARGET_DIR%\" or \"%TARGET_DIR%\\bin\\\".\r\n\
pause\r\n\
exit /b 1\r\n";

    atomic_write(&launcher_path, script.as_bytes())?;
    Ok(launcher_path)
}
