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

#[test]
fn setup_stages_only_the_next_boot_and_refuses_owner_overrides() {
    use americasm_server::{Server, admin_http_request};
    use std::{
        fs, thread,
        time::{Duration, Instant},
    };
    let dir = std::env::temp_dir().join(format!("g6-next-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("server.toml");
    let template = render_server_toml(&SetupWizardConfig {
        preset: WorldPreset::BlankSandbox,
        ..Default::default()
    });
    let text = format!(
        "# owner settings\n{}",
        template.replace("whitelist_enabled = false", "whitelist_enabled = true")
    )
    .replace('\n', "\r\n");
    fs::write(&path, &text).unwrap();
    let mut cfg = ServerConfig::load(&path).unwrap();
    cfg.config_path = Some(path.clone());
    cfg.bind = "127.0.0.1:0".to_owned();
    cfg.web_panel_bind = None;
    cfg.asset_http_bind = None;
    cfg.admin_api_bind = "127.0.0.1:0".to_owned();
    cfg.admin_api_token = Some("test-setup".to_owned());
    let mut server = Server::bind(cfg).unwrap();
    let addr = server.admin_http_addr().unwrap();
    let post = |server: &mut Server, body: &'static str| {
        let reply = thread::spawn(move || {
            admin_http_request(addr, "POST", "/v1/setup", Some("test-setup"), Some(body)).unwrap()
        });
        while !reply.is_finished() {
            server.step(Instant::now());
            thread::sleep(Duration::from_millis(3));
        }
        reply.join().unwrap()
    };
    for mode in [
        WorldPreset::RpStarter,
        WorldPreset::Freeroam,
        WorldPreset::BlankSandbox,
    ] {
        let body = match mode {
            WorldPreset::RpStarter => r#"{"starter":"rp_starter"}"#,
            WorldPreset::Freeroam => r#"{"starter":"freeroam"}"#,
            _ => r#"{"starter":"blank_sandbox"}"#,
        };
        let (status, msg) = post(&mut server, body);
        assert_eq!(status, 200, "{msg}");
        assert!(msg.contains(r#""restart_required":true"#));
        let next = ServerConfig::load(&path).unwrap();
        assert_eq!(next.preset, mode);
        assert_eq!(next.tags, wizard(mode).tags);
        assert_eq!(next.ensured_resources, mode.starter_resources());
        assert_eq!(next.enable_economy, wizard(mode).enable_economy);
        assert!(next.disable_sp_economy);
        assert!(next.whitelist_only);
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .starts_with("# owner settings\r\n")
        );
        assert_eq!(server.config().preset, WorldPreset::BlankSandbox);
        assert!(server.resource_manager().catalog().running().is_empty());
    }
    for body in [
        r#"{"starter":"custom"}"#,
        r#"{"starter":"rp","visibility":"public"}"#,
    ] {
        let before = fs::read(&path).unwrap();
        assert_eq!(post(&mut server, body).0, 400);
        assert_eq!(fs::read(&path).unwrap(), before);
    }
    for custom in [
        text.replace("enabled_resources = []", "enabled_resources = ["),
        format!("{text}\r\n[resources]\r\nenabled_resources = []\r\n"),
        format!("{text}\r\n[replicated_convars]\r\nworld_preset = \"freeroam\"\r\n"),
        text.replace(
            "enabled_resources = []",
            "enabled_resources = [\"custom-mode\"]",
        ),
        text.replace(
            "disabled_resources = []",
            "disabled_resources = [\"americasm-jobs-starter\"]",
        ),
        text.replace(
            "enabled_resources = []",
            "enabled_resources = [\"americasm-lib\"]",
        ),
    ] {
        fs::write(&path, &custom).unwrap();
        assert_eq!(post(&mut server, r#"{"starter":"rp"}"#).0, 409);
        assert_eq!(fs::read_to_string(&path).unwrap(), custom);
    }
    server.shutdown();
    fs::remove_dir_all(dir).unwrap();
}
