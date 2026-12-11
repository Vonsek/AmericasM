//! Keeps multiplayer's copy of the game's own picture settings (`storage\settings\settings.xml`:
//! brightness, resolution, quality options) in step with singleplayer's, so the same game looks
//! the same in both modes.
//!
//! Multiplayer runs with its own data folder (`data-mp\`), so the game keeps two settings files.
//! They drift: a brightness change made once in multiplayer (gamma 15 against singleplayer's 0 on
//! the reference machine) stays there for good and makes multiplayer look washed out.
//!
//! Rules, applied once at start, before the game reads its storage:
//! - Singleplayer's file is only ever read, never written.
//! - When singleplayer's file changed since the last mirror (or was never mirrored), multiplayer
//!   gets a copy of it. Multiplayer's previous file is kept beside it as `settings.xml.mp-own`.
//! - Between singleplayer changes, a change made in multiplayer stays.
//! - When singleplayer has no file (the game starts it from its defaults), multiplayer's file is
//!   set aside once, so both start from the same defaults.
//! - `AMERICASM_KEEP_MP_SETTINGS=1` leaves multiplayer's file alone.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The title's storage folder name inside a host data folder.
pub const TITLE_DIR: &str = "7952987A";
/// Opt-out switch: multiplayer keeps its own settings file.
pub const KEEP_ENV: &str = "AMERICASM_KEEP_MP_SETTINGS";
/// Where the last mirrored singleplayer file is remembered (a BLAKE3 hash, or `none`).
pub const MARKER_FILE: &str = "americasm-sp-mirror.txt";
/// Multiplayer's own file, kept when it is replaced.
pub const BACKUP_FILE: &str = "settings.xml.mp-own";
const SETTINGS_FILE: &str = "settings.xml";
/// The game's settings file is a few KB; anything larger is not one.
const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;

/// What [`plan`] decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirrorAction {
    /// Nothing to do.
    Keep,
    /// Copy singleplayer's file over multiplayer's.
    CopySp,
    /// Set multiplayer's file aside so the game starts from its defaults, as singleplayer does.
    SetAsideMp,
}

/// The state seen on disk.
#[derive(Clone, Debug, Default)]
pub struct MirrorInputs<'a> {
    pub sp: Option<&'a [u8]>,
    pub mp: Option<&'a [u8]>,
    /// Content of [`MARKER_FILE`], if any.
    pub marker: Option<&'a str>,
    pub keep_mp: bool,
}

/// Marker text for a singleplayer file (or its absence).
pub fn marker_for(sp: Option<&[u8]>) -> String {
    match sp {
        Some(bytes) => format!("sp_blake3={}", blake3::hash(bytes).to_hex()),
        None => "sp=none".to_owned(),
    }
}

/// Decides what to do. Pure, so every rule above is unit-tested.
pub fn plan(inputs: &MirrorInputs<'_>) -> MirrorAction {
    if inputs.keep_mp {
        return MirrorAction::Keep;
    }
    let want_marker = marker_for(inputs.sp);
    let already = inputs.marker.map(str::trim) == Some(want_marker.as_str());
    match (inputs.sp, inputs.mp) {
        (Some(sp), mp) => {
            if mp == Some(sp) || already {
                MirrorAction::Keep
            } else {
                MirrorAction::CopySp
            }
        }
        (None, Some(_)) if !already => MirrorAction::SetAsideMp,
        (None, _) => MirrorAction::Keep,
    }
}

/// `<data>\7952987A\storage\settings`.
pub fn settings_dir(host_data_dir: &Path) -> PathBuf {
    host_data_dir
        .join(TITLE_DIR)
        .join("storage")
        .join("settings")
}

fn read_small(path: &Path) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SETTINGS_BYTES {
        return None;
    }
    fs::read(path).ok()
}

