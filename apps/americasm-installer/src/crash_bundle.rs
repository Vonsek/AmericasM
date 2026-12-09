//! Redacted crash & diagnostics bundle packager for `AmericasM-Setup --export-crash-bundle`.
//!
//! Security & SP Isolation guarantees:
//! - `#![deny(unsafe_code)]`, zero external archive dependencies.
//! - Collects ONLY multiplayer logs, VEH/crash logs, and diagnostics from `<target>/data-mp/`
//!   plus `%LOCALAPPDATA%\AmericasM\americasm.log` (NEVER reads or touches singleplayer
//!   `<target>/data/`).
//! - Redacts bearer/session tokens, secret keys, passwords, and public IPv4/IPv6 addresses before
//!   writing the single bundle file.

use std::fs;
use std::net::Ipv6Addr;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{
    DATA_MP_SUBDIR, InstallerError, SP_DATA_SUBDIR, atomic_write, ensure_outside_sp_data,
    guard_installer_safe_output_path, is_symlink_or_reparse_point, validate_target_dir,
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

/// Redacts sensitive secrets (tokens, keys, passwords) and public IPv4/IPv6 addresses from a log line.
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

    // 2. Redact public IPv6 literals first (so IPv4-mapped IPv6 like `::ffff:203.0.113.42`
    //    becomes a single `[REDACTED_IP]`, preserving `::1`, `::`, `fe80::/10`, and `fc00::/7`).
    let (v6_redacted, v6_hits) = redact_public_ipv6s(&out);
    count += v6_hits;

    // 3. Redact public IPv4 addresses (preserving loopback 127.x and private LAN ranges).
    let (ip_redacted, ip_hits) = redact_public_ipv4s(&v6_redacted);
    count += ip_hits;
    (ip_redacted, count)
}

