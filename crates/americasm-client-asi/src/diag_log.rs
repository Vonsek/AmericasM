//! Bounded, zero-secret diagnostic file logger (`americasm.log`) for `americasm.asi`.
//!
//! Writes timestamped lifecycle & troubleshooting lines (version, `PROTOCOL_VERSION`,
//! `host_ui_active`, masterlist fetch status/counts, DNS/connect endpoints, handshake
//! Connected/Disconnected/TOFU errors, overlay/WndProc init, and `F8` console commands) to:
//! 1. `%LOCALAPPDATA%\AmericasM\americasm.log` (always when MP is active)
//! 2. `<install_dir>\logs\americasm.log` (best-effort when `install_dir` is writable)
//!
//! Security & hygiene invariants:
//! - Strictly SP-dormant: performs ZERO filesystem writes until [`init_session`] is called by an
//!   enabled MP session.
//! - Bounded to [`MAX_LOG_BYTES`] (`256 KiB`) per file.
//! - Strips control characters / newlines (prevents log forging) and redacts tokens/keys/passwords.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use americasm_proto::PROTOCOL_VERSION;

/// Diagnostic log filename written into `%LOCALAPPDATA%\AmericasM\` and `<install_dir>\logs\`.
pub const DIAGNOSTIC_LOG_FILENAME: &str = "americasm.log";

/// Maximum file size per log sink (`256 KiB`) before further appends are suppressed.
pub const MAX_LOG_BYTES: u64 = 256 * 1024;

/// Maximum sanitized message length per log line.
const MAX_LINE_DETAIL_CHARS: usize = 512;

/// Current crate SemVer stamped on every diagnostic line (e.g. `1.1.1`).
pub const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Default)]
struct DiagLogState {
    enabled: bool,
    sinks: Vec<PathBuf>,
}

static DIAG_LOG_STATE: OnceLock<Mutex<DiagLogState>> = OnceLock::new();

fn state_lock() -> &'static Mutex<DiagLogState> {
    DIAG_LOG_STATE.get_or_init(|| Mutex::new(DiagLogState::default()))
}

/// Derives `<install_dir>` from the DLL's directory (if placed inside `mods\` or `plugins\`,
/// steps up to the parent install root; otherwise uses `dll_dir` directly).
pub fn derive_install_dir(dll_dir: &Path) -> PathBuf {
    let is_subdir = dll_dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("mods") || n.eq_ignore_ascii_case("plugins"));
    if is_subdir
        && let Some(parent) = dll_dir.parent()
        && !parent.as_os_str().is_empty()
    {
        return parent.to_path_buf();
    }
    dll_dir.to_path_buf()
}

/// Computes the target `americasm.log` paths for `(local_app_data, dll_dir)`:
/// - `%LOCALAPPDATA%\AmericasM\americasm.log` (first, always when `local_app_data` is available)
/// - `<install_dir>\logs\americasm.log` (second, best-effort when `dll_dir` is known and distinct)
pub fn resolve_log_paths(local_app_data: Option<&Path>, dll_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::with_capacity(2);
    if let Some(lad) = local_app_data
        && !lad.as_os_str().is_empty()
    {
        paths.push(lad.join("AmericasM").join(DIAGNOSTIC_LOG_FILENAME));
    }
    if let Some(dir) = dll_dir
        && !dir.as_os_str().is_empty()
    {
        let install_log = derive_install_dir(dir)
            .join("logs")
            .join(DIAGNOSTIC_LOG_FILENAME);
        if !paths.iter().any(|p| p == &install_log) {
            paths.push(install_log);
        }
    }
    paths
}

