//! Standalone AmericasM verified client installer, uninstaller, and auto-updater (`americasm-installer`).
//!
//! Security guarantees:
//! - `#![deny(unsafe_code)]` across the entire crate (only isolated WinHTTP FFI in `winhttp.rs`).
//! - Verifies Ed25519 + BLAKE3 detached release signatures via [`americasm_proto::verify_asi_bytes`]
//!   **before** creating directories or writing any bytes to the target directory.
//! - Isolates all multiplayer state under `<target>/data-mp/` and **never** modifies `<target>/data/`.

#![deny(unsafe_code)]

pub mod appdata;
pub mod crash_bundle;
pub mod deeplink;
pub mod delta_patch;
pub mod hub;
pub mod locator;
pub mod updater;
pub mod winhttp;
pub mod wizard;

pub use appdata::{
    AMERICASM_APPDATA_DIR_ENV, AMERICASM_PORTABLE_ENV, APP_SUBDIR, APPDATA_ROOT_SUBDIR,
    ASI_CRASH_LOG_FILENAME, AppDataBootstrapReport, AppDataLauncherConfig, AppDataLayout,
    AppDataStatus, DIAG_LOG_FILENAME, IDENTITY_KEY_FILENAME, KEYBINDS_FILENAME, KVP_SUBDIR,
    LAUNCHER_CONFIG_JSON_FILENAME, LOGS_SUBDIR, NETDUMPS_SUBDIR, NUI_CACHE_SUBDIR,
    PLAY_LOG_FILENAME, RESOURCE_CACHE_SUBDIR, SETTINGS_INI_FILENAME, SINGLE_EXE_FILENAME,
    STREAM_CACHE_SUBDIR, TITLE_PROFILE_SUBDIR, bootstrap_single_exe_appdata,
    bootstrap_single_exe_appdata_with_registration, build_appdata_shortcut_specs,
    inspect_appdata_status, is_portable_mode_enabled, read_appdata_launcher_config,
    resolve_active_appdata_for_target, write_appdata_launcher_config,
};
pub use crash_bundle::{
    CrashBundleReport, export_redacted_crash_bundle,
    export_redacted_crash_bundle_with_localappdata, redact_sensitive_line,
};
pub use deeplink::{
    AMERICASM_SERVER_ENV, ConnectTarget, DEFAULT_AMERICASM_PORT, HKCU_PROTOCOL_KEY,
    ProtocolRegistrationSpec, build_hkcu_protocol_spec, parse_americasm_deep_link,
    register_americasm_url_protocol_hkcu,
};
pub use delta_patch::{
    AMDPATCH_HEADER_LEN, AMDPATCH_MAGIC, AMDPATCH_SIG_LEN, AMDPATCH_VERSION, DeltaPatchError,
    DeltaPatchReport, apply_verified_delta_patch_file, create_delta_patch,
    verify_and_apply_delta_patch,
};
pub use hub::{
    AMERICASM_SERIES_S_ENV, HubPingResult, HubServerEntry, HubTab, KNOWN_SERVERS_FILENAME,
    LARP_SERIES_S_ENV, apply_ping_result, filter_hub_servers, guard_installer_mp_write_path,
    guard_installer_safe_output_path,
    known_servers_path_for_target, load_hub_servers, make_known_server_meta, mark_ping_offline,
    probe_server_udp, record_hub_recent_connection, sanitize_direct_connect_addr,
    set_hub_server_favorite,
};

pub use locator::{
    LAUNCHER_CMD_FILENAME, OFFICIAL_RELEASE_PUBKEY_HEX, SAVED_PATH_DIR, SAVED_PATH_FILENAME,
    auto_detect_install_dirs, default_saved_path_file, is_likely_host_runtime_dir,
    load_saved_install_path, pick_folder_dialog, resolve_release_pubkey, save_install_path,
    scan_shallow_candidates, write_launcher_script,
};

pub use updater::{
    DEFAULT_GITHUB_RELEASES_URL, GitHubRelease, GitHubReleaseAsset, GitHubUpdateCheck,
    MAX_GITHUB_RELEASE_JSON_BYTES, MAX_SIG_FILE_BYTES, MAX_SIGNATURES_TOML_BYTES,
    SETUP_EXE_FILENAME, SETUP_EXE_SIG_FILENAME, SIGNATURES_TOML_FILENAME,
    SIGNATURES_TOML_SIG_FILENAME, StagedUpdatePayload, UpdateApplyReport, VERSION_FILENAME,
    apply_verified_staged_update, check_github_latest_release, cleanup_stale_old_files,
    parse_github_release_json, perform_signed_github_update,
    perform_signed_github_update_with_progress, read_installed_version,
};
pub use winhttp::{
    GITHUB_API_ALLOWED_HOSTS, GITHUB_ASSET_ALLOWED_HOSTS, ParsedHttpsUrl, UPDATER_USER_AGENT,
    validate_allowed_https_url,
};
pub use wizard::{
    FolderValidation, GameLaunchSpec, HUB_SHORTCUT_FILENAME, InstallOptions, LAUNCHER_CONFIG_REL,
    LauncherConfig, PLAY_SHORTCUT_FILENAME, START_MENU_SUBDIR, ShortcutSpec, WizardAction,
    WizardMode, WizardOutcome, WizardPage, WizardState, build_game_launch_spec,
    build_game_launch_spec_with_appdata, build_game_launch_spec_with_options,
    build_game_launch_spec_with_server, build_shortcut_specs, ensure_setup_exe_in_target,
    format_hub_shortcut_args, format_launch_shortcut_args, prepare_isolated_launch_dirs,
    prepare_isolated_launch_dirs_with_appdata, read_launcher_config, validate_install_folder,
    write_launcher_config,
};

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use americasm_proto::{
    AsiReleaseSignature, AsiSignError, asi_release_transcript, decode_ed25519_pubkey_hex,
    encode_ed25519_pubkey_hex, verify_asi_bytes, verify_ed25519_strict,
};
use thiserror::Error;