fn redact_public_ipv6s(input: &str) -> (String, usize) {
    let mut out = String::with_capacity(input.len());
    let mut hits = 0usize;
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_hexdigit() || bytes[i] == b':' {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_hexdigit() || bytes[i] == b':' || bytes[i] == b'.')
            {
                i += 1;
            }
            let raw_token = &input[start..i];
            // Strip a single leading `:` (e.g. `peer:2001:db8::1`), but keep `::` (e.g. `::1`).
            let (lead, after_lead) = if raw_token.starts_with(':') && !raw_token.starts_with("::") {
                (":", &raw_token[1..])
            } else {
                ("", raw_token)
            };
            // Strip trailing `:` or `.` punctuation (preserving `::` if it's the whole address).
            let trim_end_len = after_lead.trim_end_matches([':', '.']).len();
            let (candidate, trail) = if after_lead.ends_with("::") {
                (after_lead, "")
            } else {
                (&after_lead[..trim_end_len], &after_lead[trim_end_len..])
            };

            if candidate.matches(':').count() >= 2
                && let Ok(addr) = candidate.parse::<Ipv6Addr>()
                && is_public_ipv6(addr)
            {
                out.push_str(lead);
                out.push_str("[REDACTED_IP]");
                out.push_str(trail);
                hits += 1;
            } else {
                out.push_str(raw_token);
            }
        } else {
            let ch = input[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    (out, hits)
}

fn is_public_ipv6(addr: Ipv6Addr) -> bool {
    if addr.is_loopback() || addr.is_unspecified() {
        return false;
    }
    if let Some(v4) = addr.to_ipv4_mapped() {
        return is_public_ipv4_octets(v4.octets());
    }
    let seg0 = addr.segments()[0];
    // Preserve link-local `fe80::/10` and unique-local private LAN `fc00::/7`.
    !((seg0 & 0xffc0) == 0xfe80 || (seg0 & 0xfe00) == 0xfc00)
}

fn is_public_ipv4_octets(octets: [u8; 4]) -> bool {
    let [a, b, _, _] = octets;
    let is_loopback = a == 127 || a == 0;
    let is_private = a == 10
        || (a == 192 && b == 168)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 169 && b == 254);
    !is_loopback && !is_private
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
    let [a, b, c, d] = [a, b, c, d];
    is_public_ipv4_octets([a, b, c, d])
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
/// `<target_dir>/data-mp/` plus `%LOCALAPPDATA%\AmericasM\americasm.log` into
/// `<output_dir>/americasm-crash-bundle-<ts>.txt`.
///
/// Permits any valid user-chosen `output_dir` (e.g. Desktop, Downloads, scratch) while
/// strictly rejecting Singleplayer `<target_dir>/data/` and `<game_dir>` paths.
/// Never reads or touches `<target_dir>/data/` (singleplayer saves).
pub fn export_redacted_crash_bundle(
    target_dir: &Path,
    output_dir: &Path,
) -> Result<CrashBundleReport, InstallerError> {
    let lad = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    export_redacted_crash_bundle_with_localappdata(target_dir, output_dir, lad.as_deref())
}

/// Deterministic variant of [`export_redacted_crash_bundle`] accepting an explicit
/// `local_app_data` directory (primarily for unit/integration tests).
pub fn export_redacted_crash_bundle_with_localappdata(
    target_dir: &Path,
    output_dir: &Path,
    local_app_data: Option<&Path>,
) -> Result<CrashBundleReport, InstallerError> {
    validate_target_dir(target_dir)?;
    guard_installer_safe_output_path(output_dir)?;

    // Extra defense-in-depth: if `output_dir` already exists or resolves inside `<target_dir>/data`,
    // hard-reject even if `target_dir` itself is mounted via a junction.
    if let Ok(canon_target) = fs::canonicalize(target_dir) {
        let canon_sp_data = fs::canonicalize(target_dir.join(SP_DATA_SUBDIR))
            .unwrap_or_else(|_| canon_target.join(SP_DATA_SUBDIR));
        if let Ok(canon_out) = fs::canonicalize(output_dir)
            && canon_out.starts_with(&canon_sp_data)
        {
            return Err(InstallerError::UnsafePath(
                "refusing to write crash bundle inside singleplayer data/ directory".to_owned(),
            ));
        }
    }

    fs::create_dir_all(output_dir)?;

    let data_mp = target_dir.join(DATA_MP_SUBDIR);
    let mut candidates: Vec<(String, PathBuf)> = Vec::new();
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
                candidates.push((name.to_owned(), path));
            }
        }
    }
    candidates.sort_by(|a, b| a.1.cmp(&b.1));

    // Also include `%LOCALAPPDATA%\AmericasM\americasm.log` when present (the primary
    // client lifecycle diagnostic log containing `[world_ready]`, `[lmp3_negotiated]`, etc.).
    if let Some(lad) = local_app_data
        && !lad.as_os_str().is_empty()
    {
        let lad_log = lad.join("AmericasM").join("americasm.log");
        if let Ok(emeta) = fs::symlink_metadata(&lad_log)
            && !is_symlink_or_reparse_point(&emeta)
            && emeta.is_file()
        {
            let lad_canon = fs::canonicalize(&lad_log).ok();
            let already_present = candidates.iter().any(|(_, existing)| {
                existing == &lad_log
                    || (lad_canon.is_some() && fs::canonicalize(existing).ok() == lad_canon)
            });
            if !already_present {
                candidates.push(("localappdata/AmericasM/americasm.log".to_owned(), lad_log));
            }
        }
    }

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
    for (label, path) in &candidates {
        let raw = fs::read(path).unwrap_or_default();
        let slice = if raw.len() > MAX_SINGLE_LOG_BYTES {
            &raw[raw.len() - MAX_SINGLE_LOG_BYTES..]
        } else {
            &raw[..]
        };
        let digest = blake3::hash(slice).to_hex().to_string();
        bundle.push_str(&format!(
            "--- FILE: {label} (bytes={}, blake3={}) ---\n",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_public_ipv6_while_preserving_loopback_and_link_local() {
        let (line1, hits1) =
            redact_sensitive_line("peer connected from [2001:4860:4860::8888]:30120");
        assert_eq!(hits1, 1);
        assert_eq!(line1, "peer connected from [[REDACTED_IP]]:30120");

        let (line2, hits2) = redact_sensitive_line("remote=2606:4700:4700::1111 ok");
        assert_eq!(hits2, 1);
        assert_eq!(line2, "remote=[REDACTED_IP] ok");

        let (line3, hits3) = redact_sensitive_line("mapped=::ffff:203.0.113.42");
        assert_eq!(hits3, 1);
        assert_eq!(line3, "mapped=[REDACTED_IP]");

        // Loopback `::1`, link-local `fe80::`, unique-local `fd00::`, and UTC timestamps are preserved.
        let (safe, safe_hits) = redact_sensitive_line(
            "[2026-12-09T08:07:51.123Z] local=::1 ll=fe80::1 ula=fd12:3456::1 mapped_lo=::ffff:127.0.0.1",
        );
        assert_eq!(safe_hits, 0);
        assert!(safe.contains("::1"));
        assert!(safe.contains("fe80::1"));
        assert!(safe.contains("fd12:3456::1"));
        assert!(safe.contains("08:07:51.123Z"));
    }

    #[test]
    fn external_output_dir_and_localappdata_log_capture_work_while_sp_data_rejected() {
        let base = std::env::temp_dir().join(format!(
            "americasm_crash_bundle_ext_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let target_dir = base.join("LarpGame");
        let data_mp = target_dir.join("data-mp");
        let sp_data = target_dir.join("data");
        let external_out = base.join("UserDesktop").join("CrashOut");
        let fake_lad = base.join("LocalAppData");
        let lad_dir = fake_lad.join("AmericasM");

        fs::create_dir_all(&data_mp).unwrap();
        fs::create_dir_all(&sp_data).unwrap();
        fs::create_dir_all(&lad_dir).unwrap();

        fs::write(
            data_mp.join("americasm_asi.log"),
            "mp_peer=2001:db8::42\n",
        )
        .unwrap();
        fs::write(
            lad_dir.join("americasm.log"),
            "[2026-12-09T08:00:00.000Z] [v3.0.0 proto=3] [lmp3_negotiated] mode=LMP3 peer=2606:4700:4700::1111\n",
        )
        .unwrap();

        // 1. External output directory outside `target_dir` MUST succeed.
        let report = export_redacted_crash_bundle_with_localappdata(
            &target_dir,
            &external_out,
            Some(&fake_lad),
        )
        .expect("external output dir must succeed");
        assert_eq!(report.files_collected, 2);
        assert!(report.bundle_path.starts_with(&external_out));
        let content = fs::read_to_string(&report.bundle_path).unwrap();
        assert!(content.contains("localappdata/AmericasM/americasm.log"));
        assert!(content.contains("[lmp3_negotiated]"));
        assert!(!content.contains("2606:4700:4700::1111"));
        assert!(!content.contains("2001:db8::42"));
        assert!(content.contains("[REDACTED_IP]"));

        // 2. SP `data\` output directory MUST still be hard-rejected!
        let sp_out = sp_data.join("bundles");
        assert!(
            export_redacted_crash_bundle_with_localappdata(&target_dir, &sp_out, Some(&fake_lad))
                .is_err(),
            "SP data\\ output dir must be hard-rejected"
        );
        assert!(!sp_out.exists());

        let _ = fs::remove_dir_all(&base);
    }
}
