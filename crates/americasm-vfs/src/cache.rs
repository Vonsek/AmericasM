//! BLAKE3-verified local resource cache (`data-mp\resource-cache\<blake3>`) with
//! configurable High / Standard LRU eviction budgets.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use americasm_proto::ServerProfile;

use crate::VfsError;

/// Returns `true` if `meta` (from `fs::symlink_metadata`) represents a symlink or Windows
/// NTFS reparse point (junction / mount point / symlink).
pub(crate) fn is_symlink_or_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    let reparse_point = {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    };
    #[cfg(not(windows))]
    let reparse_point = false;
    meta.file_type().is_symlink() || reparse_point
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Default VFS cache budget for High-capacity profile (512 MiB).
pub const HIGH_VFS_BUDGET_BYTES: u64 = 512 * 1024 * 1024;

/// Default VFS cache budget for Standard-capacity profile (192 MiB).
pub const STANDARD_VFS_BUDGET_BYTES: u64 = 192 * 1024 * 1024;

/// Maximum number of files a [`ResourceCacheStore`] keeps, whatever their byte size. Every file
/// costs at least one NTFS cluster or MFT record, so a byte cap alone does not bound disk use.
pub const MAX_RESOURCE_CACHE_ENTRIES: usize = 32_768;

/// Returns the default VFS LRU cache budget for `profile`.
pub const fn default_vfs_budget_for_profile(profile: ServerProfile) -> u64 {
    match profile {
        ServerProfile::High => HIGH_VFS_BUDGET_BYTES,
        ServerProfile::Standard => STANDARD_VFS_BUDGET_BYTES,
    }
}

#[derive(Clone, Debug)]
struct CacheEntry {
    disk_path: PathBuf,
    size_bytes: u64,
    pin_count: u32,
}

impl CacheEntry {
    #[inline]
    fn is_pinned(&self) -> bool {
        self.pin_count > 0
    }
}

/// Manages `data-mp\resource-cache\<blake3>` strictly confined inside `cache_root` with LRU eviction.
pub struct ResourceCacheStore {
    cache_root: PathBuf,
    max_bytes: u64,
    max_entries: usize,
    total_bytes: u64,
    entries: HashMap<String, CacheEntry>,
    /// Front = least recently used, Back = most recently used.
    lru_order: VecDeque<String>,
}

impl ResourceCacheStore {
    /// Opens or creates a cache directory at `cache_root` with hard `max_bytes` LRU cap.
    pub fn open(cache_root: impl Into<PathBuf>, max_bytes: u64) -> Result<Self, VfsError> {
        let root = cache_root.into();
        fs::create_dir_all(&root)?;
        let canon_root = fs::canonicalize(&root)?;
        let mut store = Self {
            cache_root: canon_root,
            max_bytes,
            max_entries: MAX_RESOURCE_CACHE_ENTRIES,
            total_bytes: 0,
            entries: HashMap::new(),
            lru_order: VecDeque::new(),
        };
        store.scan_existing()?;
        Ok(store)
    }

