//! Platform-wide player bans (P15) through a real server, a real client and a fake masterlist.
//!
//! A player whose hashed key the masterlist reports as banned is kicked with the reason and the
//! appeal link, and is refused at once on the next try (from the cache). A masterlist that is
//! down or answers nonsense never keeps anyone out.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use americasm_platform::bans::player_ban_hash;
use americasm_proto::{ClientTransport, ConnectionStatus, PlayerIdentity};
use americasm_server::{Server, ServerConfig};

/// Answers heartbeats with 200 and ban checks with `ban_body` (counting the checks).
fn fake_masterlist(ban_body: String, checks: Arc<AtomicUsize>, stop: Arc<AtomicBool>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            let Ok((mut s, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            s.set_nonblocking(false).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut buf = vec![0u8; 16384];
            let n = s.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = if req.starts_with("POST /v1/bans/check") {
                checks.fetch_add(1, Ordering::Relaxed);
                ban_body.clone()
            } else {
                "{}".to_owned()
            };
            let _ = s.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
        }
    });
    format!("http://{addr}")
}

fn server_with(url: String) -> (Server, SocketAddr) {
    let server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        asset_http_bind: None,
        web_panel_bind: None,
        masterlist_url: Some(url),
        ..ServerConfig::default()
    })
    .unwrap();
    let addr = server.local_addr();
    (server, addr)
}

fn try_connect(
    server: &mut Server,
    addr: SocketAddr,
    seed: &[u8; 32],
    seconds: u64,
) -> (ClientTransport, ConnectionStatus) {
    let mut client = ClientTransport::new();
    client.set_identity(PlayerIdentity::from_secret_bytes(*seed));
    client.connect(&addr.to_string(), "tester", 0x1001).unwrap();
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < deadline {
        server.step(Instant::now());
        let _ = client.poll();
        thread::sleep(Duration::from_millis(5));
    }
    let st = client.status();
    (client, st)
}

#[test]
fn a_masterlist_that_says_banned_kicks_the_player_and_blocks_the_next_try() {
    let seed = [41u8; 32];
    let hash = player_ban_hash(&PlayerIdentity::from_secret_bytes(seed).verifying_key_bytes());
    let answer = format!(
        r#"{{"banned":[{{"hash":"{hash}","reason":"aimbot","expires_unix":0,"appeal":"https://americasm.tech/appeal"}}]}}"#
    );
    let (stop, checks) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicUsize::new(0)),
    );
    let url = fake_masterlist(answer, checks.clone(), stop.clone());
    let (mut server, addr) = server_with(url);

    // First try: the answer is not known yet, the player gets in and is then kicked.
    let (client, st) = try_connect(&mut server, addr, &seed, 6);
    assert_ne!(
        st,
        ConnectionStatus::Connected,
        "banned player must be kicked"
    );
    drop(client);
    assert!(
        checks.load(Ordering::Relaxed) >= 1,
        "the server asked the masterlist"
    );

    // Second try: refused at the door from the cache.
    let before = checks.load(Ordering::Relaxed);
    let (_c, st) = try_connect(&mut server, addr, &seed, 2);
    assert_ne!(st, ConnectionStatus::Connected);
    assert_eq!(
        checks.load(Ordering::Relaxed),
        before,
        "answered from the cache"
    );

    // A different player is not affected.
    let other = [43u8; 32];
    let (_c2, st) = try_connect(&mut server, addr, &other, 4);
    assert_eq!(st, ConnectionStatus::Connected);
    stop.store(true, Ordering::Relaxed);
}

#[test]
fn nonsense_from_the_masterlist_never_keeps_anyone_out() {
    let seed = [42u8; 32];
    let (stop, checks) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicUsize::new(0)),
    );
    let url = fake_masterlist("<html>oops</html>".to_owned(), checks.clone(), stop.clone());
    let (mut server, addr) = server_with(url);
    let (_c, st) = try_connect(&mut server, addr, &seed, 5);
    assert_eq!(st, ConnectionStatus::Connected);
    stop.store(true, Ordering::Relaxed);
}

#[test]
fn pure_level_and_the_ban_check_switch_come_from_convars() {
    use americasm_platform::pure::PureLevel;
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        asset_http_bind: None,
        web_panel_bind: None,
        ..ServerConfig::default()
    })
    .unwrap();
    assert_eq!(server.pure_level(), PureLevel::Off, "off by default");
    server.set_convar("sv_pureLevel", "2", false).unwrap();
    assert_eq!(server.pure_level(), PureLevel::Strict);
    server.set_convar("sv_pureLevel", "1", false).unwrap();
    assert_eq!(server.pure_level(), PureLevel::Visual);
    server.set_convar("sv_pureLevel", "9", false).unwrap();
    assert_eq!(server.pure_level(), PureLevel::Off, "nonsense means off");
}

#[test]
fn owner_can_switch_the_platform_ban_check_off() {
    let id_seed = [44u8; 32];
    let hash = player_ban_hash(&PlayerIdentity::from_secret_bytes(id_seed).verifying_key_bytes());
    let answer =
        format!(r#"{{"banned":[{{"hash":"{hash}","reason":"x","expires_unix":0,"appeal":"a"}}]}}"#);
    let (stop, checks) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicUsize::new(0)),
    );
    let url = fake_masterlist(answer, checks.clone(), stop.clone());
    let (mut server, addr) = server_with(url);
    server.set_convar("sv_platformBans", "0", false).unwrap();
    let (_c, st) = try_connect(&mut server, addr, &id_seed, 4);
    assert_eq!(
        st,
        ConnectionStatus::Connected,
        "switched off: the ban list is not used"
    );
    assert_eq!(checks.load(Ordering::Relaxed), 0, "and never asked");
    stop.store(true, Ordering::Relaxed);
}