static TMP_WRITE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Returns `true` if `meta` (from `fs::symlink_metadata`) represents a symlink or Windows
/// NTFS reparse point (junction / mount point / directory symlink).
pub(crate) fn is_symlink_or_reparse_point(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

/// Canonical filename installed inside `<target>/mods/`.
pub const ASI_FILENAME: &str = "americasm.asi";
/// Detached signature sidecar filename installed alongside the module.
pub const ASI_SIDECAR_FILENAME: &str = "americasm.asi.sig.json";
/// Subdirectory under `<target>` where runtime modules are installed.
pub const MODS_SUBDIR: &str = "mods";
/// Install marker written at `<target>/cta-mp.enabled` (install state for status/uninstall).
/// The ASI only honours a marker placed beside `americasm.asi` (`<target>/mods/`), and the
/// installer never writes one there: MP stays opt-in through the launcher's `AMERICASM_MP=1`.
pub const ENABLED_MARKER_FILENAME: &str = "cta-mp.enabled";
/// Isolated multiplayer data directory created at `<target>/data-mp/`.
pub const DATA_MP_SUBDIR: &str = "data-mp";
/// Singleplayer data directory that the installer MUST NEVER touch.
pub const SP_DATA_SUBDIR: &str = "data";
/// Install receipt JSON stored inside `<target>/data-mp/`.
pub const INSTALL_RECEIPT_FILENAME: &str = "americasm-install.json";
/// Maximum `.asi` payload size loaded into memory for verification (`64 MiB`).
pub const MAX_ASI_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum HTTP response bytes accepted from an update manifest server (`32 KiB`).
pub const MAX_MANIFEST_HTTP_BYTES: usize = 32 * 1024;

#[derive(Debug, Error)]
pub enum InstallerError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("target directory '{0}' does not exist or is not a directory")]
    InvalidTargetDir(PathBuf),
    #[error("source module '{0}' does not exist or is not a file")]
    InvalidAsiFile(PathBuf),
    #[error("source module exceeds maximum allowed size of {MAX_ASI_BYTES} bytes")]
    AsiTooLarge,
    #[error("invalid Ed25519 signer public key hex (expected 64 hex characters)")]
    InvalidPublicKeyHex,
    #[error("release signature verification failed: {0}")]
    SignatureVerification(#[from] AsiSignError),
    #[error("refusing unsafe path '{0}'")]
    UnsafePath(String),
    #[error("update manifest error: {0}")]
    Manifest(String),
}

/// Request parameters for a verified installation.
#[derive(Clone, Debug)]
pub struct InstallRequest {
    pub target_dir: PathBuf,
    pub asi_path: PathBuf,
    pub sig_path: PathBuf,
    pub expected_pubkey_hex: String,
    pub expected_version: Option<String>,
}

/// Result receipt produced after a verified installation succeeds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstallReceipt {
    pub version: String,
    pub filename: String,
    pub blake3_hex: String,
    pub signer_pubkey_hex: String,
    pub installed_asi_path: PathBuf,
    pub installed_sig_path: PathBuf,
    pub marker_path: PathBuf,
    pub data_mp_dir: PathBuf,
}

/// Result summary produced by [`uninstall`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UninstallReport {
    pub removed_asi: bool,
    pub removed_sig: bool,
    pub removed_marker: bool,
    pub removed_data_mp: bool,
    pub removed_empty_mods_dir: bool,
}

/// Current installation health returned by [`inspect_install`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstallStatus {
    pub installed: bool,
    pub marker_present: bool,
    pub data_mp_present: bool,
    pub sp_data_present: bool,
    pub version: Option<String>,
    pub blake3_hex: Option<String>,
    pub signature_valid: Option<bool>,
}

/// Update manifest parsed from an auto-update endpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpdateManifest {
    pub version: String,
    pub filename: String,
    pub blake3_hex: String,
    pub signer_pubkey_hex: String,
    pub signature_hex: String,
    pub download_url: Option<String>,
}

/// Result returned by [`check_update_from_url`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub manifest: UpdateManifest,
}

