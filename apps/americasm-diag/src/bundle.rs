//! Support-bundle collector (`collect_support_bundle`) and Red-Flag health analyzer (`analyze_runtime`).

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::DiagError;
use crate::recorder::{escape_json_str, list_session_files};
use crate::redact::{is_secret_file, redact_home_paths, redact_text};
use crate::sha256::sha256_file_hex;

/// Returns `true` if `meta` (from `fs::symlink_metadata`) represents a symlink or Windows
/// NTFS reparse point (junction / mount point / symlink).
fn is_symlink_or_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    let reparse_point = {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    };
    #[cfg(not(windows))]
    let reparse_point = false;
    meta.file_type().is_symlink() || reparse_point
}

/// Verifies `path` is a non-symlink regular file whose canonical path stays strictly inside `canon_root`.
fn is_confined_regular_file(canon_root: &Path, path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if is_symlink_or_reparse_point(&meta) || !meta.is_file() {
        return false;
    }
    fs::canonicalize(path).is_ok_and(|c| c.starts_with(canon_root))
}

/// Verifies `path` is a non-symlink directory whose canonical path stays strictly inside `canon_root`.
fn is_confined_dir(canon_root: &Path, path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if is_symlink_or_reparse_point(&meta) || !meta.is_dir() {
        return false;
    }
    fs::canonicalize(path).is_ok_and(|c| c.starts_with(canon_root))
}

/// Maximum bytes read from the tail of any single log/JSONL file during bundle collection.
const MAX_LOG_TAIL_BYTES: usize = 64 * 1024;

/// Maximum lines retained from the tail of any single log/JSONL file.
const MAX_LOG_TAIL_LINES: usize = 250;

/// Maximum flight-recorder segments collected into a support bundle.
const MAX_DIAG_SEGMENTS_COLLECTED: usize = 4;

/// SQLite WAL size threshold (64 MiB) flagged as a checkpoint stall warning.
const WAL_RED_FLAG_BYTES: u64 = 64 * 1024 * 1024;

/// Binary file hash entry inside a collected support bundle.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BinaryHashEntry {
    pub rel_path: String,
    pub size_bytes: u64,
    pub sha256: String,
}

/// Sanitized (secret-redacted) config file snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SanitizedFileEntry {
    pub rel_path: String,
    pub content: String,
}

/// Tail excerpt of a log or JSONL file (secret-redacted).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LogTailEntry {
    pub rel_path: String,
    pub total_bytes: u64,
    pub tail_lines: Vec<String>,
}

/// SQLite database + WAL/SHM metadata entry (sizes & presence only, zero row data).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SqliteWalInfo {
    pub rel_path: String,
    pub db_bytes: u64,
    pub wal_present: bool,
    pub wal_bytes: u64,
    pub shm_present: bool,
    pub shm_bytes: u64,
}

/// Singleplayer `data/` file BLAKE3 manifest entry (read-only verification of SP save isolation).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpDataManifestEntry {
    pub rel_path: String,
    pub size_bytes: u64,
    pub blake3: String,
}

/// Complete redacted support bundle collected from a runtime directory.
#[derive(Clone, Debug, Default)]
pub struct SupportBundle {
    pub collected_at_unix_ms: u64,
    pub runtime_dir: String,
    pub binaries: Vec<BinaryHashEntry>,
    pub configs: Vec<SanitizedFileEntry>,
    pub log_tails: Vec<LogTailEntry>,
    pub sqlite_wals: Vec<SqliteWalInfo>,
    pub sp_data_manifest: Vec<SpDataManifestEntry>,
    pub skipped_secret_files: Vec<String>,
}

impl SupportBundle {
    /// Serializes the support bundle as clean, formatted JSON.
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(4096);
        out.push_str("{\n");
        out.push_str(&format!(
            "  \"collected_at_unix_ms\": {},\n",
            self.collected_at_unix_ms
        ));
        out.push_str(&format!(
            "  \"runtime_dir\": \"{}\",\n",
            escape_json_str(&self.runtime_dir)
        ));

        // binaries
        out.push_str("  \"binaries\": [\n");
        for (i, b) in self.binaries.iter().enumerate() {
            let comma = if i + 1 < self.binaries.len() { "," } else { "" };
            out.push_str(&format!(
                "    {{\"path\": \"{}\", \"size_bytes\": {}, \"sha256\": \"{}\"}}{comma}\n",
                escape_json_str(&b.rel_path),
                b.size_bytes,
                b.sha256
            ));
        }
        out.push_str("  ],\n");

