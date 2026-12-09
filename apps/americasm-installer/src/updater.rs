//! Mandatory Ed25519 + BLAKE3 signed GitHub Releases auto-updater (`americasm-installer`).
//!
//! Security guarantees:
//! - Zero `unsafe` code (`#![deny(unsafe_code)]` inherited from crate root).
//! - Queries `https://api.github.com/repos/Vonsek/AmericasM/releases/latest` over strict TLS
//!   (`WINHTTP_FLAG_SECURE`, `2 MiB` cap, `User-Agent: AmericasM-Updater`).
//! - Enforces strict HTTPS download host allowlist (`github.com`, `objects.githubusercontent.com`,
//!   `release-assets.githubusercontent.com`) on every initial URL and redirect hop.
//! - Downloads into an isolated staging temp dir and verifies **Ed25519 signature + BLAKE3 hash**
//!   on EVERY artifact BEFORE modifying any installed file.
//! - Atomically swaps verified binaries (with Windows `.old` rename-swap fallback for running
//!   executables, cleaning stale `.old` files on next launch) and rolls back cleanly on any I/O
//!   failure.
//! - NEVER reads or writes `<target>/data/` (singleplayer save directory).

use std::cmp::Ordering;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use americasm_proto::{AsiReleaseSignature, decode_ed25519_pubkey_hex, verify_asi_bytes};

use crate::winhttp::{
    GITHUB_API_ALLOWED_HOSTS, GITHUB_ASSET_ALLOWED_HOSTS, https_get_bytes,
    validate_allowed_https_url,
};
use crate::{
    ASI_FILENAME, ASI_SIDECAR_FILENAME, DATA_MP_SUBDIR, ENABLED_MARKER_FILENAME,
    INSTALL_RECEIPT_FILENAME, InstallerError, MAX_ASI_BYTES, MODS_SUBDIR, atomic_write,
    compare_semver, ensure_outside_sp_data, escape_json, inspect_install,
    is_symlink_or_reparse_point, validate_target_dir,
};

/// Canonical GitHub Releases API endpoint for latest AmericasM client release.
pub const DEFAULT_GITHUB_RELEASES_URL: &str =
    "https://api.github.com/repos/Vonsek/AmericasM/releases/latest";

/// Installed client version marker written in `<target>/americasm_version.txt`.
pub const VERSION_FILENAME: &str = "americasm_version.txt";
/// Optional runtime AOB signatures catalog installed alongside the client.
pub const SIGNATURES_TOML_FILENAME: &str = "americasm-signatures.toml";
/// Detached signature sidecar for `americasm-signatures.toml`.
pub const SIGNATURES_TOML_SIG_FILENAME: &str = "americasm-signatures.toml.sig.json";
/// Optional self-updating installer binary filename.
pub const SETUP_EXE_FILENAME: &str = "AmericasM-Setup.exe";
/// Detached signature sidecar for `AmericasM-Setup.exe`.
pub const SETUP_EXE_SIG_FILENAME: &str = "AmericasM-Setup.exe.sig.json";

/// Maximum GitHub Releases JSON response accepted (`2 MiB`).
pub const MAX_GITHUB_RELEASE_JSON_BYTES: usize = 2 * 1024 * 1024;
/// Maximum detached signature JSON file size (`64 KiB`).
pub const MAX_SIG_FILE_BYTES: usize = 64 * 1024;
/// Maximum `americasm-signatures.toml` size (`256 KiB`).
pub const MAX_SIGNATURES_TOML_BYTES: usize = 256 * 1024;
/// Maximum `americasm_version.txt` size (`128` bytes).
pub const MAX_VERSION_FILE_BYTES: usize = 128;

static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

/// One downloadable release asset parsed from GitHub Releases JSON.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitHubReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
}

/// Latest GitHub release metadata (`tag_name` + release assets).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitHubRelease {
    pub tag_name: String,
    pub version: String,
    pub assets: Vec<GitHubReleaseAsset>,
}

/// Result of checking GitHub Releases against the locally installed version.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitHubUpdateCheck {
    pub current_version: String,
    pub latest_version: String,
    pub tag_name: String,
    pub update_available: bool,
    pub release: GitHubRelease,
}

/// Verified artifact bundle staged in memory / temp dir prior to atomic install swap.
#[derive(Clone, Debug)]
pub struct StagedUpdatePayload {
    pub version: String,
    pub asi_asset_name: String,
    pub asi_bytes: Vec<u8>,
    pub asi_sig_json: String,
    pub signatures_toml: Option<(Vec<u8>, String)>,
    pub setup_exe: Option<(Vec<u8>, String)>,
}

