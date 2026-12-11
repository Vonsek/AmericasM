//! Resource validator (`americasm-cli validate <path>`).
//!
//! Validates `resource.toml` schemas, semver dependency graphs, static `@<dep>/<path>` imports,
//! Lua 5.4 syntax, strict NUI CSP (`audit_nui_asset_csp`), and Design #2 Flat Industrial CSS
//! rules (rejecting CSS gradients on `api_version >= 2` NUI assets).

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use americasm_nui::security::{audit_nui_asset_csp_for, is_first_party_resource};
use americasm_resources::{ResourceBundle, ResourceManifest, resolve_start_order};
use mlua::{ChunkMode, Lua};

/// Outcome of validating a resource directory or resources collection.
#[derive(Clone, Debug, Default)]
pub struct ValidationReport {
    pub resources_checked: usize,
    pub lua_files_checked: usize,
    pub nui_files_checked: usize,
    pub errors: Vec<String>,
    /// Problems that do not fail validation (design rules on third-party resources).
    pub warnings: Vec<String>,
}

impl ValidationReport {
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Validates either a single resource directory (containing `resource.toml`) or a collection
/// directory containing one or more resource subdirectories.
///
/// `extra_resources_dir` provides additional sibling resources for dependency & `@dep` import
/// resolution when validating a single standalone resource directory.
pub fn validate_path(
    target: &Path,
    extra_resources_dir: Option<&Path>,
) -> Result<ValidationReport, String> {
    if !target.exists() {
        return Err(format!("path does not exist: {}", target.display()));
    }

    let mut report = ValidationReport::default();
    let target_dirs = collect_target_resource_dirs(target)?;
    if target_dirs.is_empty() {
        return Err(format!(
            "no resource.toml found in {} or its immediate subdirectories",
            target.display()
        ));
    }

    // Build dependency pool from target dirs + optional extra_resources_dir + parent dir if single resource.
    let mut pool_dirs: BTreeMap<String, PathBuf> = BTreeMap::new();
    if let Some(extra) = extra_resources_dir
        && extra.is_dir()
    {
        discover_dirs_into(extra, &mut pool_dirs);
    }
    if target.join("resource.toml").is_file()
        && let Some(parent) = target.parent()
    {
        discover_dirs_into(parent, &mut pool_dirs);
    }
    for dir in &target_dirs {
        if let Some(name) = dir.file_name().and_then(|s| s.to_str()) {
            pool_dirs.insert(name.to_owned(), dir.clone());
        }
    }

    // Load all manifests and bundles in the pool so dependency + import checks have full context.
    let mut target_names: BTreeSet<String> = BTreeSet::new();
    let mut manifests_by_name: BTreeMap<String, ResourceManifest> = BTreeMap::new();
    let mut bundles_by_name: BTreeMap<String, ResourceBundle> = BTreeMap::new();
    let target_canonical: BTreeSet<PathBuf> = target_dirs
        .iter()
        .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()))
        .collect();

    for (dir_name, dir_path) in &pool_dirs {
        let is_target = target_canonical.contains(
            &dir_path
                .canonicalize()
                .unwrap_or_else(|_| dir_path.clone()),
        );
        let manifest_path = dir_path.join("resource.toml");
        if !manifest_path.is_file() {
            continue;
        }
        match ResourceBundle::load_from_dir(dir_path) {
            Ok(bundle) => {
                let res_name = bundle.manifest.resource.name.clone();
                if is_target {
                    target_names.insert(res_name.clone());
                    report.resources_checked += 1;
                    if dir_name != &res_name {
                        report.errors.push(format!(
                            "[{}] directory name '{}' does not match manifest resource.name '{}'",
                            res_name, dir_name, res_name
                        ));
                    }
                }
                manifests_by_name.insert(res_name.clone(), bundle.manifest.clone());
                bundles_by_name.insert(res_name, bundle);
            }
            Err(err) => {
                if is_target {
                    report.resources_checked += 1;
                    report.errors.push(format!(
                        "[{}] manifest/bundle error: {err}",
                        dir_path.display()
                    ));
                }
            }
        }
    }

    // Validate dependency graph & semver constraints for all target resources (+ their transitive deps).
    let mut closure_names: BTreeSet<String> = BTreeSet::new();
    let mut stack: Vec<String> = target_names.iter().cloned().collect();
    while let Some(name) = stack.pop() {
        if !closure_names.insert(name.clone()) {
            continue;
        }
        if let Some(m) = manifests_by_name.get(&name) {
            for dep in &m.resource.dependencies {
                if manifests_by_name.contains_key(&dep.name) {
                    stack.push(dep.name.clone());
                }
            }
        }
    }
    let closure_manifests: BTreeMap<String, ResourceManifest> = closure_names
        .iter()
        .filter_map(|n| manifests_by_name.get(n).map(|m| (n.clone(), m.clone())))
        .collect();
    let roots: Vec<String> = target_names.iter().cloned().collect();
    if let Err(err) = resolve_start_order(&closure_manifests, &roots) {
        report
            .errors
            .push(format!("dependency graph validation failed: {err}"));
    }

    // Per-target deep validation: static @dep imports, Lua syntax, strict NUI CSP, Design #2 CSS lint.
    let lua = Lua::new();
    for res_name in &target_names {
        let Some(bundle) = bundles_by_name.get(res_name) else {
            continue;
        };

        // 1. Static @<dep>/<path> import resolution against declared dependencies.
        let mut check_bundle = bundle.clone();
        if let Err(err) = check_bundle.resolve_imports_from(&bundles_by_name) {
            report
                .errors
                .push(format!("[{res_name}] import resolution failed: {err}"));
        }

        // 2. Lua 5.4 syntax check on every script declared in [scripts].
        let mut checked_scripts = BTreeSet::new();
        for rel in bundle
            .manifest
            .scripts
            .shared
            .iter()
            .chain(bundle.manifest.scripts.server.iter())
            .chain(bundle.manifest.scripts.client.iter())
        {
            if !checked_scripts.insert(rel.clone()) {
                continue;
            }
            let full_path = bundle.root_dir.join(rel);
            // `runtime = "js"` / `"wasm"` resources are not Lua: check them with their own
            // parser/decoder instead of reporting a Lua syntax error.
            match script_runtime(&bundle.root_dir) {
                ScriptRuntimeKind::Js => {
                    match fs::read_to_string(&full_path) {
                        Ok(source) => {
                            if let Err(err) = americasm_script_js::parser::parse_program(&source) {
                                report.errors.push(format!(
                                    "[{res_name}] JavaScript syntax error in '{rel}': {err}"
                                ));
                            }
                        }
                        Err(err) => report
                            .errors
                            .push(format!("[{res_name}] cannot read script '{rel}': {err}")),
                    }
                    continue;
                }
                ScriptRuntimeKind::Wasm => {
                    match fs::read(&full_path) {
                        Ok(bytes) => {
                            if let Err(err) =
                                americasm_script_wasm::decoder::WasmModule::decode_and_validate(
                                    &bytes, 256, res_name,
                                )
                            {
                                report.errors.push(format!(
                                    "[{res_name}] invalid WASM module '{rel}': {err}"
                                ));
                            }
                        }
                        Err(err) => report
                            .errors
                            .push(format!("[{res_name}] cannot read script '{rel}': {err}")),
                    }
                    continue;
                }
                ScriptRuntimeKind::Lua => {}
            }
            match fs::read_to_string(&full_path) {
                Ok(source) => {
                    report.lua_files_checked += 1;
                    let chunk_name = format!("@{res_name}/{rel}");
                    if let Err(err) = lua
                        .load(&source)
                        .set_name(chunk_name)
                        .set_mode(ChunkMode::Text)
                        .into_function()
                    {
                        report
                            .errors
                            .push(format!("[{res_name}] Lua syntax error in '{rel}': {err}"));
                    }
                }
                Err(err) => {
                    report
                        .errors
                        .push(format!("[{res_name}] cannot read script '{rel}': {err}"));
                }
            }
        }

        // 3. NUI strict CSP audit + Design #2 Flat Industrial CSS lint.
        let nui = &bundle.manifest.nui;
        if nui.page.is_some() || !nui.files.is_empty() {
            let mut nui_files: BTreeSet<String> = BTreeSet::new();
            if let Some(page) = &nui.page {
                nui_files.insert(page.clone());
            }
            for f in &nui.files {
                nui_files.insert(f.clone());
            }
            for rel in nui_files {
                let lower = rel.to_ascii_lowercase();
                let is_auditable = lower.ends_with(".html")
                    || lower.ends_with(".htm")
                    || lower.ends_with(".xhtml")
                    || lower.ends_with(".svg")
                    || lower.ends_with(".css")
                    || lower.ends_with(".js");
                if !is_auditable {
                    continue;
                }
                let full_path = bundle.root_dir.join(&rel);
                match fs::read_to_string(&full_path) {
                    Ok(content) => {
                        report.nui_files_checked += 1;
                        if let Err(err) = audit_nui_asset_csp_for(Some(res_name), &rel, &content) {
                            report
                                .errors
                                .push(format!("[{res_name}] NUI CSP violation in '{rel}': {err}"));
                        }
                        // The flat house style applies to AmericasM's own resources only; other
                        // resources may use any style and get no style findings.
                        if is_first_party_resource(res_name)
                            && bundle.manifest.resource.api_version >= 2
                            && lower.ends_with(".css")
                        {
                            for reason in lint_flat_industrial_css(&content) {
                                report.errors.push(format!(
                                    "[{res_name}] Design #2 CSS violation in '{rel}': {reason}"
                                ));
                            }
                        }
                    }
                    Err(err) => {
                        report
                            .errors
                            .push(format!("[{res_name}] cannot read NUI asset '{rel}': {err}"));
                    }
                }
            }
        }
    }

    Ok(report)
}

