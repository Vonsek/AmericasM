//! Bounded JSONL telemetry ring writer (`FlightRecorder`) rotated under `data-mp/diag/session-*.jsonl`.
//!
//! Enforces a strict total directory byte cap (default **4 MiB**) across rotated session files
//! so telemetry can run continuously in client, server, or QA harnesses without unbounded disk growth.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Default maximum total size across all rotated `session-*.jsonl` files (4 MiB).
pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 4 * 1024 * 1024;

/// Default maximum size of a single active `session-*.jsonl` file before rotating (1 MiB).
pub const DEFAULT_MAX_FILE_BYTES: u64 = 1024 * 1024;

/// Computed frame-rate summary percentiles (`p50`, `p95`, `p99`, and `1% low`).
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct FpsSummary {
    pub p50: f32,
    pub p95: f32,
    pub p99: f32,
    pub one_percent_low: f32,
}

/// Computes `p50`, `p95`, `p99`, and `1% low` FPS from a slice of frame durations in milliseconds.
pub fn compute_fps_percentiles(frame_times_ms: &[f32]) -> FpsSummary {
    let mut valid: Vec<f32> = frame_times_ms
        .iter()
        .copied()
        .filter(|ms| ms.is_finite() && *ms > 0.0)
        .collect();
    if valid.is_empty() {
        return FpsSummary::default();
    }
    valid.sort_by(f32::total_cmp);

    let at_pct = |pct: f32| -> f32 {
        let idx = ((valid.len() - 1) as f32 * pct).round() as usize;
        let ms = valid[idx.min(valid.len() - 1)];
        1000.0 / ms
    };

    // 1% low FPS = average frame rate of the slowest 1% frames (at least 1 frame).
    let slow_count = (valid.len() / 100).max(1);
    let slow_slice = &valid[valid.len() - slow_count..];
    let slow_avg_ms = slow_slice.iter().sum::<f32>() / (slow_count as f32);

    FpsSummary {
        p50: at_pct(0.50),
        p95: at_pct(0.95),
        p99: at_pct(0.99),
        one_percent_low: if slow_avg_ms > 0.0 {
            1000.0 / slow_avg_ms
        } else {
            0.0
        },
    }
}

/// Typed flight-recorder telemetry event serialized as one JSONL line.
#[derive(Clone, Debug, PartialEq)]
pub enum FlightEvent {
    FrameStats {
        ts_ms: u64,
        fps_p50: f32,
        fps_p95: f32,
        fps_p99: f32,
        fps_1pct_low: f32,
        total_ms: f32,
        vq_calls: u32,
        entity_count: u32,
        remote_peds: u32,
        remote_vehicles: u32,
    },
    NetworkStats {
        ts_ms: u64,
        rtt_ms: u32,
        jitter_ms: f32,
        loss_pct: f32,
        nat_rebinds: u32,
        interp_snaps: u32,
        rx_pps: u32,
    },
    MetaPedSwap {
        ts_ms: u64,
        model_hash: u64,
        duration_ms: f32,
        ok: bool,
    },
    LuaTick {
        ts_ms: u64,
        resource: String,
        ms_per_tick: f32,
        watchdog_aborts: u32,
        active_threads: u32,
    },
    SqliteWal {
        ts_ms: u64,
        wal_bytes: u64,
        queue_depth: u32,
        busy_retries: u32,
    },
    CrashMarker {
        ts_ms: u64,
        code_hex: String,
        location: String,
        detail: String,
    },
    Custom {
        ts_ms: u64,
        kind: String,
        message: String,
    },
}