/// Summary of an applied signed auto-update.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpdateApplyReport {
    pub previous_version: String,
    pub installed_version: String,
    pub updated_asi: bool,
    pub updated_signatures_toml: bool,
    pub updated_setup_exe: bool,
    pub asi_blake3_hex: String,
}

/// Reads the locally installed AmericasM version from `<target>/americasm_version.txt`,
/// falling back to the installed sidecar version or `CARGO_PKG_VERSION`.
pub fn read_installed_version(target_dir: &Path) -> String {
    let ver_path = target_dir.join(VERSION_FILENAME);
    if let Ok(meta) = fs::symlink_metadata(&ver_path)
        && !is_symlink_or_reparse_point(&meta)
        && meta.is_file()
        && let Ok(f) = File::open(&ver_path)
    {
        let mut buf = Vec::new();
        if f.take(MAX_VERSION_FILE_BYTES as u64)
            .read_to_end(&mut buf)
            .is_ok()
            && let Ok(s) = String::from_utf8(buf)
        {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.strip_prefix('v').unwrap_or(trimmed).to_owned();
            }
        }
    }
    if let Ok(st) = inspect_install(target_dir, None)
        && let Some(ver) = st.version
        && !ver.trim().is_empty()
    {
        return ver
            .trim()
            .strip_prefix('v')
            .unwrap_or(ver.trim())
            .to_owned();
    }
    env!("CARGO_PKG_VERSION").to_owned()
}

