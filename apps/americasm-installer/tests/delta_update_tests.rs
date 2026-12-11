//! Delta updates in Setup: the updater rebuilds the new `americasm.asi` from the installed one
//! with a signed `AMDPATCH1` release asset, then installs it through the normal signed path.
//! Any problem with the patch falls back to the full download.

use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;

use americasm_installer::{
    ASI_FILENAME, ASI_SIDECAR_FILENAME, GitHubReleaseAsset, InstallRequest, InstallerError,
    MODS_SUBDIR, StagedUpdatePayload, apply_verified_staged_update, create_delta_patch,
    delta_patch_asset_name, install_verified, read_installed_version, try_delta_update_asi,
};
use americasm_proto::{PlayerIdentity, encode_ed25519_pubkey_hex, sign_asi_bytes};

fn temp(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("americasm_delta_{label}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn pseudo_binary(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed;
    let mut out = b"MZ\x90\x00".to_vec();
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.push((x >> 24) as u8);
    }
    out
}

struct Fixture {
    target: PathBuf,
    signer: PlayerIdentity,
    pubkey_hex: String,
    v1: Vec<u8>,
    v2: Vec<u8>,
}

fn install_v1(label: &str) -> Fixture {
    let root = temp(label);
    let target = root.join("game");
    let staging = root.join("release");
    fs::create_dir_all(&target).unwrap();
    fs::create_dir_all(&staging).unwrap();
    let signer = PlayerIdentity::from_secret_bytes([0x24u8; 32]);
    let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
    let v1 = pseudo_binary(4 * 1024 * 1024, 7);
    let mut v2 = v1.clone();
    v2[100_000..100_640].fill(0xC3);
    v2[2_500_000..2_500_200].copy_from_slice(&[0x5Au8; 200]);
    v2.extend_from_slice(b"AMERICASM-3.0.1-TRAILER");
    fs::write(staging.join(ASI_FILENAME), &v1).unwrap();
    sign_asi_bytes(&v1, ASI_FILENAME, "3.0.0", &signer)
        .unwrap()
        .save_json(&staging.join(ASI_SIDECAR_FILENAME))
        .unwrap();
    write_signed_profile(&staging, &signer, "3.0.0");
    install_verified(&InstallRequest {
        target_dir: target.clone(),
        asi_path: staging.join(ASI_FILENAME),
        sig_path: staging.join(ASI_SIDECAR_FILENAME),
        expected_pubkey_hex: pubkey_hex.clone(),
        expected_version: Some("3.0.0".to_owned()),
    })
    .expect("install v1");
    Fixture {
        target,
        signer,
        pubkey_hex,
        v1,
        v2,
    }
}

/// A release's signature profile and its signature, in `dir`.
fn write_signed_profile(dir: &std::path::Path, signer: &PlayerIdentity, version: &str) {
    let toml = format!("[signatures]\nversion = \"{version}\"\n");
    fs::write(dir.join("americasm-signatures.toml"), &toml).unwrap();
    sign_asi_bytes(
        toml.as_bytes(),
        "americasm-signatures.toml",
        version,
        signer,
    )
    .unwrap()
    .save_json(&dir.join("americasm-signatures.toml.sig.json"))
    .unwrap();
}

fn assets_with_patch(f: &Fixture) -> Vec<GitHubReleaseAsset> {
    let pre = blake3::hash(&f.v1).to_hex().to_string();
    vec![
        GitHubReleaseAsset {
            name: ASI_FILENAME.to_owned(),
            browser_download_url:
                "https://github.com/Vonsek/AmericasM/releases/download/v3.0.1/americasm.asi"
                    .to_owned(),
        },
        GitHubReleaseAsset {
            name: delta_patch_asset_name(&pre),
            browser_download_url: format!(
                "https://github.com/Vonsek/AmericasM/releases/download/v3.0.1/{}",
                delta_patch_asset_name(&pre)
            ),
        },
    ]
}

