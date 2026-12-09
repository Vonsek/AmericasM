//! Pure-std resource hot-reload watcher (`americasm-cli dev <resource_dir> --server <url> --token-file <file> [--once]`).
//!
//! Monitors a resource directory using mtime + file size + BLAKE3 content hashing at a 50ms poll
//! interval (<150ms change detection latency) and triggers zero-reconnect
//! `POST /v1/resource/restart` on the target server's Admin REST API.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

use americasm_resources::ResourceManifest;

/// Default directory poll interval (`50 ms`, well below the `< 150 ms` detection target).
pub const DEFAULT_DEV_POLL_INTERVAL_MS: u64 = 50;

/// Configuration for `americasm-cli dev`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DevWatchConfig {
    pub resource_dir: PathBuf,
    pub server_url: String,
    pub token_file: PathBuf,
    pub poll_interval_ms: u64,
    pub once: bool,
}

/// Summary returned by [`run_dev_watch`] (primarily used in `--once` mode and tests).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DevWatchReport {
    pub resource_name: String,
    pub files_tracked: usize,
    pub restarts_triggered: usize,
    pub last_status_code: u16,
    pub last_response_body: String,
}

/// Single tracked file metadata + BLAKE3 content digest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileStamp {
    pub modified_nanos: u128,
    pub len: u64,
    pub hash: [u8; 32],
}

/// Point-in-time snapshot of all files in a resource directory.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DirectorySnapshot {
    pub files: BTreeMap<String, FileStamp>,
}

impl DirectorySnapshot {
    /// Captures mtime, size, and BLAKE3 hashes for all non-ignored files under `root`.
    pub fn capture(root: &Path) -> Result<Self, String> {
        let mut files = BTreeMap::new();
        capture_recursive(root, root, &mut files)?;
        Ok(Self { files })
    }

    /// Captures a fast incremental snapshot reusing previous BLAKE3 hashes when `(mtime, len)`
    /// are unchanged, hashing only files whose metadata changed.
    pub fn capture_incremental(root: &Path, prev: &Self) -> Result<Self, String> {
        let mut files = BTreeMap::new();
        capture_incremental_recursive(root, root, &prev.files, &mut files)?;
        Ok(Self { files })
    }

    /// Returns sorted relative paths of files that were added, removed, or whose BLAKE3 content
    /// hash changed relative to `previous`.
    pub fn diff_changed_paths(&self, previous: &Self) -> Vec<String> {
        let mut changed = Vec::new();
        for (path, stamp) in &self.files {
            match previous.files.get(path) {
                Some(old) if old.hash == stamp.hash => {}
                _ => changed.push(path.clone()),
            }
        }
        for old_path in previous.files.keys() {
            if !self.files.contains_key(old_path) {
                changed.push(old_path.clone());
            }
        }
        changed.sort();
        changed
    }
}

/// Resolves the canonical resource name from `<resource_dir>/resource.toml`, falling back to
/// the directory basename if no manifest is present.
pub fn resolve_resource_name(resource_dir: &Path) -> Result<String, String> {
    if !resource_dir.is_dir() {
        return Err(format!(
            "resource directory does not exist: {}",
            resource_dir.display()
        ));
    }
    let manifest_path = resource_dir.join("resource.toml");
    if manifest_path.is_file() {
        let manifest = ResourceManifest::load(&manifest_path)
            .map_err(|e| format!("failed to parse {}: {e}", manifest_path.display()))?;
        return Ok(manifest.resource.name);
    }
    resource_dir
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_owned)
        .ok_or_else(|| {
            format!(
                "could not determine resource name from {}",
                resource_dir.display()
            )
        })
}

/// Reads and trims the Admin REST API bearer token from `token_file`.
pub fn read_admin_token(token_file: &Path) -> Result<String, String> {
    let raw = fs::read_to_string(token_file)
        .map_err(|e| format!("failed to read token file {}: {e}", token_file.display()))?;
    let token = raw.trim().to_owned();
    if token.is_empty() {
        return Err(format!("token file {} is empty", token_file.display()));
    }
    Ok(token)
}

