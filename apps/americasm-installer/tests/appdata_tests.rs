use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use americasm_installer::{
    AppDataLauncherConfig, AppDataLayout, DATA_MP_SUBDIR, InstallOptions, PLAY_SHORTCUT_FILENAME,
    SP_DATA_SUBDIR, START_MENU_SUBDIR, bootstrap_single_exe_appdata, build_appdata_shortcut_specs,
    build_game_launch_spec, build_game_launch_spec_with_appdata, guard_installer_mp_write_path,
    hash_directory_tree_blake3, inspect_appdata_status, parse_americasm_deep_link,
    prepare_isolated_launch_dirs_with_appdata, read_appdata_launcher_config,
    write_appdata_launcher_config,
};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn fresh_temp_dir(label: &str) -> PathBuf {
    let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "americasm_appdata_test_{label}_{}_{}",
        std::process::id(),
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

fn seed_host_runtime(root: &Path) -> (PathBuf, PathBuf, String) {
    let runtime = root.join("Larp Game");
    let game_dir = root.join("GameFiles");
    let bin_dir = runtime.join("bin");
    let sp_data = runtime.join(SP_DATA_SUBDIR);
    let sp_profile = sp_data.join("7952987A");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&game_dir).unwrap();
    fs::create_dir_all(&sp_profile).unwrap();

    fs::write(bin_dir.join("larp.exe"), b"MZ-larp").unwrap();
    fs::write(game_dir.join("game_scarlett_master.exe"), b"MZ-game").unwrap();
    fs::write(
        runtime.join("game-dir.txt"),
        game_dir.to_string_lossy().as_bytes(),
    )
    .unwrap();
    fs::write(runtime.join("options.ini"), "frame_rate = 60\n").unwrap();
    fs::write(runtime.join("controls.ini"), "invert_y = 0\n").unwrap();
    fs::write(sp_profile.join("settings.ini"), "[Display]\nWidth=1920\n").unwrap();
    fs::write(sp_data.join("sp_save.bin"), b"SP-SAVE-NEVER-TOUCH").unwrap();

    let sp_hash = hash_directory_tree_blake3(&sp_data).unwrap();
    (runtime, game_dir, sp_hash)
}

#[test]
fn appdata_layout_resolve_env_precedence_and_canonical_paths() {
    let override_layout = AppDataLayout::resolve_with_env(
        Some(r"D:\CustomAppData\AmericasM"),
        Some(r"C:\Users\Alice\AppData\Local"),
        Some(r"C:\Users\Alice\AppData\Roaming"),
        Some("/home/alice"),
    )
    .expect("resolve override");
    assert_eq!(
        override_layout.root,
        PathBuf::from(r"D:\CustomAppData\AmericasM")
    );
    assert_eq!(
        override_layout.app_exe_path(),
        PathBuf::from(r"D:\CustomAppData\AmericasM\AmericasM.app\AmericasM.exe")
    );
    assert_eq!(
        override_layout.launcher_config_json_path(),
        PathBuf::from(r"D:\CustomAppData\AmericasM\AmericasM.app\launcher-config.json")
    );
    assert_eq!(
        override_layout.version_file_path(),
        PathBuf::from(r"D:\CustomAppData\AmericasM\AmericasM.app\americasm_version.txt")
    );
    assert_eq!(
        override_layout.signatures_toml_path(),
        PathBuf::from(r"D:\CustomAppData\AmericasM\AmericasM.app\americasm-signatures.toml")
    );
    assert_eq!(
        override_layout.known_servers_path(),
        PathBuf::from(r"D:\CustomAppData\AmericasM\data-mp\known_servers.json")
    );
    assert_eq!(
        override_layout.keybinds_path(),
        PathBuf::from(r"D:\CustomAppData\AmericasM\data-mp\keybinds.json")
    );
    assert_eq!(
        override_layout.kvp_dir(),
        PathBuf::from(r"D:\CustomAppData\AmericasM\data-mp\kvp")
    );
    assert_eq!(
        override_layout.stream_cache_dir(),
        PathBuf::from(r"D:\CustomAppData\AmericasM\data-mp\stream-cache")
    );
    assert_eq!(
        override_layout.nui_cache_dir(),
        PathBuf::from(r"D:\CustomAppData\AmericasM\data-mp\nui-cache")
    );
    assert_eq!(
        override_layout.resource_cache_dir(),
        PathBuf::from(r"D:\CustomAppData\AmericasM\data-mp\resource-cache")
    );
    assert_eq!(
        override_layout.netdumps_dir(),
        PathBuf::from(r"D:\CustomAppData\AmericasM\data-mp\netdumps")
    );
    assert_eq!(
        override_layout.identity_key_path(),
        PathBuf::from(r"D:\CustomAppData\AmericasM\data-mp\identity.key")
    );
    assert_eq!(
        override_layout.settings_ini_path(),
        PathBuf::from(r"D:\CustomAppData\AmericasM\data-mp\7952987A\settings.ini")
    );
    assert_eq!(
        override_layout.americasm_log_path(),
        PathBuf::from(r"D:\CustomAppData\AmericasM\logs\americasm.log")
    );
    assert_eq!(
        override_layout.play_log_path(),
        PathBuf::from(r"D:\CustomAppData\AmericasM\logs\americasm-play.log")
    );
    assert_eq!(
        override_layout.asi_crash_log_path(),
        PathBuf::from(r"D:\CustomAppData\AmericasM\logs\asi-crash.log")
    );

    let lad_layout = AppDataLayout::resolve_with_env(
        None,
        Some(r"C:\Users\Alice\AppData\Local"),
        Some(r"C:\Users\Alice\AppData\Roaming"),
        None,
    )
    .expect("resolve LOCALAPPDATA");
    assert_eq!(
        lad_layout.root,
        PathBuf::from(r"C:\Users\Alice\AppData\Local").join("AmericasM")
    );
}