impl FlightEvent {
    /// Serializes this event into a single newline-free JSON object string.
    pub fn to_jsonl(&self) -> String {
        match self {
            Self::FrameStats {
                ts_ms,
                fps_p50,
                fps_p95,
                fps_p99,
                fps_1pct_low,
                total_ms,
                vq_calls,
                entity_count,
                remote_peds,
                remote_vehicles,
            } => format!(
                r#"{{"type":"frame_stats","ts_ms":{ts_ms},"fps_p50":{:.2},"fps_p95":{:.2},"fps_p99":{:.2},"fps_1pct_low":{:.2},"total_ms":{:.3},"vq_calls":{vq_calls},"entity_count":{entity_count},"remote_peds":{remote_peds},"remote_vehicles":{remote_vehicles}}}"#,
                sanitize_f32(*fps_p50),
                sanitize_f32(*fps_p95),
                sanitize_f32(*fps_p99),
                sanitize_f32(*fps_1pct_low),
                sanitize_f32(*total_ms),
            ),
            Self::NetworkStats {
                ts_ms,
                rtt_ms,
                jitter_ms,
                loss_pct,
                nat_rebinds,
                interp_snaps,
                rx_pps,
            } => format!(
                r#"{{"type":"net_stats","ts_ms":{ts_ms},"rtt_ms":{rtt_ms},"jitter_ms":{:.2},"loss_pct":{:.2},"nat_rebinds":{nat_rebinds},"interp_snaps":{interp_snaps},"rx_pps":{rx_pps}}}"#,
                sanitize_f32(*jitter_ms),
                sanitize_f32(*loss_pct),
            ),
            Self::MetaPedSwap {
                ts_ms,
                model_hash,
                duration_ms,
                ok,
            } => format!(
                r#"{{"type":"metaped_swap","ts_ms":{ts_ms},"model_hash":"0x{model_hash:016x}","duration_ms":{:.3},"ok":{ok}}}"#,
                sanitize_f32(*duration_ms),
            ),
            Self::LuaTick {
                ts_ms,
                resource,
                ms_per_tick,
                watchdog_aborts,
                active_threads,
            } => format!(
                r#"{{"type":"lua_tick","ts_ms":{ts_ms},"resource":"{}","ms_per_tick":{:.3},"watchdog_aborts":{watchdog_aborts},"active_threads":{active_threads}}}"#,
                escape_json_str(resource),
                sanitize_f32(*ms_per_tick),
            ),
            Self::SqliteWal {
                ts_ms,
                wal_bytes,
                queue_depth,
                busy_retries,
            } => format!(
                r#"{{"type":"sqlite_wal","ts_ms":{ts_ms},"wal_bytes":{wal_bytes},"queue_depth":{queue_depth},"busy_retries":{busy_retries}}}"#,
            ),
            Self::CrashMarker {
                ts_ms,
                code_hex,
                location,
                detail,
            } => format!(
                r#"{{"type":"crash_marker","ts_ms":{ts_ms},"code_hex":"{}","location":"{}","detail":"{}"}}"#,
                escape_json_str(code_hex),
                escape_json_str(location),
                escape_json_str(detail),
            ),
            Self::Custom {
                ts_ms,
                kind,
                message,
            } => format!(
                r#"{{"type":"custom","ts_ms":{ts_ms},"kind":"{}","message":"{}"}}"#,
                escape_json_str(kind),
                escape_json_str(message),
            ),
        }
    }
}

/// Bounded rotating JSONL flight recorder storing `session-<epoch>-<seq>.jsonl` under `diag_dir`.
pub struct FlightRecorder {
    diag_dir: PathBuf,
    session_epoch_ms: u64,
    file_seq: u32,
    max_file_bytes: u64,
    max_total_bytes: u64,
    active_path: PathBuf,
    active_file: File,
    active_bytes: u64,
    events_written: u64,
}

impl FlightRecorder {
    /// Opens or creates a bounded flight recorder under `<runtime_dir>/data-mp/diag`
    /// with default 4 MiB total cap and 1 MiB per-segment rotation.
    pub fn open_for_runtime(runtime_dir: &Path) -> io::Result<Self> {
        Self::open_with_limits(
            runtime_dir.join("data-mp").join("diag"),
            DEFAULT_MAX_FILE_BYTES,
            DEFAULT_MAX_TOTAL_BYTES,
        )
    }

