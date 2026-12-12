//! Bounded client LRU disk stream cache (`<data-mp>\stream-cache\<blake3>`) with
//! configurable byte cap (default 4 GiB), BLAKE3 integrity verification on both `put` and `get`,
//! atomic temp-file + rename writes, LRU access timestamp/order tracking, automatic eviction,
//! and strict root containment (`#![forbid(unsafe_code)]`).

use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use crate::VfsError;
use crate::cache::{is_symlink_or_reparse_point, validate_blake3_hex};

/// Default client stream disk cache cap (4 GiB).
pub const DEFAULT_STREAM_CACHE_MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Default subdirectory name under `<data-mp>` for streamed custom assets.
pub const STREAM_CACHE_SUBDIR: &str = "stream-cache";

static STREAM_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Returns the canonical `<data-mp>\stream-cache` path for a given `data-mp` directory.
pub fn default_stream_cache_dir(data_mp_dir: &Path) -> PathBuf {
    data_mp_dir.join(STREAM_CACHE_SUBDIR)
}

/// Snapshot of runtime counters and capacity metrics for [`StreamLruCache`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamCacheStats {
    pub entry_count: usize,
    pub total_bytes: u64,
    pub max_bytes: u64,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub tamper_rejections: u64,
}

#[derive(Clone, Debug)]
struct StreamCacheEntry {
    disk_path: PathBuf,
    size_bytes: u64,
    last_accessed: SystemTime,
    access_seq: u64,
}

/// Bounded content-addressed LRU disk cache for custom streamed client assets.
pub struct StreamLruCache {
    cache_root: PathBuf,
    max_bytes: u64,
    total_bytes: u64,
    entries: HashMap<String, StreamCacheEntry>,
    /// Front = least recently used, Back = most recently used.
    lru_order: VecDeque<String>,
    next_seq: u64,
    hits: u64,
    misses: u64,
    evictions: u64,
    tamper_rejections: u64,
}

impl StreamLruCache {
    /// Opens (or creates) `<data-mp>\stream-cache` with the default 4 GiB byte cap.
    pub fn open_default(data_mp_dir: &Path) -> Result<Self, VfsError> {
        Self::open(
            default_stream_cache_dir(data_mp_dir),
            DEFAULT_STREAM_CACHE_MAX_BYTES,
        )
    }

    /// Opens (or creates) a bounded LRU stream cache at `cache_root` with hard byte cap `max_bytes`.
    ///
    /// Existing valid 64-hex regular files inside `cache_root` are indexed oldest-mtime-first;
    /// if the existing directory exceeds `max_bytes`, oldest entries are immediately evicted.
    pub fn open(cache_root: impl Into<PathBuf>, max_bytes: u64) -> Result<Self, VfsError> {
        let root = cache_root.into();
        fs::create_dir_all(&root)?;
        let root_meta = fs::symlink_metadata(&root)?;
        if is_symlink_or_reparse_point(&root_meta) || !root_meta.is_dir() {
            return Err(VfsError::UnsafePath(root.display().to_string()));
        }
        let canon_root = fs::canonicalize(&root)?;
        let mut cache = Self {
            cache_root: canon_root,
            max_bytes,
            total_bytes: 0,
            entries: HashMap::new(),
            lru_order: VecDeque::new(),
            next_seq: 1,
            hits: 0,
            misses: 0,
            evictions: 0,
            tamper_rejections: 0,
        };
        cache.scan_existing()?;
        cache.evict_to_fit(0)?;
        Ok(cache)
    }

