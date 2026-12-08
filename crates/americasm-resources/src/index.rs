//! BLAKE3 file hash index, hot-reload manifest diffing, and resource catalog manager.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use crate::ResourceError;
use crate::graph::resolve_start_order;
use crate::manifest::{ResourceManifest, resolve_confined_path};

/// Classification of a file declared in `resource.toml`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum FileKind {
    SharedScript,
    ServerScript,
    ClientScript,
    NuiFile,
    StreamAsset,
}

impl FileKind {
    /// Returns true if clients are allowed to download this file over the BLAKE3 asset endpoint.
    ///
    /// Server-only scripts (`ServerScript`) are **NEVER** exposed to clients!
    pub const fn is_client_downloadable(self) -> bool {
        matches!(
            self,
            Self::SharedScript | Self::ClientScript | Self::NuiFile | Self::StreamAsset
        )
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SharedScript => "shared_script",
            Self::ServerScript => "server_script",
            Self::ClientScript => "client_script",
            Self::NuiFile => "nui_file",
            Self::StreamAsset => "stream_asset",
        }
    }
}

/// Indexed file entry with verified BLAKE3 hash and confined disk path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexedFile {
    pub rel_path: String,
    pub blake3_hex: String,
    pub size_bytes: u64,
    pub kind: FileKind,
    pub disk_path: PathBuf,
}

/// Complete indexed resource bundle ready for Lua VM loading and BLAKE3 asset serving.
#[derive(Clone, Debug)]
pub struct ResourceBundle {
    pub root_dir: PathBuf,
    pub manifest: ResourceManifest,
    pub files: BTreeMap<String, IndexedFile>,
}

impl ResourceBundle {
    /// Loads `resource.toml` from `root_dir`, confines & hashes every declared file with BLAKE3.
    pub fn load_from_dir(root_dir: &Path) -> Result<Self, ResourceError> {
        let manifest_path = root_dir.join("resource.toml");
        let manifest = ResourceManifest::load(&manifest_path)?;
        let mut files: BTreeMap<String, IndexedFile> = BTreeMap::new();

        let mut index_group = |paths: &[String], kind: FileKind| -> Result<(), ResourceError> {
            for rel in paths {
                let (norm, disk_path) = resolve_confined_path(root_dir, rel)?;
                if let Some(existing) = files.get(&norm)
                    && existing.kind != kind
                {
                    return Err(ResourceError::InvalidManifest(format!(
                        "conflicting FileKind for '{norm}': {:?} vs {:?}",
                        existing.kind, kind
                    )));
                }
                let data = fs::read(&disk_path).map_err(|source| ResourceError::Io {
                    path: disk_path.display().to_string(),
                    source,
                })?;
                let blake3_hex = blake3::hash(&data).to_hex().to_string();
                let size_bytes = data.len() as u64;
                files.insert(
                    norm.clone(),
                    IndexedFile {
                        rel_path: norm,
                        blake3_hex,
                        size_bytes,
                        kind,
                        disk_path,
                    },
                );
            }
            Ok(())
        };

        index_group(&manifest.scripts.shared, FileKind::SharedScript)?;
        index_group(&manifest.scripts.server, FileKind::ServerScript)?;
        index_group(&manifest.scripts.client, FileKind::ClientScript)?;
        index_group(&manifest.nui.files, FileKind::NuiFile)?;
        index_group(&manifest.stream.assets, FileKind::StreamAsset)?;

        Ok(Self {
            root_dir: root_dir.to_path_buf(),
            manifest,
            files,
        })
    }

    pub fn name(&self) -> &str {
        &self.manifest.resource.name
    }

    /// Reads all server-side Lua script sources in deterministic load order (`shared` then `server`).
    pub fn load_server_script_sources(&self) -> Result<Vec<(String, String)>, ResourceError> {
        let mut out = Vec::new();
        for rel in self
            .manifest
            .scripts
            .shared
            .iter()
            .chain(self.manifest.scripts.server.iter())
        {
            let entry = self
                .files
                .get(rel)
                .ok_or_else(|| ResourceError::UnsafePath(rel.clone()))?;
            let src = fs::read_to_string(&entry.disk_path).map_err(|source| ResourceError::Io {
                path: entry.disk_path.display().to_string(),
                source,
            })?;
            out.push((rel.clone(), src));
        }
        Ok(out)
    }

    /// Reads all client-side Lua script sources in deterministic load order (`shared` then `client`).
    pub fn load_client_script_sources(&self) -> Result<Vec<(String, String)>, ResourceError> {
        let mut out = Vec::new();
        for rel in self
            .manifest
            .scripts
            .shared
            .iter()
            .chain(self.manifest.scripts.client.iter())
        {
            let entry = self
                .files
                .get(rel)
                .ok_or_else(|| ResourceError::UnsafePath(rel.clone()))?;
            let src = fs::read_to_string(&entry.disk_path).map_err(|source| ResourceError::Io {
                path: entry.disk_path.display().to_string(),
                source,
            })?;
            out.push((rel.clone(), src));
        }
        Ok(out)
    }

