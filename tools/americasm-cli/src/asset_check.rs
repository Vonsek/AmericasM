//! Streamable asset validator CLI (`americasm-cli asset-check <path> [--max-vram-mb <N>]`).
//!
//! Wired directly to `americasm_vfs::asset_validator` (`validate_stream_asset` &
//! `ResourceVramBudgetTracker`) to scan a resource `stream/` directory, arbitrary asset folder,
//! or single file, reporting per-file pass/fail and cumulative estimated GPU VRAM footprint.
//!
//! For a resource folder (`resource.toml`, or only `fxmanifest.lua`, which is converted in memory
//! and never written) it also checks the `data_file` entries and reports what the client will do
//! with streamed vehicles, maps and interiors, collisions and clothing: GTA V formats the RAGE9
//! client skips, `vehicles.meta` models without a streamed model, maps without collision and
//! add-on clothing without ped metadata.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use americasm_resources::fxmanifest::parse_vehicles_meta;
use americasm_resources::manifest::DataFileEntry;
use americasm_resources::{
    ResourceManifest, convert_fxmanifest_dir, has_fxmanifest, resolve_confined_path,
};
use americasm_vfs::asset_validator::{
    AssetBudgetConfig, DEFAULT_MAX_STREAM_VRAM_MB, ResourceVramBudgetTracker, ValidatedAssetReport,
};

/// Largest `data_file` read for `vehicles.meta` model names.
const MAX_DATA_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Per-file validation outcome emitted by `asset-check`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AssetCheckFileOutcome {
    pub virtual_path: String,
    pub disk_path: PathBuf,
    pub estimated_vram_bytes: u64,
    pub status: Result<ValidatedAssetReport, String>,
    /// What the file is for: `vehicle`, `clothing`, `map`, `collision`, `texture`, `audio`,
    /// `data` or `other` (see [`asset_category`]).
    pub category: &'static str,
}

/// How much a [`AssetDiagnostic`] matters: an error means the asset will not work in game.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum DiagnosticSeverity {
    Warn,
    Error,
}

impl DiagnosticSeverity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

/// One finding about how the client will treat the streamed content.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AssetDiagnostic {
    pub severity: DiagnosticSeverity,
    /// The file it is about (as in [`AssetCheckFileOutcome::virtual_path`] or the resource
    /// relative `data_file` path), or `stream` for the whole stream folder.
    pub path: String,
    pub message: String,
}

/// Aggregated report returned by [`check_assets`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AssetCheckReport {
    pub resource_name: String,
    pub scan_root: PathBuf,
    pub max_vram_mb: u64,
    pub total_vram_bytes: u64,
    pub outcomes: Vec<AssetCheckFileOutcome>,
    /// `this_is_a_map` of the resource, `None` when `path` is not a resource folder.
    pub is_map: Option<bool>,
    /// The resource's `data_file` entries.
    pub data_files: Vec<DataFileEntry>,
    pub diagnostics: Vec<AssetDiagnostic>,
}

impl AssetCheckReport {
    pub fn passed_count(&self) -> usize {
        self.outcomes.iter().filter(|o| o.status.is_ok()).count()
    }

    pub fn failed_count(&self) -> usize {
        self.outcomes.iter().filter(|o| o.status.is_err()).count()
    }

    /// Every file is valid and no diagnostic is an error.
    pub fn all_passed(&self) -> bool {
        self.outcomes.iter().all(|o| o.status.is_ok())
            && !self
                .diagnostics
                .iter()
                .any(|d| d.severity == DiagnosticSeverity::Error)
    }

