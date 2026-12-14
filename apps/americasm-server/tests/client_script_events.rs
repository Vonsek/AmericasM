//! Large client-to-server script events, sent as many parts, through the real client transport,
//! the real server and the real Lua runtime (encrypted UDP on loopback).
//!
//! A client script that sends more than one event can carry (900 bytes) splits the value and
//! calls `TriggerServerEvent` once per part, all in one script turn. Every part must reach the
//! server resource, intact and in order, or something must say loudly why not.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use americasm_proto::{ClientEvent, ClientTransport, ConnectionStatus};
use americasm_scripting::{ScriptValue, decode_script_args, encode_script_args};
use americasm_server::{Server, ServerConfig};

const PART_BYTES: i64 = 700;
const KIB: i64 = 1024;

/// `up:part(id, i, n, body)` checks each part and answers `up:done(id, bytes, ok)` after the last.
const SERVER_LUA: &str = r#"
local function part(id, i, len)
    local head = string.format("%08d", i)
    local fill = string.char(65 + (id * 7 + i) % 26)
    return head .. string.rep(fill, len - #head)
end

local got = {}

RegisterNetEvent("up:part", function(id, i, n, body)
    local key = tostring(source) .. ":" .. tostring(id)
    local t = got[key]
    if not t then
        t = { nextPart = 1, bytes = 0, ok = true }
        got[key] = t
    end
    if i ~= t.nextPart or body ~= part(id, i, #body) then
        t.ok = false
    end
    t.nextPart = i + 1
    t.bytes = t.bytes + #body
    if i == n then
        got[key] = nil
        TriggerClientEvent("up:done", source, id, t.bytes, t.ok)
    end
end)
"#;

fn part(id: i64, i: i64, len: usize) -> Vec<u8> {
    let mut out = format!("{i:08}").into_bytes();
    let fill = b'A' + u8::try_from((id * 7 + i) % 26).unwrap();
    out.resize(len, fill);
    out
}

fn temp_resources(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "am_client_events_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let dir = root.join("bigsink");
    std::fs::create_dir_all(dir.join("server")).unwrap();
    std::fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"bigsink\"\nversion = \"0.1.0\"\nauthor = \"test\"\n\
         dependencies = []\n\n[scripts]\nserver = [\"server/main.lua\"]\n",
    )
    .unwrap();
    std::fs::write(dir.join("server/main.lua"), SERVER_LUA).unwrap();
    root
}

fn bind_server(root: &Path) -> Server {
    Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: root.to_path_buf(),
        ensured_resources: vec!["bigsink".to_owned()],
        // See chunked_script_events.rs: keep the Lua watchdog out of an unoptimized build.
        lua_sandbox: americasm_script_lua::sandbox::LuaSandboxConfig {
            hard_budget_us: 20_000,
            warn_budget_us: 20_000,
            ..ServerConfig::default().lua_sandbox
        },
        ..ServerConfig::default()
    })
    .expect("bind server")
}

