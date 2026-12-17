//! `SetHttpHandler`: a resource answers HTTP requests under `/<resource>/` on the game port
//! (TCP) and the asset port, at once or later, with its own status, headers and body; a request
//! without a handler gets 404, one that is never answered 504, and one whose handler fails 500.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use americasm_server::{Server, ServerCommand, ServerConfig};

/// A port free for both UDP and TCP.
fn free_port() -> u16 {
    loop {
        let udp = UdpSocket::bind("127.0.0.1:0").expect("udp port");
        let addr = udp.local_addr().expect("udp addr");
        if TcpListener::bind(addr).is_ok() {
            return addr.port();
        }
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_script_http_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn write_resource(resources: &Path, name: &str, lua: &str) {
    let dir = resources.join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("resource.toml"),
        format!(
            "[resource]\nname = \"{name}\"\nversion = \"1.0.0\"\napi_version = 2\n\n[scripts]\nserver = [\"server.lua\"]\n"
        ),
    )
    .unwrap();
    fs::write(dir.join("server.lua"), lua).unwrap();
}

const SHOP: &str = r#"
SetHttpHandler(function(req, res)
    if req.path == "/ping" then
        res.writeHead(201, { ["Content-Type"] = "application/json", ["X-Shop"] = "yes" })
        res.send('{"method":"' .. req.method .. '","path":"' .. req.path .. '","from":"' .. req.address .. '"}')
    elseif req.path:sub(1, 6) == "/query" then
        res.send(req.path .. "|" .. tostring(req.headers["X-Token"]))
    elseif req.path == "/echo" then
        req.setDataHandler(function(body)
            res.write("got:")
            res.send(body)
        end)
    elseif req.path == "/later" then
        SetTimeout(100, function() res.send("late answer") end)
    elseif req.path == "/boom" then
        error("handler failed")
    elseif req.path == "/twice" then
        res.send("one")
        local ok = pcall(res.send, "two")
        print("second send refused: " .. tostring(not ok))
    end
    -- "/never" is not answered.
end)
"#;

fn request(server: &mut Server, addr: SocketAddr, raw: &str, wait: Duration) -> String {
    let mut conn = TcpStream::connect(addr).expect("connect");
    conn.set_nonblocking(true).expect("non-blocking");
    conn.write_all(raw.as_bytes()).expect("send");
    let (mut out, started) = (Vec::new(), Instant::now());
    let mut buf = [0u8; 4096];
    while started.elapsed() < wait {
        server.step(Instant::now());
        match conn.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(e) => panic!("read: {e}"),
        }
    }
    String::from_utf8(out).expect("utf-8 response")
}

fn get(server: &mut Server, addr: SocketAddr, path: &str) -> String {
    request(
        server,
        addr,
        &format!("GET {path} HTTP/1.1\r\nHost: test\r\nX-Token: abc\r\n\r\n"),
        Duration::from_secs(5),
    )
}

fn status(resp: &str) -> &str {
    resp.lines().next().unwrap_or("")
}

fn body(resp: &str) -> &str {
    resp.split_once("\r\n\r\n").map_or("", |(_, b)| b)
}

