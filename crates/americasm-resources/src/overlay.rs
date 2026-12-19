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

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::index::{is_node_script, is_typescript};
use crate::manifest::validate_relative_path;

type Files = BTreeMap<String, Arc<[u8]>>;

static ROOTS: RwLock<Vec<(PathBuf, Arc<Files>)>> = RwLock::new(Vec::new());
static COUNT: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum OverlayError {
    #[error("the protected resource has no resource.toml")]
    NoManifest,
    #[error("the resource folder or a registration with this name already exists")]
    Collision,
    #[error("duplicate file '{0}' in a protected resource")]
    Duplicate(String),
    #[error("unsafe path '{0}' in a protected resource")]
    UnsafePath(String),
    #[error(
        "'{0}' cannot be in a protected resource (the engine or a runtime must open it as a real file)"
    )]
    Unsupported(String),
}

/// Catalog-owned registrations. The path index lets the ordinary script and asset readers
/// resolve virtual files. Only the owning catalog discovers them, including during refresh.
#[derive(Default)]
pub struct Scope {
    roots: Mutex<Vec<PathBuf>>,
}

impl Scope {
    pub fn register(&self, root: &Path, files: Vec<(String, Vec<u8>)>) -> Result<(), OverlayError> {
        if !vacant(root) {
            return Err(OverlayError::Collision);
        }
        let mut map = Files::new();
        let mut paths = BTreeSet::new();
        for (rel, data) in files {
            let norm = validate_relative_path(&rel).map_err(|_| OverlayError::UnsafePath(rel))?;
            let lower = norm.to_ascii_lowercase();
            if lower.ends_with(".dll")
                || is_node_script(&norm)
                || is_typescript(&norm)
                || lower.starts_with("stream/")
            {
                return Err(OverlayError::Unsupported(norm));
            }
            if !paths.insert(lower) {
                return Err(OverlayError::Duplicate(norm));
            }
            map.insert(norm, Arc::from(data));
        }
        if !map.contains_key("resource.toml") {
            return Err(OverlayError::NoManifest);
        }
        let mut owned = self.roots.lock().unwrap_or_else(|e| e.into_inner());
        let mut roots = ROOTS.write().unwrap_or_else(|e| e.into_inner());
        if roots
            .iter()
            .any(|(r, _)| r.starts_with(root) || root.starts_with(r))
        {
            return Err(OverlayError::Collision);
        }
        roots.push((root.to_path_buf(), Arc::new(map)));
        owned.push(root.to_path_buf());
        COUNT.store(roots.len(), Ordering::Release);
        Ok(())
    }

    pub fn unregister(&self, root: &Path) {
        let mut owned = self.roots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = owned.iter().position(|p| p == root) {
            remove(&owned.swap_remove(i));
        }
    }

    pub fn roots(&self) -> Vec<PathBuf> {
        self.roots.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        for root in self.roots.get_mut().unwrap_or_else(|e| e.into_inner()) {
            remove(root);
        }
    }
}

fn remove(root: &Path) {
    let mut roots = ROOTS.write().unwrap_or_else(|e| e.into_inner());
    roots.retain(|(r, _)| r != root);
    COUNT.store(roots.len(), Ordering::Release);
}

pub(crate) fn vacant(root: &Path) -> bool {
    std::fs::symlink_metadata(root).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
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
pub(crate) fn files_of(root: &Path) -> Option<Arc<Files>> {
    if COUNT.load(Ordering::Acquire) == 0 {
        return None;
    }
    ROOTS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(r, _)| r == root)
        .map(|(_, f)| Arc::clone(f))
}

/// The bytes of `path` when it lies in a virtual folder. `None` for every real path.
pub fn lookup(path: &Path) -> Option<std::io::Result<Arc<[u8]>>> {
    if COUNT.load(Ordering::Acquire) == 0 {
        return None;
    }
    let roots = ROOTS.read().unwrap_or_else(|e| e.into_inner());
    for (root, files) in roots.iter() {
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let key = rel.to_string_lossy().replace('\\', "/");
        // Never mix a missing overlay file with a file added on disk later.
        return Some(
            files
                .get(&key)
                .cloned()
                .ok_or_else(|| std::io::ErrorKind::NotFound.into()),
        );
    }
    None
}