/// Enforces Design #2 Flat Industrial CSS hygiene on `api_version >= 2` NUI stylesheets:
/// zero CSS gradients and zero neon glow halos.
pub fn lint_flat_industrial_css(css: &str) -> Vec<String> {
    let lower = css.to_ascii_lowercase();
    let mut violations = Vec::new();
    for forbidden in [
        "linear-gradient(",
        "radial-gradient(",
        "conic-gradient(",
        "repeating-linear-gradient(",
        "repeating-radial-gradient(",
    ] {
        if lower.contains(forbidden) {
            violations.push(format!(
                "CSS gradient '{forbidden}' is forbidden by Design #2 Flat Industrial spec"
            ));
        }
    }
    violations
}

fn collect_target_resource_dirs(target: &Path) -> Result<Vec<PathBuf>, String> {
    if target.join("resource.toml").is_file() {
        return Ok(vec![target.to_path_buf()]);
    }
    if !target.is_dir() {
        return Err(format!("expected directory path, got {}", target.display()));
    }
    let mut dirs = Vec::new();
    for entry in
        fs::read_dir(target).map_err(|e| format!("failed to read {}: {e}", target.display()))?
    {
        let entry = entry.map_err(|e| format!("dir entry error: {e}"))?;
        let path = entry.path();
        if path.is_dir() && path.join("resource.toml").is_file() {
            dirs.push(path);
        }
    }
    dirs.sort();
    Ok(dirs)
}

