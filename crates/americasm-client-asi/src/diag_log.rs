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

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use americasm_proto::PROTOCOL_VERSION;

/// Dynamic active protocol version stamped into log lines (`2` by default; updated to `3`
/// once LMP3 capability negotiation completes, and reset back to `PROTOCOL_VERSION` on disconnect).
static ACTIVE_PROTOCOL_VERSION: AtomicU8 = AtomicU8::new(PROTOCOL_VERSION);

/// Updates the active protocol version stamped into subsequent diagnostic log lines.
pub fn set_active_protocol_version(version: u8) {
    let clamped = if version == 0 {
        PROTOCOL_VERSION
    } else {
        version
    };
    ACTIVE_PROTOCOL_VERSION.store(clamped, Ordering::Release);
}

/// Returns the currently active protocol version stamped into diagnostic log lines.
pub fn active_protocol_version() -> u8 {
    ACTIVE_PROTOCOL_VERSION.load(Ordering::Acquire)
}

/// Diagnostic log filename written into `%LOCALAPPDATA%\AmericasM\logs\` and `<install_dir>\logs\`.
pub const DIAGNOSTIC_LOG_FILENAME: &str = "americasm.log";

/// Previous-session rotated diagnostic log filename kept beside [`DIAGNOSTIC_LOG_FILENAME`] so
/// restarting the game never wipes a crash session's log.
pub const DIAGNOSTIC_PREV_LOG_FILENAME: &str = "americasm.prev.log";

/// Maximum file size per log sink (`256 KiB`) before further appends are suppressed.
pub const MAX_LOG_BYTES: u64 = 256 * 1024;

/// Maximum sanitized message length per log line.
const MAX_LINE_DETAIL_CHARS: usize = 512;

/// Current crate SemVer stamped on every diagnostic line (e.g. `2.0.0`).
pub const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Short Git commit SHA stamped into `[session_start]` and VEH crash reports.
pub const BUILD_GIT_SHA: &str = env!("AMERICASM_GIT_SHA");

/// Cargo build profile (`release` / `debug`) stamped into `[session_start]`.
pub const BUILD_PROFILE: &str = env!("AMERICASM_BUILD_PROFILE");

/// Maximum recent formatted log lines retained in memory for one-click `F8 diag` export.
const MAX_RECENT_RING_LINES: usize = 160;

/// Fixed lock-free crash breadcrumb ring buffer (`16` entries × `160` ASCII bytes) readable from
/// the VEH handler with zero heap allocations and zero mutex locks.
const CRASH_BREADCRUMB_SLOTS: usize = 16;
const CRASH_BREADCRUMB_LEN: usize = 160;

static CRASH_BREADCRUMB_BUF: [[AtomicU8; CRASH_BREADCRUMB_LEN]; CRASH_BREADCRUMB_SLOTS] =
    [const { [const { AtomicU8::new(0) }; CRASH_BREADCRUMB_LEN] }; CRASH_BREADCRUMB_SLOTS];
static CRASH_BREADCRUMB_SEQ: AtomicUsize = AtomicUsize::new(0);

/// Records a sanitized diagnostic line into the lock-free crash breadcrumb ring.
pub fn record_crash_breadcrumb(line: &str) {
    let idx = CRASH_BREADCRUMB_SEQ.fetch_add(1, Ordering::AcqRel) % CRASH_BREADCRUMB_SLOTS;
    let slot = &CRASH_BREADCRUMB_BUF[idx];
    let bytes = line.as_bytes();
    let max_copy = CRASH_BREADCRUMB_LEN - 1;
    let n = bytes.len().min(max_copy);
    for (i, &b) in bytes[..n].iter().enumerate() {
        let safe = if b == b'\r' || b == b'\n' || b == 0 {
            b' '
        } else {
            b
        };
        slot[i].store(safe, Ordering::Relaxed);
    }
    slot[n].store(0, Ordering::Release);
}

/// Copies up to the last 16 recorded breadcrumb lines into `dst` (oldest -> newest) with zero
/// heap allocations and zero mutex locks, suitable for calling inside a Windows VEH crash handler.
pub fn copy_crash_breadcrumbs_lockfree(dst: &mut [u8]) -> usize {
    let total = CRASH_BREADCRUMB_SEQ.load(Ordering::Acquire);
    if total == 0 || dst.is_empty() {
        return 0;
    }
    let count = total.min(CRASH_BREADCRUMB_SLOTS);
    let start = total - count;
    let mut pos = 0usize;
    for seq in start..total {
        let slot = &CRASH_BREADCRUMB_BUF[seq % CRASH_BREADCRUMB_SLOTS];
        let prefix = b"  ";
        if pos + prefix.len() >= dst.len() {
            break;
        }
        dst[pos..pos + prefix.len()].copy_from_slice(prefix);
        pos += prefix.len();
        for cell in slot {
            let b = cell.load(Ordering::Relaxed);
            if b == 0 {
                break;
            }
            if pos + 1 >= dst.len() {
                break;
            }
            dst[pos] = b;
            pos += 1;
        }
        if pos < dst.len() {
            dst[pos] = b'\n';
            pos += 1;
        }
    }
    pos
}

