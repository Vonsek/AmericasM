//! Source-derived launcher fixtures. No downloaded binaries or game processes.
//! See docs/PORTWATCH_HOSTS.md for the snapshot and the limits of these checks.

use std::fs;
use std::path::{Path, PathBuf};

use americasm_installer::host::{
    HostSource, check_host_runtimes, detect_host, scan_host_program,
};
use americasm_installer::wizard::build_game_launch_spec_with_appdata;
use americasm_installer::{AMERICASM_APPDATA_DIR_ENV, AppDataLayout};

/// The AppData folder a portable launch falls back to for a host cache that must sit outside
/// the runtime (VODKA, Hyperport). Points `AMERICASM_APPDATA_DIR` at a folder of this test
/// process, so no test reads or fills the player's real `%LOCALAPPDATA%\AmericasM`.
fn default_appdata() -> &'static AppDataLayout {
    static LAYOUT: std::sync::OnceLock<AppDataLayout> = std::sync::OnceLock::new();
    LAYOUT.get_or_init(|| {
        let root =
            std::env::temp_dir().join(format!("americasm_default_appdata_{}", std::process::id()));
        // SAFETY: the standard library serializes its environment access, and nothing in this
        // test process reads the environment outside it.
        unsafe { std::env::set_var(AMERICASM_APPDATA_DIR_ENV, &root) };
        AppDataLayout::from_root(root)
    })
}

// Executable, data/cache prefix, Run accepts --stream-budget, folder mod-loader marker.
const HOSTS: &[(&str, &str, bool, bool)] = &[
    ("kovak.exe", "KOVAK", true, true),
    ("vcrr.exe", "VCRR", true, true),
    ("palmline.exe", "PALMLINE", true, true),
    ("vodka.exe", "LARP", true, true),
    ("larp.exe", "LARP", true, true),
    ("clancy.exe", "CLANCY", true, true),
    ("boxon.exe", "BOXON", false, false),
    ("bandaid.exe", "LARP", true, false),
    ("vigilante.exe", "VIGILANTE", true, true),
    ("kestrel-next.exe", "KN", true, true),
    ("port.exe", "PORT", true, true),
    ("MiniXS.exe", "LARP", true, true),
    ("flint-vi.exe", "LARP", true, true),
    ("victory.exe", "VICTORY", false, false),
    ("darner.exe", "DARNER", false, false),
    ("ctavi.exe", "CTAVI", false, false),
    ("fatality.exe", "VICTORY", false, false),
    ("DarlingLucia.exe", "LARP", true, true),
    ("godfather.exe", "GODFATHER", true, true),
    ("MiamiViceRuntime.exe", "MIVC", true, true),
    ("longroad.exe", "LONGROAD", false, false),
    ("sixmoon.exe", "SIXMOON", false, false),
    ("victory.exe", "VICTORY", false, true),
    // Newly source-verified PortWatch Lab repositories (19 repos -> 12 new larp/victory-line
    // launcher configs + clean-room Ravana tested separately below).
    ("VI-SP.exe", "VI", true, true),
    ("nocx.exe", "NOCX", true, true),
    ("foolery-larp.exe", "FOOLERY", true, true),
    ("Thanos Larp.exe", "THANOS", true, true),
    ("revive-runtime.exe", "VICTORYX", true, true),
    ("victory-amd.exe", "VICTORY", false, false),
    ("hyperport.exe", "HYPERPORT", true, true),
    ("delphinium.exe", "DELPHINIUM", true, true),
    ("Orla.exe", "ORLA", false, false),
    ("ReVictory-RDNA3.exe", "LARP", true, true),
    ("leila.exe", "LEILA", true, true),
    ("sixmoon.exe", "SIXMOON", true, true),
];

fn fixture(name: &str, prefix: &str, budget: bool, folder: bool, in_bin: bool) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "am35-{}-{name}-{folder}-{in_bin}",
        std::process::id()
    ));
    let game = dir.join("Game Files");
    let install = dir.join("Runtime");
    let exe_dir = if in_bin {
        install.join("bin")
    } else {
        install.clone()
    };
    fs::create_dir_all(&exe_dir).unwrap();
    fs::create_dir_all(&game).unwrap();
    fs::write(game.join("game_scarlett_master.exe"), b"MZ").unwrap();
    fs::write(install.join("game-dir.txt"), game.to_str().unwrap()).unwrap();
    fs::write(install.join("options.ini"), "stream_budget = 8192\n").unwrap();

    // clap stores names and values separately. Pad out the variable count so
    // renamed binaries exercise content detection just like a large package.
    let mut markers =
        format!("MZ run execute console series-s series-x {prefix}_DATA_DIR {prefix}_CACHE_DIR ");
    for n in 0..30 {
        markers.push_str(&format!("{prefix}_OPTION_{n} "));
    }
    if budget {
        markers.push_str("stream-budget ");
    }
    if folder {
        markers.push_str(&format!("{prefix}_NO_MODS "));
    }
    fs::write(exe_dir.join(name), markers).unwrap();
    install
}