        // configs
        out.push_str("  \"configs\": [\n");
        for (i, c) in self.configs.iter().enumerate() {
            let comma = if i + 1 < self.configs.len() { "," } else { "" };
            out.push_str(&format!(
                "    {{\"path\": \"{}\", \"content\": \"{}\"}}{comma}\n",
                escape_json_str(&c.rel_path),
                escape_json_str(&c.content)
            ));
        }
        out.push_str("  ],\n");

        // log_tails
        out.push_str("  \"log_tails\": [\n");
        for (i, l) in self.log_tails.iter().enumerate() {
            let comma = if i + 1 < self.log_tails.len() {
                ","
            } else {
                ""
            };
            out.push_str(&format!(
                "    {{\"path\": \"{}\", \"total_bytes\": {}, \"lines\": [",
                escape_json_str(&l.rel_path),
                l.total_bytes
            ));
            for (li, line) in l.tail_lines.iter().enumerate() {
                if li > 0 {
                    out.push_str(", ");
                }
                out.push('"');
                out.push_str(&escape_json_str(line));
                out.push('"');
            }
            out.push_str(&format!("]}}{comma}\n"));
        }
        out.push_str("  ],\n");

        // sqlite_wals
        out.push_str("  \"sqlite_wals\": [\n");
        for (i, w) in self.sqlite_wals.iter().enumerate() {
            let comma = if i + 1 < self.sqlite_wals.len() {
                ","
            } else {
                ""
            };
            out.push_str(&format!(
                "    {{\"path\": \"{}\", \"db_bytes\": {}, \"wal_present\": {}, \"wal_bytes\": {}, \"shm_present\": {}, \"shm_bytes\": {}}}{comma}\n",
                escape_json_str(&w.rel_path),
                w.db_bytes,
                w.wal_present,
                w.wal_bytes,
                w.shm_present,
                w.shm_bytes
            ));
        }
        out.push_str("  ],\n");

        // sp_data_manifest
        out.push_str("  \"sp_data_manifest\": [\n");
        for (i, s) in self.sp_data_manifest.iter().enumerate() {
            let comma = if i + 1 < self.sp_data_manifest.len() {
                ","
            } else {
                ""
            };
            out.push_str(&format!(
                "    {{\"path\": \"{}\", \"size_bytes\": {}, \"blake3\": \"{}\"}}{comma}\n",
                escape_json_str(&s.rel_path),
                s.size_bytes,
                s.blake3
            ));
        }
        out.push_str("  ],\n");

        // skipped_secret_files
        out.push_str("  \"skipped_secret_files\": [");
        for (i, s) in self.skipped_secret_files.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push('"');
            out.push_str(&escape_json_str(s));
            out.push('"');
        }
        out.push_str("]\n}\n");
        out
    }

    /// Renders the support bundle as a human-readable plain-text report.
    pub fn to_text(&self) -> String {
        let mut out = String::with_capacity(4096);
        out.push_str("=== AmericasM Diagnostics Support Bundle ===\n");
        out.push_str(&format!(
            "Collected At (Unix ms): {}\n",
            self.collected_at_unix_ms
        ));
        out.push_str(&format!("Runtime Dir: {}\n\n", self.runtime_dir));

        out.push_str(&format!("[Binaries ({})]\n", self.binaries.len()));
        for b in &self.binaries {
            out.push_str(&format!(
                "  {}  {} bytes  SHA256={}\n",
                b.rel_path, b.size_bytes, b.sha256
            ));
        }
        out.push('\n');

        out.push_str(&format!("[SQLite WALs ({})]\n", self.sqlite_wals.len()));
        for w in &self.sqlite_wals {
            out.push_str(&format!(
                "  {}  db={}B  wal={} ({}B)  shm={} ({}B)\n",
                w.rel_path, w.db_bytes, w.wal_present, w.wal_bytes, w.shm_present, w.shm_bytes
            ));
        }
        out.push('\n');

        out.push_str(&format!(
            "[SP data/ BLAKE3 Manifest ({})]\n",
            self.sp_data_manifest.len()
        ));
        for s in &self.sp_data_manifest {
            out.push_str(&format!(
                "  {}  {} bytes  BLAKE3={}\n",
                s.rel_path, s.size_bytes, s.blake3
            ));
        }
        out.push('\n');

        out.push_str(&format!(
            "[Skipped Secret Files ({})]\n",
            self.skipped_secret_files.len()
        ));
        for s in &self.skipped_secret_files {
            out.push_str(&format!("  {s} (excluded)\n"));
        }
        out.push('\n');

        out.push_str(&format!("[Sanitized Configs ({})]\n", self.configs.len()));
        for c in &self.configs {
            out.push_str(&format!("--- {} ---\n{}\n", c.rel_path, c.content));
        }

        out.push_str(&format!("[Log Tails ({})]\n", self.log_tails.len()));
        for l in &self.log_tails {
            out.push_str(&format!(
                "--- {} ({} bytes total, {} tail lines) ---\n",
                l.rel_path,
                l.total_bytes,
                l.tail_lines.len()
            ));
            for line in &l.tail_lines {
                out.push_str(line);
                out.push('\n');
            }
        }
        out
    }
}

