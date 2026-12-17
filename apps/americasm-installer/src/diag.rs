//! The developer diagnostics build ("diag build"): installing it from a downloaded kit, going
//! back to the player build, and reporting which one is installed.
//!
//! A diag kit is a folder (the unzipped `americasm-diag-kit-<version>.zip` from the private
//! release) with the same signed release files as a player release (`americasm.asi`,
//! `americasm-signatures.toml`, `americasm_proxy.dll`, each with its `.sig.json`) plus signed
//! developer tools in `tools\`. Its version is `X.Y.Z-diag.N`. Everything is verified against
//! the release key before anything is written, exactly like a player install. The tools go to
//! `%LOCALAPPDATA%\AmericasM\diag\bin\`, a fixed place scripts and AI agents can rely on.
//!
//! While the diagnostics update channel is chosen the updater leaves the diag build alone
//! ([`crate::updater::channel_wants_release`]); `diag off` picks the stable channel again and
//! the next update returns to the player release.

use std::fs;
use std::path::{Path, PathBuf};

use americasm_proto::{AsiReleaseSignature, decode_ed25519_pubkey_hex, verify_asi_file_with_sidecar};

use crate::updater::{
    UpdateChannel, is_diag_version, read_installed_version, read_update_channel,
    save_update_channel,
};
use crate::{
    ASI_FILENAME, ASI_SIDECAR_FILENAME, AppDataLayout, InstallRequest, InstallerError,
    escape_json, install_verified,
};

/// The developer tools a diag kit may carry in `tools\`, each signed (`<name>.sig.json`).
pub const DIAG_TOOL_NAMES: &[&str] = &[
    "am-diag.exe",
    "americasm-diag.exe",
    "americasm-server.exe",
    "americasm-cli.exe",
];

/// Folder under `%LOCALAPPDATA%\AmericasM\` for the diag build's tools and its record.
pub const DIAG_SUBDIR: &str = "diag";
/// Record of the installed diag build, in [`DIAG_SUBDIR`].
pub const DIAG_RECORD_FILENAME: &str = "diag-build.json";

/// `%LOCALAPPDATA%\AmericasM\diag\`.
pub fn diag_dir() -> Option<PathBuf> {
    AppDataLayout::resolve().map(|layout| layout.root.join(DIAG_SUBDIR))
}

/// `%LOCALAPPDATA%\AmericasM\diag\bin\`, where the diag tools are installed.
pub fn diag_tools_dir() -> Option<PathBuf> {
    diag_dir().map(|dir| dir.join("bin"))
}

/// What `diag install` did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiagInstallReport {
    pub previous_version: String,
    pub version: String,
    pub tools_dir: Option<PathBuf>,
    pub tools: Vec<String>,
}

impl DiagInstallReport {
    /// Stable JSON for scripts and agents.
    pub fn to_json(&self) -> String {
        format!(
            "{{\"ok\":true,\"action\":\"install\",\"previous_version\":\"{}\",\"version\":\"{}\",\"tools_dir\":{},\"tools\":[{}],\"channel\":\"diagnostics\"}}",
            escape_json(&self.previous_version),
            escape_json(&self.version),
            json_path(self.tools_dir.as_deref()),
            json_list(&self.tools),
        )
    }
}

/// Which build is installed in a game folder.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiagStatus {
    pub channel: UpdateChannel,
    pub installed_version: String,
    pub diag_installed: bool,
    pub tools_dir: Option<PathBuf>,
    pub tools: Vec<String>,
}

impl DiagStatus {
    /// Stable JSON for scripts and agents.
    pub fn to_json(&self) -> String {
        format!(
            "{{\"ok\":true,\"action\":\"status\",\"channel\":\"{}\",\"installed_version\":\"{}\",\"diag_installed\":{},\"tools_dir\":{},\"tools\":[{}]}}",
            self.channel.as_str(),
            escape_json(&self.installed_version),
            self.diag_installed,
            json_path(self.tools_dir.as_deref()),
            json_list(&self.tools),
        )
    }
}

fn json_path(path: Option<&Path>) -> String {
    path.map_or_else(
        || "null".to_owned(),
        |p| format!("\"{}\"", escape_json(&p.to_string_lossy())),
    )
}

