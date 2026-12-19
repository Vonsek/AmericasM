//! Signed catalogs fetched between releases: `host-profiles.toml` (host forks the launcher knows)
//! and `title-builds.toml` (known game builds).
//!
//! Both live as assets of the fixed GitHub release tag [`CATALOG_TAG`], each with a detached
//! Ed25519 `.sig` made offline with the release key (`americasm-cli sign-catalog`). Every update
//! check downloads them, verifies them with the release key **before** writing anything, and
//! puts the verified pair in `%LOCALAPPDATA%\AmericasM\`, where the launcher already looks.
//! A new host fork or a title update is then supported without a new Setup. A missing,
//! oversized or badly signed catalog changes nothing.

use std::path::Path;
use std::time::Duration;

use americasm_aob::title_builds::{MAX_TITLE_BUILDS_LEN, TITLE_BUILDS_FILENAME};

use crate::host_profiles::{
    HOST_PROFILES_FILENAME, HOST_PROFILES_SIG_FILENAME, MAX_HOST_PROFILES_BYTES,
    verify_host_profiles_toml,
};
use crate::title_build::{TITLE_BUILDS_SIG_FILENAME, verify_title_builds_toml};

/// Release tag whose assets are the current catalogs (assets only, never a client release).
pub const CATALOG_TAG: &str = "catalog";

/// Where the catalog assets are downloaded from.
pub const CATALOG_BASE_URL: &str = "https://github.com/Vonsek/AmericasM/releases/download/catalog";

/// What one refresh did, per catalog.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CatalogRefresh {
    /// Catalogs written (verified and different from the copy on disk).
    pub updated: Vec<&'static str>,
    /// Catalogs left alone, with the reason (not published, bad signature, unchanged, ...).
    pub skipped: Vec<(&'static str, String)>,
}

/// Refreshes both catalogs into `dir` using `fetch` (URL → bytes, size-capped by the caller).
pub fn refresh_into(
    dir: &Path,
    pubkey: &[u8; 32],
    mut fetch: impl FnMut(&str, usize) -> Result<Vec<u8>, String>,
) -> CatalogRefresh {
    let mut report = CatalogRefresh::default();
    let catalogs: [(&'static str, &'static str, usize); 2] = [
        (
            HOST_PROFILES_FILENAME,
            HOST_PROFILES_SIG_FILENAME,
            MAX_HOST_PROFILES_BYTES,
        ),
        (
            TITLE_BUILDS_FILENAME,
            TITLE_BUILDS_SIG_FILENAME,
            MAX_TITLE_BUILDS_LEN,
        ),
    ];
    for (name, sig_name, max) in catalogs {
        let body = match fetch(&format!("{CATALOG_BASE_URL}/{name}"), max) {
            Ok(b) if b.len() <= max => b,
            Ok(_) => {
                report.skipped.push((name, "too large".to_owned()));
                continue;
            }
            Err(e) => {
                report.skipped.push((name, e));
                continue;
            }
        };
        let sig = match fetch(&format!("{CATALOG_BASE_URL}/{sig_name}"), 512)
            .and_then(|b| String::from_utf8(b).map_err(|_| "signature not UTF-8".to_owned()))
        {
            Ok(s) => s,
            Err(e) => {
                report.skipped.push((name, format!("signature: {e}")));
                continue;
            }
        };
        let verified = if name == HOST_PROFILES_FILENAME {
            verify_host_profiles_toml(&body, &sig, pubkey)
                .map(|_| ())
                .map_err(|e| e.to_string())
        } else {
            verify_title_builds_toml(&body, &sig, pubkey)
                .map(|_| ())
                .ok_or_else(|| "signature or table invalid".to_owned())
        };
        if let Err(e) = verified {
            report.skipped.push((name, e));
            continue;
        }
        if std::fs::read(dir.join(name)).is_ok_and(|old| old == body)
            && std::fs::read_to_string(dir.join(sig_name)).is_ok_and(|old| old.trim() == sig.trim())
        {
            report.skipped.push((name, "unchanged".to_owned()));
            continue;
        }
        match write_pair(dir, name, &body, sig_name, sig.trim()) {
            Ok(()) => report.updated.push(name),
            Err(e) => report.skipped.push((name, format!("write: {e}"))),
        }
    }
    report
}