#[test]
fn delta_update_rebuilds_and_installs_signed_release() {
    let f = install_v1("ok");
    let patch = create_delta_patch(&f.v1, &f.v2, &f.signer).unwrap();
    let assets = assets_with_patch(&f);
    let fetched = RefCell::new(Vec::new());
    let mut progress = Vec::new();
    let rebuilt = try_delta_update_asi(
        &f.target,
        &assets,
        &f.pubkey_hex,
        |url, _max| {
            fetched.borrow_mut().push(url.to_owned());
            Ok(patch.clone())
        },
        &mut |_, msg: &str| progress.push(msg.to_owned()),
    )
    .expect("delta must apply");
    assert_eq!(rebuilt, f.v2);
    assert_eq!(fetched.borrow().len(), 1, "only the patch is downloaded");
    assert!(fetched.borrow()[0].ends_with(".amdpatch"));
    println!(
        "patch {} bytes for a {} byte file; progress: {:?}",
        patch.len(),
        f.v2.len(),
        progress
    );
    assert!(patch.len() < f.v2.len() / 20);

    // The rebuilt bytes still go through the release signature check before install.
    let sig = sign_asi_bytes(&rebuilt, ASI_FILENAME, "3.0.1", &f.signer)
        .unwrap()
        .to_json();
    apply_verified_staged_update(
        &f.target,
        &StagedUpdatePayload {
            version: "3.0.1".to_owned(),
            asi_asset_name: ASI_FILENAME.to_owned(),
            asi_bytes: rebuilt,
            asi_sig_json: sig,
            signatures_toml: None,
            setup_exe: None,
            load_proxy: None,
        },
        &f.pubkey_hex,
    )
    .expect("signed install of the rebuilt file");
    assert_eq!(read_installed_version(&f.target), "3.0.1");
    assert_eq!(
        fs::read(f.target.join(MODS_SUBDIR).join(ASI_FILENAME)).unwrap(),
        f.v2
    );
}

#[test]
fn delta_update_falls_back_on_any_problem() {
    let f = install_v1("fallback");
    let good = create_delta_patch(&f.v1, &f.v2, &f.signer).unwrap();
    let rogue = PlayerIdentity::from_secret_bytes([0x66u8; 32]);
    let assets = assets_with_patch(&f);
    let mut no_progress = |_: u8, _: &str| {};

    // Patch signed by another key.
    let forged = create_delta_patch(&f.v1, &f.v2, &rogue).unwrap();
    // One flipped byte anywhere.
    let mut flipped = good.clone();
    let mid = flipped.len() / 2;
    flipped[mid] ^= 1;
    // Truncated.
    let truncated = good[..good.len() - 10].to_vec();
    // A patch for a different starting file.
    let other = create_delta_patch(&pseudo_binary(4096, 99), &f.v2, &f.signer).unwrap();

    for (label, bytes) in [
        ("forged", forged),
        ("flipped", flipped),
        ("truncated", truncated),
        ("other-base", other),
        ("garbage", b"not a patch".to_vec()),
    ] {
        let r = try_delta_update_asi(
            &f.target,
            &assets,
            &f.pubkey_hex,
            |_, _| Ok(bytes.clone()),
            &mut no_progress,
        );
        assert!(r.is_none(), "{label} must fall back to the full download");
    }
    // Download failure.
    assert!(
        try_delta_update_asi(
            &f.target,
            &assets,
            &f.pubkey_hex,
            |_, _| Err(InstallerError::Manifest("offline".into())),
            &mut no_progress
        )
        .is_none()
    );
    // Patch hosted off the allowlist is never fetched.
    let mut evil = assets.clone();
    evil[1].browser_download_url = "https://evil.example/p.amdpatch".to_owned();
    assert!(
        try_delta_update_asi(
            &f.target,
            &evil,
            &f.pubkey_hex,
            |_, _| panic!("must not fetch"),
            &mut no_progress
        )
        .is_none()
    );
    // No patch for this installed build (e.g. user had another version) -> full download.
    let only_full = vec![assets[0].clone()];
    assert!(
        try_delta_update_asi(
            &f.target,
            &only_full,
            &f.pubkey_hex,
            |_, _| panic!("must not fetch"),
            &mut no_progress
        )
        .is_none()
    );
    // Nothing was written by any of this.
    assert_eq!(
        fs::read(f.target.join(MODS_SUBDIR).join(ASI_FILENAME)).unwrap(),
        f.v1
    );
    assert_eq!(read_installed_version(&f.target), "3.0.0");
}