    /// Number of checked files per [`AssetCheckFileOutcome::category`].
    pub fn category_counts(&self) -> BTreeMap<&'static str, usize> {
        let mut counts = BTreeMap::new();
        for o in &self.outcomes {
            *counts.entry(o.category).or_insert(0) += 1;
        }
        counts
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
                    "{{\"path\":\"{}\",\"ok\":{ok},\"category\":\"{}\",\"vram_bytes\":{},\"error\":{err}}}",
                    esc(&o.virtual_path),
                    o.category,
                    o.estimated_vram_bytes
                )
            })
            .collect();
        let categories: Vec<String> = self
            .category_counts()
            .iter()
            .map(|(k, n)| format!("\"{k}\":{n}"))
            .collect();
        let diagnostics: Vec<String> = self
            .diagnostics
            .iter()
            .map(|d| {
                format!(
                    "{{\"severity\":\"{}\",\"path\":\"{}\",\"message\":\"{}\"}}",
                    d.severity.as_str(),
                    esc(&d.path),
                    esc(&d.message)
                )
            })
            .collect();
        let is_map = self
            .is_map
            .map_or_else(|| "null".to_owned(), |m| m.to_string());
        format!(
            "{{\"resource\":\"{}\",\"passed\":{},\"failed\":{},\"total_vram_bytes\":{},\"max_vram_mb\":{},\"is_map\":{is_map},\"categories\":{{{}}},\"diagnostics\":[{}],\"files\":[{}]}}",
            esc(&self.resource_name),
            self.passed_count(),
            self.failed_count(),
            self.total_vram_bytes,
            self.max_vram_mb,
            categories.join(","),
            diagnostics.join(","),
            files.join(",")
        )
    }

    /// Total estimated VRAM footprint in MiB (`bytes / 1048576.0`).
    pub fn total_vram_mb(&self) -> f64 {
        (self.total_vram_bytes as f64) / (1024.0 * 1024.0)
    }
}

fn lower_ext(path: &str) -> String {
    let file = path.rsplit('/').next().unwrap_or(path);
    file.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}

fn lower_stem(path: &str) -> String {
    let file = path.rsplit('/').next().unwrap_or(path);
    file.rsplit_once('.')
        .map_or(file, |(s, _)| s)
        .to_ascii_lowercase()
}

/// What a streamed file is for, from its extension (RAGE9 `.z*` and GTA V `.y*` alike).
pub fn asset_category(path: &str) -> &'static str {
    match lower_ext(path).as_str() {
        "zft" | "zvr" | "yft" | "yvr" => "vehicle",
        "zdd" | "zmt" | "zld" | "ydd" | "ymt" | "yld" => "clothing",
        "zmap" | "ztyp" | "znv" | "zdr" | "zcd" | "zpt" | "ymap" | "ytyp" | "ynv" | "ydr"
        | "ycd" | "ypt" => "map",
        "zbn" | "ybn" => "collision",
        "ztd" | "ttpf" | "ytd" | "dds" => "texture",
        "awc" | "rel" | "oac" | "ogg" | "wav" => "audio",
        "meta" | "xml" | "json" | "nametable" | "gxt2" => "data",
        e if e.starts_with("dat") && e[3..].bytes().all(|b| b.is_ascii_digit()) => "data",
        _ => "other",
    }
}

/// The RAGE9 extension the client loads in place of a GTA V `.y*` resource extension.
fn rage9_counterpart(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "yft" => "zft",
        "ydr" => "zdr",
        "ydd" => "zdd",
        "ytd" => "ztd",
        "ybn" => "zbn",
        "ymap" => "zmap",
        "ytyp" => "ztyp",
        "ymt" => "zmt",
        "ynv" => "znv",
        "yld" => "zld",
        "yvr" => "zvr",
        "ycd" => "zcd",
        "ypt" => "zpt",
        _ => return None,
    })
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

    let mut diagnostics = Vec::new();
    let target = resolve_scan_targets(path, &mut diagnostics)?;
    let resource_name = target.resource_name;
    let mut tracker = ResourceVramBudgetTracker::new(config);
    let mut outcomes = Vec::with_capacity(target.files.len());

    let mut check = |virtual_path: String, disk_path: PathBuf, outcomes: &mut Vec<_>| {
        let category = asset_category(&virtual_path);
        let status = match fs::read(&disk_path) {
            Ok(bytes) => tracker
                .validate_and_reserve(&resource_name, &virtual_path, &bytes)
                .map_err(|err| err.to_string()),
            Err(err) => Err(format!("failed to read file: {err}")),
        };
        outcomes.push(AssetCheckFileOutcome {
            virtual_path,
            disk_path,
            estimated_vram_bytes: status.as_ref().map_or(0, |v| v.estimated_vram_bytes),
            status,
            category,
        });
    };
    for (virtual_path, disk_path) in target.files {
        check(virtual_path, disk_path, &mut outcomes);
    }

    let mut vehicle_models: Vec<(String, String)> = Vec::new();
    if let Some(root) = &target.resource_root {
        for entry in &target.data_files {
            let disk = match resolve_confined_path(root, &entry.path) {
                Ok((_, disk)) => disk,
                Err(err) => {
                    diagnostics.push(AssetDiagnostic {
                        severity: DiagnosticSeverity::Error,
                        path: entry.path.clone(),
                        message: format!(
                            "data_file {} {} is missing or outside the resource ({err}); the server refuses the resource",
                            entry.kind, entry.path
                        ),
                    });
                    continue;
                }
            };
            if entry.kind == "VEHICLE_METADATA_FILE"
                && let Ok(meta) = fs::metadata(&disk)
                && meta.len() <= MAX_DATA_FILE_BYTES
                && let Ok(text) = fs::read_to_string(&disk)
            {
                for v in parse_vehicles_meta(&text) {
                    vehicle_models.push((v.model, entry.path.clone()));
                }
            }
            // Files under the scanned `stream/` folder are already checked above.
            if !(target.stream_scanned && entry.path.to_ascii_lowercase().starts_with("stream/")) {
                check(entry.path.clone(), disk, &mut outcomes);
            }
        }
    }

    diagnose_stream(
        &outcomes,
        target.is_map,
        &target.data_files,
        &vehicle_models,
        &mut diagnostics,
    );

    let total_vram_bytes = tracker.used_vram_bytes(&resource_name);
    Ok(AssetCheckReport {
        resource_name,
        scan_root: target.scan_root,
        max_vram_mb: max_mb,
        total_vram_bytes,
        outcomes,
        is_map: target.is_map,
        data_files: target.data_files,
        diagnostics,
    })
}