/// Writes the table, then its signature, each through a temporary file and a rename. A reader
/// between the two renames sees a table whose signature doesn't match, and falls back to the
/// compiled catalog for that one start: never an unverified table.
fn write_pair(
    dir: &Path,
    name: &str,
    body: &[u8],
    sig_name: &str,
    sig: &str,
) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for (file, bytes) in [
        (name, body.to_vec()),
        (sig_name, format!("{sig}\n").into_bytes()),
    ] {
        let tmp = dir.join(format!("{file}.new"));
        std::fs::write(&tmp, &bytes)?;
        std::fs::rename(&tmp, dir.join(file))?;
    }
    Ok(())
}

/// Best-effort refresh into `%LOCALAPPDATA%\AmericasM` over HTTPS (GitHub hosts only), verified
/// with the release key `pubkey_hex`. Never fails the caller.
pub fn refresh_best_effort(pubkey_hex: &str) -> Option<CatalogRefresh> {
    let key = americasm_proto::decode_ed25519_pubkey_hex(pubkey_hex.trim())?;
    let dir = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty())?)
        .join("AmericasM");
    let report = refresh_into(&dir, &key, |url, max| {
        crate::winhttp::https_get_bytes(
            url,
            crate::winhttp::GITHUB_ASSET_ALLOWED_HOSTS,
            "application/octet-stream",
            max,
            Duration::from_secs(8),
        )
        .map_err(|e| e.to_string())
    });
    Some(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use americasm_proto::PlayerIdentity;
    use std::collections::HashMap;

    fn served(files: &[(&str, Vec<u8>)]) -> HashMap<String, Vec<u8>> {
        files
            .iter()
            .map(|(n, b)| (format!("{CATALOG_BASE_URL}/{n}"), b.clone()))
            .collect()
    }

    #[test]
    fn verified_catalogs_are_written_and_bad_ones_never() {
        let dir = std::env::temp_dir().join(format!("am-catalog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let key = PlayerIdentity::generate().expect("key");
        let pubkey = key.verifying_key_bytes();
        let hosts = b"[[host]]\nname = \"newfork\"\nexe = \"newfork.exe\"\n".to_vec();
        let titles = b"[[build]]\nname = \"1.0.3.0\"\nsha256 = \"0123456789abcdef\"\n".to_vec();
        let files = served(&[
            (HOST_PROFILES_FILENAME, hosts.clone()),
            (
                HOST_PROFILES_SIG_FILENAME,
                crate::host_profiles::sign_host_profiles_toml(&key, &hosts).into_bytes(),
            ),
            (TITLE_BUILDS_FILENAME, titles.clone()),
            (
                TITLE_BUILDS_SIG_FILENAME,
                crate::title_build::sign_title_builds_toml(&key, &titles).into_bytes(),
            ),
        ]);
        let fetch = |url: &str, _max: usize| files.get(url).cloned().ok_or("404".to_owned());
        let r = refresh_into(&dir, &pubkey, fetch);
        assert_eq!(r.updated, [HOST_PROFILES_FILENAME, TITLE_BUILDS_FILENAME]);
        assert_eq!(
            std::fs::read(dir.join(TITLE_BUILDS_FILENAME)).unwrap(),
            titles
        );
        let t = crate::title_build::load_table(std::slice::from_ref(&dir), Some(&pubkey));
        assert!(t.find_by_name("1.0.3.0").is_some());

        // Second run: nothing changes.
        let r = refresh_into(&dir, &pubkey, fetch);
        assert!(r.updated.is_empty());

        // A tampered table with the old signature is refused and the good copy stays.
        let mut bad = files.clone();
        bad.insert(
            format!("{CATALOG_BASE_URL}/{TITLE_BUILDS_FILENAME}"),
            b"[[build]]\nname = \"evil\"\nsha256 = \"0123456789abcdef\"\n".to_vec(),
        );
        let r = refresh_into(&dir, &pubkey, |u: &str, _| {
            bad.get(u).cloned().ok_or("404".to_owned())
        });
        assert!(r.updated.is_empty());
        assert_eq!(
            std::fs::read(dir.join(TITLE_BUILDS_FILENAME)).unwrap(),
            titles
        );

        // Signed with another key: refused.
        let other = PlayerIdentity::generate()
            .expect("key")
            .verifying_key_bytes();
        let r = refresh_into(&dir.join("x"), &other, fetch);
        assert!(r.updated.is_empty());
        assert!(!dir.join("x").join(TITLE_BUILDS_FILENAME).exists());

        // Not published: nothing happens.
        let r = refresh_into(&dir.join("y"), &pubkey, |_: &str, _| Err("404".to_owned()));
        assert!(r.updated.is_empty() && r.skipped.len() == 2);
        std::fs::remove_dir_all(&dir).ok();
    }
}
