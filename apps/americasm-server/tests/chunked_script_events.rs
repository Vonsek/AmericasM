//! Large server-to-client script events, pushed as many parts, through the real server, the
//! real Lua runtime and the real client transport (encrypted UDP on loopback).
//!
//! A resource that wants to send more than one event can carry (900 bytes) splits the value and
//! calls `TriggerClientEvent` once per part. Every part must arrive, intact and in order, or the
//! server must say loudly why not.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use americasm_proto::{ClientEvent, ClientTransport, ConnectionStatus};
use americasm_scripting::{ScriptValue, decode_script_args, encode_script_args};
use americasm_server::{Server, ServerConfig};

/// Payload bytes per part, like a resource that keeps each part under the 900-byte limit.
const PART_BYTES: i64 = 700;

const KIB: i64 = 1024;

/// `big:req(id, size, partBytes)` pushes `size` bytes to the sender as `big:part` events.
const SERVER_LUA: &str = r#"
-- Part i of transfer `id`: an 8-digit index, then filler that depends on id and i.
local function part(id, i, len)
    local head = string.format("%08d", i)
    local fill = string.char(65 + (id * 7 + i) % 26)
    return head .. string.rep(fill, len - #head)
end

RegisterNetEvent("big:req", function(id, size, partBytes)
    local n = (size + partBytes - 1) // partBytes
    for i = 1, n do
        local len = math.min(partBytes, size - (i - 1) * partBytes)
        TriggerClientEvent("big:part", source, id, i, n, part(id, i, len))
    end
end)
"#;

fn expected(id: i64, size: i64) -> Vec<u8> {
    let n = (size + PART_BYTES - 1) / PART_BYTES;
    let mut out = Vec::with_capacity(usize::try_from(size).unwrap());
    for i in 1..=n {
        let len = usize::try_from(PART_BYTES.min(size - (i - 1) * PART_BYTES)).unwrap();
        let start = out.len();
        out.extend_from_slice(format!("{i:08}").as_bytes());
        let fill = b'A' + u8::try_from((id * 7 + i) % 26).unwrap();
        out.resize(start + len, fill);
    }
    out
}

fn temp_resources(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "am_chunked_events_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let dir = root.join("bigpush");
    std::fs::create_dir_all(dir.join("server")).unwrap();
    std::fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"bigpush\"\nversion = \"0.1.0\"\nauthor = \"test\"\n\
         dependencies = []\n\n[scripts]\nserver = [\"server/main.lua\"]\n",
    )
    .unwrap();
    std::fs::write(dir.join("server/main.lua"), SERVER_LUA).unwrap();
    root
}

fn transfer_config(root: &Path) -> ServerConfig {
    ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: root.to_path_buf(),
        ensured_resources: vec!["bigpush".to_owned()],
        // Use the real server watchdog. A 20 ms override interrupted the Lua producer
        // on busy debug runners before all 1,498 parts could reach the transport.
        ..ServerConfig::default()
    }
}

fn bind_server(root: &Path) -> Server {
    Server::bind(transfer_config(root)).expect("bind server")
}

#[test]
fn lua_produces_the_whole_mebibyte_before_transport() {
    use americasm_proto::PlayerId;
    use americasm_resources::ResourceBundle;
    use americasm_script_lua::LuaScriptRuntime;
    use americasm_scripting::{
        InMemoryHostApi, OutboundEvent, ScriptEvent, ScriptRuntime, ScriptSide,
    };

    let root = temp_resources("producer");
    let bundle = ResourceBundle::load_from_dir(&root.join("bigpush")).unwrap();
    let host = InMemoryHostApi::new();
    let mut runtime = LuaScriptRuntime::new(ScriptSide::Server, transfer_config(&root).lua_sandbox);
    runtime.load_resource(&bundle, &host).unwrap();
    let size = 1024 * KIB;
    let request = ScriptEvent {
        name: "big:req".to_owned(),
        source: Some(PlayerId(1)),
        args: vec![
            ScriptValue::Int(5),
            ScriptValue::Int(size),
            ScriptValue::Int(PART_BYTES),
        ],
    };
    let result = runtime.dispatch_event(&request, &host);
    let events = host.drain_outbound_events();
    assert!(
        result.is_ok(),
        "producer stopped after {} parts: {result:?}",
        events.len()
    );
    let parts = (size + PART_BYTES - 1) / PART_BYTES;
    assert_eq!(events.len(), usize::try_from(parts).unwrap());
    for (index, event) in events.iter().enumerate() {
        let OutboundEvent::Client { name, args, .. } = event else {
            panic!("expected a client event");
        };
        assert_eq!(name, "big:part");
        assert_eq!(args[1], ScriptValue::Int(i64::try_from(index).unwrap() + 1));
        assert_eq!(args[2], ScriptValue::Int(parts));
    }
    std::fs::remove_dir_all(&root).unwrap();
}

