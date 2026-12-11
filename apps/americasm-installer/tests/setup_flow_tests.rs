//! Setup flow: finding the game folder, folder checks, the one-click install state machine,
//! plain-language errors, and which release Setup installs from.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use americasm_installer::{
    FolderValidation, GitHubRelease, GitHubReleaseAsset, WizardOutcome, WizardPage, WizardState,
    friendly_error, host_display_name, is_likely_host_runtime_dir, newest_complete_release,
    rank_install_candidates, release_is_complete, release_list_url_for,
    release_replaces_running_setup, shortcut_belongs_to, validate_install_folder,
};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "americasm_setup_flow_{label}_{}_{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A configured game folder: `bin\larp.exe` + `game-dir.txt`.
fn fake_game(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(dir.join("bin")).unwrap();
    fs::write(dir.join("bin").join("larp.exe"), b"MZ").unwrap();
    fs::write(dir.join("game-dir.txt"), "C:\\Game\n").unwrap();
    dir
}

#[test]
fn a_tool_folder_with_data_and_a_program_is_not_a_game() {
    let root = temp_dir("tool");
    // Screen recorders and launchers often look like this.
    let tool = root.join("Recorder");
    fs::create_dir_all(tool.join("data")).unwrap();
    fs::write(tool.join("Recorder.exe"), b"MZ").unwrap();
    assert!(!is_likely_host_runtime_dir(&tool));

    // The same layout with the game path file is a single-folder host build.
    fs::write(tool.join("game-dir.txt"), "C:\\Game\n").unwrap();
    assert!(is_likely_host_runtime_dir(&tool));

    // A known host program in bin\ is enough.
    let game = root.join("Game");
    fs::create_dir_all(game.join("bin")).unwrap();
    fs::write(game.join("bin").join("larp.exe"), b"MZ").unwrap();
    assert!(is_likely_host_runtime_dir(&game));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ranking_puts_the_folder_setup_runs_from_first_then_installs_then_configured_games() {
    let root = temp_dir("rank");
    let plain = root.join("Plain");
    fs::create_dir_all(plain.join("bin")).unwrap();
    fs::write(plain.join("bin").join("other.exe"), b"MZ").unwrap();
    let configured = fake_game(&root, "Configured");
    let installed = fake_game(&root, "Installed");
    fs::create_dir_all(installed.join("mods")).unwrap();
    fs::write(installed.join("mods").join("americasm.asi"), b"MZ").unwrap();
    let here = fake_game(&root, "Here");

    let found = vec![
        plain.clone(),
        configured.clone(),
        installed.clone(),
        here.clone(),
    ];
    let ranked = rank_install_candidates(found.clone(), std::slice::from_ref(&here));
    assert_eq!(ranked, vec![here, installed, configured, plain]);

    // Without a preferred folder the order within a group is kept.
    let ranked = rank_install_candidates(found, &[]);
    assert_eq!(ranked[0], root.join("Installed"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn folder_check_speaks_plainly() {
    let root = temp_dir("check");
    let game = fake_game(&root, "Larp Game");

    let v = validate_install_folder(&game);
    assert!(v.can_proceed());
    assert_eq!(v.summary(), "Found your game (larp). Ready to install.");

    // Picking the singleplayer save folder points one level up.
    fs::create_dir_all(game.join("data")).unwrap();
    let v = validate_install_folder(&game.join("data"));
    assert!(!v.can_proceed());
    assert!(v.summary().contains("one level up"), "{}", v.summary());

    let v = validate_install_folder(&root.join("missing"));
    assert!(!v.can_proceed());
    assert_eq!(
        v.summary(),
        "This folder doesn't exist. Choose another one."
    );

    let v = validate_install_folder(Path::new(""));
    assert!(matches!(v, FolderValidation::Invalid { .. }));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn host_names_read_naturally() {
    assert_eq!(host_display_name("vodka"), "VODKA");
    assert_eq!(host_display_name("oceandrive"), "OceanDrive");
    assert_eq!(host_display_name("larp"), "larp");
    assert_eq!(host_display_name("mygame"), "mygame");
}

#[test]
fn one_click_install_folder_change_and_retry() {
    let root = temp_dir("wizard");
    let game = fake_game(&root, "Game");

    let mut w = WizardState::new(Some(game.clone()), vec![game.clone()]);
    assert_eq!(w.page, WizardPage::Welcome);

    // Change folder and come back with the same folder.
    w.open_folder_page();
    assert_eq!(w.page, WizardPage::InstallFolder);
    assert!(w.confirm_folder());
    assert_eq!(w.page, WizardPage::Welcome);

    // Install straight from the first page.
    assert!(w.start_now());
    assert!(w.operation_running);
    assert_eq!(w.page, WizardPage::Progress);
    // A second click while running does nothing.
    assert!(!w.start_now());

    w.finish(WizardOutcome::Failed {
        message: "WinHTTP request failed".to_owned(),
    });
    assert_eq!(w.page, WizardPage::Complete);
    assert!(w.retry());
    assert_eq!(w.page, WizardPage::Progress);

    // A folder that can't be used blocks the one-click path and the folder page.
    let mut w = WizardState::new(Some(root.join("missing")), Vec::new());
    assert!(!w.start_now());
    w.open_folder_page();
    assert!(!w.confirm_folder());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn errors_become_a_title_and_a_next_step() {
    let cases = [
        (
            "WinHTTP request failed: 12007",
            "Couldn't reach the download server",
        ),
        (
            "GitHub release is missing required americasm.asi asset",
            "The download isn't ready yet",
        ),
        (
            "The process cannot access the file because it is being used by another process. (os error 32)",
            "A file is in use",
        ),
        (
            "Access is denied. (os error 5)",
            "Windows blocked the change",
        ),
        (
            "refusing signed downgrade from v3.0.0 to v1.1.6",
            "You already have a newer version",
        ),
        ("something nobody expected", "Something went wrong"),
    ];
    for (raw, title) in cases {
        let fe = friendly_error(raw);
        assert_eq!(fe.title, title, "for {raw:?}");
        assert!(!fe.hint.is_empty());
    }
}

fn release(version: &str, files: &[&str]) -> GitHubRelease {
    GitHubRelease {
        old_line: false,
        tag_name: format!("v{version}"),
        version: version.to_owned(),
        assets: files
            .iter()
            .map(|name| GitHubReleaseAsset {
                name: (*name).to_owned(),
                browser_download_url: format!(
                    "https://github.com/Vonsek/AmericasM/releases/download/v{version}/{name}"
                ),
            })
            .collect(),
    }
}

#[test]
fn an_incomplete_newest_release_falls_back_to_the_newest_complete_one() {
    let full = [
        "americasm.asi",
        "americasm.asi.sig.json",
        "americasm-signatures.toml",
        "americasm-signatures.toml.sig.json",
        "americasm_proxy.dll",
        "americasm_proxy.dll.sig.json",
        "AmericasM-Setup.exe",
        "AmericasM-Setup.exe.sig.json",
    ];
    // The newest release only has Setup and a zip, like v2.0.0 did.
    let newest = release(
        "3.0.0",
        &["AmericasM-Setup.exe", "americasm-windows-x86_64.zip"],
    );
    let older = release("1.1.6", &full);
    let oldest = release("1.0.0", &full);
    assert!(!release_is_complete(&newest));
    assert!(release_is_complete(&older));

    // A Setup without its signature also makes a release incomplete.
    let unsigned_setup = release("2.5.0", &[&full[..6], &["AmericasM-Setup.exe"]].concat());
    assert!(!release_is_complete(&unsigned_setup));
    // R26: a release without the signature profile or the loader is incomplete too.
    for missing in [
        "americasm-signatures.toml",
        "americasm-signatures.toml.sig.json",
        "americasm_proxy.dll",
        "americasm_proxy.dll.sig.json",
    ] {
        let files: Vec<&str> = full.iter().copied().filter(|f| *f != missing).collect();
        assert!(!release_is_complete(&release("2.6.0", &files)), "{missing}");
    }

    let list = [newest, unsigned_setup, oldest, older];
    assert_eq!(newest_complete_release(&list).unwrap().version, "1.1.6");

    assert_eq!(
        release_list_url_for("https://api.github.com/repos/Vonsek/AmericasM/releases/latest")
            .as_deref(),
        Some("https://api.github.com/repos/Vonsek/AmericasM/releases?per_page=20")
    );
}

#[test]
fn an_older_release_never_replaces_the_running_setup() {
    assert!(!release_replaces_running_setup("0.0.1"));
    assert!(release_replaces_running_setup(env!("CARGO_PKG_VERSION")));
    assert!(release_replaces_running_setup("999.0.0"));
}

#[test]
fn shortcuts_of_another_install_are_recognized_and_left_alone() {
    let root = temp_dir("lnk");
    let mine = root.join("Larp Game");
    let link = root.join("Play AmericasM.lnk");
    // A .lnk keeps the target and arguments as UTF-16 text; one odd byte shifts the alignment.
    let mut bytes = vec![0x4c, 0x00, 0x00];
    let args = format!(
        "{}\\AmericasM-Setup.exe --launch --target \"{}\"",
        mine.display(),
        mine.display()
    );
    for unit in args.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    fs::write(&link, &bytes).unwrap();

    assert!(shortcut_belongs_to(&link, &mine));
    let upper = PathBuf::from(mine.to_string_lossy().to_uppercase());
    assert!(shortcut_belongs_to(&link, &upper), "case is ignored");
    // A folder whose name only starts the same way is another install.
    assert!(!shortcut_belongs_to(&link, &root.join("Larp")));
    assert!(!shortcut_belongs_to(&link, &root.join("Other Game")));
    assert!(!shortcut_belongs_to(&root.join("missing.lnk"), &mine));
    let _ = fs::remove_dir_all(&root);
}

/// The fresh start: releases published before 2026-12-11 are the old line (1.0.0 to 2.0.0). Their
/// numbers can be higher than a new release's, so they are never picked.
#[test]
fn releases_from_before_the_fresh_start_are_never_picked() {
    use americasm_installer::{parse_github_release_json, parse_github_release_list_json};
    let asset = |tag: &str, name: &str| {
        format!(
            "{{\"name\":\"{name}\",\"browser_download_url\":\"https://github.com/Vonsek/AmericasM/releases/download/{tag}/{name}\"}}"
        )
    };
    let rel = |tag: &str, at: &str| {
        format!(
            "{{\"tag_name\":\"{tag}\",\"draft\":false,\"prerelease\":false,\"published_at\":\"{at}\",\"assets\":[{},{},{},{},{},{}]}}",
            asset(tag, "americasm.asi"),
            asset(tag, "americasm.asi.sig.json"),
            asset(tag, "americasm-signatures.toml"),
            asset(tag, "americasm-signatures.toml.sig.json"),
            asset(tag, "americasm_proxy.dll"),
            asset(tag, "americasm_proxy.dll.sig.json")
        )
    };
    let old = parse_github_release_json(&rel("v1.1.6", "2026-12-08T21:16:39Z")).unwrap();
    assert!(old.old_line);
    let new = parse_github_release_json(&rel("v1.0.0", "2026-12-11T15:00:00Z")).unwrap();
    assert!(!new.old_line);
    let list = format!(
        "[{},{},{}]",
        rel("v2.0.0", "2026-12-09T16:15:27Z"),
        rel("v1.1.6", "2026-12-08T21:16:39Z"),
        rel("v1.0.0", "2026-12-11T15:00:00Z")
    );
    let list = parse_github_release_list_json(&list).unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!(newest_complete_release(&list).unwrap().version, "1.0.0");
    // Only old releases: nothing to pick.
    assert!(newest_complete_release(&list[..2]).is_none());
    // A release without a publish time (a fixture, a mirror) is not treated as old.
    let undated = parse_github_release_json("{\"tag_name\":\"v1.0.1\",\"assets\":[]}").unwrap();
    assert!(!undated.old_line);
}
