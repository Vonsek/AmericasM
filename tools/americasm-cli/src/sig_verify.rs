//! AOB signature profile verifier (`americasm-cli sig-verify --pe <path> --toml <path>`).
//!
//! Uses `americasm-aob` to scan the target PE `.text` section and verify that every
//! `[[signatures]]` entry resolves uniquely (`1/1`) without missing or ambiguous matches.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;

use americasm_aob::{AobError, SignatureProfile, find_pe_text_section, resolve_signature};

/// Per-signature verification outcome.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SigCheckOutcome {
    pub name: String,
    pub status: Result<usize, String>,
}

/// Aggregate result of verifying an entire AOB signature profile against a PE binary.
#[derive(Clone, Debug)]
pub struct SigVerifyReport {
    pub profile_name: String,
    pub text_rva: usize,
    pub text_size: usize,
    pub outcomes: Vec<SigCheckOutcome>,
}

impl SigVerifyReport {
    pub fn passed_count(&self) -> usize {
        self.outcomes.iter().filter(|o| o.status.is_ok()).count()
    }

    pub fn failed_count(&self) -> usize {
        self.outcomes.iter().filter(|o| o.status.is_err()).count()
    }

    pub fn all_passed(&self) -> bool {
        !self.outcomes.is_empty() && self.failed_count() == 0
    }
}

/// Verifies every `[[signatures]]` entry in `toml_path` against the `.text` section of `pe_path`.
pub fn verify_signatures(pe_path: &Path, toml_path: &Path) -> Result<SigVerifyReport, String> {
    let profile = SignatureProfile::from_toml_file(toml_path).map_err(|e| {
        format!(
            "failed to load signature profile {}: {e}",
            toml_path.display()
        )
    })?;
    let pe_bytes =
        fs::read(pe_path).map_err(|e| format!("failed to read PE {}: {e}", pe_path.display()))?;
    verify_profile_against_pe_bytes(&profile, &pe_bytes)
}

/// Verifies every `[[signatures]]` entry in `profile` against raw PE bytes.
pub fn verify_profile_against_pe_bytes(
    profile: &SignatureProfile,
    pe_bytes: &[u8],
) -> Result<SigVerifyReport, String> {
    let (text, text_rva) = find_pe_text_section(pe_bytes)
        .map_err(|e| format!("failed to locate PE .text section: {e}"))?;

    let mut outcomes = Vec::with_capacity(profile.signatures.len());
    for sig in &profile.signatures {
        let status = match resolve_signature(text, text_rva, sig) {
            Ok(rva) => Ok(rva),
            Err(AobError::NotFound { .. }) => Err("NOT_FOUND (0 matches)".to_owned()),
            Err(AobError::Ambiguous { count, .. }) => {
                Err(format!("AMBIGUOUS ({count} matches, expected 1)"))
            }
            Err(other) => Err(other.to_string()),
        };
        outcomes.push(SigCheckOutcome {
            name: sig.name.clone(),
            status,
        });
    }

    Ok(SigVerifyReport {
        profile_name: profile.name.clone(),
        text_rva,
        text_size: text.len(),
        outcomes,
    })
}
