//! The installed program and what it leaves in the game folder.
//!
//! - `<game folder>\AmericasM.exe` is what players start. Started under that name without
//!   arguments it plays; `--setup` opens Setup. Releases still publish `AmericasM-Setup.exe` for
//!   the first download, and the updater stores that file as `AmericasM.exe`.
//! - The Installed apps entry (`HKCU\...\Uninstall\AmericasM`) shows the program with its version
//!   and folder. Its Uninstall runs `AmericasM.exe uninstall --target <folder>`.
//! - Files that earlier versions placed in the game folder are removed, each only when its
//!   content shows that it is ours. larp's own launchers (`configure.cmd`, `series-x.cmd`,
//!   `series-s.cmd`, `bin\launch.ps1`, `bin\configure.ps1`), `data\`, `options.ini` and
//!   `controls.ini` are never touched.
//! - `data-mp\americasm-files.txt` records each file Setup placed, with its BLAKE3 hash. A later
//!   version removes a recorded file it no longer ships, and only while the file is unchanged.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use americasm_proto::AsiReleaseSignature;

use crate::{
    ASI_FILENAME, ASI_SIDECAR_FILENAME, DATA_MP_SUBDIR, ENABLED_MARKER_FILENAME, InstallerError,
    LAUNCHER_CMD_FILENAME, MODS_SUBDIR, PLAY_SHORTCUT_FILENAME, SETUP_EXE_FILENAME,
    SETUP_EXE_SIG_FILENAME, SIGNATURES_FILENAME, SIGNATURES_TOML_FILENAME,
    SIGNATURES_TOML_SIG_FILENAME, SP_DATA_SUBDIR, VERSION_FILENAME, atomic_write,
    cleanup_stale_old_files, compare_semver, ensure_outside_sp_data, host,
    is_symlink_or_reparse_point, shortcut_belongs_to, validate_target_dir,
};

/// The program players start, in the game folder.
pub const PROGRAM_EXE_FILENAME: &str = "AmericasM.exe";
/// Signature of [`PROGRAM_EXE_FILENAME`]: the signed release's `AmericasM-Setup.exe`.
pub const PROGRAM_EXE_SIG_FILENAME: &str = "AmericasM.exe.sig.json";
/// Record of the files Setup placed, in `<game folder>\data-mp\`.
pub const INSTALL_RECORD_FILENAME: &str = "americasm-files.txt";
/// The program's Installed apps entry, per user (no elevation).
pub const UNINSTALL_KEY: &str =
    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\AmericasM";
/// `1` leaves the registry alone: no `americasm://` protocol and no Installed apps entry. For
/// tests and sandboxed runs. `AMERICASM_SKIP_URL_PROTOCOL=1` (the older switch) also skips the
/// Installed apps entry, unless this is `0`.
pub const SKIP_REGISTRY_ENV: &str = "AMERICASM_SKIP_REGISTRY";
/// Project page shown in the Installed apps entry.
pub const PROJECT_URL: &str = "https://github.com/Vonsek/AmericasM";

/// Text every build of this program carries (the start of its command-line description), new
/// and old. A file that holds it is ours.
const OWN_EXE_MARKER: &[u8] = b"AmericasM verified client installer";
/// Largest program file read.
const MAX_EXE_BYTES: u64 = 256 * 1024 * 1024;
/// Largest launcher script read when checking whether it is ours.
const MAX_SCRIPT_BYTES: u64 = 64 * 1024;
/// The `multiplayer*.cmd` stubs were a few lines.
const MAX_STUB_BYTES: u64 = 1024;
/// Largest install record read, and most entries taken from it.
const MAX_RECORD_BYTES: u64 = 64 * 1024;
const MAX_RECORD_ENTRIES: usize = 256;

/// `true` when `exe` is named `AmericasM.exe` (any case): started under that name without
/// arguments, the program plays instead of opening Setup.
pub fn is_program_exe_name(exe: &Path) -> bool {
    exe.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(PROGRAM_EXE_FILENAME))
}

/// `true` when `bytes` is a build of this program (Setup or `AmericasM.exe`, any version).
pub fn is_own_program_bytes(bytes: &[u8]) -> bool {
    bytes
        .windows(OWN_EXE_MARKER.len())
        .any(|w| w == OWN_EXE_MARKER)
}

/// The game folder `exe` belongs to: its own folder, or the folder above a `bin\`, when that
/// looks like a game folder.
pub fn own_install_folder(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?;
    let in_bin = dir
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("bin"));
    let folder = match dir.parent() {
        Some(parent) if in_bin => parent,
        _ => dir,
    };
    crate::is_likely_host_runtime_dir(folder).then(|| folder.to_path_buf())
}

/// Result of [`ensure_program_exe_in_target`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProgramExe {
    pub path: PathBuf,
    /// `AmericasM.exe` was not there before: the folder moved to this layout just now.
    pub created: bool,
}

/// Makes `<game folder>\AmericasM.exe` this program, copying the running file there when it is
/// missing or differs. A newer signed release already there is kept.
pub fn ensure_program_exe_in_target(target_dir: &Path) -> Result<ProgramExe, InstallerError> {
    let current = std::env::current_exe()?;
    ensure_program_exe_from(target_dir, &current, env!("CARGO_PKG_VERSION"))
}

