//! Regression tests for per-player last-position persistence in `americasm-spawnmanager`.
//!
//! Covers:
//! 1. Moving on a server, disconnecting, and reconnecting (including across a server restart)
//!    restores the player's last coordinates via `cta:spawn:ServerRespawn`.
//! 2. Another player with a different identity does not inherit the first player's position.
//! 3. Character Creator stage coordinates are never saved as a player's last position.
//! 4. Setting `amspawn_save_last_pos` to `"off"` disables last-position restoration.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use americasm_proto::{
    CREATOR_STAGE, ClientEvent, ClientTransport, ConnectionStatus, PlayerIdentity, PlayerState,
};
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_scripting::{ScriptValue, decode_script_args};
use americasm_server::{Server, ServerConfig};

const RESOURCES: &[&str] = &["americasm-lib", "americasm-spawnmanager"];

fn bundled_resources_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources")
}

fn roomy_sandbox() -> LuaSandboxConfig {
    LuaSandboxConfig {
        hard_budget_us: 200_000,
        ..LuaSandboxConfig::default()
    }
}

fn boot_server(db_path: &Path, save_last_pos: Option<&str>, default_spawn: Option<&str>) -> Server {
    let mut cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 25,
        enable_anticheat: false,
        allow_loopback_admin: false,
        db_path: Some(db_path.to_path_buf()),
        resources_dir: bundled_resources_dir(),
        ensured_resources: RESOURCES.iter().map(|s| (*s).to_owned()).collect(),
        lua_sandbox: roomy_sandbox(),
        ..ServerConfig::default()
    };
    if let Some(val) = save_last_pos {
        cfg.convars
            .insert("amspawn_save_last_pos".to_owned(), val.to_owned());
    }
    if let Some(val) = default_spawn {
        cfg.convars
            .insert("amspawn_default".to_owned(), val.to_owned());
    }
    cfg.sanitize();
    Server::bind(cfg).expect("bind server with americasm-spawnmanager")
}

struct Peer {
    client: ClientTransport,
    events: Vec<ClientEvent>,
}

impl Peer {
    fn new(identity: &PlayerIdentity) -> Self {
        let mut client = ClientTransport::new();
        client.set_identity(identity.clone());
        Self {
            client,
            events: Vec::new(),
        }
    }

    fn connect(&mut self, addr: std::net::SocketAddr, nick: &str) {
        self.client
            .connect(&addr.to_string(), nick, 0x1234)
            .expect("start client connect");
    }

    fn stand_at(&mut self, pos: [f32; 3]) {
        let state = PlayerState {
            pos,
            ped_model: 0x1234,
            ..PlayerState::default()
        };
        self.client
            .send_local_state(&state)
            .expect("send local state");
    }

    fn join_spawns(&self) -> Vec<(String, [f32; 3])> {
        self.events
            .iter()
            .filter_map(|e| match e {
                ClientEvent::NetEvent { name, payload, .. }
                    if name == "cta:spawn:ServerRespawn" =>
                {
                    let args = decode_script_args(payload).ok()?;
                    let ScriptValue::Map(map) = args.first()? else {
                        return None;
                    };
                    let id = match map.get("spawn_id") {
                        Some(ScriptValue::Str(s)) => s.clone(),
                        _ => String::new(),
                    };
                    let num = |k: &str| match map.get(k) {
                        Some(ScriptValue::Float(f)) => Some(*f as f32),
                        Some(ScriptValue::Int(i)) => Some(*i as f32),
                        _ => None,
                    };
                    Some((id, [num("x")?, num("y")?, num("z")?]))
                }
                _ => None,
            })
            .collect()
    }
}