    /// Opens or creates a bounded flight recorder directly in `diag_dir` with explicit byte caps.
    pub fn open_with_limits(
        diag_dir: impl Into<PathBuf>,
        max_file_bytes: u64,
        max_total_bytes: u64,
    ) -> io::Result<Self> {
        let diag_dir = diag_dir.into();
        fs::create_dir_all(&diag_dir)?;
        let max_total_bytes = max_total_bytes.max(512);
        let max_file_bytes = max_file_bytes.clamp(256, max_total_bytes);
        let session_epoch_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        let active_path = segment_path(&diag_dir, session_epoch_ms, 0);
        let active_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&active_path)?;
        let active_bytes = active_file.metadata().map(|m| m.len()).unwrap_or(0);

        let mut rec = Self {
            diag_dir,
            session_epoch_ms,
            file_seq: 0,
            max_file_bytes,
            max_total_bytes,
            active_path,
            active_file,
            active_bytes,
            events_written: 0,
        };
        rec.enforce_total_budget()?;
        Ok(rec)
    }

    /// Directory containing rotated `session-*.jsonl` files.
    pub fn diag_dir(&self) -> &Path {
        &self.diag_dir
    }

    /// Currently active JSONL segment file path.
    pub fn active_path(&self) -> &Path {
        &self.active_path
    }

    /// Total events written by this `FlightRecorder` instance.
    pub fn events_written(&self) -> u64 {
        self.events_written
    }

    /// Appends one [`FlightEvent`] as a JSONL line, rotating and pruning old segments to keep
    /// total disk usage strictly within `max_total_bytes`.
    pub fn record(&mut self, event: &FlightEvent) -> io::Result<()> {
        let mut line = event.to_jsonl();
        line.push('\n');
        let line_bytes = line.len() as u64;

        if self.active_bytes > 0
            && self.active_bytes.saturating_add(line_bytes) > self.max_file_bytes
        {
            self.rotate()?;
        }

        self.active_file.write_all(line.as_bytes())?;
        self.active_bytes = self.active_bytes.saturating_add(line_bytes);
        self.events_written = self.events_written.saturating_add(1);
        self.enforce_total_budget()
    }

    /// Flushes OS buffers for the active JSONL segment.
    pub fn flush(&mut self) -> io::Result<()> {
        self.active_file.flush()
    }

    /// Computes total disk usage in bytes across all `session-*.jsonl` files in `diag_dir`.
    pub fn total_dir_bytes(&self) -> io::Result<u64> {
        let files = list_session_files(&self.diag_dir)?;
        Ok(files.iter().map(|(_, sz)| *sz).sum())
    }

    fn rotate(&mut self) -> io::Result<()> {
        let _ = self.active_file.flush();
        self.file_seq = self.file_seq.saturating_add(1);
        let next_path = segment_path(&self.diag_dir, self.session_epoch_ms, self.file_seq);
        let next_file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&next_path)?;
        self.active_path = next_path;
        self.active_file = next_file;
        self.active_bytes = 0;
        self.enforce_total_budget()
    }

    fn enforce_total_budget(&mut self) -> io::Result<()> {
        let mut files = list_session_files(&self.diag_dir)?;
        let mut total: u64 = files.iter().map(|(_, sz)| *sz).sum();
        if total <= self.max_total_bytes {
            return Ok(());
        }
        // Files are sorted oldest -> newest by filename (`session-<epoch>-<seq>.jsonl`).
        for (path, size) in files.drain(..) {
            if total <= self.max_total_bytes {
                break;
            }
            if path == self.active_path {
                continue;
            }
            if fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(size);
            }
        }
        Ok(())
    }
}

fn segment_path(dir: &Path, epoch_ms: u64, seq: u32) -> PathBuf {
    dir.join(format!("session-{epoch_ms:016}-{seq:04}.jsonl"))
}

/// Lists all `session-*.jsonl` files sorted oldest-first by filename.
pub fn list_session_files(diag_dir: &Path) -> io::Result<Vec<(PathBuf, u64)>> {
    if !diag_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(diag_dir)?.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.starts_with("session-") && name.ends_with(".jsonl") {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            out.push((path, size));
        }
    }
    out.sort_by(|a, b| a.0.file_name().cmp(&b.0.file_name()));
    Ok(out)
}

#[inline]
fn sanitize_f32(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

/// Escapes a string for JSON double-quoted string output.
pub(crate) fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}