    pub fn cache_root(&self) -> &Path {
        &self.cache_root
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    /// Overrides the entry-count cap (default [`MAX_RESOURCE_CACHE_ENTRIES`], minimum 1).
    pub fn set_max_entries(&mut self, max_entries: usize) {
        self.max_entries = max_entries.max(1);
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Writes `bytes` into `<cache_root>/<expected_blake3>` after strictly verifying its BLAKE3 hash
    /// and evicting least-recently-used unpinned entries if needed to stay within `max_bytes`.
    pub fn put_verified(
        &mut self,
        expected_blake3: &str,
        bytes: &[u8],
    ) -> Result<PathBuf, VfsError> {
        validate_blake3_hex(expected_blake3)?;
        let size = bytes.len() as u64;
        if size > self.max_bytes {
            return Err(VfsError::ExceedsBudget {
                size,
                budget: self.max_bytes,
            });
        }
        let actual = blake3::hash(bytes).to_hex().to_string();
        if actual != expected_blake3 {
            return Err(VfsError::IntegrityMismatch {
                expected: expected_blake3.to_owned(),
                actual,
            });
        }

        let existing_pin_count = if let Some(existing) = self.entries.get(expected_blake3).cloned()
        {
            // Verify the cached file on disk is a regular non-symlink file and still matches
            // `expected_blake3` so tampered or corrupted cache entries are cleanly replaced!
            let not_link = fs::symlink_metadata(&existing.disk_path)
                .ok()
                .is_some_and(|m| m.is_file() && !is_symlink_or_reparse_point(&m));
            let disk_intact = not_link
                && fs::read(&existing.disk_path).ok().is_some_and(|on_disk| {
                    blake3::hash(&on_disk).to_hex().as_str() == expected_blake3
                });
            if disk_intact {
                self.touch_lru(expected_blake3);
                return Ok(existing.disk_path);
            }
            // Stale, symlinked, or corrupted cached file: remove metadata so we rewrite cleanly.
            self.entries.remove(expected_blake3);
            self.total_bytes = self.total_bytes.saturating_sub(existing.size_bytes);
            if let Some(pos) = self.lru_order.iter().position(|h| h == expected_blake3) {
                self.lru_order.remove(pos);
            }
            existing.pin_count
        } else {
            0
        };

        self.evict_for(size)?;

        let target = self.cache_root.join(expected_blake3);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = self.cache_root.join(format!(
            "{expected_blake3}.tmp.{}.{seq}",
            std::process::id()
        ));
        let write_res = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .and_then(|mut f| {
                f.write_all(bytes)?;
                f.flush()
            });
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(VfsError::Io(err));
        }
        if let Err(err) = replace_file_safe(&tmp, &target, seq) {
            let _ = fs::remove_file(&tmp);
            return Err(VfsError::Io(err));
        }

        let target_meta = fs::symlink_metadata(&target)?;
        if is_symlink_or_reparse_point(&target_meta) || !target_meta.is_file() {
            let _ = fs::remove_file(&target);
            return Err(VfsError::UnsafePath(expected_blake3.to_owned()));
        }
        let canon = fs::canonicalize(&target)?;
        if !canon.starts_with(&self.cache_root) {
            let _ = fs::remove_file(&target);
            return Err(VfsError::UnsafePath(expected_blake3.to_owned()));
        }

        self.total_bytes = self.total_bytes.saturating_add(size);
        self.entries.insert(
            expected_blake3.to_owned(),
            CacheEntry {
                disk_path: canon.clone(),
                size_bytes: size,
                pin_count: existing_pin_count,
            },
        );
        self.lru_order.push_back(expected_blake3.to_owned());
        Ok(canon)
    }

    /// Returns the verified confined disk path for `blake3_hex`, re-verifying non-symlink
    /// confinement and on-disk BLAKE3 integrity (quarantining tampered entries) and bumping LRU.
    pub fn get_path(&mut self, blake3_hex: &str) -> Result<PathBuf, VfsError> {
        let (path, _bytes) = self.read_and_verify_entry(blake3_hex)?;
        Ok(path)
    }

    /// Reads and BLAKE3-verifies the cached bytes for `blake3_hex`, quarantining any tampered
    /// or symlink-substituted file on disk.
    pub fn get_verified(&mut self, blake3_hex: &str) -> Result<Vec<u8>, VfsError> {
        let (_path, bytes) = self.read_and_verify_entry(blake3_hex)?;
        Ok(bytes)
    }

    fn read_and_verify_entry(&mut self, blake3_hex: &str) -> Result<(PathBuf, Vec<u8>), VfsError> {
        validate_blake3_hex(blake3_hex)?;
        let entry = self
            .entries
            .get(blake3_hex)
            .cloned()
            .ok_or_else(|| VfsError::CacheMiss(blake3_hex.to_owned()))?;

        let meta = match fs::symlink_metadata(&entry.disk_path) {
            Ok(m) => m,
            Err(_) => {
                self.remove_entry_record(blake3_hex, entry.size_bytes);
                return Err(VfsError::CacheMiss(blake3_hex.to_owned()));
            }
        };
        if is_symlink_or_reparse_point(&meta) || !meta.is_file() {
            let _ = fs::remove_file(&entry.disk_path);
            self.remove_entry_record(blake3_hex, entry.size_bytes);
            return Err(VfsError::UnsafePath(blake3_hex.to_owned()));
        }
        let canon = fs::canonicalize(&entry.disk_path)?;
        if !canon.starts_with(&self.cache_root) {
            self.remove_entry_record(blake3_hex, entry.size_bytes);
            return Err(VfsError::UnsafePath(blake3_hex.to_owned()));
        }

        let bytes = fs::read(&canon)?;
        let actual = blake3::hash(&bytes).to_hex().to_string();
        if actual != blake3_hex {
            let _ = fs::remove_file(&canon);
            self.remove_entry_record(blake3_hex, entry.size_bytes);
            return Err(VfsError::IntegrityMismatch {
                expected: blake3_hex.to_owned(),
                actual,
            });
        }
        self.touch_lru(blake3_hex);
        Ok((canon, bytes))
    }

    fn remove_entry_record(&mut self, blake3_hex: &str, size_bytes: u64) {
        self.entries.remove(blake3_hex);
        self.total_bytes = self.total_bytes.saturating_sub(size_bytes);
        if let Some(pos) = self.lru_order.iter().position(|h| h == blake3_hex) {
            self.lru_order.remove(pos);
        }
    }

    /// Increments the mount pin reference count for `blake3_hex` so LRU eviction skips it
    /// while at least one mounted VFS entry references this cached file.
    pub fn pin(&mut self, blake3_hex: &str) {
        if let Some(entry) = self.entries.get_mut(blake3_hex) {
            entry.pin_count = entry.pin_count.saturating_add(1);
        }
    }

    /// Decrements the mount pin reference count for `blake3_hex`.
    pub fn unpin(&mut self, blake3_hex: &str) {
        if let Some(entry) = self.entries.get_mut(blake3_hex) {
            entry.pin_count = entry.pin_count.saturating_sub(1);
        }
    }

    /// Returns `true` if `blake3_hex` is currently pinned against LRU eviction.
    pub fn is_pinned(&self, blake3_hex: &str) -> bool {
        self.entries
            .get(blake3_hex)
            .is_some_and(CacheEntry::is_pinned)
    }

    /// Marks an entry pinned/unpinned (mounted active resources can pin their files while active).
    pub fn set_pinned(&mut self, blake3_hex: &str, pinned: bool) {
        if let Some(entry) = self.entries.get_mut(blake3_hex) {
            entry.pin_count = if pinned { entry.pin_count.max(1) } else { 0 };
        }
    }

    pub fn contains(&self, blake3_hex: &str) -> bool {
        self.entries.contains_key(blake3_hex)
    }

    fn scan_existing(&mut self) -> Result<(), VfsError> {
        for entry in fs::read_dir(&self.cache_root)?.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if is_symlink_or_reparse_point(&meta) || !meta.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if validate_blake3_hex(&name).is_err() {
                // Temp/backup files orphaned by a crash mid-write are never indexed, so without
                // this they would accumulate on disk outside every byte and entry budget.
                if is_orphaned_temp_name(&name) {
                    let _ = fs::remove_file(&path);
                }
                continue;
            }
            let Ok(canon) = fs::canonicalize(&path) else {
                continue;
            };
            if !canon.starts_with(&self.cache_root) {
                continue;
            }
            let size = meta.len();
            self.total_bytes = self.total_bytes.saturating_add(size);
            self.entries.insert(
                name.clone(),
                CacheEntry {
                    disk_path: canon,
                    size_bytes: size,
                    pin_count: 0,
                },
            );
            self.lru_order.push_back(name);
        }
        Ok(())
    }