/// [`ensure_program_exe_in_target`] with the source program and its version passed in.
pub fn ensure_program_exe_from(
    target_dir: &Path,
    source_exe: &Path,
    source_version: &str,
) -> Result<ProgramExe, InstallerError> {
    validate_target_dir(target_dir)?;
    let dest = target_dir.join(PROGRAM_EXE_FILENAME);
    ensure_outside_sp_data(target_dir, &dest)?;
    let existed = dest.is_file();

    let same_file = match (fs::canonicalize(source_exe), fs::canonicalize(&dest)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if same_file {
        return Ok(ProgramExe {
            path: dest,
            created: false,
        });
    }

    let bytes = host::read_file_capped(source_exe, MAX_EXE_BYTES).ok_or_else(|| {
        InstallerError::Manifest(format!("could not read '{}'", source_exe.display()))
    })?;
    if !is_own_program_bytes(&bytes) {
        return Err(InstallerError::Manifest(format!(
            "'{}' is not AmericasM",
            source_exe.display()
        )));
    }
    let sidecar = target_dir.join(PROGRAM_EXE_SIG_FILENAME);
    if existed {
        if fs::read(&dest).is_ok_and(|existing| existing == bytes) {
            carry_signature(target_dir, &bytes, &sidecar);
            return Ok(ProgramExe {
                path: dest,
                created: false,
            });
        }
        // A program from before the fresh start (2.0.0 and older) is always replaced.
        let installed_newer = !crate::install_is_old_line(target_dir)
            && AsiReleaseSignature::load_json(&sidecar).is_ok_and(|sig| {
                compare_semver(&sig.version, source_version) == std::cmp::Ordering::Greater
                    // Back on the stable channel, a full release replaces an experimental build.
                    && !crate::updater::channel_wants_release(
                        crate::updater::read_update_channel(),
                        source_version,
                        &sig.version,
                    )
            });
        // On the stable channel an experimental Setup run from elsewhere keeps the stable
        // release that is installed.
        let keep_stable = crate::updater::read_update_channel()
            == crate::updater::UpdateChannel::Stable
            && crate::updater::is_channel_build_version(source_version)
            && AsiReleaseSignature::load_json(&sidecar)
                .is_ok_and(|sig| !crate::updater::is_channel_build_version(&sig.version));
        if installed_newer || keep_stable {
            return Ok(ProgramExe {
                path: dest,
                created: false,
            });
        }
        if atomic_write(&dest, &bytes).is_err() {
            // A running copy cannot be overwritten on Windows, but it can be renamed. The `.old`
            // file is removed on a later run (`cleanup_stale_old_files`).
            let old = target_dir.join(format!("{PROGRAM_EXE_FILENAME}.old"));
            ensure_outside_sp_data(target_dir, &old)?;
            let _ = fs::remove_file(&old);
            fs::rename(&dest, &old)?;
            atomic_write(&dest, &bytes)?;
        }
        // The signature described the replaced file.
        let _ = fs::remove_file(&sidecar);
    } else {
        atomic_write(&dest, &bytes)?;
    }
    carry_signature(target_dir, &bytes, &sidecar);
    Ok(ProgramExe {
        path: dest,
        created: !existed,
    })
}

/// A signed release copied in brings its signature along: earlier versions kept it beside
/// `AmericasM-Setup.exe`.
fn carry_signature(target_dir: &Path, bytes: &[u8], sidecar: &Path) {
    if sidecar.is_file() {
        return;
    }
    let hash = blake3::hash(bytes).to_hex().to_string();
    let old_sidecar = target_dir.join(SETUP_EXE_SIG_FILENAME);
    if let Ok(sig) = AsiReleaseSignature::load_json(&old_sidecar)
        && sig.blake3_hex.eq_ignore_ascii_case(&hash)
    {
        let _ = atomic_write(sidecar, sig.to_json().as_bytes());
    }
}

// -----------------------------------------------------------------------------
// Files of earlier versions
// -----------------------------------------------------------------------------

/// Reads a small regular file (not a link) as text; `None` when missing or larger than `cap`.
fn read_text_capped(path: &Path, cap: u64) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if is_symlink_or_reparse_point(&meta) || !meta.is_file() || meta.len() > cap {
        return None;
    }
    fs::read(path)
        .ok()
        .map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// `multiplayer.cmd` and its two siblings: `@echo off`, one PowerShell line that starts
/// `bin\launch-mp.ps1`, and `pause`. Anything else in the file means it is not ours.
fn is_launch_mp_stub(text: &str) -> bool {
    let mut starts_script = false;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let lower = line.to_ascii_lowercase();
        if lower == "@echo off" || lower == "pause" {
            continue;
        }
        if lower.starts_with("powershell") && lower.contains(r"bin\launch-mp.ps1") {
            starts_script = true;
            continue;
        }
        return false;
    }
    starts_script
}

/// The old multiplayer launch script switches the mod on and keeps saves in `data-mp\`.
fn is_own_launch_mp_script(text: &str) -> bool {
    text.contains("data-mp") && (text.contains("AMERICASM_MP") || text.contains("CTA_MP"))
}

/// `Play-AmericasM.cmd`, written by earlier versions of Setup.
fn is_own_play_cmd(text: &str) -> bool {
    text.trim_start()
        .to_ascii_lowercase()
        .starts_with("@echo off")
        && text.contains(SETUP_EXE_FILENAME)
}

/// `bin\launch-americasm.ps1`, written by earlier versions of Setup.
fn is_own_launcher_ps1(text: &str) -> bool {
    text.starts_with("# AmericasM Isolated Multiplayer Launcher")
}

fn remove_inside(target_dir: &Path, path: &Path) -> bool {
    ensure_outside_sp_data(target_dir, path).is_ok() && fs::remove_file(path).is_ok()
}

/// Start scripts of the old server tools, with the program each one starts from `bin\`.
const OLD_TOOL_SCRIPTS: [(&str, &str); 3] = [
    ("start-server.cmd", "larp-server.exe"),
    ("start-webpanel.cmd", "cta-webpanel.exe"),
    ("start-masterlist.cmd", "cta-masterlist.exe"),
];