/// Verifies the `.asi` binary against its detached Ed25519 + BLAKE3 sidecar and installs it cleanly.
///
/// If cryptographic verification fails for any reason, **nothing** is created or modified inside
/// `req.target_dir`. Singleplayer `<target>/data/` is never read or modified.
pub fn install_verified(req: &InstallRequest) -> Result<InstallReceipt, InstallerError> {
    validate_target_dir(&req.target_dir)?;

    let expected_pubkey = decode_ed25519_pubkey_hex(req.expected_pubkey_hex.trim())
        .ok_or(InstallerError::InvalidPublicKeyHex)?;

    // 1. Load sidecar and binary bytes via a single bounded file handle (zero metadata/read TOCTOU)
    //    FIRST — zero writes to target_dir until cryptographically verified!
    let asi_file = File::open(&req.asi_path)
        .map_err(|_| InstallerError::InvalidAsiFile(req.asi_path.clone()))?;
    let asi_meta = asi_file
        .metadata()
        .map_err(|_| InstallerError::InvalidAsiFile(req.asi_path.clone()))?;
    if !asi_meta.is_file() {
        return Err(InstallerError::InvalidAsiFile(req.asi_path.clone()));
    }
    let mut asi_bytes = Vec::new();
    asi_file
        .take(MAX_ASI_BYTES.saturating_add(1))
        .read_to_end(&mut asi_bytes)?;
    if asi_bytes.len() as u64 > MAX_ASI_BYTES {
        return Err(InstallerError::AsiTooLarge);
    }

    let sig = AsiReleaseSignature::load_json(&req.sig_path)?;
    verify_asi_bytes(
        &asi_bytes,
        ASI_FILENAME,
        req.expected_version.as_deref(),
        &sig,
        &expected_pubkey,
    )?;

    // 2. Signature & BLAKE3 verified! Compute isolated target paths and guard against SP `data/`.
    let mods_dir = req.target_dir.join(MODS_SUBDIR);
    let installed_asi_path = mods_dir.join(ASI_FILENAME);
    let installed_sig_path = mods_dir.join(ASI_SIDECAR_FILENAME);
    let marker_path = req.target_dir.join(ENABLED_MARKER_FILENAME);
    let data_mp_dir = req.target_dir.join(DATA_MP_SUBDIR);
    let data_mp_cache = data_mp_dir.join("cache");
    let data_mp_config = data_mp_dir.join("config");
    let receipt_path = data_mp_dir.join(INSTALL_RECEIPT_FILENAME);

    for p in [
        &mods_dir,
        &installed_asi_path,
        &installed_sig_path,
        &marker_path,
        &data_mp_dir,
        &receipt_path,
    ] {
        ensure_outside_sp_data(&req.target_dir, p)?;
    }

    // 3. Create isolated directories and atomically install verified artifacts.
    fs::create_dir_all(&mods_dir)?;
    fs::create_dir_all(&data_mp_cache)?;
    fs::create_dir_all(&data_mp_config)?;

    atomic_write(&installed_asi_path, &asi_bytes)?;
    atomic_write(&installed_sig_path, sig.to_json().as_bytes())?;

    let marker_content = format!(
        "enabled=1\nversion={}\nblake3={}\nsigner={}\n",
        sig.version, sig.blake3_hex, sig.signer_pubkey_hex
    );
    atomic_write(&marker_path, marker_content.as_bytes())?;

    let receipt_json = format!(
        "{{\n  \"version\": \"{}\",\n  \"filename\": \"{}\",\n  \"blake3_hex\": \"{}\",\n  \"signer_pubkey_hex\": \"{}\"\n}}\n",
        escape_json(&sig.version),
        escape_json(&sig.filename),
        escape_json(&sig.blake3_hex),
        escape_json(&sig.signer_pubkey_hex),
    );
    atomic_write(&receipt_path, receipt_json.as_bytes())?;
    updater::write_installed_version(&req.target_dir, &sig.version)?;
    let _ = locator::write_launcher_script(&req.target_dir)?;

    Ok(InstallReceipt {
        version: sig.version,
        filename: sig.filename,
        blake3_hex: sig.blake3_hex,
        signer_pubkey_hex: sig.signer_pubkey_hex,
        installed_asi_path,
        installed_sig_path,
        marker_path,
        data_mp_dir,
    })
}