fn connect(server: &mut Server, name: &str) -> ClientTransport {
    let addr = server.local_addr().to_string();
    let mut t = ClientTransport::new();
    t.connect(&addr, name, 0).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && t.status() != ConnectionStatus::Connected {
        server.step(Instant::now());
        let _ = t.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(t.status(), ConnectionStatus::Connected, "{name} connects");
    t
}

/// Sends transfer `id` of `size` bytes the way a client script does: every part in one turn.
fn send_all(t: &mut ClientTransport, id: i64, size: i64) {
    let n = (size + PART_BYTES - 1) / PART_BYTES;
    for i in 1..=n {
        let len = usize::try_from(PART_BYTES.min(size - (i - 1) * PART_BYTES)).unwrap();
        let args = encode_script_args(&[
            ScriptValue::Int(id),
            ScriptValue::Int(i),
            ScriptValue::Int(n),
            ScriptValue::Bytes(part(id, i, len)),
        ])
        .unwrap();
        assert_eq!(t.send_script_event("up:part", &args).ok(), Some(true));
    }
}

/// Seconds the pacing needs for `size` bytes, plus slack for a slow test machine.
fn paced_wait(size: i64) -> Duration {
    let parts = (size + PART_BYTES - 1) / PART_BYTES;
    Duration::from_secs_f64(parts as f64 / americasm_proto::client::SCRIPT_EVENTS_PER_SEC + 15.0)
}

/// Pumps until the server confirms transfer `id`, the client drops, or the wait runs out.
fn wait_done(
    server: &mut Server,
    t: &mut ClientTransport,
    id: i64,
    wait: Duration,
) -> Option<(i64, bool)> {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline && t.status() == ConnectionStatus::Connected {
        server.step(Instant::now());
        for ev in t.poll().events {
            if let ClientEvent::NetEvent { name, payload, .. } = ev
                && name == "up:done"
            {
                let args = decode_script_args(&payload).unwrap();
                if let (ScriptValue::Int(got_id), ScriptValue::Int(bytes), ScriptValue::Bool(ok)) =
                    (&args[0], &args[1], &args[2])
                    && *got_id == id
                {
                    return Some((*bytes, *ok));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    None
}

fn upload_sizes(tag: &str, sizes: &[(i64, i64)]) {
    let root = temp_resources(tag);
    let mut server = bind_server(&root);
    let mut failures = Vec::new();
    for &(id, size) in sizes {
        let mut t = connect(&mut server, &format!("Uploader{id}"));
        let started = Instant::now();
        send_all(&mut t, id, size);
        let done = wait_done(&mut server, &mut t, id, paced_wait(size));
        eprintln!(
            "upload {id}: {size} bytes -> {done:?} after {:.1} s, client {:?} {:?}",
            started.elapsed().as_secs_f32(),
            t.status(),
            t.last_disconnect_reason(),
        );
        if done != Some((size, true)) {
            failures.push(size);
        }
        t.disconnect("done");
        for _ in 0..20 {
            server.step(Instant::now());
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    let _ = std::fs::remove_dir_all(&root);
    assert!(
        failures.is_empty(),
        "uploads that did not arrive intact: {failures:?}"
    );
}

// Before pacing (dev/3.0 + #111, 2026-12-15): 64 KiB and 256 KiB lost parts to the server's
// NetEvent rate limit (24 burst, 12/s, `RateLimitPolicy`) with the client still connected, and
// 1 MiB made the client drop itself with "Reliable send queue overflow.".
#[test]
fn multi_part_uploads_reach_the_server_intact() {
    upload_sizes("sizes", &[(1, KIB), (2, 16 * KIB), (3, 64 * KIB)]);
}

/// The same for 256 KiB and 1 MiB: about 3.5 minutes at the paced rate.
#[test]
#[ignore = "slow: about 3.5 minutes"]
fn very_large_multi_part_uploads_reach_the_server_intact() {
    upload_sizes("large", &[(4, 256 * KIB), (5, 1024 * KIB)]);
}

/// A burst far past the reliable window stays queued on the client instead of disconnecting it,
/// leaves at the paced rate, and a backlog past its limit drops new events with a count.
#[test]
fn a_huge_burst_is_paced_without_disconnecting_and_the_backlog_is_bounded() {
    let root = temp_resources("burst");
    let mut server = bind_server(&root);
    let mut t = connect(&mut server, "Burst");
    send_all(&mut t, 6, 1024 * KIB);
    let (queued, _) = t.script_event_backlog();
    assert!(
        queued > 1_000,
        "most of 1 MiB waits on the client: {queued}"
    );

    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(3) {
        server.step(Instant::now());
        let _ = t.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        t.status(),
        ConnectionStatus::Connected,
        "{:?}",
        t.last_disconnect_reason()
    );
    let (left, _) = t.script_event_backlog();
    let sent = queued - left;
    let max = (3.5 * americasm_proto::client::SCRIPT_EVENTS_PER_SEC) as usize + 1;
    assert!(sent >= 20 && sent <= max, "paced: {sent} parts left in 3 s");

    let body = vec![b'x'; 700];
    let mut accepted = 0;
    loop {
        match t.send_script_event("up:fill", &body) {
            Ok(true) => accepted += 1,
            Ok(false) => break,
            Err(e) => panic!("{e}"),
        }
        assert!(accepted < 100_000, "the backlog is bounded");
    }
    assert_eq!(t.take_script_events_dropped(), 1);
    assert_eq!(t.take_script_events_dropped(), 0);
    assert_eq!(t.status(), ConnectionStatus::Connected);

    t.disconnect("done");
    assert_eq!(
        t.script_event_backlog(),
        (0, 0),
        "a disconnect clears the backlog"
    );
    let _ = std::fs::remove_dir_all(&root);
}