/// Collects a fully redacted support bundle from `runtime_dir` (read-only).
pub fn collect_support_bundle(runtime_dir: &Path) -> Result<SupportBundle, DiagError> {
    if !runtime_dir.is_dir() {
        return Err(DiagError::RuntimeDirNotFound(runtime_dir.to_path_buf()));
    }
    let canon_root = fs::canonicalize(runtime_dir)?;

    let mut bundle = SupportBundle {
        collected_at_unix_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
        runtime_dir: redact_home_paths(&runtime_dir.display().to_string()),
        ..SupportBundle::default()
    };

    // 1. Scan binaries (*.exe, *.dll, *.asi) in runtime_dir and runtime_dir/mods.
    let bin_dirs = [runtime_dir.to_path_buf(), runtime_dir.join("mods")];
    for dir in &bin_dirs {
        if !is_confined_dir(&canon_root, dir) {
            continue;
        }
        if let Ok(rd) = fs::read_dir(dir) {
            for entry in rd.flatten() {
                let path = entry.path();
                if !is_confined_regular_file(&canon_root, &path) {
                    continue;
                }
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase);
                if matches!(ext.as_deref(), Some("exe" | "dll" | "asi"))
                    && let Ok(sha256) = sha256_file_hex(&path)
                {
                    let size_bytes = fs::symlink_metadata(&path).map(|m| m.len()).unwrap_or(0);
                    bundle.binaries.push(BinaryHashEntry {
                        rel_path: rel_slash(runtime_dir, &path),
                        size_bytes,
                        sha256,
                    });
                }
            }
        }
    }
    bundle.binaries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

    // 2. Scan for secret files (record names only, NEVER read contents!) and sanitized configs.
    let scan_roots = [runtime_dir.to_path_buf(), runtime_dir.join("data-mp")];
    let config_names = [
        "multiplayer.ini",
        "server.cfg",
        "server.toml",
        "larp.ini",
        "known_servers.json",
        "settings.ini",
    ];
    let log_names = ["crashes.log", "asi-crash.log", "admin_audit.jsonl"];

    for dir in &scan_roots {
        if !is_confined_dir(&canon_root, dir) {
            continue;
        }
        if let Ok(rd) = fs::read_dir(dir) {
            for entry in rd.flatten() {
                let path = entry.path();
                if !is_confined_regular_file(&canon_root, &path) {
                    continue;
                }
                let rel = rel_slash(runtime_dir, &path);
                if is_secret_file(&path) {
                    bundle.skipped_secret_files.push(rel);
                    continue;
                }
                let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                let lc = fname.to_ascii_lowercase();

                if config_names.contains(&lc.as_str()) {
                    if let Ok(raw) = read_bounded_utf8(&path, 256 * 1024) {
                        bundle.configs.push(SanitizedFileEntry {
                            rel_path: rel,
                            content: redact_text(&raw),
                        });
                    }
                } else if log_names.contains(&lc.as_str()) {
                    if let Ok(tail) = read_redacted_log_tail(&path, &rel) {
                        bundle.log_tails.push(tail);
                    }
                } else if matches!(
                    path.extension()
                        .and_then(|e| e.to_str())
                        .map(str::to_ascii_lowercase)
                        .as_deref(),
                    Some("db" | "sqlite" | "sqlite3")
                ) {
                    let db_bytes = fs::symlink_metadata(&path).map(|m| m.len()).unwrap_or(0);
                    let wal_path = append_os_suffix(&path, "-wal");
                    let shm_path = append_os_suffix(&path, "-shm");
                    let (wal_present, wal_bytes) = file_presence_size(&canon_root, &wal_path);
                    let (shm_present, shm_bytes) = file_presence_size(&canon_root, &shm_path);
                    bundle.sqlite_wals.push(SqliteWalInfo {
                        rel_path: rel,
                        db_bytes,
                        wal_present,
                        wal_bytes,
                        shm_present,
                        shm_bytes,
                    });
                }
            }
        }
    }

    // 3. Collect tails of most recent flight-recorder segments in `data-mp/diag/*.jsonl`.
    let diag_dir = runtime_dir.join("data-mp").join("diag");
    if is_confined_dir(&canon_root, &diag_dir)
        && let Ok(sessions) = list_session_files(&diag_dir)
    {
        let start = sessions.len().saturating_sub(MAX_DIAG_SEGMENTS_COLLECTED);
        for (path, _) in &sessions[start..] {
            if !is_confined_regular_file(&canon_root, path) {
                continue;
            }
            let rel = rel_slash(runtime_dir, path);
            if let Ok(tail) = read_redacted_log_tail(path, &rel) {
                bundle.log_tails.push(tail);
            }
        }
    }

    // 4. Read-only BLAKE3 manifest of SP `data/` directory (proves SP save isolation!).
    let sp_data_dir = runtime_dir.join("data");
    if is_confined_dir(&canon_root, &sp_data_dir) {
        collect_sp_data_manifest(
            &canon_root,
            runtime_dir,
            &sp_data_dir,
            &mut bundle.sp_data_manifest,
        )?;
    }

    bundle.configs.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    bundle.log_tails.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    bundle
        .sqlite_wals
        .sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    bundle
        .sp_data_manifest
        .sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    bundle.skipped_secret_files.sort();
    bundle.skipped_secret_files.dedup();

    Ok(bundle)
}