/// Applies the rules to `<sp_data>` (read only) and `<mp_data>`. Returns what was done.
pub fn mirror(sp_data: &Path, mp_data: &Path, keep_mp: bool) -> io::Result<MirrorAction> {
    let mp_dir = settings_dir(mp_data);
    // Every write goes through the singleplayer write guard, and singleplayer's folder is
    // never the target even if the two paths name the same place.
    let mp_file = crate::sp_isolation::guard_mp_write_path_io(&mp_dir.join(SETTINGS_FILE))?;
    let sp_file = settings_dir(sp_data).join(SETTINGS_FILE);
    if same_place(&sp_file, &mp_file) {
        return Ok(MirrorAction::Keep);
    }
    let marker_path = crate::sp_isolation::guard_mp_write_path_io(&mp_dir.join(MARKER_FILE))?;
    let backup_path = crate::sp_isolation::guard_mp_write_path_io(&mp_dir.join(BACKUP_FILE))?;

    let sp = read_small(&sp_file);
    let mp = read_small(&mp_file);
    let marker = fs::read_to_string(&marker_path).ok();
    let action = plan(&MirrorInputs {
        sp: sp.as_deref(),
        mp: mp.as_deref(),
        marker: marker.as_deref(),
        keep_mp,
    });
    match action {
        MirrorAction::Keep => {}
        MirrorAction::CopySp => {
            let Some(ref sp_bytes) = sp else {
                return Ok(MirrorAction::Keep);
            };
            fs::create_dir_all(&mp_dir)?;
            if mp.is_some() && !backup_path.exists() {
                fs::copy(&mp_file, &backup_path)?;
            }
            // Write beside, then swap, so a crash never leaves a half file for the game.
            let tmp = crate::sp_isolation::guard_mp_write_path_io(
                &mp_dir.join("settings.xml.americasm-tmp"),
            )?;
            fs::write(&tmp, sp_bytes)?;
            fs::rename(&tmp, &mp_file)?;
        }
        MirrorAction::SetAsideMp => {
            if backup_path.exists() {
                fs::remove_file(&mp_file)?;
            } else {
                fs::rename(&mp_file, &backup_path)?;
            }
        }
    }
    if action != MirrorAction::Keep || marker.is_none() {
        fs::create_dir_all(&mp_dir)?;
        fs::write(&marker_path, marker_for(sp.as_deref()))?;
    }
    Ok(action)
}