/// Cleanly removes installed AmericasM files without touching singleplayer `<target>/data/`.
pub fn uninstall(
    target_dir: &Path,
    purge_data_mp: bool,
) -> Result<UninstallReport, InstallerError> {
    validate_target_dir(target_dir)?;

    let mods_dir = target_dir.join(MODS_SUBDIR);
    let asi_path = mods_dir.join(ASI_FILENAME);
    let sig_path = mods_dir.join(ASI_SIDECAR_FILENAME);
    let marker_path = target_dir.join(ENABLED_MARKER_FILENAME);
    let data_mp_dir = target_dir.join(DATA_MP_SUBDIR);
    let receipt_path = data_mp_dir.join(INSTALL_RECEIPT_FILENAME);

    ensure_outside_sp_data(target_dir, &asi_path)?;
    ensure_outside_sp_data(target_dir, &sig_path)?;
    ensure_outside_sp_data(target_dir, &marker_path)?;
    ensure_outside_sp_data(target_dir, &data_mp_dir)?;

    let removed_asi = remove_file_if_exists(&asi_path)?;
    let removed_sig = remove_file_if_exists(&sig_path)?;
    let removed_marker = remove_file_if_exists(&marker_path)?;
    let _ = remove_file_if_exists(&receipt_path)?;
    let _ = remove_file_if_exists(&target_dir.join(VERSION_FILENAME))?;
    let _ = remove_file_if_exists(&target_dir.join(SIGNATURES_TOML_FILENAME))?;
    let _ = remove_file_if_exists(&target_dir.join(SIGNATURES_TOML_SIG_FILENAME))?;
    let _ = remove_file_if_exists(&target_dir.join(LAUNCHER_CMD_FILENAME))?;
    let _ = remove_file_if_exists(&target_dir.join(PLAY_SHORTCUT_FILENAME))?;
    let _ = cleanup_stale_old_files(target_dir);

    let removed_data_mp = if purge_data_mp {
        match fs::symlink_metadata(&data_mp_dir) {
            Ok(meta) => {
                if is_symlink_or_reparse_point(&meta) {
                    return Err(InstallerError::UnsafePath(
                        "refusing to recursively delete symlinked or junctioned data-mp/ directory"
                            .to_owned(),
                    ));
                }
                if meta.is_dir() {
                    fs::remove_dir_all(&data_mp_dir)?;
                    true
                } else {
                    false
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(InstallerError::Io(e)),
        }
    } else {
        false
    };

    let removed_empty_mods_dir = match fs::symlink_metadata(&mods_dir) {
        Ok(meta)
            if !is_symlink_or_reparse_point(&meta) && meta.is_dir() && is_dir_empty(&mods_dir)? =>
        {
            fs::remove_dir(&mods_dir)?;
            true
        }
        Ok(meta) if is_symlink_or_reparse_point(&meta) => {
            return Err(InstallerError::UnsafePath(
                "refusing to traverse symlinked or junctioned mods/ directory".to_owned(),
            ));
        }
        _ => false,
    };

    Ok(UninstallReport {
        removed_asi,
        removed_sig,
        removed_marker,
        removed_data_mp,
        removed_empty_mods_dir,
    })
}

/// Inspects an installation directory and optionally verifies the installed `.asi` against `pubkey_hex`.
pub fn inspect_install(
    target_dir: &Path,
    expected_pubkey_hex: Option<&str>,
) -> Result<InstallStatus, InstallerError> {
    validate_target_dir(target_dir)?;
    let mods_dir = target_dir.join(MODS_SUBDIR);
    let asi_path = mods_dir.join(ASI_FILENAME);
    let sig_path = mods_dir.join(ASI_SIDECAR_FILENAME);
    let marker_path = target_dir.join(ENABLED_MARKER_FILENAME);
    let data_mp_dir = target_dir.join(DATA_MP_SUBDIR);
    let sp_data_dir = target_dir.join(SP_DATA_SUBDIR);

    let installed = asi_path.is_file();
    let marker_present = marker_path.is_file();
    let data_mp_present = data_mp_dir.is_dir();
    let sp_data_present = sp_data_dir.is_dir();

    let mut version = None;
    let mut blake3_hex = None;
    let mut signature_valid = None;

    if installed {
        let f = File::open(&asi_path)?;
        let mut bytes = Vec::new();
        f.take(MAX_ASI_BYTES.saturating_add(1))
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_ASI_BYTES {
            return Err(InstallerError::AsiTooLarge);
        }
        blake3_hex = Some(blake3::hash(&bytes).to_hex().to_string());
        if sig_path.is_file()
            && let Ok(sig) = AsiReleaseSignature::load_json(&sig_path)
        {
            version = Some(sig.version.clone());
            if let Some(pk_hex) = expected_pubkey_hex {
                let expected_pk = decode_ed25519_pubkey_hex(pk_hex.trim())
                    .ok_or(InstallerError::InvalidPublicKeyHex)?;
                signature_valid =
                    Some(verify_asi_bytes(&bytes, ASI_FILENAME, None, &sig, &expected_pk).is_ok());
            }
        }
    }

    Ok(InstallStatus {
        installed,
        marker_present,
        data_mp_present,
        sp_data_present,
        version,
        blake3_hex,
        signature_valid,
    })
}

/// Fetches an update manifest JSON from an `http://` URL, cryptographically verifies its Ed25519
/// signature over the canonical release transcript (enforcing `expected_pubkey_hex` when pinned),
/// and compares semantic versions.
///
/// Rejects `file://` URLs by default; use [`check_update_from_local_file`] for explicit offline checks.
pub fn check_update_from_url(
    manifest_url: &str,
    current_version: &str,
    expected_pubkey_hex: Option<&str>,
) -> Result<UpdateCheckResult, InstallerError> {
    let raw = if manifest_url.starts_with("http://") {
        fetch_http_get(manifest_url)?
    } else if manifest_url.starts_with("https://") {
        return Err(InstallerError::Manifest(
            "HTTPS requires an external TLS terminator or explicit local manifest file in offline zero-dep mode"
                .to_owned(),
        ));
    } else if manifest_url.starts_with("file://") {
        return Err(InstallerError::Manifest(
            "file:// URLs are forbidden in check_update_from_url; pass a local path to check_update_from_local_file"
                .to_owned(),
        ));
    } else {
        return Err(InstallerError::Manifest(
            "manifest URL must start with http://".to_owned(),
        ));
    };

    verify_and_compare_update_manifest(&raw, current_version, expected_pubkey_hex)
}

/// Loads and cryptographically verifies an update manifest JSON from an explicit local file path
/// (bounded read, rejects symlinks/reparse points).
pub fn check_update_from_local_file(
    path: &Path,
    current_version: &str,
    expected_pubkey_hex: Option<&str>,
) -> Result<UpdateCheckResult, InstallerError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| InstallerError::Manifest(format!("cannot inspect manifest file: {e}")))?;
    if is_symlink_or_reparse_point(&meta) || !meta.is_file() {
        return Err(InstallerError::Manifest(
            "manifest path must be a regular non-symlink file".to_owned(),
        ));
    }
    let file = File::open(path)
        .map_err(|e| InstallerError::Manifest(format!("cannot open manifest file: {e}")))?;
    let mut raw_bytes = Vec::new();
    file.take((MAX_MANIFEST_HTTP_BYTES + 1) as u64)
        .read_to_end(&mut raw_bytes)?;
    if raw_bytes.len() > MAX_MANIFEST_HTTP_BYTES {
        return Err(InstallerError::Manifest(
            "manifest file exceeds maximum size".to_owned(),
        ));
    }
    let raw = String::from_utf8(raw_bytes)
        .map_err(|_| InstallerError::Manifest("manifest file is not valid UTF-8".to_owned()))?;
    verify_and_compare_update_manifest(&raw, current_version, expected_pubkey_hex)
}

