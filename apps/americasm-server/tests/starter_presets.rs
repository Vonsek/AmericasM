use americasm_server::{ServerConfig, SetupWizardConfig, WorldPreset, render_server_toml};
use std::collections::BTreeSet;

fn wizard(preset: WorldPreset) -> ServerConfig {
    let setup = SetupWizardConfig {
        preset,
        ..Default::default()
    };
    ServerConfig::parse_toml(&render_server_toml(&setup))
}

#[test]
fn first_run_separates_roleplay_jobs_from_free_play_and_empty_worlds() {
    let rp = wizard(WorldPreset::RpStarter);
    let free = wizard(WorldPreset::Freeroam);
    let blank = wizard(WorldPreset::BlankSandbox);
    let active = |cfg: &ServerConfig, name: &str| cfg.ensured_resources.iter().any(|r| r == name);
    assert!(
        !active(&rp, "americasm-freeroam-template"),
        "must not announce Freeroam in RP"
    );
    assert!(active(&free, "americasm-freeroam-template"));
    for r in [
        "americasm-character-creator",
        "americasm-economy",
        "americasm-inventory",
        "americasm-jobs-starter",
        "americasm-shops",
        "americasm-garage",
        "americasm-death-respawn",
    ] {
        assert!(active(&rp, r), "missing RP resource {r}");
        assert!(!active(&free, r), "Freeroam started {r}");
    }
    for cfg in [&rp, &free] {
        assert!(active(cfg, "americasm-spawnmanager"));
        assert!(active(cfg, "americasm-vehicles"));
        assert_eq!(
            cfg.ensured_resources.iter().collect::<BTreeSet<_>>().len(),
            cfg.ensured_resources.len()
        );
        assert_eq!(cfg.enabled_resources, cfg.ensured_resources);
    }
    assert!(rp.enable_economy);
    assert!(!free.enable_economy);
    assert!(blank.ensured_resources.is_empty());
    assert!(blank.discover_resources().is_empty());
    assert!(!blank.enable_economy);
}

#[test]
fn custom_setup_and_explicit_resource_selection_are_preserved() {
    let custom = wizard(WorldPreset::Custom);
    assert_eq!(
        custom.enabled_resources,
        americasm_server::config::ALL_BUNDLED_RESOURCES
    );
    let chosen = ServerConfig::parse_toml(
        "[world]\npreset=\"freeroam\"\n[resources]\nenabled_resources=[\"my-mode\"]\n",
    );
    assert_eq!(chosen.ensured_resources, ["my-mode"]);
}

#[test]
fn init_preset_creates_a_new_config_and_refuses_to_replace_an_existing_one() {
    let dir = std::env::temp_dir().join(format!(
        "g6-init-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let init = |mode| {
        std::process::Command::new(env!("CARGO_BIN_EXE_americasm-server"))
            .current_dir(&dir)
            .args(["--init", "--non-interactive", "--preset", mode])
            .output()
            .unwrap()
    };
    let rp = init("rp-starter");
    assert!(
        rp.status.success(),
        "{}",
        String::from_utf8_lossy(&rp.stderr)
    );
    let path = dir.join("server.toml");
    let rendered = std::fs::read(&path).unwrap();
    assert_eq!(
        ServerConfig::load(&path).unwrap().preset,
        WorldPreset::RpStarter
    );
    assert!(!init("blank-sandbox").status.success());
    assert_eq!(std::fs::read(&path).unwrap(), rendered);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn every_selected_resource_starts_and_blank_runs_none() {
    use americasm_server::Server;
    use std::path::Path;
    for preset in [
        WorldPreset::RpStarter,
        WorldPreset::Freeroam,
        WorldPreset::BlankSandbox,
    ] {
        let mut cfg = wizard(preset);
        cfg.bind = "127.0.0.1:0".to_owned();
        cfg.web_panel_bind = None;
        cfg.asset_http_bind = None;
        cfg.admin_api_bind = "127.0.0.1:0".to_owned();
        cfg.resources_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources");
        let expected = cfg
            .enabled_resources
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>();
        let mut server = Server::bind(cfg).unwrap();
        let running = server
            .resource_manager()
            .catalog()
            .running()
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>();
        assert_eq!(running, expected, "actual resources for {preset}");
        assert_eq!(
            running.contains("americasm-jobs-starter"),
            preset == WorldPreset::RpStarter
        );
        assert_eq!(
            running.contains("americasm-freeroam-template"),
            preset == WorldPreset::Freeroam
        );
        server.shutdown();
    }
}
