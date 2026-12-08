//! Isolated multiplayer freeroam save bootstrap for `americasm.asi`.
//!
//! Ensures every player — including brand-new players with no Singleplayer save or only a
//! Prologue save — boots straight into open-world freeroam inside isolated `data-mp/` without
//! ever touching Singleplayer `data/` or deadlocking on Prologue boot scripts.

use std::fs;
use std::io;
use std::path::{Component, Path};

/// Title save subdirectory under `LARP_DATA_DIR` (`7952987A\saves`).
pub const TITLE_SAVES_REL: &str = "7952987A/saves";
/// XUser container path matching the host runtime's fixed local player profile (`0x0009000000000001`).
pub const SAVE_CONTAINER_REL: &str =
    "7952987A/saves/0009000000000001/00000000-0000-0000-0000-00007952987a";
/// Idempotent marker file written inside `<data-mp>/7952987A/saves/` once freeroam seeding succeeds.
pub const FREEROAM_SEED_MARKER: &str = ".americasm-freeroam-seed-v1";

const EMBEDDED_FREEROAM_SAVE: &[(&str, &[u8])] = &[
    (
        "Player~333dc56ddffd8ea0/v91/0",
        include_bytes!("../../../assets/freeroam-save/Player~333dc56ddffd8ea0/v91/0"),
    ),
    (
        "Player~333dc56ddffd8ea0/v91/1",
        include_bytes!("../../../assets/freeroam-save/Player~333dc56ddffd8ea0/v91/1"),
    ),
    (
        "Player~333dc56ddffd8ea0/v91/manifest",
        include_bytes!("../../../assets/freeroam-save/Player~333dc56ddffd8ea0/v91/manifest"),
    ),
    (
        "SARC0015~f3ad35e1a05a7da0/v447/0",
        include_bytes!("../../../assets/freeroam-save/SARC0015~f3ad35e1a05a7da0/v447/0"),
    ),
    (
        "SARC0015~f3ad35e1a05a7da0/v447/1",
        include_bytes!("../../../assets/freeroam-save/SARC0015~f3ad35e1a05a7da0/v447/1"),
    ),
    (
        "SARC0015~f3ad35e1a05a7da0/v447/manifest",
        include_bytes!("../../../assets/freeroam-save/SARC0015~f3ad35e1a05a7da0/v447/manifest"),
    ),
    (
        "SettingsProfileSettings~0b4e25fca06268d0/v12/0",
        include_bytes!(
            "../../../assets/freeroam-save/SettingsProfileSettings~0b4e25fca06268d0/v12/0"
        ),
    ),
    (
        "SettingsProfileSettings~0b4e25fca06268d0/v12/1",
        include_bytes!(
            "../../../assets/freeroam-save/SettingsProfileSettings~0b4e25fca06268d0/v12/1"
        ),
    ),
    (
        "SettingsProfileSettings~0b4e25fca06268d0/v12/manifest",
        include_bytes!(
            "../../../assets/freeroam-save/SettingsProfileSettings~0b4e25fca06268d0/v12/manifest"
        ),
    ),
];

/// Returns `true` if `data_dir` is strictly isolated from Singleplayer `data/`.
pub fn is_safe_mp_data_dir(data_dir: &Path) -> bool {
    if data_dir.as_os_str().is_empty() {
        return false;
    }
    if data_dir
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return false;
    }
    let Some(leaf) = data_dir.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    !leaf.eq_ignore_ascii_case("data")
}

/// Seeds the verified open-world freeroam bootstrap save into `<data_mp_dir>/7952987A/saves/`
/// once (guarded by [`FREEROAM_SEED_MARKER`]).
///
/// - Returns `Ok(false)` immediately if already seeded OR if `data_mp_dir` points to Singleplayer
///   `data/` (100% SP safe!).
/// - Replaces any stale/Prologue-only slots inside isolated `data-mp` so upgrading players do
///   not need to manually delete folders.
pub fn ensure_mp_freeroam_save_seeded(data_mp_dir: &Path) -> io::Result<bool> {
    if !is_safe_mp_data_dir(data_mp_dir) {
        return Ok(false);
    }
    let saves_dir = data_mp_dir.join(TITLE_SAVES_REL);
    let marker_path = saves_dir.join(FREEROAM_SEED_MARKER);
    if marker_path.is_file() {
        return Ok(false);
    }

    let container_dir = data_mp_dir.join(SAVE_CONTAINER_REL);
    // Clear stale/Prologue slots inside isolated `data-mp` only (never touches SP `data/`).
    if container_dir.is_dir() {
        for entry in fs::read_dir(&container_dir)? {
            let entry = entry?;
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with("SARC")
                || name.starts_with("Player~")
                || name.starts_with("SettingsProfileSettings~")
            {
                if path.is_dir() {
                    let _ = fs::remove_dir_all(&path);
                } else {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }

    for (rel, bytes) in EMBEDDED_FREEROAM_SAVE {
        let dest = container_dir.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&dest, bytes)?;
    }

    fs::create_dir_all(&saves_dir)?;
    fs::write(&marker_path, b"freeroam-seed=v1\n")?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_singleplayer_data_dir() {
        let tmp = std::env::temp_dir().join(format!("am_seed_sp_{}", std::process::id()));
        let sp_dir = tmp.join("data");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&sp_dir).unwrap();

        assert!(!is_safe_mp_data_dir(&sp_dir));
        assert!(!ensure_mp_freeroam_save_seeded(&sp_dir).unwrap());
        assert!(!sp_dir.join(TITLE_SAVES_REL).exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn seeds_isolated_data_mp_replaces_stale_prologue_and_is_idempotent() {
        let tmp = std::env::temp_dir().join(format!("am_seed_mp_{}", std::process::id()));
        let mp_dir = tmp.join("data-mp");
        let _ = fs::remove_dir_all(&tmp);
        let stale_prologue = mp_dir.join(SAVE_CONTAINER_REL).join("SARC0015~f3ad35e1a05a7da0/v1");
        fs::create_dir_all(&stale_prologue).unwrap();
        fs::write(stale_prologue.join("0"), b"stale-prologue").unwrap();

        assert!(ensure_mp_freeroam_save_seeded(&mp_dir).unwrap());
        assert!(!stale_prologue.exists(), "stale Prologue v1 slot must be replaced");
        assert!(mp_dir.join(SAVE_CONTAINER_REL).join("SARC0015~f3ad35e1a05a7da0/v447/0").is_file());
        assert!(mp_dir.join(TITLE_SAVES_REL).join(FREEROAM_SEED_MARKER).is_file());

        // Second call is strictly idempotent (zero rewrites).
        assert!(!ensure_mp_freeroam_save_seeded(&mp_dir).unwrap());

        let _ = fs::remove_dir_all(&tmp);
    }
}