fn verify_and_compare_update_manifest(
    raw: &str,
    current_version: &str,
    expected_pubkey_hex: Option<&str>,
) -> Result<UpdateCheckResult, InstallerError> {
    let manifest = parse_update_manifest_json(raw)?;
    if manifest.filename != ASI_FILENAME {
        return Err(InstallerError::Manifest(format!(
            "unexpected manifest filename '{}' (expected '{ASI_FILENAME}')",
            manifest.filename
        )));
    }
    let declared_pk = decode_ed25519_pubkey_hex(&manifest.signer_pubkey_hex)
        .ok_or_else(|| InstallerError::Manifest("invalid signer_pubkey_hex".to_owned()))?;
    // lib-01: never verify against the key the manifest declares for itself. Without an
    // explicit pin, fall back to the built-in official release key.
    let pk_hex = expected_pubkey_hex.unwrap_or(OFFICIAL_RELEASE_PUBKEY_HEX);
    let verify_pk =
        decode_ed25519_pubkey_hex(pk_hex.trim()).ok_or(InstallerError::InvalidPublicKeyHex)?;
    if blake3::Hash::from_bytes(verify_pk) != blake3::Hash::from_bytes(declared_pk) {
        return Err(InstallerError::Manifest(format!(
            "manifest signer public key mismatch: expected {}, got {}",
            encode_ed25519_pubkey_hex(&verify_pk),
            manifest.signer_pubkey_hex
        )));
    }

    // Cryptographically verify Ed25519 signature over the canonical domain-separated release transcript!
    let digest_bytes = decode_hex_fixed::<32>(&manifest.blake3_hex)
        .ok_or_else(|| InstallerError::Manifest("invalid blake3_hex".to_owned()))?;
    let sig_bytes = decode_hex_fixed::<64>(&manifest.signature_hex)
        .ok_or_else(|| InstallerError::Manifest("invalid signature_hex".to_owned()))?;
    let transcript = asi_release_transcript(&manifest.version, &manifest.filename, &digest_bytes);
    if !verify_ed25519_strict(&verify_pk, &transcript, &sig_bytes) {
        return Err(InstallerError::SignatureVerification(
            AsiSignError::InvalidSignature,
        ));
    }

    let update_available = compare_semver(&manifest.version, current_version) == Ordering::Greater;
    Ok(UpdateCheckResult {
        current_version: current_version.to_owned(),
        latest_version: manifest.version.clone(),
        update_available,
        manifest,
    })
}