    /// Returns all client-downloadable files (excludes server-only scripts!).
    pub fn client_files(&self) -> impl Iterator<Item = &IndexedFile> {
        self.files
            .values()
            .filter(|f| f.kind.is_client_downloadable())
    }

    /// Computes a hot-reload diff from `old` -> `self`.
    pub fn diff_from(&self, old: &Self) -> ManifestDiff {
        let mut added = Vec::new();
        let mut modified = Vec::new();
        let mut removed = Vec::new();

        for (rel, new_file) in &self.files {
            match old.files.get(rel) {
                None => added.push(new_file.clone()),
                Some(old_file) if old_file.blake3_hex != new_file.blake3_hex => {
                    modified.push(new_file.clone());
                }
                Some(_) => {}
            }
        }
        for rel in old.files.keys() {
            if !self.files.contains_key(rel) {
                removed.push(rel.clone());
            }
        }

        ManifestDiff {
            resource: self.name().to_owned(),
            added,
            modified,
            removed,
        }
    }
}

/// File-level BLAKE3 delta produced when restarting/refreshing a resource for hot-reload.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ManifestDiff {
    pub resource: String,
    pub added: Vec<IndexedFile>,
    pub modified: Vec<IndexedFile>,
    pub removed: Vec<String>,
}

impl ManifestDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.removed.is_empty()
    }

    /// Compact JSON payload for broadcasting hot-reload deltas to connected clients.
    /// Excludes server-only scripts so clients only fetch client/shared/NUI/stream hashes!
    pub fn to_client_json(&self) -> String {
        let changed: Vec<&IndexedFile> = self
            .added
            .iter()
            .chain(self.modified.iter())
            .filter(|f| f.kind.is_client_downloadable())
            .collect();
        let mut out = format!(
            r#"{{"resource":"{}","changed":["#,
            escape_json(&self.resource)
        );
        for (i, f) in changed.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                r#"{{"path":"{}","blake3":"{}","size":{},"kind":"{}"}}"#,
                escape_json(&f.rel_path),
                f.blake3_hex,
                f.size_bytes,
                f.kind.as_str()
            ));
        }
        out.push_str(r#"],"removed":["#);
        for (i, r) in self.removed.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!(r#""{}""#, escape_json(r)));
        }
        out.push_str("]}");
        out
    }
}

/// Scans a `resources/` directory, maintains discovered manifests, active running bundles,
/// and a strict BLAKE3 hash -> confined disk path lookup table for client asset serving.
pub struct ResourceCatalog {
    resources_dir: PathBuf,
    discovered: BTreeMap<String, ResourceBundle>,
    running: BTreeMap<String, ResourceBundle>,
    client_asset_by_hash: HashMap<String, IndexedFile>,
}

impl ResourceCatalog {
    pub fn new(resources_dir: impl Into<PathBuf>) -> Self {
        Self {
            resources_dir: resources_dir.into(),
            discovered: BTreeMap::new(),
            running: BTreeMap::new(),
            client_asset_by_hash: HashMap::new(),
        }
    }

    pub fn resources_dir(&self) -> &Path {
        &self.resources_dir
    }

    pub fn discovered(&self) -> &BTreeMap<String, ResourceBundle> {
        &self.discovered
    }

    pub fn running(&self) -> &BTreeMap<String, ResourceBundle> {
        &self.running
    }

    pub fn is_running(&self, name: &str) -> bool {
        self.running.contains_key(name)
    }

    /// Scans `resources_dir` for subdirectories containing `resource.toml` and indexes them.
    /// Returns the number of valid discovered resources (invalid manifests are returned as warnings).
    pub fn refresh(&mut self) -> (usize, Vec<(String, ResourceError)>) {
        self.discovered.clear();
        let mut errors = Vec::new();
        let Ok(entries) = fs::read_dir(&self.resources_dir) else {
            return (0, errors);
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || is_windows_reparse_point(&meta) || !meta.is_dir() {
                continue;
            }
            let manifest_path = path.join("resource.toml");
            let Ok(manifest_meta) = fs::symlink_metadata(&manifest_path) else {
                continue;
            };
            if manifest_meta.file_type().is_symlink()
                || is_windows_reparse_point(&manifest_meta)
                || !manifest_meta.is_file()
            {
                continue;
            }
            let dir_name = entry.file_name().to_string_lossy().to_string();
            match ResourceBundle::load_from_dir(&path) {
                Ok(bundle) => {
                    self.discovered.insert(bundle.name().to_owned(), bundle);
                }
                Err(err) => {
                    errors.push((dir_name, err));
                }
            }
        }
        (self.discovered.len(), errors)
    }

