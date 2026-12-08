use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use cta_installer::{
    ASI_FILENAME, ASI_SIDECAR_FILENAME, DATA_MP_SUBDIR, ENABLED_MARKER_FILENAME,
    INSTALL_RECEIPT_FILENAME, InstallRequest, InstallerError, MODS_SUBDIR, SP_DATA_SUBDIR,
    check_update_from_url, compare_semver, hash_directory_tree_blake3, inspect_install,
    install_verified, uninstall,
};
use larp_mp_proto::{
    PlayerIdentity, encode_ed25519_pubkey_hex, sign_asi_bytes, verify_asi_file_with_sidecar,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn fresh_temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "cta_installer_{label}_{}_{}",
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
    fs::write(sp_data.join("campaign.bin"), b"SINGLEPLAYER-CAMPAIGN-DATA-0123456789").unwrap();
    fs::write(sp_data.join("saves").join("slot1.sav"), b"SP-SAVE-SLOT-1-DO-NOT-TOUCH").unwrap();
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
    fs::write(target.join(MODS_SUBDIR).join("user_camera.asi"), b"USER-MOD").unwrap();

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

    // Installed artifact re-verifies cleanly via larp_mp_proto::verify_asi_file_with_sidecar.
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
    assert!(!report.removed_empty_mods_dir, "mods/ still holds user_camera.asi");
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
        r#"{{"version":"{}","filename":"{}","blake3_hex":"{}","signer_pubkey_hex":"{}","signature_hex":"{}","download_url":"https://releases.americasm.example/0.3.1/cta_mp.asi"}}"#,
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
    assert_eq!(compare_semver("1.0.0", "0.9.9"), std::cmp::Ordering::Greater);
    assert_eq!(compare_semver("v0.2.0", "0.2.0"), std::cmp::Ordering::Equal);
    assert_eq!(compare_semver("0.2.0-rc1", "0.2.0"), std::cmp::Ordering::Less);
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
    assert!(String::from_utf8_lossy(&out.stdout).contains("AmericasM 0.4.0 installed and verified!"));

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
        r#"{{"version":"9.9.9","filename":"{}","blake3_hex":"{}","signer_pubkey_hex":"{}","signature_hex":"{}","download_url":"https://evil.tld/cta_mp.asi"}}"#,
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
    let err = check_update_from_url(&format!("http://{addr}/latest.json"), "0.2.0", Some(&pubkey_hex))
        .unwrap_err();
    srv.join().unwrap();
    assert!(
        matches!(err, InstallerError::SignatureVerification(_)),
        "expected SignatureVerification for forged manifest, got {err:?}"
    );

    // 2. Host CRLF injection and file:// scheme MUST be rejected!
    assert!(matches!(
        check_update_from_url("http://127.0.0.1:80\r\nX-Inject: 1/latest.json", "0.2.0", None),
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
    let res = cta_installer::check_update_from_local_file(&local_manifest, "0.2.0", Some(&pubkey_hex))
        .expect("signed local manifest verifies");
    assert!(res.update_available);
    assert_eq!(res.latest_version, "0.3.1");

    let _ = fs::remove_dir_all(&dir);
}
