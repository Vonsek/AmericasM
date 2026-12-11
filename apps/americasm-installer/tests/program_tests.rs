//! `AmericasM.exe` as the installed program, its Installed apps entry, the removal of files
//! earlier versions left, and the record of installed files.

use std::fs;
use std::path::{Path, PathBuf};

use americasm_installer::program::{
    RegValue, build_apps_entry, ensure_program_exe_from, is_own_program_bytes, is_program_exe_name,
    remove_legacy_files, update_install_record,
};
use americasm_installer::{INSTALL_RECORD_FILENAME, PROGRAM_EXE_FILENAME, uninstall};

/// Bytes that pass for a build of the program.
const FAKE_PROGRAM: &[u8] = b"MZ....AmericasM verified client installer, uninstaller....";

fn fresh_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("americasm-program-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("bin")).unwrap();
    fs::create_dir_all(dir.join("data")).unwrap();
    dir
}

/// larp's own files and the player's settings, which no step may change.
fn seed_untouchable(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let files: Vec<(PathBuf, Vec<u8>)> = vec![
        (
            dir.join("configure.cmd"),
            b"@echo off\r\npowershell -File \"%~dp0bin\\configure.ps1\"\r\n".to_vec(),
        ),
        (
            dir.join("series-x.cmd"),
            b"@echo off\r\npowershell -File \"%~dp0bin\\launch.ps1\" %*\r\npause\r\n".to_vec(),
        ),
        (
            dir.join("series-s.cmd"),
            b"@echo off\r\npowershell -File \"%~dp0bin\\launch.ps1\" -SeriesS %*\r\npause\r\n"
                .to_vec(),
        ),
        (
            dir.join("bin").join("launch.ps1"),
            b"$env:LARP_DATA_DIR = 'data'\r\n".to_vec(),
        ),
        (
            dir.join("bin").join("configure.ps1"),
            b"# configure\r\n".to_vec(),
        ),
        (dir.join("options.ini"), b"frame_rate=60\r\n".to_vec()),
        (dir.join("controls.ini"), b"jump=space\r\n".to_vec()),
        (
            dir.join("data").join("americasm-save.dat"),
            b"save".to_vec(),
        ),
    ];
    for (path, bytes) in &files {
        fs::write(path, bytes).unwrap();
    }
    files
}

fn assert_untouched(files: &[(PathBuf, Vec<u8>)]) {
    for (path, bytes) in files {
        assert_eq!(
            &fs::read(path).unwrap(),
            bytes,
            "{} changed",
            path.display()
        );
    }
}

#[test]
fn the_built_program_is_recognised_as_ours() {
    let exe = fs::read(env!("CARGO_BIN_EXE_AmericasM-Setup")).unwrap();
    assert!(is_own_program_bytes(&exe));
    assert!(!is_own_program_bytes(b"MZ some other program"));
    assert!(is_program_exe_name(Path::new(
        r"K:\Larp Game\AmericasM.exe"
    )));
    assert!(is_program_exe_name(Path::new(
        r"K:\Larp Game\americasm.EXE"
    )));
    assert!(!is_program_exe_name(Path::new(
        r"C:\Downloads\AmericasM-Setup.exe"
    )));
}