/// The old server tools in `bin\`, each with text only that program carries.
const OLD_TOOL_PROGRAMS: [(&str, &str); 5] = [
    ("larp-server.exe", "apps\\larp-server\\src"),
    ("cta-webpanel.exe", "apps\\cta-webpanel\\src"),
    ("cta-masterlist.exe", "apps\\cta-masterlist\\src"),
    ("cta-diag.exe", "apps\\cta-diag\\src"),
    ("cta-sign.exe", "cta-sign keygen [--out <keyfile>]"),
];

/// A batch file that starts `bin\<program>` from its own folder.
fn starts_old_tool(text: &str, program: &str) -> bool {
    text.starts_with("@echo off") && text.contains(&format!("\"%~dp0bin\\{program}\""))
}

/// Removes files that earlier versions placed in the game folder and that nothing uses any
/// more, each only when its content shows it is ours:
/// - `multiplayer.cmd`, `multiplayer-series-s.cmd`, `multiplayer-probe.cmd`: short stubs that
///   start `bin\launch-mp.ps1`;
/// - `bin\launch-mp.ps1`: the old multiplayer launch script;
/// - `Play-AmericasM.cmd` and `bin\launch-americasm.ps1`: script launchers, replaced by
///   `AmericasM.exe`;
/// - `Play AmericasM.lnk` inside the game folder (`AmericasM.exe` sits there now);
/// - the server tools of the releases from before the rename to AmericasM: `start-server.cmd`,
///   `start-webpanel.cmd` and `start-masterlist.cmd` when they start one of those programs, and
///   `bin\larp-server.exe`, `bin\cta-webpanel.exe`, `bin\cta-masterlist.exe`,
///   `bin\cta-diag.exe` and `bin\cta-sign.exe` when the program carries its own source path or
///   usage text;
/// - `AmericasM-Setup.exe` and its signature, in the game folder and in `bin\`, once
///   `AmericasM.exe` is in place. A copy that is running is renamed to `.old` and removed on a
///   later run.
///
/// Returns the paths removed or renamed.
pub fn remove_legacy_files(target_dir: &Path) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    let bin = target_dir.join("bin");

    for name in [
        "multiplayer.cmd",
        "multiplayer-series-s.cmd",
        "multiplayer-probe.cmd",
    ] {
        let path = target_dir.join(name);
        if read_text_capped(&path, MAX_STUB_BYTES).is_some_and(|t| is_launch_mp_stub(&t))
            && remove_inside(target_dir, &path)
        {
            removed.push(path);
        }
    }
    let checks: [(PathBuf, fn(&str) -> bool); 3] = [
        (bin.join("launch-mp.ps1"), is_own_launch_mp_script),
        (target_dir.join(LAUNCHER_CMD_FILENAME), is_own_play_cmd),
        (
            bin.join(crate::locator::LAUNCHER_PS1_FILENAME),
            is_own_launcher_ps1,
        ),
    ];
    for (path, is_ours) in checks {
        if read_text_capped(&path, MAX_SCRIPT_BYTES).is_some_and(|t| is_ours(&t))
            && remove_inside(target_dir, &path)
        {
            removed.push(path);
        }
    }

    for (script, program) in OLD_TOOL_SCRIPTS {
        let path = target_dir.join(script);
        if read_text_capped(&path, MAX_SCRIPT_BYTES).is_some_and(|t| starts_old_tool(&t, program))
            && remove_inside(target_dir, &path)
        {
            removed.push(path);
        }
    }
    for (program, marker) in OLD_TOOL_PROGRAMS {
        let path = bin.join(program);
        if host::read_file_capped(&path, MAX_EXE_BYTES)
            .is_some_and(|b| b.windows(marker.len()).any(|w| w == marker.as_bytes()))
            && remove_inside(target_dir, &path)
        {
            removed.push(path);
        }
    }

    let folder_link = target_dir.join(PLAY_SHORTCUT_FILENAME);
    if shortcut_belongs_to(&folder_link, target_dir) && remove_inside(target_dir, &folder_link) {
        removed.push(folder_link);
    }

    let old_copies = [target_dir.to_path_buf(), bin]
        .iter()
        .any(|d| d.join(SETUP_EXE_FILENAME).exists() || d.join(SETUP_EXE_SIG_FILENAME).exists());
    if old_copies
        && host::read_file_capped(&target_dir.join(PROGRAM_EXE_FILENAME), MAX_EXE_BYTES)
            .is_some_and(|b| is_own_program_bytes(&b))
    {
        removed.extend(retire_old_setup_copies(target_dir));
    }
    removed
}

/// Removes `AmericasM-Setup.exe` (and its signature) from the game folder and from `bin\` when
/// the file is ours. A running copy is renamed to `.old` instead.
fn retire_old_setup_copies(target_dir: &Path) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    for dir in [target_dir.to_path_buf(), target_dir.join("bin")] {
        let exe = dir.join(SETUP_EXE_FILENAME);
        let ours =
            host::read_file_capped(&exe, MAX_EXE_BYTES).is_some_and(|b| is_own_program_bytes(&b));
        if ours && ensure_outside_sp_data(target_dir, &exe).is_ok() {
            if fs::remove_file(&exe).is_ok() {
                removed.push(exe.clone());
            } else {
                let old = dir.join(format!("{SETUP_EXE_FILENAME}.old"));
                let _ = fs::remove_file(&old);
                if fs::rename(&exe, &old).is_ok() {
                    removed.push(exe.clone());
                }
            }
        }
        let sig = dir.join(SETUP_EXE_SIG_FILENAME);
        if !exe.exists()
            && AsiReleaseSignature::load_json(&sig).is_ok_and(|s| s.filename == SETUP_EXE_FILENAME)
            && remove_inside(target_dir, &sig)
        {
            removed.push(sig);
        }
    }
    removed
}

