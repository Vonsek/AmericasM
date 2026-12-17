//! server.cfg as the main config: a server boots from one, `ensure [folder]` starts a whole
//! resource folder, and the console, RCON and cfg read the shared commands the same way.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use americasm_server::{Server, ServerCommand, ServerConfig};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_cfg_boot_{tag}_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn add_resource(dir: &Path, name: &str) {
    fs::create_dir_all(dir.join("server")).unwrap();
    fs::write(
        dir.join("resource.toml"),
        format!(
            "[resource]\nname = \"{name}\"\nversion = \"0.1.0\"\nauthor = \"test\"\ndependencies = []\n\n[scripts]\nserver = [\"server/main.lua\"]\n"
        ),
    )
    .unwrap();
    fs::write(dir.join("server/main.lua"), "local started = true\n").unwrap();
}

fn running(server: &Server) -> Vec<String> {
    server
        .resource_manager()
        .catalog()
        .running()
        .keys()
        .cloned()
        .collect()
}

/// A folder with `server.cfg`, `resources/[gameplay]/{race,drift}`, `resources/shop` and
/// `resources/extra`.
fn server_folder(tag: &str) -> PathBuf {
    let dir = temp_dir(tag);
    let res = dir.join("resources");
    add_resource(&res.join("[gameplay]").join("race"), "race");
    add_resource(
        &res.join("[gameplay]").join("[nested]").join("drift"),
        "drift",
    );
    add_resource(&res.join("shop"), "shop");
    add_resource(&res.join("extra"), "extra");
    fs::write(
        dir.join("server.cfg"),
        format!(
            "# test server\n\
             sv_hostname \"Cfg ^2Boot\"\n\
             endpoint_add_udp \"127.0.0.1:0\"\n\
             asset_http_bind off\n\
             web_panel_bind \"\"\n\
             admin_api_bind \"127.0.0.1:0\"\n\
             resources_dir \"{}\"\n\
             sv_maxclients 12\n\
             loading_screen.title \"Welcome\"\n\
             setr game_mode racing\n\
             my_script_option 5\n\
             ensure [gameplay]\n\
             ensure shop\n",
            res.display().to_string().replace('\\', "/")
        ),
    )
    .unwrap();
    dir
}