/// Writes `bundle` to `out_path` (formatted as plain text for `.txt`, JSON otherwise).
pub fn write_bundle(bundle: &SupportBundle, out_path: &Path) -> Result<(), DiagError> {
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let is_txt = out_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("txt"));
    let body = if is_txt {
        bundle.to_text()
    } else {
        bundle.to_json()
    };
    fs::write(out_path, body)?;
    Ok(())
}

/// Severity of a detected diagnostic red flag.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Severity {
    Warning,
    Critical,
}

impl Severity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Warning => "WARN",
            Self::Critical => "CRITICAL",
        }
    }
}

/// Structured red-flag finding produced by [`analyze_runtime`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RedFlag {
    pub severity: Severity,
    pub category: String,
    pub count: u64,
    pub summary: String,
}

/// Aggregated metrics and red-flag verdict produced by [`analyze_runtime`].
#[derive(Clone, Debug, Default)]
pub struct HealthReport {
    pub runtime_dir: String,
    pub diag_events_parsed: u64,
    pub crash_entries: u64,
    pub vq_calls_total: u64,
    pub interp_snaps_total: u64,
    pub max_rtt_ms: u32,
    pub max_loss_pct_x100: u32,
    pub max_jitter_ms_x100: u32,
    pub min_fps_1pct_low_x100: Option<u32>,
    pub max_frame_total_ms_x100: u32,
    pub lua_watchdog_aborts: u64,
    pub max_lua_ms_x100: u32,
    pub tofu_mismatches: u64,
    pub max_wal_bytes: u64,
    pub red_flags: Vec<RedFlag>,
}

impl HealthReport {
    /// Returns `true` if zero red flags were detected (`exit code 0`).
    pub fn is_healthy(&self) -> bool {
        self.red_flags.is_empty()
    }

    /// Formats a clean plain-English Red-Flag Health Summary for console output.
    pub fn format_summary(&self) -> String {
        let mut out = String::new();
        let status = if self.is_healthy() {
            "HEALTHY (0 red flags)"
        } else {
            "RED FLAGS DETECTED"
        };
        out.push_str(&format!("=== AmericasM Health Summary: {status} ===\n"));
        out.push_str(&format!("Runtime Dir: {}\n", self.runtime_dir));
        out.push_str(&format!(
            "Telemetry Events: {} | Crashes: {} | VQ Calls: {} | Interp Snaps: {}\n",
            self.diag_events_parsed,
            self.crash_entries,
            self.vq_calls_total,
            self.interp_snaps_total
        ));
        out.push_str(&format!(
            "Max RTT: {} ms | Max Loss: {:.2}% | Max Jitter: {:.2} ms | Lua Watchdog Aborts: {} | TOFU Mismatches: {}\n",
            self.max_rtt_ms,
            f64::from(self.max_loss_pct_x100) / 100.0,
            f64::from(self.max_jitter_ms_x100) / 100.0,
            self.lua_watchdog_aborts,
            self.tofu_mismatches,
        ));
        if let Some(low) = self.min_fps_1pct_low_x100 {
            out.push_str(&format!(
                "Min 1% Low FPS: {:.2} | Max Tick Total: {:.2} ms | Max Lua Tick: {:.2} ms | Max WAL: {} B\n",
                f64::from(low) / 100.0,
                f64::from(self.max_frame_total_ms_x100) / 100.0,
                f64::from(self.max_lua_ms_x100) / 100.0,
                self.max_wal_bytes,
            ));
        }

        if self.red_flags.is_empty() {
            out.push_str("\nNo anomalies detected.\n");
        } else {
            out.push_str(&format!("\nRed Flags ({}):\n", self.red_flags.len()));
            for flag in &self.red_flags {
                out.push_str(&format!(
                    "  [{}] {}: {} (count={})\n",
                    flag.severity.as_str(),
                    flag.category,
                    flag.summary,
                    flag.count
                ));
            }
        }
        out
    }