/// The fresh start: version numbers restarted at 1.0.0 with a new release key. An install from
/// the old line (signed by the old key) takes 1.0.0 as an update; once on the new line, going
/// back is refused.
#[test]
fn the_fresh_start_replaces_old_line_installs_and_still_refuses_downgrades() {
    use americasm_installer::{RELEASE_LINE_FILENAME, install_is_old_line};
    let f = install_v1("fresh_start");
    assert!(
        !install_is_old_line(&f.target),
        "a new install carries the marker"
    );
    // Old-line install: a 3.0.0 module signed by the old (lost) key, no marker.
    let old_key = PlayerIdentity::from_secret_bytes([0x17u8; 32]);
    let old_sig = sign_asi_bytes(&f.v1, ASI_FILENAME, "3.0.0", &old_key).unwrap();
    for p in [
        f.target.join(MODS_SUBDIR).join(ASI_SIDECAR_FILENAME),
        f.target
            .join("data-mp")
            .join(americasm_installer::RELEASE_FLOOR_FILENAME),
    ] {
        old_sig.save_json(&p).unwrap();
    }
    for name in ["americasm-signatures.toml.sig.json", RELEASE_LINE_FILENAME] {
        fs::remove_file(f.target.join(name)).unwrap();
    }
    assert!(install_is_old_line(&f.target));
    let payload = |version: &str| {
        let sig = sign_asi_bytes(&f.v2, ASI_FILENAME, version, &f.signer).unwrap();
        StagedUpdatePayload {
            version: version.to_owned(),
            asi_asset_name: ASI_FILENAME.to_owned(),
            asi_bytes: f.v2.clone(),
            asi_sig_json: sig.to_json(),
            signatures_toml: None,
            setup_exe: None,
            load_proxy: None,
        }
    };
    let rep = apply_verified_staged_update(&f.target, &payload("1.0.0"), &f.pubkey_hex)
        .expect("1.0.0 replaces an old-line 3.0.0 install");
    assert_eq!(rep.installed_version, "1.0.0");
    assert_eq!(read_installed_version(&f.target), "1.0.0");
    assert!(
        !install_is_old_line(&f.target),
        "the update writes the marker"
    );
    let err = apply_verified_staged_update(&f.target, &payload("0.9.0"), &f.pubkey_hex)
        .expect_err("a real downgrade on the new line is still refused");
    assert!(
        format!("{err}").contains("refusing signed downgrade"),
        "{err}"
    );
    let _ = fs::remove_dir_all(f.target.parent().unwrap());
}

/// R27: missing or damaged version metadata never switches off downgrade protection. The floor
/// comes from files signed with the release key: the module's sidecar, and its copy in
/// `data-mp\` when the sidecar itself is gone.
#[test]
fn damaged_version_metadata_keeps_downgrade_protection() {
    use americasm_installer::{RELEASE_LINE_FILENAME, VERSION_FILENAME};
    let f = install_v1("r27_floor");
    let payload = |version: &str| {
        let sig = sign_asi_bytes(&f.v2, ASI_FILENAME, version, &f.signer).unwrap();
        StagedUpdatePayload {
            version: version.to_owned(),
            asi_asset_name: ASI_FILENAME.to_owned(),
            asi_bytes: f.v2.clone(),
            asi_sig_json: sig.to_json(),
            signatures_toml: None,
            setup_exe: None,
            load_proxy: None,
        }
    };
    let refused = |what: &str| {
        let err = apply_verified_staged_update(&f.target, &payload("2.9.0"), &f.pubkey_hex)
            .expect_err(what);
        assert!(
            format!("{err}").contains("refusing signed downgrade"),
            "{what}: {err}"
        );
        assert_eq!(
            fs::read(f.target.join(MODS_SUBDIR).join(ASI_FILENAME)).unwrap(),
            f.v1,
            "{what}: nothing replaced"
        );
    };
    // Release-line marker missing, then malformed.
    fs::remove_file(f.target.join(RELEASE_LINE_FILENAME)).unwrap();
    refused("missing release-line marker");
    fs::write(f.target.join(RELEASE_LINE_FILENAME), b"garbage").unwrap();
    refused("malformed release-line marker");
    // Version file gone and the module's sidecar too: the signed copy in data-mp still holds.
    fs::remove_file(f.target.join(VERSION_FILENAME)).unwrap();
    fs::remove_file(f.target.join(MODS_SUBDIR).join(ASI_SIDECAR_FILENAME)).unwrap();
    refused("missing version file and sidecar");
    // The same version (repair) and newer ones stay allowed.
    apply_verified_staged_update(&f.target, &payload("3.0.0"), &f.pubkey_hex)
        .expect("repair with the same version");
    let _ = fs::remove_dir_all(f.target.parent().unwrap());
}