#[derive(Default)]
struct DiagLogState {
    enabled: bool,
    sinks: Vec<PathBuf>,
    recent_lines: VecDeque<String>,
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

/// Computes the canonical AppData-aware `americasm.log` paths:
/// - `<AMERICASM_APPDATA_DIR>\logs\americasm.log` or `%LOCALAPPDATA%\AmericasM\logs\americasm.log`
/// - `<install_dir>\logs\americasm.log` (second, best-effort when `dll_dir` is known and distinct)
pub fn resolve_log_paths_with_appdata(
    appdata_override: Option<&Path>,
    local_app_data: Option<&Path>,
    dll_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut paths = Vec::with_capacity(2);
    if let Some(root) = appdata_override
        && !root.as_os_str().is_empty()
    {
        paths.push(root.join("logs").join(DIAGNOSTIC_LOG_FILENAME));
    } else if let Some(lad) = local_app_data
        && !lad.as_os_str().is_empty()
    {
        paths.push(
            lad.join("AmericasM")
                .join("logs")
                .join(DIAGNOSTIC_LOG_FILENAME),
        );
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
    let proto = active_protocol_version();
    format!("[{ts}] [v{CLIENT_VERSION} proto={proto}] [{safe_cat}] {safe_detail}")
}

/// Appends a single pre-formatted line to `path` if the file is currently under [`MAX_LOG_BYTES`].
pub fn append_line_bounded(path: &Path, line: &str) -> bool {
    let Ok(safe_path) = crate::sp_isolation::guard_mp_write_path(path) else {
        return false;
    };
    if let Some(parent) = safe_path.parent()
        && !parent.as_os_str().is_empty()
        && fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    if let Ok(meta) = fs::metadata(&safe_path)
        && meta.len().saturating_add(line.len() as u64 + 1) > MAX_LOG_BYTES
    {
        return false;
    }
    let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&safe_path)
    else {
        return false;
    };
    writeln!(f, "{line}").is_ok()
}

/// The file that takes a session's lines once `path` is full: `americasm.log` →
/// `americasm.tail.log`. `americasm.log` keeps the session's start (its header, the attach and
/// hook lines); the tail keeps the latest lines, which matter most after a long session.
pub fn tail_log_path(path: &Path) -> PathBuf {
    let stem = path.file_stem().map_or_else(
        || std::ffi::OsString::from("americasm"),
        std::ffi::OsStr::to_os_string,
    );
    let mut name = stem;
    name.push(".tail.log");
    path.with_file_name(name)
}

/// [`append_line_bounded`] that never goes quiet: once `path` is full the line goes to
/// [`tail_log_path`], and a full tail is moved to `<stem>.tail.prev.log` (replacing the older
/// one) and started again. A session keeps its first 256 KiB and its last 256 to 512 KiB.
/// Seen on 2026-12-11: a 30-minute test session stopped logging after 256 KiB.
pub fn append_line_rolling(path: &Path, line: &str) -> bool {
    if append_line_bounded(path, line) {
        return true;
    }
    if crate::sp_isolation::guard_mp_write_path(path).is_err() {
        return false;
    }
    let tail = tail_log_path(path);
    if append_line_bounded(&tail, line) {
        return true;
    }
    static ROLL: Mutex<()> = Mutex::new(());
    let Ok(_held) = ROLL.lock() else {
        return false;
    };
    // Another thread may have rolled the tail while this one waited.
    if append_line_bounded(&tail, line) {
        return true;
    }
    let mut prev_name = tail.file_stem().unwrap_or_default().to_os_string();
    prev_name.push(".prev.log");
    let prev = tail.with_file_name(prev_name);
    if crate::sp_isolation::guard_mp_write_path(&prev).is_err() {
        return false;
    }
    let _ = fs::remove_file(&prev);
    if fs::rename(&tail, &prev).is_err() {
        return false;
    }
    append_line_bounded(&tail, line)
}

/// Rotates an existing `americasm.log` to `americasm.prev.log` (best-effort, SP-guarded),
/// then truncates `path` cleanly for a fresh session and writes the opening line.
pub fn reset_file_with_line(path: &Path, line: &str) -> bool {
    let Ok(safe_path) = crate::sp_isolation::guard_mp_write_path(path) else {
        return false;
    };
    if let Some(parent) = safe_path.parent()
        && !parent.as_os_str().is_empty()
        && fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    if safe_path.is_file()
        && let Some(parent) = safe_path.parent()
    {
        let prev_path = parent.join(DIAGNOSTIC_PREV_LOG_FILENAME);
        if let Ok(safe_prev) = crate::sp_isolation::guard_mp_write_path(&prev_path) {
            let _ = fs::copy(&safe_path, &safe_prev);
            // The last session's latest lines go with it (`americasm.prev.tail.log`), or are
            // dropped when it never filled its log, so no tail is mistaken for this session's.
            let tail = tail_log_path(&safe_path);
            let prev_tail = tail_log_path(&safe_prev);
            if crate::sp_isolation::guard_mp_write_path(&prev_tail).is_ok() {
                let _ = fs::remove_file(&prev_tail);
                if tail.is_file() {
                    let _ = fs::rename(&tail, &prev_tail);
                }
            }
            let mut tail_prev_name = tail.file_stem().unwrap_or_default().to_os_string();
            tail_prev_name.push(".prev.log");
            let _ = fs::remove_file(tail.with_file_name(tail_prev_name));
        }
    }
    let Ok(mut f) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&safe_path)
    else {
        return false;
    };
    writeln!(f, "{line}").is_ok()
}