/// Findings about how the client treats the checked files (see the module docs).
fn diagnose_stream(
    outcomes: &[AssetCheckFileOutcome],
    is_map: Option<bool>,
    data_files: &[DataFileEntry],
    vehicle_models: &[(String, String)],
    out: &mut Vec<AssetDiagnostic>,
) {
    let streamed: Vec<&AssetCheckFileOutcome> =
        outcomes.iter().filter(|o| o.category != "data").collect();
    let names: BTreeSet<String> = streamed
        .iter()
        .map(|o| {
            let file = o.virtual_path.rsplit('/').next().unwrap_or(&o.virtual_path);
            file.to_ascii_lowercase()
        })
        .collect();
    let has_ext = |exts: &[&str]| {
        streamed
            .iter()
            .any(|o| exts.contains(&lower_ext(&o.virtual_path).as_str()))
    };
    let warn = |path: &str, message: String| AssetDiagnostic {
        severity: DiagnosticSeverity::Warn,
        path: path.to_owned(),
        message,
    };

    // GTA V formats: the RAGE9 client skips them.
    for o in &streamed {
        let ext = lower_ext(&o.virtual_path);
        let Some(z) = rage9_counterpart(&ext) else {
            continue;
        };
        let replacement = format!("{}.{z}", lower_stem(&o.virtual_path));
        if names.contains(&replacement) {
            out.push(warn(
                &o.virtual_path,
                format!("GTA V format .{ext} is skipped by the RAGE9 client; {replacement} is loaded instead, so this file can be removed"),
            ));
            continue;
        }
        let how = if ext == "ydr" {
            format!(
                "convert a static prop with `americasm-assetconv building <name> {} <textures>.ytd <new folder>` and stream the .zdr, .ztyp and .ttpf it writes",
                o.virtual_path
            )
        } else if ext == "ytd" {
            "its textures load once the drawable that uses them is converted (`americasm-assetconv building` packs them into a .ttpf)".to_owned()
        } else {
            format!(
                "no RAGE9 converter exists for .{ext} yet (`americasm-assetconv inventory` lists what it contains); ship a .{z} build of it"
            )
        };
        out.push(AssetDiagnostic {
            severity: DiagnosticSeverity::Error,
            path: o.virtual_path.clone(),
            message: format!("GTA V format .{ext} is skipped by the RAGE9 client and will not appear in game; {how}"),
        });
    }

    // Vehicles: vehicles.meta models need a streamed model of the same name.
    let mut seen = BTreeSet::new();
    for (model, meta_path) in vehicle_models {
        if !seen.insert(model.clone()) || names.contains(&format!("{model}.zft")) {
            continue;
        }
        if names.contains(&format!("{model}.yft")) {
            continue; // reported as a GTA V format above
        }
        out.push(warn(
            meta_path,
            format!("vehicles.meta declares model '{model}' but the resource streams no {model}.zft; spawning it fails unless another resource streams it"),
        ));
    }
    let has_kind = |kind: &str| data_files.iter().any(|d| d.kind == kind);
    if is_map.is_some() && has_ext(&["zft"]) && !has_kind("VEHICLE_METADATA_FILE") {
        out.push(warn(
            "stream",
            "streamed vehicle models without data_file 'VEHICLE_METADATA_FILE' only replace stock models of the same name; add-on vehicles need their vehicles.meta".to_owned(),
        ));
    }

    // Maps and interiors: placements and archetypes without any collision.
    if has_ext(&["zmap", "ztyp"]) && !has_ext(&["zbn"]) {
        out.push(warn(
            "stream",
            "map placements/archetypes (.zmap/.ztyp) stream without any collision (.zbn): players and vehicles fall through custom geometry unless it only uses stock models".to_owned(),
        ));
    }
    if is_map == Some(true) && !has_ext(&["zmap", "ymap"]) {
        out.push(warn(
            "stream",
            "this_is_a_map is set but the resource streams no map placements (.zmap)".to_owned(),
        ));
    }

    // Clothing: add-on drawables need the ped metadata that names them.
    if has_ext(&["zdd"]) && !has_ext(&["zmt", "ymt"]) && !has_kind("SHOP_PED_APPAREL_META_FILE") {
        out.push(warn(
            "stream",
            "clothing drawables (.zdd) stream without ped metadata (.zmt) or data_file 'SHOP_PED_APPAREL_META_FILE': they can only replace stock components of the same name".to_owned(),
        ));
    }
}