    /// Formats the health summary as JSON for CI/QA automation.
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        out.push_str("{\n");
        out.push_str(&format!("  \"healthy\": {},\n", self.is_healthy()));
        out.push_str(&format!(
            "  \"runtime_dir\": \"{}\",\n",
            escape_json_str(&self.runtime_dir)
        ));
        out.push_str(&format!(
            "  \"diag_events_parsed\": {},\n",
            self.diag_events_parsed
        ));
        out.push_str(&format!("  \"crash_entries\": {},\n", self.crash_entries));
        out.push_str(&format!("  \"vq_calls_total\": {},\n", self.vq_calls_total));
        out.push_str(&format!(
            "  \"interp_snaps_total\": {},\n",
            self.interp_snaps_total
        ));
        out.push_str(&format!("  \"max_rtt_ms\": {},\n", self.max_rtt_ms));
        out.push_str(&format!(
            "  \"lua_watchdog_aborts\": {},\n",
            self.lua_watchdog_aborts
        ));
        out.push_str(&format!(
            "  \"tofu_mismatches\": {},\n",
            self.tofu_mismatches
        ));
        out.push_str(&format!("  \"max_wal_bytes\": {},\n", self.max_wal_bytes));
        out.push_str("  \"red_flags\": [\n");
        for (i, f) in self.red_flags.iter().enumerate() {
            let comma = if i + 1 < self.red_flags.len() {
                ","
            } else {
                ""
            };
            out.push_str(&format!(
                "    {{\"severity\": \"{}\", \"category\": \"{}\", \"count\": {}, \"summary\": \"{}\"}}{comma}\n",
                f.severity.as_str(),
                escape_json_str(&f.category),
                f.count,
                escape_json_str(&f.summary)
            ));
        }
        out.push_str("  ]\n}\n");
        out
    }
}