// -----------------------------------------------------------------------------
// Record of installed files
// -----------------------------------------------------------------------------

fn record_file(target_dir: &Path) -> PathBuf {
    target_dir
        .join(DATA_MP_SUBDIR)
        .join(INSTALL_RECORD_FILENAME)
}

/// Path of a game-folder file as the record writes it: relative, `/` between folders.
fn record_name(rel: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(p) => parts.push(p.to_str()?.to_owned()),
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// The files of an install the record lists, as [`record_name`]s: the mod and its signatures,
/// the signature profile, the marker and version files, `AmericasM.exe`, copies of the mod for
/// the detected host inside the game folder, and our pass-through library.
fn installed_file_names(target_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = vec![
        format!("{MODS_SUBDIR}/{ASI_FILENAME}"),
        format!("{MODS_SUBDIR}/{ASI_SIDECAR_FILENAME}"),
        format!("{MODS_SUBDIR}/{SIGNATURES_FILENAME}"),
        format!("{MODS_SUBDIR}/{SIGNATURES_TOML_FILENAME}"),
        SIGNATURES_TOML_FILENAME.to_owned(),
        SIGNATURES_TOML_SIG_FILENAME.to_owned(),
        ENABLED_MARKER_FILENAME.to_owned(),
        VERSION_FILENAME.to_owned(),
        crate::RELEASE_LINE_FILENAME.to_owned(),
        PROGRAM_EXE_FILENAME.to_owned(),
        PROGRAM_EXE_SIG_FILENAME.to_owned(),
    ];
    let local_appdata = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    if let Some(profile) = host::detect_host_in(target_dir, local_appdata.as_deref()) {
        for (dir, name) in profile.extra_mod_locations(target_dir, local_appdata.as_deref()) {
            for file in [dir.join(&name), dir.join(SIGNATURES_FILENAME)] {
                if let Some(n) = file.strip_prefix(target_dir).ok().and_then(record_name) {
                    names.push(n);
                }
            }
        }
    }
    for dir in ["bin", ""] {
        for name in host::PROXY_FILE_NAMES {
            let rel = if dir.is_empty() {
                name.to_owned()
            } else {
                format!("{dir}/{name}")
            };
            if host::read_file_capped(&target_dir.join(&rel), host::MAX_PROXY_SCAN_BYTES)
                .is_some_and(|b| host::is_own_proxy(&b))
            {
                names.push(rel);
            }
        }
    }
    let mut unique: Vec<String> = Vec::new();
    for n in names {
        if !unique.iter().any(|u| u.eq_ignore_ascii_case(&n)) {
            unique.push(n);
        }
    }
    unique
}

/// The game-folder file a record entry names, when the record may remove it: a regular file
/// (not a link) outside `data\` and `data-mp\`, named like our files (`americasm*`, the
/// multiplayer marker, or our pass-through library).
fn recorded_path(target_dir: &Path, name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.len() > 260 || name.contains(['\\', ':']) {
        return None;
    }
    let parts: Vec<&str> = name.split('/').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == "." || *p == "..")
    {
        return None;
    }
    let first = parts.first()?;
    if first.eq_ignore_ascii_case(SP_DATA_SUBDIR) || first.eq_ignore_ascii_case(DATA_MP_SUBDIR) {
        return None;
    }
    let mut path = target_dir.to_path_buf();
    for p in &parts {
        path.push(p);
    }
    if !path
        .strip_prefix(target_dir)
        .ok()?
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
    {
        return None;
    }
    let file_name = parts.last()?.to_ascii_lowercase();
    let proxy = host::PROXY_FILE_NAMES
        .iter()
        .any(|p| p.eq_ignore_ascii_case(&file_name));
    if !(file_name.starts_with("americasm") || file_name == ENABLED_MARKER_FILENAME || proxy) {
        return None;
    }
    ensure_outside_sp_data(target_dir, &path).ok()?;
    let meta = fs::symlink_metadata(&path).ok()?;
    if is_symlink_or_reparse_point(&meta) || !meta.is_file() {
        return None;
    }
    if proxy
        && !host::read_file_capped(&path, host::MAX_PROXY_SCAN_BYTES)
            .is_some_and(|b| host::is_own_proxy(&b))
    {
        return None;
    }
    Some(path)
}

fn hash_file(path: &Path) -> Option<String> {
    host::read_file_capped(path, MAX_EXE_BYTES).map(|b| blake3::hash(&b).to_hex().to_string())
}

/// Reads the record: `(BLAKE3 hex, name)` pairs. Missing or unreadable answers empty.
fn read_install_record(target_dir: &Path) -> Vec<(String, String)> {
    let Some(text) = read_text_capped(&record_file(target_dir), MAX_RECORD_BYTES) else {
        return Vec::new();
    };
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let (hash, name) = l.split_once(' ')?;
            let ok = hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit());
            ok.then(|| (hash.to_ascii_lowercase(), name.trim().to_owned()))
        })
        .take(MAX_RECORD_ENTRIES)
        .collect()
}

