//! Strict singleplayer isolation gate for `americasm.asi`.
//!
//! Guarantees ZERO hooks, ZERO sockets, and ZERO file writes in singleplayer across
//! EVERY host runtime unless explicitly opted in via `AMERICASM_MP=1`, `CTA_MP=1`,
//! `LARP_MP=1`, or an `americasm-mp.enabled` / `cta-mp.enabled` marker file placed
//! beside `americasm.asi`.

use std::env;
use std::path::{Path, PathBuf};

/// Marker file placed beside `americasm.asi` to opt into multiplayer without env scripts.
pub const MARKER_FILENAME: &str = "americasm-mp.enabled";

/// Legacy marker file fallback supported for existing deployments.
pub const LEGACY_MARKER_FILENAME: &str = "cta-mp.enabled";

/// Multiplayer INI configuration file stored inside the isolated MP data directory.
pub const CONFIG_FILENAME: &str = "multiplayer.ini";

/// Persistent Ed25519 player identity key file stored beside `multiplayer.ini` / `data-mp`.
pub const IDENTITY_KEY_FILENAME: &str = "identity.key";

/// Optional title-profile subdirectory inside `data-mp` when configured by the host.
pub const DEFAULT_TITLE_ID_DIR: &str = "default";

/// Returns `true` ONLY when multiplayer is explicitly enabled via `AMERICASM_MP=1`,
/// `CTA_MP=1`, `LARP_MP=1`, or an `americasm-mp.enabled` / `cta-mp.enabled` marker file
/// beside `americasm.asi`.
pub fn is_mp_enabled(dll_dir: Option<&Path>) -> bool {
    let primary = env::var("AMERICASM_MP")
        .ok()
        .or_else(|| env::var("CTA_MP").ok());
    is_mp_enabled_with_env(
        primary.as_deref(),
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
    // An explicit AMERICASM_MP / CTA_MP value decides on its own, so `AMERICASM_MP=0` cannot be
    // overridden by a stray `LARP_MP=1` (the launcher sets AMERICASM_MP=1 next to LARP_MP=0).
    for val in [cta_mp_env, larp_mp_env].into_iter().flatten() {
        if is_truthy(val) {
            return true;
        }
        if is_falsy(val) {
            return false;
        }
    }
    dll_dir.is_some_and(|dir| {
        dir.join(MARKER_FILENAME).is_file() || dir.join(LEGACY_MARKER_FILENAME).is_file()
    })
}

/// Resolves an isolated MP data directory (`identity.key`, `multiplayer.ini`, `kvp\`, caches),
/// strictly separated from singleplayer `data\`.
///
/// Precedence:
/// 1. `AMERICASM_DATA_DIR` / `CTA_MP_DATA_DIR`
/// 2. `LARP_DATA_DIR`
/// 3. `%AMERICASM_APPDATA_DIR%\data-mp` or `%LOCALAPPDATA%\AmericasM\data-mp` (unless `AMERICASM_PORTABLE=1`)
/// 4. `<dll_parent>\data-mp` (or `<dll_dir>\data-mp`), else `<dll_dir>\americasm-data`.
pub fn resolve_data_dir(dll_dir: Option<&Path>) -> PathBuf {
    let primary = env::var("AMERICASM_DATA_DIR")
        .ok()
        .or_else(|| env::var("CTA_MP_DATA_DIR").ok());
    resolve_data_dir_with_appdata_env(
        primary.as_deref(),
        // The host's own data-dir variable: `LARP_DATA_DIR` (larp, VODKA) or `VICTORY_DATA_DIR`
        // (OceanDrive), so the mod follows whichever host it is loaded into.
        env::var("LARP_DATA_DIR")
            .ok()
            .or_else(|| env::var("VICTORY_DATA_DIR").ok())
            .as_deref(),
        env::var("AMERICASM_APPDATA_DIR").ok().as_deref(),
        env::var("LOCALAPPDATA").ok().as_deref(),
        env::var("AMERICASM_PORTABLE").ok().as_deref(),
        dll_dir,
    )
}

/// Deterministic testable core of [`resolve_data_dir`] supporting `%LOCALAPPDATA%\AmericasM\data-mp`
/// and `AMERICASM_APPDATA_DIR` / `AMERICASM_PORTABLE`.
pub fn resolve_data_dir_with_appdata_env(
    cta_mp_data_dir: Option<&str>,
    larp_data_dir: Option<&str>,
    appdata_dir_override: Option<&str>,
    local_appdata: Option<&str>,
    portable_env: Option<&str>,
    dll_dir: Option<&Path>,
) -> PathBuf {
    if let Some(p) = cta_mp_data_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    if let Some(p) = larp_data_dir.map(str::trim).filter(|s| !s.is_empty()) {
        let base = PathBuf::from(p);
        let title_dir = base.join(DEFAULT_TITLE_ID_DIR);
        if title_dir.is_dir() {
            return title_dir;
        }
        return base;
    }
    if !portable_env.is_some_and(is_truthy) {
        if let Some(root) = appdata_dir_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return PathBuf::from(root).join("data-mp");
        }
        if let Some(lad) = local_appdata.map(str::trim).filter(|s| !s.is_empty()) {
            return PathBuf::from(lad).join("AmericasM").join("data-mp");
        }
    }
    resolve_data_dir_from_dll_dir(dll_dir)
}