#[test]
fn old_launchers_go_only_when_their_content_is_ours() {
    let dir = fresh_dir("legacy");
    let keep = seed_untouchable(&dir);
    let stub = |flag: &str| {
        format!(
            "@echo off\r\npowershell -NoProfile -ExecutionPolicy Bypass -File \"%~dp0bin\\launch-mp.ps1\" {flag}%*\r\npause\r\n"
        )
    };
    fs::write(dir.join("multiplayer.cmd"), stub("")).unwrap();
    fs::write(dir.join("multiplayer-series-s.cmd"), stub("-SeriesS ")).unwrap();
    // Edited by the player: not ours any more.
    let edited = format!("{}set EXTRA=1\r\n", stub("-Probe "));
    fs::write(dir.join("multiplayer-probe.cmd"), &edited).unwrap();
    fs::write(
        dir.join("bin").join("launch-mp.ps1"),
        "# Starts the game in Multiplayer mode with isolated data-mp\\ saves\r\n$env:CTA_MP = '1'\r\n$env:AMERICASM_MP = '1'\r\n",
    )
    .unwrap();
    fs::write(
        dir.join("Play-AmericasM.cmd"),
        "@echo off\r\nsetlocal\r\n\"%TARGET_DIR%\\AmericasM-Setup.exe\" --launch\r\n",
    )
    .unwrap();
    fs::write(
        dir.join("bin").join("launch-americasm.ps1"),
        "# AmericasM Isolated Multiplayer Launcher (leaves singleplayer data\\ 100% untouched).\r\n",
    )
    .unwrap();
    fs::write(dir.join("AmericasM-Setup.exe"), FAKE_PROGRAM).unwrap();
    fs::write(dir.join("bin").join("AmericasM-Setup.exe"), FAKE_PROGRAM).unwrap();

    let removed = remove_legacy_files(&dir);
    for gone in [
        dir.join("multiplayer.cmd"),
        dir.join("multiplayer-series-s.cmd"),
        dir.join("bin").join("launch-mp.ps1"),
        dir.join("Play-AmericasM.cmd"),
        dir.join("bin").join("launch-americasm.ps1"),
    ] {
        assert!(!gone.exists(), "{} should be gone", gone.display());
        assert!(removed.contains(&gone));
    }
    assert_eq!(
        fs::read_to_string(dir.join("multiplayer-probe.cmd")).unwrap(),
        edited
    );
    // The old Setup copies stay until AmericasM.exe is in place.
    assert!(dir.join("AmericasM-Setup.exe").exists());
    assert!(dir.join("bin").join("AmericasM-Setup.exe").exists());

    fs::write(dir.join(PROGRAM_EXE_FILENAME), FAKE_PROGRAM).unwrap();
    // A file of that name that is not ours stays.
    fs::write(
        dir.join("bin").join("AmericasM-Setup.exe"),
        b"MZ someone else's",
    )
    .unwrap();
    remove_legacy_files(&dir);
    assert!(!dir.join("AmericasM-Setup.exe").exists());
    assert!(dir.join("bin").join("AmericasM-Setup.exe").exists());
    assert!(dir.join(PROGRAM_EXE_FILENAME).exists());
    assert_untouched(&keep);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_program_is_copied_into_the_game_folder_once() {
    let dir = fresh_dir("program");
    let downloads = fresh_dir("program-downloads");
    let setup = downloads.join("AmericasM-Setup.exe");
    fs::write(&setup, FAKE_PROGRAM).unwrap();

    let first = ensure_program_exe_from(&dir, &setup, "2.0.0").unwrap();
    assert_eq!(first.path, dir.join(PROGRAM_EXE_FILENAME));
    assert!(first.created);
    assert_eq!(fs::read(&first.path).unwrap(), FAKE_PROGRAM);
    let again = ensure_program_exe_from(&dir, &setup, "2.0.0").unwrap();
    assert!(!again.created);

    // Never copies a program that is not ours.
    let other = downloads.join("other.exe");
    fs::write(&other, b"MZ other").unwrap();
    assert!(ensure_program_exe_from(&dir, &other, "2.0.0").is_err());
    assert_eq!(fs::read(&first.path).unwrap(), FAKE_PROGRAM);
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&downloads);
}