fn decode_hex_fixed<const N: usize>(hex: &str) -> Option<[u8; N]> {
    if hex.len() != N * 2 {
        return None;
    }
    let b = hex.as_bytes();
    let mut out = [0u8; N];
    for i in 0..N {
        let hi = match b[i * 2] {
            b'0'..=b'9' => b[i * 2] - b'0',
            b'a'..=b'f' => b[i * 2] - b'a' + 10,
            b'A'..=b'F' => b[i * 2] - b'A' + 10,
            _ => return None,
        };
        let lo = match b[i * 2 + 1] {
            b'0'..=b'9' => b[i * 2 + 1] - b'0',
            b'a'..=b'f' => b[i * 2 + 1] - b'a' + 10,
            b'A'..=b'F' => b[i * 2 + 1] - b'A' + 10,
            _ => return None,
        };
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

/// Parses an update manifest JSON (compatible with `AsiReleaseSignature` plus optional `download_url`).
pub fn parse_update_manifest_json(raw: &str) -> Result<UpdateManifest, InstallerError> {
    if raw.len() > MAX_MANIFEST_HTTP_BYTES {
        return Err(InstallerError::Manifest(
            "manifest JSON exceeds size limit".to_owned(),
        ));
    }
    let fields = parse_flat_json_strings(raw)?;
    let req = |k: &str| -> Result<String, InstallerError> {
        fields
            .get(k)
            .cloned()
            .filter(|v| !v.is_empty())
            .ok_or_else(|| InstallerError::Manifest(format!("missing required field '{k}'")))
    };
    let version = req("version")?;
    let filename = req("filename")?;
    let blake3_hex = req("blake3_hex")?.to_ascii_lowercase();
    let signer_pubkey_hex = req("signer_pubkey_hex")?.to_ascii_lowercase();
    let signature_hex = req("signature_hex")?.to_ascii_lowercase();
    let download_url = fields
        .get("download_url")
        .cloned()
        .filter(|s| !s.is_empty());

    // Validate cryptographic hex field lengths via AsiReleaseSignature::from_json.
    let sidecar_only = format!(
        r#"{{"version":"{}","filename":"{}","blake3_hex":"{}","signer_pubkey_hex":"{}","signature_hex":"{}"}}"#,
        escape_json(&version),
        escape_json(&filename),
        escape_json(&blake3_hex),
        escape_json(&signer_pubkey_hex),
        escape_json(&signature_hex),
    );
    let _ = AsiReleaseSignature::from_json(&sidecar_only)?;

    if let Some(ref url) = download_url
        && !url.starts_with("http://")
        && !url.starts_with("https://")
    {
        return Err(InstallerError::Manifest(
            "download_url must use http:// or https://".to_owned(),
        ));
    }

    Ok(UpdateManifest {
        version,
        filename,
        blake3_hex,
        signer_pubkey_hex,
        signature_hex,
        download_url,
    })
}

/// Deterministic semantic version comparison (`major.minor.patch`, ignoring optional leading `v`).
pub fn compare_semver(a: &str, b: &str) -> Ordering {
    let parse = |s: &str| -> (u64, u64, u64, String) {
        let trimmed = s.trim().strip_prefix('v').unwrap_or(s.trim());
        let (core, pre) = match trimmed.split_once('-') {
            Some((c, p)) => (c, p.to_owned()),
            None => (trimmed, String::new()),
        };
        let mut parts = core.split('.');
        let maj = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
        let min = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
        let pat = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
        (maj, min, pat, pre)
    };
    let (a_maj, a_min, a_pat, a_pre) = parse(a);
    let (b_maj, b_min, b_pat, b_pre) = parse(b);
    a_maj
        .cmp(&b_maj)
        .then_with(|| a_min.cmp(&b_min))
        .then_with(|| a_pat.cmp(&b_pat))
        .then_with(|| match (a_pre.is_empty(), b_pre.is_empty()) {
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            _ => a_pre.cmp(&b_pre),
        })
}

/// Computes a deterministic BLAKE3 digest over every file path and byte inside `dir`.
/// Used to verify singleplayer `data/` remains 100% untouched.
pub fn hash_directory_tree_blake3(dir: &Path) -> io::Result<String> {
    let mut files = Vec::new();
    collect_files_recursive(dir, dir, &mut files)?;
    files.sort();
    let mut hasher = blake3::Hasher::new();
    for rel in files {
        let norm = rel.to_string_lossy().replace('\\', "/");
        hasher.update(&(norm.len() as u32).to_le_bytes());
        hasher.update(norm.as_bytes());
        let full = dir.join(&rel);
        let mut f = File::open(&full)?;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn collect_files_recursive(root: &Path, cur: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(cur)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_files_recursive(root, &path, out)?;
        } else if path.is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            out.push(rel.to_path_buf());
        }
    }
    Ok(())
}

pub(crate) fn validate_target_dir(dir: &Path) -> Result<(), InstallerError> {
    if !dir.is_dir() {
        return Err(InstallerError::InvalidTargetDir(dir.to_path_buf()));
    }
    // SP isolation: the target must never be (or sit inside) the original game install
    // (`game_scarlett_master.exe` / `Leonardo\game`) nor be the Singleplayer `data\` folder.
    // Checked on both the given and the canonical path so junctions cannot bypass it.
    let canon = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    for path in [dir, canon.as_path()] {
        let segs: Vec<String> = path
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(
                    s.to_string_lossy()
                        .trim_end_matches(['.', ' '])
                        .to_ascii_lowercase(),
                ),
                _ => None,
            })
            .collect();
        let in_game_install = segs.windows(2).any(|w| w[0] == "leonardo" && w[1] == "game")
            || path
                .ancestors()
                .filter(|a| !a.as_os_str().is_empty())
                .any(|a| a.join("game_scarlett_master.exe").is_file());
        if in_game_install || segs.last().is_some_and(|s| s == SP_DATA_SUBDIR) {
            return Err(InstallerError::UnsafePath(format!(
                "refusing Singleplayer game install or data\\ folder as target: {}",
                dir.display()
            )));
        }
    }
    Ok(())
}