/// What [`check_assets`] scans.
struct ScanTargets {
    resource_name: String,
    scan_root: PathBuf,
    files: Vec<(String, PathBuf)>,
    /// Set for a resource folder: data files are resolved against it.
    resource_root: Option<PathBuf>,
    /// Whether `files` came from the resource's `stream/` folder.
    stream_scanned: bool,
    is_map: Option<bool>,
    data_files: Vec<DataFileEntry>,
}

fn folder_name(path: &Path, fallback: &str) -> String {
    path.file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(fallback)
        .to_owned()
}

fn resolve_scan_targets(
    path: &Path,
    diagnostics: &mut Vec<AssetDiagnostic>,
) -> Result<ScanTargets, String> {
    if path.is_file() {
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| format!("non-UTF-8 file name: {}", path.display()))?
            .to_owned();
        let resource_name = path.parent().map_or_else(
            || "asset-check".to_owned(),
            |p| folder_name(p, "asset-check"),
        );
        return Ok(ScanTargets {
            resource_name,
            scan_root: path.to_path_buf(),
            files: vec![(file_name, path.to_path_buf())],
            resource_root: None,
            stream_scanned: false,
            is_map: None,
            data_files: Vec::new(),
        });
    }

    // A resource folder: `resource.toml`, or a FiveM manifest converted in memory.
    let manifest_path = path.join("resource.toml");
    let manifest: Option<Result<ResourceManifest, String>> = if manifest_path.is_file() {
        Some(ResourceManifest::load(&manifest_path).map_err(|e| format!("resource.toml: {e}")))
    } else if has_fxmanifest(path) {
        let name = folder_name(path, "resource");
        Some(
            convert_fxmanifest_dir(path, &name)
                .map(|c| c.manifest)
                .map_err(|e| format!("fxmanifest.lua: {e}")),
        )
    } else {
        None
    };
    let stream_subdir = path.join("stream");
    let Some(manifest) = manifest else {
        let mut files = Vec::new();
        collect_files_recursive(path, path, &mut files)?;
        files.sort_by(|a, b| a.0.cmp(&b.0));
        return Ok(ScanTargets {
            resource_name: folder_name(path, "asset-check"),
            scan_root: path.to_path_buf(),
            files,
            resource_root: None,
            stream_scanned: false,
            is_map: None,
            data_files: Vec::new(),
        });
    };

    let (resource_name, is_map, data_files) = match manifest {
        Ok(m) => (m.resource.name, Some(m.stream.is_map), m.stream.data_files),
        Err(err) => {
            diagnostics.push(AssetDiagnostic {
                severity: DiagnosticSeverity::Error,
                path: path.display().to_string(),
                message: format!("{err}; the server refuses this resource"),
            });
            (folder_name(path, "resource"), None, Vec::new())
        }
    };
    let mut files = Vec::new();
    let stream_scanned = stream_subdir.is_dir();
    if stream_scanned {
        collect_files_recursive(&stream_subdir, &stream_subdir, &mut files)?;
        files.sort_by(|a, b| a.0.cmp(&b.0));
    }
    Ok(ScanTargets {
        resource_name,
        scan_root: if stream_scanned {
            stream_subdir
        } else {
            path.to_path_buf()
        },
        files,
        resource_root: Some(path.to_path_buf()),
        stream_scanned,
        is_map,
        data_files,
    })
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
