//! Ironclad Singleplayer Isolation Path Guard for `americasm.asi`.
//!
//! Every filesystem write performed by the multiplayer client (`known_servers.json`,
//! `keybinds.json`, `netdumps/`, `stream-cache/`, `resource-cache/`, `americasm-diag-*.txt`,
//! `identity.key`, `americasm_asi.log`, `americasm.log`, `asi-crash.log`) MUST pass through
//! [`guard_mp_write_path`] before creating directories or opening files for writing.
//!
//! Refuses any path that (after normalizing `..`, `.`, mixed `/` & `\`, and Windows
//! case-insensitivity):
//! - Targets a Singleplayer `\data\` directory segment (while allowing `\data-mp\`,
//!   `\americasm-data\`, `%LOCALAPPDATA%`, etc.)
//! - Targets `<game_dir>` containing `game_scarlett_master.exe` (or any subdirectory thereof)
//! - Targets Singleplayer `options.ini` or `controls.ini`

use std::io;
use std::path::{Component, Path, PathBuf};

/// Protected game executable filename whose containing directory is strictly read-only.
pub const PROTECTED_GAME_EXE: &str = "game_scarlett_master.exe";

/// Protected Singleplayer configuration filenames that MP must never overwrite.
const PROTECTED_SP_FILENAMES: &[&str] = &["options.ini", "controls.ini", PROTECTED_GAME_EXE];