fn json_list(items: &[String]) -> String {
    items
        .iter()
        .map(|s| format!("\"{}\"", escape_json(s)))
        .collect::<Vec<_>>()
        .join(",")
}

/// Reads the version a kit's `americasm.asi.sig.json` claims (not yet verified) and refuses
/// anything that is not a diag build.
pub fn kit_version(kit_dir: &Path) -> Result<String, InstallerError> {
    let sig = AsiReleaseSignature::load_json(&kit_dir.join(ASI_SIDECAR_FILENAME)).map_err(|e| {
        InstallerError::Manifest(format!(
            "'{}' is not a diag kit (no readable {ASI_SIDECAR_FILENAME}): {e}",
            kit_dir.display()
        ))
    })?;
    if !is_diag_version(&sig.version) {
        return Err(InstallerError::Manifest(format!(
            "'{}' holds version {}, which is not a diagnostics build (X.Y.Z-diag.N)",
            kit_dir.display(),
            sig.version
        )));
    }
    Ok(sig.version)
}

/// Verifies and installs the diag build in `kit_dir` into `target_dir`, installs its tools,
/// and switches the update channel to diagnostics.
pub fn install_diag_build(
    target_dir: &Path,
    kit_dir: &Path,
    pubkey_hex: &str,
) -> Result<DiagInstallReport, InstallerError> {
    let version = kit_version(kit_dir)?;
    let pubkey =
        decode_ed25519_pubkey_hex(pubkey_hex.trim()).ok_or(InstallerError::InvalidPublicKeyHex)?;

    // Every tool is verified before anything is written.
    let mut tools = Vec::new();
    for name in DIAG_TOOL_NAMES {
        let path = kit_dir.join("tools").join(name);
        if !path.is_file() {
            continue;
        }
        verify_asi_file_with_sidecar(&path, None, Some(&version), &pubkey).map_err(|e| {
            InstallerError::Manifest(format!("diag tool {name} does not verify: {e}"))
        })?;
        tools.push((*name).to_owned());
    }

    // Empty on a fresh game folder (the AppData record may name an earlier install elsewhere).
    let previous_version = if target_dir.join(crate::MODS_SUBDIR).join(ASI_FILENAME).is_file() {
        read_installed_version(target_dir)
    } else {
        String::new()
    };
    install_verified(&InstallRequest {
        target_dir: target_dir.to_path_buf(),
        asi_path: kit_dir.join(ASI_FILENAME),
        sig_path: kit_dir.join(ASI_SIDECAR_FILENAME),
        expected_pubkey_hex: pubkey_hex.trim().to_owned(),
        expected_version: Some(version.clone()),
    })?;

    let tools_dir = diag_tools_dir();
    if let Some(dir) = &tools_dir {
        if dir.exists() {
            fs::remove_dir_all(dir)?;
        }
        fs::create_dir_all(dir)?;
        for name in &tools {
            let src = kit_dir.join("tools").join(name);
            fs::copy(&src, dir.join(name))?;
            fs::copy(
                AsiReleaseSignature::default_sidecar_path(&src),
                dir.join(format!("{name}.sig.json")),
            )?;
        }
        if let Some(diag) = dir.parent() {
            // The kit's own record (commit, record schema), for agents that check compatibility.
            let kit_record = kit_dir.join(DIAG_RECORD_FILENAME);
            if kit_record.is_file() {
                fs::copy(&kit_record, diag.join("kit-build.json"))?;
            }
            fs::write(
                diag.join(DIAG_RECORD_FILENAME),
                format!(
                    "{{\"version\":\"{}\",\"target\":\"{}\",\"tools\":[{}]}}\n",
                    escape_json(&version),
                    escape_json(&target_dir.to_string_lossy()),
                    json_list(&tools),
                ),
            )?;
        }
    }
    save_update_channel(UpdateChannel::Diagnostics)?;

    Ok(DiagInstallReport {
        previous_version,
        version,
        tools_dir,
        tools,
    })
}

/// Leaves the diagnostics channel: the stable channel is chosen again and the diag tools are
/// removed. The caller then runs the normal signed update, which goes back to the player build.
pub fn leave_diag_channel() -> Result<(), InstallerError> {
    save_update_channel(UpdateChannel::Stable)?;
    if let Some(dir) = diag_dir()
        && dir.exists()
    {
        fs::remove_dir_all(dir)?;
    }
    Ok(())
}