/// Removes stale `*.old` files left behind by a previous Windows rename-swap update inside
/// `<target>/` and `<target>/mods/`. Never traverses symlinks or touches `<target>/data/`.
pub fn cleanup_stale_old_files(target_dir: &Path) -> io::Result<usize> {
    let mut removed = 0usize;
    for dir in [target_dir.to_path_buf(), target_dir.join(MODS_SUBDIR)] {
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            continue;
        };
        if is_symlink_or_reparse_point(&meta) || !meta.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.ends_with(".old") {
                continue;
            }
            let Ok(emeta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !is_symlink_or_reparse_point(&emeta)
                && emeta.is_file()
                && ensure_outside_sp_data(target_dir, &path).is_ok()
                && fs::remove_file(&path).is_ok()
            {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

/// Queries GitHub Releases (`https://api.github.com/repos/Vonsek/AmericasM/releases/latest` by
/// default) over strict WinHTTP TLS and compares the latest tag against `current_version`.
pub fn check_github_latest_release(
    current_version: &str,
    api_url: Option<&str>,
) -> Result<GitHubUpdateCheck, InstallerError> {
    let url = api_url.unwrap_or(DEFAULT_GITHUB_RELEASES_URL);
    let raw_bytes = https_get_bytes(
        url,
        GITHUB_API_ALLOWED_HOSTS,
        "application/vnd.github+json",
        MAX_GITHUB_RELEASE_JSON_BYTES,
        Duration::from_secs(10),
    )?;
    let raw = String::from_utf8(raw_bytes).map_err(|_| {
        InstallerError::Manifest("GitHub release JSON is not valid UTF-8".to_owned())
    })?;
    let release = parse_github_release_json(&raw)?;
    let update_available = compare_semver(&release.version, current_version) == Ordering::Greater;
    Ok(GitHubUpdateCheck {
        current_version: current_version
            .trim()
            .strip_prefix('v')
            .unwrap_or(current_version.trim())
            .to_owned(),
        latest_version: release.version.clone(),
        tag_name: release.tag_name.clone(),
        update_available,
        release,
    })
}

/// Downloads the latest release assets from GitHub (strict HTTPS allowlist), verifies Ed25519 +
/// BLAKE3 signatures on every downloaded file inside an isolated staging temp dir, and atomically
/// swaps the verified artifacts into `target_dir`.
///
/// If `force == false` and the installation is already up to date, returns `Ok(None)` without
/// downloading or modifying any files.
pub fn perform_signed_github_update(
    target_dir: &Path,
    expected_pubkey_hex: &str,
    api_url: Option<&str>,
    force: bool,
) -> Result<Option<UpdateApplyReport>, InstallerError> {
    perform_signed_github_update_with_progress(
        target_dir,
        expected_pubkey_hex,
        api_url,
        force,
        |_, _| {},
    )
}

/// Same as [`perform_signed_github_update`], reporting live `(progress_pct, step_message)` updates
/// for the native GUI setup wizard and silent launcher splash.
pub fn perform_signed_github_update_with_progress(
    target_dir: &Path,
    expected_pubkey_hex: &str,
    api_url: Option<&str>,
    force: bool,
    mut on_progress: impl FnMut(u8, &str),
) -> Result<Option<UpdateApplyReport>, InstallerError> {
    validate_target_dir(target_dir)?;
    on_progress(10, "Cleaning stale temporary files...");
    let _ = cleanup_stale_old_files(target_dir);
    let _ = decode_ed25519_pubkey_hex(expected_pubkey_hex.trim())
        .ok_or(InstallerError::InvalidPublicKeyHex)?;

    let current_version = read_installed_version(target_dir);
    on_progress(18, "Checking GitHub Releases for latest signed build...");
    let check = check_github_latest_release(&current_version, api_url)?;
    if !force && !check.update_available {
        on_progress(
            90,
            &format!("Already up to date (v{}).", check.current_version),
        );
        return Ok(None);
    }

    on_progress(
        28,
        &format!(
            "Found signed release v{} — validating HTTPS download hosts...",
            check.latest_version
        ),
    );
    let asi_asset = find_asset(&check.release.assets, &["americasm.asi", ASI_FILENAME])
        .ok_or_else(|| {
            InstallerError::Manifest(
                "GitHub release is missing required americasm.asi asset".to_owned(),
            )
        })?;
    let asi_sig_asset = find_detached_sig_asset(&check.release.assets, &asi_asset.name)
        .ok_or_else(|| {
            InstallerError::Manifest(format!(
                "GitHub release is missing detached signature for '{}'",
                asi_asset.name
            ))
        })?;

    // Validate ALL candidate URLs against the strict HTTPS host allowlist BEFORE downloading.
    let _ =
        validate_allowed_https_url(&asi_asset.browser_download_url, GITHUB_ASSET_ALLOWED_HOSTS)?;
    let _ = validate_allowed_https_url(
        &asi_sig_asset.browser_download_url,
        GITHUB_ASSET_ALLOWED_HOSTS,
    )?;

    let sig_toml_pair = if let Some(toml_asset) =
        find_asset(&check.release.assets, &[SIGNATURES_TOML_FILENAME])
    {
        let toml_sig = find_detached_sig_asset(&check.release.assets, &toml_asset.name)
            .ok_or_else(|| {
                InstallerError::Manifest(format!(
                    "GitHub release is missing detached signature for '{}'",
                    toml_asset.name
                ))
            })?;
        let _ = validate_allowed_https_url(
            &toml_asset.browser_download_url,
            GITHUB_ASSET_ALLOWED_HOSTS,
        )?;
        let _ =
            validate_allowed_https_url(&toml_sig.browser_download_url, GITHUB_ASSET_ALLOWED_HOSTS)?;
        Some((toml_asset, toml_sig))
    } else {
        None
    };

    let setup_pair = if let Some(exe_asset) =
        find_asset(&check.release.assets, &[SETUP_EXE_FILENAME])
    {
        if let Some(exe_sig) = find_detached_sig_asset(&check.release.assets, &exe_asset.name) {
            let _ = validate_allowed_https_url(
                &exe_asset.browser_download_url,
                GITHUB_ASSET_ALLOWED_HOSTS,
            )?;
            let _ = validate_allowed_https_url(
                &exe_sig.browser_download_url,
                GITHUB_ASSET_ALLOWED_HOSTS,
            )?;
            Some((exe_asset, exe_sig))
        } else {
            return Err(InstallerError::Manifest(format!(
                "GitHub release contains unsigned '{SETUP_EXE_FILENAME}' (missing detached signature)"
            )));
        }
    } else {
        None
    };

    // Download into an isolated staging temp dir; RAII guard deletes staging on all exit paths.
    let stage = StageDirGuard::create()?;

    on_progress(40, "Downloading americasm.asi & Ed25519 signature...");
    let asi_bytes = https_get_bytes(
        &asi_asset.browser_download_url,
        GITHUB_ASSET_ALLOWED_HOSTS,
        "application/octet-stream",
        MAX_ASI_BYTES as usize,
        Duration::from_secs(30),
    )?;
    let asi_sig_raw = https_get_bytes(
        &asi_sig_asset.browser_download_url,
        GITHUB_ASSET_ALLOWED_HOSTS,
        "application/octet-stream",
        MAX_SIG_FILE_BYTES,
        Duration::from_secs(15),
    )?;
    let asi_sig_json = String::from_utf8(asi_sig_raw).map_err(|_| {
        InstallerError::Manifest("ASI signature file is not valid UTF-8".to_owned())
    })?;
    fs::write(stage.path().join(&asi_asset.name), &asi_bytes)?;
    fs::write(stage.path().join(&asi_sig_asset.name), &asi_sig_json)?;

    let signatures_toml = if let Some((toml_asset, toml_sig)) = sig_toml_pair {
        on_progress(58, "Downloading americasm-signatures.toml & signature...");
        let toml_bytes = https_get_bytes(
            &toml_asset.browser_download_url,
            GITHUB_ASSET_ALLOWED_HOSTS,
            "application/octet-stream",
            MAX_SIGNATURES_TOML_BYTES,
            Duration::from_secs(15),
        )?;
        let toml_sig_raw = https_get_bytes(
            &toml_sig.browser_download_url,
            GITHUB_ASSET_ALLOWED_HOSTS,
            "application/octet-stream",
            MAX_SIG_FILE_BYTES,
            Duration::from_secs(15),
        )?;
        let toml_sig_json = String::from_utf8(toml_sig_raw).map_err(|_| {
            InstallerError::Manifest("signatures.toml signature is not valid UTF-8".to_owned())
        })?;
        fs::write(stage.path().join(&toml_asset.name), &toml_bytes)?;
        fs::write(stage.path().join(&toml_sig.name), &toml_sig_json)?;
        Some((toml_bytes, toml_sig_json))
    } else {
        None
    };

    let setup_exe = if let Some((exe_asset, exe_sig)) = setup_pair {
        on_progress(70, "Downloading updated AmericasM-Setup.exe & signature...");
        let exe_bytes = https_get_bytes(
            &exe_asset.browser_download_url,
            GITHUB_ASSET_ALLOWED_HOSTS,
            "application/octet-stream",
            MAX_ASI_BYTES as usize,
            Duration::from_secs(30),
        )?;
        let exe_sig_raw = https_get_bytes(
            &exe_sig.browser_download_url,
            GITHUB_ASSET_ALLOWED_HOSTS,
            "application/octet-stream",
            MAX_SIG_FILE_BYTES,
            Duration::from_secs(15),
        )?;
        let exe_sig_json = String::from_utf8(exe_sig_raw).map_err(|_| {
            InstallerError::Manifest("setup exe signature is not valid UTF-8".to_owned())
        })?;
        fs::write(stage.path().join(&exe_asset.name), &exe_bytes)?;
        fs::write(stage.path().join(&exe_sig.name), &exe_sig_json)?;
        Some((exe_bytes, exe_sig_json))
    } else {
        None
    };

    let payload = StagedUpdatePayload {
        version: check.latest_version,
        asi_asset_name: asi_asset.name.clone(),
        asi_bytes,
        asi_sig_json,
        signatures_toml,
        setup_exe,
    };

    on_progress(
        82,
        "Verifying Ed25519 + BLAKE3 signatures & applying atomic swap...",
    );
    let report = apply_verified_staged_update(target_dir, &payload, expected_pubkey_hex)?;
    on_progress(
        92,
        &format!(
            "Verified & installed v{} (SP data\\ untouched).",
            report.installed_version
        ),
    );
    Ok(Some(report))
}

/// Cryptographically verifies EVERY artifact in `payload` (Ed25519 + BLAKE3 + version + filename)
/// BEFORE modifying `target_dir`, then atomically swaps all verified files with full rollback
/// protection and Windows `.old` rename-swap support.
pub fn apply_verified_staged_update(
    target_dir: &Path,
    payload: &StagedUpdatePayload,
    expected_pubkey_hex: &str,
) -> Result<UpdateApplyReport, InstallerError> {
    validate_target_dir(target_dir)?;
    let expected_pubkey = decode_ed25519_pubkey_hex(expected_pubkey_hex.trim())
        .ok_or(InstallerError::InvalidPublicKeyHex)?;

    if payload.asi_bytes.len() as u64 > MAX_ASI_BYTES {
        return Err(InstallerError::AsiTooLarge);
    }

    // 1. Verify ASI signature + BLAKE3 BEFORE creating or modifying ANY file in `target_dir`!
    let asi_sig = AsiReleaseSignature::from_json(&payload.asi_sig_json)?;
    if payload.asi_asset_name != ASI_FILENAME && payload.asi_asset_name != "americasm.asi" {
        return Err(InstallerError::Manifest(format!(
            "unexpected ASI asset name '{}'",
            payload.asi_asset_name
        )));
    }
    verify_asi_bytes(
        &payload.asi_bytes,
        &payload.asi_asset_name,
        Some(&payload.version),
        &asi_sig,
        &expected_pubkey,
    )?;

    // 2. Verify optional `americasm-signatures.toml` against its detached Ed25519 + BLAKE3 signature.
    let verified_toml = if let Some((ref toml_bytes, ref toml_sig_json)) = payload.signatures_toml {
        if toml_bytes.len() > MAX_SIGNATURES_TOML_BYTES {
            return Err(InstallerError::Manifest(
                "americasm-signatures.toml exceeds maximum size".to_owned(),
            ));
        }
        let toml_sig = AsiReleaseSignature::from_json(toml_sig_json)?;
        verify_asi_bytes(
            toml_bytes,
            SIGNATURES_TOML_FILENAME,
            Some(&payload.version),
            &toml_sig,
            &expected_pubkey,
        )?;
        Some((toml_bytes.as_slice(), toml_sig))
    } else {
        None
    };

    // 3. Verify optional `AmericasM-Setup.exe` against its detached Ed25519 + BLAKE3 signature.
    let verified_setup = if let Some((ref exe_bytes, ref exe_sig_json)) = payload.setup_exe {
        if exe_bytes.len() as u64 > MAX_ASI_BYTES {
            return Err(InstallerError::AsiTooLarge);
        }
        let exe_sig = AsiReleaseSignature::from_json(exe_sig_json)?;
        verify_asi_bytes(
            exe_bytes,
            SETUP_EXE_FILENAME,
            Some(&payload.version),
            &exe_sig,
            &expected_pubkey,
        )?;
        Some((exe_bytes.as_slice(), exe_sig))
    } else {
        None
    };

    // updater-01: refuse a signed downgrade. The installed version comes from the installed
    // signed sidecar, not the unsigned americasm_version.txt. Re-applying the same version
    // (repair / --force) stays allowed; rolling back needs an explicit `install`.
    let installed_sidecar = target_dir.join(MODS_SUBDIR).join(ASI_SIDECAR_FILENAME);
    if let Ok(installed_sig) = AsiReleaseSignature::load_json(&installed_sidecar)
        && compare_semver(&asi_sig.version, &installed_sig.version) == Ordering::Less
    {
        return Err(InstallerError::Manifest(format!(
            "refusing signed downgrade from v{} to v{}; use `install` to roll back explicitly",
            installed_sig.version, asi_sig.version
        )));
    }

    let previous_version = read_installed_version(target_dir);

    // 4. Validate ALL destination paths stay strictly outside singleplayer `<target>/data/`.
    let mods_dir = target_dir.join(MODS_SUBDIR);
    let installed_asi_path = mods_dir.join(ASI_FILENAME);
    let installed_sig_path = mods_dir.join(ASI_SIDECAR_FILENAME);
    let toml_path = target_dir.join(SIGNATURES_TOML_FILENAME);
    let toml_sig_path = target_dir.join(SIGNATURES_TOML_SIG_FILENAME);
    let setup_path = target_dir.join(SETUP_EXE_FILENAME);
    let setup_sig_path = target_dir.join(SETUP_EXE_SIG_FILENAME);
    let marker_path = target_dir.join(ENABLED_MARKER_FILENAME);
    let version_path = target_dir.join(VERSION_FILENAME);
    let data_mp_dir = target_dir.join(DATA_MP_SUBDIR);
    let receipt_path = data_mp_dir.join(INSTALL_RECEIPT_FILENAME);

    for p in [
        &mods_dir,
        &installed_asi_path,
        &installed_sig_path,
        &toml_path,
        &toml_sig_path,
        &setup_path,
        &setup_sig_path,
        &marker_path,
        &version_path,
        &data_mp_dir,
        &receipt_path,
    ] {
        ensure_outside_sp_data(target_dir, p)?;
    }

    fs::create_dir_all(&mods_dir)?;
    fs::create_dir_all(data_mp_dir.join("cache"))?;
    fs::create_dir_all(data_mp_dir.join("config"))?;

    // 5. Build ordered swap plan & apply transactionally with rollback on any I/O error!
    let mut plan: Vec<(PathBuf, Vec<u8>, bool)> = Vec::new();
    plan.push((installed_asi_path, payload.asi_bytes.clone(), true));
    plan.push((installed_sig_path, asi_sig.to_json().into_bytes(), false));
    if let Some((toml_bytes, toml_sig)) = verified_toml {
        plan.push((toml_path, toml_bytes.to_vec(), false));
        plan.push((toml_sig_path, toml_sig.to_json().into_bytes(), false));
    }
    if let Some((exe_bytes, exe_sig)) = verified_setup {
        plan.push((setup_path, exe_bytes.to_vec(), true));
        plan.push((setup_sig_path, exe_sig.to_json().into_bytes(), false));
    }

    let marker_content = format!(
        "enabled=1\nversion={}\nblake3={}\nsigner={}\n",
        asi_sig.version, asi_sig.blake3_hex, asi_sig.signer_pubkey_hex
    );
    let receipt_json = format!(
        "{{\n  \"version\": \"{}\",\n  \"filename\": \"{}\",\n  \"blake3_hex\": \"{}\",\n  \"signer_pubkey_hex\": \"{}\"\n}}\n",
        escape_json(&asi_sig.version),
        escape_json(&asi_sig.filename),
        escape_json(&asi_sig.blake3_hex),
        escape_json(&asi_sig.signer_pubkey_hex),
    );
    plan.push((marker_path, marker_content.into_bytes(), false));
    plan.push((receipt_path, receipt_json.into_bytes(), false));
    plan.push((
        version_path,
        format!("{}\n", asi_sig.version).into_bytes(),
        false,
    ));

    apply_transactional_swaps(&plan)?;
    let _ = crate::locator::write_launcher_script(target_dir)?;

    Ok(UpdateApplyReport {
        previous_version,
        installed_version: asi_sig.version,
        updated_asi: true,
        updated_signatures_toml: payload.signatures_toml.is_some(),
        updated_setup_exe: payload.setup_exe.is_some(),
        asi_blake3_hex: asi_sig.blake3_hex,
    })
}

struct SwappedEntry {
    dest: PathBuf,
    backup: Option<PathBuf>,
    keep_old_on_locked: bool,
}

/// Exposed for integration rollback testing.
#[doc(hidden)]
pub fn apply_transactional_swaps_for_test(plan: &[(PathBuf, Vec<u8>, bool)]) -> io::Result<()> {
    apply_transactional_swaps(plan)
}

/// Applies `(dest, bytes, allow_windows_old_swap)` atomically, rolling back every previously
/// swapped file if any subsequent write/rename fails!
pub(crate) fn apply_transactional_swaps(plan: &[(PathBuf, Vec<u8>, bool)]) -> io::Result<()> {
    let mut applied: Vec<SwappedEntry> = Vec::with_capacity(plan.len());
    for (dest, bytes, allow_old_swap) in plan {
        match swap_single_file(dest, bytes, *allow_old_swap) {
            Ok(entry) => applied.push(entry),
            Err(err) => {
                // Roll back in reverse order so the installation returns cleanly to its prior state.
                for prev in applied.into_iter().rev() {
                    if let Some(bak) = prev.backup {
                        let _ = fs::remove_file(&prev.dest);
                        let _ = fs::rename(&bak, &prev.dest);
                    } else {
                        let _ = fs::remove_file(&prev.dest);
                    }
                }
                return Err(err);
            }
        }
    }
    // Commit succeeded: remove backup files (ignoring locked `.old` running binaries on Windows,
    // which are cleaned automatically by `cleanup_stale_old_files` on next boot!).
    for entry in applied {
        if let Some(bak) = entry.backup
            && fs::remove_file(&bak).is_err()
            && !entry.keep_old_on_locked
        {
            let _ = fs::remove_file(&bak);
        }
    }
    Ok(())
}

fn swap_single_file(dest: &Path, bytes: &[u8], allow_old_swap: bool) -> io::Result<SwappedEntry> {
    if let Ok(meta) = fs::symlink_metadata(dest) {
        if is_symlink_or_reparse_point(&meta) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to overwrite symlink or reparse point",
            ));
        }
        if meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                "refusing to overwrite directory with file",
            ));
        }
    }

    let pid = std::process::id();
    let seq = STAGE_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let base_name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("update");
    let tmp_path = dest.with_file_name(format!("{base_name}.stage.{pid}.{seq}"));

    let write_res = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .and_then(|mut f| {
            f.write_all(bytes)?;
            f.flush()
        });
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    let existed = dest.exists();
    if existed {
        let backup_path = if allow_old_swap {
            dest.with_file_name(format!("{base_name}.old"))
        } else {
            dest.with_file_name(format!("{base_name}.bak.{pid}.{seq}"))
        };
        let _ = fs::remove_file(&backup_path);
        if let Err(err) = fs::rename(dest, &backup_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        if let Err(err) = fs::rename(&tmp_path, dest) {
            let _ = fs::rename(&backup_path, dest);
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        Ok(SwappedEntry {
            dest: dest.to_path_buf(),
            backup: Some(backup_path),
            keep_old_on_locked: allow_old_swap,
        })
    } else {
        if let Err(err) = fs::rename(&tmp_path, dest) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        Ok(SwappedEntry {
            dest: dest.to_path_buf(),
            backup: None,
            keep_old_on_locked: false,
        })
    }
}

/// Writes `<target>/americasm_version.txt` atomically (called by `install_verified` too).
pub(crate) fn write_installed_version(
    target_dir: &Path,
    version: &str,
) -> Result<(), InstallerError> {
    let ver_path = target_dir.join(VERSION_FILENAME);
    ensure_outside_sp_data(target_dir, &ver_path)?;
    let clean = version.trim().strip_prefix('v').unwrap_or(version.trim());
    atomic_write(&ver_path, format!("{clean}\n").as_bytes())?;
    Ok(())
}

fn find_asset<'a>(
    assets: &'a [GitHubReleaseAsset],
    names: &[&str],
) -> Option<&'a GitHubReleaseAsset> {
    for want in names {
        if let Some(a) = assets.iter().find(|a| a.name.eq_ignore_ascii_case(want)) {
            return Some(a);
        }
    }
    None
}

