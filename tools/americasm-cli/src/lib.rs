//! Library interface for `americasm-cli` (`new`, `validate`, `test`, `docgen`, `sig-verify`).

#![forbid(unsafe_code)]

pub mod harness;
pub mod scaffold;
pub mod sig_verify;
pub mod validate;

pub use americasm_api_docgen::{DocgenReport, generate_docs};
pub use harness::{TestRunReport, run_resource_tests};
pub use scaffold::{ScaffoldReport, TemplateKind, scaffold_resource};
pub use sig_verify::{SigCheckOutcome, SigVerifyReport, verify_profile_against_pe_bytes, verify_signatures};
pub use validate::{ValidationReport, lint_flat_industrial_css, validate_path};