pub(crate) fn ensure_outside_sp_data(
    target_dir: &Path,
    candidate: &Path,
) -> Result<(), InstallerError> {
    let rel = candidate
        .strip_prefix(target_dir)
        .map_err(|_| InstallerError::UnsafePath(candidate.display().to_string()))?;
    let mut comps = rel.components();
    match comps.next() {
        Some(Component::Normal(first)) if first.eq_ignore_ascii_case(SP_DATA_SUBDIR) => {
            return Err(InstallerError::UnsafePath(
                "refusing to write inside singleplayer data/ directory".to_owned(),
            ));
        }
        Some(Component::Normal(_)) => {
            for c in comps {
                if !matches!(c, Component::Normal(_)) {
                    return Err(InstallerError::UnsafePath(candidate.display().to_string()));
                }
            }
        }
        _ => return Err(InstallerError::UnsafePath(candidate.display().to_string())),
    }

    // Walk every ancestor from `target_dir` down to `candidate` using `symlink_metadata`,
    // rejecting symlinks and Windows NTFS junctions/reparse points so `mods/` or `data-mp/`
    // can never be redirected into singleplayer `data/` or arbitrary system directories.
    let canon_target = fs::canonicalize(target_dir)
        .map_err(|_| InstallerError::InvalidTargetDir(target_dir.to_path_buf()))?;
    let sp_data_path = target_dir.join(SP_DATA_SUBDIR);
    let canon_sp_data =
        fs::canonicalize(&sp_data_path).unwrap_or_else(|_| canon_target.join(SP_DATA_SUBDIR));

    let mut cur = target_dir.to_path_buf();
    let mut deepest_existing = canon_target.clone();
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            return Err(InstallerError::UnsafePath(candidate.display().to_string()));
        };
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_symlink_or_reparse_point(&meta) {
                    return Err(InstallerError::UnsafePath(format!(
                        "refusing symlink or junction at '{}'",
                        cur.display()
                    )));
                }
                let canon_cur = fs::canonicalize(&cur)
                    .map_err(|_| InstallerError::UnsafePath(cur.display().to_string()))?;
                if !canon_cur.starts_with(&canon_target) || canon_cur.starts_with(&canon_sp_data) {
                    return Err(InstallerError::UnsafePath(format!(
                        "resolved path '{}' escapes target confinement or enters SP data/",
                        canon_cur.display()
                    )));
                }
                deepest_existing = canon_cur;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(_) => return Err(InstallerError::UnsafePath(cur.display().to_string())),
        }
    }
    if !deepest_existing.starts_with(&canon_target) || deepest_existing.starts_with(&canon_sp_data)
    {
        return Err(InstallerError::UnsafePath(candidate.display().to_string()));
    }
    Ok(())
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let pid = std::process::id();
    let seq = TMP_WRITE_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let base_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("installer");
    let tmp_name = format!("{base_name}.tmp.{pid}.{seq}.{nanos:x}");
    let tmp_path = path.with_file_name(tmp_name);

    // `create_new(true)` guarantees we NEVER follow a pre-planted symlink at `tmp_path`!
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

    if let Ok(existing_meta) = fs::symlink_metadata(path)
        && is_symlink_or_reparse_point(&existing_meta)
    {
        let _ = fs::remove_file(&tmp_path);
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing to overwrite symlink or reparse point",
        ));
    }

    if fs::rename(&tmp_path, path).is_err() {
        let backup_path = path.with_file_name(format!("{base_name}.bak.{pid}.{seq}"));
        if fs::rename(path, &backup_path).is_ok() {
            match fs::rename(&tmp_path, path) {
                Ok(()) => {
                    let _ = fs::remove_file(&backup_path);
                }
                Err(err) => {
                    let _ = fs::rename(&backup_path, path);
                    let _ = fs::remove_file(&tmp_path);
                    return Err(err);
                }
            }
        } else {
            let _ = fs::remove_file(path);
            if let Err(err) = fs::rename(&tmp_path, path) {
                let _ = fs::remove_file(&tmp_path);
                return Err(err);
            }
        }
    }
    Ok(())
}

fn remove_file_if_exists(path: &Path) -> io::Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn is_dir_empty(dir: &Path) -> io::Result<bool> {
    Ok(fs::read_dir(dir)?.next().is_none())
}