/// Detects when running inside a Cargo unit/integration test binary so `init_session` does not
/// overwrite the user's real `%LOCALAPPDATA%\AmericasM\logs\americasm.log` unless
/// `AMERICASM_APPDATA_DIR` is explicitly overridden by the test.
fn is_cargo_test_process() -> bool {
    if cfg!(test) {
        return true;
    }
    std::env::current_exe().ok().is_some_and(|p| {
        let lower = p.to_string_lossy().to_ascii_lowercase();
        lower.contains("\\target\\debug\\deps\\")
            || lower.contains("\\target\\debug\\build\\americasm-")
            || lower.contains("/target/debug/deps/")
    })
}

/// Initializes the active session diagnostic log sinks (`%LOCALAPPDATA%\AmericasM\logs\americasm.log`
/// and best-effort `<install_dir>\logs\americasm.log`), rotating any prior log to
/// `americasm.prev.log` on first call for this session and stamping version, git SHA, profile,
/// protocol, `host_ui_active`, and masterlist URL.
pub fn init_session(dll_dir: Option<&Path>, host_ui_active: bool, masterlist_url: &str) {
    let appdata_override = std::env::var_os("AMERICASM_APPDATA_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    // Never clobber the user's real `%LOCALAPPDATA%\AmericasM\logs\americasm.log` during `cargo test`.
    let lad = if appdata_override.is_none() && is_cargo_test_process() {
        None
    } else {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    };
    let paths =
        resolve_log_paths_with_appdata(appdata_override.as_deref(), lad.as_deref(), dll_dir);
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

    if !first_init {
        return;
    }

    let header = format_log_line(
        "session_start",
        &format!(
            "version=v{CLIENT_VERSION} sha={BUILD_GIT_SHA} profile={BUILD_PROFILE} protocol={PROTOCOL_VERSION} host_ui_active={host_ui_active} masterlist_url={masterlist_url}"
        ),
    );
    record_crash_breadcrumb(&header);
    let Ok(mut st) = state_lock().lock() else {
        return;
    };
    if st.recent_lines.len() >= MAX_RECENT_RING_LINES {
        st.recent_lines.pop_front();
    }
    st.recent_lines.push_back(header.clone());
    for path in &st.sinks {
        if first_init {
            let _ = reset_file_with_line(path, &header);
        } else {
            let _ = append_line_rolling(path, &header);
        }
    }
}

/// Appends a timestamped diagnostic event to all active `americasm.log` sinks and records it in
/// the lock-free crash breadcrumb ring. No-op when MP session logging has not been initialized.
pub fn log(category: &str, detail: &str) {
    let line = format_log_line(category, detail);
    let paths: Vec<PathBuf> = {
        let Ok(mut st) = state_lock().lock() else {
            return;
        };
        if !st.enabled || st.sinks.is_empty() {
            return;
        }
        record_crash_breadcrumb(&line);
        if st.recent_lines.len() >= MAX_RECENT_RING_LINES {
            st.recent_lines.pop_front();
        }
        st.recent_lines.push_back(line.clone());
        st.sinks.clone()
    };
    for path in paths {
        let _ = append_line_rolling(&path, &line);
    }
}

/// Returns up to `limit` most recent in-memory diagnostic log lines.
pub fn recent_log_lines(limit: usize) -> Vec<String> {
    let Ok(st) = state_lock().lock() else {
        return Vec::new();
    };
    let skip = st.recent_lines.len().saturating_sub(limit);
    st.recent_lines.iter().skip(skip).cloned().collect()
}

/// Formats `unix_secs` as a compact filename-safe UTC timestamp (`YYYYMMDD-HHMMSS`).
pub fn format_filename_utc_timestamp(unix_secs: u64) -> String {
    let iso = format_utc_timestamp(u128::from(unix_secs) * 1000);
    // `YYYY-MM-DDTHH:MM:SS.mmmZ` -> `YYYYMMDD-HHMMSS`
    if iso.len() >= 19 {
        format!(
            "{}{}{}-{}{}{}",
            &iso[0..4],
            &iso[5..7],
            &iso[8..10],
            &iso[11..13],
            &iso[14..16],
            &iso[17..19],
        )
    } else {
        unix_secs.to_string()
    }
}

fn is_private_or_loopback_ipv4(a: u8, b: u8) -> bool {
    a == 127 || a == 10 || (a == 192 && b == 168) || (a == 172 && (16..=31).contains(&b)) || a == 0
}

/// Redacts any public IPv4 addresses (preserving `127.0.0.1` and private RFC1918 LAN ranges),
/// Bearer tokens, RCON passwords, and private keys / PEM blocks from diagnostic output.
pub fn redact_diagnostics_text(raw: &str) -> String {
    let mut out_lines = Vec::new();
    let mut in_pem_private_key = false;

    for raw_line in raw.lines() {
        let upper = raw_line.to_ascii_uppercase();
        if upper.contains("BEGIN") && upper.contains("PRIVATE KEY") {
            in_pem_private_key = true;
            out_lines.push("[REDACTED_PRIVATE_KEY]".to_owned());
            continue;
        }
        if in_pem_private_key {
            if upper.contains("END") && upper.contains("PRIVATE KEY") {
                in_pem_private_key = false;
            }
            continue;
        }

        let mut words = Vec::new();
        let mut redact_next = false;
        for token in raw_line.split_whitespace() {
            if redact_next {
                let lower_tok = token.to_ascii_lowercase();
                if matches!(lower_tok.as_str(), "bearer" | "basic" | "token") {
                    words.push(token.to_owned());
                    // Keep `redact_next = true` so the credential immediately following
                    // `Authorization: Bearer <secret>` is redacted!
                    continue;
                }
                words.push("[REDACTED]".to_owned());
                redact_next = false;
                continue;
            }
            let lower = token.to_ascii_lowercase();
            let stripped_colon = lower.trim_end_matches(':');
            if matches!(
                stripped_colon,
                "bearer"
                    | "token"
                    | "password"
                    | "rcon_password"
                    | "secret"
                    | "authorization"
                    | "private_key"
                    | "privkey"
            ) {
                words.push(token.to_owned());
                redact_next = true;
                continue;
            }
            if let Some((lhs, _rhs)) = token.split_once('=') {
                let key = lhs.to_ascii_lowercase();
                if key.contains("token")
                    || key.contains("secret")
                    || key.contains("password")
                    || key.contains("privkey")
                    || key.contains("private_key")
                    || key.ends_with("_key")
                {
                    words.push(format!("{lhs}=[REDACTED]"));
                    continue;
                }
            }
            words.push(redact_public_ipv4_in_token(token));
        }
        out_lines.push(words.join(" "));
    }
    out_lines.join("\n")
}

fn redact_public_ipv4_in_token(token: &str) -> String {
    let bytes = token.as_bytes();
    let mut out = String::with_capacity(token.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit()
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && let Some((end, a, b)) = parse_ipv4_at(token, i)
            && (end == bytes.len() || !bytes[end].is_ascii_alphanumeric())
        {
            if is_private_or_loopback_ipv4(a, b) {
                out.push_str(&token[i..end]);
            } else {
                out.push_str("[REDACTED_IP]");
            }
            i = end;
            continue;
        }
        let ch = token[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn parse_ipv4_at(s: &str, start: usize) -> Option<(usize, u8, u8)> {
    let bytes = s.as_bytes();
    let mut i = start;
    let mut octets = [0u8; 4];
    for (idx, slot) in octets.iter_mut().enumerate() {
        let num_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() && i - num_start < 3 {
            i += 1;
        }
        if i == num_start {
            return None;
        }
        *slot = s[num_start..i].parse::<u8>().ok()?;
        if idx < 3 {
            if bytes.get(i) != Some(&b'.') {
                return None;
            }
            i += 1;
        }
    }
    // Reject `1.2.3.4.5` (e.g. version strings with extra numeric dot segments).
    if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    Some((i, octets[0], octets[1]))
}

/// Self-contained diagnostics report snapshot exported by `F8 diag` / `Export Diagnostics`.
#[derive(Clone, Debug, Default)]
pub struct DiagnosticsExportInput {
    pub aob_summary: String,
    pub nui_summary: String,
    pub network_summary: String,
    pub resmon_lines: Vec<String>,
    pub extra_log_lines: Vec<String>,
}

/// Writes a self-contained, redacted `americasm-diag-<timestamp>.txt` into `data_mp_dir`
/// (strictly `<data-mp>\`, never SP `data\`).
pub fn export_redacted_diagnostics(
    data_mp_dir: &Path,
    input: &DiagnosticsExportInput,
) -> Result<PathBuf, String> {
    if data_mp_dir.as_os_str().is_empty() {
        return Err("data-mp directory is not configured".to_owned());
    }
    let safe_dir = crate::sp_isolation::guard_mp_write_path(data_mp_dir)?;
    fs::create_dir_all(&safe_dir).map_err(|e| format!("failed to create diagnostics dir: {e}"))?;

    let unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let ts_tag = format_filename_utc_timestamp(unix_secs);
    let ts_iso = format_utc_timestamp(u128::from(unix_secs) * 1000);
    let path = crate::sp_isolation::guard_mp_write_path(
        &safe_dir.join(format!("americasm-diag-{ts_tag}.txt")),
    )?;

    let mut raw = String::with_capacity(4096);
    raw.push_str("=== AmericasM Redacted Diagnostics Report ===\n");
    let active_proto = active_protocol_version();
    raw.push_str(&format!(
        "Build Version : v{CLIENT_VERSION} (protocol={active_proto})\n"
    ));
    raw.push_str(&format!("Generated UTC : {ts_iso}\n\n"));

    raw.push_str("[AOB & Runtime Summary]\n");
    raw.push_str(if input.aob_summary.is_empty() {
        "Not attached"
    } else {
        &input.aob_summary
    });
    raw.push('\n');
    if !input.nui_summary.is_empty() {
        raw.push_str(&format!("NUI Backend   : {}\n", input.nui_summary));
    }

    raw.push_str("\n[Network & Telemetry]\n");
    raw.push_str(if input.network_summary.is_empty() {
        "Disconnected"
    } else {
        &input.network_summary
    });
    raw.push('\n');

    raw.push_str("\n[Client Resmon]\n");
    if input.resmon_lines.is_empty() {
        raw.push_str("No active client Lua resources\n");
    } else {
        for line in &input.resmon_lines {
            raw.push_str(line);
            raw.push('\n');
        }
    }

    raw.push_str("\n[Recent Log Lines]\n");
    let mut log_lines = recent_log_lines(100);
    if log_lines.is_empty() && !input.extra_log_lines.is_empty() {
        log_lines = input.extra_log_lines.clone();
    } else if !input.extra_log_lines.is_empty() {
        for l in &input.extra_log_lines {
            if !log_lines.contains(l) {
                log_lines.push(l.clone());
            }
        }
    }
    if log_lines.is_empty() {
        raw.push_str("(no recent diagnostic log lines)\n");
    } else {
        for line in log_lines {
            raw.push_str(&line);
            raw.push('\n');
        }
    }

    let redacted = redact_diagnostics_text(&raw);
    fs::write(&path, redacted).map_err(|e| format!("failed to write diagnostics file: {e}"))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dynamic_protocol_tag_updates_on_lmp3_negotiation_and_resets() {
        set_active_protocol_version(PROTOCOL_VERSION);
        let before = format_log_line("handshake", "connecting");
        assert!(before.contains(&format!("proto={PROTOCOL_VERSION}]")));

        set_active_protocol_version(3);
        let after = format_log_line("lmp3_negotiated", "mode=LMP3");
        assert!(after.contains("proto=3]"));

        // Restore default so other tests in the same binary observe baseline state.
        set_active_protocol_version(PROTOCOL_VERSION);
        assert_eq!(active_protocol_version(), PROTOCOL_VERSION);
    }
}