/// Sends a pure-std HTTP/1.1 `POST /v1/resource/restart` request with `Authorization: Bearer`.
pub fn trigger_resource_restart(
    server_url: &str,
    token: &str,
    resource_name: &str,
) -> Result<(u16, String), String> {
    let (host, port, base_path) = parse_http_url(server_url)?;
    let target_addr = format!("{host}:{port}");
    let sock_addr = target_addr
        .to_socket_addrs()
        .map_err(|e| format!("failed to resolve '{target_addr}': {e}"))?
        .next()
        .ok_or_else(|| format!("no socket address resolved for '{target_addr}'"))?;

    let mut stream = TcpStream::connect_timeout(&sock_addr, Duration::from_secs(3))
        .map_err(|e| format!("failed to connect to {server_url}: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let escaped_name = escape_json_str(resource_name);
    let body = format!("{{\"resource\":\"{escaped_name}\"}}");
    let endpoint = if base_path.is_empty() || base_path == "/" {
        "/v1/resource/restart".to_owned()
    } else {
        format!("{}/v1/resource/restart", base_path.trim_end_matches('/'))
    };

    let req = format!(
        "POST {endpoint} HTTP/1.1\r\n\
         Host: {host}:{port}\r\n\
         Authorization: Bearer {token}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n\
         {body}",
        body.len()
    );

    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("failed to write HTTP request: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("failed to flush HTTP request: {e}"))?;

    let mut raw_resp = Vec::new();
    stream
        .read_to_end(&mut raw_resp)
        .map_err(|e| format!("failed to read HTTP response: {e}"))?;

    let resp_str = String::from_utf8_lossy(&raw_resp);
    let (head, resp_body) = resp_str
        .split_once("\r\n\r\n")
        .or_else(|| resp_str.split_once("\n\n"))
        .unwrap_or((resp_str.as_ref(), ""));
    let status_line = head.lines().next().unwrap_or("");
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed HTTP status line: '{status_line}'"))?;

    Ok((status_code, resp_body.trim().to_owned()))
}

/// Polls `resource_dir` until at least one file content change is detected or `timeout` elapses.
/// Returns `Ok(Some((changed_paths, elapsed)))` on change, or `Ok(None)` on timeout.
pub fn wait_for_directory_change(
    resource_dir: &Path,
    baseline: &mut DirectorySnapshot,
    poll_interval: Duration,
    timeout: Duration,
) -> Result<Option<(Vec<String>, Duration)>, String> {
    let started = Instant::now();
    loop {
        let next = DirectorySnapshot::capture_incremental(resource_dir, baseline)?;
        let changed = next.diff_changed_paths(baseline);
        if !changed.is_empty() {
            *baseline = next;
            return Ok(Some((changed, started.elapsed())));
        }
        if started.elapsed() >= timeout {
            return Ok(None);
        }
        std::thread::sleep(poll_interval);
    }
}

/// Runs the dev hot-reload watcher. When `config.once` is `true`, captures the snapshot, sends
/// a single deterministic `POST /v1/resource/restart`, and returns immediately.
pub fn run_dev_watch(config: &DevWatchConfig) -> Result<DevWatchReport, String> {
    let resource_name = resolve_resource_name(&config.resource_dir)?;
    let token = read_admin_token(&config.token_file)?;
    let mut snapshot = DirectorySnapshot::capture(&config.resource_dir)?;
    let files_tracked = snapshot.files.len();

    if config.once {
        let (status, body) =
            trigger_resource_restart(&config.server_url, &token, &resource_name)?;
        if !(200..300).contains(&status) {
            return Err(format!(
                "POST /v1/resource/restart failed with HTTP {status}: {body}"
            ));
        }
        return Ok(DevWatchReport {
            resource_name,
            files_tracked,
            restarts_triggered: 1,
            last_status_code: status,
            last_response_body: body,
        });
    }

    let poll = Duration::from_millis(config.poll_interval_ms.max(10));
    println!(
        "Watching '{}' ({} files, poll={}ms) -> {}",
        resource_name,
        files_tracked,
        poll.as_millis(),
        config.server_url
    );

    loop {
        std::thread::sleep(poll);
        let next = DirectorySnapshot::capture_incremental(&config.resource_dir, &snapshot)?;
        let changed = next.diff_changed_paths(&snapshot);
        if !changed.is_empty() {
            snapshot = next;
            let started = Instant::now();
            match trigger_resource_restart(&config.server_url, &token, &resource_name) {
                Ok((status, body)) if (200..300).contains(&status) => {
                    println!(
                        "[reload] '{}' restarted in {}ms (HTTP {}, changed: {})",
                        resource_name,
                        started.elapsed().as_millis(),
                        status,
                        changed.join(", ")
                    );
                    let _ = body;
                }
                Ok((status, body)) => {
                    eprintln!(
                        "[reload] '{}' restart rejected (HTTP {}): {}",
                        resource_name, status, body
                    );
                }
                Err(err) => {
                    eprintln!("[reload] '{}' restart error: {err}", resource_name);
                }
            }
        }
    }
}

fn parse_http_url(raw: &str) -> Result<(String, u16, String), String> {
    let stripped = raw
        .trim()
        .strip_prefix("http://")
        .ok_or_else(|| format!("server URL must start with 'http://': '{raw}'"))?;
    let (authority, path) = match stripped.find('/') {
        Some(idx) => (&stripped[..idx], stripped[idx..].to_owned()),
        None => (stripped, String::new()),
    };
    if authority.is_empty() {
        return Err(format!("missing host in server URL '{raw}'"));
    }
    let (host, port) = if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| format!("invalid port '{p}' in server URL '{raw}'"))?;
        (h.to_owned(), port)
    } else {
        (authority.to_owned(), 80)
    };
    Ok((host, port, path))
}

fn escape_json_str(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn is_ignored_dir(name: &str) -> bool {
    matches!(name, ".git" | "node_modules" | "target" | ".vscode")
}

fn file_mtime_nanos(meta: &fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn hash_file(path: &Path) -> Result<[u8; 32], String> {
    let bytes = fs::read(path)
        .map_err(|e| format!("failed to hash {}: {e}", path.display()))?;
    Ok(*blake3::hash(&bytes).as_bytes())
}

fn capture_recursive(
    root: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, FileStamp>,
) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("dir entry error in {}: {e}", dir.display()))?;
        let full = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if full.is_dir() {
            if !is_ignored_dir(&name_str) {
                capture_recursive(root, &full, out)?;
            }
            continue;
        }
        if full.is_file() {
            let meta = fs::metadata(&full)
                .map_err(|e| format!("stat failed for {}: {e}", full.display()))?;
            let rel = rel_forward_slash(root, &full)?;
            let hash = hash_file(&full)?;
            out.insert(
                rel,
                FileStamp {
                    modified_nanos: file_mtime_nanos(&meta),
                    len: meta.len(),
                    hash,
                },
            );
        }
    }
    Ok(())
}

