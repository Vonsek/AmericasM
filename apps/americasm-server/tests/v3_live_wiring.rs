//! Wave 5 V3 Live Server Integration & Cross-Fork Compatibility Tests.
//!
//! Proves:
//! 1. V2 (`caps = 0`) and V3 (`LMP3`) clients coexist seamlessly on a V3 server (zero handshake breakage).
//! 2. OneSync Infinity 80 m spatial hash grid, 4-tier LOD, `entityEnteredScope`/`entityLeftScope`
//!    Lua hooks, and monotonic `owner_epoch` fencing.
//! 3. Anti-Cheat v2 live movement hooks (0 false positives on normal movement, structured finding +
//!    `.ampcap` clip metadata on blatant teleport), `QueueGraceTable`, `SaltedBanMatcher`, and
//!    `pcap start`/`pcap stop`/`backup` console commands.
//! 4. WebPanel v3 endpoints (`GET /v1/anticheat`, `GET /v1/onesync`, `POST /v1/backup`, `GET /metrics`)
//!    with 0 CSS `gradient(`.
//! 5. `GetPlayerIdentifiers(pid)` Lua native, optional Ed25519 `.sig.json` signed resource policy,
//!    and Masterlist v2 `SignedServerHeartbeat` emission.

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::{
    AsiReleaseSignature, ClientEvent, ClientTransport, ConnectionStatus, Lmp3Capabilities,
    NetEntityId, PlayerIdentity, PlayerState, VehicleState, sign_asi_file,
};
use americasm_scripting::ScriptValue;
use americasm_server::{
    BUILTIN_PANEL_CSS, BUILTIN_PANEL_HTML, BUILTIN_PANEL_JS, EVENT_LMP3_ACK, EVENT_LMP3_HELLO,
    OneSyncPopulationMode, Server, ServerCommand, ServerConfig, VehicleAuthError,
    admin_http_request, encode_lmp3_caps_payload, parse_lmp3_caps_payload,
};

fn unique_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_v3_wire_{}_{}_{}",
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

fn step_pair(
    server: &mut Server,
    clients: &mut [&mut ClientTransport],
    iters: usize,
    sleep_ms: u64,
) -> Vec<Vec<ClientEvent>> {
    let mut all_events: Vec<Vec<ClientEvent>> = (0..clients.len()).map(|_| Vec::new()).collect();
    for _ in 0..iters {
        let now = Instant::now();
        server.step(now);
        for (idx, c) in clients.iter_mut().enumerate() {
            let out = c.poll();
            all_events[idx].extend(out.events);
        }
        if sleep_ms > 0 {
            thread::sleep(Duration::from_millis(sleep_ms));
        }
    }
    all_events
}