fn write_install_record(target_dir: &Path, entries: &[(String, String)]) -> io::Result<()> {
    let path = record_file(target_dir);
    ensure_outside_sp_data(target_dir, &path).map_err(io::Error::other)?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut text = String::from(
        "# AmericasM: files Setup placed in this game folder (BLAKE3, path).\r\n\
         # A later version removes the ones it no longer ships, while they are unchanged.\r\n",
    );
    for (hash, name) in entries {
        text.push_str(hash);
        text.push(' ');
        text.push_str(name);
        text.push_str("\r\n");
    }
    atomic_write(&path, text.as_bytes())
}

/// Writes the record of the files this install placed, and removes the files the previous
/// record listed that this version no longer places, when they are unchanged. Returns the
/// paths removed.
pub fn update_install_record(target_dir: &Path) -> io::Result<Vec<PathBuf>> {
    let current: Vec<(String, String)> = installed_file_names(target_dir)
        .into_iter()
        .filter_map(|name| {
            let path = recorded_path(target_dir, &name)?;
            Some((hash_file(&path)?, name))
        })
        .collect();
    let mut removed = Vec::new();
    for (hash, name) in read_install_record(target_dir) {
        if current.iter().any(|(_, n)| n.eq_ignore_ascii_case(&name)) {
            continue;
        }
        if let Some(path) = recorded_path(target_dir, &name)
            && hash_file(&path).is_some_and(|h| h == hash)
            && fs::remove_file(&path).is_ok()
        {
            removed.push(path);
        }
    }
    write_install_record(target_dir, &current)?;
    Ok(removed)
}

/// The record's `(BLAKE3 hex, name)` entries, for uninstall's ownership checks.
pub(crate) fn recorded_hashes(target_dir: &Path) -> Vec<(String, String)> {
    read_install_record(target_dir)
}

/// What [`remove_recorded_files_report`] and [`remove_program_files_report`] did.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProgramRemoval {
    pub removed: Vec<PathBuf>,
    /// Recorded files that changed since Setup placed them: kept.
    pub kept_modified: Vec<PathBuf>,
    /// Files of ours that could not be removed.
    pub failed: Vec<PathBuf>,
    /// The running `AmericasM.exe`, removed after this program exits.
    pub pending_after_exit: Vec<PathBuf>,
}

/// Uninstall: removes every file the record lists that is unchanged, then the record. Returns
/// the paths removed; a file that cannot be removed (the running program) is left.
pub fn remove_recorded_files(target_dir: &Path) -> Vec<PathBuf> {
    remove_recorded_files_report(target_dir).removed
}

/// [`remove_recorded_files`] with what was kept and what failed. Changed files are kept. When a
/// removal fails, the record is rewritten with just those entries (for a later uninstall)
/// instead of being removed.
pub fn remove_recorded_files_report(target_dir: &Path) -> ProgramRemoval {
    let mut out = ProgramRemoval::default();
    let mut unresolved: Vec<(String, String)> = Vec::new();
    for (hash, name) in read_install_record(target_dir) {
        let Some(path) = recorded_path(target_dir, &name) else {
            continue;
        };
        match hash_file(&path) {
            Some(h) if h == hash => {}
            Some(_) => {
                out.kept_modified.push(path);
                continue;
            }
            None => {
                // Cannot be read (held open by the game): cannot be removed now either.
                out.failed.push(path);
                unresolved.push((hash, name));
                continue;
            }
        }
        match fs::remove_file(&path) {
            Ok(()) => out.removed.push(path),
            Err(_) => {
                out.failed.push(path);
                unresolved.push((hash, name));
            }
        }
    }
    let record = record_file(target_dir);
    if ensure_outside_sp_data(target_dir, &record).is_ok() {
        if unresolved.is_empty() {
            let _ = fs::remove_file(record);
        } else if write_install_record(target_dir, &unresolved).is_err() {
            // The old record (a superset) stays in place.
        }
    }
    out
}

// -----------------------------------------------------------------------------
// Install, update and uninstall steps
// -----------------------------------------------------------------------------

/// What [`tidy_install`] did.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TidyReport {
    /// `<game folder>\AmericasM.exe`, when it is in place.
    pub program_exe: Option<PathBuf>,
    /// `AmericasM.exe` was put there just now: shortcuts, the protocol and the Installed apps
    /// entry should move to it.
    pub program_exe_created: bool,
    /// Files of earlier versions removed.
    pub removed: Vec<PathBuf>,
}

/// Brings a game folder to the current layout: `AmericasM.exe` is this program, files of
/// earlier versions are gone, and (with `record`) the record of installed files is current.
/// Run after an install, update or repair, and when a new version first starts (an older
/// updater may have installed it).
pub fn tidy_install(target_dir: &Path, record: bool) -> TidyReport {
    let _ = cleanup_stale_old_files(target_dir);
    let program = ensure_program_exe_in_target(target_dir).ok();
    let mut removed = remove_legacy_files(target_dir);
    let created = program.as_ref().is_some_and(|p| p.created);
    if (record || created)
        && let Ok(more) = update_install_record(target_dir)
    {
        removed.extend(more);
    }
    TidyReport {
        program_exe: program.map(|p| p.path),
        program_exe_created: created,
        removed,
    }
}

/// Removes the program's own files on uninstall: files of earlier versions, the recorded files,
/// and `AmericasM.exe` with its signature. Returns the paths that are still in use and must be
/// removed once this program has exited (see [`remove_after_exit`]).
pub fn remove_program_files(target_dir: &Path) -> Vec<PathBuf> {
    remove_program_files_report(target_dir).pending_after_exit
}

