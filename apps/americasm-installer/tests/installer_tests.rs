use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use americasm_installer::{
    ASI_FILENAME, ASI_SIDECAR_FILENAME, DATA_MP_SUBDIR, ENABLED_MARKER_FILENAME,
    GITHUB_API_ALLOWED_HOSTS, GITHUB_ASSET_ALLOWED_HOSTS, INSTALL_RECEIPT_FILENAME, InstallRequest,
    InstallerError, MODS_SUBDIR, SETUP_EXE_FILENAME, SIGNATURES_TOML_FILENAME, SP_DATA_SUBDIR,
    StagedUpdatePayload, VERSION_FILENAME, apply_verified_staged_update, check_update_from_url,
    cleanup_stale_old_files, compare_semver, hash_directory_tree_blake3, inspect_install,
    install_verified, parse_github_release_json, read_installed_version, uninstall,
    validate_allowed_https_url,
};
use americasm_proto::{
    PlayerIdentity, encode_ed25519_pubkey_hex, sign_asi_bytes, verify_asi_file_with_sidecar,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn fresh_temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "americasm_installer_{label}_{}_{}",
        std::process::id(),
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn seed_sp_data_dir(target: &Path) -> String {
    let sp_data = target.join(SP_DATA_SUBDIR);
    fs::create_dir_all(sp_data.join("saves")).unwrap();
    fs::write(
        sp_data.join("campaign.bin"),
        b"SINGLEPLAYER-CAMPAIGN-DATA-0123456789",
    )
    .unwrap();
    fs::write(
        sp_data.join("saves").join("slot1.sav"),
        b"SP-SAVE-SLOT-1-DO-NOT-TOUCH",
    )
    .unwrap();
    hash_directory_tree_blake3(&sp_data).expect("hash sp data")
}

#[test]
fn valid_verified_install_preserves_sp_data_blake3_and_clean_uninstall() {
    let root = fresh_temp_dir("valid_install");
    let staging = root.join("release");
    let target = root.join("host_runtime");
    fs::create_dir_all(&staging).unwrap();
    fs::create_dir_all(&target).unwrap();

    // Seed singleplayer data/ and capture its cryptographic BLAKE3 tree hash.
    let sp_hash_before = seed_sp_data_dir(&target);

    // Also add an unrelated user mod in mods/ to prove uninstall preserves other mods.
    fs::create_dir_all(target.join(MODS_SUBDIR)).unwrap();
    fs::write(
        target.join(MODS_SUBDIR).join("user_camera.asi"),
        b"USER-MOD",
    )
    .unwrap();

    // Sign a mock release binary with Ed25519 + BLAKE3.
    let signer = PlayerIdentity::generate().unwrap();
    let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
    let asi_bytes = b"MZ\x90\x00AMERICASM-VERIFIED-TEST-MODULE-PAYLOAD-V1";
    let asi_src = staging.join(ASI_FILENAME);
    let sig_src = staging.join(ASI_SIDECAR_FILENAME);
    fs::write(&asi_src, asi_bytes).unwrap();
    let sig = sign_asi_bytes(asi_bytes, ASI_FILENAME, "0.2.0", &signer).unwrap();
    sig.save_json(&sig_src).unwrap();

    // 1. Verified install succeeds.
    let receipt = install_verified(&InstallRequest {
        target_dir: target.clone(),
        asi_path: asi_src,
        sig_path: sig_src,
        expected_pubkey_hex: pubkey_hex.clone(),
        expected_version: Some("0.2.0".to_owned()),
    })
    .expect("verified install must succeed");

    assert_eq!(receipt.version, "0.2.0");
    assert_eq!(receipt.filename, ASI_FILENAME);
    assert!(receipt.installed_asi_path.is_file());
    assert!(receipt.installed_sig_path.is_file());
    assert!(receipt.marker_path.is_file());
    assert!(receipt.data_mp_dir.is_dir());
    assert!(receipt.data_mp_dir.join(INSTALL_RECEIPT_FILENAME).is_file());

    // Installed artifact re-verifies cleanly via americasm_proto::verify_asi_file_with_sidecar.
    let verified_sig = verify_asi_file_with_sidecar(
        &receipt.installed_asi_path,
        Some(&receipt.installed_sig_path),
        Some("0.2.0"),
        &signer.verifying_key_bytes(),
    )
    .expect("installed .asi must pass strict Ed25519 verification");
    assert_eq!(verified_sig.version, "0.2.0");

    // Status check confirms healthy verified install.
    let status = inspect_install(&target, Some(&pubkey_hex)).unwrap();
    assert!(status.installed);
    assert!(status.marker_present);
    assert!(status.data_mp_present);
    assert!(status.sp_data_present);
    assert_eq!(status.version.as_deref(), Some("0.2.0"));
    assert_eq!(status.signature_valid, Some(true));

    // SP data/ BLAKE3 tree hash is IDENTICAL after install!
    let sp_hash_after_install = hash_directory_tree_blake3(&target.join(SP_DATA_SUBDIR)).unwrap();
    assert_eq!(
        sp_hash_before, sp_hash_after_install,
        "SP data/ MUST NEVER be modified by installer"
    );

    // 2. Clean uninstall removes AmericasM files, preserves user_camera.asi, and leaves SP data/ untouched.
    let report = uninstall(&target, true).expect("uninstall must succeed");
    assert!(report.removed_asi);
    assert!(report.removed_sig);
    assert!(report.removed_marker);
    assert!(report.removed_data_mp);
    assert!(
        !report.removed_empty_mods_dir,
        "mods/ still holds user_camera.asi"
    );
    assert!(!target.join(MODS_SUBDIR).join(ASI_FILENAME).exists());
    assert!(!target.join(ENABLED_MARKER_FILENAME).exists());
    assert!(!target.join(DATA_MP_SUBDIR).exists());
    assert!(target.join(MODS_SUBDIR).join("user_camera.asi").is_file());

    let sp_hash_after_uninstall = hash_directory_tree_blake3(&target.join(SP_DATA_SUBDIR)).unwrap();
    assert_eq!(
        sp_hash_before, sp_hash_after_uninstall,
        "SP data/ MUST NEVER be modified by uninstall"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn tampered_asi_wrong_pubkey_and_wrong_version_rejected_before_any_write() {
    let root = fresh_temp_dir("tamper_reject");
    let staging = root.join("release");
    let target = root.join("host_runtime");
    fs::create_dir_all(&staging).unwrap();
    fs::create_dir_all(&target).unwrap();
    let sp_hash_before = seed_sp_data_dir(&target);

    let signer = PlayerIdentity::generate().unwrap();
    let other_key = PlayerIdentity::generate().unwrap();
    let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
    let wrong_pubkey_hex = encode_ed25519_pubkey_hex(&other_key.verifying_key_bytes());

    let orig_bytes = b"MZ\x90\x00LEGIT-SIGNED-BINARY-CONTENT";
    let mut tampered_bytes = orig_bytes.to_vec();
    tampered_bytes[12] ^= 0x01; // 1-bit flip!

    let legit_asi = staging.join("legit.asi");
    let tampered_asi = staging.join("tampered.asi");
    let sig_path = staging.join(ASI_SIDECAR_FILENAME);
    fs::write(&legit_asi, orig_bytes).unwrap();
    fs::write(&tampered_asi, &tampered_bytes).unwrap();
    let sig = sign_asi_bytes(orig_bytes, ASI_FILENAME, "0.2.0", &signer).unwrap();
    sig.save_json(&sig_path).unwrap();

    // 1. 1-bit tampered .asi -> rejected!
    let err = install_verified(&InstallRequest {
        target_dir: target.clone(),
        asi_path: tampered_asi,
        sig_path: sig_path.clone(),
        expected_pubkey_hex: pubkey_hex.clone(),
        expected_version: None,
    })
    .unwrap_err();
    assert!(matches!(err, InstallerError::SignatureVerification(_)));

    // 2. Wrong expected public key -> rejected!
    let err = install_verified(&InstallRequest {
        target_dir: target.clone(),
        asi_path: legit_asi.clone(),
        sig_path: sig_path.clone(),
        expected_pubkey_hex: wrong_pubkey_hex,
        expected_version: None,
    })
    .unwrap_err();
    assert!(matches!(err, InstallerError::SignatureVerification(_)));

    // 3. Wrong pinned version -> rejected!
    let err = install_verified(&InstallRequest {
        target_dir: target.clone(),
        asi_path: legit_asi,
        sig_path,
        expected_pubkey_hex: pubkey_hex,
        expected_version: Some("0.9.9".to_owned()),
    })
    .unwrap_err();
    assert!(matches!(err, InstallerError::SignatureVerification(_)));

    // ZERO artifacts were created inside target_dir on any failed attempt!
    assert!(!target.join(MODS_SUBDIR).exists());
    assert!(!target.join(ENABLED_MARKER_FILENAME).exists());
    assert!(!target.join(DATA_MP_SUBDIR).exists());
    let sp_hash_after = hash_directory_tree_blake3(&target.join(SP_DATA_SUBDIR)).unwrap();
    assert_eq!(sp_hash_before, sp_hash_after);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn check_update_from_http_manifest_enforces_pubkey_and_semver() {
    let signer = PlayerIdentity::generate().unwrap();
    let wrong_signer = PlayerIdentity::generate().unwrap();
    let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
    let wrong_pubkey_hex = encode_ed25519_pubkey_hex(&wrong_signer.verifying_key_bytes());

    let sig = sign_asi_bytes(b"NEW-RELEASE-BYTES", ASI_FILENAME, "0.3.1", &signer).unwrap();
    let manifest_json = format!(
        r#"{{"version":"{}","filename":"{}","blake3_hex":"{}","signer_pubkey_hex":"{}","signature_hex":"{}","download_url":"https://releases.americasm.example/0.3.1/americasm.asi"}}"#,
        sig.version, sig.filename, sig.blake3_hex, sig.signer_pubkey_hex, sig.signature_hex
    );

    // Serve manifest over local HTTP/1.1 listener (accepts 3 requests).
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock manifest server");
    let addr = listener.local_addr().unwrap();
    let body_clone = manifest_json.clone();
    let srv = thread::spawn(move || {
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body_clone.len(),
                body_clone
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let url = format!("http://{addr}/latest.json");

    // 1. Newer version available (0.3.1 > 0.2.0) with matching pinned pubkey
    let res = check_update_from_url(&url, "0.2.0", Some(&pubkey_hex)).unwrap();
    assert!(res.update_available);
    assert_eq!(res.latest_version, "0.3.1");
    assert_eq!(res.manifest.blake3_hex, sig.blake3_hex);

    // 2. Already up-to-date (0.3.1 == 0.3.1)
    let res_same = check_update_from_url(&url, "0.3.1", Some(&pubkey_hex)).unwrap();
    assert!(!res_same.update_available);

    // 3. Mismatched pinned pubkey -> rejected!
    let err = check_update_from_url(&url, "0.2.0", Some(&wrong_pubkey_hex)).unwrap_err();
    assert!(matches!(err, InstallerError::Manifest(_)));

    srv.join().unwrap();

    // Semver ordering sanity checks
    assert_eq!(
        compare_semver("1.0.0", "0.9.9"),
        std::cmp::Ordering::Greater
    );
    assert_eq!(compare_semver("v0.2.0", "0.2.0"), std::cmp::Ordering::Equal);
    assert_eq!(
        compare_semver("0.2.0-rc1", "0.2.0"),
        std::cmp::Ordering::Less
    );
}

#[test]
fn cli_binary_install_status_and_uninstall_end_to_end() {
    let root = fresh_temp_dir("cli_e2e");
    let staging = root.join("pkg");
    let target = root.join("runtime");
    fs::create_dir_all(&staging).unwrap();
    fs::create_dir_all(&target).unwrap();
    let sp_hash_before = seed_sp_data_dir(&target);

    let signer = PlayerIdentity::generate().unwrap();
    let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
    let payload = b"MZ\x90\x00CLI-E2E-SIGNED-MODULE";
    let asi_src = staging.join(ASI_FILENAME);
    let sig_src = staging.join(ASI_SIDECAR_FILENAME);
    fs::write(&asi_src, payload).unwrap();
    sign_asi_bytes(payload, ASI_FILENAME, "0.4.0", &signer)
        .unwrap()
        .save_json(&sig_src)
        .unwrap();

    let exe = env!("CARGO_BIN_EXE_AmericasM-Setup");

    // Install via CLI
    let out = Command::new(exe)
        .args([
            "install",
            "--target",
            target.to_str().unwrap(),
            "--asi",
            asi_src.to_str().unwrap(),
            "--sig",
            sig_src.to_str().unwrap(),
            "--pubkey",
            &pubkey_hex,
        ])
        .output()
        .expect("run install");
    assert!(
        out.status.success(),
        "install failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("AmericasM 0.4.0 installed and verified!")
    );

    // Status via CLI
    let st = Command::new(exe)
        .args([
            "status",
            "--target",
            target.to_str().unwrap(),
            "--pubkey",
            &pubkey_hex,
        ])
        .output()
        .expect("run status");
    assert!(st.status.success());
    let st_out = String::from_utf8_lossy(&st.stdout);
    assert!(st_out.contains("Installed:          true"));
    assert!(st_out.contains("Signature valid:    true"));

    // Uninstall via CLI
    let un = Command::new(exe)
        .args([
            "uninstall",
            "--target",
            target.to_str().unwrap(),
            "--purge-data-mp",
        ])
        .output()
        .expect("run uninstall");
    assert!(un.status.success());
    assert!(!target.join(MODS_SUBDIR).exists());
    assert!(!target.join(ENABLED_MARKER_FILENAME).exists());
    assert!(!target.join(DATA_MP_SUBDIR).exists());

    let sp_hash_after = hash_directory_tree_blake3(&target.join(SP_DATA_SUBDIR)).unwrap();
    assert_eq!(sp_hash_before, sp_hash_after);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn sec18_update_manifest_forged_signature_crlf_and_file_url_rejected() {
    let signer = PlayerIdentity::generate().unwrap();
    let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
    let sig = sign_asi_bytes(b"LEGIT-RELEASE", ASI_FILENAME, "0.3.1", &signer).unwrap();

    // 1. Tampered version with same signer_pubkey_hex and stale signature_hex MUST fail cryptographic verify!
    let forged_manifest = format!(
        r#"{{"version":"9.9.9","filename":"{}","blake3_hex":"{}","signer_pubkey_hex":"{}","signature_hex":"{}","download_url":"https://evil.tld/americasm.asi"}}"#,
        sig.filename, sig.blake3_hex, sig.signer_pubkey_hex, sig.signature_hex
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut req_buf = [0u8; 512];
        let _ = stream.read(&mut req_buf);
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            forged_manifest.len(),
            forged_manifest
        );
        let _ = stream.write_all(resp.as_bytes());
    });
    let err = check_update_from_url(
        &format!("http://{addr}/latest.json"),
        "0.2.0",
        Some(&pubkey_hex),
    )
    .unwrap_err();
    srv.join().unwrap();
    assert!(
        matches!(err, InstallerError::SignatureVerification(_)),
        "expected SignatureVerification for forged manifest, got {err:?}"
    );

    // 2. Host CRLF injection and file:// scheme MUST be rejected!
    assert!(matches!(
        check_update_from_url(
            "http://127.0.0.1:80\r\nX-Inject: 1/latest.json",
            "0.2.0",
            None
        ),
        Err(InstallerError::Manifest(_))
    ));
    assert!(matches!(
        check_update_from_url("file:///C:/Windows/win.ini", "0.2.0", None),
        Err(InstallerError::Manifest(_))
    ));

    // 3. Explicit local file check succeeds ONLY when cryptographically signed!
    let dir = fresh_temp_dir("sec18_local_manifest");
    let local_manifest = dir.join("latest.json");
    let valid_json = format!(
        r#"{{"version":"{}","filename":"{}","blake3_hex":"{}","signer_pubkey_hex":"{}","signature_hex":"{}"}}"#,
        sig.version, sig.filename, sig.blake3_hex, sig.signer_pubkey_hex, sig.signature_hex
    );
    fs::write(&local_manifest, &valid_json).unwrap();
    let res = americasm_installer::check_update_from_local_file(
        &local_manifest,
        "0.2.0",
        Some(&pubkey_hex),
    )
    .expect("signed local manifest verifies");
    assert!(res.update_available);
    assert_eq!(res.latest_version, "0.3.1");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn auto_updater_semver_https_allowlist_and_github_release_json_parser() {
    // 1. SemVer ordering (`1.0.0 < 1.0.1 < 1.1.0`, leading `v`, prereleases).
    assert_eq!(compare_semver("1.0.0", "1.0.1"), std::cmp::Ordering::Less);
    assert_eq!(compare_semver("1.0.1", "1.1.0"), std::cmp::Ordering::Less);
    assert_eq!(
        compare_semver("v1.1.0", "1.0.1"),
        std::cmp::Ordering::Greater
    );
    assert_eq!(compare_semver("v1.1.0", "1.1.0"), std::cmp::Ordering::Equal);

    // 2. Strict HTTPS download host allowlist accepts GitHub HTTPS hosts ONLY.
    assert!(
        validate_allowed_https_url(
            "https://api.github.com/repos/Vonsek/AmericasM/releases/latest",
            GITHUB_API_ALLOWED_HOSTS
        )
        .is_ok()
    );
    assert!(
        validate_allowed_https_url(
            "https://github.com/Vonsek/AmericasM/releases/download/v1.1.0/americasm.asi",
            GITHUB_ASSET_ALLOWED_HOSTS
        )
        .is_ok()
    );
    assert!(
        validate_allowed_https_url(
            "https://objects.githubusercontent.com/github-production-release-asset/123?sig=abc",
            GITHUB_ASSET_ALLOWED_HOSTS
        )
        .is_ok()
    );
    assert!(
        validate_allowed_https_url(
            "https://release-assets.githubusercontent.com/assets/americasm.asi",
            GITHUB_ASSET_ALLOWED_HOSTS
        )
        .is_ok()
    );

    // Rejects HTTP downgrade, evil lookalike domains, userinfo spoofing, CRLF, and file://!
    for bad in [
        "http://github.com/Vonsek/AmericasM/releases/download/v1.1.0/americasm.asi",
        "https://evil.example/americasm.asi",
        "https://github.com.evil.example/americasm.asi",
        "https://evil-github.com/americasm.asi",
        "https://github.com@evil.example/americasm.asi",
        "https://github.com/ok\r\nX-Inject: 1",
        "file:///C:/Windows/win.ini",
    ] {
        assert!(
            validate_allowed_https_url(bad, GITHUB_ASSET_ALLOWED_HOSTS).is_err(),
            "URL must be rejected by strict allowlist: {bad}"
        );
    }

    // 3. GitHub Releases API JSON parser extracts `tag_name`, clean `version`, and assets cleanly.
    let gh_json = r#"{
        "id": 999123,
        "tag_name": "v1.1.0",
        "draft": false,
        "prerelease": false,
        "author": { "login": "Vonsek", "id": 42, "site_admin": false },
        "body": "AmericasM 1.1.0\n- Signed auto-updater",
        "assets": [
            {
                "id": 1,
                "name": "americasm.asi",
                "size": 123456,
                "uploader": { "login": "github-actions[bot]" },
                "browser_download_url": "https://github.com/Vonsek/AmericasM/releases/download/v1.1.0/americasm.asi"
            },
            {
                "id": 2,
                "name": "americasm.asi.sig.json",
                "size": 512,
                "browser_download_url": "https://github.com/Vonsek/AmericasM/releases/download/v1.1.0/americasm.asi.sig.json"
            }
        ]
    }"#;
    let rel = parse_github_release_json(gh_json).expect("parse github release json");
    assert_eq!(rel.tag_name, "v1.1.0");
    assert_eq!(rel.version, "1.1.0");
    assert_eq!(rel.assets.len(), 2);
    assert_eq!(rel.assets[0].name, "americasm.asi");
    assert_eq!(
        rel.assets[1].browser_download_url,
        "https://github.com/Vonsek/AmericasM/releases/download/v1.1.0/americasm.asi.sig.json"
    );
}

#[test]
fn auto_updater_ed25519_tamper_rejection_atomic_upgrade_and_sp_isolation() {
    let root = fresh_temp_dir("signed_upgrade");
    let staging = root.join("v100");
    let target = root.join("host_runtime");
    fs::create_dir_all(&staging).unwrap();
    fs::create_dir_all(&target).unwrap();
    let sp_hash_before = seed_sp_data_dir(&target);

    let signer = PlayerIdentity::generate().unwrap();
    let rogue = PlayerIdentity::generate().unwrap();
    let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());

    // 1. Seed v1.0.0 verified install + stale `.old` artifact from a previous update.
    let v1_bytes = b"MZ\x90\x00AMERICASM-V1-0-0-PAYLOAD";
    let v1_asi = staging.join(ASI_FILENAME);
    let v1_sig = staging.join(ASI_SIDECAR_FILENAME);
    fs::write(&v1_asi, v1_bytes).unwrap();
    sign_asi_bytes(v1_bytes, ASI_FILENAME, "1.0.0", &signer)
        .unwrap()
        .save_json(&v1_sig)
        .unwrap();
    install_verified(&InstallRequest {
        target_dir: target.clone(),
        asi_path: v1_asi,
        sig_path: v1_sig,
        expected_pubkey_hex: pubkey_hex.clone(),
        expected_version: Some("1.0.0".to_owned()),
    })
    .expect("initial v1.0.0 install");
    assert_eq!(read_installed_version(&target), "1.0.0");

    // Plant a stale `.old` file and confirm cleanup removes it without touching SP `data/`.
    let stale_old = target.join(MODS_SUBDIR).join("americasm.asi.old");
    fs::write(&stale_old, b"STALE-OLD-BINARY").unwrap();
    assert_eq!(cleanup_stale_old_files(&target).unwrap(), 1);
    assert!(!stale_old.exists());

    // 2. Prepare signed v1.1.0 payload (ASI + signatures.toml + Setup.exe).
    let v2_asi = b"MZ\x90\x00AMERICASM-V1-1-0-UPGRADED-PAYLOAD";
    let v2_toml = b"[signatures]\nversion = \"1.1.0\"\n";
    let v2_exe = b"MZ\x90\x00AMERICASM-SETUP-V1-1-0";
    let v2_asi_sig = sign_asi_bytes(v2_asi, "americasm.asi", "1.1.0", &signer)
        .unwrap()
        .to_json();
    let v2_toml_sig = sign_asi_bytes(v2_toml, SIGNATURES_TOML_FILENAME, "1.1.0", &signer)
        .unwrap()
        .to_json();
    let v2_exe_sig = sign_asi_bytes(v2_exe, SETUP_EXE_FILENAME, "1.1.0", &signer)
        .unwrap()
        .to_json();

    // 2a. Tampered ASI (1-bit flip) -> rejected, v1.0.0 install remains 100% intact!
    let mut bad_asi = v2_asi.to_vec();
    bad_asi[5] ^= 0x80;
    let err = apply_verified_staged_update(
        &target,
        &StagedUpdatePayload {
            version: "1.1.0".to_owned(),
            asi_asset_name: "americasm.asi".to_owned(),
            asi_bytes: bad_asi,
            asi_sig_json: v2_asi_sig.clone(),
            signatures_toml: Some((v2_toml.to_vec(), v2_toml_sig.clone())),
            setup_exe: None,
        },
        &pubkey_hex,
    )
    .unwrap_err();
    assert!(matches!(err, InstallerError::SignatureVerification(_)));
    assert_eq!(read_installed_version(&target), "1.0.0");
    assert_eq!(
        fs::read(target.join(MODS_SUBDIR).join(ASI_FILENAME)).unwrap(),
        v1_bytes
    );

    // 2b. Tampered signatures.toml signed by rogue key -> rejected BEFORE touching ASI!
    let rogue_toml_sig = sign_asi_bytes(v2_toml, SIGNATURES_TOML_FILENAME, "1.1.0", &rogue)
        .unwrap()
        .to_json();
    let err = apply_verified_staged_update(
        &target,
        &StagedUpdatePayload {
            version: "1.1.0".to_owned(),
            asi_asset_name: "americasm.asi".to_owned(),
            asi_bytes: v2_asi.to_vec(),
            asi_sig_json: v2_asi_sig.clone(),
            signatures_toml: Some((v2_toml.to_vec(), rogue_toml_sig)),
            setup_exe: None,
        },
        &pubkey_hex,
    )
    .unwrap_err();
    assert!(matches!(err, InstallerError::SignatureVerification(_)));
    assert_eq!(read_installed_version(&target), "1.0.0");
    assert_eq!(
        fs::read(target.join(MODS_SUBDIR).join(ASI_FILENAME)).unwrap(),
        v1_bytes
    );
    assert!(!target.join(SIGNATURES_TOML_FILENAME).exists());

    // 3. Valid signed v1.1.0 upgrade swaps all 3 artifacts cleanly and updates americasm_version.txt!
    let report = apply_verified_staged_update(
        &target,
        &StagedUpdatePayload {
            version: "1.1.0".to_owned(),
            asi_asset_name: "americasm.asi".to_owned(),
            asi_bytes: v2_asi.to_vec(),
            asi_sig_json: v2_asi_sig,
            signatures_toml: Some((v2_toml.to_vec(), v2_toml_sig)),
            setup_exe: Some((v2_exe.to_vec(), v2_exe_sig)),
        },
        &pubkey_hex,
    )
    .expect("valid signed upgrade must succeed");
    assert_eq!(report.previous_version, "1.0.0");
    assert_eq!(report.installed_version, "1.1.0");
    assert!(report.updated_asi);
    assert!(report.updated_signatures_toml);
    assert!(report.updated_setup_exe);
    assert_eq!(read_installed_version(&target), "1.1.0");
    assert_eq!(
        fs::read(target.join(MODS_SUBDIR).join(ASI_FILENAME)).unwrap(),
        v2_asi
    );
    assert_eq!(
        fs::read(target.join(SIGNATURES_TOML_FILENAME)).unwrap(),
        v2_toml
    );
    assert_eq!(fs::read(target.join(SETUP_EXE_FILENAME)).unwrap(), v2_exe);
    assert_eq!(
        fs::read_to_string(target.join(VERSION_FILENAME))
            .unwrap()
            .trim(),
        "1.1.0"
    );

    // Singleplayer `data/` remains 100% untouched!
    let sp_hash_after = hash_directory_tree_blake3(&target.join(SP_DATA_SUBDIR)).unwrap();
    assert_eq!(sp_hash_before, sp_hash_after);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn atomic_staging_rollback_restores_previous_files_on_failure() {
    let root = fresh_temp_dir("staging_rollback");
    let target = root.join("runtime");
    fs::create_dir_all(target.join(MODS_SUBDIR)).unwrap();

    let asi_dest = target.join(MODS_SUBDIR).join(ASI_FILENAME);
    let blocked_dest = target.join("blocked_dir_conflict");
    fs::write(&asi_dest, b"ORIGINAL-V1-BINARY").unwrap();
    // Create a non-empty directory at `blocked_dest` so renaming a file onto it fails deterministically!
    fs::create_dir_all(blocked_dest.join("nested")).unwrap();
    fs::write(blocked_dest.join("nested").join("keep"), b"x").unwrap();

    let plan = vec![
        (asi_dest.clone(), b"NEW-V2-BINARY".to_vec(), true),
        (blocked_dest.clone(), b"CANNOT-REPLACE-DIR".to_vec(), false),
    ];
    assert!(
        americasm_installer::updater::apply_transactional_swaps_for_test(&plan).is_err(),
        "swap onto non-empty directory must fail and trigger rollback"
    );
    // The already-swapped first file MUST be cleanly restored to its original v1 bytes!
    assert_eq!(
        fs::read(&asi_dest).unwrap(),
        b"ORIGINAL-V1-BINARY",
        "atomic rollback must restore previously swapped files on error"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn zero_cli_locator_persists_path_validates_shallow_candidates_launcher_and_default_pubkey() {
    use americasm_installer::{
        LAUNCHER_CMD_FILENAME, OFFICIAL_RELEASE_PUBKEY_HEX, is_likely_host_runtime_dir,
        load_saved_install_path, resolve_release_pubkey, save_install_path,
        scan_shallow_candidates, write_launcher_script,
    };

    // 1. Built-in pinned release public key fallback & CLI override validation.
    let default_pk = resolve_release_pubkey(None).expect("built-in official pubkey must be valid");
    assert_eq!(default_pk, OFFICIAL_RELEASE_PUBKEY_HEX);
    assert_eq!(default_pk.len(), 64);

    let custom_key = PlayerIdentity::generate().unwrap();
    let custom_hex = encode_ed25519_pubkey_hex(&custom_key.verifying_key_bytes());
    assert_eq!(
        resolve_release_pubkey(Some(&custom_hex.to_ascii_uppercase())).unwrap(),
        custom_hex
    );
    assert!(resolve_release_pubkey(Some("not-valid-hex")).is_err());

    // 2. Remembered install path persistence (`install_path.txt`) & missing-dir safety.
    let root = fresh_temp_dir("locator");
    let state_file = root.join("AmericasM").join("install_path.txt");
    let build_dir = root.join("LarpBuild");
    let empty_dir = root.join("EmptyFolder");
    let deep_dir = root.join("Container").join("TooDeep").join("HiddenBuild");
    fs::create_dir_all(build_dir.join("bin")).unwrap();
    fs::create_dir_all(build_dir.join("data")).unwrap();
    fs::write(build_dir.join("bin").join("larp.exe"), b"MZ").unwrap();
    fs::write(build_dir.join("data").join("sp_save.bin"), b"SP-SAVE").unwrap();
    fs::create_dir_all(&empty_dir).unwrap();
    fs::create_dir_all(deep_dir.join("mods")).unwrap();
    fs::write(deep_dir.join("host.exe"), b"MZ").unwrap();

    save_install_path(&state_file, &build_dir).expect("save install_path.txt");
    assert_eq!(
        load_saved_install_path(&state_file).as_deref(),
        Some(build_dir.as_path())
    );

    // 3. Shallow candidate detection finds `build_dir` at depth 1, ignores empty & depth > 1!
    assert!(is_likely_host_runtime_dir(&build_dir));
    assert!(!is_likely_host_runtime_dir(&empty_dir));
    let found = scan_shallow_candidates(std::slice::from_ref(&root));
    assert!(
        found.contains(&build_dir),
        "shallow scan must detect valid top-level host build dir"
    );
    assert!(!found.contains(&empty_dir));
    assert!(
        !found.contains(&deep_dir),
        "bounded shallow scan must NOT recurse deeply"
    );

    // 4. `Play-AmericasM.cmd` + `bin/launch-americasm.ps1` isolate MP in `data-mp/` and NEVER invoke SP `launch.ps1`!
    fs::create_dir_all(build_dir.join("bin")).unwrap();
    let launcher = write_launcher_script(&build_dir).expect("write Play-AmericasM.cmd");
    assert_eq!(launcher, build_dir.join(LAUNCHER_CMD_FILENAME));
    let cmd_text = fs::read_to_string(&launcher).expect("read Play-AmericasM.cmd");
    assert!(cmd_text.contains("CTA_MP=1"));
    assert!(cmd_text.contains("AmericasM-Setup.exe"));
    assert!(cmd_text.contains("launch-americasm.ps1"));
    assert!(
        !cmd_text.contains("bin\\launch.ps1"),
        "Play-AmericasM.cmd must NEVER fall back to singleplayer bin\\launch.ps1"
    );
    let ps1_text = fs::read_to_string(build_dir.join("bin").join("launch-americasm.ps1"))
        .expect("read bin/launch-americasm.ps1");
    assert!(ps1_text.contains("Join-Path $here 'data-mp'"));
    assert_eq!(
        fs::read(build_dir.join("data").join("sp_save.bin")).unwrap(),
        b"SP-SAVE",
        "singleplayer data/ must remain 100% untouched"
    );

    // Missing saved directory returns None cleanly.
    fs::remove_dir_all(&build_dir).unwrap();
    assert_eq!(load_saved_install_path(&state_file), None);

    let _ = fs::remove_dir_all(&root);
}