/// Setups before 1.0.0 left old module copies named `americasm.asi.old<digits>`; cleanup and
/// uninstall remove them, and never a file that is not ours.
#[test]
fn numbered_old_copies_from_earlier_setups_are_removed() {
    use americasm_installer::cleanup_stale_old_files;
    let f = install_v1("numbered_old");
    let mods = f.target.join(MODS_SUBDIR);
    fs::write(mods.join("americasm.asi.old473235672"), b"old").unwrap();
    fs::write(mods.join("americasm.asi.old"), b"old").unwrap();
    fs::write(mods.join("othermod.asi.old12345"), b"not ours").unwrap();
    fs::write(mods.join("americasm.asi.oldish"), b"not an old copy").unwrap();
    // The copy a swap leaves while the game still holds the old module.
    fs::write(mods.join("americasm.asi.bak.18672.1"), b"old").unwrap();
    fs::write(mods.join("othermod.asi.bak.18672.1"), b"not ours").unwrap();
    fs::write(mods.join("americasm.asi.bak.notes"), b"not a swap copy").unwrap();
    assert_eq!(cleanup_stale_old_files(&f.target).unwrap(), 3);
    assert!(!mods.join("americasm.asi.old473235672").exists());
    assert!(!mods.join("americasm.asi.bak.18672.1").exists());
    assert!(mods.join("othermod.asi.old12345").exists());
    assert!(mods.join("othermod.asi.bak.18672.1").exists());
    assert!(mods.join("americasm.asi.bak.notes").exists());
    assert!(mods.join("americasm.asi.oldish").exists());
    let _ = fs::remove_dir_all(f.target.parent().unwrap());
}

/// The command-line install places the release's signature profile beside the module too,
/// only when it verifies against the release key and version.
#[test]
fn the_command_line_install_places_the_signature_profile() {
    use americasm_installer::install_signatures_profile;
    let f = install_v1("cli_profile");
    let release = f.target.parent().unwrap().join("release");
    let asi = release.join(ASI_FILENAME);
    // Start from a folder without the profile.
    for name in [
        "americasm-signatures.toml",
        "americasm-signatures.toml.sig.json",
    ] {
        fs::remove_file(release.join(name)).unwrap();
        fs::remove_file(f.target.join(name)).unwrap();
    }
    fs::remove_file(f.target.join(MODS_SUBDIR).join("americasm-signatures.toml")).unwrap();
    // No profile in the release: nothing changes.
    assert!(!install_signatures_profile(&asi, &f.target, &f.pubkey_hex, "3.0.0").unwrap());
    assert!(!f.target.join("americasm-signatures.toml").exists());

    let toml = b"[signatures]\nexample = \"48 8B 05\"\n";
    fs::write(release.join("americasm-signatures.toml"), toml).unwrap();
    sign_asi_bytes(toml, "americasm-signatures.toml", "3.0.0", &f.signer)
        .unwrap()
        .save_json(&release.join("americasm-signatures.toml.sig.json"))
        .unwrap();
    // Wrong version: refused, nothing written.
    assert!(install_signatures_profile(&asi, &f.target, &f.pubkey_hex, "3.0.1").is_err());
    assert!(!f.target.join("americasm-signatures.toml").exists());

    assert!(install_signatures_profile(&asi, &f.target, &f.pubkey_hex, "3.0.0").unwrap());
    assert_eq!(
        fs::read(f.target.join("americasm-signatures.toml")).unwrap(),
        toml
    );
    assert_eq!(
        fs::read(f.target.join(MODS_SUBDIR).join("americasm-signatures.toml")).unwrap(),
        toml
    );
    assert!(f.target.join("americasm-signatures.toml.sig.json").exists());

    // A profile edited after signing is refused.
    fs::write(
        release.join("americasm-signatures.toml"),
        b"[signatures]\nexample = \"90\"\n",
    )
    .unwrap();
    assert!(install_signatures_profile(&asi, &f.target, &f.pubkey_hex, "3.0.0").is_err());
    assert_eq!(
        fs::read(f.target.join("americasm-signatures.toml")).unwrap(),
        toml
    );
    let _ = fs::remove_dir_all(f.target.parent().unwrap());
}