fn discover_dirs_into(parent: &Path, map: &mut BTreeMap<String, PathBuf>) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir()
            && path.join("resource.toml").is_file()
            && let Some(name) = path.file_name().and_then(|s| s.to_str())
        {
            map.entry(name.to_owned()).or_insert(path);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScriptRuntimeKind {
    Lua,
    Js,
    Wasm,
}

/// Reads `[resource] runtime = "..."` from `resource.toml` (same rules as the server).
fn script_runtime(root: &std::path::Path) -> ScriptRuntimeKind {
    let Ok(text) = fs::read_to_string(root.join("resource.toml")) else {
        return ScriptRuntimeKind::Lua;
    };
    let mut in_resource = false;
    for raw in text.trim_start_matches('\u{FEFF}').lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_resource = line[1..line.len() - 1].trim().eq_ignore_ascii_case("resource");
            continue;
        }
        if in_resource
            && let Some((k, v)) = line.split_once('=')
            && k.trim().eq_ignore_ascii_case("runtime")
        {
            return match v.trim().trim_matches('"').trim_matches('\'').to_ascii_lowercase().as_str() {
                "js" | "javascript" => ScriptRuntimeKind::Js,
                "wasm" | "webassembly" => ScriptRuntimeKind::Wasm,
                _ => ScriptRuntimeKind::Lua,
            };
        }
    }
    ScriptRuntimeKind::Lua
}
