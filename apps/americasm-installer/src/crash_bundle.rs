//! Redacted crash & diagnostics bundle packager for `AmericasM-Setup --export-crash-bundle`.
//!
//! Security & SP Isolation guarantees:
//! - `#![deny(unsafe_code)]`, zero external archive dependencies.
//! - Collects ONLY multiplayer logs, VEH/crash logs, and diagnostics from `<target>/data-mp/`
//!   (NEVER reads or touches singleplayer `<target>/data/`).
//! - Redacts bearer/session tokens, secret keys, passwords, and public IPv4 addresses before
//!   writing the single bundle file.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{
    DATA_MP_SUBDIR, InstallerError, atomic_write, ensure_outside_sp_data,
    is_symlink_or_reparse_point, validate_target_dir,
};

/// Maximum bytes read per individual diagnostic/log file (`512 KiB`).
const MAX_SINGLE_LOG_BYTES: usize = 512 * 1024;

/// Maximum files included in one crash bundle (DoS cap).
const MAX_BUNDLE_FILES: usize = 24;

/// Result of exporting a redacted crash & diagnostics bundle.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CrashBundleReport {
    pub bundle_path: PathBuf,
    pub files_collected: usize,
    pub redactions_applied: usize,
    pub total_bytes: usize,
}

/// Redacts sensitive secrets (tokens, keys, passwords) and public IPv4 addresses from a log line.
/// Returns `(redacted_line, redaction_count)`.
pub fn redact_sensitive_line(line: &str) -> (String, usize) {
    let mut count = 0usize;
    let lower = line.to_ascii_lowercase();

    // 1. Redact explicit key/token/secret/password assignments.
    let secret_keys = [
        "token=",
        "auth_token=",
        "session_token=",
        "secret=",
        "password=",
        "passwd=",
        "private_key=",
        "privkey=",
        "bearer ",
        "authorization:",
    ];
    let mut out = line.to_owned();
    for needle in secret_keys {
        if let Some(pos) = lower.find(needle) {
            let prefix_end = pos + needle.len();
            if prefix_end <= out.len() {
                out.replace_range(prefix_end.., "[REDACTED_SECRET]");
                count += 1;
                return (out, count);
            }
        }
    }

    // 2. Redact public IPv4 addresses (preserving loopback 127.x and private LAN ranges).
    let (ip_redacted, ip_hits) = redact_public_ipv4s(&out);
    count += ip_hits;
    (ip_redacted, count)
}

fn redact_public_ipv4s(input: &str) -> (String, usize) {
    let mut out = String::with_capacity(input.len());
    let mut hits = 0usize;
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            let token = &input[start..i];
            if is_public_ipv4(token) {
                out.push_str("[REDACTED_IP]");
                hits += 1;
            } else {
                out.push_str(token);
            }
        } else {
            let ch = input[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    (out, hits)
}

fn is_public_ipv4(s: &str) -> bool {
    let mut parts = s.split('.');
    let (Some(a), Some(b), Some(c), Some(d), None) = (
        parts.next().and_then(|p| p.parse::<u8>().ok()),
        parts.next().and_then(|p| p.parse::<u8>().ok()),
        parts.next().and_then(|p| p.parse::<u8>().ok()),
        parts.next().and_then(|p| p.parse::<u8>().ok()),
        parts.next(),
    ) else {
        return false;
    };
    let is_loopback = a == 127 || a == 0;
    let is_private = a == 10
        || (a == 192 && b == 168)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 169 && b == 254);
    let _ = (c, d);
    !is_loopback && !is_private
}

fn is_collectible_diag_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "americasm.log"
        || lower == "americasm-asi.log"
        || lower == "americasm-install.json"
        || lower.starts_with("americasm-diag-")
        || lower.contains("crash")
        || lower.contains("veh")
        || lower.ends_with(".log")
}

/// Collects and redacts multiplayer logs, VEH/crash logs, and diagnostics from
/// `<target_dir>/data-mp/` into `<output_dir>/americasm-crash-bundle-<ts>.txt`.
///
/// Never reads or touches `<target_dir>/data/` (singleplayer saves).
pub fn export_redacted_crash_bundle(
    target_dir: &Path,
    output_dir: &Path,
) -> Result<CrashBundleReport, InstallerError> {
    validate_target_dir(target_dir)?;
    ensure_outside_sp_data(target_dir, output_dir)?;
    fs::create_dir_all(output_dir)?;

    let data_mp = target_dir.join(DATA_MP_SUBDIR);
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(meta) = fs::symlink_metadata(&data_mp)
        && !is_symlink_or_reparse_point(&meta)
        && meta.is_dir()
        && let Ok(entries) = fs::read_dir(&data_mp)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !is_collectible_diag_filename(name) {
                continue;
            }
            if let Ok(emeta) = fs::symlink_metadata(&path)
                && !is_symlink_or_reparse_point(&emeta)
                && emeta.is_file()
                && ensure_outside_sp_data(target_dir, &path).is_ok()
            {
                candidates.push(path);
            }
        }
    }
    candidates.sort();
    candidates.truncate(MAX_BUNDLE_FILES);

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut bundle = String::new();
    bundle.push_str("=== AmericasM Redacted Crash & Diagnostics Bundle ===\n");
    bundle.push_str(&format!("timestamp_unix={ts}\n"));
    bundle.push_str(&format!("files_collected={}\n", candidates.len()));
    bundle.push_str("sp_data_touched=false\n\n");

    let mut total_redactions = 0usize;
    for path in &candidates {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown");
        let raw = fs::read(path).unwrap_or_default();
        let slice = if raw.len() > MAX_SINGLE_LOG_BYTES {
            &raw[raw.len() - MAX_SINGLE_LOG_BYTES..]
        } else {
            &raw[..]
        };
        let digest = blake3::hash(slice).to_hex().to_string();
        bundle.push_str(&format!(
            "--- FILE: {name} (bytes={}, blake3={}) ---\n",
            slice.len(),
            &digest[..16]
        ));
        let text = String::from_utf8_lossy(slice);
        for line in text.lines() {
            let (clean, hits) = redact_sensitive_line(line);
            total_redactions += hits;
            bundle.push_str(&clean);
            bundle.push('\n');
        }
        bundle.push('\n');
    }

    let bundle_path = output_dir.join(format!("americasm-crash-bundle-{ts}.txt"));
    atomic_write(&bundle_path, bundle.as_bytes())?;

    Ok(CrashBundleReport {
        bundle_path,
        files_collected: candidates.len(),
        redactions_applied: total_redactions,
        total_bytes: bundle.len(),
    })
}
