//! Streamable asset validator CLI (`americasm-cli asset-check <path> [--max-vram-mb <N>]`).
//!
//! Wired directly to `americasm_vfs::asset_validator` (`validate_stream_asset` &
//! `ResourceVramBudgetTracker`) to scan a resource `stream/` directory, arbitrary asset folder,
//! or single file, reporting per-file pass/fail and cumulative estimated GPU VRAM footprint.

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};

use americasm_resources::ResourceManifest;
use americasm_vfs::asset_validator::{
    AssetBudgetConfig, DEFAULT_MAX_STREAM_VRAM_MB, ResourceVramBudgetTracker, ValidatedAssetReport,
};

/// Per-file validation outcome emitted by `asset-check`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AssetCheckFileOutcome {
    pub virtual_path: String,
    pub disk_path: PathBuf,
    pub estimated_vram_bytes: u64,
    pub status: Result<ValidatedAssetReport, String>,
}

/// Aggregated report returned by [`check_assets`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AssetCheckReport {
    pub resource_name: String,
    pub scan_root: PathBuf,
    pub max_vram_mb: u64,
    pub total_vram_bytes: u64,
    pub outcomes: Vec<AssetCheckFileOutcome>,
}

impl AssetCheckReport {
    pub fn passed_count(&self) -> usize {
        self.outcomes.iter().filter(|o| o.status.is_ok()).count()
    }

    pub fn failed_count(&self) -> usize {
        self.outcomes.iter().filter(|o| o.status.is_err()).count()
    }

    pub fn all_passed(&self) -> bool {
        self.outcomes.iter().all(|o| o.status.is_ok())
    }

    /// Machine-readable report for CI (`asset-check --json`).
    pub fn to_json(&self) -> String {
        use crate::stress::json_escape as esc;
        let files: Vec<String> = self
            .outcomes
            .iter()
            .map(|o| {
                let (ok, err) = match &o.status {
                    Ok(_) => (true, "null".to_owned()),
                    Err(e) => (false, format!("\"{}\"", esc(e))),
                };
                format!(
                    "{{\"path\":\"{}\",\"ok\":{ok},\"vram_bytes\":{},\"error\":{err}}}",
                    esc(&o.virtual_path),
                    o.estimated_vram_bytes
                )
            })
            .collect();
        format!(
            "{{\"resource\":\"{}\",\"passed\":{},\"failed\":{},\"total_vram_bytes\":{},\"max_vram_mb\":{},\"files\":[{}]}}",
            esc(&self.resource_name),
            self.passed_count(),
            self.failed_count(),
            self.total_vram_bytes,
            self.max_vram_mb,
            files.join(",")
        )
    }

    /// Total estimated VRAM footprint in MiB (`bytes / 1048576.0`).
    pub fn total_vram_mb(&self) -> f64 {
        (self.total_vram_bytes as f64) / (1024.0 * 1024.0)
    }
}

/// Validates streamable assets at `path` (a resource directory with `stream/`, a directory of
/// assets, or a single asset file) against `americasm_vfs::asset_validator` rules and VRAM cap.
pub fn check_assets(path: &Path, max_vram_mb: Option<u64>) -> Result<AssetCheckReport, String> {
    if !path.exists() {
        return Err(format!("asset path does not exist: {}", path.display()));
    }

    let max_mb = max_vram_mb.unwrap_or(DEFAULT_MAX_STREAM_VRAM_MB);
    let config = AssetBudgetConfig {
        max_stream_vram_mb: max_mb,
        ..AssetBudgetConfig::default()
    };

    let (resource_name, scan_root, files) = resolve_scan_targets(path)?;
    let mut tracker = ResourceVramBudgetTracker::new(config);
    let mut outcomes = Vec::with_capacity(files.len());

    for (virtual_path, disk_path) in files {
        let bytes = match fs::read(&disk_path) {
            Ok(b) => b,
            Err(err) => {
                outcomes.push(AssetCheckFileOutcome {
                    virtual_path,
                    disk_path,
                    estimated_vram_bytes: 0,
                    status: Err(format!("failed to read file: {err}")),
                });
                continue;
            }
        };

        match tracker.validate_and_reserve(&resource_name, &virtual_path, &bytes) {
            Ok(validated) => {
                let vram = validated.estimated_vram_bytes;
                outcomes.push(AssetCheckFileOutcome {
                    virtual_path,
                    disk_path,
                    estimated_vram_bytes: vram,
                    status: Ok(validated),
                });
            }
            Err(err) => {
                outcomes.push(AssetCheckFileOutcome {
                    virtual_path,
                    disk_path,
                    estimated_vram_bytes: 0,
                    status: Err(err.to_string()),
                });
            }
        }
    }

    let total_vram_bytes = tracker.used_vram_bytes(&resource_name);
    Ok(AssetCheckReport {
        resource_name,
        scan_root,
        max_vram_mb: max_mb,
        total_vram_bytes,
        outcomes,
    })
}

fn resolve_scan_targets(path: &Path) -> Result<(String, PathBuf, Vec<(String, PathBuf)>), String> {
    if path.is_file() {
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| format!("non-UTF-8 file name: {}", path.display()))?
            .to_owned();
        let resource_name = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("asset-check")
            .to_owned();
        return Ok((
            resource_name,
            path.to_path_buf(),
            vec![(file_name, path.to_path_buf())],
        ));
    }

    // If `path` is a resource root containing `resource.toml` and `stream/`, scan `stream/`.
    let manifest_path = path.join("resource.toml");
    let stream_subdir = path.join("stream");
    let (resource_name, scan_root) = if manifest_path.is_file() && stream_subdir.is_dir() {
        let name = ResourceManifest::load(&manifest_path)
            .map(|m| m.resource.name)
            .unwrap_or_else(|_| {
                path.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("resource")
                    .to_owned()
            });
        (name, stream_subdir)
    } else {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("asset-check")
            .to_owned();
        (name, path.to_path_buf())
    };

    let mut files = Vec::new();
    collect_files_recursive(&scan_root, &scan_root, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok((resource_name, scan_root, files))
}

fn collect_files_recursive(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory {}: {e}", dir.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|e| format!("directory entry error in {}: {e}", dir.display()))?;
        let full = entry.path();
        if full.is_dir() {
            collect_files_recursive(root, &full, out)?;
        } else if full.is_file() {
            let rel = full
                .strip_prefix(root)
                .map_err(|e| format!("strip_prefix failed for {}: {e}", full.display()))?;
            let virtual_path = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            out.push((virtual_path, full));
        }
    }
    Ok(())
}
