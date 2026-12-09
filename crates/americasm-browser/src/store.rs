//! Persistent Server Browser favorites and connection history (`data-mp\servers.toml`).

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use americasm_proto::{KnownServerMeta, KnownServersStore, ServerProfile};

static SAVE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Saved server entry persisted in `servers.toml`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SavedServer {
    pub endpoint: String,
    pub name: String,
    pub profile: ServerProfile,
    pub favorite: bool,
    pub last_connected_unix: u64,
}

/// Manages favorites & recent connection history persisted to `data-mp\servers.toml`.
pub struct ServerBrowserStore {
    entries: BTreeMap<String, SavedServer>,
    path: Option<PathBuf>,
}

impl Default for ServerBrowserStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ServerBrowserStore {
    pub fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            path: None,
        }
    }

    /// Loads `known_servers.json` or legacy `servers.toml` from `path`, starting empty if absent.
    pub fn load_or_empty(path: &Path) -> Self {
        let mut store = Self {
            entries: BTreeMap::new(),
            path: Some(path.to_path_buf()),
        };
        if is_json_path(path) {
            if let Ok(known) = KnownServersStore::load(path) {
                for (endpoint, meta) in known.all_meta() {
                    let profile = meta
                        .profile
                        .parse::<ServerProfile>()
                        .unwrap_or_default();
                    store.entries.insert(
                        endpoint.to_ascii_lowercase(),
                        SavedServer {
                            endpoint: endpoint.clone(),
                            name: meta.name.clone(),
                            profile,
                            favorite: meta.favorite,
                            last_connected_unix: meta.last_connected_unix,
                        },
                    );
                }
            }
            return store;
        }
        if let Ok(text) = fs::read_to_string(path) {
            for entry in parse_servers_toml(&text) {
                store
                    .entries
                    .insert(entry.endpoint.to_ascii_lowercase(), entry);
            }
        }
        store
    }

    /// Returns `true` if `endpoint` is currently marked as a favorite.
    pub fn is_favorite(&self, endpoint: &str) -> bool {
        let key = endpoint.trim().to_ascii_lowercase();
        self.entries.get(&key).is_some_and(|e| e.favorite)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Toggles favorite status for `endpoint` and persists to disk if a path is configured.
    pub fn toggle_favorite(&mut self, endpoint: &str, name: &str, profile: ServerProfile) -> bool {
        let key = endpoint.trim().to_ascii_lowercase();
        let new_state = match self.entries.get_mut(&key) {
            Some(e) => {
                e.favorite = !e.favorite;
                if !name.trim().is_empty() {
                    e.name = name.trim().to_owned();
                }
                e.favorite
            }
            None => {
                self.entries.insert(
                    key,
                    SavedServer {
                        endpoint: endpoint.trim().to_owned(),
                        name: name.trim().to_owned(),
                        profile,
                        favorite: true,
                        last_connected_unix: 0,
                    },
                );
                true
            }
        };
        let _ = self.save();
        new_state
    }

    /// Records a connection attempt in history (preserving existing favorite flag).
    pub fn record_connect(
        &mut self,
        endpoint: &str,
        name: &str,
        profile: ServerProfile,
        now_unix: u64,
    ) {
        let key = endpoint.trim().to_ascii_lowercase();
        let entry = self.entries.entry(key).or_insert_with(|| SavedServer {
            endpoint: endpoint.trim().to_owned(),
            name: name.trim().to_owned(),
            profile,
            favorite: false,
            last_connected_unix: 0,
        });
        if !name.trim().is_empty() {
            entry.name = name.trim().to_owned();
        }
        entry.profile = profile;
        entry.last_connected_unix = now_unix;
        let _ = self.save();
    }

    pub fn favorite_endpoints(&self) -> HashSet<String> {
        self.entries
            .values()
            .filter(|e| e.favorite)
            .map(|e| e.endpoint.to_ascii_lowercase())
            .collect()
    }

    pub fn favorites(&self) -> Vec<SavedServer> {
        self.entries
            .values()
            .filter(|e| e.favorite)
            .cloned()
            .collect()
    }

    pub fn recent_history(&self, limit: usize) -> Vec<SavedServer> {
        let mut list: Vec<SavedServer> = self
            .entries
            .values()
            .filter(|e| e.last_connected_unix > 0)
            .cloned()
            .collect();
        list.sort_by_key(|a| std::cmp::Reverse(a.last_connected_unix));
        list.truncate(limit);
        list
    }

    /// Serializes entries as clean human-readable `servers.toml`.
    pub fn to_toml(&self) -> String {
        let mut out = String::from("# CTA Multiplayer Server Browser Favorites & History\n");
        for e in self.entries.values() {
            out.push_str("\n[[server]]\n");
            out.push_str(&format!("endpoint = \"{}\"\n", escape_toml(&e.endpoint)));
            out.push_str(&format!("name = \"{}\"\n", escape_toml(&e.name)));
            out.push_str(&format!("profile = \"{}\"\n", e.profile));
            out.push_str(&format!("favorite = {}\n", e.favorite));
            out.push_str(&format!(
                "last_connected_unix = {}\n",
                e.last_connected_unix
            ));
        }
        out
    }

    /// Saves atomically via unique `create_new` temp file + Windows-safe replacement
    /// (preserving any TOFU Ed25519 keys when writing `known_servers.json`).
    pub fn save(&self) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if is_json_path(path) {
            let mut known = KnownServersStore::load(path).unwrap_or_default();
            let existing_keys: Vec<String> = known.all_meta().keys().cloned().collect();
            for k in existing_keys {
                if !self.entries.contains_key(&k) {
                    known.set_meta(&k, KnownServerMeta::default());
                }
            }
            for e in self.entries.values() {
                if !e.favorite && e.last_connected_unix == 0 {
                    known.set_meta(&e.endpoint, KnownServerMeta::default());
                } else {
                    known.set_meta(
                        &e.endpoint,
                        KnownServerMeta {
                            name: e.name.clone(),
                            favorite: e.favorite,
                            last_connected_unix: e.last_connected_unix,
                            profile: e.profile.to_string(),
                        },
                    );
                }
            }
            return known.save(path);
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let seq = SAVE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("servers.toml");
        let tmp = path.with_file_name(format!("{file_name}.tmp.{pid}.{seq}"));
        let content = self.to_toml();
        let write_res = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .and_then(|mut f| {
                f.write_all(content.as_bytes())?;
                f.flush()
            });
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        if let Err(err) = replace_file_windows_safe(&tmp, path, pid, seq) {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        Ok(())
    }
}

fn is_json_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

fn parse_servers_toml(text: &str) -> Vec<SavedServer> {
    let mut out = Vec::new();
    let mut cur: Option<SavedServer> = None;

    for raw in text.trim_start_matches('\u{FEFF}').lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line == "[[server]]" {
            if let Some(prev) = cur.take()
                && !prev.endpoint.is_empty()
            {
                out.push(prev);
            }
            cur = Some(SavedServer {
                endpoint: String::new(),
                name: String::new(),
                profile: ServerProfile::default(),
                favorite: false,
                last_connected_unix: 0,
            });
            continue;
        }
        let Some(entry) = cur.as_mut() else {
            continue;
        };
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim();
        match key.as_str() {
            "endpoint" => entry.endpoint = unquote_toml(val),
            "name" => entry.name = unquote_toml(val),
            "profile" => {
                if let Ok(p) = unquote_toml(val).parse::<ServerProfile>() {
                    entry.profile = p;
                }
            }
            "favorite" => entry.favorite = val.eq_ignore_ascii_case("true"),
            "last_connected_unix" => {
                if let Ok(ts) = val.parse::<u64>() {
                    entry.last_connected_unix = ts;
                }
            }
            _ => {}
        }
    }
    if let Some(last) = cur
        && !last.endpoint.is_empty()
    {
        out.push(last);
    }
    out
}

fn replace_file_windows_safe(tmp: &Path, target: &Path, pid: u32, seq: u64) -> io::Result<()> {
    match fs::rename(tmp, target) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            if !target.exists() {
                return Err(first_err);
            }
            let file_name = target
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("servers.toml");
            let backup = target.with_file_name(format!("{file_name}.bak.{pid}.{seq}"));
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

fn escape_toml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {}
            c => out.push(c),
        }
    }
    out
}

fn unquote_toml(s: &str) -> String {
    let trimmed = s.trim();
    let Some(inner) = trimmed.strip_prefix('"').and_then(|x| x.strip_suffix('"')) else {
        return trimmed.to_owned();
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}