#[test]
fn review_cleanup_preserves_unrelated_old_files() {
    let f = install_v1("review_old");
    let other = f.target.join("notes.old");
    let custom = f
        .target
        .join(MODS_SUBDIR)
        .join("americasm-custom.asi.old23");
    for path in [&other, &custom] {
        fs::write(path, b"preserve").unwrap();
    }
    americasm_installer::cleanup_stale_old_files(&f.target).unwrap();
    assert!(other.exists() && custom.exists());
    fs::remove_dir_all(f.target.parent().unwrap()).unwrap();
}

#[test]
fn review_offline_install_copies_current_verified_profile_to_host() {
    let f = install_v1("review_profile");
    let release = f.target.parent().unwrap().join("release");
    let profile = "americasm-signatures.toml";
    fs::create_dir_all(f.target.join("bin")).unwrap();
    fs::write(f.target.join("bin/vodka.exe"), b"MZ").unwrap();
    fs::write(f.target.join(MODS_SUBDIR).join(profile), b"stale").unwrap();
    fs::write(release.join(profile), b"current").unwrap();
    sign_asi_bytes(b"current", profile, "3.0.0", &f.signer)
        .unwrap()
        .save_json(&release.join("americasm-signatures.toml.sig.json"))
        .unwrap();
    let req = InstallRequest {
        target_dir: f.target.clone(),
        asi_path: release.join(ASI_FILENAME),
        sig_path: release.join(ASI_SIDECAR_FILENAME),
        expected_pubkey_hex: f.pubkey_hex.clone(),
        expected_version: Some("3.0.0".into()),
    };
    install_verified(&req).unwrap();
    let host = f.target.join("bin/mods").join(profile);
    assert_eq!(fs::read(&host).unwrap(), b"current");
    fs::write(release.join(profile), b"broken").unwrap();
    assert!(install_verified(&req).is_err());
    assert_eq!(fs::read(&host).unwrap(), b"current");
    fs::remove_dir_all(f.target.parent().unwrap()).unwrap();
}

fn files_with(dir: &std::path::Path, needle: &str) -> Vec<String> {
    fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.contains(needle))
                .collect()
        })
        .unwrap_or_default()
}

/// R23: an update cut short after any rename (power loss) is undone on the next start, before
/// backups are cleaned up, and the folder is exactly as before.
#[test]
fn an_update_cut_short_after_any_rename_is_undone_on_the_next_start() {
    use americasm_installer::updater::apply_journaled_swaps_interrupted_for_test;
    use americasm_installer::{UPDATE_JOURNAL_FILENAME, VERSION_FILENAME, cleanup_stale_old_files};
    let f = install_v1("r23_journal");
    let mods = f.target.join(MODS_SUBDIR);
    let new_file = mods.join("americasm-new-part.bin");
    let plan = vec![
        (mods.join(ASI_FILENAME), f.v2.clone(), true),
        (new_file.clone(), b"brand new".to_vec(), false),
        (f.target.join(VERSION_FILENAME), b"3.0.1\n".to_vec(), false),
    ];
    let before_asi = fs::read(mods.join(ASI_FILENAME)).unwrap();
    let before_ver = fs::read(f.target.join(VERSION_FILENAME)).unwrap();
    // 2 renames per replaced file, 1 for the new file.
    for cut in 1..=5 {
        let err = apply_journaled_swaps_interrupted_for_test(&f.target, &plan, cut).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
        assert!(
            f.target.join(UPDATE_JOURNAL_FILENAME).exists(),
            "cut {cut}: journal kept"
        );
        // The next start: recovery runs before any backup is removed.
        cleanup_stale_old_files(&f.target).unwrap();
        assert!(!f.target.join(UPDATE_JOURNAL_FILENAME).exists());
        assert_eq!(
            fs::read(mods.join(ASI_FILENAME)).unwrap(),
            before_asi,
            "cut {cut}"
        );
        assert_eq!(
            fs::read(f.target.join(VERSION_FILENAME)).unwrap(),
            before_ver,
            "cut {cut}"
        );
        assert!(!new_file.exists(), "cut {cut}");
        assert!(files_with(&mods, ".stage.").is_empty(), "cut {cut}");
        assert!(files_with(&mods, ".old").is_empty(), "cut {cut}");
        assert!(files_with(&f.target, ".bak.").is_empty(), "cut {cut}");
    }
    let _ = fs::remove_dir_all(f.target.parent().unwrap());
}

