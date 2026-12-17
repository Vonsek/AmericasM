//! In-memory resources: files that exist only in memory, under a virtual folder.
//!
//! Protected (paid) resources are opened from their encrypted file into memory and registered
//! here, so the plain files never touch the disk. A registered root behaves like a resource
//! folder for the bundle loader, the catalog and every file read that goes through
//! [`crate::private_cache::read`]. With nothing registered every function is a quick no-op and
//! the on-disk path is unchanged.
//!
//! Only plain script and page files are supported. Files the engine opens by path (stream
//! assets), .NET assemblies and Node.js scripts need a real file and are refused at
//! registration.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::index::{is_assembly, is_node_script};
use crate::manifest::validate_relative_path;

type Files = BTreeMap<String, Vec<u8>>;

static ROOTS: RwLock<Vec<(PathBuf, Files)>> = RwLock::new(Vec::new());
static COUNT: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum OverlayError {
    #[error("the protected resource has no resource.toml")]
    NoManifest,
    #[error("unsafe path '{0}' in a protected resource")]
    UnsafePath(String),
    #[error(
        "'{0}' cannot be in a protected resource (the engine or a runtime must open it as a real file)"
    )]
    Unsupported(String),
}

/// Makes `root` a virtual resource folder holding `files` (relative path to bytes). Replaces a
/// previous registration of the same root.
pub fn register(root: &Path, files: Vec<(String, Vec<u8>)>) -> Result<(), OverlayError> {
    let mut map = Files::new();
    for (rel, data) in files {
        let norm =
            validate_relative_path(&rel).map_err(|_| OverlayError::UnsafePath(rel.clone()))?;
        let lower = norm.to_ascii_lowercase();
        if is_assembly(&norm) || is_node_script(&norm) || lower.starts_with("stream/") {
            return Err(OverlayError::Unsupported(norm));
        }
        map.insert(norm, data);
    }
    if !map.contains_key("resource.toml") {
        return Err(OverlayError::NoManifest);
    }
    let mut roots = ROOTS.write().unwrap_or_else(|e| e.into_inner());
    roots.retain(|(r, _)| r != root);
    roots.push((root.to_path_buf(), map));
    COUNT.store(roots.len(), Ordering::Release);
    Ok(())
}

/// Forgets a virtual folder (its bytes are dropped).
pub fn unregister(root: &Path) {
    let mut roots = ROOTS.write().unwrap_or_else(|e| e.into_inner());
    roots.retain(|(r, _)| r != root);
    COUNT.store(roots.len(), Ordering::Release);
}

/// Forgets everything (tests).
pub fn clear() {
    let mut roots = ROOTS.write().unwrap_or_else(|e| e.into_inner());
    roots.clear();
    COUNT.store(0, Ordering::Release);
}

/// The virtual folders, for the catalog to index.
pub fn roots() -> Vec<PathBuf> {
    if COUNT.load(Ordering::Acquire) == 0 {
        return Vec::new();
    }
    ROOTS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(r, _)| r.clone())
        .collect()
}

/// Whether `root` is a registered virtual folder.
pub fn is_root(root: &Path) -> bool {
    COUNT.load(Ordering::Acquire) != 0
        && ROOTS
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|(r, _)| r == root)
}

/// The files of a virtual folder, in path order.
pub fn files_of(root: &Path) -> Option<Vec<(String, Vec<u8>)>> {
    if COUNT.load(Ordering::Acquire) == 0 {
        return None;
    }
    ROOTS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(r, _)| r == root)
        .map(|(_, f)| f.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
}

/// The bytes of `path` when it lies in a virtual folder. `None` for every real path.
pub fn lookup(path: &Path) -> Option<Vec<u8>> {
    if COUNT.load(Ordering::Acquire) == 0 {
        return None;
    }
    let roots = ROOTS.read().unwrap_or_else(|e| e.into_inner());
    for (root, files) in roots.iter() {
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let key = rel.to_string_lossy().replace('\\', "/");
        return files.get(&key).cloned();
    }
    None
}