fn start(tag: &str) -> (Server, PathBuf, u16) {
    let tmp = temp_dir(tag);
    let resources = tmp.join("resources");
    write_resource(&resources, "shop", SHOP);
    write_resource(&resources, "quiet", "print('no handler here')\n");
    let port = free_port();
    let cfg = ServerConfig {
        bind: format!("127.0.0.1:{port}"),
        asset_http_bind: Some("127.0.0.1:0".to_owned()),
        resources_dir: resources,
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        characters_path: Some(tmp.join("characters.json")),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind");
    for name in ["shop", "quiet"] {
        let (out, _) = server.execute_command(ServerCommand::Start(name.to_owned()));
        assert!(out.contains("Started"), "{out}");
    }
    (server, tmp, port)
}

#[test]
fn a_resource_answers_http_under_its_name_on_both_ports() {
    let (mut server, tmp, port) = start("ports");
    let game: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let asset = server.asset_http_addr().expect("asset port");
    for addr in [game, asset] {
        let resp = get(&mut server, addr, "/shop/ping");
        assert_eq!(status(&resp), "HTTP/1.1 201 Created", "{resp}");
        assert!(
            resp.contains("Content-Type: application/json\r\n"),
            "{resp}"
        );
        assert!(resp.contains("X-Shop: yes\r\n"), "{resp}");
        assert_eq!(
            body(&resp),
            r#"{"method":"GET","path":"/ping","from":"127.0.0.1"}"#
        );

        let resp = get(&mut server, addr, "/shop/query?a=1&b=2");
        assert_eq!(body(&resp), "/query?a=1&b=2|abc", "{resp}");
    }
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn bodies_late_answers_and_failures() {
    let (mut server, tmp, port) = start("cases");
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();

    let resp = request(
        &mut server,
        addr,
        "POST /shop/echo HTTP/1.1\r\nHost: t\r\nContent-Length: 11\r\n\r\nhello world",
        Duration::from_secs(5),
    );
    assert_eq!(status(&resp), "HTTP/1.1 200 OK", "{resp}");
    assert!(
        resp.contains("Content-Type: text/plain; charset=utf-8\r\n"),
        "{resp}"
    );
    assert_eq!(body(&resp), "got:hello world");

    // Answered from a timer, after the handler returned.
    let resp = get(&mut server, addr, "/shop/later");
    assert_eq!(body(&resp), "late answer", "{resp}");

    // A handler error is a 500, never a hung connection.
    let resp = get(&mut server, addr, "/shop/boom");
    assert_eq!(
        status(&resp),
        "HTTP/1.1 500 Internal Server Error",
        "{resp}"
    );

    // The first answer wins; a second one is refused.
    let resp = get(&mut server, addr, "/shop/twice");
    assert_eq!(body(&resp), "one", "{resp}");

    // A running resource without a handler, and a name that is no resource.
    let resp = get(&mut server, addr, "/quiet/x");
    assert_eq!(status(&resp), "HTTP/1.1 404 Not Found", "{resp}");
    let resp = get(&mut server, addr, "/nobody/x");
    assert!(status(&resp).starts_with("HTTP/1.1 404"), "{resp}");

    // Too large a body is refused before any script sees it.
    let resp = request(
        &mut server,
        addr,
        "POST /shop/echo HTTP/1.1\r\nHost: t\r\nContent-Length: 70000\r\n\r\n",
        Duration::from_secs(5),
    );
    assert_eq!(status(&resp), "HTTP/1.1 413 Payload Too Large", "{resp}");

    // Never answered: 504 after the deadline instead of a dropped connection.
    let resp = request(
        &mut server,
        addr,
        "GET /shop/never HTTP/1.1\r\nHost: t\r\n\r\n",
        Duration::from_secs(15),
    );
    assert_eq!(status(&resp), "HTTP/1.1 504 Gateway Timeout", "{resp}");

    // After the resource stops, its paths are not answered by it any more.
    let (out, _) = server.execute_command(ServerCommand::Stop("shop".to_owned()));
    assert!(out.contains("Stopped"), "{out}");
    let resp = get(&mut server, addr, "/shop/ping");
    assert!(status(&resp).starts_with("HTTP/1.1 404"), "{resp}");
    let _ = fs::remove_dir_all(&tmp);
}
#[test]
fn a_node_resource_answers_http_too() {
    let tmp = temp_dir("node");
    let resources = tmp.join("resources");
    let dir = resources.join("nodeshop");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"nodeshop\"\nversion = \"1.0.0\"\napi_version = 2\nruntime = \"node\"\n\n[scripts]\nserver = [\"server.js\"]\n",
    )
    .unwrap();
    fs::write(
        dir.join("server.js"),
        r#"
SetHttpHandler((req, res) => {
    if (req.path === '/echo') {
        req.setDataHandler((body) => {
            res.writeHead(202, { 'X-Node': 'yes' });
            res.send('node:' + body);
        });
        return;
    }
    setTimeout(() => res.send('node ' + req.method + ' ' + req.path), 20);
});
"#,
    )
    .unwrap();
    let port = free_port();
    let cfg = ServerConfig {
        bind: format!("127.0.0.1:{port}"),
        asset_http_bind: Some("127.0.0.1:0".to_owned()),
        resources_dir: resources,
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        characters_path: Some(tmp.join("characters.json")),
        allow_node_resources: vec!["nodeshop".to_owned()],
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind");
    let (out, _) = server.execute_command(ServerCommand::Start("nodeshop".to_owned()));
    if out.contains("node") && !out.contains("Started") {
        // No Node.js on this machine: nothing to check.
        eprintln!("skipped: {out}");
        let _ = fs::remove_dir_all(&tmp);
        return;
    }
    assert!(out.contains("Started"), "{out}");
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let resp = get(&mut server, addr, "/nodeshop/hello");
    assert_eq!(body(&resp), "node GET /hello", "{resp}");
    let resp = request(
        &mut server,
        addr,
        "POST /nodeshop/echo HTTP/1.1\r\nHost: t\r\nContent-Length: 2\r\n\r\nhi",
        Duration::from_secs(5),
    );
    assert_eq!(status(&resp), "HTTP/1.1 202 Accepted", "{resp}");
    assert!(resp.contains("X-Node: yes\r\n"), "{resp}");
    assert_eq!(body(&resp), "node:hi");
    let _ = fs::remove_dir_all(&tmp);
}
