//! `doctor`: offline server-directory health checks built on `americasm-resources` APIs.

use std::fs;
use std::path::Path;

use americasm_resources::{
    MAX_FXMANIFEST_BYTES, MAX_RESOURCE_TOML_BYTES, ResourceCatalog, parse_fxmanifest,
    validate_resource_name,
};

const MAX_GLOB_DOUBLE_STARS: usize = 4;
const MAX_WALK_DEPTH: usize = 32;
const FX_NAMES: [&str; 2] = ["fxmanifest.lua", "__resource.lua"];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Severity {
    Warn,
    Error,
}

#[derive(Debug)]
pub struct Finding {
    pub severity: Severity,
    pub path: String,
    pub message: String,
}

impl std::fmt::Display for Finding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self.severity {
            Severity::Warn => "WARN",
            Severity::Error => "ERROR",
        };
        write!(f, "{s} {}: {}", self.path, self.message)
    }
}

pub fn has_errors(findings: &[Finding]) -> bool {
    findings.iter().any(|f| f.severity == Severity::Error)
}

fn is_category(name: &str) -> bool {
    name.starts_with('[') && name.ends_with(']')
}

fn collect_dirs(dir: &Path, depth: usize, out: &mut Vec<(std::path::PathBuf, String)>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut v: Vec<_> = rd.flatten().collect();
    v.sort_by_key(|e| e.file_name());
    for e in v {
        let Ok(m) = fs::symlink_metadata(e.path()) else {
            continue;
        };
        if m.file_type().is_symlink() || !m.is_dir() {
            continue;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        if is_category(&name) {
            if depth < 4 {
                collect_dirs(&e.path(), depth + 1, out);
            }
        } else {
            out.push((e.path(), name));
        }
    }
}

fn find_symlinks(dir: &Path, depth: usize, out: &mut Vec<String>) {
    if depth > MAX_WALK_DEPTH {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(m) = fs::symlink_metadata(e.path()) else {
            continue;
        };
        if m.file_type().is_symlink() {
            out.push(e.path().display().to_string());
        } else if m.is_dir() {
            find_symlinks(&e.path(), depth + 1, out);
        }
    }
}

/// Quoted string literals of a Lua-ish manifest that contain more than the allowed `**` segments.
fn pathological_globs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for q in ['"', '\''] {
        for (i, lit) in text.split(q).enumerate() {
            if i % 2 == 1 && lit.matches("**").count() > MAX_GLOB_DOUBLE_STARS {
                out.push(lit.to_owned());
            }
        }
    }
    out
}

pub fn run_doctor(server_dir: &Path) -> Vec<Finding> {
    let mut out = Vec::new();
    let mut add = |severity, path: &Path, message: String| {
        out.push(Finding {
            severity,
            path: path.display().to_string(),
            message,
        });
    };
    let root = if server_dir.join("resources").is_dir() {
        server_dir.join("resources")
    } else {
        server_dir.to_path_buf()
    };
    if !root.is_dir() {
        add(Severity::Error, &root, "not a directory".into());
        return out;
    }

    let mut dirs = Vec::new();
    collect_dirs(&root, 0, &mut dirs);
    for (path, name) in &dirs {
        if let Err(e) = validate_resource_name(name) {
            add(
                Severity::Error,
                path,
                format!("invalid resource folder name: {e}"),
            );
        }
        let mut syms = Vec::new();
        find_symlinks(path, 0, &mut syms);
        for s in syms {
            add(
                Severity::Error,
                Path::new(&s),
                "symlink inside resource folder".into(),
            );
        }
        let toml = path.join("resource.toml");
        if let Ok(m) = fs::metadata(&toml)
            && m.len() > MAX_RESOURCE_TOML_BYTES
        {
            add(
                Severity::Error,
                &toml,
                format!("manifest larger than {MAX_RESOURCE_TOML_BYTES} bytes"),
            );
        }
        for n in FX_NAMES {
            let fx = path.join(n);
            let Ok(m) = fs::metadata(&fx) else { continue };
            if m.len() > MAX_FXMANIFEST_BYTES as u64 {
                add(
                    Severity::Error,
                    &fx,
                    format!("manifest larger than {MAX_FXMANIFEST_BYTES} bytes"),
                );
                continue;
            }
            let Ok(text) = fs::read_to_string(&fx) else {
                continue;
            };
            for g in pathological_globs(&text) {
                add(
                    Severity::Error,
                    &fx,
                    format!("pathological glob (> {MAX_GLOB_DOUBLE_STARS} '**'): {g}"),
                );
            }
            if let Err(e) = parse_fxmanifest(&text) {
                add(Severity::Error, &fx, format!("fxmanifest parse error: {e}"));
            }
        }
    }

    // Duplicate names / bad manifests come from the catalog scan; fxmanifest import is off so the
    // doctor never writes generated resource.toml files.
    let mut cat = ResourceCatalog::new(&root);
    cat.set_import_fxmanifest(false);
    let (_, errors) = cat.refresh();
    for (dir, e) in errors {
        add(Severity::Error, &root.join(dir), e.to_string());
    }
    let names: Vec<String> = cat.discovered().keys().cloned().collect();
    for n in &names {
        if let Err(e) = cat.resolve_order(std::slice::from_ref(n)) {
            add(
                Severity::Error,
                &cat.discovered()[n].root_dir,
                format!("dependency problem: {e}"),
            );
        }
    }
    out
}
