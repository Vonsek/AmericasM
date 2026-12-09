use std::fs;
use std::path::{Path, PathBuf};

use americasm::diag_log::{DIAGNOSTIC_LOG_FILENAME, resolve_log_paths_with_appdata};
use americasm::isolation::resolve_data_dir_with_appdata_env;
use americasm::sp_isolation::guard_mp_write_path;

#[test]
fn guard_mp_write_path_allows_appdata_kvp_logs_app_and_rejects_sp_and_leonardo() {
    let allowed = [
        r"C:\Users\Lucas\AppData\Local\AmericasM\data-mp\known_servers.json",
        r"C:\Users\Lucas\AppData\Local\AmericasM\data-mp\keybinds.json",
        r"C:\Users\Lucas\AppData\Local\AmericasM\data-mp\identity.key",
        r"C:\Users\Lucas\AppData\Local\AmericasM\data-mp\kvp\player_stats.json",
        r"C:\Users\Lucas\AppData\Local\AmericasM\data-mp\stream-cache\obj.bin",
        r"C:\Users\Lucas\AppData\Local\AmericasM\data-mp\nui-cache\index.html",
        r"C:\Users\Lucas\AppData\Local\AmericasM\data-mp\resource-cache\res.pak",
        r"C:\Users\Lucas\AppData\Local\AmericasM\data-mp\netdumps\cap.ampcap",
        r"C:\Users\Lucas\AppData\Local\AmericasM\data-mp\7952987A\settings.ini",
        r"C:\Users\Lucas\AppData\Local\AmericasM\logs\americasm.log",
        r"C:\Users\Lucas\AppData\Local\AmericasM\logs\americasm-play.log",
        r"C:\Users\Lucas\AppData\Local\AmericasM\logs\asi-crash.log",
        r"C:\Users\Lucas\AppData\Local\AmericasM\AmericasM.app\AmericasM.exe",
        r"C:\Users\Lucas\AppData\Local\AmericasM\AmericasM.app\launcher-config.json",
        r"D:\Data\CustomAppData\AmericasM\AmericasM.app\launcher-config.json",
    ];
    for raw in allowed {
        assert!(
            guard_mp_write_path(Path::new(raw)).is_ok(),
            "expected guard_mp_write_path to ALLOW '{raw}'"
        );
    }

    let forbidden = [
        r"K:\Larp Game\data\kvp\bad.json",
        r"K:\Larp Game\data.\kvp\bad.json",
        r"K:\Larp Game\data \settings.ini",
        r"K:\Larp Game\data\AmericasM.app\launcher-config.json",
        r"K:\Leonardo\game\data-mp\known_servers.json",
        r"K:\Leonardo\game\logs\americasm.log",
        r"\\?\K:\Leonardo\game\kvp\x.json",
        r"C:\Users\Lucas\AppData\Local\AmericasM\data-mp\options.ini",
        r"C:\Users\Lucas\AppData\Local\AmericasM\data-mp\controls.ini",
        r"C:\Users\Lucas\AppData\Local\AmericasM\logs\options.ini.",
        r"C:\Users\Lucas\AppData\Local\AmericasM\AmericasM.app\controls.ini ",
        r"C:\Users\Lucas\AppData\Local\AmericasM\data-mp\..\data\bad.json",
    ];
    for raw in forbidden {
        assert!(
            guard_mp_write_path(Path::new(raw)).is_err(),
            "expected guard_mp_write_path to REJECT '{raw}'"
        );
    }
}

#[test]
fn resolve_data_dir_prefers_env_then_appdata_then_dll_parent() {
    let tmp = std::env::temp_dir().join(format!(
        "americasm_asi_appdata_resolve_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp);
    let mods_dir = tmp.join("mods");
    fs::create_dir_all(&mods_dir).unwrap();

    // 1. AMERICASM_DATA_DIR wins over everything.
    assert_eq!(
        resolve_data_dir_with_appdata_env(
            Some(r"E:\Explicit\data-mp"),
            Some(r"F:\LarpData\data-mp"),
            Some(r"D:\OverrideAppData"),
            Some(r"C:\Users\Alice\AppData\Local"),
            None,
            Some(&mods_dir),
        ),
        PathBuf::from(r"E:\Explicit\data-mp")
    );

    // 2. LARP_DATA_DIR wins over AppData and dll_dir.
    assert_eq!(
        resolve_data_dir_with_appdata_env(
            None,
            Some(r"F:\LarpData\data-mp"),
            Some(r"D:\OverrideAppData"),
            Some(r"C:\Users\Alice\AppData\Local"),
            None,
            Some(&mods_dir),
        ),
        PathBuf::from(r"F:\LarpData\data-mp")
    );

    // 3. AMERICASM_APPDATA_DIR override -> `<override>\data-mp`.
    assert_eq!(
        resolve_data_dir_with_appdata_env(
            None,
            None,
            Some(r"D:\OverrideAppData"),
            Some(r"C:\Users\Alice\AppData\Local"),
            None,
            Some(&mods_dir),
        ),
        PathBuf::from(r"D:\OverrideAppData").join("data-mp")
    );

    // 4. %LOCALAPPDATA%\AmericasM\data-mp preferred over `<dll_parent>\data-mp`.
    assert_eq!(
        resolve_data_dir_with_appdata_env(
            None,
            None,
            None,
            Some(r"C:\Users\Alice\AppData\Local"),
            None,
            Some(&mods_dir),
        ),
        PathBuf::from(r"C:\Users\Alice\AppData\Local")
            .join("AmericasM")
            .join("data-mp")
    );

    // 5. AMERICASM_PORTABLE=1 skips AppData and resolves `<dll_parent>\data-mp`.
    assert_eq!(
        resolve_data_dir_with_appdata_env(
            None,
            None,
            Some(r"D:\OverrideAppData"),
            Some(r"C:\Users\Alice\AppData\Local"),
            Some("1"),
            Some(&mods_dir),
        ),
        tmp.join("data-mp")
    );

    // 6. Without env vars, `<target>\mods` falls back to `<target>\data-mp`.
    assert_eq!(
        resolve_data_dir_with_appdata_env(None, None, None, None, None, Some(&mods_dir)),
        tmp.join("data-mp")
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn diag_log_resolve_paths_with_appdata_honors_override_and_localappdata() {
    let mods_dir = Path::new(r"K:\Larp Game\mods");

    let with_override = resolve_log_paths_with_appdata(
        Some(Path::new(r"D:\CustomAppData\AmericasM")),
        Some(Path::new(r"C:\Users\Alice\AppData\Local")),
        Some(mods_dir),
    );
    assert_eq!(
        with_override[0],
        Path::new(r"D:\CustomAppData\AmericasM")
            .join("logs")
            .join(DIAGNOSTIC_LOG_FILENAME)
    );
    assert_eq!(
        with_override[1],
        Path::new(r"K:\Larp Game")
            .join("logs")
            .join(DIAGNOSTIC_LOG_FILENAME)
    );

    let with_lad = resolve_log_paths_with_appdata(
        None,
        Some(Path::new(r"C:\Users\Alice\AppData\Local")),
        Some(mods_dir),
    );
    assert_eq!(
        with_lad[0],
        Path::new(r"C:\Users\Alice\AppData\Local")
            .join("AmericasM")
            .join("logs")
            .join(DIAGNOSTIC_LOG_FILENAME)
    );
}