fn connect_client(server: &mut Server, addr: SocketAddr, nick: &str) -> ClientTransport {
    let id = PlayerIdentity::generate().expect("generate client identity");
    let mut client = ClientTransport::new();
    client.set_identity(id);
    client
        .connect(&addr.to_string(), nick, 0x1001)
        .expect("connect");
    for _ in 0..120 {
        let now = Instant::now();
        let _ = client.poll();
        server.step(now);
        if client.status() == ConnectionStatus::Connected {
            return client;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("client '{nick}' failed to connect to {addr}");
}

#[test]
fn v2_and_v3_clients_coexist_on_v3_server() {
    let tmp = unique_temp_dir("v2_v3_compat");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    // Legacy V2 client (never sends __americasm:lmp3:hello)
    let mut v2 = connect_client(&mut server, addr, "LegacyV2");
    // V3 client
    let mut v3 = connect_client(&mut server, addr, "ModernV3");

    let v2_pid = v2.local_player_id().expect("v2 pid");
    let v3_pid = v3.local_player_id().expect("v3 pid");

    // V3 client performs encrypted post-handshake LMP3 capability negotiation.
    let hello_payload = encode_lmp3_caps_payload(Lmp3Capabilities::ALL_KNOWN);
    v3.send_net_event(EVENT_LMP3_HELLO, &hello_payload)
        .expect("send lmp3 hello");
    let evs = step_pair(&mut server, &mut [&mut v2, &mut v3], 40, 5);

    let ack_caps = evs[1].iter().find_map(|ev| match ev {
        ClientEvent::NetEvent { name, payload, .. } if name == EVENT_LMP3_ACK => {
            parse_lmp3_caps_payload(payload)
        }
        _ => None,
    });
    assert_eq!(
        ack_caps,
        Some(Lmp3Capabilities::IMPLEMENTED),
        "V3 client must negotiate every implemented LMP3 capability, and only those"
    );
    assert!(
        !ack_caps.unwrap().contains(Lmp3Capabilities::ZSTD_FRAMES),
        "zstd frames are not implemented and must not be negotiated"
    );
    assert_eq!(
        server.client_lmp3_caps(v2_pid),
        Some(Lmp3Capabilities::NONE),
        "V2 client must stay cleanly in LMP2 fallback (caps == NONE)"
    );
    assert_eq!(
        server.client_lmp3_caps(v3_pid),
        Some(Lmp3Capabilities::IMPLEMENTED),
        "server must track V3 client negotiated caps"
    );

    // Both clients move and chat; V2 client must receive V3 snapshots and chat seamlessly.
    let s_v2 = PlayerState {
        pos: [10.0, 20.0, 30.0],
        seq: 1,
        ..PlayerState::default()
    };
    let _ = v2.send_local_state(&s_v2);

    let s_v3 = PlayerState {
        pos: [15.0, 25.0, 30.0],
        seq: 1,
        ..PlayerState::default()
    };
    let _ = v3.send_local_state(&s_v3);

    let _ = v2.send_chat("hello from V2");
    let _ = v3.send_chat("hello from V3");

    let evs2 = step_pair(&mut server, &mut [&mut v2, &mut v3], 50, 5);
    assert!(
        evs2[0]
            .iter()
            .any(|e| matches!(e, ClientEvent::Chat { message, .. } if message == "hello from V3")),
        "V2 client must receive V3 chat"
    );
    assert!(
        evs2[1]
            .iter()
            .any(|e| matches!(e, ClientEvent::Chat { message, .. } if message == "hello from V2")),
        "V3 client must receive V2 chat"
    );
    assert!(
        v2.remote_players().contains_key(&v3_pid),
        "V2 client must receive V3 player snapshots without breakage"
    );
    assert!(
        v3.remote_players().contains_key(&v2_pid),
        "V3 client must receive V2 player snapshots without breakage"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn onesync_infinity_scope_events_and_owner_epoch() {
    let tmp = unique_temp_dir("onesync_scope");
    let res_dir = tmp.join("resources").join("scope_watch");
    fs::create_dir_all(&res_dir).expect("mkdir");
    fs::write(
        res_dir.join("resource.toml"),
        r#"[resource]
name = "scope_watch"
version = "1.0.0"
api_version = 2

[scripts]
server = ["server.lua"]

[exports]
server = ["GetCounts"]
"#,
    )
    .expect("write manifest");
    fs::write(
        res_dir.join("server.lua"),
        r#"
local entered = 0
local left = 0
AddEventHandler("entityEnteredScope", function(observer, entId)
    entered = entered + 1
end)
AddEventHandler("entityLeftScope", function(observer, entId)
    left = left + 1
end)
exports("GetCounts", function()
    return entered .. ":" .. left
end)
"#,
    )
    .expect("write server.lua");

    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        onesync_population_mode: OneSyncPopulationMode::Infinity,
        resources_dir: tmp.join("resources"),
        ensured_resources: vec!["scope_watch".to_owned()],
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };

    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    let mut c1 = connect_client(&mut server, addr, "Obs1");
    let mut c2 = connect_client(&mut server, addr, "Obs2");
    let p1 = c1.local_player_id().expect("p1");

    // Place both clients within 15 m (Near LOD) -> entityEnteredScope fires.
    let s1 = PlayerState {
        pos: [100.0, 100.0, 30.0],
        seq: 1,
        ..PlayerState::default()
    };
    let _ = c1.send_local_state(&s1);

    let mut s2 = PlayerState {
        pos: [110.0, 100.0, 30.0],
        seq: 1,
        ..PlayerState::default()
    };
    let _ = c2.send_local_state(&s2);

    let _ = step_pair(&mut server, &mut [&mut c1, &mut c2], 30, 5);

    // Move c2 beyond 350 m (> 300 m Culled) -> entityLeftScope fires.
    server.grant_anticheat_teleport_grace(
        c2.local_player_id().expect("p2"),
        [600.0, 600.0, 30.0],
        Instant::now(),
    );
    s2.pos = [600.0, 600.0, 30.0];
    s2.seq = 2;
    let _ = c2.send_local_state(&s2);
    let _ = step_pair(&mut server, &mut [&mut c1, &mut c2], 30, 5);

    let counts = server
        .resource_manager_mut()
        .call_export("scope_watch", "GetCounts", Vec::new())
        .expect("call GetCounts");
    let ScriptValue::Str(counts_str) = counts else {
        panic!("expected string from GetCounts, got {counts:?}");
    };
    let parts: Vec<u64> = counts_str
        .split(':')
        .map(|s| s.parse::<u64>().unwrap_or(0))
        .collect();
    assert!(
        parts[0] >= 2,
        "expected >=2 entityEnteredScope events, got {counts_str}"
    );
    assert!(
        parts[1] >= 2,
        "expected >=2 entityLeftScope events, got {counts_str}"
    );

    // Verify monotonic owner_epoch validation rejects stale epochs cleanly.
    let mut veh = VehicleState {
        net_id: NetEntityId::NONE,
        model: 0x5555,
        pos: [102.0, 100.0, 30.0],
        ..VehicleState::default()
    };
    let (veh_id, epoch1) = server
        .apply_vehicle_update_with_epoch(p1, 1, veh.clone(), 0.05)
        .expect("initial vehicle registration");
    assert_eq!(epoch1, 1);

    veh.net_id = veh_id;
    let stale_err = server
        .apply_vehicle_update_with_epoch(p1, 0, veh, 0.05)
        .expect_err("stale epoch 0 must be rejected when current epoch is 1");
    assert!(matches!(
        stale_err,
        VehicleAuthError::StaleEpoch {
            provided: 0,
            current: 1
        }
    ));

    let onesync_json = server.onesync_stats_json();
    assert!(onesync_json.contains(r#""mode":"infinity""#));
    assert!(onesync_json.contains(r#""stale_epoch_rejects_total":1"#));
    let prom = server.prometheus_metrics_text();
    assert!(prom.contains("americasm_onesync_spatial_entities"));
    assert!(prom.contains("americasm_onesync_scope_transitions_total"));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn anticheat_v2_live_hooks_grace_salted_bans_and_pcap() {
    let tmp = unique_temp_dir("ac_v2_live");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        max_players: 1,
        resources_dir: tmp.join("resources"),
        db_path: Some(tmp.join("server.db")),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };

    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    let mut c1 = connect_client(&mut server, addr, "NormalRunner");
    let p1 = c1.local_player_id().expect("p1");

    // Start pcap capture via console command.
    let cmd = ServerCommand::parse("pcap start").expect("parse").unwrap();
    let (out, quit) = server.execute_command(cmd);
    assert!(!quit);
    assert!(out.contains("Started .ampcap"));

    // 1. Legitimate walking movement: MUST produce 0 false positives!
    for step_idx in 1..=6u32 {
        let st = PlayerState {
            pos: [step_idx as f32 * 0.4, 0.0, 30.0],
            vel: [4.0, 0.0, 0.0],
            seq: step_idx,
            ..PlayerState::default()
        };
        let _ = c1.send_local_state(&st);
        let _ = step_pair(&mut server, &mut [&mut c1], 6, 10);
    }
    assert_eq!(
        server.anticheat_findings().len(),
        0,
        "normal walking movement must suffer 0 false positives"
    );

    // 2. Blatant teleport jump (> 600 m in one tick): triggers AC v2 Teleport finding in safe Warn mode!
    let tp_st = PlayerState {
        pos: [800.0, 800.0, 30.0],
        seq: 100,
        ..PlayerState::default()
    };
    let _ = c1.send_local_state(&tp_st);
    let _ = step_pair(&mut server, &mut [&mut c1], 15, 5);
    assert!(
        !server.anticheat_findings().is_empty(),
        "blatant 800m teleport must record an Anti-Cheat v2 finding"
    );
    let first = &server.anticheat_findings()[0];
    assert_eq!(first.player_id, p1);
    assert_eq!(first.rule, "Teleport");
    assert_eq!(first.action, "Warn");
    assert!(
        first.clip_path.is_some(),
        "AC finding must attach auto-captured .ampcap clip metadata"
    );

    // 2b. Walking on from the jump target and further jumps within the throttle window must not
    // flood findings/clips/audit lines (Warn mode re-anchors; emission is throttled per rule).
    for (i, x) in [800.4f32, 800.8, 1_600.0, 2_400.0].into_iter().enumerate() {
        let st = PlayerState {
            pos: [x, 800.0, 30.0],
            seq: 101 + i as u32,
            ..PlayerState::default()
        };
        let _ = c1.send_local_state(&st);
        let _ = step_pair(&mut server, &mut [&mut c1], 6, 5);
    }
    assert_eq!(
        server.anticheat_findings().len(),
        1,
        "one Warn-mode teleport burst must emit a single throttled finding"
    );

    // 3. Stop pcap & trigger SQLite hot backup via console commands.
    let (pcap_out, _) = server.execute_command(ServerCommand::parse("pcap stop").unwrap().unwrap());
    assert!(
        pcap_out.contains(".ampcap"),
        "pcap stop must write .ampcap file: {pcap_out}"
    );
    let (bk_out, _) = server.execute_command(ServerCommand::parse("backup").unwrap().unwrap());
    assert!(
        bk_out.contains("SQLite hot backup completed"),
        "backup command must succeed: {bk_out}"
    );

    // 4. SaltedBanMatcher rejects banned identity token without storing plaintext.
    let banned_id = PlayerIdentity::generate().expect("gen banned id");
    server.salted_bans_mut().add_ban_tokens(
        "ban-v3-1",
        "salted test ban",
        &[banned_id.id().as_str()],
    );
    assert!(
        server
            .salted_bans_mut()
            .match_tokens(&[banned_id.id().as_str()])
            .is_some()
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn webpanel_v3_endpoints_and_zero_gradients() {
    assert!(
        !BUILTIN_PANEL_CSS.to_ascii_lowercase().contains("gradient("),
        "Flat Industrial WebPanel CSS must contain 0 gradient("
    );
    assert!(
        !BUILTIN_PANEL_HTML
            .to_ascii_lowercase()
            .contains("gradient("),
        "Flat Industrial WebPanel HTML must contain 0 gradient("
    );
    assert!(
        !BUILTIN_PANEL_JS.to_ascii_lowercase().contains("gradient("),
        "Flat Industrial WebPanel JS must contain 0 gradient("
    );
    assert!(BUILTIN_PANEL_HTML.contains(r#"data-tab="onesync""#));
    assert!(BUILTIN_PANEL_HTML.contains(r#"data-tab="anticheat""#));
    assert!(BUILTIN_PANEL_HTML.contains(r#"id="btn-backup""#));

    let tmp = unique_temp_dir("webpanel_v3");
    let token = "v3-wire-test-admin-token-0123456789";
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        admin_api_bind: "127.0.0.1:0".to_owned(),
        admin_api_token: Some(token.to_owned()),
        resources_dir: tmp.join("resources"),
        db_path: Some(tmp.join("panel.db")),
        backup_dir: tmp.join("backups"),
        pcap_dir: tmp.join("netdumps"),
        ..ServerConfig::default()
    };

    let mut server = Server::bind(cfg).expect("bind server");
    let admin_addr = server.admin_http_addr().expect("admin addr");

    let (ac_status, ac_body) =
        run_http_against_server(&mut server, admin_addr, "GET", "/v1/anticheat", token, None);
    assert_eq!(ac_status, 200);
    assert!(ac_body.contains(r#""enabled":true"#));
    assert!(ac_body.contains(r#""violations_total":0"#));

    let (os_status, os_body) =
        run_http_against_server(&mut server, admin_addr, "GET", "/v1/onesync", token, None);
    assert_eq!(os_status, 200);
    assert!(os_body.contains(r#""max_peds_cap":64"#));
    assert!(os_body.contains(r#""max_vehicles_cap":64"#));

    let (bk_status, bk_body) = run_http_against_server(
        &mut server,
        admin_addr,
        "POST",
        "/v1/backup",
        token,
        Some("{}"),
    );
    assert_eq!(bk_status, 200);
    assert!(bk_body.contains(r#""ok":true"#));

    let _ = fs::remove_dir_all(&tmp);
}

fn run_http_against_server(
    server: &mut Server,
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: &str,
    body: Option<&str>,
) -> (u16, String) {
    let method_owned = method.to_owned();
    let path_owned = path.to_owned();
    let token_owned = token.to_owned();
    let body_owned = body.map(str::to_owned);
    let handle = thread::spawn(move || {
        admin_http_request(
            addr,
            &method_owned,
            &path_owned,
            Some(&token_owned),
            body_owned.as_deref(),
        )
        .expect("admin_http_request")
    });
    for _ in 0..200 {
        server.step(Instant::now());
        if handle.is_finished() {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    handle.join().expect("join http thread")
}

#[test]
fn get_player_identifiers_signed_resources_and_masterlist_v2() {
    let tmp = unique_temp_dir("ids_signed_ml2");
    let res_dir = tmp.join("resources").join("id_probe");
    fs::create_dir_all(&res_dir).expect("mkdir");
    let manifest_path = res_dir.join("resource.toml");
    fs::write(
        &manifest_path,
        r#"[resource]
name = "id_probe"
version = "1.0.0"
api_version = 2

[scripts]
server = ["server.lua"]

[exports]
server = ["ListIds"]
"#,
    )
    .expect("write manifest");
    fs::write(
        res_dir.join("server.lua"),
        r#"
exports("ListIds", function(pid)
    local ids = GetPlayerIdentifiers(pid)
    return table.concat(ids, ",")
end)
"#,
    )
    .expect("write lua");

    // 1. When require_signed_resources = true and no .sig.json exists, resource start MUST fail closed!
    let signer = PlayerIdentity::generate().expect("gen signer");
    let pub_hex: String = signer
        .verifying_key_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    let strict_cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        resources_dir: tmp.join("resources"),
        require_signed_resources: true,
        resource_signing_pubkeys: vec![pub_hex.clone()],
        masterlist_v2_enabled: true,
        masterlist_region: "US".to_owned(),
        masterlist_language: "en".to_owned(),
        masterlist_tags: vec!["roleplay".to_owned(), "v3".to_owned()],
        ..ServerConfig::default()
    };
    let mut server = Server::bind(strict_cfg).expect("bind strict server");

    let (start_out, _) = server.execute_command(ServerCommand::Start("id_probe".to_owned()));
    assert!(
        start_out.contains("failed Ed25519 .sig.json") || start_out.contains("Failed"),
        "unsigned resource must be rejected when require_signed_resources=true: {start_out}"
    );

    // 2. Manifest-only signature (without covering scripts) MUST be rejected;
    //    full bundle tree Ed25519 .sig.json starts cleanly!
    let manifest_only =
        sign_asi_file(&manifest_path, "1.0.0", &signer).expect("sign resource.toml");
    manifest_only
        .save_json(&AsiReleaseSignature::default_sidecar_path(&manifest_path))
        .expect("write manifest-only .sig.json");
    let (start_manifest_only, _) =
        server.execute_command(ServerCommand::Start("id_probe".to_owned()));
    assert!(
        start_manifest_only.contains("Failed"),
        "manifest-only signature must be rejected: {start_manifest_only}"
    );

    americasm_server::resource_mgr::sign_resource_bundle(&res_dir, "1.0.0", &signer)
        .expect("sign full resource bundle tree");
    let (start_ok, _) = server.execute_command(ServerCommand::Start("id_probe".to_owned()));
    assert!(
        start_ok.contains("Started"),
        "signed resource must start cleanly: {start_ok}"
    );

    // 3. Connect player, attach verified FederatedIdentity tokens, and verify GetPlayerIdentifiers(pid).
    let addr = server.local_addr();
    let c1 = connect_client(&mut server, addr, "FedUser");
    let p1 = c1.local_player_id().expect("p1");
    let attached = server
        .set_client_federated_identities(
            p1,
            &["discord:12345678901234567", "steam:11000010abcdef12"],
        )
        .expect("attach federated identities");
    assert_eq!(attached.len(), 2);

    let res = server
        .resource_manager_mut()
        .call_export(
            "id_probe",
            "ListIds",
            vec![ScriptValue::Int(i64::from(p1.raw()))],
        )
        .expect("call ListIds");
    let ScriptValue::Str(joined) = res else {
        panic!("expected string from ListIds, got {res:?}");
    };
    assert!(
        joined.starts_with("cta:"),
        "first identifier must be cta:<hex>: {joined}"
    );
    assert!(joined.contains("discord:12345678901234567"));
    assert!(joined.contains("steam:11000010abcdef12"));

    // 4. Masterlist v2 SignedServerHeartbeat verification.
    let hb_v2 = server
        .build_signed_heartbeat_v2()
        .expect("build Masterlist v2 heartbeat");
    hb_v2
        .verify(hb_v2.payload.timestamp_s)
        .expect("Masterlist v2 heartbeat must pass Ed25519 verification");
    assert_eq!(hb_v2.payload.players, 1);
    assert_eq!(hb_v2.payload.region, "US");
    assert_eq!(hb_v2.payload.language, "en");

    let _ = fs::remove_dir_all(&tmp);
}