/// Where the diag build's game and server recordings go by default:
/// `%LOCALAPPDATA%\AmericasM\diag\runs\`.
pub fn diag_runs_dir() -> Option<PathBuf> {
    diag_dir().map(|dir| dir.join("runs"))
}

/// With a diag build installed in `target_dir`, points the game's recorder at
/// [`diag_runs_dir`] and tags it `client`, unless the developer set those variables already.
pub fn add_diag_launch_env(
    target_dir: &Path,
    env: &mut std::collections::BTreeMap<String, String>,
) {
    if !is_diag_version(&read_installed_version(target_dir)) {
        return;
    }
    let preset = |env: &std::collections::BTreeMap<String, String>, k: &str| {
        env.contains_key(k) || std::env::var_os(k).is_some()
    };
    if !preset(env, "AMERICASM_DIAG_DIR")
        && let Some(dir) = diag_runs_dir()
        && fs::create_dir_all(&dir).is_ok()
    {
        env.insert("AMERICASM_DIAG_DIR".to_owned(), dir.to_string_lossy().into_owned());
    }
    if !preset(env, "AMERICASM_DIAG_TAG") {
        env.insert("AMERICASM_DIAG_TAG".to_owned(), "client".to_owned());
    }
}

/// The newest run folder in [`diag_runs_dir`] (run ids start with a UTC timestamp, so the
/// newest by modification time is the last run).
pub fn latest_diag_run() -> Option<PathBuf> {
    let dir = diag_runs_dir()?;
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .max_by_key(|(t, _)| *t)
        .map(|(_, p)| p)
}

/// The private GitHub repository the diag kits are released in. Only invited developers can
/// read it; downloads go through their own GitHub CLI login (`gh auth login`), so no token is
/// ever stored by AmericasM.
pub const DIAG_REPO: &str = "Vonsek/AmericasM-Diag";
/// File name pattern of the kit attached to each diag release.
pub const DIAG_KIT_PATTERN: &str = "americasm-diag-kit-*.zip";