/// R23: when the backup of an interrupted update cannot be put back, the failure is reported,
/// the journal and the backup stay, and the launch check refuses the install.
#[test]
fn an_interrupted_update_that_cannot_be_undone_keeps_its_backup_and_is_reported() {
    use americasm_installer::updater::apply_journaled_swaps_interrupted_for_test;
    use americasm_installer::{
        UPDATE_JOURNAL_FILENAME, cleanup_stale_old_files, recover_interrupted_update,
        verify_installed_release_with,
    };
    let f = install_v1("r23_fail");
    let mods = f.target.join(MODS_SUBDIR);
    let plan = vec![(mods.join(ASI_FILENAME), f.v2.clone(), true)];
    // Cut after the first rename: the module now only exists as its backup.
    apply_journaled_swaps_interrupted_for_test(&f.target, &plan, 1).unwrap_err();
    let backup = mods.join("americasm.asi.old");
    assert!(backup.exists() && !mods.join(ASI_FILENAME).exists());
    // The backup is damaged (disk error, someone edited it).
    fs::write(&backup, b"damaged").unwrap();
    assert!(recover_interrupted_update(&f.target).is_err());
    assert!(cleanup_stale_old_files(&f.target).is_err());
    assert!(backup.exists(), "the only copy is never cleaned up");
    assert!(f.target.join(UPDATE_JOURNAL_FILENAME).exists());
    assert!(verify_installed_release_with(&f.target, &f.pubkey_hex, None).is_err());
    let _ = fs::remove_dir_all(f.target.parent().unwrap());
}

/// R22: the copies a host loads are part of the same transaction, and the version is written
/// last: a failure anywhere leaves the previous version whole, with the previous version file.
#[test]
fn a_failed_host_copy_leaves_the_previous_version_whole() {
    use americasm_installer::{UPDATE_JOURNAL_FILENAME, VERSION_FILENAME};
    let f = install_v1("r22_host");
    // A VODKA host: it loads `bin\mods\americasm.asi`. Something unexpected sits there.
    fs::create_dir_all(f.target.join("bin")).unwrap();
    fs::write(f.target.join("bin").join("vodka.exe"), b"MZ").unwrap();
    fs::create_dir_all(f.target.join("bin").join("mods").join(ASI_FILENAME)).unwrap();
    let sig = sign_asi_bytes(&f.v2, ASI_FILENAME, "3.0.1", &f.signer).unwrap();
    let err = apply_verified_staged_update(
        &f.target,
        &StagedUpdatePayload {
            version: "3.0.1".to_owned(),
            asi_asset_name: ASI_FILENAME.to_owned(),
            asi_bytes: f.v2.clone(),
            asi_sig_json: sig.to_json(),
            signatures_toml: None,
            setup_exe: None,
            load_proxy: None,
        },
        &f.pubkey_hex,
    )
    .expect_err("the host copy cannot be written");
    assert!(matches!(err, InstallerError::UpdateApply(_)), "{err}");
    assert_eq!(
        fs::read(f.target.join(MODS_SUBDIR).join(ASI_FILENAME)).unwrap(),
        f.v1
    );
    assert_eq!(
        fs::read_to_string(f.target.join(VERSION_FILENAME))
            .unwrap()
            .trim(),
        "3.0.0"
    );
    assert_eq!(read_installed_version(&f.target), "3.0.0");
    assert!(!f.target.join(UPDATE_JOURNAL_FILENAME).exists());

    // With the way clear, the same update puts the new module in both places.
    fs::remove_dir_all(f.target.join("bin").join("mods").join(ASI_FILENAME)).unwrap();
    apply_verified_staged_update(
        &f.target,
        &StagedUpdatePayload {
            version: "3.0.1".to_owned(),
            asi_asset_name: ASI_FILENAME.to_owned(),
            asi_bytes: f.v2.clone(),
            asi_sig_json: sig.to_json(),
            signatures_toml: None,
            setup_exe: None,
            load_proxy: None,
        },
        &f.pubkey_hex,
    )
    .unwrap();
    assert_eq!(
        fs::read(f.target.join("bin").join("mods").join(ASI_FILENAME)).unwrap(),
        f.v2
    );
    assert_eq!(read_installed_version(&f.target), "3.0.1");
    let _ = fs::remove_dir_all(f.target.parent().unwrap());
}