/// What one client has received of one transfer.
#[derive(Default)]
struct Transfer {
    total: i64,
    last: i64,
    data: Vec<u8>,
    out_of_order: bool,
}

/// A connected test client and what it has reassembled so far.
struct Peer {
    transport: ClientTransport,
    transfers: BTreeMap<i64, Transfer>,
    /// Transfer ids in the order their first part arrived.
    started: Vec<i64>,
}

impl Peer {
    fn connect(server: &mut Server, name: &str) -> Self {
        let addr = server.local_addr().to_string();
        let mut transport = ClientTransport::new();
        transport.connect(&addr, name, 0).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && transport.status() != ConnectionStatus::Connected {
            server.step(Instant::now());
            let _ = transport.poll();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            transport.status(),
            ConnectionStatus::Connected,
            "{name} connects"
        );
        Self {
            transport,
            transfers: BTreeMap::new(),
            started: Vec::new(),
        }
    }

    fn request(&mut self, id: i64, size: i64) {
        let args = encode_script_args(&[
            ScriptValue::Int(id),
            ScriptValue::Int(size),
            ScriptValue::Int(PART_BYTES),
        ])
        .unwrap();
        self.transport.send_net_event("big:req", &args).unwrap();
    }

    fn poll(&mut self) {
        for ev in self.transport.poll().events {
            let ClientEvent::NetEvent { name, payload, .. } = ev else {
                continue;
            };
            if name != "big:part" {
                continue;
            }
            let args = decode_script_args(&payload).expect("part decodes");
            let (ScriptValue::Int(id), ScriptValue::Int(i), ScriptValue::Int(n)) =
                (&args[0], &args[1], &args[2])
            else {
                panic!("bad part header {args:?}");
            };
            let body = match &args[3] {
                ScriptValue::Str(s) => s.as_bytes(),
                ScriptValue::Bytes(b) => b.as_slice(),
                other => panic!("bad part body {other:?}"),
            };
            if !self.transfers.contains_key(id) {
                self.started.push(*id);
            }
            let t = self.transfers.entry(*id).or_default();
            t.total = *n;
            t.out_of_order |= *i != t.last + 1;
            t.last = *i;
            t.data.extend_from_slice(body);
        }
    }

    fn complete(&self, id: i64) -> bool {
        self.transfers
            .get(&id)
            .is_some_and(|t| t.total > 0 && t.last == t.total)
    }

    fn connected(&self) -> bool {
        self.transport.status() == ConnectionStatus::Connected
    }

    /// Asserts transfer `id` of `size` bytes arrived whole, in order, on a live connection.
    fn assert_intact(&self, id: i64, size: i64) {
        let status = self.transport.status();
        let t = self.transfers.get(&id);
        let (parts, total, bytes) = t.map_or((0, 0, 0), |t| (t.last, t.total, t.data.len()));
        eprintln!(
            "transfer {id}: {size} bytes sent, {bytes} received in {parts}/{total} parts, client {status:?}"
        );
        assert_eq!(
            status,
            ConnectionStatus::Connected,
            "transfer {id}: client stays connected"
        );
        let t = t.unwrap_or_else(|| panic!("transfer {id}: no part arrived"));
        assert!(!t.out_of_order, "transfer {id}: parts arrive in order");
        assert_eq!(
            t.data.len(),
            usize::try_from(size).unwrap(),
            "transfer {id}: every byte arrives"
        );
        assert!(
            t.data == expected(id, size),
            "transfer {id}: bytes arrive intact"
        );
    }
}

