//! F17 CLI commands for the Resource Translation Toolkit (`americasm-cli i18n check|extract|template`).
//!
//! Strictly for resource authors — AmericasM core product UI remains 100% English.

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};

use americasm_resources::locale::{
    DEFAULT_BASE_LOCALE, I18nValidationReport, KeyExtractionReport, LocaleError,
    TranslatorTemplate, generate_translator_template, normalize_locale_tag, scan_resource_sources,
    validate_resource_i18n,
};
use americasm_resources::parse_resource_toml;

/// Aggregated result of `americasm-cli i18n check` across one or more resources.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct I18nCheckSummary {
    pub reports: Vec<I18nValidationReport>,
}

impl I18nCheckSummary {
    pub fn total_errors(&self) -> usize {
        self.reports
            .iter()
            .map(I18nValidationReport::error_count)
            .sum()
    }

    pub fn total_warnings(&self) -> usize {
        self.reports
            .iter()
            .map(I18nValidationReport::warning_count)
            .sum()
    }

    pub fn passed(&self, strict: bool) -> bool {
        self.reports.iter().all(|r| r.is_ok(strict))
    }

    pub fn to_json(&self) -> String {
        let items: Vec<String> = self
            .reports
            .iter()
            .map(I18nValidationReport::to_json)
            .collect();
        format!(
            r#"{{"resources_checked":{},"total_errors":{},"total_warnings":{},"reports":[{}]}}"#,
            self.reports.len(),
            self.total_errors(),
            self.total_warnings(),
            items.join(",")
        )
    }
}

/// Resolves a resource name from `resource.toml` if present, falling back to directory basename.
pub fn resolve_i18n_resource_name(resource_dir: &Path) -> String {
    let manifest_path = resource_dir.join("resource.toml");
    if let Ok(text) = fs::read_to_string(&manifest_path)
        && let Ok(parsed) = parse_resource_toml(&text)
    {
        return parsed.resource.name;
    }
    resource_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("resource")
        .to_owned()
}

/// Discovers either a single resource directory or every resource directory inside a collection
/// (including nested category folders such as `resources/[jobs]/police/`).
fn discover_resource_dirs(path: &Path) -> Result<Vec<PathBuf>, String> {
    if !path.exists() {
        return Err(format!("path does not exist: {}", path.display()));
    }
    if !path.is_dir() {
        return Err(format!("path must be a directory: {}", path.display()));
    }
    if path.join("resource.toml").is_file() || path.join("locales").is_dir() {
        return Ok(vec![path.to_path_buf()]);
    }
    let mut dirs = Vec::new();
    collect_resource_dirs_recursive(path, 0, &mut dirs)?;
    dirs.sort();
    if dirs.is_empty() {
        return Ok(vec![path.to_path_buf()]);
    }
    Ok(dirs)
}

fn collect_resource_dirs_recursive(
    dir: &Path,
    depth: usize,
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    const MAX_SCAN_DEPTH: usize = 8;
    if depth > MAX_SCAN_DEPTH {
        return Ok(());
    }
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("directory entry error: {e}"))?;
        let p = entry.path();
        let meta = fs::symlink_metadata(&p)
            .map_err(|e| format!("failed to inspect {}: {e}", p.display()))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let name = entry.file_name();
        if name == ".git" || name == "node_modules" || name == "target" {
            continue;
        }
        if p.join("resource.toml").is_file() || p.join("locales").is_dir() {
            out.push(p);
        } else {
            collect_resource_dirs_recursive(&p, depth + 1, out)?;
        }
    }
    Ok(())
}

/// Runs `americasm-cli i18n check <path> [--base en]`.
pub fn run_i18n_check(path: &Path, base_locale: Option<&str>) -> Result<I18nCheckSummary, String> {
    let base = base_locale.unwrap_or(DEFAULT_BASE_LOCALE);
    let norm_base = normalize_locale_tag(base).map_err(|e| e.to_string())?;
    let dirs = discover_resource_dirs(path)?;
    let mut reports = Vec::with_capacity(dirs.len());
    for dir in dirs {
        let res_name = resolve_i18n_resource_name(&dir);
        let report = validate_resource_i18n(&res_name, &dir, &norm_base)
            .map_err(|e: LocaleError| e.to_string())?;
        reports.push(report);
    }
    Ok(I18nCheckSummary { reports })
}

/// Runs `americasm-cli i18n extract <path>` and formats the static extraction map.
pub fn run_i18n_extract(path: &Path) -> Result<(String, KeyExtractionReport), String> {
    if !path.is_dir() {
        return Err(format!("resource directory not found: {}", path.display()));
    }
    let res_name = resolve_i18n_resource_name(path);
    let report = scan_resource_sources(path).map_err(|e| e.to_string())?;
    Ok((res_name, report))
}

/// Serializes an extraction report to pretty JSON including `file:line` references and dynamic sites.
pub fn format_extraction_json(resource_name: &str, report: &KeyExtractionReport) -> String {
    let mut out = format!(
        "{{\n  \"resource\": \"{}\",\n  \"files_scanned\": {},\n  \"key_count\": {},\n  \"dynamic_site_count\": {},\n  \"keys\": {{\n",
        escape_json_str(resource_name),
        report.files_scanned,
        report.keys.len(),
        report.dynamic_sites.len(),
    );
    for (idx, (key, refs)) in report.keys.iter().enumerate() {
        let mut locs: Vec<String> = refs
            .iter()
            .map(|r| match &r.namespace {
                Some(ns) => format!("{}:{} ({ns})", r.file, r.line),
                None => format!("{}:{}", r.file, r.line),
            })
            .collect();
        locs.sort();
        locs.dedup();
        let locs_json: Vec<String> = locs
            .iter()
            .map(|s| format!(r#""{}""#, escape_json_str(s)))
            .collect();
        let comma = if idx + 1 < report.keys.len() { "," } else { "" };
        out.push_str(&format!(
            "    \"{}\": [{}]{comma}\n",
            escape_json_str(key),
            locs_json.join(", ")
        ));
    }
    out.push_str("  },\n  \"dynamic_sites\": [\n");
    for (idx, site) in report.dynamic_sites.iter().enumerate() {
        let comma = if idx + 1 < report.dynamic_sites.len() {
            ","
        } else {
            ""
        };
        out.push_str(&format!(
            "    {{\"file\": \"{}\", \"line\": {}, \"snippet\": \"{}\"}}{comma}\n",
            escape_json_str(&site.file),
            site.line,
            escape_json_str(&site.snippet),
        ));
    }
    out.push_str("  ]\n}\n");
    out
}

/// Runs `americasm-cli i18n template <path> --lang <target> [--base en] [--flat] [--out <file>]`.
pub fn run_i18n_template(
    path: &Path,
    target_locale: &str,
    base_locale: Option<&str>,
    flat_catalog: bool,
    out_file: Option<&Path>,
) -> Result<(TranslatorTemplate, String), String> {
    if !path.is_dir() {
        return Err(format!("resource directory not found: {}", path.display()));
    }
    let res_name = resolve_i18n_resource_name(path);
    let base = base_locale.unwrap_or(DEFAULT_BASE_LOCALE);
    let template = generate_translator_template(&res_name, path, base, target_locale)
        .map_err(|e| e.to_string())?;
    let rendered = if flat_catalog {
        template.to_flat_catalog_json()
    } else {
        template.to_pretty_json()
    };
    if let Some(out) = out_file {
        if let Some(parent) = out.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;
        }
        fs::write(out, &rendered)
            .map_err(|e| format!("failed to write template to {}: {e}", out.display()))?;
    }
    Ok((template, rendered))
}

fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}