/// R25: the launch check looks at the files the game will load, not just whether they exist.
#[test]
fn the_launch_check_verifies_the_files_the_host_loads() {
    use americasm_installer::{UPDATE_JOURNAL_FILENAME, verify_installed_release_with};
    let f = install_v1("r25_check");
    let check = || verify_installed_release_with(&f.target, &f.pubkey_hex, None);
    assert_eq!(check().unwrap(), "3.0.0");
    let mods = f.target.join(MODS_SUBDIR);

    // A damaged module.
    let mut bad = f.v1.clone();
    bad[10] ^= 1;
    fs::write(mods.join(ASI_FILENAME), &bad).unwrap();
    assert!(matches!(check(), Err(InstallerError::Integrity(_))));
    fs::write(mods.join(ASI_FILENAME), &f.v1).unwrap();
    assert!(check().is_ok());

    // A missing sidecar.
    let sidecar = fs::read(mods.join(ASI_SIDECAR_FILENAME)).unwrap();
    fs::remove_file(mods.join(ASI_SIDECAR_FILENAME)).unwrap();
    assert!(check().is_err());
    fs::write(mods.join(ASI_SIDECAR_FILENAME), &sidecar).unwrap();

    // An edited profile beside the module.
    let profile = fs::read(mods.join("americasm-signatures.toml")).unwrap();
    fs::write(mods.join("americasm-signatures.toml"), b"[signatures]\n").unwrap();
    assert!(check().is_err());
    fs::write(mods.join("americasm-signatures.toml"), &profile).unwrap();

    // A host that loads its own copy: a stale copy there fails the check.
    fs::create_dir_all(f.target.join("bin").join("mods")).unwrap();
    fs::write(f.target.join("bin").join("vodka.exe"), b"MZ").unwrap();
    assert!(check().is_err(), "the host's copy is missing");
    fs::write(f.target.join("bin").join("mods").join(ASI_FILENAME), &f.v1).unwrap();
    fs::write(
        f.target
            .join("bin")
            .join("mods")
            .join("americasm-signatures.toml"),
        &profile,
    )
    .unwrap();
    assert!(check().is_ok());
    fs::write(f.target.join("bin").join("mods").join(ASI_FILENAME), &f.v2).unwrap();
    assert!(check().is_err(), "the host's copy is another build");
    fs::write(f.target.join("bin").join("mods").join(ASI_FILENAME), &f.v1).unwrap();

    // Another release key.
    let other = encode_ed25519_pubkey_hex(
        &PlayerIdentity::from_secret_bytes([0x55u8; 32]).verifying_key_bytes(),
    );
    assert!(verify_installed_release_with(&f.target, &other, None).is_err());

    // An update that was cut short and not finished.
    fs::write(f.target.join(UPDATE_JOURNAL_FILENAME), b"x").unwrap();
    assert!(check().is_err());
    let _ = fs::remove_dir_all(f.target.parent().unwrap());
}

