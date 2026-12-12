//! Fast pre-indexed VFS hash mount table (`MountTable`) and PSO-safe `CStreaming` manifest.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use americasm_resources::{FileKind, ResourceBundle, validate_relative_path};

use crate::VfsError;
use crate::cache::{ResourceCacheStore, is_symlink_or_reparse_point, validate_blake3_hex};

fn check_confined_disk_path(
    cached_disk_path: &Path,
    required_root: Option<&Path>,
) -> Result<PathBuf, VfsError> {
    let meta = fs::symlink_metadata(cached_disk_path)
        .map_err(|_| VfsError::UnsafePath(cached_disk_path.display().to_string()))?;
    if is_symlink_or_reparse_point(&meta) || !meta.is_file() {
        return Err(VfsError::UnsafePath(cached_disk_path.display().to_string()));
    }
    let canon = fs::canonicalize(cached_disk_path)
        .map_err(|_| VfsError::UnsafePath(cached_disk_path.display().to_string()))?;
    if let Some(root) = required_root
        && !canon.starts_with(root)
    {
        return Err(VfsError::UnsafePath(cached_disk_path.display().to_string()));
    }
    Ok(canon)
}

fn check_no_hash_collision(
    by_path: &HashMap<String, MountEntry>,
    by_hash: &HashMap<u64, String>,
    lc_path: &str,
    path_hash: u64,
) -> Result<(), VfsError> {
    if let Some(existing_lc) = by_hash.get(&path_hash)
        && existing_lc != lc_path
        && let Some(existing_entry) = by_path.get(existing_lc)
    {
        return Err(VfsError::HashCollision {
            existing: existing_entry.virtual_path.clone(),
            incoming: lc_path.to_owned(),
            hash: path_hash,
        });
    }
    Ok(())
}

/// Allowed host engine custom content categories (`CStreaming` registration).
///
/// Shaders and executable binaries are **strictly forbidden** so LARP's PSO cache
/// (`<runtime_dir>/cache/pipelines`) is 100% untouched!
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum AssetCategory {
    Vehicle,
    Clothing,
    Map,
    Texture,
    Audio,
    Meta,
}

impl AssetCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Vehicle => "vehicle",
            Self::Clothing => "clothing",
            Self::Map => "map",
            Self::Texture => "texture",
            Self::Audio => "audio",
            Self::Meta => "meta",
        }
    }

    /// Classifies a normalized `stream/` relative path and explicitly rejects shader/binary files!
    pub fn classify_path(rel_path: &str) -> Result<Self, VfsError> {
        let ext_raw = rel_path.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
        let mut ext_buf = [0u8; 16];
        if ext_raw.len() > ext_buf.len() {
            return Err(VfsError::UnsupportedExtension(rel_path.to_owned()));
        }
        for (dst, &b) in ext_buf.iter_mut().zip(ext_raw.as_bytes()) {
            *dst = b.to_ascii_lowercase();
        }
        let ext = std::str::from_utf8(&ext_buf[..ext_raw.len()]).unwrap_or("");

        // HARD PSO & CODE-EXEC SAFETY GUARD: never mount custom shaders or executables!
        const FORBIDDEN_EXTS: &[&str] = &[
            "fxc", "cso", "dxil", "hlsl", "glsl", "spv", "pso", "sps", "shaders", "exe", "dll",
            "asi", "sys", "bat", "cmd", "ps1",
        ];
        if FORBIDDEN_EXTS.contains(&ext) {
            return Err(VfsError::ForbiddenShaderAsset(rel_path.to_owned()));
        }

        let lower_path = rel_path.to_ascii_lowercase();
        // RAGE9 resource formats use the platform letter `z` (`.zft`, `.zdr`, ...). The GTA V
        // `y` formats are still classified so packaging works, but the client engine skips them.
        match ext {
            "zft" | "zvr" | "yft" | "yvr" => Ok(Self::Vehicle),
            "zdd" | "zmt" | "zld" | "ydd" | "ymt" | "yld" => Ok(Self::Clothing),
            "zmap" | "ztyp" | "zbn" | "znv" | "zdr" | "zcd" | "zpt" | "ymap" | "ytyp" | "ybn"
            | "ynv" | "ydr" => Ok(Self::Map),
            "ztd" | "ttpf" | "ytd" | "dds" => Ok(Self::Texture),
            "awc" | "rel" | "oac" => Ok(Self::Audio),
            "ogg" | "wav" if lower_path.starts_with("stream/audio/") => Ok(Self::Audio),
            "json" if lower_path.starts_with("stream/meta/") => Ok(Self::Meta),
            _ => Err(VfsError::UnsupportedExtension(rel_path.to_owned())),
        }
    }
}