/// Formats `unix_ms` (milliseconds since Unix epoch) as `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn format_utc_timestamp(unix_ms: u128) -> String {
    let total_secs = (unix_ms / 1000) as i64;
    let millis = (unix_ms % 1000) as u32;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant civil_from_days algorithm (exact proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Strips control/newline characters, bounds length, and redacts any credential/token patterns
/// so private keys or bearer tokens can never leak into `americasm.log`.
pub fn sanitize_log_text(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(MAX_LINE_DETAIL_CHARS));
    for ch in raw.chars() {
        if cleaned.len() >= MAX_LINE_DETAIL_CHARS {
            break;
        }
        if ch == '\r' || ch == '\n' || ch == '\t' {
            cleaned.push(' ');
        } else if !ch.is_control() {
            cleaned.push(ch);
        }
    }

    let mut out_words = Vec::new();
    let mut redact_next = false;
    for word in cleaned.split_whitespace() {
        if redact_next {
            out_words.push("[REDACTED]".to_owned());
            redact_next = false;
            continue;
        }
        let lower = word.to_ascii_lowercase();
        if lower == "bearer" || lower == "token" || lower == "password" || lower == "secret" {
            out_words.push(word.to_owned());
            redact_next = true;
            continue;
        }
        if let Some((lhs, _)) = word.split_once('=') {
            let key = lhs.to_ascii_lowercase();
            if key.contains("token")
                || key.contains("secret")
                || key.contains("password")
                || key.contains("privkey")
                || key.contains("private_key")
                || key.ends_with("_key")
            {
                out_words.push(format!("{lhs}=[REDACTED]"));
                continue;
            }
        }
        out_words.push(word.to_owned());
    }
    out_words.join(" ")
}

/// Formats one complete timestamped diagnostic log line.
pub fn format_log_line(category: &str, detail: &str) -> String {
    let unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let ts = format_utc_timestamp(unix_ms);
    let safe_cat = sanitize_log_text(category);
    let safe_detail = sanitize_log_text(detail);
    format!("[{ts}] [v{CLIENT_VERSION} proto={PROTOCOL_VERSION}] [{safe_cat}] {safe_detail}")
}

/// Appends a single pre-formatted line to `path` if the file is currently under [`MAX_LOG_BYTES`].
pub fn append_line_bounded(path: &Path, line: &str) -> bool {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    if let Ok(meta) = fs::metadata(path)
        && meta.len().saturating_add(line.len() as u64 + 1) > MAX_LOG_BYTES
    {
        return false;
    }
    let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) else {
        return false;
    };
    writeln!(f, "{line}").is_ok()
}

/// Truncates `path` cleanly for a fresh session and writes the opening line.
pub fn reset_file_with_line(path: &Path, line: &str) -> bool {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    let Ok(mut f) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
    else {
        return false;
    };
    writeln!(f, "{line}").is_ok()
}

/// Initializes the active session diagnostic log sinks (`%LOCALAPPDATA%\AmericasM\americasm.log`
/// and best-effort `<install_dir>\logs\americasm.log`), truncating cleanly on first call for this
/// session and stamping version, protocol, `host_ui_active`, and masterlist URL.
pub fn init_session(dll_dir: Option<&Path>, host_ui_active: bool, masterlist_url: &str) {
    let lad = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let paths = resolve_log_paths(lad.as_deref(), dll_dir);
    let first_init = {
        let Ok(mut st) = state_lock().lock() else {
            return;
        };
        let was_enabled = st.enabled;
        st.enabled = true;
        for p in paths {
            if !st.sinks.iter().any(|existing| existing == &p) {
                st.sinks.push(p);
            }
        }
        !was_enabled
    };

    let header = format_log_line(
        "session_start",
        &format!(
            "version=v{CLIENT_VERSION} protocol={PROTOCOL_VERSION} host_ui_active={host_ui_active} masterlist_url={masterlist_url}"
        ),
    );
    let Ok(st) = state_lock().lock() else {
        return;
    };
    for path in &st.sinks {
        if first_init {
            let _ = reset_file_with_line(path, &header);
        } else {
            let _ = append_line_bounded(path, &header);
        }
    }
}

/// Appends a timestamped diagnostic event to all active `americasm.log` sinks.
/// No-op when MP session logging has not been initialized (100% SP dormant).
pub fn log(category: &str, detail: &str) {
    let paths: Vec<PathBuf> = {
        let Ok(st) = state_lock().lock() else {
            return;
        };
        if !st.enabled || st.sinks.is_empty() {
            return;
        }
        st.sinks.clone()
    };
    let line = format_log_line(category, detail);
    for path in paths {
        let _ = append_line_bounded(&path, &line);
    }
}