/// Analyzes crash logs, audit logs, SQLite WAL files, and `data-mp/diag/*.jsonl` flight-recorder
/// sessions in `runtime_dir`, producing a [`HealthReport`] with concrete red flags.
pub fn analyze_runtime(runtime_dir: &Path) -> Result<HealthReport, DiagError> {
    if !runtime_dir.is_dir() {
        return Err(DiagError::RuntimeDirNotFound(runtime_dir.to_path_buf()));
    }
    let canon_root = fs::canonicalize(runtime_dir)?;

    let mut report = HealthReport {
        runtime_dir: redact_home_paths(&runtime_dir.display().to_string()),
        ..HealthReport::default()
    };

    let mut high_rtt_samples = 0u64;
    let mut high_loss_samples = 0u64;
    let mut high_jitter_samples = 0u64;
    let mut snap_spike_samples = 0u64;
    let mut low_fps_samples = 0u64;
    let mut slow_frame_samples = 0u64;
    let mut lua_spike_samples = 0u64;

    // 1. Inspect crash logs in root and data-mp/.
    let crash_files = [
        runtime_dir.join("crashes.log"),
        runtime_dir.join("asi-crash.log"),
        runtime_dir.join("data-mp").join("crashes.log"),
        runtime_dir.join("data-mp").join("asi-crash.log"),
    ];
    for cf in &crash_files {
        if !is_confined_regular_file(&canon_root, cf) {
            continue;
        }
        if let Ok(text) = read_bounded_utf8(cf, 512 * 1024) {
            for line in text.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let lc = trimmed.to_ascii_lowercase();
                if lc.contains("fatal")
                    || lc.contains("exception=")
                    || lc.contains("status_access_violation")
                    || lc.contains("status_stack_overflow")
                    || lc.contains("panicked at")
                    || lc.contains("segfault")
                    || lc.contains("crash")
                {
                    report.crash_entries = report.crash_entries.saturating_add(1);
                }
                check_text_anomalies(&lc, &mut report);
            }
        }
    }

    // 2. Inspect audit / runtime logs for TOFU mismatches, Lua watchdog aborts, and panics.
    let extra_logs = [
        runtime_dir.join("admin_audit.jsonl"),
        runtime_dir.join("data-mp").join("admin_audit.jsonl"),
        runtime_dir.join("larp.log"),
        runtime_dir.join("server.log"),
    ];
    for lf in &extra_logs {
        if !is_confined_regular_file(&canon_root, lf) {
            continue;
        }
        if let Ok(text) = read_bounded_utf8(lf, 512 * 1024) {
            for line in text.lines() {
                let lc = line.to_ascii_lowercase();
                check_text_anomalies(&lc, &mut report);
            }
        }
    }

    // 3. Parse all `data-mp/diag/session-*.jsonl` flight-recorder segments.
    let diag_dir = runtime_dir.join("data-mp").join("diag");
    if is_confined_dir(&canon_root, &diag_dir)
        && let Ok(sessions) = list_session_files(&diag_dir)
    {
        for (path, _) in sessions {
            if !is_confined_regular_file(&canon_root, &path) {
                continue;
            }
            if let Ok(text) = read_bounded_utf8(&path, 4 * 1024 * 1024) {
                for line in text.lines() {
                    let trimmed = line.trim();
                    if !trimmed.starts_with('{') {
                        continue;
                    }
                    let fields = parse_flat_json_object(trimmed);
                    let Some(ev_type) = fields.get("type").map(String::as_str) else {
                        continue;
                    };
                    report.diag_events_parsed = report.diag_events_parsed.saturating_add(1);

                    match ev_type {
                        "frame_stats" => {
                            if let Some(vq) = parse_u64(&fields, "vq_calls") {
                                report.vq_calls_total = report.vq_calls_total.saturating_add(vq);
                            }
                            if let Some(low) = parse_f64(&fields, "fps_1pct_low")
                                && low > 0.0
                            {
                                let x100 = (low * 100.0).round() as u32;
                                report.min_fps_1pct_low_x100 = Some(
                                    report
                                        .min_fps_1pct_low_x100
                                        .map_or(x100, |prev| prev.min(x100)),
                                );
                                if low < 20.0 {
                                    low_fps_samples += 1;
                                }
                            }
                            if let Some(tot) = parse_f64(&fields, "total_ms") {
                                let x100 = (tot * 100.0).round() as u32;
                                report.max_frame_total_ms_x100 =
                                    report.max_frame_total_ms_x100.max(x100);
                                if tot >= 50.0 {
                                    slow_frame_samples += 1;
                                }
                            }
                        }
                        "net_stats" => {
                            if let Some(rtt) = parse_u64(&fields, "rtt_ms") {
                                let rtt32 = rtt.min(u64::from(u32::MAX)) as u32;
                                report.max_rtt_ms = report.max_rtt_ms.max(rtt32);
                                if rtt >= 200 {
                                    high_rtt_samples += 1;
                                }
                            }
                            if let Some(loss) = parse_f64(&fields, "loss_pct") {
                                let x100 = (loss.max(0.0) * 100.0).round() as u32;
                                report.max_loss_pct_x100 = report.max_loss_pct_x100.max(x100);
                                if loss >= 5.0 {
                                    high_loss_samples += 1;
                                }
                            }
                            if let Some(jitter) = parse_f64(&fields, "jitter_ms") {
                                let x100 = (jitter.max(0.0) * 100.0).round() as u32;
                                report.max_jitter_ms_x100 = report.max_jitter_ms_x100.max(x100);
                                if jitter >= 50.0 {
                                    high_jitter_samples += 1;
                                }
                            }
                            if let Some(snaps) = parse_u64(&fields, "interp_snaps") {
                                report.interp_snaps_total =
                                    report.interp_snaps_total.saturating_add(snaps);
                                if snaps >= 5 {
                                    snap_spike_samples += 1;
                                }
                            }
                        }
                        "lua_tick" => {
                            if let Some(aborts) = parse_u64(&fields, "watchdog_aborts") {
                                report.lua_watchdog_aborts =
                                    report.lua_watchdog_aborts.saturating_add(aborts);
                            }
                            if let Some(ms) = parse_f64(&fields, "ms_per_tick") {
                                let x100 = (ms.max(0.0) * 100.0).round() as u32;
                                report.max_lua_ms_x100 = report.max_lua_ms_x100.max(x100);
                                if ms >= 2.0 {
                                    lua_spike_samples += 1;
                                }
                            }
                        }
                        "sqlite_wal" => {
                            if let Some(wb) = parse_u64(&fields, "wal_bytes") {
                                report.max_wal_bytes = report.max_wal_bytes.max(wb);
                            }
                        }
                        "crash_marker" => {
                            report.crash_entries = report.crash_entries.saturating_add(1);
                        }
                        "custom" => {
                            let lc = trimmed.to_ascii_lowercase();
                            check_text_anomalies(&lc, &mut report);
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    // 4. Check live SQLite WAL files on disk.
    for dir in [runtime_dir.to_path_buf(), runtime_dir.join("data-mp")] {
        if !is_confined_dir(&canon_root, &dir) {
            continue;
        }
        if let Ok(rd) = fs::read_dir(&dir) {
            for entry in rd.flatten() {
                let path = entry.path();
                if is_confined_regular_file(&canon_root, &path)
                    && let Some(name) = path.file_name().and_then(|s| s.to_str())
                    && name.to_ascii_lowercase().ends_with("-wal")
                    && let Ok(meta) = fs::symlink_metadata(&path)
                {
                    report.max_wal_bytes = report.max_wal_bytes.max(meta.len());
                }
            }
        }
    }

    // 5. Materialize deterministic Red Flags.
    if report.crash_entries > 0 {
        report.red_flags.push(RedFlag {
            severity: Severity::Critical,
            category: "crash".to_owned(),
            count: report.crash_entries,
            summary: format!(
                "{} fatal crash/exception record(s) detected",
                report.crash_entries
            ),
        });
    }
    if report.vq_calls_total > 0 {
        report.red_flags.push(RedFlag {
            severity: Severity::Critical,
            category: "vq_calls".to_owned(),
            count: report.vq_calls_total,
            summary: format!(
                "Zero-VQ regression: {} VirtualQuery call(s) recorded on hot tick path",
                report.vq_calls_total
            ),
        });
    }
    if report.lua_watchdog_aborts > 0 {
        report.red_flags.push(RedFlag {
            severity: Severity::Critical,
            category: "lua_watchdog".to_owned(),
            count: report.lua_watchdog_aborts,
            summary: format!(
                "{} Lua script watchdog abort(s) / quarantine event(s)",
                report.lua_watchdog_aborts
            ),
        });
    }
    if report.tofu_mismatches > 0 {
        report.red_flags.push(RedFlag {
            severity: Severity::Critical,
            category: "tofu_mismatch".to_owned(),
            count: report.tofu_mismatches,
            summary: format!(
                "{} TOFU server public-key mismatch event(s) detected",
                report.tofu_mismatches
            ),
        });
    }
    if snap_spike_samples > 0 || report.interp_snaps_total >= 20 {
        report.red_flags.push(RedFlag {
            severity: Severity::Warning,
            category: "desync_snaps".to_owned(),
            count: report.interp_snaps_total,
            summary: format!(
                "Desync/interp snap spike: {} total snap(s) across {} spike sample(s)",
                report.interp_snaps_total, snap_spike_samples
            ),
        });
    }
    if high_rtt_samples > 0 || high_loss_samples > 0 || high_jitter_samples > 0 {
        report.red_flags.push(RedFlag {
            severity: Severity::Warning,
            category: "network_degraded".to_owned(),
            count: high_rtt_samples + high_loss_samples + high_jitter_samples,
            summary: format!(
                "Degraded network: max RTT {} ms, max loss {:.2}%, max jitter {:.2} ms",
                report.max_rtt_ms,
                f64::from(report.max_loss_pct_x100) / 100.0,
                f64::from(report.max_jitter_ms_x100) / 100.0,
            ),
        });
    }
    if lua_spike_samples > 0 {
        report.red_flags.push(RedFlag {
            severity: Severity::Warning,
            category: "lua_tick_spike".to_owned(),
            count: lua_spike_samples,
            summary: format!(
                "Lua script tick exceeded 2.0 ms budget ({} spike(s), peak {:.2} ms)",
                lua_spike_samples,
                f64::from(report.max_lua_ms_x100) / 100.0
            ),
        });
    }
    if low_fps_samples > 0 || slow_frame_samples > 0 {
        report.red_flags.push(RedFlag {
            severity: Severity::Warning,
            category: "frame_stutter".to_owned(),
            count: low_fps_samples + slow_frame_samples,
            summary: format!(
                "Frame stutter detected (low-FPS samples={}, >=50ms tick samples={}, peak {:.2} ms)",
                low_fps_samples,
                slow_frame_samples,
                f64::from(report.max_frame_total_ms_x100) / 100.0
            ),
        });
    }
    if report.max_wal_bytes >= WAL_RED_FLAG_BYTES {
        report.red_flags.push(RedFlag {
            severity: Severity::Warning,
            category: "sqlite_wal_growth".to_owned(),
            count: 1,
            summary: format!(
                "SQLite WAL reached {} bytes (>= 64 MiB checkpoint threshold)",
                report.max_wal_bytes
            ),
        });
    }

    Ok(report)
}

fn check_text_anomalies(lc: &str, report: &mut HealthReport) {
    if (lc.contains("tofu") && lc.contains("mismatch"))
        || lc.contains("public key mismatch")
        || (lc.contains("known_servers") && lc.contains("mismatch"))
    {
        report.tofu_mismatches = report.tofu_mismatches.saturating_add(1);
    }
    if (lc.contains("lua") && lc.contains("watchdog"))
        || lc.contains("watchdog abort")
        || lc.contains("vm quarantined")
    {
        report.lua_watchdog_aborts = report.lua_watchdog_aborts.saturating_add(1);
    }
}

fn collect_sp_data_manifest(
    canon_root: &Path,
    runtime_dir: &Path,
    dir: &Path,
    out: &mut Vec<SpDataManifestEntry>,
) -> Result<(), DiagError> {
    for entry in fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        if is_confined_dir(canon_root, &path) {
            collect_sp_data_manifest(canon_root, runtime_dir, &path, out)?;
        } else if is_confined_regular_file(canon_root, &path) {
            let blake3 = blake3_file_hex(&path)?;
            let size_bytes = fs::symlink_metadata(&path).map(|m| m.len()).unwrap_or(0);
            out.push(SpDataManifestEntry {
                rel_path: rel_slash(runtime_dir, &path),
                size_bytes,
                blake3,
            });
        }
    }
    Ok(())
}

fn blake3_file_hex(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn read_bounded_utf8(path: &Path, max_bytes: usize) -> io::Result<String> {
    let file = File::open(path)?;
    let meta_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let to_read = (meta_len as usize).min(max_bytes);
    let mut buf = Vec::with_capacity(to_read);
    file.take(max_bytes as u64).read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn read_redacted_log_tail(path: &Path, rel_path: &str) -> io::Result<LogTailEntry> {
    let mut file = File::open(path)?;
    let total_bytes = file.metadata()?.len();
    let mut raw = Vec::new();
    if total_bytes > MAX_LOG_TAIL_BYTES as u64 {
        use std::io::{Seek, SeekFrom};
        file.seek(SeekFrom::End(-(MAX_LOG_TAIL_BYTES as i64)))?;
    }
    // Strictly bound read bytes even if the log file grows concurrently during collection.
    file.by_ref()
        .take(MAX_LOG_TAIL_BYTES as u64)
        .read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw);
    // Redact the ENTIRE multi-line buffer before splitting lines so multi-line PEM private keys
    // inside logs are completely stripped!
    let redacted = redact_text(&text);
    let mut lines: Vec<String> = redacted.lines().map(str::to_owned).collect();
    if lines.len() > MAX_LOG_TAIL_LINES {
        lines.drain(..lines.len() - MAX_LOG_TAIL_LINES);
    }
    Ok(LogTailEntry {
        rel_path: rel_path.to_owned(),
        total_bytes,
        tail_lines: lines,
    })
}

fn rel_slash(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn append_os_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn file_presence_size(canon_root: &Path, path: &Path) -> (bool, u64) {
    if !is_confined_regular_file(canon_root, path) {
        return (false, 0);
    }
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => (true, m.len()),
        _ => (false, 0),
    }
}

/// Minimal zero-dependency parser for flat single-line JSON objects emitted by [`FlightRecorder`].
fn parse_flat_json_object(line: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let (key, next_i) = read_json_string(line, i);
            let mut colon = next_i;
            while colon < bytes.len() && bytes[colon].is_ascii_whitespace() {
                colon += 1;
            }
            if colon < bytes.len() && bytes[colon] == b':' {
                let mut val_start = colon + 1;
                while val_start < bytes.len() && bytes[val_start].is_ascii_whitespace() {
                    val_start += 1;
                }
                if val_start < bytes.len() {
                    if bytes[val_start] == b'"' {
                        let (val, after_val) = read_json_string(line, val_start);
                        out.insert(key, val);
                        i = after_val;
                        continue;
                    } else {
                        let mut val_end = val_start;
                        while val_end < bytes.len()
                            && !matches!(bytes[val_end], b',' | b'}' | b' ' | b'\t')
                        {
                            val_end += 1;
                        }
                        out.insert(key, line[val_start..val_end].to_owned());
                        i = val_end;
                        continue;
                    }
                }
            }
            i = next_i;
        } else {
            i += 1;
        }
    }
    out
}

fn read_json_string(s: &str, open_quote: usize) -> (String, usize) {
    let bytes = s.as_bytes();
    let mut i = open_quote + 1;
    let mut out = String::new();
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1] as char;
            match next {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                other => out.push(other),
            }
            i += 2;
            continue;
        }
        if bytes[i] == b'"' {
            return (out, i + 1);
        }
        let ch = s[i..].chars().next().expect("valid utf8");
        out.push(ch);
        i += ch.len_utf8();
    }
    (out, bytes.len())
}

fn parse_u64(fields: &BTreeMap<String, String>, key: &str) -> Option<u64> {
    fields.get(key)?.parse::<u64>().ok()
}

fn parse_f64(fields: &BTreeMap<String, String>, key: &str) -> Option<f64> {
    fields
        .get(key)?
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
}