    pub fn cache_root(&self) -> &Path {
        &self.cache_root
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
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

    pub fn contains(&self, blake3_hex: &str) -> bool {
        self.entries.contains_key(blake3_hex)
    }

    /// Returns the least-recently-used key currently in the cache, if any.
    pub fn lru_oldest_key(&self) -> Option<&str> {
        self.lru_order.front().map(String::as_str)
    }

    /// Returns the recorded last-access timestamp for `blake3_hex`, if present.
    pub fn last_accessed(&self, blake3_hex: &str) -> Option<SystemTime> {
        self.entries.get(blake3_hex).map(|e| e.last_accessed)
    }

    /// Returns current capacity and hit/miss/eviction/tamper counters.
    pub fn stats(&self) -> StreamCacheStats {
        StreamCacheStats {
            entry_count: self.entries.len(),
            total_bytes: self.total_bytes,
            max_bytes: self.max_bytes,
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
            tamper_rejections: self.tamper_rejections,
        }
    }

    /// Inserts `bytes` under its content-addressed 64-char lowercase hex `blake3_hex` key.
    ///
    /// - Rejects non-hex or traversal keys (`VfsError::InvalidHash`).
    /// - Rejects payloads whose computed BLAKE3 does not match `blake3_hex` (`VfsError::IntegrityMismatch`).
    /// - Rejects single entries larger than `max_bytes` (`VfsError::ExceedsBudget`).
    /// - Automatically evicts least-recently-used entries until `total_bytes + bytes.len() <= max_bytes`.
    /// - Writes atomically via a unique temporary file + flush + safe rename inside `cache_root`.
    pub fn put(&mut self, blake3_hex: &str, bytes: &[u8]) -> Result<PathBuf, VfsError> {
        validate_blake3_hex(blake3_hex)?;

        let size = bytes.len() as u64;
        if size > self.max_bytes {
            return Err(VfsError::ExceedsBudget {
                size,
                budget: self.max_bytes,
            });
        }

        let actual = blake3::hash(bytes).to_hex().to_string();
        if actual != blake3_hex {
            self.tamper_rejections = self.tamper_rejections.saturating_add(1);
            return Err(VfsError::IntegrityMismatch {
                expected: blake3_hex.to_owned(),
                actual,
            });
        }

        // If already cached and on-disk file is intact & confined, simply bump LRU.
        if let Some(existing) = self.entries.get(blake3_hex).cloned() {
            let intact = self.verify_confined_file(&existing.disk_path).is_ok()
                && fs::read(&existing.disk_path)
                    .ok()
                    .is_some_and(|disk| blake3::hash(&disk).to_hex().as_str() == blake3_hex);
            if intact {
                self.touch_lru(blake3_hex);
                return Ok(existing.disk_path);
            }
            // Existing entry was missing, symlinked, or tampered on disk; drop record and rewrite.
            self.remove_record_only(blake3_hex, existing.size_bytes);
        }

        self.evict_to_fit(size)?;

        let target = self.cache_root.join(blake3_hex);
        let seq = STREAM_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = self.cache_root.join(format!(
            "{blake3_hex}.streamtmp.{}.{seq}",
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

        if let Err(err) = replace_file_atomic(&tmp, &target, seq) {
            let _ = fs::remove_file(&tmp);
            return Err(VfsError::Io(err));
        }

        let canon = match self.verify_confined_file(&target) {
            Ok(c) => c,
            Err(err) => {
                let _ = fs::remove_file(&target);
                return Err(err);
            }
        };

        let access_seq = self.bump_seq();
        self.total_bytes = self.total_bytes.saturating_add(size);
        self.entries.insert(
            blake3_hex.to_owned(),
            StreamCacheEntry {
                disk_path: canon.clone(),
                size_bytes: size,
                last_accessed: SystemTime::now(),
                access_seq,
            },
        );
        self.lru_order.push_back(blake3_hex.to_owned());
        Ok(canon)
    }

    /// Reads and BLAKE3-verifies the cached payload for `blake3_hex`, updating its LRU position.
    ///
    /// If the on-disk file was tampered with or replaced by a symlink/reparse point, the corrupted
    /// entry is quarantined (removed from disk and index) and an error is returned.
    pub fn get(&mut self, blake3_hex: &str) -> Result<Vec<u8>, VfsError> {
        let (_path, bytes) = self.read_and_verify(blake3_hex)?;
        Ok(bytes)
    }

    /// Verifies on-disk confinement and BLAKE3 integrity for `blake3_hex`, updates LRU, and
    /// returns the canonical confined disk path.
    pub fn get_path(&mut self, blake3_hex: &str) -> Result<PathBuf, VfsError> {
        let (path, _bytes) = self.read_and_verify(blake3_hex)?;
        Ok(path)
    }

    /// Removes `blake3_hex` from the cache and deletes its file from disk if present.
    pub fn remove(&mut self, blake3_hex: &str) -> Result<bool, VfsError> {
        validate_blake3_hex(blake3_hex)?;
        let Some(entry) = self.entries.remove(blake3_hex) else {
            return Ok(false);
        };
        let _ = fs::remove_file(&entry.disk_path);
        self.total_bytes = self.total_bytes.saturating_sub(entry.size_bytes);
        if let Some(pos) = self.lru_order.iter().position(|h| h == blake3_hex) {
            self.lru_order.remove(pos);
        }
        Ok(true)
    }

    /// Removes all tracked cached files from disk and resets size accounting.
    pub fn clear(&mut self) {
        for (_, entry) in self.entries.drain() {
            let _ = fs::remove_file(&entry.disk_path);
        }
        self.lru_order.clear();
        self.total_bytes = 0;
    }

    fn read_and_verify(&mut self, blake3_hex: &str) -> Result<(PathBuf, Vec<u8>), VfsError> {
        validate_blake3_hex(blake3_hex)?;
        let Some(entry) = self.entries.get(blake3_hex).cloned() else {
            self.misses = self.misses.saturating_add(1);
            return Err(VfsError::CacheMiss(blake3_hex.to_owned()));
        };

        let canon = match self.verify_confined_file(&entry.disk_path) {
            Ok(c) => c,
            Err(VfsError::Io(ref e)) if e.kind() == std::io::ErrorKind::NotFound => {
                self.remove_record_only(blake3_hex, entry.size_bytes);
                self.misses = self.misses.saturating_add(1);
                return Err(VfsError::CacheMiss(blake3_hex.to_owned()));
            }
            Err(err) => {
                let _ = fs::remove_file(&entry.disk_path);
                self.remove_record_only(blake3_hex, entry.size_bytes);
                self.tamper_rejections = self.tamper_rejections.saturating_add(1);
                return Err(err);
            }
        };

        let bytes = fs::read(&canon)?;
        let actual = blake3::hash(&bytes).to_hex().to_string();
        if actual != blake3_hex {
            let _ = fs::remove_file(&canon);
            self.remove_record_only(blake3_hex, entry.size_bytes);
            self.tamper_rejections = self.tamper_rejections.saturating_add(1);
            return Err(VfsError::IntegrityMismatch {
                expected: blake3_hex.to_owned(),
                actual,
            });
        }

        self.hits = self.hits.saturating_add(1);
        self.touch_lru(blake3_hex);
        Ok((canon, bytes))
    }

    fn verify_confined_file(&self, path: &Path) -> Result<PathBuf, VfsError> {
        let meta = fs::symlink_metadata(path)?;
        if is_symlink_or_reparse_point(&meta) || !meta.is_file() {
            return Err(VfsError::UnsafePath(path.display().to_string()));
        }
        let canon = fs::canonicalize(path)?;
        if !canon.starts_with(&self.cache_root) {
            return Err(VfsError::UnsafePath(path.display().to_string()));
        }
        Ok(canon)
    }

    fn scan_existing(&mut self) -> Result<(), VfsError> {
        let mut found: Vec<(SystemTime, String, PathBuf, u64)> = Vec::new();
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
                // Crash leftovers sit outside the byte budget, so reclaim them here.
                if crate::cache::is_orphaned_temp_name(&name) {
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
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            found.push((mtime, name, canon, meta.len()));
        }
        // Oldest mtime first -> front of `lru_order` is evicted first.
        found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (mtime, name, canon, size) in found {
            let seq = self.bump_seq();
            self.total_bytes = self.total_bytes.saturating_add(size);
            self.entries.insert(
                name.clone(),
                StreamCacheEntry {
                    disk_path: canon,
                    size_bytes: size,
                    last_accessed: mtime,
                    access_seq: seq,
                },
            );
            self.lru_order.push_back(name);
        }
        Ok(())
    }

    fn bump_seq(&mut self) -> u64 {
        let s = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        s
    }

    fn touch_lru(&mut self, blake3_hex: &str) {
        if let Some(pos) = self.lru_order.iter().position(|h| h == blake3_hex) {
            self.lru_order.remove(pos);
        }
        self.lru_order.push_back(blake3_hex.to_owned());
        let seq = self.bump_seq();
        if let Some(entry) = self.entries.get_mut(blake3_hex) {
            entry.last_accessed = SystemTime::now();
            entry.access_seq = seq;
        }
    }

    fn remove_record_only(&mut self, blake3_hex: &str, size_bytes: u64) {
        self.entries.remove(blake3_hex);
        self.total_bytes = self.total_bytes.saturating_sub(size_bytes);
        if let Some(pos) = self.lru_order.iter().position(|h| h == blake3_hex) {
            self.lru_order.remove(pos);
        }
    }

    fn evict_to_fit(&mut self, needed: u64) -> Result<(), VfsError> {
        while self.total_bytes.saturating_add(needed) > self.max_bytes {
            let Some(oldest) = self.lru_order.pop_front() else {
                return Err(VfsError::ExceedsBudget {
                    size: needed,
                    budget: self.max_bytes,
                });
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                let _ = fs::remove_file(&evicted.disk_path);
                self.total_bytes = self.total_bytes.saturating_sub(evicted.size_bytes);
                self.evictions = self.evictions.saturating_add(1);
            }
        }
        Ok(())
    }
}

fn replace_file_atomic(tmp: &Path, target: &Path, seq: u64) -> std::io::Result<()> {
    match fs::rename(tmp, target) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            if !target.exists() {
                return Err(first_err);
            }
            let backup = target.with_extension(format!("old.{}.{seq}", std::process::id()));
            if fs::rename(target, &backup).is_ok() {
                match fs::rename(tmp, target) {
                    Ok(()) => {
                        let _ = fs::remove_file(&backup);
                        Ok(())
                    }
                    Err(err) => {
                        let _ = fs::rename(&backup, target);
                        Err(err)
                    }
                }
            } else {
                fs::remove_file(target)?;
                fs::rename(tmp, target)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_cache_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "americasm_stream_cache_{tag}_{}_{}",
            std::process::id(),
            STREAM_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn default_cap_is_4_gib_and_subdir_is_stream_cache() {
        assert_eq!(DEFAULT_STREAM_CACHE_MAX_BYTES, 4 * 1024 * 1024 * 1024);
        let dir = default_stream_cache_dir(Path::new("data-mp"));
        assert_eq!(dir, PathBuf::from("data-mp").join("stream-cache"));
    }

    #[test]
    fn lru_eviction_respects_recent_access_order_and_cap() {
        let root = temp_cache_dir("lru");
        // 2 KiB cap: fits two 1 KiB entries; inserting a third must evict the LRU entry.
        let mut cache = StreamLruCache::open(&root, 2048).expect("open cache");

        let a = vec![0xAAu8; 1024];
        let b = vec![0xBBu8; 1024];
        let c = vec![0xCCu8; 1024];
        let ha = blake3::hash(&a).to_hex().to_string();
        let hb = blake3::hash(&b).to_hex().to_string();
        let hc = blake3::hash(&c).to_hex().to_string();

        cache.put(&ha, &a).expect("put a");
        cache.put(&hb, &b).expect("put b");
        assert_eq!(cache.total_bytes(), 2048);
        assert_eq!(cache.lru_oldest_key(), Some(ha.as_str()));

        // Access `a` so `b` becomes least-recently-used.
        let got_a = cache.get(&ha).expect("get a");
        assert_eq!(got_a, a);
        assert_eq!(cache.lru_oldest_key(), Some(hb.as_str()));

        // Insert `c` -> `b` must be evicted (both from index and from disk), while `a` stays!
        cache.put(&hc, &c).expect("put c");
        assert!(!cache.contains(&hb));
        assert!(!cache.cache_root().join(&hb).exists());
        assert!(cache.contains(&ha));
        assert!(cache.contains(&hc));
        assert_eq!(cache.total_bytes(), 2048);
        assert_eq!(cache.stats().evictions, 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_blake3_tampering_on_put_and_get_and_traversal_keys() {
        let root = temp_cache_dir("tamper");
        let mut cache = StreamLruCache::open(&root, 16 * 1024).expect("open cache");

        let payload = b"legitimate-stream-asset-payload";
        let valid_hash = blake3::hash(payload).to_hex().to_string();
        let wrong_hash = blake3::hash(b"different-bytes").to_hex().to_string();

        // 1. Put with mismatched BLAKE3 digest is rejected.
        let err = cache
            .put(&wrong_hash, payload)
            .expect_err("mismatched hash must fail");
        assert!(matches!(err, VfsError::IntegrityMismatch { .. }));
        assert_eq!(cache.len(), 0);

        // 2. Traversal / non-hex keys are rejected on put, get, and remove.
        for bad in [
            "../escape",
            "..\\escape",
            "not-a-hex-hash",
            &valid_hash.to_ascii_uppercase(),
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/x",
        ] {
            assert!(matches!(
                cache.put(bad, payload),
                Err(VfsError::InvalidHash(_))
            ));
            assert!(matches!(cache.get(bad), Err(VfsError::InvalidHash(_))));
            assert!(matches!(cache.remove(bad), Err(VfsError::InvalidHash(_))));
        }

        // 3. Put valid asset, then tamper on disk -> `get` detects corruption and quarantines it!
        let path = cache.put(&valid_hash, payload).expect("put valid");
        fs::write(&path, b"corrupted-by-disk-tamper").expect("tamper disk file");
        let err = cache
            .get(&valid_hash)
            .expect_err("tampered disk file must fail BLAKE3 verification");
        assert!(matches!(err, VfsError::IntegrityMismatch { .. }));
        assert!(!cache.contains(&valid_hash));
        assert!(!path.exists(), "quarantined tampered file must be deleted");
        assert!(cache.stats().tamper_rejections >= 2);

        let _ = fs::remove_dir_all(&root);
    }
}