/// [`remove_program_files`] with what was removed, kept (changed) and what failed.
pub fn remove_program_files_report(target_dir: &Path) -> ProgramRemoval {
    let mut out = ProgramRemoval::default();
    out.removed.extend(remove_legacy_files(target_dir));
    out.removed.extend(retire_old_setup_copies(target_dir));
    let recorded = remove_recorded_files_report(target_dir);
    out.removed.extend(recorded.removed);
    out.kept_modified.extend(recorded.kept_modified);
    out.failed.extend(recorded.failed);
    let exe = target_dir.join(PROGRAM_EXE_FILENAME);
    let ours =
        host::read_file_capped(&exe, MAX_EXE_BYTES).is_some_and(|b| is_own_program_bytes(&b));
    if ours && ensure_outside_sp_data(target_dir, &exe).is_ok() {
        match fs::remove_file(&exe) {
            Ok(()) => out.removed.push(exe.clone()),
            Err(_) => out.pending_after_exit.push(exe.clone()),
        }
    }
    // The running program is removed after exit: not a failure.
    out.failed.retain(|p| p != &exe);
    let sig = target_dir.join(PROGRAM_EXE_SIG_FILENAME);
    if AsiReleaseSignature::load_json(&sig).is_ok() && remove_inside(target_dir, &sig) {
        out.removed.push(sig);
    }
    // The launcher's log of the game output; `logs\` itself goes only when nothing else is in it
    // (the game keeps its own logs there).
    let logs = target_dir.join("logs");
    let _ = remove_inside(target_dir, &logs.join(crate::PLAY_LOG_FILENAME));
    let _ = fs::remove_dir(&logs);
    out
}

// -----------------------------------------------------------------------------
// Installed apps entry and protocol (HKCU, no elevation)
// -----------------------------------------------------------------------------

/// A registry value of the Installed apps entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RegValue {
    Text(String),
    Number(u32),
}

/// `true` when the Installed apps entry must be left alone (see [`SKIP_REGISTRY_ENV`]).
pub fn apps_entry_skipped() -> bool {
    match std::env::var(SKIP_REGISTRY_ENV).as_deref() {
        Ok("1") => true,
        Ok("0") => false,
        _ => crate::url_protocol_registration_skipped(),
    }
}

/// `true` when the `americasm://` protocol must be left alone.
pub fn protocol_skipped() -> bool {
    crate::url_protocol_registration_skipped()
        || std::env::var(SKIP_REGISTRY_ENV).as_deref() == Ok("1")
}

/// The folder as written into the entry, without a trailing separator (`K:` for a drive root).
fn folder_text(target_dir: &Path) -> Result<String, String> {
    let raw = target_dir.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('"') || trimmed.chars().any(char::is_control) {
        return Err(
            "the game folder path is empty or has characters a command line cannot hold".to_owned(),
        );
    }
    Ok(trimmed.trim_end_matches(['\\', '/']).to_owned())
}

/// Values of the Installed apps entry for the program in `target_dir`, in the order written.
/// `install_date` is `YYYYMMDD`.
pub fn build_apps_entry(
    target_dir: &Path,
    version: &str,
    size_kb: u32,
    install_date: &str,
) -> Result<Vec<(&'static str, RegValue)>, String> {
    let folder = folder_text(target_dir)?;
    let exe = format!(r"{folder}\{PROGRAM_EXE_FILENAME}");
    let (location, target_arg) = if folder.ends_with(':') {
        (format!(r"{folder}\"), format!(r"{folder}\."))
    } else {
        (folder.clone(), folder.clone())
    };
    let version = version.trim();
    if version.is_empty() || version.chars().any(char::is_control) {
        return Err("version is empty".to_owned());
    }
    let text = |s: String| RegValue::Text(s);
    Ok(vec![
        ("DisplayName", text("AmericasM".to_owned())),
        ("DisplayVersion", text(version.to_owned())),
        ("Publisher", text("AmericasM".to_owned())),
        ("DisplayIcon", text(format!("{exe},0"))),
        ("InstallLocation", text(location)),
        (
            "UninstallString",
            text(format!("\"{exe}\" uninstall --target \"{target_arg}\"")),
        ),
        ("ModifyPath", text(format!("\"{exe}\" --setup"))),
        ("NoRepair", RegValue::Number(1)),
        ("EstimatedSize", RegValue::Number(size_kb)),
        ("InstallDate", text(install_date.to_owned())),
        ("URLInfoAbout", text(PROJECT_URL.to_owned())),
    ])
}

/// Size of the installed files, in KB, for the Installed apps entry.
fn installed_size_kb(target_dir: &Path) -> u32 {
    let bytes: u64 = installed_file_names(target_dir)
        .iter()
        .filter_map(|n| fs::metadata(target_dir.join(n)).ok())
        .filter(fs::Metadata::is_file)
        .map(|m| m.len())
        .sum();
    u32::try_from(bytes.div_ceil(1024)).unwrap_or(u32::MAX)
}

/// Today's date as `YYYYMMDD` (UTC).
fn today_yyyymmdd() -> String {
    let days = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(0);
    let (y, m, d) = civil_from_days(days as i64);
    format!("{y:04}{m:02}{d:02}")
}

/// Days since 1970-01-01 to a calendar date (proleptic Gregorian).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// Reads a text value from a `.reg` export (`reg export`, UTF-16 decoded). `name` `None` reads
/// the default value.
fn parse_reg_export_value(text: &str, name: Option<&str>) -> Option<String> {
    let prefix = match name {
        Some(n) => format!("\"{n}\"=\""),
        None => "@=\"".to_owned(),
    };
    let line = text
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .find(|l| l.starts_with(&prefix))?;
    let inner = line[prefix.len()..].strip_suffix('"')?;
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            out.push(chars.next()?);
        } else {
            out.push(c);
        }
    }
    Some(out)
}

