//! Which game build the player dumped: SHA-256 of `game_scarlett_master.exe`, matched against
//! the known-builds table (`title-builds.toml`).
//!
//! The hash is computed once and cached in `<data-mp>\title-fingerprint.txt` by file size and
//! modified time, so later launches cost a `stat`. The table is the one compiled into this
//! build, unless a signed `title-builds.toml` + `title-builds.toml.sig` sits in
//! `%LOCALAPPDATA%\AmericasM` or the install folder (Ed25519 over a domain-separated BLAKE3
//! transcript, like `host-profiles.toml`): a title update then needs only a new signed table.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use americasm_aob::title_builds::{
    MAX_TITLE_BUILDS_LEN, TITLE_BUILDS_FILENAME, TitleBuild, TitleBuildTable, TitleStatus,
};
use americasm_proto::{PlayerIdentity, verify_ed25519_strict};
use sha2::{Digest, Sha256};

/// Detached Ed25519 hex signature sidecar for [`TITLE_BUILDS_FILENAME`].
pub const TITLE_BUILDS_SIG_FILENAME: &str = "title-builds.toml.sig";

/// Domain separator binding signatures to `title-builds.toml`.
pub const TITLE_BUILDS_DOMAIN: &[u8] = b"AMERICASM-TITLE-BUILDS-V1\0";

/// Cache file in `data-mp`.
pub const FINGERPRINT_CACHE_FILENAME: &str = "title-fingerprint.txt";

/// Variable naming the matched build for the mod (`1.0.2.1`), empty when unknown.
pub const TITLE_BUILD_ENV: &str = "AMERICASM_TITLE_BUILD";

/// Variable carrying the full SHA-256 of the game program for the mod.
pub const TITLE_SHA256_ENV: &str = "AMERICASM_TITLE_SHA256";

/// Largest program file hashed (the 1.0.2.1 program is 120 MB).
const MAX_TITLE_EXE_BYTES: u64 = 1024 * 1024 * 1024;

/// What the launcher knows about the player's game files.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TitleFingerprint {
    /// Lowercase hex SHA-256 of `game_scarlett_master.exe`.
    pub sha256: String,
    /// File size in bytes.
    pub size: u64,
    /// The known build it matches, if any.
    pub build: Option<TitleBuild>,
}

impl TitleFingerprint {
    /// One line for Settings: `"1.0.2.1, supported"` or `"unknown build (sha256 1a2b3c4d…)"`.
    pub fn summary(&self) -> String {
        match &self.build {
            Some(b) => match b.status {
                TitleStatus::Supported => format!("{}, supported", b.name),
                TitleStatus::Untested => format!("{}, not tested yet", b.name),
                TitleStatus::Unsupported => format!("{}, not supported", b.name),
            },
            None => format!(
                "unknown build (sha256 {}…)",
                &self.sha256[..self.sha256.len().min(8)]
            ),
        }
    }

    /// Whether the launcher should warn before Play.
    pub fn needs_warning(&self) -> bool {
        self.build
            .as_ref()
            .is_none_or(|b| b.status != TitleStatus::Supported)
    }
}

/// BLAKE3 transcript signed by Ed25519 for `toml_bytes`.
pub fn title_builds_transcript(toml_bytes: &[u8]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(TITLE_BUILDS_DOMAIN);
    hasher.update(&(toml_bytes.len() as u64).to_le_bytes());
    hasher.update(toml_bytes);
    *hasher.finalize().as_bytes()
}

/// Signs `toml_bytes`, returning the 128-char lowercase hex signature for the `.sig` sidecar.
pub fn sign_title_builds_toml(signer: &PlayerIdentity, toml_bytes: &[u8]) -> String {
    hex(&signer.sign(&title_builds_transcript(toml_bytes)))
}