    fn touch_lru(&mut self, hash: &str) {
        if let Some(pos) = self.lru_order.iter().position(|h| h == hash) {
            self.lru_order.remove(pos);
        }
        self.lru_order.push_back(hash.to_owned());
    }

    fn evict_for(&mut self, needed: u64) -> Result<(), VfsError> {
        let mut checked = 0usize;
        // Bytes and entry count are both capped; `needed` belongs to one new entry.
        while self.total_bytes.saturating_add(needed) > self.max_bytes
            || self.entries.len() >= self.max_entries
        {
            if checked >= self.lru_order.len() {
                return Err(VfsError::ExceedsBudget {
                    size: needed,
                    budget: self.max_bytes,
                });
            }
            let Some(candidate) = self.lru_order.pop_front() else {
                break;
            };
            if self
                .entries
                .get(&candidate)
                .is_some_and(CacheEntry::is_pinned)
            {
                self.lru_order.push_back(candidate);
                checked += 1;
                continue;
            }
            if let Some(evicted) = self.entries.remove(&candidate) {
                let _ = fs::remove_file(&evicted.disk_path);
                self.total_bytes = self.total_bytes.saturating_sub(evicted.size_bytes);
                checked = 0;
            }
        }
        Ok(())
    }
}

/// Safe cross-platform file replacement that works cleanly on Windows when `target` already exists
/// (moving the stale target aside to a unique `.old` name before renaming `tmp -> target`, then
/// deleting `.old`, rolling back if the replacement rename fails).
fn replace_file_safe(tmp: &Path, target: &Path, seq: u64) -> std::io::Result<()> {
    match fs::rename(tmp, target) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            if !target.exists() {
                return Err(first_err);
            }
            let backup = target.with_extension(format!("old.{}.{seq}", std::process::id()));
            // Move existing target aside first so `target` slot is free on Windows.
            if fs::rename(target, &backup).is_ok() {
                match fs::rename(tmp, target) {
                    Ok(()) => {
                        let _ = fs::remove_file(&backup);
                        Ok(())
                    }
                    Err(err) => {
                        // Roll back original file if possible.
                        let _ = fs::rename(&backup, target);
                        Err(err)
                    }
                }
            } else {
                // Fallback if target could not be renamed aside: remove and rename.
                fs::remove_file(target)?;
                fs::rename(tmp, target)
            }
        }
    }
}

/// `true` for `<blake3>.tmp.*` / `<blake3>.streamtmp.*` / `<blake3>.old.*` leftovers of an
/// interrupted atomic write or file replacement.
pub(crate) fn is_orphaned_temp_name(name: &str) -> bool {
    let Some((hash, rest)) = name.split_at_checked(64) else {
        return false;
    };
    validate_blake3_hex(hash).is_ok()
        && [".tmp.", ".streamtmp.", ".old."]
            .iter()
            .any(|p| rest.starts_with(p))
}

/// Validates that `h` is strictly a 64-character lowercase hex BLAKE3 digest.
pub fn validate_blake3_hex(h: &str) -> Result<(), VfsError> {
    if h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Ok(())
    } else {
        Err(VfsError::InvalidHash(h.to_owned()))
    }
}