/// R26: an offline release without its signature profile is refused before anything is
/// written.
#[test]
fn an_install_without_the_signature_profile_changes_nothing() {
    let root = temp("r26_profile");
    let target = root.join("game");
    let release = root.join("release");
    fs::create_dir_all(&target).unwrap();
    fs::create_dir_all(&release).unwrap();
    let signer = PlayerIdentity::from_secret_bytes([0x24u8; 32]);
    let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
    let asi = pseudo_binary(4096, 3);
    fs::write(release.join(ASI_FILENAME), &asi).unwrap();
    sign_asi_bytes(&asi, ASI_FILENAME, "1.0.0", &signer)
        .unwrap()
        .save_json(&release.join(ASI_SIDECAR_FILENAME))
        .unwrap();
    let err = install_verified(&InstallRequest {
        target_dir: target.clone(),
        asi_path: release.join(ASI_FILENAME),
        sig_path: release.join(ASI_SIDECAR_FILENAME),
        expected_pubkey_hex: pubkey_hex,
        expected_version: None,
    })
    .expect_err("a release without its profile is incomplete");
    assert!(
        format!("{err}").contains("americasm-signatures.toml"),
        "{err}"
    );
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0, "nothing written");
    let _ = fs::remove_dir_all(&root);
}

/// R21 follow-up: leftovers of our own files are cleaned up wherever the installer writes them
/// (the host's mod folders, `bin\`, the per-user folder of a host), and a leftover with a
/// system library's name only when it is our pass-through library.
#[test]
fn cleanup_reaches_every_folder_the_installer_writes_and_only_our_files() {
    use americasm_installer::cleanup_stale_old_files_with;
    let f = install_v1("r21_dirs");
    let bin = f.target.join("bin");
    fs::create_dir_all(bin.join("mods")).unwrap();
    fs::write(bin.join("vodka.exe"), b"MZ").unwrap();
    let ours = [
        bin.join("mods").join("americasm.asi.old"),
        bin.join("mods").join("americasm-signatures.toml.bak.12.3"),
        bin.join("AmericasM-Setup.exe.old"),
        bin.join("launch-americasm.ps1.bak.4.5"),
        bin.join("xinput1_4.dll.old"),
        f.target.join("Play-AmericasM.cmd.bak.1.2"),
        f.target.join(MODS_SUBDIR).join("americasm.asi.stage.7.8"),
        f.target
            .join(MODS_SUBDIR)
            .join("americasm.asi.tmp.7.8.1a2b"),
        f.target
            .join("data-mp")
            .join("americasm-install.json.bak.3.4"),
    ];
    for p in &ours {
        fs::write(p, b"leftover").unwrap();
    }
    fs::write(bin.join("xinput1_4.dll.old"), b"MZ AMERICASM-LOAD-PROXY-V1").unwrap();
    let foreign = [
        bin.join("version.dll.old"),
        bin.join("mods").join("othermod.asi.old"),
        bin.join("game.exe.bak.1.2"),
    ];
    for p in &foreign {
        fs::write(p, b"not ours").unwrap();
    }
    assert_eq!(
        cleanup_stale_old_files_with(&f.target, None).unwrap(),
        ours.len()
    );
    for p in &ours {
        assert!(!p.exists(), "{}", p.display());
    }
    for p in &foreign {
        assert!(p.exists(), "{}", p.display());
    }

    // A host that loads `.dll` mods from a per-user folder.
    let lad = f.target.parent().unwrap().join("lad");
    let victory_mods = lad.join("victory").join("mods");
    fs::create_dir_all(&victory_mods).unwrap();
    fs::remove_file(bin.join("vodka.exe")).unwrap();
    fs::write(bin.join("victory.exe"), b"MZ").unwrap();
    fs::write(victory_mods.join("americasm.dll.old"), b"leftover").unwrap();
    fs::write(victory_mods.join("other.dll.old"), b"not ours").unwrap();
    assert_eq!(
        cleanup_stale_old_files_with(&f.target, Some(&lad)).unwrap(),
        1
    );
    assert!(!victory_mods.join("americasm.dll.old").exists());
    assert!(victory_mods.join("other.dll.old").exists());
    let _ = fs::remove_dir_all(f.target.parent().unwrap());
}

/// The lock that keeps a second Setup from undoing a running update is not left behind.
#[test]
fn a_finished_update_leaves_no_lock_or_journal() {
    use americasm_installer::{UPDATE_JOURNAL_FILENAME, UPDATE_LOCK_FILENAME};
    let f = install_v1("lock_gone");
    assert!(!f.target.join(UPDATE_LOCK_FILENAME).exists());
    assert!(!f.target.join(UPDATE_JOURNAL_FILENAME).exists());
    let _ = fs::remove_dir_all(f.target.parent().unwrap());
}