/// Verifies a signed table and parses it. `None` on any size, signature or parse problem.
pub fn verify_title_builds_toml(
    toml_bytes: &[u8],
    sig_hex: &str,
    expected_pubkey: &[u8; 32],
) -> Option<TitleBuildTable> {
    if toml_bytes.len() > MAX_TITLE_BUILDS_LEN {
        return None;
    }
    let sig = unhex_64(sig_hex.trim())?;
    if !verify_ed25519_strict(expected_pubkey, &title_builds_transcript(toml_bytes), &sig) {
        return None;
    }
    let table = TitleBuildTable::parse(std::str::from_utf8(toml_bytes).ok()?).ok()?;
    (!table.builds.is_empty()).then_some(table)
}

/// The table to use: a verified signed copy from the first of `dirs` that has one, else the
/// compiled table.
pub fn load_table(dirs: &[PathBuf], expected_pubkey: Option<&[u8; 32]>) -> TitleBuildTable {
    if let Some(key) = expected_pubkey {
        for dir in dirs {
            let Some(toml) = read_capped(&dir.join(TITLE_BUILDS_FILENAME), MAX_TITLE_BUILDS_LEN)
            else {
                continue;
            };
            let Some(sig) = read_capped(&dir.join(TITLE_BUILDS_SIG_FILENAME), 512) else {
                continue;
            };
            if let Ok(sig) = String::from_utf8(sig)
                && let Some(table) = verify_title_builds_toml(&toml, &sig, key)
            {
                return table;
            }
        }
    }
    TitleBuildTable::builtin()
}

/// Directories searched for a signed table: `%LOCALAPPDATA%\AmericasM`, then the install folder.
pub fn table_dirs(target_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::with_capacity(2);
    if let Some(la) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(la).join("AmericasM"));
    }
    dirs.push(target_dir.to_path_buf());
    dirs
}

/// The table for `target_dir`, verified with the release key when one is configured.
pub fn table_for_install(target_dir: &Path) -> TitleBuildTable {
    let key = crate::locator::resolve_release_pubkey(None)
        .ok()
        .and_then(|hex| americasm_proto::decode_ed25519_pubkey_hex(hex.trim()));
    load_table(&table_dirs(target_dir), key.as_ref())
}

/// Hashes `game_exe` (or takes the cached hash from `cache_dir`) and matches it in `table`.
pub fn fingerprint(
    game_exe: &Path,
    cache_dir: Option<&Path>,
    table: &TitleBuildTable,
) -> std::io::Result<TitleFingerprint> {
    let meta = std::fs::metadata(game_exe)?;
    if !meta.is_file() || meta.len() > MAX_TITLE_EXE_BYTES {
        return Err(std::io::Error::other("not a game program file"));
    }
    let size = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    let cache_path = cache_dir.map(|d| d.join(FINGERPRINT_CACHE_FILENAME));
    let cache_key = format!("{size} {mtime} {}", game_exe.display());
    let cached = cache_path
        .as_deref()
        .and_then(|p| read_capped(p, 4096))
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|text| {
            let (key, hash) = text.trim().rsplit_once('\n')?;
            (key == cache_key && hash.len() == 64 && hash.bytes().all(|c| c.is_ascii_hexdigit()))
                .then(|| hash.to_owned())
        });
    let sha256 = match cached {
        Some(h) => h,
        None => {
            let h = sha256_file(game_exe)?;
            if let Some(p) = cache_path.as_deref() {
                let _ = std::fs::write(p, format!("{cache_key}\n{h}\n"));
            }
            h
        }
    };
    let build = table.find_by_file(&sha256, size).cloned();
    Ok(TitleFingerprint {
        sha256,
        size,
        build,
    })
}

/// Lowercase hex SHA-256 of a file, streamed.
pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(hasher.finalize().as_slice()))
}