fn capture_incremental_recursive(
    root: &Path,
    dir: &Path,
    prev: &BTreeMap<String, FileStamp>,
    out: &mut BTreeMap<String, FileStamp>,
) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("dir entry error in {}: {e}", dir.display()))?;
        let full = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if full.is_dir() {
            if !is_ignored_dir(&name_str) {
                capture_incremental_recursive(root, &full, prev, out)?;
            }
            continue;
        }
        if full.is_file() {
            let meta = fs::metadata(&full)
                .map_err(|e| format!("stat failed for {}: {e}", full.display()))?;
            let rel = rel_forward_slash(root, &full)?;
            let mtime = file_mtime_nanos(&meta);
            let len = meta.len();
            let hash = match prev.get(&rel) {
                Some(old) if old.modified_nanos == mtime && old.len == len => old.hash,
                _ => hash_file(&full)?,
            };
            out.insert(
                rel,
                FileStamp {
                    modified_nanos: mtime,
                    len,
                    hash,
                },
            );
        }
    }
    Ok(())
}

fn rel_forward_slash(root: &Path, full: &Path) -> Result<String, String> {
    let rel = full
        .strip_prefix(root)
        .map_err(|e| format!("strip_prefix failed for {}: {e}", full.display()))?;
    Ok(rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/"))
}
