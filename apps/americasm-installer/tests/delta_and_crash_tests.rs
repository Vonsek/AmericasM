//! Integration tests for `AMDPATCH1` Ed25519-verified binary delta patcher and
//! redacted `--export-crash-bundle` diagnostic packager.

use std::fs;

use americasm_installer::{
    DeltaPatchError, apply_verified_delta_patch_file, create_delta_patch,
    export_redacted_crash_bundle, verify_and_apply_delta_patch,
};
use americasm_proto::{PlayerIdentity, encode_ed25519_pubkey_hex};

#[test]
fn amdpatch1_ed25519_delta_roundtrip_and_tamper_rejection() {
    let signer = PlayerIdentity::from_secret_bytes([0x42u8; 32]);
    let wrong_signer = PlayerIdentity::from_secret_bytes([0x99u8; 32]);
    let pubkey = signer.verifying_key_bytes();
    let pubkey_hex = encode_ed25519_pubkey_hex(&pubkey);

    // Construct a realistic binary where 90%+ of chunks match and a few regions change.
    let mut old_bin = vec![0u8; 32 * 1024];
    for (i, b) in old_bin.iter_mut().enumerate() {
        *b = ((i * 31 + 17) & 0xFF) as u8;
    }
    let mut new_bin = old_bin.clone();
    new_bin[1024..1088].fill(0xAA);
    new_bin[20_000..20_128].fill(0x55);
    new_bin.extend_from_slice(b"AMERICASM_V3_TRAILER");

    let patch = create_delta_patch(&old_bin, &new_bin, &signer).expect("create delta patch");
    assert_eq!(&patch[..9], b"AMDPATCH1");
    assert!(
        patch.len() < new_bin.len() / 4,
        "delta patch should be compact (patch={} vs full={})",
        patch.len(),
        new_bin.len()
    );

    // 1. Valid verification & application reproduces `new_bin` byte-for-byte.
    let (applied, ops) =
        verify_and_apply_delta_patch(&old_bin, &patch, &pubkey).expect("apply valid delta");
    assert_eq!(applied, new_bin);
    assert!(ops > 0);

    // 2. Tampered byte in patch body -> fails closed with InvalidSignature.
    let mut tampered = patch.clone();
    tampered[20] ^= 0x01;
    assert!(matches!(
        verify_and_apply_delta_patch(&old_bin, &tampered, &pubkey),
        Err(DeltaPatchError::InvalidSignature)
    ));

    // 3. Wrong Ed25519 public key -> fails closed with InvalidSignature.
    assert!(matches!(
        verify_and_apply_delta_patch(&old_bin, &patch, &wrong_signer.verifying_key_bytes()),
        Err(DeltaPatchError::InvalidSignature)
    ));

    // 4. Wrong base file (pre-hash mismatch) -> fails closed with PreHashMismatch.
    let mut wrong_old = old_bin.clone();
    wrong_old[0] ^= 0xFF;
    assert!(matches!(
        verify_and_apply_delta_patch(&wrong_old, &patch, &pubkey),
        Err(DeltaPatchError::PreHashMismatch { .. })
    ));

    // 5. Atomic file application outside SP `data/` succeeds; SP `data/` target is rejected.
    let root = std::env::temp_dir().join(format!(
        "americasm_w5_delta_test_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("mods")).expect("create mods dir");
    fs::create_dir_all(root.join("data")).expect("create data dir");
    let asi_path = root.join("mods").join("americasm.asi");
    let sp_file = root.join("data").join("save.dat");
    fs::write(&asi_path, &old_bin).expect("write old asi");
    fs::write(&sp_file, &old_bin).expect("write sp save");

    let report = apply_verified_delta_patch_file(&root, &asi_path, &patch, &pubkey_hex)
        .expect("atomic delta apply");
    assert_eq!(report.new_bytes, new_bin.len());
    assert_eq!(fs::read(&asi_path).expect("read patched asi"), new_bin);

    // Refuses to patch anything inside `<target>/data/`.
    assert!(matches!(
        apply_verified_delta_patch_file(&root, &sp_file, &patch, &pubkey_hex),
        Err(DeltaPatchError::UnsafePath(_))
    ));
    assert_eq!(fs::read(&sp_file).expect("sp untouched"), old_bin);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn crash_bundle_packager_redacts_secrets_and_public_ips_without_touching_sp_data() {
    let root = std::env::temp_dir().join(format!(
        "americasm_w5_crash_bundle_test_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    let data_mp = root.join("data-mp");
    let sp_data = root.join("data");
    let out_dir = root.join("out");
    fs::create_dir_all(&data_mp).expect("create data-mp");
    fs::create_dir_all(&sp_data).expect("create sp data");

    // Put a decoy secret in SP `data/` to guarantee SP `data/` is never read.
    fs::write(sp_data.join("americasm.log"), "SP_DECOY_MUST_NOT_APPEAR\n").expect("write sp");
    fs::write(
        data_mp.join("americasm.log"),
        "connected to 203.0.113.42:30120\nlocal=127.0.0.1:30120\nAuthorization: Bearer super_secret_tok\ntoken=abc123xyz\n",
    )
    .expect("write mp log");
    fs::write(
        data_mp.join("americasm-veh-crash.log"),
        "VEH exception 0xC0000005 at 0x00007FF600001234\n",
    )
    .expect("write veh log");

    let report = export_redacted_crash_bundle(&root, &out_dir).expect("export crash bundle");
    assert!(
        report.files_collected >= 2,
        "expected at least 2 collected files (plus optional LOCALAPPDATA log), got {}",
        report.files_collected
    );
    assert!(report.redactions_applied >= 3);

    let content = fs::read_to_string(&report.bundle_path).expect("read bundle");
    assert!(content.contains("sp_data_touched=false"));
    assert!(!content.contains("SP_DECOY_MUST_NOT_APPEAR"));
    assert!(!content.contains("203.0.113.42"));
    assert!(content.contains("[REDACTED_IP]"));
    assert!(content.contains("127.0.0.1:30120"));
    assert!(!content.contains("super_secret_tok"));
    assert!(!content.contains("abc123xyz"));
    assert!(content.contains("[REDACTED_SECRET]"));
    assert!(content.contains("VEH exception 0xC0000005"));

    let _ = fs::remove_dir_all(&root);
}
