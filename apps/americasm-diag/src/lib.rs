//! AmericasM Diagnostics, Bounded JSONL Flight Recorder, Secret-Redacting Support Bundle
//! Collector, and Red-Flag Health Analyzer (`#![forbid(unsafe_code)]`).

#![forbid(unsafe_code)]

pub mod bundle;
pub mod recorder;
pub mod redact;
pub mod sha256;

use std::path::PathBuf;

use thiserror::Error;

pub use bundle::{
    BinaryHashEntry, HealthReport, LogTailEntry, RedFlag, SanitizedFileEntry, Severity,
    SpDataManifestEntry, SqliteWalInfo, SupportBundle, analyze_runtime, collect_support_bundle,
    write_bundle,
};
pub use recorder::{
    DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_TOTAL_BYTES, FlightEvent, FlightRecorder, FpsSummary,
    compute_fps_percentiles, list_session_files,
};
pub use redact::{REDACTED_MARKER, is_secret_file, redact_line, redact_text};
pub use sha256::{Sha256, sha256_file_hex, sha256_hex};

/// Errors returned by `americasm-diag` collection, analysis, and flight-recorder operations.
#[derive(Debug, Error)]
pub enum DiagError {
    #[error("runtime directory does not exist: '{0}'")]
    RuntimeDirNotFound(PathBuf),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
