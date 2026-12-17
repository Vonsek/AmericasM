//! The bundled RP resources (queue, economy, inventory, shops, jobs-starter, garage) driven end
//! to end by two real protocol clients, across a server restart: every action gives exactly one
//! result, and nothing is paid, granted or stored twice.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use americasm_proto::combat_sync::{EVENT_VITALS, Vitals};
use americasm_proto::{
    ClientEvent, ClientTransport, ConnectionStatus, EventTarget, PlayerIdentity, PlayerState,
};
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_scripting::{
    EVENT_RPC_REQUEST, EVENT_RPC_RESPONSE, ScriptValue, decode_script_args, encode_script_args,
};
use americasm_server::{Server, ServerConfig, SetupWizardConfig, WorldPreset, render_server_toml};

const RESOURCES: &[&str] = &[
    "americasm-lib",
    "americasm-permissions",
    "americasm-queue",
    "americasm-economy",
    "americasm-inventory",
    "americasm-shops",
    "americasm-jobs-starter",
    "americasm-garage",
];

/// Spots from the bundled configs (shops catalog, jobs route 1, garage harbor_central).
const MARKET: [f32; 3] = [-5347.3, 3502.7, 66.8];
const DELIVERY_STOP_1: [f32; 3] = [-5340.0, 3495.0, 66.8];
const HARBOR_GARAGE: [f32; 3] = [-5365.0, 3468.0, 66.8];

fn bundled_resources_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources")
}

/// The sandbox defaults with a roomy watchdog: these tests check what the bundled resources do,
/// not timing. The 2 ms default is wall time, and on a busy shared CI runner a command handler
/// that calls across resources can trip it; the command then fails before it can reply.
fn roomy_sandbox() -> LuaSandboxConfig {
    LuaSandboxConfig {
        hard_budget_us: 200_000,
        ..LuaSandboxConfig::default()
    }
}

fn boot_starter(db_path: &Path, preset: WorldPreset) -> Server {
    let mut cfg = ServerConfig::parse_toml(&render_server_toml(&SetupWizardConfig {
        preset,
        ..Default::default()
    }));
    cfg.bind = "127.0.0.1:0".to_owned();
    cfg.admin_api_bind = "127.0.0.1:0".to_owned();
    cfg.asset_http_bind = None;
    // Generated configs are listed by default; tests must not send heartbeats.
    cfg.masterlist_url = None;
    cfg.web_panel_bind = None;
    cfg.resources_dir = bundled_resources_dir();
    cfg.db_path = Some(db_path.to_owned());
    cfg.lua_sandbox = roomy_sandbox();
    // The test clients walk the route by sending one position per stop.
    cfg.enable_anticheat = false;
    cfg.allow_loopback_admin = false;
    cfg.sanitize();
    Server::bind(cfg).unwrap()
}

fn boot(db_path: &Path) -> Server {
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
    cfg.sanitize();
    Server::bind(cfg).expect("bind server with the bundled resources")
}

struct Player {
    client: ClientTransport,
    log: Vec<ClientEvent>,
}

impl Player {
    fn new(identity: &PlayerIdentity) -> Self {
        let mut client = ClientTransport::new();
        client.set_identity(identity.clone());
        Self {
            client,
            log: Vec::new(),
        }
    }

    /// `(title, text)` of every `cta:ui:chatMessage` and plain server chat line this player got,
    /// oldest first.
    fn chat(&self) -> Vec<(String, String)> {
        self.log
            .iter()
            .filter_map(|e| match e {
                ClientEvent::NetEvent { name, payload, .. } if name == "cta:ui:chatMessage" => {
                    let args = decode_script_args(payload).ok()?;
                    let text = |i: usize| match args.get(i) {
                        Some(ScriptValue::Str(s)) => s.clone(),
                        _ => String::new(),
                    };
                    Some((text(0), text(1)))
                }
                // Server chat: "Unknown command" and "[Command] <script error>" come this way.
                ClientEvent::Chat {
                    sender_name,
                    message,
                    ..
                } => Some((sender_name.clone(), message.clone())),
                _ => None,
            })
            .collect()
    }

    fn chat_from(&self, title: &str) -> Vec<String> {
        self.chat()
            .into_iter()
            .filter(|(t, _)| t == title)
            .map(|(_, m)| m)
            .collect()
    }

