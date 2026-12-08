//! Strict singleplayer isolation gate and path resolution for `cta_mp.asi`.
//!
//! Guarantees zero hooks, zero sockets, and zero file writes in singleplayer unless
//! explicitly opted in via `CTA_MP=1`, `LARP_MP=1`, or a `cta-mp.enabled` marker file
//! placed beside `cta_mp.asi`.

use std::env;
use std::path::{Path, PathBuf};

/// Marker file placed beside `cta_mp.asi` to opt into multiplayer without env scripts.
pub const MARKER_FILENAME: &str = "cta-mp.enabled";

/// Multiplayer INI configuration file stored inside the isolated MP data directory.
pub const CONFIG_FILENAME: &str = "multiplayer.ini";

/// Persistent Ed25519 player identity key file stored beside `multiplayer.ini` / `data-mp`.
pub const IDENTITY_KEY_FILENAME: &str = "identity.key";

/// Default user-supplied TOML signature profile filename beside `cta_mp.asi`.
pub const SIGNATURES_FILENAME: &str = "cta-signatures.toml";

/// Returns `true` only when multiplayer is explicitly enabled via `CTA_MP=1`, `LARP_MP=1`,
/// or a `cta-mp.enabled` file beside `cta_mp.asi`.
pub fn is_mp_enabled(dll_dir: Option<&Path>) -> bool {
    is_mp_enabled_with_env(
        env::var("CTA_MP").ok().as_deref(),
        env::var("LARP_MP").ok().as_deref(),
        dll_dir,
    )
}

/// Deterministic testable core of [`is_mp_enabled`].
pub fn is_mp_enabled_with_env(
    cta_mp_env: Option<&str>,
    larp_mp_env: Option<&str>,
    dll_dir: Option<&Path>,
) -> bool {
    if cta_mp_env.is_some_and(is_truthy) || larp_mp_env.is_some_and(is_truthy) {
        return true;
    }
    if cta_mp_env.is_some_and(is_falsy) || larp_mp_env.is_some_and(is_falsy) {
        return false;
    }
    dll_dir.is_some_and(|dir| dir.join(MARKER_FILENAME).is_file())
}

/// Resolves the runtime TOML signature profile path:
/// `CTA_SIGNATURES_PATH` env var -> `<dll_dir>/cta-signatures.toml` -> `cta-signatures.toml`.
pub fn resolve_signatures_path(dll_dir: Option<&Path>) -> PathBuf {
    resolve_signatures_path_with_env(env::var("CTA_SIGNATURES_PATH").ok().as_deref(), dll_dir)
}

/// Deterministic testable core of [`resolve_signatures_path`].
pub fn resolve_signatures_path_with_env(
    signatures_env: Option<&str>,
    dll_dir: Option<&Path>,
) -> PathBuf {
    if let Some(p) = signatures_env.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    if let Some(dir) = dll_dir {
        return dir.join(SIGNATURES_FILENAME);
    }
    PathBuf::from(SIGNATURES_FILENAME)
}

/// Resolves an isolated MP data directory (`identity.key`, `multiplayer.ini`),
/// separated from singleplayer save directories.
///
/// Honors `CTA_MP_DATA_DIR`, then `LARP_DATA_DIR`, then `<dll_dir>/data-mp` if present,
/// else `<dll_dir>/cta-mp-data`.
pub fn resolve_data_dir(dll_dir: Option<&Path>) -> PathBuf {
    resolve_data_dir_with_env(
        env::var("CTA_MP_DATA_DIR").ok().as_deref(),
        env::var("LARP_DATA_DIR").ok().as_deref(),
        dll_dir,
    )
}

/// Deterministic testable core of [`resolve_data_dir`].
pub fn resolve_data_dir_with_env(
    cta_mp_data_dir: Option<&str>,
    larp_data_dir: Option<&str>,
    dll_dir: Option<&Path>,
) -> PathBuf {
    if let Some(p) = cta_mp_data_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    if let Some(p) = larp_data_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    if let Some(dir) = dll_dir {
        let data_mp = dir.join("data-mp");
        if data_mp.is_dir() {
            return data_mp;
        }
        return dir.join("cta-mp-data");
    }
    PathBuf::from("cta-mp-data")
}

/// Resolves `multiplayer.ini` path: `CTA_MP_INI` -> `LARP_MP_INI` -> `<data_dir>/multiplayer.ini`.
pub fn resolve_config_path(dll_dir: Option<&Path>) -> PathBuf {
    resolve_config_path_with_env(
        env::var("CTA_MP_INI").ok().as_deref(),
        env::var("LARP_MP_INI").ok().as_deref(),
        env::var("CTA_MP_DATA_DIR").ok().as_deref(),
        env::var("LARP_DATA_DIR").ok().as_deref(),
        dll_dir,
    )
}

/// Deterministic testable core of [`resolve_config_path`].
pub fn resolve_config_path_with_env(
    cta_mp_ini: Option<&str>,
    larp_mp_ini: Option<&str>,
    cta_mp_data_dir: Option<&str>,
    larp_data_dir: Option<&str>,
    dll_dir: Option<&Path>,
) -> PathBuf {
    if let Some(p) = cta_mp_ini.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    if let Some(p) = larp_mp_ini.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    resolve_data_dir_with_env(cta_mp_data_dir, larp_data_dir, dll_dir).join(CONFIG_FILENAME)
}

/// Resolves the persistent Ed25519 `identity.key` path stored beside `multiplayer.ini`
/// (`CTA_MP_IDENTITY_KEY` -> `LARP_MP_IDENTITY_KEY` -> `<config_dir>/identity.key`).
pub fn resolve_identity_key_path_for(config_path: &Path) -> PathBuf {
    resolve_identity_key_path_with_env(
        env::var("CTA_MP_IDENTITY_KEY").ok().as_deref(),
        env::var("LARP_MP_IDENTITY_KEY").ok().as_deref(),
        config_path,
    )
}

/// Resolves the persistent Ed25519 `identity.key` path from `dll_dir` and environment variables.
pub fn resolve_identity_key_path(dll_dir: Option<&Path>) -> PathBuf {
    let cfg = resolve_config_path(dll_dir);
    resolve_identity_key_path_for(&cfg)
}

/// Deterministic testable core of [`resolve_identity_key_path_for`].
pub fn resolve_identity_key_path_with_env(
    cta_mp_identity_key: Option<&str>,
    larp_mp_identity_key: Option<&str>,
    config_path: &Path,
) -> PathBuf {
    if let Some(p) = cta_mp_identity_key.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    if let Some(p) = larp_mp_identity_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return PathBuf::from(p);
    }
    if !config_path.as_os_str().is_empty() {
        return config_path.with_file_name(IDENTITY_KEY_FILENAME);
    }
    PathBuf::from(IDENTITY_KEY_FILENAME)
}

#[inline]
fn is_truthy(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

#[inline]
fn is_falsy(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}