/// Adds [`TITLE_BUILD_ENV`] and [`TITLE_SHA256_ENV`] for the mod.
pub fn apply_env(fp: &TitleFingerprint, env: &mut std::collections::BTreeMap<String, String>) {
    env.insert(TITLE_SHA256_ENV.to_owned(), fp.sha256.clone());
    env.insert(
        TITLE_BUILD_ENV.to_owned(),
        fp.build
            .as_ref()
            .map(|b| b.name.clone())
            .unwrap_or_default(),
    );
}

fn read_capped(path: &Path, max: usize) -> Option<Vec<u8>> {
    let file = File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut buf = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut buf).ok()?;
    (buf.len() <= max).then_some(buf)
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0f)] as char);
    }
    out
}

fn unhex_64(s: &str) -> Option<[u8; 64]> {
    if s.len() != 128 {
        return None;
    }
    let mut out = [0u8; 64];
    for (i, chunk) in s.as_bytes().chunks(2).enumerate() {
        let txt = std::str::from_utf8(chunk).ok()?;
        out[i] = u8::from_str_radix(txt, 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(label: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("am-title-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn hashes_caches_and_matches() {
        let dir = tmp("fp");
        let exe = dir.join("game_scarlett_master.exe");
        std::fs::write(&exe, b"abc").unwrap();
        let want = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let table = TitleBuildTable::parse(&format!(
            "[[build]]\nname = \"test\"\nsha256 = \"{}\"\nsize = 3\nstatus = \"supported\"\n",
            &want[..16]
        ))
        .unwrap();
        let fp = fingerprint(&exe, Some(&dir), &table).unwrap();
        assert_eq!(fp.sha256, want);
        assert_eq!(fp.build.as_ref().map(|b| b.name.as_str()), Some("test"));
        assert_eq!(fp.summary(), "test, supported");
        assert!(!fp.needs_warning());
        // Second call reads the cache (prove it by poisoning the cached hash).
        let cache = dir.join(FINGERPRINT_CACHE_FILENAME);
        let text = std::fs::read_to_string(&cache)
            .unwrap()
            .replace(want, &"0".repeat(64));
        std::fs::write(&cache, text).unwrap();
        let again = fingerprint(&exe, Some(&dir), &table).unwrap();
        assert_eq!(again.sha256, "0".repeat(64));
        assert!(again.build.is_none());
        assert!(again.needs_warning());
        assert_eq!(again.summary(), "unknown build (sha256 00000000…)");
        let mut env = std::collections::BTreeMap::new();
        apply_env(&fp, &mut env);
        assert_eq!(env.get(TITLE_BUILD_ENV).map(String::as_str), Some("test"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn signed_table_overrides_builtin_only_when_valid() {
        let dir = tmp("sig");
        let signer = PlayerIdentity::generate().expect("key");
        let other = PlayerIdentity::generate().expect("key");
        let text = b"[[build]]\nname = \"9.9.9\"\nsha256 = \"0123456789abcdef\"\n";
        std::fs::write(dir.join(TITLE_BUILDS_FILENAME), text).unwrap();
        std::fs::write(
            dir.join(TITLE_BUILDS_SIG_FILENAME),
            sign_title_builds_toml(&signer, text),
        )
        .unwrap();
        let key = signer.verifying_key_bytes();
        let t = load_table(std::slice::from_ref(&dir), Some(&key));
        assert!(t.find_by_name("9.9.9").is_some());
        // Wrong key, or a tampered table: the compiled table is used.
        let wrong = other.verifying_key_bytes();
        let t = load_table(std::slice::from_ref(&dir), Some(&wrong));
        assert!(t.find_by_name("1.0.2.1").is_some());
        std::fs::write(
            dir.join(TITLE_BUILDS_FILENAME),
            b"[[build]]\nname = \"9.9.8\"\nsha256 = \"0123456789abcdef\"\n",
        )
        .unwrap();
        let t = load_table(std::slice::from_ref(&dir), Some(&key));
        assert!(t.find_by_name("9.9.8").is_none());
        assert!(t.find_by_name("1.0.2.1").is_some());
        std::fs::remove_dir_all(&dir).ok();
    }
}