    fn callback_responses(&self) -> Vec<Vec<ScriptValue>> {
        self.log
            .iter()
            .filter_map(|e| match e {
                ClientEvent::NetEvent { name, payload, .. } if name == EVENT_RPC_RESPONSE => {
                    decode_script_args(payload).ok()
                }
                _ => None,
            })
            .collect()
    }

    fn stand_at(&mut self, pos: [f32; 3]) {
        let state = PlayerState {
            pos,
            ped_model: 0x1234,
            ..PlayerState::default()
        };
        self.client.send_local_state(&state).unwrap();
    }
}

fn pump(server: &mut Server, players: &mut [&mut Player], dur: Duration) {
    let end = Instant::now() + dur;
    while Instant::now() < end {
        server.step(Instant::now());
        for p in players.iter_mut() {
            let out = p.client.poll();
            p.log.extend(out.events);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn pump_until(
    server: &mut Server,
    players: &mut [&mut Player],
    timeout: Duration,
    mut done: impl FnMut(&Server, &[&mut Player]) -> bool,
) -> bool {
    let timeout = if std::env::var_os("CI").is_some() {
        timeout * 4
    } else {
        timeout
    };
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        server.step(Instant::now());
        for p in players.iter_mut() {
            let out = p.client.poll();
            p.log.extend(out.events);
        }
        if done(server, players) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

/// Sends `/line` and waits for `count` messages from `title` past the ones already there.
fn command(
    server: &mut Server,
    me: &mut Player,
    other: &mut Player,
    line: &str,
    title: &str,
) -> String {
    let before = me.chat_from(title).len();
    me.client.send_chat(line).unwrap();
    assert!(
        pump_until(server, &mut [me, other], Duration::from_secs(5), |_, ps| ps
            [0]
        .chat_from(title)
        .len()
            > before),
        "no {title} reply to {line:?}; chat so far: {:?}",
        me.chat()
    );
    // Let any duplicate reply arrive before counting.
    pump(server, &mut [me, other], Duration::from_millis(300));
    let replies = me.chat_from(title);
    assert_eq!(
        replies.len(),
        before + 1,
        "{line:?} must give exactly one {title} reply, got {:?}",
        &replies[before..]
    );
    replies[before].clone()
}

fn connect_both(server: &mut Server, a: &mut Player, b: &mut Player) {
    let addr = server.local_addr().to_string();
    a.client.connect(&addr, "Alice", 0x1234).unwrap();
    b.client.connect(&addr, "Bob", 0x1234).unwrap();
    // The queue resource defers every join; both must come through it.
    assert!(
        pump_until(server, &mut [a, b], Duration::from_secs(10), |_, ps| ps
            .iter()
            .all(|p| p.client.status() == ConnectionStatus::Connected
                && p.client.local_player_id().is_some())),
        "both players must pass the queue"
    );
    pump(server, &mut [a, b], Duration::from_millis(500));
}

fn sql_count(db: &Path, sql: &str) -> i64 {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn plate_from(reply: &str) -> String {
    let start = reply.find('[').expect("plate in reply") + 1;
    let end = reply[start..].find(']').unwrap() + start;
    reply[start..end].to_owned()
}

#[test]
fn two_players_receive_entire_utf8_chat_lines_and_nearby_actions() {
    fn actions(player: &Player) -> Vec<(String, String)> {
        player
            .log
            .iter()
            .filter_map(|event| {
                let ClientEvent::NetEvent { name, payload, .. } = event else {
                    return None;
                };
                if name != "cta:chat:proximity" {
                    return None;
                }
                let args = decode_script_args(payload).unwrap();
                let [_, ScriptValue::Str(kind), ScriptValue::Str(message), ..] = &args[..] else {
                    panic!("unexpected nearby chat payload {args:?}")
                };
                Some((kind.clone(), message.clone()))
            })
            .collect()
    }
    let dir = std::env::temp_dir().join(format!("americasm-chat-flow-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    {
        let mut server = boot_starter(&dir.join("chat.db"), WorldPreset::RpStarter);
        let mut alice = Player::new(&PlayerIdentity::generate().unwrap());
        let mut bob = Player::new(&PlayerIdentity::generate().unwrap());
        connect_both(&mut server, &mut alice, &mut bob);
        alice
            .client
            .send_character_create(&americasm_proto::CharacterCreateRequest {
                appearance: test_appearance(),
            })
            .unwrap();
        assert!(pump_until(
            &mut server,
            &mut [&mut alice, &mut bob],
            Duration::from_secs(5),
            |_, players| players[0].client.character_locked()
        ));
        alice.stand_at(MARKET);
        bob.stand_at(DELIVERY_STOP_1);
        pump(
            &mut server,
            &mut [&mut alice, &mut bob],
            Duration::from_millis(300),
        );

        // Exactly 180 characters and 256 UTF-8 bytes, including the final '!'.
        let line = format!("{}{}!", "Å".repeat(76), "W".repeat(103));
        assert_eq!(line.len(), americasm_proto::MAX_STRING_LEN);
        let action = &line[4..];
        for text in [
            &line,
            &line,
            &format!("/me {action}"),
            &format!("/do {action}"),
        ] {
            alice.client.send_chat(text).unwrap();
        }
        let delivered = pump_until(
            &mut server,
            &mut [&mut alice, &mut bob],
            Duration::from_secs(5),
            |_, players| {
                players
                    .iter()
                    .all(|p| p.chat_from("Rosa Backup").len() >= 2 && actions(p).len() >= 2)
            },
        );
        for player in [&alice, &bob] {
            assert_eq!(
                player.chat_from("Rosa Backup"),
                [line.clone(), line.clone()]
            );
            assert_eq!(
                actions(player),
                [
                    ("me".to_owned(), format!("* Rosa Backup {action}")),
                    ("do".to_owned(), format!("** {action} (( Rosa Backup ))")),
                ]
            );
        }
        assert!(delivered);
        server.shutdown();
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn bundled_rp_flows_give_one_result_per_action_across_a_restart() {
    check_roleplay(boot, false);
}

#[test]
fn generated_rp_starter_keeps_character_and_purchases_across_a_restart() {
    check_roleplay(|db| boot_starter(db, WorldPreset::RpStarter), true);
}

fn check_roleplay(boot: fn(&Path) -> Server, full_starter: bool) {
    let tmp = std::env::temp_dir().join(format!(
        "americasm_bundled_flows_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp).unwrap();
    let db = tmp.join("americasm.db");
    let alice_id = PlayerIdentity::generate().unwrap();
    let bob_id = PlayerIdentity::generate().unwrap();
    let alice_cta = alice_id.id().as_str().to_owned();
    let bob_cta = bob_id.id().as_str().to_owned();

    let plate;
    let (alice_cash, alice_bank, bob_bank);
    {
        let mut server = boot(&db);
        let mut alice = Player::new(&alice_id);
        let mut bob = Player::new(&bob_id);
        connect_both(&mut server, &mut alice, &mut bob);

        if full_starter {
            alice
                .client
                .send_character_create(&americasm_proto::CharacterCreateRequest {
                    appearance: test_appearance(),
                })
                .unwrap();
            assert!(pump_until(
                &mut server,
                &mut [&mut alice, &mut bob],
                Duration::from_secs(5),
                |_, players| players[0].client.character_locked()
            ));
            assert!(!bob.client.character_locked());
        }
        let cash0 = server.economy().get_money(&alice_cta, "cash").unwrap();
        let bank0 = server.economy().get_money(&alice_cta, "bank").unwrap();
        let bob_bank0 = server.economy().get_money(&bob_cta, "bank").unwrap();

        // Shop: two waters and a burger at the 24/7 market, paid once each.
        alice.stand_at(MARKET);
        pump(
            &mut server,
            &mut [&mut alice, &mut bob],
            Duration::from_millis(300),
        );
        let r = command(
            &mut server,
            &mut alice,
            &mut bob,
            "/buy item_water 2",
            "Shops",
        );
        assert!(r.starts_with("[OK]"), "{r}");
        let r = command(
            &mut server,
            &mut alice,
            &mut bob,
            "/buy item_burger",
            "Shops",
        );
        assert!(r.starts_with("[OK]"), "{r}");
        assert_eq!(
            server.economy().get_money(&alice_cta, "cash").unwrap(),
            cash0 - 2 * 10 - 25
        );
        let r = command(&mut server, &mut alice, &mut bob, "/inv", "Inventory");
        assert!(
            r.contains("Water Bottle x2") && r.contains("Harbor Burger x1"),
            "{r}"
        );

        // Use: full health refuses and keeps the item; one burger heals and is gone.
        let r = command(
            &mut server,
            &mut alice,
            &mut bob,
            "/use water_bottle",
            "Inventory",
        );
        assert!(r.contains("already at full health"), "{r}");
        let hurt = Vitals {
            health: 50.0,
            armor: None,
        };
        alice
            .client
            .send_net_event_to(EventTarget::Server, EVENT_VITALS, &hurt.encode())
            .unwrap();
        pump(
            &mut server,
            &mut [&mut alice, &mut bob],
            Duration::from_millis(300),
        );
        let r = command(
            &mut server,
            &mut alice,
            &mut bob,
            "/use harbor_burger",
            "Inventory",
        );
        assert!(r.starts_with("Used Harbor Burger: health 65"), "{r}");
        let r = command(
            &mut server,
            &mut alice,
            &mut bob,
            "/use harbor_burger",
            "Inventory",
        );
        assert!(r.contains("you have no Harbor Burger"), "{r}");
        let r = command(&mut server, &mut alice, &mut bob, "/inv", "Inventory");
        assert!(
            r.contains("Water Bottle x2") && !r.contains("Burger"),
            "{r}"
        );

        // Job: Bob picks delivery at the Job Center, goes on duty and completes stop 1 once.
        let payload = encode_script_args(&[
            ScriptValue::Int(7),
            ScriptValue::Str("americasm:jobs:select".into()),
            ScriptValue::Str("delivery".into()),
        ])
        .unwrap();
        bob.client
            .send_net_event_to(EventTarget::Server, EVENT_RPC_REQUEST, &payload)
            .unwrap();
        assert!(pump_until(
            &mut server,
            &mut [&mut bob, &mut alice],
            Duration::from_secs(5),
            |_, ps| !ps[0].callback_responses().is_empty()
        ));
        let resp = &bob.callback_responses()[0];
        assert_eq!(resp.first(), Some(&ScriptValue::Int(7)));
        assert_eq!(resp.get(1), Some(&ScriptValue::Bool(true)), "{resp:?}");
        let Some(ScriptValue::Map(res)) = resp.get(2) else {
            panic!("job select answer: {resp:?}");
        };
        assert_eq!(res.get("ok"), Some(&ScriptValue::Bool(true)), "{resp:?}");
        let r = command(&mut server, &mut bob, &mut alice, "/duty", "Jobs");
        assert!(r.contains("ON DUTY as Parcel Delivery"), "{r}");
        bob.stand_at(DELIVERY_STOP_1);
        pump(
            &mut server,
            &mut [&mut bob, &mut alice],
            Duration::from_millis(300),
        );
        let before = bob.chat_from("Jobs").len();
        for _ in 0..3 {
            // A double-tapped [E] (or a replayed event) must still pay once.
            bob.client
                .send_net_event_to(EventTarget::Server, "cta:jobs:checkpointReached", &[])
                .unwrap();
        }
        pump(
            &mut server,
            &mut [&mut bob, &mut alice],
            Duration::from_secs(1),
        );
        let jobs = bob.chat_from("Jobs");
        let paid: Vec<_> = jobs[before..]
            .iter()
            .filter(|m| m.starts_with("Completed"))
            .collect();
        assert_eq!(
            paid.len(),
            1,
            "one stop, one payment: {:?}",
            &jobs[before..]
        );
        assert_eq!(
            server.economy().get_money(&bob_cta, "bank").unwrap(),
            bob_bank0 + 125
        );

        // Garage: Alice buys a car, takes it out and puts it back; one row, one charge.
        alice.stand_at(HARBOR_GARAGE);
        pump(
            &mut server,
            &mut [&mut alice, &mut bob],
            Duration::from_millis(300),
        );
        let r = command(
            &mut server,
            &mut alice,
            &mut bob,
            "/garage buy sultan",
            "Garage",
        );
        assert!(r.starts_with("Bought sultan for $2500"), "{r}");
        plate = plate_from(&r);
        assert_eq!(
            server.economy().get_money(&alice_cta, "bank").unwrap(),
            bank0 - 2500
        );
        let r = command(
            &mut server,
            &mut alice,
            &mut bob,
            &format!("/garage spawn {plate}"),
            "Garage",
        );
        assert!(r.starts_with("Spawned sultan"), "{r}");
        // Bob cannot take or store Alice's car.
        bob.stand_at(HARBOR_GARAGE);
        pump(
            &mut server,
            &mut [&mut bob, &mut alice],
            Duration::from_millis(300),
        );
        let r = command(
            &mut server,
            &mut bob,
            &mut alice,
            &format!("/garage store {plate}"),
            "Garage",
        );
        assert!(r.contains("[DENIED]"), "{r}");
        let r = command(
            &mut server,
            &mut alice,
            &mut bob,
            &format!("/garage store {plate}"),
            "Garage",
        );
        assert!(r.starts_with(&format!("Stored [{plate}]")), "{r}");
        let r = command(&mut server, &mut alice, &mut bob, "/garage list", "Garage");
        assert_eq!(r, format!("{plate} (sultan, stored, locked)"));

        alice_cash = server.economy().get_money(&alice_cta, "cash").unwrap();
        alice_bank = server.economy().get_money(&alice_cta, "bank").unwrap();
        bob_bank = server.economy().get_money(&bob_cta, "bank").unwrap();
        server.flush_db().unwrap();
        alice.client.disconnect("restart");
        bob.client.disconnect("restart");
        pump(
            &mut server,
            &mut [&mut alice, &mut bob],
            Duration::from_millis(200),
        );
        server.shutdown();
    }

    // Restart: everything is there once, nothing came back twice.
    {
        let mut server = boot(&db);
        let mut alice = Player::new(&alice_id);
        let mut bob = Player::new(&bob_id);
        connect_both(&mut server, &mut alice, &mut bob);
        if full_starter {
            assert!(alice.client.character_locked());
            assert_eq!(alice.client.character().unwrap().first_name, "Rosa");
            assert!(!bob.client.character_locked());
        }
        assert_eq!(
            server.economy().get_money(&alice_cta, "cash").unwrap(),
            alice_cash
        );
        assert_eq!(
            server.economy().get_money(&alice_cta, "bank").unwrap(),
            alice_bank
        );
        assert_eq!(
            server.economy().get_money(&bob_cta, "bank").unwrap(),
            bob_bank
        );

        let r = command(&mut server, &mut alice, &mut bob, "/inv", "Inventory");
        assert!(
            r.contains("Water Bottle x2") && !r.contains("Burger"),
            "{r}"
        );
        let r = command(&mut server, &mut alice, &mut bob, "/garage list", "Garage");
        assert_eq!(r, format!("{plate} (sultan, stored, locked)"));
        let r = command(&mut server, &mut bob, &mut alice, "/garage list", "Garage");
        assert_eq!(r, "No owned vehicles registered.");
        // Bob's chosen job is saved; duty is per session, so he comes back off duty and
        // can go on duty as a courier again.
        let r = command(&mut server, &mut bob, &mut alice, "/duty", "Jobs");
        assert!(r.contains("ON DUTY as Parcel Delivery"), "{r}");

        // The stored car still comes out exactly once.
        alice.stand_at(HARBOR_GARAGE);
        pump(
            &mut server,
            &mut [&mut alice, &mut bob],
            Duration::from_millis(300),
        );
        let r = command(
            &mut server,
            &mut alice,
            &mut bob,
            &format!("/garage spawn {plate}"),
            "Garage",
        );
        assert!(r.starts_with("Spawned sultan"), "{r}");
        let r = command(
            &mut server,
            &mut alice,
            &mut bob,
            &format!("/garage spawn {plate}"),
            "Garage",
        );
        assert!(r.contains("already spawned"), "{r}");
        server.flush_db().unwrap();
        server.shutdown();
    }

    assert_eq!(
        sql_count(&db, "SELECT COUNT(*) FROM res_americasm_garage_vehicles"),
        1
    );
    assert_eq!(
        sql_count(
            &db,
            "SELECT COUNT(*) FROM res_americasm_jobs_starter_jobs WHERE job = 'delivery'"
        ),
        1
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn free_play_and_blank_leave_rp_balances_unchanged_across_mode_switches() {
    let dir = std::env::temp_dir().join(format!("g6-modes-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let db = dir.join("test.db");
    let a = PlayerIdentity::generate().unwrap();
    let b = PlayerIdentity::generate().unwrap();
    let id = a.id().as_str().to_owned();
    let mut balance = None;
    for preset in [
        WorldPreset::Freeroam,
        WorldPreset::BlankSandbox,
        WorldPreset::Freeroam,
    ] {
        let mut server = boot_starter(&db, preset);
        let mut alice = Player::new(&a);
        let mut bob = Player::new(&b);
        connect_both(&mut server, &mut alice, &mut bob);
        let cash = server.economy().get_money(&id, "cash").unwrap();
        let bank = server.economy().get_money(&id, "bank").unwrap();
        assert_eq!(*balance.get_or_insert((cash, bank)), (cash, bank));
        if preset == WorldPreset::Freeroam {
            let r = command(&mut server, &mut alice, &mut bob, "/veh sultan", "Vehicles");
            assert!(r.starts_with("Spawned Karin Sultan"), "{r}");
            let r = command(&mut server, &mut alice, &mut bob, "/dv", "Vehicles");
            assert!(r.starts_with("Despawned vehicle"), "{r}");
            assert!(bob.chat_from("Vehicles").is_empty());
        } else {
            assert!(server.resource_manager().catalog().running().is_empty());
            assert!(alice.chat_from("Jobs").is_empty());
            assert!(alice.chat_from("Economy").is_empty());
        }
        alice.client.disconnect("change preset");
        bob.client.disconnect("change preset");
        pump(
            &mut server,
            &mut [&mut alice, &mut bob],
            Duration::from_millis(200),
        );
        server.flush_db().unwrap();
        server.shutdown();
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

fn boot_in(dir: &Path) -> Server {
    let mut cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 25,
        enable_anticheat: false,
        allow_loopback_admin: false,
        db_path: Some(dir.join("americasm.db")),
        server_key_path: Some(dir.join("server_identity.key")),
        backup_dir: dir.join("backups"),
        whitelist_only: true,
        resources_dir: bundled_resources_dir(),
        ensured_resources: RESOURCES.iter().map(|s| (*s).to_owned()).collect(),
        lua_sandbox: roomy_sandbox(),
        ..ServerConfig::default()
    };
    cfg.sanitize();
    Server::bind(cfg).expect("bind server")
}

fn test_appearance() -> americasm_proto::CharacterAppearance {
    americasm_proto::CharacterAppearance {
        first_name: "Rosa".to_owned(),
        last_name: "Backup".to_owned(),
        // A Creator player body: the server only accepts listed characters.
        ped_model: 0x682F_7549_0EDA_43FB,
        hair_style: 3,
        hair_color: 2,
        top_drawable: 7,
        pants_drawable: 4,
        shoes_drawable: 2,
        ..Default::default()
    }
}

/// The admin guide's backup and restore: `backup` (console / `POST /v1/backup`) while the server
/// runs, then a fresh data folder holding only that backup as `americasm.db` and the old
/// `server_identity.key`. The same player comes back with everything as it was at the backup.
#[test]
fn backup_restores_into_a_fresh_data_dir_with_the_same_player_state() {
    let root = std::env::temp_dir().join(format!(
        "americasm_backup_restore_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let old_dir = root.join("old");
    let new_dir = root.join("new");
    std::fs::create_dir_all(&old_dir).unwrap();
    std::fs::create_dir_all(&new_dir).unwrap();
    let alice_id = PlayerIdentity::generate().unwrap();
    let alice_cta = alice_id.id().as_str().to_owned();
    let stranger_id = PlayerIdentity::generate().unwrap();

    let (backup_path, server_pub, cash, bank, plate);
    {
        let mut server = boot_in(&old_dir);
        server_pub = server.server_ed_pub();
        assert!(server.whitelist_add(&alice_cta));
        let mut alice = Player::new(&alice_id);
        let mut idle = Player::new(&PlayerIdentity::generate().unwrap());
        alice
            .client
            .connect(&server.local_addr().to_string(), "Rosa", 0x1234)
            .unwrap();
        assert!(pump_until(
            &mut server,
            &mut [&mut alice],
            Duration::from_secs(10),
            |_, ps| ps[0].client.local_player_id().is_some()
        ));
        alice
            .client
            .send_character_create(&americasm_proto::CharacterCreateRequest {
                appearance: test_appearance(),
            })
            .unwrap();
        assert!(pump_until(
            &mut server,
            &mut [&mut alice],
            Duration::from_secs(5),
            |_, ps| ps[0].client.character_locked()
        ));
        alice.stand_at(MARKET);
        pump(&mut server, &mut [&mut alice], Duration::from_millis(300));
        let r = command(
            &mut server,
            &mut alice,
            &mut idle,
            "/buy item_water 2",
            "Shops",
        );
        assert!(r.starts_with("[OK]"), "{r}");
        alice.stand_at(HARBOR_GARAGE);
        pump(&mut server, &mut [&mut alice], Duration::from_millis(300));
        let r = command(
            &mut server,
            &mut alice,
            &mut idle,
            "/garage buy sanchez",
            "Garage",
        );
        assert!(r.starts_with("Bought sanchez"), "{r}");
        plate = plate_from(&r);
        cash = server.economy().get_money(&alice_cta, "cash").unwrap();
        bank = server.economy().get_money(&alice_cta, "bank").unwrap();

        backup_path = PathBuf::from(server.trigger_backup().expect("backup"));
        assert!(
            backup_path
                .canonicalize()
                .unwrap()
                .starts_with(old_dir.join("backups").canonicalize().unwrap())
        );
        assert!(
            !backup_path.to_string_lossy().starts_with(r"\\?\"),
            "{backup_path:?}"
        );

        // After the backup: one more water. The restore must not have it.
        alice.stand_at(MARKET);
        pump(&mut server, &mut [&mut alice], Duration::from_millis(300));
        let r = command(
            &mut server,
            &mut alice,
            &mut idle,
            "/buy item_water",
            "Shops",
        );
        assert!(r.starts_with("[OK]"), "{r}");
        alice.client.disconnect("server moves");
        pump(&mut server, &mut [&mut alice], Duration::from_millis(200));
        server.shutdown();
    }

    // Restore: only the backup file and the server key go into the new folder.
    std::fs::copy(&backup_path, new_dir.join("americasm.db")).unwrap();
    std::fs::copy(
        old_dir.join("server_identity.key"),
        new_dir.join("server_identity.key"),
    )
    .unwrap();
    let mut server = boot_in(&new_dir);
    assert_eq!(
        server.server_ed_pub(),
        server_pub,
        "players' pin must still match"
    );
    assert!(
        server.whitelist_ids().contains(&alice_cta),
        "whitelist restored"
    );
    let restored = server
        .character_store()
        .get(&alice_cta)
        .expect("character restored");
    assert!(restored.locked);
    assert_eq!(restored.appearance.first_name, "Rosa");
    assert_eq!(restored.appearance.hair_style, 3);
    assert_eq!(restored.appearance.top_drawable, 7);
    assert_eq!(
        server.economy().get_money(&alice_cta, "cash").unwrap(),
        cash
    );
    assert_eq!(
        server.economy().get_money(&alice_cta, "bank").unwrap(),
        bank
    );

    // The same identity joins with its old pin; a stranger is still refused by the whitelist.
    let mut alice = Player::new(&alice_id);
    let mut stranger = Player::new(&stranger_id);
    let addr = server.local_addr().to_string();
    alice
        .client
        .connect_pinned(&addr, "Rosa", 0x1234, server_pub)
        .unwrap();
    stranger.client.connect(&addr, "Stranger", 0x1234).unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut stranger],
        Duration::from_secs(10),
        |_, ps| ps[0].client.local_player_id().is_some()
            && ps[1].client.status() == ConnectionStatus::Disconnected
    ));
    assert!(stranger.client.local_player_id().is_none());
    pump(
        &mut server,
        &mut [&mut alice, &mut stranger],
        Duration::from_millis(500),
    );
    let r = command(&mut server, &mut alice, &mut stranger, "/inv", "Inventory");
    assert!(
        r.contains("Water Bottle x2"),
        "state at the backup, not after: {r}"
    );
    let r = command(
        &mut server,
        &mut alice,
        &mut stranger,
        "/garage list",
        "Garage",
    );
    assert_eq!(r, format!("{plate} (sanchez, stored, locked)"));
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}