#[test]
fn a_server_boots_from_server_cfg_and_ensure_folder_starts_the_folder() {
    let dir = server_folder("boot");
    let cfg = ServerConfig::load_checked(&dir.join("server.cfg")).unwrap();
    let mut server = Server::bind(cfg).unwrap();
    assert_eq!(server.config().name, "Cfg Boot");
    assert_eq!(server.config().max_players, 12);
    assert_eq!(server.config().loading_screen.title, "Welcome");
    assert_eq!(server.get_convar("game_mode").as_deref(), Some("racing"));
    assert_eq!(server.get_convar("my_script_option").as_deref(), Some("5"));
    assert_eq!(running(&server), vec!["drift", "race", "shop"]);
    assert_eq!(
        server.config().ensured_resources,
        vec!["drift", "race", "shop"]
    );

    // The console reads `[folder]` the same way.
    let (out, quit) =
        server.execute_command(ServerCommand::parse("stop [gameplay]").unwrap().unwrap());
    assert!(!quit);
    assert!(out.contains("race") && out.contains("drift"), "{out}");
    assert_eq!(running(&server), vec!["shop"]);
    let (out, _) = server.execute_command(
        ServerCommand::parse("ensure \"[gameplay]\"")
            .unwrap()
            .unwrap(),
    );
    assert!(out.contains("race"), "{out}");
    assert_eq!(running(&server), vec!["drift", "race", "shop"]);
    server.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn console_exec_runs_a_cfg_inside_the_server_folder_only() {
    let dir = server_folder("exec");
    fs::create_dir_all(dir.join("cfg")).unwrap();
    fs::write(
        dir.join("cfg/live.cfg"),
        "ensure extra   # starts now\n\
         setr secret_token abc\n\
         another_option \"two words\"\n\
         sv_maxclients 99\n\
         add_ace group.mod command.kick allow\n\
         stop\n\
         exec cfg/live.cfg\n",
    )
    .unwrap();
    fs::write(
        dir.parent().unwrap().join("outside_cfg_boot.cfg"),
        "ensure extra\n",
    )
    .unwrap();
    let mut cfg = ServerConfig::load_checked(&dir.join("server.cfg")).unwrap();
    cfg.config_path = Some(dir.join("server.cfg"));
    let mut server = Server::bind(cfg).unwrap();

    let (out, quit) =
        server.execute_command(ServerCommand::parse("exec cfg/live.cfg").unwrap().unwrap());
    assert!(!quit, "a bare stop inside exec must not stop the server");
    assert!(!server.quit_requested());
    assert!(running(&server).contains(&"extra".to_owned()), "{out}");
    assert_eq!(
        server.get_convar("another_option").as_deref(),
        Some("two words")
    );
    assert!(out.contains("looks like a secret"), "{out}");
    assert!(out.contains("startup setting"), "{out}");
    assert!(out.contains("would stop the server"), "{out}");
    assert!(out.contains("already being read"), "{out}");
    assert_eq!(
        server.config().max_players,
        12,
        "startup settings wait for a restart"
    );

    for bad in [
        "exec ../outside_cfg_boot.cfg",
        "exec cfg/../../outside_cfg_boot.cfg",
    ] {
        let (out, _) = server.execute_command(ServerCommand::parse(bad).unwrap().unwrap());
        assert!(out.contains("inside the server folder"), "{bad}: {out}");
    }
    let outside = dir.parent().unwrap().join("outside_cfg_boot.cfg");
    let (out, _) = server.execute_command(ServerCommand::Exec(outside.display().to_string()));
    assert!(out.contains("inside the server folder"), "{out}");
    server.shutdown();
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_file(outside);
}

/// An RCON user may run `exec`, so its answer must not show what is in a file.
#[test]
fn console_exec_never_shows_the_text_of_a_file() {
    let dir = server_folder("exec_secret");
    fs::write(dir.join("admin_token.txt"), "TOPSECRETTOKEN\n").unwrap();
    fs::write(
        dir.join("odd.cfg"),
        "TOPSECRETONE\n\
         TOPSECRETTWO with words\n\
         kick TOPSECRETTHREE\n\
         quit TOPSECRETFOUR\n\
         rcon_password TOPSECRETFIVE\n\
         set webapi_players_token TOPSECRETSIX_0123456789\n\
         webapi_players_token TOPSECRETSEVEN_0123456789\n\
         set sv_whitelist true\n\
         ensure extra\n",
    )
    .unwrap();
    let mut cfg = ServerConfig::load_checked(&dir.join("server.cfg")).unwrap();
    cfg.config_path = Some(dir.join("server.cfg"));
    let mut server = Server::bind(cfg).unwrap();
    let mut exec = |line: &str| {
        server
            .execute_command(ServerCommand::parse(line).unwrap().unwrap())
            .0
    };

    let out = exec("exec admin_token.txt");
    assert!(out.contains("only .cfg files"), "{out}");
    assert!(!out.contains("TOPSECRET"), "{out}");

    let out = exec("exec odd.cfg");
    assert!(!out.contains("TOPSECRET"), "{out}");
    for line in 1..=7 {
        assert!(
            out.contains(&format!("odd.cfg line {line}: ")),
            "line {line}: {out}"
        );
    }
    // The lines that are commands still ran.
    assert!(running(&server).contains(&"extra".to_owned()), "{out}");
    assert!(server.is_whitelist_only());
    for name in ["webapi_players_token", "set", "kick"] {
        assert_eq!(server.get_convar(name), None, "{name}");
    }
    server.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn console_and_cfg_parse_the_shared_commands_alike() {
    let parse = |line: &str| ServerCommand::parse(line).unwrap().unwrap();
    assert_eq!(
        parse("ensure my-res # comment"),
        ServerCommand::Ensure("my-res".to_owned())
    );
    assert_eq!(
        parse("start [maps]"),
        ServerCommand::Start("[maps]".to_owned())
    );
    assert_eq!(parse("restart a"), ServerCommand::Restart("a".to_owned()));
    assert_eq!(parse("stop a"), ServerCommand::Stop("a".to_owned()));
    assert_eq!(parse("refresh"), ServerCommand::Refresh);
    assert_eq!(
        parse("exec \"cfg/a b.cfg\""),
        ServerCommand::Exec("cfg/a b.cfg".to_owned())
    );
    assert_eq!(
        parse("remove_ace group.mod command.kick allow"),
        ServerCommand::RemoveAce {
            principal: "group.mod".to_owned(),
            object: "command.kick".to_owned()
        }
    );
    assert_eq!(
        parse("add_principal identifier.cta:abc group.admin"),
        ServerCommand::AddPrincipal {
            child: "identifier.cta:abc".to_owned(),
            parent: "group.admin".to_owned()
        }
    );
    // set/setr/sets: quotes group words, comments end the line, as in server.cfg.
    for (line, value) in [
        ("set greeting \"hello  world\" # note", "hello  world"),
        ("setr greeting hello world", "hello world"),
        ("sets greeting \"\"", ""),
    ] {
        let ServerCommand::SetConvar {
            key, value: got, ..
        } = parse(line)
        else {
            panic!("{line}");
        };
        assert_eq!((key.as_str(), got.as_str()), ("greeting", value), "{line}");
        let cfg = ServerConfig::parse_cfg(line);
        let stored = cfg
            .convars
            .get("greeting")
            .or_else(|| cfg.replicated_convars.get("greeting"))
            .or_else(|| cfg.server_info_convars.get("greeting"));
        assert_eq!(stored.map(String::as_str), Some(value), "cfg {line}");
    }
    assert!(ServerCommand::parse("set greeting").is_err());
    assert!(ServerCommand::parse("exec").is_err());
}