/// Lexically normalizes `path` (handling mixed `/` and `\`, redundant `.`, and `..`
/// traversals) without requiring the target path to exist on disk.
pub fn normalize_lexical_path(path: &Path) -> Result<PathBuf, String> {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("refused empty MP write path".to_owned());
    }
    if trimmed.contains('\0') {
        return Err("refused MP write path containing NUL byte".to_owned());
    }

    // Strip Windows extended-length prefixes (`\\?\` / `\\.\`) for uniform inspection,
    // and convert all forward slashes to backslashes on Windows (or `/` elsewhere) so
    // `Path::components()` splits mixed-separator paths cleanly on every OS.
    let stripped = trimmed
        .strip_prefix(r"\\?\")
        .or_else(|| trimmed.strip_prefix(r"\\.\"))
        .or_else(|| trimmed.strip_prefix("//?/"))
        .or_else(|| trimmed.strip_prefix("//./"))
        .unwrap_or(trimmed);

    let sep_normalized: String = if cfg!(windows) {
        stripped.replace('/', "\\")
    } else {
        stripped.replace('\\', "/")
    };

    let mut has_root = false;
    let mut prefix: Option<std::ffi::OsString> = None;
    let mut stack: Vec<std::ffi::OsString> = Vec::new();
    let mut leading_parents: usize = 0;

    for comp in Path::new(&sep_normalized).components() {
        match comp {
            Component::Prefix(p) => {
                prefix = Some(p.as_os_str().to_os_string());
            }
            Component::RootDir => {
                has_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if let Some(_popped) = stack.pop() {
                    // Resolved `a/..` lexically.
                } else if !has_root && prefix.is_none() {
                    leading_parents += 1;
                }
            }
            Component::Normal(seg) => {
                stack.push(seg.to_os_string());
            }
        }
    }

    let mut out = PathBuf::new();
    if let Some(p) = prefix {
        out.push(p);
    }
    if has_root {
        out.push(std::path::MAIN_SEPARATOR.to_string());
    }
    for _ in 0..leading_parents {
        out.push("..");
    }
    for seg in stack {
        out.push(seg);
    }

    if out.as_os_str().is_empty() {
        return Err(format!(
            "refused degenerate MP write path '{}'",
            path.display()
        ));
    }
    Ok(out)
}

/// Strips Windows-ignored trailing dots and spaces from a single path segment
/// (e.g. `"data."` -> `"data"`, `"options.ini "` -> `"options.ini"`).
fn win_canonical_segment(seg: &str) -> &str {
    seg.trim_end_matches(['.', ' '])
}

/// Resolves the deepest existing ancestor of `normalized` via `fs::canonicalize` so NTFS
/// junctions and symlinks pointing into Singleplayer `data\` or `<game_dir>` cannot bypass
/// lexical path validation.
fn resolve_existing_junction_target(normalized: &Path) -> Result<Option<PathBuf>, String> {
    let mut suffix_parts: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = normalized;
    loop {
        if std::fs::symlink_metadata(cur).is_ok() {
            // Exists but cannot be resolved (dangling symlink / junction): fail closed.
            let canon = std::fs::canonicalize(cur).map_err(|e| {
                format!(
                    "SP isolation violation: cannot resolve existing path '{}' ({e}); refusing",
                    cur.display()
                )
            })?;
            let mut resolved = canon;
            for part in suffix_parts.into_iter().rev() {
                resolved.push(part);
            }
            return Ok(normalize_lexical_path(&resolved).ok());
        }
        let Some(name) = cur.file_name() else {
            return Ok(None);
        };
        suffix_parts.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            return Ok(None);
        };
        cur = parent;
        if cur.as_os_str().is_empty() {
            return Ok(None);
        }
    }
}

fn validate_normalized_mp_path(normalized: &Path) -> Result<(), String> {
    // Collect normal path segments along with the prefix path before each segment.
    let mut normal_segments: Vec<(PathBuf, String)> = Vec::new();
    let mut prefix_so_far = PathBuf::new();
    for comp in normalized.components() {
        match comp {
            Component::Normal(seg) => {
                let seg_str = seg.to_string_lossy();
                // NTFS alternate data stream (`name:stream`): never a legitimate MP path component.
                if cfg!(windows) && seg_str.contains(':') {
                    return Err(format!(
                        "SP isolation violation: refused NTFS stream path component '{seg_str}' ('{}')",
                        normalized.display()
                    ));
                }
                let canon = win_canonical_segment(&seg_str).to_owned();
                if canon.eq_ignore_ascii_case(PROTECTED_GAME_EXE) {
                    return Err(format!(
                        "SP isolation violation: refused write targeting '{}' ('{}')",
                        PROTECTED_GAME_EXE,
                        normalized.display()
                    ));
                }
                normal_segments.push((prefix_so_far.clone(), canon));
                prefix_so_far.push(seg);
            }
            other => {
                prefix_so_far.push(other.as_os_str());
            }
        }
    }

    // 0. Hard-block any path targeting `Leonardo\game` (never touch SP game installation!).
    for window in normal_segments.windows(2) {
        if window[0].1.eq_ignore_ascii_case("leonardo") && window[1].1.eq_ignore_ascii_case("game")
        {
            return Err(format!(
                "SP isolation violation: refused write inside protected game directory ('{}')",
                normalized.display()
            ));
        }
    }

    // 1. Narrowed Singleplayer `data` segment check:
    //    Permit an ancestor directory named `Data` (e.g. `D:\Data\Larp Game\data-mp\known_servers.json`)
    //    ONLY when an explicit isolated `data-mp`, `americasm-data`, or `americasm.app` segment appears
    //    strictly later (at least 2 segments after `data`, never `data\data-mp`) AND the `data` segment's
    //    parent directory on disk is not a LARP runtime root.
    let isolated_pos = normal_segments.iter().rposition(|(_, seg)| {
        seg.eq_ignore_ascii_case("data-mp")
            || seg.eq_ignore_ascii_case("americasm-data")
            || seg.eq_ignore_ascii_case("americasm.app")
    });
    for (idx, (parent_dir, seg)) in normal_segments.iter().enumerate() {
        if seg.eq_ignore_ascii_case("data") {
            let isolated_after = isolated_pos.is_some_and(|iso| iso > idx + 1);
            if !isolated_after {
                return Err(format!(
                    "SP isolation violation: refused write into Singleplayer 'data' directory ('{}')",
                    normalized.display()
                ));
            }
            if !parent_dir.as_os_str().is_empty()
                && (parent_dir.join("options.ini").is_file()
                    || parent_dir.join("controls.ini").is_file()
                    || parent_dir.join("bin").join("larp.exe").is_file())
            {
                return Err(format!(
                    "SP isolation violation: refused write into Singleplayer 'data' directory ('{}')",
                    normalized.display()
                ));
            }
        }
    }

    // 2. Reject protected SP config filenames anywhere (including trailing dots/spaces).
    if let Some((_, last_seg)) = normal_segments.last() {
        for &protected in PROTECTED_SP_FILENAMES {
            if last_seg.eq_ignore_ascii_case(protected) {
                return Err(format!(
                    "SP isolation violation: refused write to protected Singleplayer file '{}' ('{}')",
                    protected,
                    normalized.display()
                ));
            }
        }
    }

    // 3. Reject any write inside `<game_dir>` containing `game_scarlett_master.exe`
    //    (checking both the target itself if it is a directory and all ancestor directories).
    for ancestor in normalized.ancestors() {
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        let exe_candidate = ancestor.join(PROTECTED_GAME_EXE);
        if exe_candidate.is_file() {
            return Err(format!(
                "SP isolation violation: refused write inside read-only game directory '{}' containing {}",
                ancestor.display(),
                PROTECTED_GAME_EXE
            ));
        }
    }

    Ok(())
}

/// Validates that `path` is strictly isolated from Singleplayer files/directories and
/// returns the normalized [`PathBuf`] on success.
///
/// Hard-rejects:
/// 1. Any path targeting a Singleplayer `data` (or `data.` / `data `) directory segment, e.g.
///    `K:\Larp Game\data\...`, `D:\Data\Larp Game\data\7952987A\save`, or `data-mp\..\data\...`,
///    while permitting isolated `data-mp` paths even under a drive-level `D:\Data\...` parent.
/// 2. Any path targeting a directory (or any subdirectory of a directory) that contains
///    `game_scarlett_master.exe`, or targeting `game_scarlett_master.exe` itself.
/// 3. Any path targeting `options.ini` or `controls.ini` (case-insensitive, including Windows
///    trailing dots/spaces).
/// 4. Existing NTFS junctions or symlinks whose canonical target violates any rule above.
pub fn guard_mp_write_path(path: &Path) -> Result<PathBuf, String> {
    let normalized = normalize_lexical_path(path)?;
    validate_normalized_mp_path(&normalized)?;

    if let Some(resolved) = resolve_existing_junction_target(&normalized)?
        && resolved != normalized
    {
        validate_normalized_mp_path(&resolved)?;
    }

    Ok(normalized)
}

/// Convenience wrapper returning [`io::Result<PathBuf>`] with [`io::ErrorKind::PermissionDenied`]
/// for callers whose signatures return `std::io::Result`.
pub fn guard_mp_write_path_io(path: &Path) -> io::Result<PathBuf> {
    guard_mp_write_path(path)
        .map_err(|reason| io::Error::new(io::ErrorKind::PermissionDenied, reason))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn rejects_singleplayer_data_directory_variants_and_traversal() {
        let forbidden = [
            r"K:\Larp Game\data\known_servers.json",
            r"K:\Larp Game\DATA\keybinds.json",
            r"K:/Larp Game/Data/identity.key",
            r"K:\Larp Game\data\netdumps\capture-1.ampcap",
            r"K:\Larp Game\data\stream-cache\abc",
            r"K:\Larp Game\data\americasm-diag-20260101-000000.txt",
            r"K:\Larp Game\data\americasm_asi.log",
            r"K:\Larp Game\data-mp\..\data\keybinds.json",
            r"K:/Larp Game/data-mp/sub/../../DATA/identity.key",
            r"\\?\K:\Larp Game\data\known_servers.json",
            r"data\americasm_asi.log",
            r"data/keybinds.json",
            r"K:\Larp Game\data",
            r"D:\Data\Larp Game\data\7952987A\save",
            r"K:\Larp Game\data.\test",
            r"K:\Larp Game\data \test",
            r"K:\Larp Game\data..\test",
            r"K:\Larp Game\data\data-mp\sneaky.json",
        ];
        for raw in forbidden {
            let res = guard_mp_write_path(Path::new(raw));
            assert!(
                res.is_err(),
                "expected SP isolation guard to REJECT '{raw}', got {res:?}"
            );
        }
    }

    #[test]
    fn rejects_sp_options_and_controls_ini_everywhere() {
        let forbidden = [
            r"K:\Larp Game\data-mp\options.ini",
            r"K:\Larp Game\data-mp\OPTIONS.INI",
            r"K:\Larp Game\data-mp\controls.ini",
            r"K:\Larp Game\americasm-data\Controls.Ini",
            r"C:\Temp\options.ini",
            r"K:\Larp Game\options.ini ",
            r"K:\Larp Game\data-mp\options.ini.",
            r"K:\Larp Game\data-mp\controls.ini ",
        ];
        for raw in forbidden {
            let res = guard_mp_write_path(Path::new(raw));
            assert!(
                res.is_err(),
                "expected SP isolation guard to REJECT '{raw}', got {res:?}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn rejects_ntfs_alternate_data_streams_on_any_component() {
        for raw in [
            r"C:\Temp\Larp Game\data-mp\options.ini:k",
            r"C:\Temp\Larp Game\data-mp\identity.key:evil",
            r"C:\Temp\Larp Game\data-mp\identity.key::$DATA",
            r"C:\Temp\Larp Game\data-mp:x\identity.key",
            r"C:\Temp\Larp Game\game_scarlett_master.exe:x",
        ] {
            assert!(guard_mp_write_path(Path::new(raw)).is_err(), "{raw}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn fails_closed_when_existing_ancestor_is_a_dangling_junction() {
        let base = std::env::temp_dir().join(format!(
            "americasm_sp_guard_dangling_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let dest = base.join("gone");
        let link = base.join("data-mp");
        fs::create_dir_all(&dest).unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&dest)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if made {
            fs::remove_dir(&dest).unwrap();
            assert!(link.symlink_metadata().is_ok() && fs::canonicalize(&link).is_err());
            assert!(guard_mp_write_path(&link.join("identity.key")).is_err());
            assert!(guard_mp_write_path(&link).is_err());
        } else {
            eprintln!("mklink /J unavailable; dangling-junction test skipped");
        }
        let _ = fs::remove_dir(&link);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_writes_inside_game_scarlett_master_folder() {
        let tmp_game_dir =
            std::env::temp_dir().join(format!("americasm_sp_guard_game_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_game_dir);
        fs::create_dir_all(&tmp_game_dir).expect("create temp game dir");
        fs::write(tmp_game_dir.join(PROTECTED_GAME_EXE), b"MZ").expect("write dummy exe");

        let direct = tmp_game_dir.join("americasm_asi.log");
        let nested = tmp_game_dir.join("data-mp").join("identity.key");
        let exe_self = tmp_game_dir.join(PROTECTED_GAME_EXE);

        assert!(guard_mp_write_path(&direct).is_err());
        assert!(guard_mp_write_path(&nested).is_err());
        assert!(guard_mp_write_path(&exe_self).is_err());

        let _ = fs::remove_dir_all(&tmp_game_dir);
    }

    #[test]
    fn allows_isolated_data_mp_and_localappdata_paths() {
        let allowed = [
            r"K:\Larp Game\data-mp\known_servers.json",
            r"K:\Larp Game\data-mp\keybinds.json",
            r"K:\Larp Game\data-mp\identity.key",
            r"K:\Larp Game\data-mp\americasm_asi.log",
            r"K:\Larp Game\data-mp\netdumps\capture-123.ampcap",
            r"K:\Larp Game\data-mp\stream-cache\item.bin",
            r"K:\Larp Game\data-mp\americasm-diag-20261209-000000.txt",
            r"C:\Users\Lucas\AppData\Local\AmericasM\americasm.log",
            r"K:\Larp Game\americasm-data\multiplayer.ini",
            r"D:\Data\Larp Game\data-mp\known_servers.json",
            r"D:\Data\Games\Larp Game\data-mp\keybinds.json",
        ];
        for raw in allowed {
            let res = guard_mp_write_path(Path::new(raw));
            assert!(
                res.is_ok(),
                "expected SP isolation guard to ALLOW '{raw}', got {res:?}"
            );
        }
    }

    #[test]
    fn client_writers_hard_reject_misconfigured_sp_data_dir() {
        let base =
            std::env::temp_dir().join(format!("americasm_sp_guard_e2e_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let sp_data = base.join("data");
        // Even if env vars point directly at SP `data\`, every writer must hard-reject
        // and leave the SP `data\` directory untouched (never even created!).
        let misconfigured_data = crate::isolation::resolve_data_dir_with_env(
            Some(&sp_data.to_string_lossy()),
            None,
            None,
        );
        assert_eq!(misconfigured_data, sp_data);

        // 1. keybinds.json
        let mut kb = crate::keybinds::KeybindRegistry::new();
        kb.configure_storage_dir(&misconfigured_data);
        assert!(kb.save().is_err(), "keybinds.save() must reject SP data\\");

        // 2. netdumps/
        let mut nd = crate::netdump::ClientNetdumpRecorder::new(4, 30);
        nd.start(30);
        nd.record(
            1,
            1,
            crate::netdump::NetdumpDirection::ClientToServer,
            0,
            b"x",
        );
        assert!(
            nd.stop_and_write(&misconfigured_data).is_err(),
            "netdump must reject SP data\\"
        );

        // 3. americasm-diag-*.txt
        let diag_in = crate::diag_log::DiagnosticsExportInput::default();
        assert!(
            crate::diag_log::export_redacted_diagnostics(&misconfigured_data, &diag_in).is_err(),
            "export_redacted_diagnostics must reject SP data\\"
        );

        // 4. americasm_asi.log & americasm.log
        let asi_log = misconfigured_data.join("americasm_asi.log");
        crate::runtime::reset_diag_log(&asi_log, "should_not_write");
        crate::runtime::append_diag_log(&asi_log, "m", "should_not_write");
        assert!(!crate::diag_log::reset_file_with_line(
            &misconfigured_data.join("americasm.log"),
            "nope"
        ));
        assert!(!crate::diag_log::append_line_bounded(
            &misconfigured_data.join("americasm.log"),
            "nope"
        ));

        // 5. asi-crash.log
        assert!(
            crate::crash::write_crash_log_to(&misconfigured_data.join("asi-crash.log"), "boom")
                .is_err()
        );

        // 6. identity.key & known_servers.json via connect_transport_unlocked
        let sp_id = misconfigured_data.join("identity.key");
        assert!(
            crate::runtime::connect_transport_unlocked(&sp_id, "127.0.0.1:7777", "Test", 0)
                .is_err()
        );

        assert!(
            !sp_data.exists(),
            "SP data directory must NEVER be created or written to!"
        );
        let _ = fs::remove_dir_all(&base);
    }
}
