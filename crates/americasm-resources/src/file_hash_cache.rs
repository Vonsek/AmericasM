//! The server's file cache (`<server>\cache\files\hashes.tsv`): the BLAKE3 hash of every
//! resource file it served, with the size and modification time it had then.
//!
//! Each start and each `refresh`, `ensure` or `restart` indexes every file of a resource. Without
//! this cache that meant reading and hashing all of them again, which for big stream assets
//! takes a while before players can join. A file whose size and modification time are unchanged
//! keeps its cached hash; any other file is hashed again and the cache updated. Players' own
//! caches are separate: they key files by these hashes, so a changed file is downloaded again and
//! an unchanged one never is.
//!
//! Files written in the last two seconds are not cached: a second write in the same clock tick
//! could otherwise keep an old hash. The asset server hashes the bytes it sends anyway, and the
//! client checks every file it receives, so a wrong entry can never hand out wrong content.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Files changed this recently are hashed but not cached.
const SETTLE: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    size: u64,
    mtime_ns: u128,
    hash: String,
}

/// Cached file hashes, saved to one text file. Safe to share between threads.
#[derive(Debug)]
pub struct FileHashCache {
    path: PathBuf,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    entries: HashMap<PathBuf, Entry>,
    dirty: bool,
    hits: u64,
    hashed: u64,
}

fn mtime_ns(meta: &fs::Metadata) -> Option<u128> {
    meta.modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_nanos())
}