/// `true` when `text` names the same folder as `dir` (case and trailing separators ignored).
fn same_folder_text(text: &str, dir: &Path) -> bool {
    let a = text.trim().trim_end_matches(['\\', '/']);
    let b = dir.to_string_lossy();
    let b = b.trim().trim_end_matches(['\\', '/']);
    !a.is_empty() && a.eq_ignore_ascii_case(b)
}

/// Whether `target_dir` is the install the player chose (the saved install folder), so it may
/// own the `americasm://` links. An update of another AmericasM folder must not take them
/// over. With no saved folder, or one that no longer holds AmericasM, any install may.
fn is_chosen_install(target_dir: &Path, chosen: Option<&Path>) -> bool {
    match chosen {
        Some(dir) if dir.join(PROGRAM_EXE_FILENAME).is_file() => {
            same_folder_text(&dir.to_string_lossy(), target_dir)
        }
        _ => true,
    }
}

/// The program a protocol command line starts: the text between its first pair of quotes.
fn command_program(command: &str) -> Option<&str> {
    let rest = command.trim_start().strip_prefix('"')?;
    rest.split_once('"').map(|(exe, _)| exe)
}

#[cfg(windows)]
mod reg {
    use std::io;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    pub(super) fn run(args: &[&str]) -> io::Result<bool> {
        Ok(Command::new("reg.exe")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()?
            .success())
    }

    /// Reads one text value of `key` through `reg export`, which writes UTF-16 and so keeps
    /// every character of a path (`reg query` prints in the console code page).
    pub(super) fn read_text(key: &str, name: Option<&str>) -> Option<String> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let file =
            std::env::temp_dir().join(format!("americasm-reg-{}-{nanos}.reg", std::process::id()));
        let file_text = file.to_string_lossy().into_owned();
        let ok = run(&["export", key, &file_text, "/y"]).unwrap_or(false);
        let bytes = std::fs::read(&file).ok();
        let _ = std::fs::remove_file(&file);
        if !ok {
            return None;
        }
        let bytes = bytes?;
        let body = bytes.strip_prefix(&[0xFF, 0xFE]).unwrap_or(&bytes);
        let units: Vec<u16> = body
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        super::parse_reg_export_value(&String::from_utf16_lossy(&units), name)
    }
}

/// Writes the Installed apps entry for the program in `target_dir`. Returns `false` when
/// skipped (see [`SKIP_REGISTRY_ENV`]). One entry exists per user: the folder installed last
/// owns it.
#[cfg(windows)]
pub fn register_apps_entry(target_dir: &Path, version: &str) -> io::Result<bool> {
    let values = build_apps_entry(
        target_dir,
        version,
        installed_size_kb(target_dir),
        &today_yyyymmdd(),
    )
    .map_err(|msg| io::Error::new(io::ErrorKind::InvalidInput, msg))?;
    if apps_entry_skipped() {
        return Ok(false);
    }
    for (name, value) in &values {
        let (kind, data) = match value {
            RegValue::Text(s) => ("REG_SZ", s.clone()),
            RegValue::Number(n) => ("REG_DWORD", n.to_string()),
        };
        let args = [
            "add",
            UNINSTALL_KEY,
            "/v",
            name,
            "/t",
            kind,
            "/d",
            &data,
            "/f",
        ];
        if !reg::run(&args)? {
            return Err(io::Error::other(format!(
                "reg.exe could not write {name} under {UNINSTALL_KEY}"
            )));
        }
    }
    Ok(true)
}

/// Non-Windows stub: checks the values and writes nothing.
#[cfg(not(windows))]
pub fn register_apps_entry(target_dir: &Path, version: &str) -> io::Result<bool> {
    build_apps_entry(target_dir, version, 0, &today_yyyymmdd())
        .map(|_| false)
        .map_err(|msg| io::Error::new(io::ErrorKind::InvalidInput, msg))
}

/// Uninstall: removes the Installed apps entry when it belongs to `target_dir`, and the
/// `americasm://` protocol when it starts the program in `target_dir`. Entries of another game
/// folder stay. Returns `(entry removed, protocol removed)`.
#[cfg(windows)]
pub fn remove_registry_entries(target_dir: &Path) -> (bool, bool) {
    let entry = !apps_entry_skipped()
        && reg::read_text(UNINSTALL_KEY, Some("InstallLocation"))
            .is_some_and(|loc| same_folder_text(&loc, target_dir))
        && reg::run(&["delete", UNINSTALL_KEY, "/f"]).unwrap_or(false);
    let protocol_key = crate::HKCU_PROTOCOL_KEY;
    let protocol = !protocol_skipped()
        && reg::read_text(&format!(r"{protocol_key}\shell\open\command"), None)
            .as_deref()
            .and_then(command_program)
            .and_then(|exe| Path::new(exe).parent().map(Path::to_path_buf))
            .is_some_and(|dir| same_folder_text(&dir.to_string_lossy(), target_dir))
        && reg::run(&["delete", protocol_key, "/f"]).unwrap_or(false);
    (entry, protocol)
}

/// Non-Windows stub.
#[cfg(not(windows))]
pub fn remove_registry_entries(_target_dir: &Path) -> (bool, bool) {
    (false, false)
}

/// Registers what Windows shows for the program in `target_dir`: the `americasm://` protocol
/// and the Installed apps entry. Each is skipped per [`SKIP_REGISTRY_ENV`]. Best effort.
pub fn register_program(target_dir: &Path, program_exe: &Path) {
    let chosen = crate::default_saved_path_file()
        .and_then(|f| crate::load_saved_install_path(&f));
    if !protocol_skipped() && is_chosen_install(target_dir, chosen.as_deref()) {
        let _ = crate::register_americasm_url_protocol_hkcu(program_exe);
    }
    let _ = register_apps_entry(target_dir, &crate::read_installed_version(target_dir));
}

