//! Library interface for `americasm-cli` (`new`, `validate`, `test`, `docgen`, `sig-verify`, `asset-check`, `dev`).

#![forbid(unsafe_code)]

pub mod asset_check;
pub mod dev;
pub mod harness;
pub mod scaffold;
pub mod sig_verify;
pub mod validate;

pub use americasm_api_docgen::{DocgenReport, generate_docs};
pub use asset_check::{AssetCheckFileOutcome, AssetCheckReport, check_assets};
pub use dev::{
    DEFAULT_DEV_POLL_INTERVAL_MS, DevWatchConfig, DevWatchReport, DirectorySnapshot, FileStamp,
    read_admin_token, resolve_resource_name, run_dev_watch, trigger_resource_restart,
    wait_for_directory_change,
};
pub use harness::{TestRunReport, run_resource_tests};
pub use scaffold::{ScaffoldReport, TemplateKind, scaffold_resource};
pub use sig_verify::{SigCheckOutcome, SigVerifyReport, verify_profile_against_pe_bytes, verify_signatures};
pub use validate::{ValidationReport, lint_flat_industrial_css, validate_path};
