//! Hot reload: restarts a running resource shortly after one of its files changes.
//!
//! A background thread walks the folders of running resources twice a second and compares a
//! cheap fingerprint (file count, total size, newest modification time). A resource is reported
//! once its folder has stopped changing, so an editor that saves in several steps causes one
//! restart. The game loop only drains the channel; it never touches the disk for this.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// How often the watcher walks the folders.
const POLL: Duration = Duration::from_millis(500);
/// A folder must stay unchanged this long before its resource restarts.
const SETTLE: Duration = Duration::from_millis(400);
/// Files walked per resource at most; bigger folders are fingerprinted partly.
const MAX_FILES: usize = 20_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fingerprint {
    files: u64,
    bytes: u64,
    newest: u128,
}

/// Fingerprint of every file under `root`, skipping hidden entries and `node_modules`.
pub fn fingerprint(root: &Path) -> Fingerprint {
    let mut fp = Fingerprint::default();
    let mut stack = vec![root.to_path_buf()];
    let mut seen = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || name == "node_modules" {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(entry.path());
                continue;
            }
            seen += 1;
            if seen > MAX_FILES {
                return fp;
            }
            fp.files += 1;
            fp.bytes = fp.bytes.wrapping_add(meta.len());
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            fp.newest = fp.newest.max(mtime);
        }
    }
    fp
}

/// Work done on the watcher thread for a changed resource folder before it is reported.
pub type Prewarm = Arc<dyn Fn(&Path) + Send + Sync>;

struct Watched {
    root: PathBuf,
    last: Option<Fingerprint>,
    changed_at: Option<Instant>,
}

/// Owned by the server. Dropping it stops the thread.
pub struct HotReloader {
    enabled: Arc<AtomicBool>,
    roots: Arc<Mutex<BTreeMap<String, PathBuf>>>,
    prewarm: Arc<Mutex<Option<Prewarm>>>,
    stop: Arc<AtomicBool>,
    rx: Receiver<String>,
}

impl HotReloader {
    pub fn spawn(enabled: bool) -> Self {
        let enabled = Arc::new(AtomicBool::new(enabled));
        let roots: Arc<Mutex<BTreeMap<String, PathBuf>>> = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let prewarm: Arc<Mutex<Option<Prewarm>>> = Arc::default();
        let (e, r, s, p) = (
            enabled.clone(),
            roots.clone(),
            stop.clone(),
            prewarm.clone(),
        );
        let _ = std::thread::Builder::new()
            .name("hot-reload".into())
            .spawn(move || watch_loop(&e, &r, &p, &s, &tx));
        Self {
            enabled,
            roots,
            prewarm,
            stop,
            rx,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
        if !on {
            while self.rx.try_recv().is_ok() {}
        }
    }

    /// Replaces the set of watched resources (name to folder).
    pub fn set_roots(&self, roots: BTreeMap<String, PathBuf>) {
        if let Ok(mut guard) = self.roots.lock()
            && *guard != roots
        {
            *guard = roots;
        }
    }

    /// Runs `prewarm` on a changed folder before reporting it, on the watcher thread.
    pub fn set_prewarm(&self, prewarm: Prewarm) {
        if let Ok(mut guard) = self.prewarm.lock() {
            *guard = Some(prewarm);
        }
    }

    /// Resources whose files changed since the last call.
    pub fn drain(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        while let Ok(name) = self.rx.try_recv() {
            if !out.contains(&name) {
                out.push(name);
            }
        }
        if self.enabled() { out } else { Vec::new() }
    }
}

impl Drop for HotReloader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn watch_loop(
    enabled: &AtomicBool,
    roots: &Mutex<BTreeMap<String, PathBuf>>,
    prewarm: &Mutex<Option<Prewarm>>,
    stop: &AtomicBool,
    tx: &Sender<String>,
) {
    let mut watched: BTreeMap<String, Watched> = BTreeMap::new();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(POLL);
        if !enabled.load(Ordering::Relaxed) {
            watched.clear();
            continue;
        }
        let current = roots.lock().map(|g| g.clone()).unwrap_or_default();
        watched.retain(|name, w| current.get(name) == Some(&w.root));
        let now = Instant::now();
        for (name, root) in current {
            let fp = fingerprint(&root);
            let w = watched.entry(name.clone()).or_insert(Watched {
                root,
                last: None,
                changed_at: None,
            });
            match w.last {
                None => w.last = Some(fp),
                Some(prev) if prev != fp => {
                    w.last = Some(fp);
                    w.changed_at = Some(now);
                }
                Some(_) => {
                    if w.changed_at
                        .is_some_and(|t| now.duration_since(t) >= SETTLE)
                    {
                        w.changed_at = None;
                        let work = prewarm.lock().ok().and_then(|p| p.clone());
                        if let Some(work) = work {
                            work(&w.root);
                        }
                        if tx.send(name).is_err() {
                            return;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_file_is_reported_once() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("amsm-hot-reload-{nanos}"));
        fs::create_dir_all(root.join("server")).unwrap();
        fs::write(root.join("server/main.lua"), "print(1)").unwrap();
        let hr = HotReloader::spawn(true);
        hr.set_roots(BTreeMap::from([("demo".to_owned(), root.clone())]));
        std::thread::sleep(Duration::from_millis(1200));
        assert!(hr.drain().is_empty(), "nothing changed yet");
        fs::write(root.join("server/main.lua"), "print(22)").unwrap();
        fs::write(root.join(".cache"), "ignored").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got = Vec::new();
        while got.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
            got = hr.drain();
        }
        assert_eq!(got, vec!["demo".to_owned()]);
        std::thread::sleep(Duration::from_millis(1500));
        assert!(hr.drain().is_empty(), "one change gives one restart");
        hr.set_enabled(false);
        fs::write(root.join("server/main.lua"), "print(333)").unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        assert!(hr.drain().is_empty(), "off means off");
        let _ = fs::remove_dir_all(&root);
    }
}