fn gh() -> std::process::Command {
    let mut cmd = std::process::Command::new("gh");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

/// The newest diag release's version (`3.5.1-diag.4`), read with the developer's `gh` login.
pub fn latest_diag_release_version() -> Result<String, InstallerError> {
    let out = gh()
        .args(["release", "view", "--repo", DIAG_REPO, "--json", "tagName", "--jq", ".tagName"])
        .output()
        .map_err(|e| {
            InstallerError::Manifest(format!(
                "GitHub CLI (gh) is needed for diag updates; install it and run `gh auth login` ({e})"
            ))
        })?;
    if !out.status.success() {
        return Err(InstallerError::Manifest(format!(
            "could not read the newest diag release from {DIAG_REPO} (are you invited and signed in with `gh auth login`?): {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let tag = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let version = tag.strip_prefix('v').unwrap_or(&tag).to_owned();
    if !is_diag_version(&version) {
        return Err(InstallerError::Manifest(format!(
            "the newest release in {DIAG_REPO} ({tag}) is not a diag build"
        )));
    }
    Ok(version)
}

/// Downloads and unzips the newest diag kit into a fresh folder under `work_dir` and returns
/// the kit folder. Nothing is trusted yet: [`install_diag_build`] verifies every file.
pub fn download_latest_diag_kit(work_dir: &Path) -> Result<PathBuf, InstallerError> {
    if work_dir.exists() {
        fs::remove_dir_all(work_dir)?;
    }
    fs::create_dir_all(work_dir)?;
    let work = work_dir.to_string_lossy().into_owned();
    let out = gh()
        .args([
            "release", "download", "--repo", DIAG_REPO, "--pattern", DIAG_KIT_PATTERN, "--dir",
            &work, "--clobber",
        ])
        .output()
        .map_err(|e| InstallerError::Manifest(format!("could not run gh: {e}")))?;
    if !out.status.success() {
        return Err(InstallerError::Manifest(format!(
            "downloading the diag kit failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let zip = fs::read_dir(work_dir)?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("zip")))
        .ok_or_else(|| InstallerError::Manifest("the diag release has no kit zip".to_owned()))?;
    let kit = work_dir.join("kit");
    fs::create_dir_all(&kit)?;
    // Windows 10 and later ship bsdtar, which unpacks zip files.
    let status = std::process::Command::new("tar")
        .arg("-xf")
        .arg(&zip)
        .arg("-C")
        .arg(&kit)
        .status()
        .map_err(|e| InstallerError::Manifest(format!("could not run tar to unzip the kit: {e}")))?;
    if !status.success() {
        return Err(InstallerError::Manifest("unzipping the diag kit failed".to_owned()));
    }
    Ok(kit)
}

/// What `diag update` found or did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DiagUpdate {
    AlreadyCurrent(String),
    Installed(DiagInstallReport),
}

/// Installs the newest diag kit from [`DIAG_REPO`] when it is newer than the installed build
/// (or when no diag build is installed, or `force`).
pub fn update_diag_build(
    target_dir: &Path,
    pubkey_hex: &str,
    force: bool,
) -> Result<DiagUpdate, InstallerError> {
    let latest = latest_diag_release_version()?;
    let installed = read_installed_version(target_dir);
    let module_present = target_dir.join(crate::MODS_SUBDIR).join(ASI_FILENAME).is_file();
    if !force
        && module_present
        && is_diag_version(&installed)
        && crate::compare_semver(&latest, &installed) != std::cmp::Ordering::Greater
    {
        return Ok(DiagUpdate::AlreadyCurrent(installed));
    }
    let work = diag_dir()
        .ok_or_else(|| InstallerError::Manifest("no AppData folder for the diag download".to_owned()))?
        .join("download");
    let kit = download_latest_diag_kit(&work)?;
    let report = install_diag_build(target_dir, &kit, pubkey_hex);
    let _ = fs::remove_dir_all(&work);
    report.map(DiagUpdate::Installed)
}

/// The newest run's HTML report, made with `am-diag report` when it is not there yet. Falls
/// back to the run folder itself when the tool is missing or fails.
pub fn latest_report_path() -> Option<PathBuf> {
    let run = latest_diag_run()?;
    let html = run.join("report.html");
    if !html.is_file()
        && let Some(tool) = diag_tools_dir().map(|d| d.join("am-diag.exe"))
        && tool.is_file()
    {
        let mut cmd = std::process::Command::new(&tool);
        cmd.arg("report").arg(&run);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let _ = cmd.status();
    }
    Some(if html.is_file() { html } else { run })
}

/// Which build is installed in `target_dir`, and which diag tools are present.
pub fn diag_status(target_dir: &Path) -> DiagStatus {
    let installed_version = read_installed_version(target_dir);
    let tools_dir = diag_tools_dir();
    let tools = tools_dir
        .as_deref()
        .map(|dir| {
            DIAG_TOOL_NAMES
                .iter()
                .filter(|name| dir.join(name).is_file())
                .map(|name| (*name).to_owned())
                .collect()
        })
        .unwrap_or_default();
    DiagStatus {
        channel: read_update_channel(),
        diag_installed: is_diag_version(&installed_version),
        installed_version,
        tools_dir,
        tools,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_json_is_stable() {
        let st = DiagStatus {
            channel: UpdateChannel::Diagnostics,
            installed_version: "3.5.1-diag.2".to_owned(),
            diag_installed: true,
            tools_dir: Some(PathBuf::from(r"C:\x\diag\bin")),
            tools: vec!["am-diag.exe".to_owned()],
        };
        assert_eq!(
            st.to_json(),
            r#"{"ok":true,"action":"status","channel":"diagnostics","installed_version":"3.5.1-diag.2","diag_installed":true,"tools_dir":"C:\\x\\diag\\bin","tools":["am-diag.exe"]}"#
        );
    }

    #[test]
    fn a_player_release_is_not_a_diag_kit() {
        let dir = std::env::temp_dir().join(format!("am-diag-kit-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(ASI_SIDECAR_FILENAME),
            r#"{"version":"3.5.0","filename":"americasm.asi","blake3_hex":"00","signer_pubkey_hex":"00","signature_hex":"00"}"#,
        )
        .unwrap();
        let err = kit_version(&dir).unwrap_err().to_string();
        let _ = fs::remove_dir_all(&dir);
        assert!(
            err.contains("not a diagnostics build") || err.contains("not a diag kit"),
            "{err}"
        );
    }
}