fn same_place(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// The host's data folder for this run (`LARP_DATA_DIR`, or `VICTORY_DATA_DIR` for that host).
pub fn host_data_dir_from_env() -> Option<PathBuf> {
    ["LARP_DATA_DIR", "VICTORY_DATA_DIR"]
        .iter()
        .filter_map(std::env::var_os)
        .find(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Singleplayer's data folder: `data\` beside the `mods\` folder the mod was loaded from.
pub fn sp_data_dir_for(dll_dir: &Path) -> Option<PathBuf> {
    dll_dir.parent().map(|root| root.join("data"))
}

/// Runs the mirror for this process, logging what happened. Never fails the start.
pub fn mirror_for_this_run(dll_dir: Option<&Path>) {
    let (Some(dll_dir), Some(mp_data)) = (dll_dir, host_data_dir_from_env()) else {
        return;
    };
    let Some(sp_data) = sp_data_dir_for(dll_dir) else {
        return;
    };
    let keep = std::env::var(KEEP_ENV).is_ok_and(|v| v.trim() == "1");
    match mirror(&sp_data, &mp_data, keep) {
        Ok(MirrorAction::Keep) => {}
        Ok(action) => crate::diag_log::log(
            "settings_mirror",
            &format!(
                "action={action:?} sp={} mp={}",
                settings_dir(&sp_data).display(),
                settings_dir(&mp_data).display()
            ),
        ),
        Err(err) => crate::diag_log::log("settings_mirror", &format!("failed={err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SP: &[u8] = b"<gamma value=\"0\" />";
    const MP: &[u8] = b"<gamma value=\"15\" />";

    fn inputs<'a>(
        sp: Option<&'a [u8]>,
        mp: Option<&'a [u8]>,
        marker: Option<&'a str>,
    ) -> MirrorInputs<'a> {
        MirrorInputs {
            sp,
            mp,
            marker,
            keep_mp: false,
        }
    }

    #[test]
    fn plan_follows_singleplayer_changes_and_keeps_later_multiplayer_ones() {
        // Never mirrored and different: take singleplayer's.
        assert_eq!(
            plan(&inputs(Some(SP), Some(MP), None)),
            MirrorAction::CopySp
        );
        assert_eq!(plan(&inputs(Some(SP), None, None)), MirrorAction::CopySp);
        // Identical: nothing to do.
        assert_eq!(plan(&inputs(Some(SP), Some(SP), None)), MirrorAction::Keep);
        // Already mirrored this singleplayer file, then changed in multiplayer: keep it.
        let m = marker_for(Some(SP));
        assert_eq!(
            plan(&inputs(Some(SP), Some(MP), Some(&m))),
            MirrorAction::Keep
        );
        // Singleplayer changed since: follow it again.
        let old = marker_for(Some(b"older"));
        assert_eq!(
            plan(&inputs(Some(SP), Some(MP), Some(&old))),
            MirrorAction::CopySp
        );
        // Singleplayer has no file: set multiplayer's aside once, then leave it.
        assert_eq!(
            plan(&inputs(None, Some(MP), None)),
            MirrorAction::SetAsideMp
        );
        let none = marker_for(None);
        assert_eq!(
            plan(&inputs(None, Some(MP), Some(&none))),
            MirrorAction::Keep
        );
        assert_eq!(plan(&inputs(None, None, None)), MirrorAction::Keep);
        // Opt-out wins.
        let mut keep = inputs(Some(SP), Some(MP), None);
        keep.keep_mp = true;
        assert_eq!(plan(&keep), MirrorAction::Keep);
    }

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "americasm-settings-mirror-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        root
    }

    #[test]
    fn mirror_copies_sp_without_touching_it_and_keeps_mp_backup() {
        let root = temp_root("copy");
        let sp_data = root.join("data");
        let mp_data = root.join("data-mp");
        fs::create_dir_all(settings_dir(&sp_data)).unwrap();
        fs::create_dir_all(settings_dir(&mp_data)).unwrap();
        let sp_file = settings_dir(&sp_data).join("settings.xml");
        let mp_file = settings_dir(&mp_data).join("settings.xml");
        fs::write(&sp_file, SP).unwrap();
        fs::write(&mp_file, MP).unwrap();
        let sp_before = fs::metadata(&sp_file).unwrap().modified().unwrap();

        assert_eq!(
            mirror(&sp_data, &mp_data, false).unwrap(),
            MirrorAction::CopySp
        );
        assert_eq!(fs::read(&mp_file).unwrap(), SP);
        assert_eq!(
            fs::read(settings_dir(&mp_data).join(BACKUP_FILE)).unwrap(),
            MP
        );
        assert_eq!(fs::read(&sp_file).unwrap(), SP, "singleplayer untouched");
        assert_eq!(
            fs::metadata(&sp_file).unwrap().modified().unwrap(),
            sp_before
        );
        assert!(!settings_dir(&sp_data).join(MARKER_FILE).exists());

        // A later multiplayer change survives the next start.
        fs::write(&mp_file, b"<gamma value=\"5\" />").unwrap();
        assert_eq!(
            mirror(&sp_data, &mp_data, false).unwrap(),
            MirrorAction::Keep
        );
        assert_eq!(fs::read(&mp_file).unwrap(), b"<gamma value=\"5\" />");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mirror_sets_mp_aside_once_when_sp_has_none() {
        let root = temp_root("aside");
        let sp_data = root.join("data");
        let mp_data = root.join("data-mp");
        fs::create_dir_all(settings_dir(&mp_data)).unwrap();
        let mp_file = settings_dir(&mp_data).join("settings.xml");
        fs::write(&mp_file, MP).unwrap();

        assert_eq!(
            mirror(&sp_data, &mp_data, false).unwrap(),
            MirrorAction::SetAsideMp
        );
        assert!(!mp_file.exists());
        assert_eq!(
            fs::read(settings_dir(&mp_data).join(BACKUP_FILE)).unwrap(),
            MP
        );
        assert!(
            !sp_data.exists(),
            "nothing created on the singleplayer side"
        );
        // The game writes a new file in multiplayer later: it stays.
        fs::write(&mp_file, b"new").unwrap();
        assert_eq!(
            mirror(&sp_data, &mp_data, false).unwrap(),
            MirrorAction::Keep
        );
        assert!(mp_file.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sp_data_dir_is_beside_mods() {
        assert_eq!(
            sp_data_dir_for(Path::new(r"K:\Larp Game\mods")),
            Some(PathBuf::from(r"K:\Larp Game\data"))
        );
    }
}