    /// Resolves start order for `targets` (including transitive dependencies) from discovered resources.
    pub fn resolve_order(&self, targets: &[String]) -> Result<Vec<String>, ResourceError> {
        let manifests: BTreeMap<String, ResourceManifest> = self
            .discovered
            .iter()
            .map(|(k, b)| (k.clone(), b.manifest.clone()))
            .collect();
        resolve_start_order(&manifests, targets)
    }

    /// Marks `name` (and its dependencies in topological order) as running, returning the
    /// bundles newly transitioned into the running state.
    pub fn start_with_deps(&mut self, name: &str) -> Result<Vec<ResourceBundle>, ResourceError> {
        let order = self.resolve_order(&[name.to_owned()])?;
        let mut started = Vec::new();
        for res_name in order {
            if self.running.contains_key(&res_name) {
                continue;
            }
            let bundle = self
                .discovered
                .get(&res_name)
                .cloned()
                .ok_or_else(|| ResourceError::MissingResource(res_name.clone()))?;
            self.running.insert(res_name, bundle.clone());
            started.push(bundle);
        }
        self.rebuild_asset_index();
        Ok(started)
    }

    /// Stops a running resource, returning its previous bundle if it was running.
    pub fn stop(&mut self, name: &str) -> Option<ResourceBundle> {
        let removed = self.running.remove(name);
        if removed.is_some() {
            self.rebuild_asset_index();
        }
        removed
    }

    /// Re-indexes `name` from disk, computes the [`ManifestDiff`] against the previous running
    /// version, updates the running catalog & BLAKE3 index, and returns `(new_bundle, diff)`.
    pub fn reload_resource(
        &mut self,
        name: &str,
    ) -> Result<(ResourceBundle, ManifestDiff), ResourceError> {
        let root_dir = self
            .running
            .get(name)
            .or_else(|| self.discovered.get(name))
            .map(|b| b.root_dir.clone())
            .ok_or_else(|| ResourceError::MissingResource(name.to_owned()))?;

        let new_bundle = ResourceBundle::load_from_dir(&root_dir)?;
        if new_bundle.name() != name {
            return Err(ResourceError::InvalidManifest(format!(
                "hot-reload cannot rename resource '{name}' to '{}'; stop and start the renamed resource explicitly",
                new_bundle.name()
            )));
        }
        let diff = match self.running.get(name) {
            Some(old) => new_bundle.diff_from(old),
            None => ManifestDiff {
                resource: new_bundle.name().to_owned(),
                added: new_bundle.files.values().cloned().collect(),
                modified: Vec::new(),
                removed: Vec::new(),
            },
        };
        self.discovered
            .insert(new_bundle.name().to_owned(), new_bundle.clone());
        self.running
            .insert(new_bundle.name().to_owned(), new_bundle.clone());
        self.rebuild_asset_index();
        Ok((new_bundle, diff))
    }

    /// O(1) lookup of a client-downloadable file by its exact 64-char lowercase BLAKE3 hex hash.
    /// Returns `None` for any unregistered hash or server-only script!
    pub fn lookup_client_asset_by_hash(&self, blake3_hex: &str) -> Option<&IndexedFile> {
        if blake3_hex.len() != 64
            || !blake3_hex
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return None;
        }
        self.client_asset_by_hash.get(blake3_hex)
    }

    /// Renders the active client asset manifest as JSON for `GET /manifest`.
    pub fn active_client_manifest_json(&self) -> String {
        let mut out = String::from(r#"{"resources":["#);
        for (ri, bundle) in self.running.values().enumerate() {
            if ri > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                r#"{{"name":"{}","version":"{}","files":["#,
                escape_json(bundle.name()),
                escape_json(&bundle.manifest.resource.version),
            ));
            for (fi, f) in bundle.client_files().enumerate() {
                if fi > 0 {
                    out.push(',');
                }
                out.push_str(&format!(
                    r#"{{"path":"{}","blake3":"{}","size":{},"kind":"{}"}}"#,
                    escape_json(&f.rel_path),
                    f.blake3_hex,
                    f.size_bytes,
                    f.kind.as_str()
                ));
            }
            out.push_str("]}");
        }
        out.push_str("]}");
        out
    }

    fn rebuild_asset_index(&mut self) {
        self.client_asset_by_hash.clear();
        for bundle in self.running.values() {
            for f in bundle.client_files() {
                self.client_asset_by_hash
                    .insert(f.blake3_hex.clone(), f.clone());
            }
        }
    }
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(windows)]
fn is_windows_reparse_point(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(not(windows))]
fn is_windows_reparse_point(_meta: &fs::Metadata) -> bool {
    false
}