#[test]
fn the_record_removes_files_a_version_dropped_only_while_unchanged() {
    let dir = fresh_dir("record");
    let keep = seed_untouchable(&dir);
    fs::create_dir_all(dir.join("mods")).unwrap();
    fs::write(dir.join("mods").join("americasm.asi"), b"asi v2").unwrap();
    fs::write(dir.join(PROGRAM_EXE_FILENAME), FAKE_PROGRAM).unwrap();
    assert!(update_install_record(&dir).unwrap().is_empty());
    let record_path = dir.join("data-mp").join(INSTALL_RECORD_FILENAME);
    let record = fs::read_to_string(&record_path).unwrap();
    assert!(record.contains("mods/americasm.asi"));
    assert!(record.contains(PROGRAM_EXE_FILENAME));

    // An older version shipped two more files; one of them the player changed since.
    let dropped = dir.join("americasm-old.dll");
    let changed = dir.join("americasm-tweaked.dll");
    fs::write(&dropped, b"old").unwrap();
    fs::write(&changed, b"player's own").unwrap();
    let hash = |b: &[u8]| blake3::hash(b).to_hex().to_string();
    let extra = format!(
        "{} americasm-old.dll\r\n{} americasm-tweaked.dll\r\n{} options.ini\r\n{} data/americasm-save.dat\r\n",
        hash(b"old"),
        hash(b"original"),
        hash(b"frame_rate=60\r\n"),
        hash(b"save"),
    );
    fs::write(&record_path, format!("{record}{extra}")).unwrap();

    let removed = update_install_record(&dir).unwrap();
    assert_eq!(removed, vec![dropped.clone()]);
    assert!(!dropped.exists());
    assert!(changed.exists());
    assert!(dir.join("mods").join("americasm.asi").exists());
    let rewritten = fs::read_to_string(&record_path).unwrap();
    assert!(!rewritten.contains("americasm-old.dll"));
    assert!(!rewritten.contains("options.ini"));
    assert_untouched(&keep);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn uninstall_takes_the_program_old_launchers_and_recorded_files() {
    let dir = fresh_dir("uninstall");
    let keep = seed_untouchable(&dir);
    fs::create_dir_all(dir.join("mods")).unwrap();
    fs::write(dir.join("mods").join("americasm.asi"), b"asi").unwrap();
    fs::write(dir.join(PROGRAM_EXE_FILENAME), FAKE_PROGRAM).unwrap();
    fs::write(
        dir.join("multiplayer.cmd"),
        "@echo off\r\npowershell -File \"%~dp0bin\\launch-mp.ps1\" %*\r\npause\r\n",
    )
    .unwrap();
    fs::write(dir.join("americasm-extra.dll"), b"extra").unwrap();
    fs::create_dir_all(dir.join("logs")).unwrap();
    fs::write(dir.join("logs").join("americasm-play.log"), b"game output").unwrap();
    update_install_record(&dir).unwrap();
    let record_path = dir.join("data-mp").join(INSTALL_RECORD_FILENAME);
    let mut record = fs::read_to_string(&record_path).unwrap();
    record.push_str(&format!(
        "{} americasm-extra.dll\r\n",
        blake3::hash(b"extra").to_hex()
    ));
    fs::write(&record_path, record).unwrap();

    let report = uninstall(&dir, false).unwrap();
    assert!(report.removed_asi);
    assert!(report.pending_after_exit.is_empty());
    for gone in [
        dir.join(PROGRAM_EXE_FILENAME),
        dir.join("multiplayer.cmd"),
        dir.join("americasm-extra.dll"),
        dir.join("logs"),
        record_path,
    ] {
        assert!(!gone.exists(), "{} should be gone", gone.display());
    }
    assert_untouched(&keep);
    let _ = fs::remove_dir_all(&dir);
}

fn text<'a>(entry: &'a [(&'static str, RegValue)], name: &str) -> &'a str {
    match entry.iter().find(|(n, _)| *n == name).map(|(_, v)| v) {
        Some(RegValue::Text(s)) => s,
        other => panic!("{name}: {other:?}"),
    }
}

#[test]
fn the_installed_apps_entry_starts_the_program_in_the_game_folder() {
    let entry = build_apps_entry(Path::new(r"K:\Larp Game\"), "2.0.0", 41_000, "20261210").unwrap();
    assert_eq!(text(&entry, "DisplayName"), "AmericasM");
    assert_eq!(text(&entry, "DisplayVersion"), "2.0.0");
    assert_eq!(text(&entry, "DisplayIcon"), r"K:\Larp Game\AmericasM.exe,0");
    assert_eq!(text(&entry, "InstallLocation"), r"K:\Larp Game");
    assert_eq!(
        text(&entry, "UninstallString"),
        r#""K:\Larp Game\AmericasM.exe" uninstall --target "K:\Larp Game""#
    );
    assert_eq!(
        text(&entry, "ModifyPath"),
        r#""K:\Larp Game\AmericasM.exe" --setup"#
    );
    assert!(entry.contains(&("EstimatedSize", RegValue::Number(41_000))));
    assert!(entry.contains(&("NoRepair", RegValue::Number(1))));

    // A drive root keeps a command line that Windows splits correctly.
    let root = build_apps_entry(Path::new(r"G:\"), "2.0.0", 1, "20261210").unwrap();
    assert_eq!(
        text(&root, "UninstallString"),
        r#""G:\AmericasM.exe" uninstall --target "G:\.""#
    );
    assert_eq!(text(&root, "InstallLocation"), r"G:\");

    assert!(build_apps_entry(Path::new("K:\\Bad\"Folder"), "2.0.0", 1, "20261210").is_err());
    assert!(build_apps_entry(Path::new(r"K:\Larp Game"), " ", 1, "20261210").is_err());
}

/// The server tools of the releases before the rename (start scripts and their programs in
/// `bin\`) go on install and uninstall, each only when its content shows it is ours.
#[test]
fn old_server_tools_go_only_when_ours() {
    let dir = fresh_dir("old_tools");
    let keep = seed_untouchable(&dir);
    let script = |program: &str| {
        format!("@echo off\r\nsetlocal\r\n\"%~dp0bin\\{program}\" --bind 0.0.0.0:30120 %*\r\n")
    };
    fs::write(dir.join("start-server.cmd"), script("larp-server.exe")).unwrap();
    fs::write(dir.join("start-webpanel.cmd"), script("cta-webpanel.exe")).unwrap();
    // Someone else's script of that name stays.
    fs::write(
        dir.join("start-masterlist.cmd"),
        "@echo off\r\nmy-own-tool.exe\r\n",
    )
    .unwrap();
    let bin = dir.join("bin");
    fs::write(
        bin.join("larp-server.exe"),
        b"MZ..panic at apps\\larp-server\\src\\main.rs..",
    )
    .unwrap();
    fs::write(
        bin.join("cta-sign.exe"),
        b"MZ..usage: cta-sign keygen [--out <keyfile>] [--force]",
    )
    .unwrap();
    // Not ours: no source path of our own.
    fs::write(bin.join("cta-diag.exe"), b"MZ..another program..").unwrap();

    let removed = remove_legacy_files(&dir);
    for gone in [
        dir.join("start-server.cmd"),
        dir.join("start-webpanel.cmd"),
        bin.join("larp-server.exe"),
        bin.join("cta-sign.exe"),
    ] {
        assert!(!gone.exists(), "{} should be gone", gone.display());
        assert!(removed.contains(&gone));
    }
    assert!(dir.join("start-masterlist.cmd").exists());
    assert!(bin.join("cta-diag.exe").exists());
    assert_untouched(&keep);
    let _ = fs::remove_dir_all(&dir);
}
