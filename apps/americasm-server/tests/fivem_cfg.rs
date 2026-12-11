//! FiveM-style `server.cfg` directives: `exec` includes, ACE removal, colour codes, tags,
//! `stop`/`restart`.

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use americasm_server::ServerConfig;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_fivem_cfg_{tag}_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn exec_includes_resolve_against_the_cfg_folder() {
    let dir = temp_dir("exec");
    fs::create_dir_all(dir.join("cfg")).unwrap();
    fs::write(
        dir.join("server.cfg"),
        "sv_hostname \"^1My ^7Server\"\nexec cfg/resources.cfg\nexec cfg/permissions.cfg\nexec cfg/missing.cfg\nexec @some-resource/x.cfg\nsv_maxclients 48\n",
    )
    .unwrap();
    fs::write(
        dir.join("cfg").join("resources.cfg"),
        "ensure americasm-chat\nensure my-shop\nexec cfg/resources.cfg # cycle is skipped\n",
    )
    .unwrap();
    fs::write(
        dir.join("cfg").join("permissions.cfg"),
        "add_ace group.admin command allow\nadd_ace group.mod command.kick allow\nadd_principal identifier.cta:abc group.admin\n",
    )
    .unwrap();

    let cfg = ServerConfig::load(&dir.join("server.cfg")).unwrap();
    assert_eq!(cfg.name, "My Server");
    assert_eq!(cfg.max_players, 48);
    assert!(cfg.ensured_resources.iter().any(|r| r == "my-shop"));
    assert_eq!(
        cfg.ensured_resources
            .iter()
            .filter(|r| *r == "americasm-chat")
            .count(),
        1
    );
    assert_eq!(cfg.ace_rules.len(), 2);
    assert_eq!(cfg.ace_principals.len(), 1);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn remove_ace_stop_and_server_info_convars() {
    let cfg = ServerConfig::parse_cfg(
        r#"
add_ace group.admin command allow
add_ace group.mod command.kick allow
remove_ace group.mod command.kick allow
add_principal identifier.cta:abc group.admin
remove_principal identifier.cta:abc group.admin
ensure a
ensure b
stop a
restart c
sets sv_projectName "^2Night ^7City"
sets tags "drift, racing ,freeroam"
sets locale "sv-SE"
"#,
    );
    assert_eq!(cfg.ace_rules.len(), 1);
    assert!(cfg.ace_principals.is_empty());
    assert_eq!(cfg.ensured_resources, vec!["b".to_owned(), "c".to_owned()]);
    assert_eq!(
        cfg.server_info_convars
            .get("sv_projectName")
            .map(String::as_str),
        Some("Night City")
    );
    assert_eq!(cfg.tags, vec!["drift", "racing", "freeroam"]);
    assert_eq!(cfg.masterlist_language, "sv-SE");

    // `sv_tags` wins over `sets tags`.
    let cfg = ServerConfig::parse_cfg("sv_tags pvp\nsets tags \"a, b\"\n");
    assert_eq!(cfg.tags, vec!["pvp"]);
}