/// Removes `paths` once this process has exited: the program cannot delete its own file while
/// it runs. A hidden PowerShell waits for this process, then deletes them. Best effort.
#[cfg(windows)]
pub fn remove_after_exit(paths: &[PathBuf]) -> io::Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    if paths.is_empty() {
        return Ok(());
    }
    let mut quoted = Vec::new();
    for p in paths {
        let text = p.to_string_lossy();
        if text.contains('"') || text.chars().any(char::is_control) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path cannot be passed on a command line",
            ));
        }
        quoted.push(format!("'{}'", text.replace('\'', "''")));
    }
    let script = format!(
        "Wait-Process -Id {} -ErrorAction SilentlyContinue; Start-Sleep -Milliseconds 500; \
         Remove-Item -LiteralPath {} -Force -ErrorAction SilentlyContinue",
        std::process::id(),
        quoted.join(",")
    );
    Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    Ok(())
}

/// Non-Windows stub: a running program file can be removed there.
#[cfg(not(windows))]
pub fn remove_after_exit(paths: &[PathBuf]) -> io::Result<()> {
    for p in paths {
        let _ = fs::remove_file(p);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_the_chosen_install_takes_the_join_links() {
        let root = std::env::temp_dir().join(format!("am-chosen-{}", std::process::id()));
        let chosen = root.join("Vodka");
        let other = root.join("Larp Game");
        fs::create_dir_all(&chosen).unwrap();
        fs::create_dir_all(&other).unwrap();
        fs::write(chosen.join(PROGRAM_EXE_FILENAME), b"x").unwrap();
        assert!(is_chosen_install(&chosen, Some(&chosen)));
        assert!(!is_chosen_install(&other, Some(&chosen)));
        assert!(is_chosen_install(&other, None));
        // A saved folder that no longer holds AmericasM does not block another install.
        fs::remove_file(chosen.join(PROGRAM_EXE_FILENAME)).unwrap();
        assert!(is_chosen_install(&other, Some(&chosen)));
        let _ = fs::remove_dir_all(&root);
    }

    use super::*;

    #[test]
    fn launch_mp_stubs_are_recognised_and_nothing_else() {
        assert!(is_launch_mp_stub(
            "@echo off\r\npowershell -NoProfile -ExecutionPolicy Bypass -File \"%~dp0bin\\launch-mp.ps1\" %*\r\npause\r\n"
        ));
        assert!(is_launch_mp_stub(
            "@echo off\npowershell -NoProfile -File \"%~dp0bin\\launch-mp.ps1\" -Probe %*\n"
        ));
        // larp's own launchers call launch.ps1, and anything extra means a changed file.
        assert!(!is_launch_mp_stub(
            "@echo off\r\npowershell -NoProfile -File \"%~dp0bin\\launch.ps1\" %*\r\npause\r\n"
        ));
        assert!(!is_launch_mp_stub(
            "@echo off\r\nset X=1\r\npowershell -File \"%~dp0bin\\launch-mp.ps1\"\r\n"
        ));
        assert!(!is_launch_mp_stub("@echo off\r\npause\r\n"));
    }

    #[test]
    fn reg_export_values_are_unescaped() {
        let text = "Windows Registry Editor Version 5.00\r\n\r\n[HKEY_CURRENT_USER\\Software\\Classes\\americasm\\shell\\open\\command]\r\n@=\"\\\"K:\\\\Larp Game\\\\AmericasM.exe\\\" --connect-uri \\\"%1\\\"\"\r\n\"InstallLocation\"=\"K:\\\\Larp Game\"\r\n";
        let cmd = parse_reg_export_value(text, None).unwrap();
        assert_eq!(cmd, r#""K:\Larp Game\AmericasM.exe" --connect-uri "%1""#);
        assert_eq!(command_program(&cmd), Some(r"K:\Larp Game\AmericasM.exe"));
        assert_eq!(
            parse_reg_export_value(text, Some("InstallLocation")).as_deref(),
            Some(r"K:\Larp Game")
        );
        assert_eq!(parse_reg_export_value(text, Some("Missing")), None);
        assert!(same_folder_text(
            r"k:\larp game\",
            Path::new(r"K:\Larp Game")
        ));
        assert!(!same_folder_text(
            r"K:\Larp Game 2",
            Path::new(r"K:\Larp Game")
        ));
    }

    #[test]
    fn calendar_dates_from_days() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
        assert_eq!(civil_from_days(20_797), (2026, 12, 10));
        assert_eq!(today_yyyymmdd().len(), 8);
    }

    #[test]
    fn record_never_names_data_or_foreign_files() {
        let dir = std::env::temp_dir().join(format!("americasm-record-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("data")).unwrap();
        fs::create_dir_all(dir.join("bin")).unwrap();
        for f in [
            "data/americasm.asi",
            "options.ini",
            "bin/larp.exe",
            "americasm_old.txt",
        ] {
            fs::write(dir.join(f), b"x").unwrap();
        }
        assert!(recorded_path(&dir, "data/americasm.asi").is_none());
        assert!(recorded_path(&dir, "options.ini").is_none());
        assert!(recorded_path(&dir, "bin/larp.exe").is_none());
        assert!(recorded_path(&dir, "../americasm_old.txt").is_none());
        assert!(recorded_path(&dir, r"C:\americasm_old.txt").is_none());
        assert!(recorded_path(&dir, "americasm_old.txt").is_some());
        let _ = fs::remove_dir_all(&dir);
    }
}