/// Steps the server and polls every peer until `done` holds or `timeout` passes.
fn pump(
    server: &mut Server,
    peers: &mut [&mut Peer],
    timeout: Duration,
    done: impl Fn(&[&mut Peer]) -> bool,
) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        server.step(Instant::now());
        for p in peers.iter_mut() {
            p.poll();
        }
        if done(peers) {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

const WAIT: Duration = Duration::from_secs(30);

#[test]
fn large_multi_part_events_arrive_intact_and_in_order() {
    let root = temp_resources("sizes");
    let mut server = bind_server(&root);
    let mut alice = Peer::connect(&mut server, "Alice");

    for (id, size) in [
        (1, KIB),
        (2, 16 * KIB),
        (3, 64 * KIB),
        (4, 256 * KIB),
        (5, 1024 * KIB),
    ] {
        alice.request(id, size);
        pump(&mut server, &mut [&mut alice], WAIT, |p| {
            p[0].complete(id) || !p[0].connected()
        });
        alice.assert_intact(id, size);
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn back_to_back_large_events_arrive_intact_and_in_order() {
    let root = temp_resources("burst");
    let mut server = bind_server(&root);
    let mut alice = Peer::connect(&mut server, "Alice");

    // Four 256 KiB transfers requested at once: about 1 MiB of parts queued in a few ticks.
    let ids = [11, 12, 13, 14];
    for id in ids {
        alice.request(id, 256 * KIB);
    }
    pump(&mut server, &mut [&mut alice], WAIT, |p| {
        ids.iter().all(|id| p[0].complete(*id)) || !p[0].connected()
    });
    for id in ids {
        alice.assert_intact(id, 256 * KIB);
    }
    assert_eq!(
        alice.started, ids,
        "transfers arrive in the order they were sent"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn several_clients_receive_large_events_at_once() {
    let root = temp_resources("multi");
    let mut server = bind_server(&root);
    let mut alice = Peer::connect(&mut server, "Alice");
    let mut bob = Peer::connect(&mut server, "Bob");
    let mut carol = Peer::connect(&mut server, "Carol");

    alice.request(21, 512 * KIB);
    bob.request(22, 512 * KIB);
    carol.request(23, 64 * KIB);
    carol.request(24, 512 * KIB);
    pump(
        &mut server,
        &mut [&mut alice, &mut bob, &mut carol],
        WAIT,
        |p| {
            (p[0].complete(21) && p[1].complete(22) && p[2].complete(23) && p[2].complete(24))
                || p.iter().any(|c| !c.connected())
        },
    );
    alice.assert_intact(21, 512 * KIB);
    bob.assert_intact(22, 512 * KIB);
    carol.assert_intact(23, 64 * KIB);
    carol.assert_intact(24, 512 * KIB);
    // Nobody received another player's parts.
    assert_eq!(alice.started, [21]);
    assert_eq!(bob.started, [22]);
    assert_eq!(carol.started, [23, 24]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn client_disconnecting_mid_transfer_leaves_server_healthy() {
    let root = temp_resources("leave");
    let mut server = bind_server(&root);
    let mut alice = Peer::connect(&mut server, "Alice");
    let mut bob = Peer::connect(&mut server, "Bob");

    alice.request(31, 1024 * KIB);
    pump(&mut server, &mut [&mut alice], WAIT, |p| {
        p[0].transfers.get(&31).is_some_and(|t| t.last >= 50) || !p[0].connected()
    });
    assert!(alice.connected(), "Alice is connected while parts arrive");
    assert!(
        !alice.complete(31),
        "the transfer is still under way when Alice leaves"
    );
    alice.transport.disconnect("leaving mid-transfer");
    drop(alice);

    let settle = Instant::now() + WAIT;
    while Instant::now() < settle && server.client_count() != 1 {
        server.step(Instant::now());
        bob.poll();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        server.client_count(),
        1,
        "Alice's session ends, Bob's remains"
    );

    // The server keeps running and still serves Bob in full.
    bob.request(32, 256 * KIB);
    pump(&mut server, &mut [&mut bob], WAIT, |p| {
        p[0].complete(32) || !p[0].connected()
    });
    bob.assert_intact(32, 256 * KIB);
    let _ = std::fs::remove_dir_all(&root);
}
