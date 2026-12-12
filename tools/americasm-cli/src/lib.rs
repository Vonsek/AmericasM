//! Library interface for `americasm-cli` (`new`, `validate`, `test`, `docgen`, `sig-verify`, `asset-check`, `dev`, `stress`).

#![forbid(unsafe_code)]

pub mod asset_check;
pub mod dev;
pub mod doctor;
pub mod harness;
pub mod import_fivem;
pub mod scaffold;
pub mod sig_verify;
pub mod stress;
pub mod validate;

pub use americasm_api_docgen::{DocgenReport, generate_docs};
pub use asset_check::{AssetCheckFileOutcome, AssetCheckReport, check_assets};
pub use dev::{
    DEFAULT_DEV_POLL_INTERVAL_MS, DevWatchConfig, DevWatchReport, DirectorySnapshot, FileStamp,
    read_admin_token, resolve_resource_name, run_dev_watch, trigger_resource_restart,
    wait_for_directory_change,
};
pub use doctor::{Finding, Severity, has_errors, run_doctor};
pub use harness::{TestRunReport, run_resource_tests};
pub use import_fivem::{ImportFivemReport, ImportOutcome, ImportedResource, import_fivem};
pub use scaffold::{ScaffoldReport, TemplateKind, scaffold_resource};
pub use sig_verify::{SigCheckOutcome, SigVerifyReport, verify_profile_against_pe_bytes, verify_signatures};
pub use stress::{
    DEFAULT_DISCONTINUITY_THRESHOLD_M, DEFAULT_SNAPBACK_THRESHOLD_M, DEFAULT_STRESS_ADDR,
    DEFAULT_STRESS_CLIENTS, DEFAULT_STRESS_DURATION_SECS, DEFAULT_STRESS_RAMP_MS,
    DEFAULT_STRESS_TICK_HZ, RttPercentiles, SnapshotMotionTracker, StressConfig, StressReport,
    circular_motion_state, compute_rtt_percentiles, run_stress_test,
};
pub use validate::{ValidationReport, lint_flat_industrial_css, validate_path};