fn fetch_http_get(url: &str) -> Result<String, InstallerError> {
    if url
        .bytes()
        .any(|b| b < 0x20 || b == 0x7f || b.is_ascii_whitespace())
    {
        return Err(InstallerError::Manifest(
            "invalid control or whitespace character in manifest URL".to_owned(),
        ));
    }
    let stripped = url
        .strip_prefix("http://")
        .ok_or_else(|| InstallerError::Manifest("expected http:// URL".to_owned()))?;
    let (host_port_raw, path) = match stripped.split_once('/') {
        Some((h, p)) => (h, format!("/{p}")),
        None => (stripped, "/".to_owned()),
    };
    if host_port_raw.is_empty()
        || host_port_raw.contains('@')
        || host_port_raw.contains('?')
        || host_port_raw.contains('#')
        || path.contains('\r')
        || path.contains('\n')
    {
        return Err(InstallerError::Manifest("invalid manifest URL".to_owned()));
    }
    let host_port = if let Some(after_open) = host_port_raw.strip_prefix('[') {
        let Some((ipv6, tail)) = after_open.split_once(']') else {
            return Err(InstallerError::Manifest(
                "invalid IPv6 manifest URL".to_owned(),
            ));
        };
        if ipv6.is_empty() {
            return Err(InstallerError::Manifest(
                "empty IPv6 host in manifest URL".to_owned(),
            ));
        }
        if tail.is_empty() {
            format!("[{ipv6}]:80")
        } else if let Some(port_str) = tail.strip_prefix(':') {
            let port = port_str
                .parse::<u16>()
                .ok()
                .filter(|&p| p != 0)
                .ok_or_else(|| InstallerError::Manifest("invalid manifest URL port".to_owned()))?;
            format!("[{ipv6}]:{port}")
        } else {
            return Err(InstallerError::Manifest(
                "invalid IPv6 manifest URL".to_owned(),
            ));
        }
    } else if let Some((host, port_str)) = host_port_raw.rsplit_once(':') {
        if host.is_empty() || host.contains(':') {
            return Err(InstallerError::Manifest(
                "invalid manifest URL host".to_owned(),
            ));
        }
        let port = port_str
            .parse::<u16>()
            .ok()
            .filter(|&p| p != 0)
            .ok_or_else(|| InstallerError::Manifest("invalid manifest URL port".to_owned()))?;
        format!("{host}:{port}")
    } else {
        format!("{host_port_raw}:80")
    };
    let addr = host_port
        .to_socket_addrs()
        .map_err(|e| InstallerError::Manifest(format!("DNS resolve failed: {e}")))?
        .next()
        .ok_or_else(|| InstallerError::Manifest("unable to resolve manifest host".to_owned()))?;

    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| InstallerError::Manifest(format!("connect failed: {e}")))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_port}\r\nUser-Agent: AmericasM-Setup/0.1\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes())?;

    let mut raw = Vec::new();
    let mut limited = stream.take((MAX_MANIFEST_HTTP_BYTES + 4096) as u64);
    limited.read_to_end(&mut raw)?;

    let hdr_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| InstallerError::Manifest("malformed HTTP response".to_owned()))?;
    let head = std::str::from_utf8(&raw[..hdr_end])
        .map_err(|_| InstallerError::Manifest("non-UTF8 HTTP headers".to_owned()))?;
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| InstallerError::Manifest("missing HTTP status".to_owned()))?;
    if status != 200 {
        return Err(InstallerError::Manifest(format!(
            "manifest server returned HTTP {status}"
        )));
    }
    let body = &raw[hdr_end + 4..];
    if body.len() > MAX_MANIFEST_HTTP_BYTES {
        return Err(InstallerError::Manifest(
            "manifest body exceeds size limit".to_owned(),
        ));
    }
    String::from_utf8(body.to_vec())
        .map_err(|_| InstallerError::Manifest("manifest body is not valid UTF-8".to_owned()))
}

pub(crate) fn parse_flat_json_strings(raw: &str) -> Result<BTreeMap<String, String>, InstallerError> {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let skip_ws = |idx: &mut usize| {
        while *idx < len && bytes[*idx].is_ascii_whitespace() {
            *idx += 1;
        }
    };
    skip_ws(&mut i);
    if i >= len || bytes[i] != b'{' {
        return Err(InstallerError::Manifest("expected JSON object".to_owned()));
    }
    i += 1;
    let mut map = BTreeMap::new();
    loop {
        skip_ws(&mut i);
        if i >= len {
            return Err(InstallerError::Manifest(
                "unterminated JSON object".to_owned(),
            ));
        }
        if bytes[i] == b'}' {
            i += 1;
            skip_ws(&mut i);
            if i != len {
                return Err(InstallerError::Manifest(
                    "trailing bytes after JSON".to_owned(),
                ));
            }
            return Ok(map);
        }
        let (key, next) = parse_json_string(raw, i)?;
        i = next;
        skip_ws(&mut i);
        if i >= len || bytes[i] != b':' {
            return Err(InstallerError::Manifest("expected ':' in JSON".to_owned()));
        }
        i += 1;
        skip_ws(&mut i);
        let (val, next) = parse_json_string(raw, i)?;
        i = next;
        if map.insert(key.clone(), val).is_some() {
            return Err(InstallerError::Manifest(format!(
                "duplicate JSON key '{key}'"
            )));
        }
        skip_ws(&mut i);
        if i < len && bytes[i] == b',' {
            i += 1;
        } else if i < len && bytes[i] == b'}' {
            continue;
        } else {
            return Err(InstallerError::Manifest(
                "expected ',' or '}' in JSON".to_owned(),
            ));
        }
    }
}

fn parse_json_string(raw: &str, start: usize) -> Result<(String, usize), InstallerError> {
    let bytes = raw.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return Err(InstallerError::Manifest("expected JSON string".to_owned()));
    }
    let mut i = start + 1;
    let mut out = String::new();
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Ok((out, i + 1)),
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    return Err(InstallerError::Manifest("unterminated escape".to_owned()));
                }
                match bytes[i] {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    _ => {
                        return Err(InstallerError::Manifest(
                            "unsupported JSON escape".to_owned(),
                        ));
                    }
                }
                i += 1;
            }
            b if b < 0x20 => {
                return Err(InstallerError::Manifest(
                    "unescaped control character in JSON".to_owned(),
                ));
            }
            _ => {
                let ch = raw[i..]
                    .chars()
                    .next()
                    .ok_or_else(|| InstallerError::Manifest("invalid UTF-8".to_owned()))?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    Err(InstallerError::Manifest(
        "unterminated JSON string".to_owned(),
    ))
}

pub(crate) fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}