impl FileHashCache {
    /// Opens the cache saved at `path` (a missing or damaged file starts empty).
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let mut entries = HashMap::new();
        if let Ok(text) = fs::read_to_string(&path) {
            for line in text.lines() {
                let mut parts = line.splitn(4, '\t');
                let (Some(hash), Some(size), Some(mtime), Some(file)) =
                    (parts.next(), parts.next(), parts.next(), parts.next())
                else {
                    continue;
                };
                let (Ok(size), Ok(mtime_ns)) = (size.parse(), mtime.parse()) else {
                    continue;
                };
                if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                    continue;
                }
                entries.insert(
                    PathBuf::from(file),
                    Entry {
                        size,
                        mtime_ns,
                        hash: hash.to_ascii_lowercase(),
                    },
                );
            }
        }
        Self {
            path,
            state: Mutex::new(State {
                entries,
                ..State::default()
            }),
        }
    }

    /// Where the cache is saved.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `(files whose cached hash was used, files hashed)` since the cache was opened.
    pub fn counts(&self) -> (u64, u64) {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (s.hits, s.hashed)
    }

    /// The hash and size of the file at `path`: cached when unchanged, else computed by `hash`.
    pub fn hash_file(
        &self,
        path: &Path,
        hash: impl FnOnce(&Path) -> io::Result<(String, u64)>,
    ) -> io::Result<(String, u64)> {
        let meta = fs::metadata(path)?;
        let mtime = mtime_ns(&meta);
        if let Some(mtime) = mtime {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(e) = s.entries.get(path)
                && e.size == meta.len()
                && e.mtime_ns == mtime
            {
                let found = (e.hash.clone(), e.size);
                s.hits += 1;
                return Ok(found);
            }
        }
        let (hex, size) = hash(path)?;
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.hashed += 1;
        let settled = mtime.is_some_and(|m| {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            now.saturating_sub(m) >= SETTLE.as_nanos()
        });
        match mtime {
            Some(mtime_ns) if settled && size == meta.len() => {
                s.entries.insert(
                    path.to_owned(),
                    Entry {
                        size,
                        mtime_ns,
                        hash: hex.clone(),
                    },
                );
                s.dirty = true;
            }
            _ => {
                if s.entries.remove(path).is_some() {
                    s.dirty = true;
                }
            }
        }
        Ok((hex, size))
    }

    /// Writes the cache if it changed, dropping files that no longer exist. Errors are returned
    /// for logging; the cache is only an optimisation.
    pub fn save(&self) -> io::Result<()> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !s.dirty {
            return Ok(());
        }
        s.entries.retain(|p, _| p.is_file());
        let mut lines: Vec<String> = s
            .entries
            .iter()
            .filter_map(|(p, e)| {
                let file = p.to_str()?;
                (!file.contains(['\t', '\n', '\r']))
                    .then(|| format!("{}\t{}\t{}\t{file}", e.hash, e.size, e.mtime_ns))
            })
            .collect();
        lines.sort();
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("tsv.tmp");
        fs::write(&tmp, lines.join("\n") + "\n")?;
        fs::rename(&tmp, &self.path)?;
        s.dirty = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "am_file_hash_cache_{label}_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn hash_counting<'a>(
        calls: &'a Cell<u32>,
    ) -> impl FnOnce(&Path) -> io::Result<(String, u64)> + 'a {
        move |p: &Path| {
            calls.set(calls.get() + 1);
            let bytes = fs::read(p)?;
            Ok((
                blake3::hash(&bytes).to_hex().to_string(),
                bytes.len() as u64,
            ))
        }
    }

    fn age(path: &Path) {
        let old = SystemTime::now() - Duration::from_secs(60);
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }

    #[test]
    fn an_unchanged_file_is_not_hashed_again_after_a_restart() {
        let dir = temp_dir("restart");
        let file = dir.join("car.yft");
        fs::write(&file, b"stream asset").unwrap();
        age(&file);
        let store = dir.join("cache").join("files").join("hashes.tsv");
        let calls = Cell::new(0);

        let first = FileHashCache::open(&store);
        let a = first.hash_file(&file, hash_counting(&calls)).unwrap();
        first.save().unwrap();
        assert_eq!(calls.get(), 1);

        // A new server process reads the saved cache.
        let second = FileHashCache::open(&store);
        let b = second.hash_file(&file, hash_counting(&calls)).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(a, b);
        assert_eq!(calls.get(), 1, "the unchanged file was hashed again");
        assert_eq!(second.counts(), (1, 0));
    }

    #[test]
    fn a_changed_file_is_hashed_again() {
        let dir = temp_dir("changed");
        let file = dir.join("main.lua");
        fs::write(&file, b"print(1)").unwrap();
        age(&file);
        let cache = FileHashCache::open(dir.join("hashes.tsv"));
        let calls = Cell::new(0);
        let (old, _) = cache.hash_file(&file, hash_counting(&calls)).unwrap();
        fs::write(&file, b"print(22)").unwrap();
        age(&file);
        let (new, size) = cache.hash_file(&file, hash_counting(&calls)).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(calls.get(), 2);
        assert_ne!(old, new);
        assert_eq!(new, blake3::hash(b"print(22)").to_hex().to_string());
        assert_eq!(size, 9);
    }

    #[test]
    fn a_file_written_just_now_is_not_cached() {
        let dir = temp_dir("fresh");
        let file = dir.join("main.lua");
        fs::write(&file, b"print(1)").unwrap();
        let cache = FileHashCache::open(dir.join("hashes.tsv"));
        let calls = Cell::new(0);
        cache.hash_file(&file, hash_counting(&calls)).unwrap();
        cache.hash_file(&file, hash_counting(&calls)).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn deleted_files_and_damaged_lines_are_dropped() {
        let dir = temp_dir("prune");
        let keep = dir.join("keep.lua");
        let gone = dir.join("gone.lua");
        fs::write(&keep, b"a").unwrap();
        fs::write(&gone, b"b").unwrap();
        age(&keep);
        age(&gone);
        let store = dir.join("hashes.tsv");
        let cache = FileHashCache::open(&store);
        let calls = Cell::new(0);
        cache.hash_file(&keep, hash_counting(&calls)).unwrap();
        cache.hash_file(&gone, hash_counting(&calls)).unwrap();
        fs::remove_file(&gone).unwrap();
        cache.save().unwrap();
        let mut text = fs::read_to_string(&store).unwrap();
        text.push_str("not a line\nzz\t1\t2\tC:/x\n");
        fs::write(&store, text).unwrap();
        let reopened = FileHashCache::open(&store);
        let entries = reopened.state.lock().unwrap().entries.len();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(entries, 1);
    }
}
