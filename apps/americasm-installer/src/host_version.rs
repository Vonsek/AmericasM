//! The host program's version for the mod's environment report.
//!
//! Many hosts (vodka, larp builds) ship without a Windows version resource, so the mod alone
//! reports `?`. The launcher reads it once: the PE resource, else the first version-looking
//! token of `<host> --version`, cached by path, size and modification time.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Environment variable the mod reads (`americasm-client-asi::client_env::HOST_VERSION_ENV`).
pub const HOST_VERSION_ENV: &str = "AMERICASM_HOST_VERSION";

const CACHE_FILE: &str = "host-version.txt";
const RUN_TIMEOUT: Duration = Duration::from_secs(3);

/// Host version, or `None` when neither the resource nor `--version` gives one.
pub fn host_version(host_exe: &Path, cache_dir: Option<&Path>) -> Option<String> {
    let key = cache_key(host_exe)?;
    if let Some(dir) = cache_dir
        && let Ok(text) = std::fs::read_to_string(dir.join(CACHE_FILE))
        && let Some((k, v)) = text.trim_end().split_once('\t')
        && k == key
    {
        return (!v.is_empty()).then(|| v.to_owned());
    }
    let found = from_resource(host_exe).or_else(|| from_version_flag(host_exe));
    if let Some(dir) = cache_dir {
        let _ = std::fs::write(
            dir.join(CACHE_FILE),
            format!("{key}\t{}\n", found.as_deref().unwrap_or("")),
        );
    }
    found
}

/// Sets [`HOST_VERSION_ENV`] when a version is known.
pub fn apply_env(
    host_exe: &Path,
    cache_dir: Option<&Path>,
    env: &mut std::collections::BTreeMap<String, String>,
) {
    if let Some(v) = host_version(host_exe, cache_dir) {
        env.insert(HOST_VERSION_ENV.to_owned(), v);
    }
}

fn cache_key(exe: &Path) -> Option<String> {
    let meta = std::fs::metadata(exe).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    Some(format!("{}|{}|{}", exe.display(), meta.len(), mtime))
}

fn from_resource(exe: &Path) -> Option<String> {
    let mut buf = Vec::new();
    std::fs::File::open(exe)
        .ok()?
        .take(64 * 1024 * 1024)
        .read_to_end(&mut buf)
        .ok()?;
    americasm_aob::pe_version::version_from_pe_bytes(&buf)
}

fn from_version_flag(exe: &Path) -> Option<String> {
    let mut cmd = Command::new(exe);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().ok()?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < RUN_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut out = String::new();
    child
        .stdout
        .take()?
        .take(4096)
        .read_to_string(&mut out)
        .ok()?;
    version_token(&out)
}

/// First token that looks like a version: starts with a digit (after an optional `v`) and has a
/// dot, e.g. `vodka 1.4.2` -> `1.4.2`, `v2.13` -> `2.13`, `0.3.1-test.46`.
pub fn version_token(text: &str) -> Option<String> {
    let line = text.lines().find(|l| !l.trim().is_empty())?;
    line.split(|c: char| c.is_whitespace() || c == ',' || c == '(' || c == ')')
        .map(|t| t.strip_prefix('v').unwrap_or(t))
        .find(|t| {
            t.starts_with(|c: char| c.is_ascii_digit())
                && t.contains('.')
                && t.len() <= 32
                && t.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_'))
        })
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_tokens() {
        assert_eq!(version_token("vodka 1.4.2\n").as_deref(), Some("1.4.2"));
        assert_eq!(version_token("yotikz v2.13").as_deref(), Some("2.13"));
        assert_eq!(
            version_token("kelvaroq-engine 0.3.1-test.46 (abc)").as_deref(),
            Some("0.3.1-test.46")
        );
        assert_eq!(version_token("usage: larp run"), None);
        assert_eq!(version_token(""), None);
    }

    #[test]
    fn missing_exe_gives_none_and_writes_nothing() {
        let dir = std::env::temp_dir().join(format!("am-hv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(host_version(&dir.join("nope.exe"), Some(&dir)), None);
        assert!(!dir.join(CACHE_FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