fn find_detached_sig_asset<'a>(
    assets: &'a [GitHubReleaseAsset],
    artifact_name: &str,
) -> Option<&'a GitHubReleaseAsset> {
    let candidates = [
        format!("{artifact_name}.sig.json"),
        format!("{artifact_name}.sig"),
    ];
    for cand in &candidates {
        if let Some(a) = assets.iter().find(|a| a.name.eq_ignore_ascii_case(cand)) {
            return Some(a);
        }
    }
    None
}

struct StageDirGuard(PathBuf);

impl StageDirGuard {
    fn create() -> io::Result<Self> {
        let pid = std::process::id();
        let seq = STAGE_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        let path = std::env::temp_dir().join(format!("americasm_stage_{pid}_{seq}_{nanos:x}"));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for StageDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// ------------------------------------------------ Zero-dep GitHub Releases JSON parser

/// Parses the GitHub Releases API `GET /repos/<owner>/<repo>/releases/latest` JSON payload,
/// extracting `tag_name` and the `assets` list (`name`, `browser_download_url`).
pub fn parse_github_release_json(raw: &str) -> Result<GitHubRelease, InstallerError> {
    if raw.len() > MAX_GITHUB_RELEASE_JSON_BYTES {
        return Err(InstallerError::Manifest(
            "GitHub release JSON exceeds 2 MiB limit".to_owned(),
        ));
    }
    let mut p = JsonCursor::new(raw);
    p.skip_ws();
    p.expect_byte(b'{')?;

    let mut tag_name: Option<String> = None;
    let mut assets: Vec<GitHubReleaseAsset> = Vec::new();

    p.skip_ws();
    if p.peek() == Some(b'}') {
        p.pos += 1;
    } else {
        loop {
            p.skip_ws();
            let key = p.parse_string()?;
            p.skip_ws();
            p.expect_byte(b':')?;
            p.skip_ws();
            match key.as_str() {
                "tag_name" => {
                    tag_name = Some(p.parse_string()?);
                }
                "assets" => {
                    assets = p.parse_assets_array()?;
                }
                _ => {
                    p.skip_value(0)?;
                }
            }
            p.skip_ws();
            match p.peek() {
                Some(b',') => p.pos += 1,
                Some(b'}') => {
                    p.pos += 1;
                    break;
                }
                _ => {
                    return Err(InstallerError::Manifest(
                        "malformed GitHub release JSON object".to_owned(),
                    ));
                }
            }
        }
    }
    p.skip_ws();
    if p.pos != p.bytes.len() {
        return Err(InstallerError::Manifest(
            "trailing bytes after GitHub release JSON".to_owned(),
        ));
    }

    let tag_name = tag_name.filter(|s| !s.trim().is_empty()).ok_or_else(|| {
        InstallerError::Manifest("GitHub release JSON missing tag_name".to_owned())
    })?;
    let version = tag_name
        .trim()
        .strip_prefix('v')
        .or_else(|| tag_name.trim().strip_prefix('V'))
        .unwrap_or(tag_name.trim())
        .to_owned();

    Ok(GitHubRelease {
        tag_name,
        version,
        assets,
    })
}

struct JsonCursor<'a> {
    raw: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonCursor<'a> {
    fn new(raw: &'a str) -> Self {
        Self {
            raw,
            bytes: raw.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), InstallerError> {
        if self.peek() == Some(expected) {
            self.pos += 1;
            Ok(())
        } else {
            Err(InstallerError::Manifest(format!(
                "expected '{}' in GitHub release JSON",
                expected as char
            )))
        }
    }

    fn parse_assets_array(&mut self) -> Result<Vec<GitHubReleaseAsset>, InstallerError> {
        self.expect_byte(b'[')?;
        let mut out = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(out);
        }
        loop {
            self.skip_ws();
            if self.peek() == Some(b'{') {
                if let Some(asset) = self.parse_asset_object()? {
                    out.push(asset);
                }
            } else {
                self.skip_value(1)?;
            }
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(out);
                }
                _ => {
                    return Err(InstallerError::Manifest(
                        "malformed assets array in GitHub release JSON".to_owned(),
                    ));
                }
            }
        }
    }

    fn parse_asset_object(&mut self) -> Result<Option<GitHubReleaseAsset>, InstallerError> {
        self.expect_byte(b'{')?;
        let mut name = None;
        let mut url = None;
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(None);
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            self.expect_byte(b':')?;
            self.skip_ws();
            match key.as_str() {
                "name" => name = Some(self.parse_string()?),
                "browser_download_url" => url = Some(self.parse_string()?),
                _ => self.skip_value(2)?,
            }
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    break;
                }
                _ => {
                    return Err(InstallerError::Manifest(
                        "malformed asset object in GitHub release JSON".to_owned(),
                    ));
                }
            }
        }
        Ok(match (name, url) {
            (Some(n), Some(u)) if !n.is_empty() && !u.is_empty() => Some(GitHubReleaseAsset {
                name: n,
                browser_download_url: u,
            }),
            _ => None,
        })
    }

    fn parse_string(&mut self) -> Result<String, InstallerError> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let esc = self.peek().ok_or_else(|| {
                        InstallerError::Manifest("unterminated JSON string escape".to_owned())
                    })?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = self.raw.get(self.pos..self.pos + 4).ok_or_else(|| {
                                InstallerError::Manifest("truncated \\uXXXX escape".to_owned())
                            })?;
                            let code = u32::from_str_radix(hex, 16).map_err(|_| {
                                InstallerError::Manifest("invalid \\uXXXX escape".to_owned())
                            })?;
                            self.pos += 4;
                            if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                            }
                        }
                        _ => {
                            return Err(InstallerError::Manifest(
                                "unsupported JSON escape".to_owned(),
                            ));
                        }
                    }
                }
                b if b < 0x20 => {
                    return Err(InstallerError::Manifest(
                        "unescaped control char in JSON string".to_owned(),
                    ));
                }
                _ => {
                    let ch = self.raw[self.pos..].chars().next().ok_or_else(|| {
                        InstallerError::Manifest("invalid UTF-8 in JSON".to_owned())
                    })?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
        Err(InstallerError::Manifest(
            "unterminated JSON string".to_owned(),
        ))
    }

    fn skip_value(&mut self, depth: usize) -> Result<(), InstallerError> {
        if depth > 32 {
            return Err(InstallerError::Manifest("JSON nesting too deep".to_owned()));
        }
        self.skip_ws();
        match self.peek() {
            Some(b'"') => {
                let _ = self.parse_string()?;
                Ok(())
            }
            Some(b'{') => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_ws();
                    let _ = self.parse_string()?;
                    self.skip_ws();
                    self.expect_byte(b':')?;
                    self.skip_value(depth + 1)?;
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => {
                            return Err(InstallerError::Manifest(
                                "malformed nested JSON object".to_owned(),
                            ));
                        }
                    }
                }
            }
            Some(b'[') => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_value(depth + 1)?;
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => {
                            return Err(InstallerError::Manifest(
                                "malformed nested JSON array".to_owned(),
                            ));
                        }
                    }
                }
            }
            Some(b't') if self.raw[self.pos..].starts_with("true") => {
                self.pos += 4;
                Ok(())
            }
            Some(b'f') if self.raw[self.pos..].starts_with("false") => {
                self.pos += 5;
                Ok(())
            }
            Some(b'n') if self.raw[self.pos..].starts_with("null") => {
                self.pos += 4;
                Ok(())
            }
            Some(b'-' | b'0'..=b'9') => {
                while self.pos < self.bytes.len()
                    && matches!(
                        self.bytes[self.pos],
                        b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'
                    )
                {
                    self.pos += 1;
                }
                Ok(())
            }
            _ => Err(InstallerError::Manifest("unexpected JSON token".to_owned())),
        }
    }
}
