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

/// Validates that `path` is strictly isolated from Singleplayer files/directories and
/// returns the normalized [`PathBuf`] on success.
///
/// Hard-rejects:
/// 1. Any path containing a `data` path segment (case-insensitive), e.g. `K:\Larp Game\data\...`
///    or `data-mp\..\data\keybinds.json`, while permitting `data-mp`, `americasm-data`, etc.
/// 2. Any path targeting a directory (or any subdirectory of a directory) that contains
///    `game_scarlett_master.exe`, or targeting `game_scarlett_master.exe` itself.
/// 3. Any path targeting `options.ini` or `controls.ini` (case-insensitive).
pub fn guard_mp_write_path(path: &Path) -> Result<PathBuf, String> {
    let normalized = normalize_lexical_path(path)?;

    // 1. Inspect every path segment (case-insensitive Windows matching).
    for comp in normalized.components() {
        if let Component::Normal(seg) = comp {
            let seg_str = seg.to_string_lossy();
            if seg_str.eq_ignore_ascii_case("data") {
                return Err(format!(
                    "SP isolation violation: refused write into Singleplayer 'data' directory ('{}')",
                    normalized.display()
                ));
            }
            if seg_str.eq_ignore_ascii_case(PROTECTED_GAME_EXE) {
                return Err(format!(
                    "SP isolation violation: refused write targeting '{}' ('{}')",
                    PROTECTED_GAME_EXE,
                    normalized.display()
                ));
            }
        }
    }

    // 2. Reject protected SP config filenames anywhere.
    if let Some(fname) = normalized.file_name().and_then(|n| n.to_str()) {
        for &protected in PROTECTED_SP_FILENAMES {
            if fname.eq_ignore_ascii_case(protected) {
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

    Ok(normalized)
}

/// Convenience wrapper returning [`io::Result<PathBuf>`] with [`io::ErrorKind::PermissionDenied`]
/// for callers whose signatures return `std::io::Result`.
pub fn guard_mp_write_path_io(path: &Path) -> io::Result<PathBuf> {
    guard_mp_write_path(path).map_err(|reason| io::Error::new(io::ErrorKind::PermissionDenied, reason))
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
    fn rejects_writes_inside_game_scarlett_master_folder() {
        let tmp_game_dir = std::env::temp_dir().join(format!(
            "americasm_sp_guard_game_{}",
            std::process::id()
        ));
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
        let base = std::env::temp_dir().join(format!(
            "americasm_sp_guard_e2e_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let sp_data = base.join("data");
        // Even if env vars point directly at SP `data\`, every writer must hard-reject
        // and leave the SP `data\` directory untouched (never even created!).
        let misconfigured_data =
            crate::isolation::resolve_data_dir_with_env(Some(&sp_data.to_string_lossy()), None, None);
        assert_eq!(misconfigured_data, sp_data);

        // 1. keybinds.json
        let mut kb = crate::keybinds::KeybindRegistry::new();
        kb.configure_storage_dir(&misconfigured_data);
        assert!(kb.save().is_err(), "keybinds.save() must reject SP data\\");

        // 2. netdumps/
        let mut nd = crate::netdump::ClientNetdumpRecorder::new(4, 30);
        nd.start(30);
        nd.record(1, 1, crate::netdump::NetdumpDirection::ClientToServer, 0, b"x");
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