fn pump_until(
    server: &mut Server,
    peers: &mut [&mut Peer],
    timeout: Duration,
    mut done: impl FnMut(&Server, &[&mut Peer]) -> bool,
) -> bool {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        server.step(Instant::now());
        for p in peers.iter_mut() {
            let out = p.client.poll();
            p.events.extend(out.events);
        }
        if done(server, peers) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

fn temp_db(name: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "americasm_{name}_{}_{}",
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let db = dir.join("server.db");
    (dir, db)
}

#[test]
fn reconnect_restores_last_position_across_disconnect_and_restart() {
    let (dir, db) = temp_db("last_pos_restore");
    let id_alice = PlayerIdentity::generate().expect("generate alice identity");
    let id_bob = PlayerIdentity::generate().expect("generate bob identity");
    let walked_pos = [-4120.5_f32, 2310.25, 38.75];

    {
        let mut server = boot_server(&db, None, Some("-5351.0, 3492.5, 66.8, 0.0"));
        let addr = server.local_addr();

        let mut alice = Peer::new(&id_alice);
        alice.connect(addr, "Alice");
        assert!(pump_until(
            &mut server,
            &mut [&mut alice],
            Duration::from_secs(5),
            |_, ps| {
                ps[0].client.status() == ConnectionStatus::Connected
                    && !ps[0].join_spawns().is_empty()
            },
        ));
        assert_eq!(alice.join_spawns()[0].0, "default");

        // Walk to a new location, let the server receive it, then disconnect.
        alice.stand_at(walked_pos);
        assert!(pump_until(
            &mut server,
            &mut [&mut alice],
            Duration::from_secs(2),
            |srv, _| srv.total_player_count() == 1,
        ));
        // Send one more tick so the server ingests the state packet before disconnect.
        pump_until(
            &mut server,
            &mut [&mut alice],
            Duration::from_millis(120),
            |_, _| false,
        );
        alice.client.disconnect("console disconnect");
        assert!(pump_until(
            &mut server,
            &mut [&mut alice],
            Duration::from_secs(3),
            |srv, _| srv.total_player_count() == 0,
        ));

        // Reconnect Alice on the same running server: must spawn at her last walked position.
        let mut alice2 = Peer::new(&id_alice);
        alice2.connect(addr, "Alice");
        assert!(pump_until(
            &mut server,
            &mut [&mut alice2],
            Duration::from_secs(5),
            |_, ps| !ps[0].join_spawns().is_empty(),
        ));
        let (spawn_id, pos) = &alice2.join_spawns()[0];
        assert_eq!(
            spawn_id, "last_pos",
            "returning player must spawn at saved last_pos, got {spawn_id:?} {pos:?}"
        );
        assert!((pos[0] - walked_pos[0]).abs() < 0.25, "x mismatch: {pos:?}");
        assert!((pos[1] - walked_pos[1]).abs() < 0.25, "y mismatch: {pos:?}");
        assert!((pos[2] - walked_pos[2]).abs() < 0.25, "z mismatch: {pos:?}");

        // Bob (different identity) must still spawn at the default join spawn, never Alice's spot.
        let mut bob = Peer::new(&id_bob);
        bob.connect(addr, "Bob");
        assert!(pump_until(
            &mut server,
            &mut [&mut alice2, &mut bob],
            Duration::from_secs(5),
            |_, ps| !ps[1].join_spawns().is_empty(),
        ));
        assert_eq!(bob.join_spawns()[0].0, "default");

        alice2.client.disconnect("leaving");
        bob.client.disconnect("leaving");
        pump_until(
            &mut server,
            &mut [&mut alice2, &mut bob],
            Duration::from_secs(2),
            |srv, _| srv.total_player_count() == 0,
        );
    }

    // Restart the server from the same SQLite DB: Alice's saved position must survive restart.
    {
        let mut server = boot_server(&db, None, Some("-5351.0, 3492.5, 66.8, 0.0"));
        let addr = server.local_addr();
        let mut alice3 = Peer::new(&id_alice);
        alice3.connect(addr, "Alice");
        assert!(pump_until(
            &mut server,
            &mut [&mut alice3],
            Duration::from_secs(5),
            |_, ps| !ps[0].join_spawns().is_empty(),
        ));
        let (spawn_id, pos) = &alice3.join_spawns()[0];
        assert_eq!(spawn_id, "last_pos");
        assert!((pos[0] - walked_pos[0]).abs() < 0.25, "x mismatch: {pos:?}");
        assert!((pos[1] - walked_pos[1]).abs() < 0.25, "y mismatch: {pos:?}");
        assert!((pos[2] - walked_pos[2]).abs() < 0.25, "z mismatch: {pos:?}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn creator_stage_is_not_saved_and_convar_off_disables_last_position() {
    let (dir, db) = temp_db("last_pos_guards");
    let id = PlayerIdentity::generate().expect("generate identity");
    let stage_pos = CREATOR_STAGE.expect("creator stage defined").0;

    // 1. Disconnecting while standing on the Character Creator rooftop must NOT save it.
    {
        let mut server = boot_server(&db, None, Some("-5351.0, 3492.5, 66.8, 0.0"));
        let addr = server.local_addr();
        let mut p1 = Peer::new(&id);
        p1.connect(addr, "Newcomer");
        assert!(pump_until(
            &mut server,
            &mut [&mut p1],
            Duration::from_secs(5),
            |_, ps| ps[0].client.status() == ConnectionStatus::Connected,
        ));
        p1.stand_at(stage_pos);
        pump_until(
            &mut server,
            &mut [&mut p1],
            Duration::from_millis(120),
            |_, _| false,
        );
        p1.client.disconnect("left during creator");
        assert!(pump_until(
            &mut server,
            &mut [&mut p1],
            Duration::from_secs(3),
            |srv, _| srv.total_player_count() == 0,
        ));

        let mut p2 = Peer::new(&id);
        p2.connect(addr, "Newcomer");
        assert!(pump_until(
            &mut server,
            &mut [&mut p2],
            Duration::from_secs(5),
            |_, ps| !ps[0].join_spawns().is_empty(),
        ));
        assert_eq!(
            p2.join_spawns()[0].0,
            "default",
            "creator stage must never be saved as last_pos"
        );

        // Now move to a real spot and disconnect so last_pos IS saved.
        p2.stand_at([-2100.0, 1400.0, 22.0]);
        pump_until(
            &mut server,
            &mut [&mut p2],
            Duration::from_millis(120),
            |_, _| false,
        );
        p2.client.disconnect("done");
        assert!(pump_until(
            &mut server,
            &mut [&mut p2],
            Duration::from_secs(3),
            |srv, _| srv.total_player_count() == 0,
        ));
    }

    // 2. With `amspawn_save_last_pos = "off"`, the server ignores saved last_pos and uses default.
    {
        let mut server = boot_server(&db, Some("off"), Some("-5351.0, 3492.5, 66.8, 0.0"));
        let addr = server.local_addr();
        let mut p3 = Peer::new(&id);
        p3.connect(addr, "Newcomer");
        assert!(pump_until(
            &mut server,
            &mut [&mut p3],
            Duration::from_secs(5),
            |_, ps| !ps[0].join_spawns().is_empty(),
        ));
        assert_eq!(p3.join_spawns()[0].0, "default");
    }

    let _ = std::fs::remove_dir_all(&dir);
}
