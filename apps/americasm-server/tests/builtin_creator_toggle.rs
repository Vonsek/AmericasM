//! `builtin_character_creator = false` settles a new player's character on join, so the client
//! never opens the built-in Character Creator over a roleplay framework's own character screens.

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::{ClientTransport, ConnectionStatus, PlayerIdentity};
use americasm_server::{Server, ServerConfig};

fn unique_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_creator_toggle_{}_{}_{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let _ = fs::create_dir_all(&dir);
    dir
}

fn join(builtin: bool) -> bool {
    let tmp = unique_temp_dir(if builtin { "on" } else { "off" });
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: tmp.join("resources"),
        characters_path: Some(tmp.join("characters.json")),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        builtin_character_creator: builtin,
        ..ServerConfig::default()
    })
    .expect("bind server");
    let addr: SocketAddr = server.local_addr();
    let mut client = ClientTransport::new();
    client.set_identity(PlayerIdentity::generate().expect("identity"));
    client
        .connect(&addr.to_string(), "NewPlayer", 0x1001)
        .expect("connect");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut settled_at = None;
    while Instant::now() < deadline {
        server.step(Instant::now());
        let _ = client.poll();
        if client.status() == ConnectionStatus::Connected && settled_at.is_none() {
            settled_at = Some(Instant::now());
        }
        // Give the join's follow-up reliable messages a moment to arrive.
        if settled_at.is_some_and(|t| t.elapsed() > Duration::from_millis(300)) {
            break;
        }
        thread::sleep(Duration::from_millis(4));
    }
    assert_eq!(client.status(), ConnectionStatus::Connected);
    client.character_locked()
}

#[test]
fn builtin_creator_on_leaves_new_player_unlocked() {
    assert!(
        !join(true),
        "default servers keep the built-in creator for new players"
    );
}

#[test]
fn builtin_creator_off_settles_new_player_on_join() {
    assert!(
        join(false),
        "a server whose scripts own characters must settle new players on join"
    );
}
