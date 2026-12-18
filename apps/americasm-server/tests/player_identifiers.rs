//! `steam:`, `discord:` and `ip:` identifiers end to end: a connected game sends a proof, the
//! server checks it off the tick (here with stand-in checkers) and server scripts see the
//! identifier through all four identifier natives, in Lua and JavaScript, with no stale ones
//! after a reconnect.

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::{ClientEvent, ClientTransport, ConnectionStatus, PlayerIdentity};
use americasm_scripting::{ScriptValue, encode_script_args};
use americasm_server::identity::{
    CheckError, EVENT_DISCORD_APP, EVENT_RESULT, EVENT_STEAM, IdentityChecker,
    IdentityKind, IdentityProvider, Proof,
};
use americasm_server::{Server, ServerCommand, ServerConfig};

const STEAM_ID: &str = "steam:1100001031aad4e";
const DISCORD_ID: &str = "discord:123456789012345678";

/// Steam stand-in: ticket "aa..." is the account, "dead" is refused, anything while `down`
/// is an outage.
struct FakeSteam(Arc<AtomicBool>);

impl IdentityProvider for FakeSteam {
    fn kind(&self) -> IdentityKind {
        IdentityKind::Steam
    }
    fn check(&self, proof: &Proof) -> Result<String, CheckError> {
        if self.0.load(Ordering::SeqCst) {
            return Err(CheckError::Unavailable("timed out".to_owned()));
        }
        match proof {
            Proof::SteamTicket(t) if t.starts_with("aa") => Ok(STEAM_ID.to_owned()),
            _ => Err(CheckError::Rejected("Steam error 102".to_owned())),
        }
    }
}

struct FakeDiscord;