/// Deterministic testable core of [`resolve_data_dir`] (legacy 3-argument signature, portable fallback).
pub fn resolve_data_dir_with_env(
    cta_mp_data_dir: Option<&str>,
    larp_data_dir: Option<&str>,
    dll_dir: Option<&Path>,
) -> PathBuf {
    if let Some(p) = cta_mp_data_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    if let Some(p) = larp_data_dir.map(str::trim).filter(|s| !s.is_empty()) {
        let base = PathBuf::from(p);
        let title_dir = base.join(DEFAULT_TITLE_ID_DIR);
        if title_dir.is_dir() {
            return title_dir;
        }
        return base;
    }
    resolve_data_dir_from_dll_dir(dll_dir)
}

fn resolve_data_dir_from_dll_dir(dll_dir: Option<&Path>) -> PathBuf {
    if let Some(dir) = dll_dir {
        let direct_data_mp = dir.join("data-mp");
        if direct_data_mp.is_dir() {
            let title_dir = direct_data_mp.join(DEFAULT_TITLE_ID_DIR);
            if title_dir.is_dir() {
                return title_dir;
            }
            return direct_data_mp;
        }
        let is_mods_subdir = dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("mods") || n.eq_ignore_ascii_case("plugins"));
        if is_mods_subdir
            && let Some(parent) = dir.parent()
            && !parent.as_os_str().is_empty()
        {
            let parent_data_mp = parent.join("data-mp");
            let title_dir = parent_data_mp.join(DEFAULT_TITLE_ID_DIR);
            if title_dir.is_dir() {
                return title_dir;
            }
            return parent_data_mp;
        }
        return dir.join("americasm-data");
    }
    PathBuf::from("americasm-data")
}

/// Resolves `multiplayer.ini` path: `AMERICASM_MP_INI` -> `CTA_MP_INI` -> `LARP_MP_INI` -> `<data_dir>/multiplayer.ini`.
pub fn resolve_config_path(dll_dir: Option<&Path>) -> PathBuf {
    let ini = env::var("AMERICASM_MP_INI")
        .ok()
        .or_else(|| env::var("CTA_MP_INI").ok());
    if let Some(p) = ini.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    if let Some(p) = env::var("LARP_MP_INI")
        .ok()
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return PathBuf::from(p);
    }
    resolve_data_dir(dll_dir).join(CONFIG_FILENAME)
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
/// Never created or accessed while dormant in singleplayer!
pub fn resolve_identity_key_path_for(config_path: &Path) -> PathBuf {
    let primary = env::var("AMERICASM_IDENTITY_KEY")
        .ok()
        .or_else(|| env::var("CTA_MP_IDENTITY_KEY").ok());
    resolve_identity_key_path_with_env(
        primary.as_deref(),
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