#[test]
fn setup_distinguishes_flat_renamed_hosts_from_ordinary_tools() {
    let root = fixture("renamed.exe", "LARP", true, true, false);
    let is_host = americasm_installer::is_likely_host_runtime_dir(&root);
    fs::write(root.join("renamed.exe"), b"MZ tool").unwrap();
    let is_tool = americasm_installer::is_likely_host_runtime_dir(&root);
    fs::remove_dir_all(root.parent().unwrap()).unwrap();
    assert!(is_host);
    assert!(!is_tool);
}

#[test]
fn fallback_script_checks_split_console_markers_and_optional_budget() {
    let root = fixture("fallback.exe", "VICTORY", false, false, true);
    americasm_installer::write_launcher_script(&root).unwrap();
    let script = fs::read_to_string(root.join("bin/launch-americasm.ps1")).unwrap();
    fs::remove_dir_all(root.parent().unwrap()).unwrap();
    assert!(script.contains(".Contains('series-x')"));
    assert!(script.contains(".Contains('series-s')"));
    assert!(script.contains(".Contains('console')"));
    assert!(script.contains(".Contains('stream-budget')"));
}

#[test]
fn source_layouts_route_saves_and_only_send_supported_run_options() {
    let default_cache = default_appdata().data_mp_dir.join("host-cache");
    let mut failures = Vec::new();
    for &(name, prefix, budget, folder) in HOSTS {
        for in_bin in [false, true] {
            let root = fixture(name, prefix, budget, folder, in_bin);
            for series_s in [false, true] {
                let result = build_game_launch_spec_with_appdata(&root, None, series_s, None);
                let spec = match result {
                    Ok(spec) => spec,
                    Err(err) => {
                        failures.push(format!("{name}: {err}"));
                        break;
                    }
                };
                let expected = if in_bin {
                    root.join("bin")
                } else {
                    root.clone()
                };
                assert_eq!(spec.larp_exe, expected.join(name));
                assert_eq!(
                    spec.env[&format!("{prefix}_DATA_DIR")],
                    root.join("data-mp").to_string_lossy(),
                    "{name}"
                );
                // VODKA and Hyperport refuse a cache inside their folder; others keep `cache\`.
                let cache = Path::new(&spec.env[&format!("{prefix}_CACHE_DIR")]).to_path_buf();
                if matches!(name, "vodka.exe" | "hyperport.exe") {
                    assert!(!cache.starts_with(&root), "{name}: {}", cache.display());
                    assert!(
                        cache.starts_with(&default_cache),
                        "{name}: {}",
                        cache.display()
                    );
                } else {
                    assert_eq!(cache, root.join("cache"), "{name}");
                }
                let console = if series_s { "series-s" } else { "series-x" };
                let mut args = vec!["--execute", "--console", console];
                if budget {
                    args.extend(["--stream-budget", "8192"]);
                }
                args.extend(["--", "-skipToIIS"]);
                assert_eq!(spec.args[0], "run");
                assert_eq!(spec.args[1], spec.game_exe.to_string_lossy());
                if spec.args[2..] != args {
                    failures.push(format!("{name}: {:?}", &spec.args[2..]));
                    break;
                }
            }
            fs::remove_dir_all(root.parent().unwrap()).unwrap();
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn delphinium_host_name_marker_selects_folder_mod_loader_without_no_mods() {
    let dir = std::env::temp_dir().join(format!("am35-delphinium-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let game = dir.join("Game Files");
    let install = dir.join("Runtime");
    fs::create_dir_all(&install).unwrap();
    fs::create_dir_all(&game).unwrap();
    fs::write(game.join("game_scarlett_master.exe"), b"MZ").unwrap();
    fs::write(install.join("game-dir.txt"), game.to_str().unwrap()).unwrap();
    fs::write(install.join("options.ini"), "stream_budget = 6144\n").unwrap();

    // Delphinium loads `.dll`/`.asi` from mods\ using DELPHINIUM_HOST_NAME without NO_MODS.
    let mut markers = String::from(
        "MZ run execute console series-s series-x stream-budget DELPHINIUM_DATA_DIR \
         DELPHINIUM_CACHE_DIR DELPHINIUM_HOST_NAME ",
    );
    for n in 0..30 {
        markers.push_str(&format!("DELPHINIUM_OPTION_{n} "));
    }
    fs::write(install.join("delphinium.exe"), markers).unwrap();

    let host = detect_host(&install).unwrap();
    assert_eq!(host.source, HostSource::Detected);
    assert_eq!(host.env_prefix, "DELPHINIUM");
    assert!(host.mod_loader_known);
    assert_eq!(host.mod_files, ["americasm.asi"]);

    let spec = build_game_launch_spec_with_appdata(&install, None, false, None).unwrap();
    assert_eq!(
        spec.env["DELPHINIUM_DATA_DIR"],
        install.join("data-mp").to_string_lossy()
    );
    assert_eq!(
        spec.env["DELPHINIUM_CACHE_DIR"],
        install.join("cache").to_string_lossy()
    );
    assert!(spec.args.windows(2).any(|w| w == ["--stream-budget", "6144"]));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn hyperport_builtin_sets_dual_prefix_vodka_mouse_fix_and_checks_d3d12() {
    for in_bin in [false, true] {
        let dir = std::env::temp_dir().join(format!(
            "am35-hyperport-{}-{in_bin}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let game = dir.join("Game Files");
        let install = dir.join("Runtime");
        let exe_dir = if in_bin {
            install.join("bin")
        } else {
            install.clone()
        };
        fs::create_dir_all(&exe_dir).unwrap();
        fs::create_dir_all(&game).unwrap();
        fs::write(game.join("game_scarlett_master.exe"), b"MZ").unwrap();
        fs::write(install.join("game-dir.txt"), game.to_str().unwrap()).unwrap();
        fs::write(install.join("options.ini"), "stream_budget = 8192\n").unwrap();

        // Simulate real Hyperport.exe: mostly LARP_* vars from larp-* crates + HYPERPORT_* + D3D12SDKPath.
        let mut markers = String::from(
            "MZ run execute console series-s series-x stream-budget D3D12SDKPath \
             HYPERPORT_DATA_DIR HYPERPORT_CACHE_DIR HYPERPORT_MODS_DIR HYPERPORT_NO_MODS \
             LARP_DATA_DIR LARP_CACHE_DIR ",
        );
        for n in 0..80 {
            markers.push_str(&format!("LARP_OPTION_{n} "));
        }
        fs::write(exe_dir.join("Hyperport.exe"), markers).unwrap();

        let host = detect_host(&install).unwrap();
        assert_eq!(host.source, HostSource::BuiltIn);
        assert_eq!(host.name, "hyperport");
        assert_eq!(host.env_prefix, "HYPERPORT");
        assert!(
            host.exe
                .file_name()
                .unwrap()
                .eq_ignore_ascii_case("Hyperport.exe")
        );

        // Missing D3D12\D3D12Core.dll must be caught by check_host_runtimes.
        let err = check_host_runtimes(&host).unwrap_err().to_string();
        assert!(err.contains("hyperport runtimes missing"), "{err}");
        fs::create_dir_all(exe_dir.join("D3D12")).unwrap();
        fs::write(exe_dir.join("D3D12").join("D3D12Core.dll"), b"MZ").unwrap();
        assert!(check_host_runtimes(&host).is_ok());

        // Hyperport refuses a cache inside its folder: a portable launch uses the default
        // AppData folder, under both prefixes. Resolve it before the spec so the override is set.
        let cache = default_appdata()
            .data_mp_dir
            .join("host-cache")
            .join("hyperport");
        let spec = build_game_launch_spec_with_appdata(&install, None, true, None).unwrap();
        assert_eq!(spec.env_prefix, "HYPERPORT");
        assert_eq!(
            spec.env["HYPERPORT_DATA_DIR"],
            install.join("data-mp").to_string_lossy()
        );
        assert_eq!(
            spec.env["LARP_DATA_DIR"],
            install.join("data-mp").to_string_lossy()
        );
        assert_eq!(spec.env["HYPERPORT_CACHE_DIR"], cache.to_string_lossy());
        assert_eq!(spec.env["LARP_CACHE_DIR"], cache.to_string_lossy());
        assert_eq!(
            spec.env["HYPERPORT_MODS_DIR"],
            install.join("mods").to_string_lossy()
        );
        assert_eq!(spec.env["LARP_MOUSE_RAW_THREAD"], "0");
        assert!(!spec.env.contains_key("HYPERPORT_DS_TRIGGERS"));
        assert!(!spec.env.contains_key("LARP_DS_TRIGGERS"));
        assert!(spec.args.windows(2).any(|w| w == ["--console", "series-s"]));
        assert!(spec.args.windows(2).any(|w| w == ["--stream-budget", "8192"]));
        fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn ravana_builtin_uses_custom_cli_and_ravana_saves_isolation() {
    for in_bin in [false, true] {
        let dir = std::env::temp_dir().join(format!(
            "am35-ravana-{}-{in_bin}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let game = dir.join("Game Files");
        let install = dir.join("Runtime");
        let exe_dir = if in_bin {
            install.join("bin")
        } else {
            install.clone()
        };
        fs::create_dir_all(&exe_dir).unwrap();
        fs::create_dir_all(&game).unwrap();
        fs::write(game.join("game_scarlett_master.exe"), b"MZ").unwrap();
        fs::write(install.join("game-dir.txt"), game.to_str().unwrap()).unwrap();
        // Clean-room Ravana carries RAVANA_SAVES/RAVANA_HOME rather than _DATA_DIR/_CACHE_DIR.
        fs::write(
            exe_dir.join("ravana.exe"),
            b"MZ RAVANA_HOME RAVANA_SAVES RAVANA_GAME_DIR RAVANA_CONSOLE",
        )
        .unwrap();

        let host = detect_host(&install).unwrap();
        assert_eq!(host.source, HostSource::BuiltIn);
        assert_eq!(host.name, "ravana");
        assert_eq!(host.env_prefix, "RAVANA");
        assert!(!host.mod_loader_known);
        assert!(host.isolation_known);

        let spec = build_game_launch_spec_with_appdata(&install, None, false, None).unwrap();
        assert_eq!(spec.env_prefix, "RAVANA");
        assert_eq!(
            spec.args,
            vec![
                "run".to_owned(),
                "--plain".to_owned(),
                "--game-dir".to_owned(),
                game.to_string_lossy().into_owned(),
            ]
        );
        assert_eq!(
            spec.env["RAVANA_SAVES"],
            install.join("data-mp").to_string_lossy()
        );
        assert_eq!(
            spec.env["AMERICASM_DATA_DIR"],
            install.join("data-mp").to_string_lossy()
        );
        assert!(!spec.env.contains_key("LOCALAPPDATA"));
        assert!(!spec.env.contains_key("APPDATA"));
        fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn vi_aio_two_letter_prefix_requires_mod_loader_marker() {
    let mut valid = String::from("MZ VI_DATA_DIR VI_CACHE_DIR VI_NO_MODS ");
    for n in 0..30 {
        valid.push_str(&format!("VI_OPT_{n} "));
    }
    let traits = scan_host_program(valid.as_bytes()).unwrap();
    assert_eq!(traits.env_prefix, "VI");
    assert!(traits.folder_mod_loader);

    let mut invalid = String::from("MZ ZZ_DATA_DIR ZZ_CACHE_DIR ");
    for n in 0..30 {
        invalid.push_str(&format!("ZZ_OPT_{n} "));
    }
    assert_eq!(scan_host_program(invalid.as_bytes()), None);
}

/// Lays out a host install like its release zip: `program` under `rel_dir`, a game folder,
/// `game-dir.txt`. Returns the install root.
fn release_layout(label: &str, rel_dir: &str, program: &str, markers: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("am40d-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let game = dir.join("Game Files");
    let install = dir.join("Runtime");
    let exe_dir = if rel_dir.is_empty() {
        install.clone()
    } else {
        install.join(rel_dir)
    };
    fs::create_dir_all(&exe_dir).unwrap();
    fs::create_dir_all(&game).unwrap();
    fs::write(game.join("game_scarlett_master.exe"), b"MZ").unwrap();
    fs::write(install.join("game-dir.txt"), game.to_str().unwrap()).unwrap();
    fs::write(exe_dir.join(program), markers).unwrap();
    install
}

/// Kelvaroq 0.3.1: the engine sits in `native\` beside the desktop launcher `Kelvaroq.exe`; it
/// is started directly with larp's command line, gets `KELVAROQ_*` folders and loads only the
/// `.dll` mods `KELVAROQ_MODS` names, from `%LOCALAPPDATA%\Kelvaroq\mods`.
#[test]
fn kelvaroq_engine_in_native_folder_gets_larp_line_and_named_dll_mod() {
    let markers = "MZ run play execute console series-s series-x stream-budget \
                   KELVAROQ_DATA_DIR KELVAROQ_CACHE_DIR KELVAROQ_MODS D3D12SDKPath";
    let install = release_layout("kelvaroq", "native", "kelvaroq-engine.exe", markers);
    // The desktop launcher in the root must not win over the engine.
    fs::write(install.join("Kelvaroq.exe"), "MZ desktop launcher play").unwrap();

    let host = detect_host(&install).unwrap();
    assert_eq!(host.source, HostSource::BuiltIn);
    assert_eq!(host.name, "kelvaroq");
    assert_eq!(host.exe, install.join("native").join("kelvaroq-engine.exe"));
    assert_eq!(host.env_prefix, "KELVAROQ");
    assert_eq!(host.mod_files, ["americasm.dll"]);
    assert!(host.mods_dirs[0].ends_with(r"\Kelvaroq\mods"));

    for series_s in [false, true] {
        let spec = build_game_launch_spec_with_appdata(&install, None, series_s, None).unwrap();
        assert_eq!(
            spec.env["KELVAROQ_DATA_DIR"],
            install.join("data-mp").to_string_lossy()
        );
        assert_eq!(spec.env["KELVAROQ_MODS"], "americasm.dll");
        let console = if series_s { "series-s" } else { "series-x" };
        assert_eq!(spec.env["AMERICASM_CONSOLE"], console);
        assert_eq!(spec.args[0], "run");
        assert!(spec.args.windows(2).any(|w| w == ["--console", console]));
        assert!(spec.args.iter().any(|a| a == "--execute"));
    }
    fs::remove_dir_all(install.parent().unwrap()).unwrap();
}

/// Yotikz v2.13: `bin\yotikz.exe` takes larp's command line, `YOTIKZ_*` folders, and loads the
/// `.asi` / `.dll` files of `mods\` beside its launcher (the folder above `bin\`).
#[test]
fn yotikz_layer_in_bin_gets_larp_line_and_root_mods() {
    let markers = "MZ run execute console series-s series-x stream-budget \
                   YOTIKZ_DATA_DIR YOTIKZ_CACHE_DIR YOTIKZ_NO_MODS LARP_NO_MODS";
    let install = release_layout("yotikz", "bin", "yotikz.exe", markers);
    fs::write(install.join("Yotikz.exe"), "MZ launcher").unwrap();

    let host = detect_host(&install).unwrap();
    assert_eq!(host.source, HostSource::BuiltIn);
    assert_eq!(host.name, "yotikz");
    assert_eq!(host.exe, install.join("bin").join("yotikz.exe"));
    assert_eq!(host.mods_dirs, [r"{root}\mods"]);
    assert_eq!(host.mod_files, ["americasm.asi"]);

    let spec = build_game_launch_spec_with_appdata(&install, None, true, None).unwrap();
    assert_eq!(
        spec.env["YOTIKZ_DATA_DIR"],
        install.join("data-mp").to_string_lossy()
    );
    assert_eq!(spec.args[0], "run");
    assert!(spec.args.windows(2).any(|w| w == ["--console", "series-s"]));
    assert_eq!(spec.args.last().map(String::as_str), Some("-skipToIIS"));
    fs::remove_dir_all(install.parent().unwrap()).unwrap();
}

/// A fork with its own `play` command line, described in a profile file, gets the console
/// mode through `{console}`.
#[test]
fn play_cli_profile_fills_console_placeholder() {
    let markers = "MZ play preload console series-s series-x PLAYFORK_DATA_DIR";
    let install = release_layout("playfork", "", "playfork.exe", markers);
    fs::write(
        install.join("americasm-hosts.toml"),
        "[[host]]\nexe = \"playfork.exe\"\nenv_prefix = \"PLAYFORK\"\n\
         launch_args = [\"play\", \"--console\", \"{console}\", \"{game_dir}\"]\n",
    )
    .unwrap();
    for (series_s, console) in [(false, "series-x"), (true, "series-s")] {
        let spec = build_game_launch_spec_with_appdata(&install, None, series_s, None).unwrap();
        let game_dir = spec.game_exe.parent().unwrap().to_string_lossy().into_owned();
        assert_eq!(spec.args, ["play", "--console", console, game_dir.as_str()]);
    }
    fs::remove_dir_all(install.parent().unwrap()).unwrap();
}