#[test]
fn bootstrap_single_exe_appdata_migrates_legacy_and_leaves_sp_untouched() {
    let root = fresh_temp_dir("bootstrap");
    let (runtime, _game_dir, sp_hash_before) = seed_host_runtime(&root);
    let options_before = fs::read(runtime.join("options.ini")).unwrap();
    let controls_before = fs::read(runtime.join("controls.ini")).unwrap();

    // Seed legacy `<target>\data-mp\` user files.
    let legacy_data_mp = runtime.join(DATA_MP_SUBDIR);
    fs::create_dir_all(&legacy_data_mp).unwrap();
    fs::write(
        legacy_data_mp.join("known_servers.json"),
        b"{\"servers\":[]}",
    )
    .unwrap();
    fs::write(legacy_data_mp.join("keybinds.json"), b"{\"bindings\":[]}").unwrap();
    fs::write(legacy_data_mp.join("identity.key"), b"ED25519-TEST-KEY").unwrap();

    // Seed a simulated single-exe running from Downloads.
    let downloads = root.join("Downloads");
    fs::create_dir_all(&downloads).unwrap();
    let downloaded_exe = downloads.join("AmericasM-Setup.exe");
    fs::write(&downloaded_exe, b"MZ-SINGLE-EXE-PAYLOAD").unwrap();

    let appdata_root = root.join("LocalAppData").join("AmericasM");
    let layout = AppDataLayout::from_root(&appdata_root);
    assert!(!layout.is_initialized());

    let report = bootstrap_single_exe_appdata(&downloaded_exe, Some(&runtime), &layout)
        .expect("bootstrap single-exe appdata");
    assert!(report.copied_exe);
    assert!(!report.skipped_same_exe);
    assert_eq!(
        report.persisted_target_dir.as_deref(),
        Some(runtime.as_path())
    );
    assert_eq!(
        report.migrated_files,
        vec![
            "known_servers.json".to_owned(),
            "keybinds.json".to_owned(),
            "identity.key".to_owned(),
        ]
    );
    assert!(layout.is_initialized());
    assert!(layout.app_dir.is_dir());
    assert!(layout.data_mp_dir.is_dir());
    assert!(layout.kvp_dir().is_dir());
    assert!(layout.logs_dir.is_dir());
    assert_eq!(
        fs::read(layout.app_exe_path()).unwrap(),
        b"MZ-SINGLE-EXE-PAYLOAD"
    );
    assert_eq!(
        fs::read(layout.known_servers_path()).unwrap(),
        b"{\"servers\":[]}"
    );
    assert_eq!(
        fs::read(layout.keybinds_path()).unwrap(),
        b"{\"bindings\":[]}"
    );
    assert_eq!(
        fs::read(layout.identity_key_path()).unwrap(),
        b"ED25519-TEST-KEY"
    );

    // Legacy user files MUST remain untouched (read-only migration never deletes user data).
    assert!(legacy_data_mp.join("known_servers.json").is_file());
    assert!(legacy_data_mp.join("keybinds.json").is_file());
    assert!(legacy_data_mp.join("identity.key").is_file());

    // HKCU protocol spec points to `AmericasM.app\AmericasM.exe --connect-uri "%1"`.
    assert!(
        report
            .protocol_spec
            .command_value
            .contains(&layout.app_exe_path().to_string_lossy().into_owned())
    );
    assert!(
        report
            .protocol_spec
            .command_value
            .ends_with("--connect-uri \"%1\"")
    );

    // Persisted `launcher-config.json` resolves `target_runtime_dir`.
    let cfg = read_appdata_launcher_config(&layout).unwrap();
    assert_eq!(cfg.target_runtime_dir.as_deref(), Some(runtime.as_path()));

    // Status inspection reflects populated layout.
    let status = inspect_appdata_status(&layout);
    assert!(status.initialized);
    assert!(status.app_exe_present);
    assert!(status.data_mp_present);
    assert!(status.kvp_dir_present);
    assert!(status.logs_dir_present);
    assert!(status.known_servers_present);
    assert!(status.keybinds_present);
    assert!(status.identity_key_present);
    assert_eq!(
        status.target_runtime_dir.as_deref(),
        Some(runtime.as_path())
    );

    // Running again from `AmericasM.app\AmericasM.exe` skips self-copy and never overwrites AppData files.
    fs::write(layout.known_servers_path(), b"{\"servers\":[\"newer\"]}").unwrap();
    let second = bootstrap_single_exe_appdata(&layout.app_exe_path(), Some(&runtime), &layout)
        .expect("re-run bootstrap from self-installed exe");
    assert!(!second.copied_exe);
    assert!(second.skipped_same_exe);
    assert!(second.migrated_files.is_empty());
    assert_eq!(
        fs::read(layout.known_servers_path()).unwrap(),
        b"{\"servers\":[\"newer\"]}"
    );

    // Proof: SP `data\`, `options.ini`, and `controls.ini` are 100% untouched.
    let sp_hash_after = hash_directory_tree_blake3(&runtime.join(SP_DATA_SUBDIR)).unwrap();
    assert_eq!(sp_hash_before, sp_hash_after);
    assert_eq!(
        fs::read(runtime.join("options.ini")).unwrap(),
        options_before
    );
    assert_eq!(
        fs::read(runtime.join("controls.ini")).unwrap(),
        controls_before
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn appdata_launcher_config_persistence_and_hub_shortcuts() {
    let root = fresh_temp_dir("cfg_shortcuts");
    let layout = AppDataLayout::from_root(root.join("AmericasM"));

    let cfg = AppDataLauncherConfig {
        target_runtime_dir: Some(PathBuf::from(r"K:\Larp Game")),
        auto_update_on_launch: false,
        series_s_mode: true,
    };
    write_appdata_launcher_config(&layout, &cfg).expect("write launcher-config.json");
    let loaded = read_appdata_launcher_config(&layout).expect("read launcher-config.json");
    assert_eq!(loaded, cfg);

    let desktop = root.join("Desktop");
    let programs = root.join("StartMenuPrograms");
    let specs = build_appdata_shortcut_specs(
        &layout,
        &InstallOptions::default(),
        Some(&desktop),
        Some(&programs),
    );
    assert_eq!(specs.len(), 2);
    for spec in &specs {
        assert_eq!(spec.target_exe, layout.app_exe_path());
        assert_eq!(spec.arguments, "--hub");
        assert_eq!(spec.icon_path, layout.app_exe_path());
        assert_eq!(spec.icon_index, 0);
    }
    assert_eq!(specs[0].link_path, desktop.join(PLAY_SHORTCUT_FILENAME));
    assert_eq!(
        specs[1].link_path,
        programs
            .join(START_MENU_SUBDIR)
            .join(PLAY_SHORTCUT_FILENAME)
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn appdata_launch_spec_and_prepare_dirs_share_cache_and_copy_settings_once_without_touching_sp() {
    let root = fresh_temp_dir("launch_spec");
    let (runtime, _game_dir, sp_hash_before) = seed_host_runtime(&root);
    let options_before = fs::read(runtime.join("options.ini")).unwrap();
    let controls_before = fs::read(runtime.join("controls.ini")).unwrap();

    let layout = AppDataLayout::from_root(root.join("LocalAppData").join("AmericasM"));
    let target = parse_americasm_deep_link("americasm://connect/127.0.0.1:30120").unwrap();

    let spec = build_game_launch_spec_with_appdata(&runtime, Some(&target), true, Some(&layout))
        .expect("build appdata launch spec");
    assert_eq!(
        spec.env.get("LARP_DATA_DIR").map(String::as_str),
        Some(layout.data_mp_dir.to_string_lossy().as_ref())
    );
    assert_eq!(
        spec.env.get("AMERICASM_DATA_DIR").map(String::as_str),
        Some(layout.data_mp_dir.to_string_lossy().as_ref())
    );
    assert_eq!(
        spec.env.get("LARP_CACHE_DIR").map(String::as_str),
        Some(runtime.join("cache").to_string_lossy().as_ref()),
        "AppData mode must still share <target>\\cache\\ for pre-warmed shaders"
    );
    assert_eq!(spec.log_file, layout.play_log_path());
    assert_eq!(spec.env.get("LARP_MP").map(String::as_str), Some("0"));
    assert_eq!(spec.env.get("AMERICASM_MP").map(String::as_str), Some("1"));
    assert_eq!(
        spec.env.get("AMERICASM_SERVER").map(String::as_str),
        Some("127.0.0.1:30120")
    );
    assert_eq!(spec.env.get("LARP_SERIES_S").map(String::as_str), Some("1"));

    // Prepare isolated AppData dirs -> copies SP settings.ini read-only once into AppData data-mp.
    prepare_isolated_launch_dirs_with_appdata(&runtime, Some(&layout))
        .expect("prepare appdata launch dirs");
    assert!(layout.data_mp_dir.is_dir());
    assert!(layout.kvp_dir().is_dir());
    assert!(layout.logs_dir.is_dir());
    assert!(runtime.join("cache").is_dir());
    assert_eq!(
        fs::read_to_string(layout.settings_ini_path()).unwrap(),
        "[Display]\nWidth=1920\n"
    );

    // Existing AppData settings.ini is NOT overwritten on subsequent launches.
    fs::write(layout.settings_ini_path(), "[Display]\nWidth=2560\n").unwrap();
    prepare_isolated_launch_dirs_with_appdata(&runtime, Some(&layout)).unwrap();
    assert_eq!(
        fs::read_to_string(layout.settings_ini_path()).unwrap(),
        "[Display]\nWidth=2560\n"
    );

    // Portable mode (`build_game_launch_spec`) retains full backward compatibility.
    let portable_spec = build_game_launch_spec(&runtime).expect("portable spec");
    assert_eq!(
        portable_spec.env.get("LARP_DATA_DIR").map(String::as_str),
        Some(runtime.join(DATA_MP_SUBDIR).to_string_lossy().as_ref())
    );

    // SP `data\`, `options.ini`, and `controls.ini` remain 100% untouched.
    let sp_hash_after = hash_directory_tree_blake3(&runtime.join(SP_DATA_SUBDIR)).unwrap();
    assert_eq!(sp_hash_before, sp_hash_after);
    assert_eq!(
        fs::read(runtime.join("options.ini")).unwrap(),
        options_before
    );
    assert_eq!(
        fs::read(runtime.join("controls.ini")).unwrap(),
        controls_before
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn installer_sp_write_guard_allows_appdata_layout_and_rejects_sp_and_escapes() {
    let allowed = [
        r"C:\Users\Lucas\AppData\Local\AmericasM\data-mp\known_servers.json",
        r"C:\Users\Lucas\AppData\Local\AmericasM\data-mp\kvp\player_stats.json",
        r"C:\Users\Lucas\AppData\Local\AmericasM\data-mp\7952987A\settings.ini",
        r"C:\Users\Lucas\AppData\Local\AmericasM\logs\americasm-play.log",
        r"C:\Users\Lucas\AppData\Local\AmericasM\logs\americasm.log",
        r"C:\Users\Lucas\AppData\Local\AmericasM\AmericasM.app\AmericasM.exe",
        r"C:\Users\Lucas\AppData\Local\AmericasM\AmericasM.app\launcher-config.json",
        r"D:\Data\CustomRoot\AmericasM\AmericasM.app\launcher-config.json",
    ];
    for p in allowed {
        assert!(
            guard_installer_mp_write_path(Path::new(p)).is_ok(),
            "expected guard_installer_mp_write_path to ALLOW '{p}'"
        );
    }

    let forbidden = [
        r"K:\Larp Game\data\kvp\bad.json",
        r"K:\Larp Game\data.\kvp\bad.json",
        r"K:\Larp Game\data \logs\bad.log",
        r"K:\Larp Game\data\AmericasM.app\AmericasM.exe",
        r"K:\Leonardo\game\AmericasM.app\AmericasM.exe",
        r"K:\Leonardo\game\logs\americasm.log",
        r"C:\Users\Lucas\AppData\Local\AmericasM\data-mp\options.ini",
        r"C:\Users\Lucas\AppData\Local\AmericasM\data-mp\controls.ini",
        r"C:\Users\Lucas\AppData\Local\AmericasM\AmericasM.app\options.ini.",
        r"C:\Users\Lucas\AppData\Local\AmericasM\logs\controls.ini ",
        r"C:\Users\Lucas\AppData\Local\AmericasM\data-mp\..\data\bad.json",
        r"C:\Users\Lucas\AppData\Local\AmericasM\random.txt",
    ];
    for p in forbidden {
        assert!(
            guard_installer_mp_write_path(Path::new(p)).is_err(),
            "expected guard_installer_mp_write_path to REJECT '{p}'"
        );
    }
}