impl IdentityProvider for FakeDiscord {
    fn kind(&self) -> IdentityKind {
        IdentityKind::Discord
    }
    fn check(&self, proof: &Proof) -> Result<String, CheckError> {
        match proof {
            Proof::DiscordReported(id) if id == "123456789012345678" => Ok(DISCORD_ID.to_owned()),
            _ => Err(CheckError::Rejected("unknown account".to_owned())),
        }
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_ids_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A Lua and a JavaScript resource, each exporting `Ids(pid)`:
/// "list|count|each index|by type steam,discord,ip,cta,license,nope".
fn write_probes(resources: &std::path::Path) {
    let lua = resources.join("ids_lua");
    fs::create_dir_all(&lua).unwrap();
    fs::write(
        lua.join("resource.toml"),
        "[resource]\nname = \"ids_lua\"\nversion = \"1.0.0\"\napi_version = 2\n\n[scripts]\nserver = [\"server.lua\"]\n\n[exports]\nserver = [\"Ids\", \"Leaked\"]\n",
    )
    .unwrap();
    fs::write(
        lua.join("server.lua"),
        r#"
local leaked = 0
RegisterNetEvent("__americasm:identity:steam")
AddEventHandler("__americasm:identity:steam", function() leaked = leaked + 1 end)
exports("Leaked", function() return leaked end)
exports("Ids", function(pid)
    local list = table.concat(GetPlayerIdentifiers(pid), ",")
    local n = GetNumPlayerIdentifiers(pid)
    local each = {}
    for i = 0, n do each[#each + 1] = GetPlayerIdentifier(pid, i) or "nil" end
    local by = {}
    for _, t in ipairs({ "steam", "discord", "ip", "cta", "license", "nope" }) do
        by[#by + 1] = GetPlayerIdentifierByType(pid, t) or "nil"
    end
    return list .. "|" .. n .. "|" .. table.concat(each, ",") .. "|" .. table.concat(by, ",")
end)
"#,
    )
    .unwrap();
    let js = resources.join("ids_js");
    fs::create_dir_all(&js).unwrap();
    fs::write(
        js.join("resource.toml"),
        "[resource]\nname = \"ids_js\"\nversion = \"1.0.0\"\napi_version = 2\nruntime = \"js\"\n\n[scripts]\nserver = [\"server.js\"]\n\n[exports]\nserver = [\"Ids\"]\n",
    )
    .unwrap();
    fs::write(
        js.join("server.js"),
        r#"
exports("Ids", function (pid) {
    const ids = GetPlayerIdentifiers(pid);
    const n = GetNumPlayerIdentifiers(pid);
    let each = [];
    for (let i = 0; i <= n; i++) {
        const id = GetPlayerIdentifier(pid, i);
        each.push(id === null ? "nil" : id);
    }
    let by = [];
    for (const t of ["steam", "discord", "ip", "cta", "license", "nope"]) {
        const id = GetPlayerIdentifierByType(pid, t);
        by.push(id === null ? "nil" : id);
    }
    return ids.join(",") + "|" + n + "|" + each.join(",") + "|" + by.join(",");
});
"#,
    )
    .unwrap();
}

fn connect(server: &mut Server, addr: SocketAddr, identity: PlayerIdentity) -> ClientTransport {
    let mut client = ClientTransport::new();
    client.set_identity(identity);
    client.connect(&addr.to_string(), "IdUser", 0x1001).expect("connect");
    for _ in 0..200 {
        let _ = client.poll();
        server.step(Instant::now());
        if client.status() == ConnectionStatus::Connected {
            return client;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("client did not connect");
}

fn send(client: &mut ClientTransport, name: &str, args: &[ScriptValue]) {
    client
        .send_net_event(name, &encode_script_args(args).unwrap())
        .expect("send proof");
}

/// Steps until the client gets an identity result; returns `(kind, ok, message)`.
fn wait_result(server: &mut Server, client: &mut ClientTransport) -> (String, bool, String) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        server.step(Instant::now());
        for ev in client.poll().events {
            if let ClientEvent::NetEvent { name, payload, .. } = ev
                && name == EVENT_RESULT
            {
                let args = americasm_scripting::decode_script_args(&payload).unwrap();
                match args.as_slice() {
                    [ScriptValue::Str(k), ScriptValue::Bool(ok), ScriptValue::Str(m)] => {
                        return (k.clone(), *ok, m.clone());
                    }
                    other => panic!("bad result args {other:?}"),
                }
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("no identity result");
}

fn ids(server: &mut Server, resource: &str, pid: u16) -> String {
    match server
        .resource_manager_mut()
        .call_export(resource, "Ids", vec![ScriptValue::Int(i64::from(pid))])
        .expect("call Ids")
    {
        ScriptValue::Str(s) => s,
        other => panic!("Ids gave {other:?}"),
    }
}

#[test]
fn steam_discord_and_ip_identifiers_reach_lua_and_javascript_in_order_without_stale_ones() {
    let tmp = temp_dir("e2e");
    let resources = tmp.join("resources");
    write_probes(&resources);
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        resources_dir: resources,
        script_player_ips: true,
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind");
    let steam_down = Arc::new(AtomicBool::new(false));
    server.set_identity_checker(IdentityChecker::start(vec![
        Box::new(FakeSteam(Arc::clone(&steam_down))),
        Box::new(FakeDiscord),
    ]));
    for r in ["ids_lua", "ids_js"] {
        let (out, _) = server.execute_command(ServerCommand::Start(r.to_owned()));
        assert!(out.contains("Started"), "{r}: {out}");
    }
    let addr = server.local_addr();
    let identity = PlayerIdentity::generate().unwrap();
    let mut c = connect(&mut server, addr, identity.clone());
    let pid = c.local_player_id().unwrap().raw();
    let cta = ids(&mut server, "ids_lua", pid)
        .split(',')
        .next()
        .unwrap()
        .to_owned();
    assert!(cta.starts_with("cta:"), "{cta}");
    let hex = cta.trim_start_matches("cta:").to_owned();
    let ip = "ip:127.0.0.1";

    // Only cta + ip (the address the server sees, opted in) before any proof.
    let before = format!("{cta},{ip}|2|{cta},{ip},nil|nil,nil,{ip},{cta},license:{hex},nil");
    assert_eq!(ids(&mut server, "ids_lua", pid), before);
    assert_eq!(ids(&mut server, "ids_js", pid), before);

    // A refused Steam ticket and a malformed one add nothing.
    send(&mut c, EVENT_STEAM, &[ScriptValue::Str("dead".to_owned())]);
    let (kind, ok, msg) = wait_result(&mut server, &mut c);
    assert_eq!((kind.as_str(), ok), ("steam", false), "{msg}");
    send(&mut c, EVENT_STEAM, &[ScriptValue::Str("not hex!".to_owned())]);
    assert_eq!(ids(&mut server, "ids_lua", pid), before);

    // Discord first, Steam after: the list still reads cta, steam, discord, ip.
    send(&mut c, EVENT_DISCORD_APP, &[ScriptValue::Str("123456789012345678".to_owned())]);
    assert_eq!(wait_result(&mut server, &mut c), ("discord".to_owned(), true, "ok".to_owned()));
    send(&mut c, EVENT_STEAM, &[ScriptValue::Str("aa11".to_owned())]);
    assert_eq!(wait_result(&mut server, &mut c), ("steam".to_owned(), true, "ok".to_owned()));
    let all = format!(
        "{cta},{STEAM_ID},{DISCORD_ID},{ip}|4|{cta},{STEAM_ID},{DISCORD_ID},{ip},nil|{STEAM_ID},{DISCORD_ID},{ip},{cta},license:{hex},nil"
    );
    assert_eq!(ids(&mut server, "ids_lua", pid), all);
    assert_eq!(ids(&mut server, "ids_js", pid), all);

    // The same account checked again is listed once.
    send(&mut c, EVENT_STEAM, &[ScriptValue::Str("aa22".to_owned())]);
    let _ = wait_result(&mut server, &mut c);
    assert_eq!(ids(&mut server, "ids_lua", pid), all);

    // Proofs never reach scripts.
    let leaked = server
        .resource_manager_mut()
        .call_export("ids_lua", "Leaked", vec![])
        .unwrap();
    assert_eq!(leaked, ScriptValue::Int(0));

    // Reconnect with the same key: nothing from the old session carries over.
    c.disconnect("bye");
    for _ in 0..50 {
        server.step(Instant::now());
        let _ = c.poll();
        thread::sleep(Duration::from_millis(5));
    }
    drop(c);
    let mut c2 = connect(&mut server, addr, identity);
    let pid2 = c2.local_player_id().unwrap().raw();
    let fresh = format!("{cta},{ip}|2|{cta},{ip},nil|nil,nil,{ip},{cta},license:{hex},nil");
    assert_eq!(ids(&mut server, "ids_lua", pid2), fresh);

    // Steam down during the check: no identifier, the player stays connected; back up later,
    // the next ticket works.
    steam_down.store(true, Ordering::SeqCst);
    send(&mut c2, EVENT_STEAM, &[ScriptValue::Str("aa33".to_owned())]);
    let (_, ok, msg) = wait_result(&mut server, &mut c2);
    assert!(!ok && msg.starts_with("unavailable"), "{msg}");
    assert_eq!(c2.status(), ConnectionStatus::Connected);
    assert_eq!(ids(&mut server, "ids_lua", pid2), fresh);
    steam_down.store(false, Ordering::SeqCst);
    send(&mut c2, EVENT_STEAM, &[ScriptValue::Str("aa44".to_owned())]);
    assert!(wait_result(&mut server, &mut c2).1);
    assert!(ids(&mut server, "ids_lua", pid2).starts_with(&format!("{cta},{STEAM_ID},{ip}|3|")));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn discord_id_only_reads_the_account_from_the_players_discord_app() {
    let tmp = temp_dir("discord_app");
    let resources = tmp.join("resources");
    write_probes(&resources);
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        resources_dir: resources,
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind");
    let (out, _) = server.execute_command(ServerCommand::Start("ids_lua".to_owned()));
    assert!(out.contains("Started"), "{out}");
    let addr = server.local_addr();
    let mut c = connect(&mut server, addr, PlayerIdentity::generate().unwrap());
    let pid = c.local_player_id().unwrap().raw();
    // With no setup the server takes the account the player's Discord app reports; a value
    // that is not a Discord user id is ignored and adds nothing.
    send(&mut c, EVENT_DISCORD_APP, &[ScriptValue::Str("not-an-id".to_owned())]);
    assert!(!ids(&mut server, "ids_lua", pid).contains("discord:"));
    send(&mut c, EVENT_DISCORD_APP, &[ScriptValue::Str("123456789012345678".to_owned())]);
    assert_eq!(wait_result(&mut server, &mut c), ("discord".to_owned(), true, "ok".to_owned()));
    let got = ids(&mut server, "ids_lua", pid);
    assert!(got.contains(&format!(",{DISCORD_ID}|2|")), "{got}");
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn without_a_key_proofs_are_answered_off_and_nothing_changes() {
    let tmp = temp_dir("off");
    let resources = tmp.join("resources");
    write_probes(&resources);
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        resources_dir: resources,
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind");
    let (out, _) = server.execute_command(ServerCommand::Start("ids_lua".to_owned()));
    assert!(out.contains("Started"), "{out}");
    let addr = server.local_addr();
    let mut c = connect(&mut server, addr, PlayerIdentity::generate().unwrap());
    let pid = c.local_player_id().unwrap().raw();
    send(&mut c, EVENT_STEAM, &[ScriptValue::Str("aa11".to_owned())]);
    let (kind, ok, msg) = wait_result(&mut server, &mut c);
    assert_eq!((kind.as_str(), ok), ("steam", false));
    assert!(msg.starts_with("off"), "{msg}");
    let got = ids(&mut server, "ids_lua", pid);
    assert!(got.starts_with("cta:") && got.contains("|1|"), "{got}");
    assert_eq!(c.status(), ConnectionStatus::Connected);
    let _ = fs::remove_dir_all(&tmp);
}