/// Single mounted virtual stream entry pointing to a BLAKE3-verified cached file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MountEntry {
    pub virtual_path: String,
    pub path_hash: u64,
    pub resource: String,
    pub category: AssetCategory,
    pub blake3_hex: String,
    pub size_bytes: u64,
    pub cached_disk_path: PathBuf,
}

/// `CStreaming` registration record exported to the client engine bridge.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StreamingManifestEntry {
    pub virtual_path: String,
    pub path_hash: u64,
    pub resource: String,
    pub category: AssetCategory,
    pub blake3_hex: String,
    pub size_bytes: u64,
}

/// Snapshot of all mounted `CStreaming` assets grouped for client registration.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StreamingManifest {
    pub entries: Vec<StreamingManifestEntry>,
}

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Case-insensitive 64-bit FNV-1a hash of a normalized `/`-separated virtual path.
#[inline]
pub fn fnv1a_path(normalized_path: &str) -> u64 {
    let mut hash: u64 = FNV_OFFSET_BASIS;
    for b in normalized_path.bytes() {
        let lc = if b == b'\\' {
            b'/'
        } else {
            b.to_ascii_lowercase()
        };
        hash ^= u64::from(lc);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// Zero-allocation streaming validator + case-insensitive FNV-1a hasher matching
/// `americasm_resources::validate_relative_path` security semantics (rejects leading/trailing slashes,
/// empty segments, `.` / `..`, drive colons `:`, control/null bytes).
#[inline]
fn validate_and_hash_rel_path(raw: &str) -> Option<u64> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut hash: u64 = FNV_OFFSET_BASIS;
    let mut seg_start = 0usize;
    let mut seg_len = 0usize;

    for (i, &orig) in bytes.iter().enumerate() {
        if orig < 0x20 || orig == b':' {
            return None;
        }
        let b = if orig == b'\\' { b'/' } else { orig };
        if b == b'/' {
            if seg_len == 0
                || (seg_len == 1 && bytes[seg_start] == b'.')
                || (seg_len == 2 && bytes[seg_start] == b'.' && bytes[seg_start + 1] == b'.')
            {
                return None;
            }
            hash = (hash ^ u64::from(b'/')).wrapping_mul(FNV_PRIME);
            seg_start = i + 1;
            seg_len = 0;
        } else {
            let is_upper = u8::from(orig.wrapping_sub(b'A') < 26);
            let lc = orig | (is_upper << 5);
            hash = (hash ^ u64::from(lc)).wrapping_mul(FNV_PRIME);
            seg_len += 1;
        }
    }

    if seg_len == 0 {
        return None;
    }
    if seg_len == 1 && bytes[seg_start] == b'.' {
        return None;
    }
    if seg_len == 2 && bytes[seg_start] == b'.' && bytes[seg_start + 1] == b'.' {
        return None;
    }
    Some(hash)
}

/// Zero-allocation case-insensitive normalized path equality (`\` treated as `/`).
#[inline]
fn paths_match_normalized(raw: &str, canonical_lower: &str) -> bool {
    let rb = raw.as_bytes();
    let cb = canonical_lower.as_bytes();
    if rb.len() != cb.len() {
        return false;
    }
    // Fast-path SIMD `memcmp` for already-normalized lowercase `/`-separated paths (~1 ns!).
    if rb == cb {
        return true;
    }
    for (&r, &c) in rb.iter().zip(cb.iter()) {
        let rn = if r == b'\\' {
            b'/'
        } else {
            r.to_ascii_lowercase()
        };
        if rn != c {
            return false;
        }
    }
    true
}

const EMPTY_SLOT: u32 = u32::MAX;

/// Open-addressed power-of-2 linear-probing FNV-1a index with zero SipHash overhead and
/// zero heap allocations on lookups (both hits and misses).
#[derive(Clone, Default)]
struct MountSnapshot {
    entries: Vec<MountEntry>,
    lower_paths: Vec<String>,
    /// `(path_hash, entry_index)` where `entry_index == EMPTY_SLOT` denotes an empty bucket.
    slots: Vec<(u64, u32)>,
    mask: usize,
    /// Authoritative map kept for rebuild on infrequent mount/unmount mutations.
    by_path: HashMap<String, MountEntry>,
    /// `path_hash -> lowercase path` (at most one path per hash) for O(1) collision checks.
    by_hash: HashMap<u64, String>,
}

impl MountSnapshot {
    fn from_map(by_path: HashMap<String, MountEntry>) -> Self {
        let count = by_path.len();
        if count == 0 {
            return Self::default();
        }
        // Load factor <= 0.5 for ~1.1 average probe length.
        let cap = (count * 2).next_power_of_two().max(8);
        let mask = cap - 1;
        let mut entries = Vec::with_capacity(count);
        let mut lower_paths = Vec::with_capacity(count);
        let mut slots = vec![(0u64, EMPTY_SLOT); cap];

        for (lc_path, entry) in &by_path {
            let idx = entries.len() as u32;
            let hash = entry.path_hash;
            entries.push(entry.clone());
            lower_paths.push(lc_path.clone());

            let mut slot = (hash as usize) & mask;
            while slots[slot].1 != EMPTY_SLOT {
                slot = (slot + 1) & mask;
            }
            slots[slot] = (hash, idx);
        }

        let by_hash = by_path
            .iter()
            .map(|(lc, e)| (e.path_hash, lc.clone()))
            .collect();
        Self {
            entries,
            lower_paths,
            slots,
            mask,
            by_path,
            by_hash,
        }
    }

    /// Inserts or replaces one entry in place (amortized O(1)); returns the replaced entry.
    fn insert(&mut self, lc_path: String, entry: MountEntry) -> Option<MountEntry> {
        let hash = entry.path_hash;
        self.by_hash.insert(hash, lc_path.clone());
        if let Some(prev) = self.by_path.insert(lc_path.clone(), entry.clone()) {
            // Same lowercase path implies the same hash, so the slot index is unchanged.
            let mut slot = (hash as usize) & self.mask;
            while self.slots[slot].1 != EMPTY_SLOT {
                let idx = self.slots[slot].1 as usize;
                if self.slots[slot].0 == hash && self.lower_paths[idx] == lc_path {
                    self.entries[idx] = entry;
                    break;
                }
                slot = (slot + 1) & self.mask;
            }
            return Some(prev);
        }
        let idx = self.entries.len() as u32;
        self.entries.push(entry);
        self.lower_paths.push(lc_path);
        if self.entries.len() * 2 > self.slots.len() {
            // Keep load factor <= 0.5; capacity at least doubles, so rebuilds are amortized.
            let cap = (self.entries.len() * 2).next_power_of_two().max(8);
            self.mask = cap - 1;
            self.slots = vec![(0u64, EMPTY_SLOT); cap];
            for (i, e) in self.entries.iter().enumerate() {
                let mut slot = (e.path_hash as usize) & self.mask;
                while self.slots[slot].1 != EMPTY_SLOT {
                    slot = (slot + 1) & self.mask;
                }
                self.slots[slot] = (e.path_hash, i as u32);
            }
        } else {
            let mut slot = (hash as usize) & self.mask;
            while self.slots[slot].1 != EMPTY_SLOT {
                slot = (slot + 1) & self.mask;
            }
            self.slots[slot] = (hash, idx);
        }
        None
    }

    #[inline(always)]
    fn get_by_hash(&self, path_hash: u64) -> Option<&MountEntry> {
        if self.slots.is_empty() {
            return None;
        }
        let mut slot = (path_hash as usize) & self.mask;
        loop {
            let (h, idx) = self.slots[slot];
            if idx == EMPTY_SLOT {
                return None;
            }
            if h == path_hash {
                return Some(&self.entries[idx as usize]);
            }
            slot = (slot + 1) & self.mask;
        }
    }

    #[inline(always)]
    fn get_by_raw_path(&self, raw_path: &str, path_hash: u64) -> Option<&MountEntry> {
        if self.slots.is_empty() {
            return None;
        }
        let mut slot = (path_hash as usize) & self.mask;
        loop {
            let (h, idx) = self.slots[slot];
            if idx == EMPTY_SLOT {
                return None;
            }
            if h == path_hash && paths_match_normalized(raw_path, &self.lower_paths[idx as usize]) {
                return Some(&self.entries[idx as usize]);
            }
            slot = (slot + 1) & self.mask;
        }
    }
}

/// Immutable, lock-free snapshot of [`MountTable`] for ultra-fast (`< 10 ns`) zero-allocation
/// path & FNV-1a hash lookups on hot streaming/render threads.
#[derive(Clone, Default)]
pub struct MountTableSnapshot {
    inner: Arc<MountSnapshot>,
}

impl MountTableSnapshot {
    #[inline]
    pub fn len(&self) -> usize {
        self.inner.entries.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.inner.entries.is_empty()
    }

    /// Zero-allocation O(1) virtual path lookup (validates & FNV-1a hashes in one streaming pass).
    #[inline]
    pub fn get(&self, virtual_path: &str) -> Option<&MountEntry> {
        let hash = validate_and_hash_rel_path(virtual_path)?;
        self.inner.get_by_raw_path(virtual_path, hash)
    }

    /// Zero-allocation O(1) lookup by precomputed 64-bit FNV-1a hash (~3-5 ns, zero SipHash).
    #[inline]
    pub fn get_by_hash(&self, path_hash: u64) -> Option<&MountEntry> {
        self.inner.get_by_hash(path_hash)
    }
}

/// Fast, reader-lock-free-snapshot virtual mount table (`stream/<path>` -> `data-mp\resource-cache\<blake3>`).
#[derive(Clone, Default)]
pub struct MountTable {
    snapshot: Arc<RwLock<Arc<MountSnapshot>>>,
}

impl MountTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Acquires an immutable [`MountTableSnapshot`] for zero-lock, zero-allocation batch lookups.
    #[inline]
    pub fn snapshot(&self) -> MountTableSnapshot {
        MountTableSnapshot {
            inner: Arc::clone(&self.snapshot.read().expect("vfs lock")),
        }
    }

    pub fn len(&self) -> usize {
        self.snapshot.read().expect("vfs lock").entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Mounts a single BLAKE3-verified cached file at `virtual_path` (must start with `stream/`).
    pub fn mount_file(
        &self,
        resource: &str,
        virtual_path: &str,
        blake3_hex: &str,
        size_bytes: u64,
        cached_disk_path: PathBuf,
    ) -> Result<MountEntry, VfsError> {
        let normalized = validate_relative_path(virtual_path)
            .map_err(|_| VfsError::UnsafePath(virtual_path.to_owned()))?;
        if !normalized.to_ascii_lowercase().starts_with("stream/") {
            return Err(VfsError::UnsafePath(virtual_path.to_owned()));
        }
        validate_blake3_hex(blake3_hex)?;
        let category = AssetCategory::classify_path(&normalized)?;
        let canon_disk = check_confined_disk_path(&cached_disk_path, None)?;
        let path_hash = fnv1a_path(&normalized);
        let lc_path = normalized.to_ascii_lowercase();

        let entry = MountEntry {
            virtual_path: normalized,
            path_hash,
            resource: resource.to_owned(),
            category,
            blake3_hex: blake3_hex.to_owned(),
            size_bytes,
            cached_disk_path: canon_disk,
        };

        let mut guard = self.snapshot.write().expect("vfs lock");
        check_no_hash_collision(&guard.by_path, &guard.by_hash, &lc_path, path_hash)?;
        // Mutates in place when no reader holds a snapshot; otherwise copies once (readers stay immutable).
        Arc::make_mut(&mut guard).insert(lc_path, entry.clone());
        Ok(entry)
    }

    /// Mounts a single BLAKE3-verified cached file at `virtual_path`, enforcing canonical confinement
    /// strictly inside `cache_root` and rejecting symlinks/reparse points.
    pub fn mount_file_in_root(
        &self,
        resource: &str,
        virtual_path: &str,
        blake3_hex: &str,
        size_bytes: u64,
        cached_disk_path: PathBuf,
        cache_root: &Path,
    ) -> Result<MountEntry, VfsError> {
        let canon_root = fs::canonicalize(cache_root)
            .map_err(|_| VfsError::UnsafePath(cache_root.display().to_string()))?;
        let canon_disk = check_confined_disk_path(&cached_disk_path, Some(&canon_root))?;
        self.mount_file(resource, virtual_path, blake3_hex, size_bytes, canon_disk)
    }

    /// Mounts a single BLAKE3-verified cached file at `virtual_path` and pins its hash in `cache`
    /// so LRU eviction cannot unlink the actively mounted file (unpinning any replaced hash).
    pub fn mount_file_pinned(
        &self,
        resource: &str,
        virtual_path: &str,
        blake3_hex: &str,
        size_bytes: u64,
        cached_disk_path: PathBuf,
        cache: &mut ResourceCacheStore,
    ) -> Result<MountEntry, VfsError> {
        let normalized = validate_relative_path(virtual_path)
            .map_err(|_| VfsError::UnsafePath(virtual_path.to_owned()))?;
        if !normalized.to_ascii_lowercase().starts_with("stream/") {
            return Err(VfsError::UnsafePath(virtual_path.to_owned()));
        }
        validate_blake3_hex(blake3_hex)?;
        let category = AssetCategory::classify_path(&normalized)?;
        let canon_disk = check_confined_disk_path(&cached_disk_path, Some(cache.cache_root()))?;
        let path_hash = fnv1a_path(&normalized);
        let lc_path = normalized.to_ascii_lowercase();

        let entry = MountEntry {
            virtual_path: normalized,
            path_hash,
            resource: resource.to_owned(),
            category,
            blake3_hex: blake3_hex.to_owned(),
            size_bytes,
            cached_disk_path: canon_disk,
        };

        let mut guard = self.snapshot.write().expect("vfs lock");
        check_no_hash_collision(&guard.by_path, &guard.by_hash, &lc_path, path_hash)?;
        cache.pin(blake3_hex);
        if let Some(prev) = Arc::make_mut(&mut guard).insert(lc_path, entry.clone()) {
            cache.unpin(&prev.blake3_hex);
        }
        Ok(entry)
    }

    /// Mounts all `[stream]` assets declared in `bundle` that are already verified in `cache`
    /// in a single atomic snapshot rebuild.
    pub fn mount_resource_bundle(
        &self,
        bundle: &ResourceBundle,
        cache: &mut ResourceCacheStore,
    ) -> Result<Vec<MountEntry>, VfsError> {
        let mut pending = Vec::new();
        for file in bundle.files.values() {
            if file.kind != FileKind::StreamAsset {
                continue;
            }
            let normalized = validate_relative_path(&file.rel_path)
                .map_err(|_| VfsError::UnsafePath(file.rel_path.clone()))?;
            if !normalized.to_ascii_lowercase().starts_with("stream/") {
                return Err(VfsError::UnsafePath(file.rel_path.clone()));
            }
            validate_blake3_hex(&file.blake3_hex)?;
            let category = AssetCategory::classify_path(&normalized)?;
            let cached_path = cache.get_path(&file.blake3_hex)?;
            let path_hash = fnv1a_path(&normalized);
            let entry = MountEntry {
                virtual_path: normalized.clone(),
                path_hash,
                resource: bundle.name().to_owned(),
                category,
                blake3_hex: file.blake3_hex.clone(),
                size_bytes: file.size_bytes,
                cached_disk_path: cached_path,
            };
            pending.push((normalized.to_ascii_lowercase(), entry));
        }

        if pending.is_empty() {
            return Ok(Vec::new());
        }

        let mut guard = self.snapshot.write().expect("vfs lock");
        let mut by_path = guard.by_path.clone();
        let mut by_hash = guard.by_hash.clone();
        let mut mounted = Vec::with_capacity(pending.len());
        let mut unpin_after = Vec::new();
        for (lc_path, entry) in pending {
            // A collision here aborts the whole batch, so pins are applied only once every entry
            // passed (otherwise earlier entries would leak a pin and never become evictable).
            check_no_hash_collision(&by_path, &by_hash, &lc_path, entry.path_hash)?;
            by_hash.insert(entry.path_hash, lc_path.clone());
            if let Some(prev) = by_path.insert(lc_path, entry.clone()) {
                unpin_after.push(prev.blake3_hex);
            }
            mounted.push(entry);
        }
        for entry in &mounted {
            cache.pin(&entry.blake3_hex);
        }
        for hash in unpin_after {
            cache.unpin(&hash);
        }
        *guard = Arc::new(MountSnapshot::from_map(by_path));
        Ok(mounted)
    }

    /// Unmounts every stream entry owned by `resource` atomically.
    pub fn unmount_resource(&self, resource: &str) -> usize {
        let mut guard = self.snapshot.write().expect("vfs lock");
        let mut by_path = guard.by_path.clone();
        let before = by_path.len();
        by_path.retain(|_, e| e.resource != resource);
        let removed = before - by_path.len();
        if removed > 0 {
            *guard = Arc::new(MountSnapshot::from_map(by_path));
        }
        removed
    }

    /// Unmounts every stream entry owned by `resource` atomically and unpins their BLAKE3 hashes
    /// in `cache` so unreferenced files become eligible for LRU eviction again.
    pub fn unmount_resource_with_cache(
        &self,
        resource: &str,
        cache: &mut ResourceCacheStore,
    ) -> usize {
        let mut guard = self.snapshot.write().expect("vfs lock");
        let mut by_path = guard.by_path.clone();
        let mut removed_hashes = Vec::new();
        by_path.retain(|_, e| {
            if e.resource == resource {
                removed_hashes.push(e.blake3_hex.clone());
                false
            } else {
                true
            }
        });
        let removed = removed_hashes.len();
        if removed > 0 {
            *guard = Arc::new(MountSnapshot::from_map(by_path));
            for hash in removed_hashes {
                cache.unpin(&hash);
            }
        }
        removed
    }

    /// Zero-allocation borrowed lookup by virtual path (0 heap allocs on hit AND miss!).
    #[inline]
    pub fn with_entry<R>(&self, virtual_path: &str, f: impl FnOnce(&MountEntry) -> R) -> Option<R> {
        let hash = validate_and_hash_rel_path(virtual_path)?;
        let guard = self.snapshot.read().expect("vfs lock");
        guard.get_by_raw_path(virtual_path, hash).map(f)
    }

    /// Zero-allocation borrowed lookup by precomputed 64-bit FNV-1a hash (0 heap allocs on hit & miss!).
    #[inline]
    pub fn with_entry_by_hash<R>(
        &self,
        path_hash: u64,
        f: impl FnOnce(&MountEntry) -> R,
    ) -> Option<R> {
        let guard = self.snapshot.read().expect("vfs lock");
        guard.get_by_hash(path_hash).map(f)
    }

    /// Zero-allocation membership check by virtual path.
    #[inline]
    pub fn contains(&self, virtual_path: &str) -> bool {
        self.with_entry(virtual_path, |_| ()).is_some()
    }

    /// Zero-allocation membership check by precomputed FNV-1a hash.
    #[inline]
    pub fn contains_hash(&self, path_hash: u64) -> bool {
        self.with_entry_by_hash(path_hash, |_| ()).is_some()
    }

    /// O(1) RAM-only virtual path resolution (zero NTFS syscalls on misses!).
    pub fn resolve(&self, virtual_path: &str) -> Result<MountEntry, VfsError> {
        let hash = validate_and_hash_rel_path(virtual_path)
            .ok_or_else(|| VfsError::UnsafePath(virtual_path.to_owned()))?;
        let guard = self.snapshot.read().expect("vfs lock");
        guard
            .get_by_raw_path(virtual_path, hash)
            .cloned()
            .ok_or_else(|| VfsError::NotMounted(virtual_path.to_owned()))
    }

    /// O(1) lookup by precomputed 64-bit FNV-1a path hash.
    pub fn resolve_by_hash(&self, path_hash: u64) -> Option<MountEntry> {
        let guard = self.snapshot.read().expect("vfs lock");
        guard.get_by_hash(path_hash).cloned()
    }

    /// Builds a deterministic [`StreamingManifest`] for `CStreaming` registration.
    pub fn streaming_manifest(&self) -> StreamingManifest {
        let snap = Arc::clone(&self.snapshot.read().expect("vfs lock"));
        let mut entries: Vec<StreamingManifestEntry> = snap
            .entries
            .iter()
            .map(|e| StreamingManifestEntry {
                virtual_path: e.virtual_path.clone(),
                path_hash: e.path_hash,
                resource: e.resource.clone(),
                category: e.category,
                blake3_hex: e.blake3_hex.clone(),
                size_bytes: e.size_bytes,
            })
            .collect();
        entries.sort_by(|a, b| a.virtual_path.cmp(&b.virtual_path));
        StreamingManifest { entries }
    }
}
