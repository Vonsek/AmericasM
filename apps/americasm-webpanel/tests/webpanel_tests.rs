use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use americasm_webpanel::http::{STRICT_CSP_HEADER, raw_http_request};
use americasm_webpanel::{APP_JS, INDEX_HTML, WebPanelConfig, WebPanelServer};

struct PanelHarness {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl PanelHarness {
    fn start(mut cfg: WebPanelConfig) -> Self {
        cfg.bind = "127.0.0.1:0".to_owned();
        let mut server = WebPanelServer::bind(cfg).expect("bind webpanel");
        let addr = server.local_addr();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                server.poll(Instant::now());
                thread::sleep(Duration::from_millis(2));
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for PanelHarness {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct MockUpstream {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockUpstream {
    fn start<F>(mut handler: F) -> Self
    where
        F: FnMut(&str, &str, &str, &str) -> (u16, String) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock upstream");
        listener.set_nonblocking(true).expect("nonblocking mock");
        let addr = listener.local_addr().expect("mock addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 2048];
                        let mut hdr_end = None;
                        let mut content_len = 0usize;
                        loop {
                            match stream.read(&mut tmp) {
                                Ok(0) => break,
                                Ok(n) => {
                                    buf.extend_from_slice(&tmp[..n]);
                                    if hdr_end.is_none()
                                        && let Some(pos) =
                                            buf.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        hdr_end = Some(pos + 4);
                                        let h = String::from_utf8_lossy(&buf[..pos]);
                                        for line in h.lines().skip(1) {
                                            if let Some((k, v)) = line.split_once(':')
                                                && k.trim().eq_ignore_ascii_case("content-length")
                                            {
                                                content_len = v.trim().parse().unwrap_or(0);
                                            }
                                        }
                                    }
                                    if let Some(end) = hdr_end
                                        && buf.len() >= end + content_len
                                    {
                                        break;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        if let Some(end) = hdr_end {
                            let headers = String::from_utf8_lossy(&buf[..end - 4]).into_owned();
                            let body = String::from_utf8_lossy(&buf[end..]).into_owned();
                            let first = headers.lines().next().unwrap_or("");
                            let mut p = first.split_whitespace();
                            let method = p.next().unwrap_or("");
                            let path = p.next().unwrap_or("");
                            let (status, resp_body) = handler(method, path, &headers, &body);
                            let resp = format!(
                                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                                resp_body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockUpstream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn unauthorized_api_requests_return_401() {
    let cfg = WebPanelConfig::new("http://127.0.0.1:1", "super-secret-token");
    let panel = PanelHarness::start(cfg);

    for (method, path, body) in [
        ("GET", "/api/session", None),
        ("GET", "/api/status", None),
        ("GET", "/api/players", None),
        ("GET", "/api/resources", None),
        ("GET", "/api/audit", None),
        ("GET", "/api/bans", None),
        ("GET", "/api/whitelist", None),
        ("GET", "/api/switches", None),
        ("GET", "/api/world", None),
        ("GET", "/api/masterlist", None),
        (
            "POST",
            "/api/kick",
            Some(r#"{"player_id":1,"reason":"test"}"#),
        ),
        (
            "POST",
            "/api/ban",
            Some(r#"{"player_id":1,"reason":"test"}"#),
        ),
        (
            "POST",
            "/api/unban",
            Some(r#"{"target":"cta:0123456789abcdef0123456789abcdef"}"#),
        ),
        ("POST", "/api/console", Some(r#"{"command":"status"}"#)),
        ("POST", "/api/switches", Some(r#"{"disable_wanted":true}"#)),
        ("POST", "/api/whitelist", Some(r#"{"whitelist_only":true}"#)),
        ("POST", "/api/world", Some(r#"{"traffic_density":0}"#)),
        ("POST", "/api/preset", Some(r#"{"preset":"blank_sandbox"}"#)),
        (
            "POST",
            "/api/resource/restart",
            Some(r#"{"resource":"americasm-chat"}"#),
        ),
        (
            "POST",
            "/api/resource/start",
            Some(r#"{"resource":"americasm-chat"}"#),
        ),
        (
            "POST",
            "/api/resource/stop",
            Some(r#"{"resource":"americasm-chat"}"#),
        ),
        ("POST", "/api/announce", Some(r#"{"message":"hi"}"#)),
    ] {
        // Missing auth -> 401
        let (status, _, _) =
            raw_http_request(panel.addr, method, path, &[], body).expect("request");
        assert_eq!(status, 401, "{method} {path} without auth must return 401");
    }

    // Wrong bearer token & forged session cookie -> 401 (within 5-attempt burst before 429)
    let (status_bad, _, _) = raw_http_request(
        panel.addr,
        "GET",
        "/api/status",
        &[("Authorization", "Bearer wrong-token")],
        None,
    )
    .expect("request");
    assert_eq!(status_bad, 401);

    let (status_cookie, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/kick",
        &[("Cookie", "cta_session=deadbeef")],
        Some(r#"{"player_id":1,"reason":"test"}"#),
    )
    .expect("request");
    assert_eq!(status_cookie, 401);
}

#[test]
fn dns_rebinding_host_and_cross_origin_requests_rejected_403() {
    let cfg = WebPanelConfig::new("http://127.0.0.1:1", "rebind-secret-42");
    let panel = PanelHarness::start(cfg);
    let port = panel.addr.port();

    // 1. Disallowed Host headers (DNS rebinding) -> 403 Forbidden
    for bad_host in [
        format!("evil.attacker.tld:{port}"),
        "127.0.0.1:9999".to_owned(),
        "localhost:1".to_owned(),
    ] {
        let (st, _, _) =
            raw_http_request(panel.addr, "GET", "/health", &[("Host", &bad_host)], None)
                .expect("bad host request");
        assert_eq!(st, 403, "Host '{bad_host}' must be rejected with 403");
    }

    // Missing Host header -> 403 Forbidden
    let mut raw_stream = TcpStream::connect(panel.addr).expect("connect raw");
    raw_stream
        .write_all(b"GET /health HTTP/1.1\r\nConnection: close\r\n\r\n")
        .expect("write missing host");
    let mut raw_resp = String::new();
    raw_stream.read_to_string(&mut raw_resp).expect("read resp");
    assert!(
        raw_resp.starts_with("HTTP/1.1 403 "),
        "missing Host must return 403, got: {raw_resp}"
    );

    // Duplicate Host headers -> 403 Forbidden
    let (st_dup, _, _) = raw_http_request(
        panel.addr,
        "GET",
        "/health",
        &[("Host", &format!("127.0.0.1:{port}")), ("Host", "evil.com")],
        None,
    )
    .expect("dup host");
    assert_eq!(st_dup, 403);

    // Allowed localhost:<port> -> 200 OK
    let (st_ok, _, _) = raw_http_request(
        panel.addr,
        "GET",
        "/health",
        &[("Host", &format!("localhost:{port}"))],
        None,
    )
    .expect("localhost host");
    assert_eq!(st_ok, 200);

    // 2. Cross-origin / CSRF POST requests -> 403 Forbidden
    let (st_origin, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/login",
        &[("Origin", "https://evil.attacker.tld")],
        Some(r#"{"token":"rebind-secret-42"}"#),
    )
    .expect("cross-origin");
    assert_eq!(st_origin, 403);

    let (st_null_origin, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/login",
        &[("Origin", "null")],
        Some(r#"{"token":"rebind-secret-42"}"#),
    )
    .expect("null origin");
    assert_eq!(st_null_origin, 403);

    let (st_fetch_site, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/kick",
        &[
            ("Authorization", "Bearer rebind-secret-42"),
            ("Sec-Fetch-Site", "cross-site"),
        ],
        Some(r#"{"player_id":1,"reason":"csrf"}"#),
    )
    .expect("cross-site fetch");
    assert_eq!(st_fetch_site, 403);

    // Same-origin POST with matching Origin & Sec-Fetch-Site -> 200 OK
    let (st_same, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/login",
        &[
            ("Origin", &format!("http://127.0.0.1:{port}")),
            ("Sec-Fetch-Site", "same-origin"),
        ],
        Some(r#"{"token":"rebind-secret-42"}"#),
    )
    .expect("same-origin login");
    assert_eq!(st_same, 200);
}

#[test]
fn bearer_brute_force_on_api_endpoints_is_throttled_with_429() {
    let cfg = WebPanelConfig::new("http://127.0.0.1:1", "real-secret-token");
    let panel = PanelHarness::start(cfg);

    // 5 failed Bearer token guesses -> 401 Unauthorized (burst = 5)
    for i in 1..=5 {
        let guess = format!("Bearer wrong-guess-{i}");
        let (st, _, _) = raw_http_request(
            panel.addr,
            "GET",
            "/api/status",
            &[("Authorization", &guess)],
            None,
        )
        .expect("bearer guess");
        assert_eq!(st, 401, "attempt {i} should return 401");
    }

    // 6th failed Bearer guess -> immediately 429 Too Many Requests!
    let (st_6th, _, _) = raw_http_request(
        panel.addr,
        "GET",
        "/api/status",
        &[("Authorization", "Bearer wrong-guess-6")],
        None,
    )
    .expect("6th guess");
    assert_eq!(
        st_6th, 429,
        "6th Bearer brute-force attempt must be throttled with 429"
    );

    // Shared failure bucket also blocks /api/login from the same IP with 429!
    let (st_login, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/login",
        &[],
        Some(r#"{"token":"real-secret-token"}"#),
    )
    .expect("login after bearer lockout");
    assert_eq!(st_login, 429);
}

#[test]
fn csp_security_headers_and_zero_xss_sinks() {
    let cfg = WebPanelConfig::new("http://127.0.0.1:1", "token-csp-test");
    let panel = PanelHarness::start(cfg);

    for (path, expected_ct) in [
        ("/", "text/html"),
        ("/app.js", "application/javascript"),
        ("/style.css", "text/css"),
    ] {
        let (status, headers, body) =
            raw_http_request(panel.addr, "GET", path, &[], None).expect("static asset");
        assert_eq!(status, 200, "GET {path} should return 200");
        assert!(
            headers.contains(expected_ct),
            "missing Content-Type for {path}"
        );
        assert!(
            headers.contains(&format!("Content-Security-Policy: {STRICT_CSP_HEADER}")),
            "missing strict CSP header on {path}: {headers}"
        );
        assert!(headers.contains("default-src 'self'"));
        assert!(
            !headers.contains("unsafe-inline"),
            "CSP must not allow unsafe-inline"
        );
        assert!(headers.contains("X-Content-Type-Options: nosniff"));
        assert!(headers.contains("X-Frame-Options: DENY"));
        assert!(!body.is_empty());
    }

    {
        let mut stream = std::net::TcpStream::connect(panel.addr).expect("connect login art");
        stream
            .write_all(
                format!(
                    "GET /assets/causeway.webp HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
                    panel.addr
                )
                .as_bytes(),
            )
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).unwrap();
        let split = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let headers = std::str::from_utf8(&response[..split]).unwrap();
        assert!(headers.starts_with("HTTP/1.1 200 OK"));
        assert!(headers.contains("Content-Type: image/webp"));
        assert!(headers.contains(&format!("Content-Security-Policy: {STRICT_CSP_HEADER}")));
        let image = &response[split + 4..];
        assert!(image.starts_with(b"RIFF") && &image[8..12] == b"WEBP");
    }

    // Verify self-hosted Outfit WOFF2 font subsets return 200 + font/woff2 + wOF2 magic + strict CSP.
    for font_path in [
        "/assets/outfit-latin.woff2",
        "/assets/outfit-latin-ext.woff2",
    ] {
        use std::io::{Read, Write};
        use std::net::TcpStream;
        let mut s = TcpStream::connect(panel.addr).expect("connect font asset");
        s.write_all(
            format!(
                "GET {font_path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
                panel.addr
            )
            .as_bytes(),
        )
        .unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let sep = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("valid HTTP font response");
        let h = std::str::from_utf8(&raw[..sep]).expect("utf8 headers");
        let bytes = &raw[sep + 4..];
        assert!(h.starts_with("HTTP/1.1 200 OK"), "{font_path} headers: {h}");
        assert!(
            h.contains("Content-Type: font/woff2"),
            "{font_path} ct: {h}"
        );
        assert!(h.contains(&format!("Content-Security-Policy: {STRICT_CSP_HEADER}")));
        assert!(h.contains("X-Content-Type-Options: nosniff"));
        assert!(h.contains("Cache-Control: public, max-age=31536000, immutable"));
        assert!(
            bytes.starts_with(b"wOF2") && bytes.len() > 1024,
            "{font_path} must return valid WOFF2 bytes"
        );
    }

    // Verify ZERO unsafe DOM/XSS sinks in embedded SPA sources.
    for forbidden in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
        "eval(",
        "new Function",
        "onclick=",
        "onerror=",
        "onload=",
    ] {
        assert!(
            !APP_JS.contains(forbidden),
            "app.js must never contain unsafe sink '{forbidden}'"
        );
        assert!(
            !INDEX_HTML.contains(forbidden),
            "index.html must never contain unsafe sink '{forbidden}'"
        );
    }
}

#[test]
fn login_cookie_and_logout_lifecycle() {
    let cfg = WebPanelConfig::new("http://127.0.0.1:1", "login-secret-99");
    let panel = PanelHarness::start(cfg);

    // Bad login -> 401
    let (status, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/login",
        &[],
        Some(r#"{"token":"wrong"}"#),
    )
    .expect("bad login");
    assert_eq!(status, 401);

    // Good login -> 200 + HttpOnly SameSite=Strict cookie
    let (status, headers, body) = raw_http_request(
        panel.addr,
        "POST",
        "/api/login",
        &[],
        Some(r#"{"token":"login-secret-99"}"#),
    )
    .expect("good login");
    assert_eq!(status, 200);
    assert!(body.contains(r#""authenticated":true"#));
    let set_cookie = headers
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("set-cookie:"))
        .expect("Set-Cookie header present");
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Strict"));
    let cookie_pair = set_cookie
        .split_once(':')
        .unwrap()
        .1
        .trim()
        .split(';')
        .next()
        .unwrap()
        .trim();

    // Session cookie grants access to /api/session
    let (status, _, sess_body) = raw_http_request(
        panel.addr,
        "GET",
        "/api/session",
        &[("Cookie", cookie_pair)],
        None,
    )
    .expect("authed session");
    assert_eq!(status, 200);
    assert!(sess_body.contains("LMP2 ChaCha20-Poly1305 AEAD"));

    // Logout revokes the session immediately
    let (status, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/logout",
        &[("Cookie", cookie_pair)],
        None,
    )
    .expect("logout");
    assert_eq!(status, 200);

    let (status_after, _, _) = raw_http_request(
        panel.addr,
        "GET",
        "/api/session",
        &[("Cookie", cookie_pair)],
        None,
    )
    .expect("revoked session");
    assert_eq!(status_after, 401);
}

#[test]
fn slowloris_connection_does_not_block_legitimate_clients() {
    let mut cfg = WebPanelConfig::new("http://127.0.0.1:1", "slowloris-token");
    cfg.bind = "127.0.0.1:0".to_owned();
    cfg.conn_deadline = Duration::from_millis(120);
    let mut server = WebPanelServer::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    // Open a Slowloris socket sending only incomplete headers and holding open.
    let mut slow = TcpStream::connect(addr).expect("connect slow");
    slow.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n")
        .expect("write partial");
    slow.flush().expect("flush partial");

    let start = Instant::now();
    for _ in 0..10 {
        server.poll(start);
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        server.pending_count(),
        1,
        "slowloris socket tracked non-blocking"
    );

    // Legitimate client arrives on a background thread while slowloris is still open.
    let client_handle = thread::spawn(move || raw_http_request(addr, "GET", "/health", &[], None));
    for _ in 0..40 {
        server.poll(start + Duration::from_millis(10));
        thread::sleep(Duration::from_millis(2));
    }
    let (status, _, body) = client_handle
        .join()
        .expect("client thread")
        .expect("legit response");
    assert_eq!(status, 200);
    assert!(body.contains("americasm-webpanel"));

    // Advance past deadline -> slowloris socket is evicted cleanly.
    server.poll(start + Duration::from_millis(200));
    assert_eq!(
        server.pending_count(),
        0,
        "slowloris socket must be evicted after deadline"
    );
    drop(slow);
}

#[test]
fn live_mock_admin_rest_and_masterlist_proxy_end_to_end() {
    let expected_api_token = "upstream-bearer-secret";
    let mock_admin = MockUpstream::start(move |method, path, headers, body| {
        let auth_ok = headers.lines().any(|l| {
            l.eq_ignore_ascii_case(&format!("Authorization: Bearer {expected_api_token}"))
        });
        if !auth_ok {
            return (401, r#"{"error":"unauthorized"}"#.to_owned());
        }
        match (method, path) {
            ("GET", "/v1/status") => (
                200,
                r#"{"name":"Harbor City RP","profile":"high","players":2,"bots":1,"max_players":64,"tick_rate_hz":30,"server_tick":900,"uptime_secs":360,"active_bans":0,"running_resources":7}"#.to_owned(),
            ),
            ("GET", "/v1/players") => (
                200,
                r#"[{"id":1,"nickname":"Alex","identity_id":"cta:0123456789abcdef0123456789abcdef","rtt_ms":18,"pos":[-5361.0,3481.0,66.8],"ped_model":"0x0d7114c9"}]"#.to_owned(),
            ),
            ("GET", "/v1/resources") => (
                200,
                r#"{"running":["americasm-spawnmanager","americasm-chat","americasm-admin","americasm-shops","americasm-vehicles"],"discovered":["americasm-spawnmanager","americasm-chat","americasm-admin","americasm-shops","americasm-vehicles","americasm-core-ui","americasm-freeroam-template"]}"#.to_owned(),
            ),
            ("POST", "/v1/kick") if body.contains("\"player_id\":1") => (
                200,
                r#"{"ok":true,"kicked":1}"#.to_owned(),
            ),
            ("POST", "/v1/ban") if body.contains("\"player_id\":1") => (
                200,
                r#"{"ok":true,"banned":1}"#.to_owned(),
            ),
            ("POST", "/v1/resource/restart") if body.contains("americasm-chat") => (
                200,
                r#"{"ok":true,"resource":"americasm-chat","modified":1}"#.to_owned(),
            ),
            ("POST", "/v1/resource/start") if body.contains("americasm-shops") => (
                200,
                r#"{"ok":true,"resource":"americasm-shops"}"#.to_owned(),
            ),
            ("POST", "/v1/resource/stop") if body.contains("americasm-shops") => (
                200,
                r#"{"ok":true,"resource":"americasm-shops"}"#.to_owned(),
            ),
            ("GET", "/v1/bans") => (
                200,
                r#"[{"identity_id":"cta:deadbeefdeadbeefdeadbeefdeadbeef","ip":"127.0.0.1","reason":"Griefing","created_unix_secs":1700000000,"expires_unix_secs":null}]"#.to_owned(),
            ),
            ("POST", "/v1/unban") if body.contains("cta:deadbeefdeadbeefdeadbeefdeadbeef") => (
                200,
                r#"{"ok":true,"removed":1}"#.to_owned(),
            ),
            ("POST", "/v1/console") if body.contains("\"command\":\"status\"") => (
                200,
                r#"{"ok":true,"output":"Harbor City RP | 2/64 players | 30 Hz"}"#.to_owned(),
            ),
            ("POST", "/v1/console") if body.contains("\"command\":\"bot stress 16 crowd\"") => (
                200,
                r#"{"ok":true,"output":"Spawned 16/16 crowd bot(s) (total=18/64)."}"#.to_owned(),
            ),
            ("POST", "/v1/console") if body.contains("\"command\":\"bot clear\"") => (
                200,
                r#"{"ok":true,"output":"Cleared 16 bot(s)."}"#.to_owned(),
            ),
            ("GET", "/v1/whitelist") => (
                200,
                r#"{"whitelist_only":true,"whitelist_ids":["cta:0123456789abcdef0123456789abcdef"]}"#.to_owned(),
            ),
            ("POST", "/v1/whitelist") => (
                200,
                format!(r#"{{"ok":true,"updated":{body}}}"#),
            ),
            ("GET", "/v1/switches") => (
                200,
                r#"{"disable_wanted":false,"server_controls_time_weather":true,"server_controls_population":false,"disable_sp_economy":true,"server_controls_respawn":true,"disable_sp_criminal_profile":true,"disable_sp_story_hud":true}"#.to_owned(),
            ),
            ("POST", "/v1/switches")
                if body.contains("\"disable_wanted\":true")
                    || body.contains("\"disable_sp_criminal_profile\":false")
                    || body.contains("\"disable_sp_story_hud\":false") =>
            {
                (
                    200,
                    format!(r#"{{"ok":true,"updated":{body}}}"#),
                )
            }
            _ => (404, r#"{"error":"not found"}"#.to_owned()),
        }
    });

    let mock_masterlist = MockUpstream::start(|method, path, _, _| match (method, path) {
        ("GET", "/health") => (200, r#"{"status":"ok","servers":4}"#.to_owned()),
        _ => (404, r#"{"error":"not_found"}"#.to_owned()),
    });

    let tmp_audit = std::env::temp_dir().join(format!(
        "americasm_webpanel_audit_test_{}.jsonl",
        std::process::id()
    ));
    std::fs::write(
        &tmp_audit,
        r##"{"unix_secs":1700000100,"actor":"admin_http","action":"kick","target":"#9","detail":"test audit line"}
"##,
    )
    .expect("write temp audit");

    let mut cfg = WebPanelConfig::new(format!("http://{}", mock_admin.addr), expected_api_token);
    cfg.panel_token = "panel-bearer-secret".to_owned();
    cfg.masterlist_url = Some(format!("http://{}", mock_masterlist.addr));
    cfg.audit_log_path = Some(tmp_audit.clone());
    let panel = PanelHarness::start(cfg);
    let auth = [("Authorization", "Bearer panel-bearer-secret")];

    // 1. Live Status proxy
    let (st, _, body) = raw_http_request(panel.addr, "GET", "/api/status", &auth, None).unwrap();
    assert_eq!(st, 200);
    assert!(body.contains("Harbor City RP"));
    assert!(body.contains("high"));

    // 2. Live Players proxy
    let (st, _, body) = raw_http_request(panel.addr, "GET", "/api/players", &auth, None).unwrap();
    assert_eq!(st, 200);
    assert!(body.contains("Alex"));
    assert!(body.contains("cta:0123456789abcdef"));

    // 3. Live Resources proxy
    let (st, _, body) = raw_http_request(panel.addr, "GET", "/api/resources", &auth, None).unwrap();
    assert_eq!(st, 200);
    assert!(body.contains("americasm-spawnmanager"));

    // 4. Kick & Ban proxy
    let (st, _, body) = raw_http_request(
        panel.addr,
        "POST",
        "/api/kick",
        &auth,
        Some(r#"{"player_id":1,"reason":"AFK"}"#),
    )
    .unwrap();
    assert_eq!(st, 200);
    assert!(body.contains(r#""kicked":1"#));

    let (st, _, body) = raw_http_request(
        panel.addr,
        "POST",
        "/api/ban",
        &auth,
        Some(r#"{"player_id":1,"reason":"Cheating"}"#),
    )
    .unwrap();
    assert_eq!(st, 200);
    assert!(body.contains(r#""banned":1"#));

    // 5. Resource restart proxy + traversal rejection
    let (st_bad, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/resource/restart",
        &auth,
        Some(r#"{"resource":"../evil"}"#),
    )
    .unwrap();
    assert_eq!(st_bad, 400);

    let (st, _, body) = raw_http_request(
        panel.addr,
        "POST",
        "/api/resource/restart",
        &auth,
        Some(r#"{"resource":"americasm-chat"}"#),
    )
    .unwrap();
    assert_eq!(st, 200);
    assert!(body.contains(r#""modified":1"#));

    let (st, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/resource/start",
        &auth,
        Some(r#"{"resource":"americasm-shops"}"#),
    )
    .unwrap();
    assert_eq!(st, 200);

    let (st, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/resource/stop",
        &auth,
        Some(r#"{"resource":"americasm-shops"}"#),
    )
    .unwrap();
    assert_eq!(st, 200);

    // 6. Announce & Audit viewer
    let (st, _, body) = raw_http_request(
        panel.addr,
        "POST",
        "/api/announce",
        &auth,
        Some(r#"{"message":"Welcome to Harbor City!"}"#),
    )
    .unwrap();
    assert_eq!(st, 200);
    assert!(body.contains("Welcome to Harbor City!"));

    let (st, _, audit_body) =
        raw_http_request(panel.addr, "GET", "/api/audit", &auth, None).unwrap();
    assert_eq!(st, 200);
    assert!(audit_body.contains("test audit line"));
    assert!(audit_body.contains("Welcome to Harbor City!"));
    assert!(audit_body.contains("restart_resource"));

    // 7. Bans Manager, Live Console & World Policy (SpDisableSwitches) proxy
    let (st, _, bans_body) = raw_http_request(panel.addr, "GET", "/api/bans", &auth, None).unwrap();
    assert_eq!(st, 200);
    assert!(bans_body.contains("cta:deadbeefdeadbeefdeadbeefdeadbeef"));
    assert!(bans_body.contains("Griefing"));

    let (st_bad_unban, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/unban",
        &auth,
        Some(r#"{"target":""}"#),
    )
    .unwrap();
    assert_eq!(st_bad_unban, 400);

    let (st, _, unban_body) = raw_http_request(
        panel.addr,
        "POST",
        "/api/unban",
        &auth,
        Some(r#"{"target":"cta:deadbeefdeadbeefdeadbeefdeadbeef"}"#),
    )
    .unwrap();
    assert_eq!(st, 200);
    assert!(unban_body.contains(r#""removed":1"#));

    let (st_bad_cmd, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/console",
        &auth,
        Some(r#"{"command":"status\nquit"}"#),
    )
    .unwrap();
    assert_eq!(st_bad_cmd, 400);

    let (st, _, console_body) = raw_http_request(
        panel.addr,
        "POST",
        "/api/console",
        &auth,
        Some(r#"{"command":"status"}"#),
    )
    .unwrap();
    assert_eq!(st, 200);
    assert!(console_body.contains("Harbor City RP | 2/64 players"));

    // 1-click Free-Roam Bot Controls console actions
    let (st, _, bot_spawn_body) = raw_http_request(
        panel.addr,
        "POST",
        "/api/console",
        &auth,
        Some(r#"{"command":"bot stress 16 crowd"}"#),
    )
    .unwrap();
    assert_eq!(st, 200);
    assert!(bot_spawn_body.contains("Spawned 16/16 crowd bot(s)"));

    let (st, _, bot_clear_body) = raw_http_request(
        panel.addr,
        "POST",
        "/api/console",
        &auth,
        Some(r#"{"command":"bot clear"}"#),
    )
    .unwrap();
    assert_eq!(st, 200);
    assert!(bot_clear_body.contains("Cleared 16 bot(s)"));

    let (st, _, sw_get_body) =
        raw_http_request(panel.addr, "GET", "/api/switches", &auth, None).unwrap();
    assert_eq!(st, 200);
    assert!(sw_get_body.contains(r#""disable_wanted":false"#));
    assert!(sw_get_body.contains(r#""disable_sp_economy":true"#));
    assert!(sw_get_body.contains(r#""disable_sp_criminal_profile":true"#));
    assert!(sw_get_body.contains(r#""disable_sp_story_hud":true"#));

    let (st_bad_sw, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/switches",
        &auth,
        Some(r#"{"unknown_flag":true}"#),
    )
    .unwrap();
    assert_eq!(st_bad_sw, 400);

    let (st, _, sw_post_body) = raw_http_request(
        panel.addr,
        "POST",
        "/api/switches",
        &auth,
        Some(r#"{"disable_wanted":true,"disable_sp_criminal_profile":false,"disable_sp_story_hud":false}"#),
    )
    .unwrap();
    assert_eq!(st, 200);
    assert!(sw_post_body.contains(r#""disable_wanted":true"#));
    assert!(sw_post_body.contains(r#""disable_sp_criminal_profile":false"#));
    assert!(sw_post_body.contains(r#""disable_sp_story_hud":false"#));

    // 7b. Whitelist Public/Whitelisted mode + cta: ID allowlist proxy
    let (st, _, wl_body) =
        raw_http_request(panel.addr, "GET", "/api/whitelist", &auth, None).unwrap();
    assert_eq!(st, 200);
    assert!(wl_body.contains(r#""whitelist_only":true"#));
    assert!(wl_body.contains("cta:0123456789abcdef0123456789abcdef"));

    let (st_bad_wl, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/whitelist",
        &auth,
        Some(r#"{"action":"drop","identity_id":"cta:abc"}"#),
    )
    .unwrap();
    assert_eq!(st_bad_wl, 400);

    let (st_wl_mode, _, wl_mode_body) = raw_http_request(
        panel.addr,
        "POST",
        "/api/whitelist",
        &auth,
        Some(r#"{"whitelist_only":false}"#),
    )
    .unwrap();
    assert_eq!(st_wl_mode, 200);
    assert!(wl_mode_body.contains(r#""whitelist_only":false"#));

    let (st_wl_add, _, wl_add_body) = raw_http_request(
        panel.addr,
        "POST",
        "/api/whitelist",
        &auth,
        Some(r#"{"action":"add","identity_id":"cta:abcdef0123456789abcdef0123456789"}"#),
    )
    .unwrap();
    assert_eq!(st_wl_add, 200);
    assert!(wl_add_body.contains("cta:abcdef0123456789abcdef0123456789"));

    // Verify audit receipts captured unban, console, switches, and whitelist actions.
    let (st, _, audit_after) =
        raw_http_request(panel.addr, "GET", "/api/audit", &auth, None).unwrap();
    assert_eq!(st, 200);
    assert!(audit_after.contains(r#""action":"unban""#));
    assert!(audit_after.contains(r#""action":"console""#));
    assert!(audit_after.contains(r#""action":"switches""#));
    assert!(audit_after.contains(r#""action":"whitelist""#));

    // 8. Masterlist status
    let (st, _, ml_body) =
        raw_http_request(panel.addr, "GET", "/api/masterlist", &auth, None).unwrap();
    assert_eq!(st, 200);
    assert!(ml_body.contains(r#""online":true"#));
    assert!(ml_body.contains(r#""servers":4"#));

    let _ = std::fs::remove_file(&tmp_audit);
}

#[test]
fn next_start_selection_never_sends_live_switches_or_resource_actions() {
    let mock = MockUpstream::start(|method, path, _, body| {
        if (method, path, body) == ("POST", "/v1/setup", r#"{"starter":"rp_starter"}"#) {
            (200, r#"{"restart_required":true}"#.to_owned())
        } else {
            (409, r#"{"error":"preserve custom selection"}"#.to_owned())
        }
    });
    let panel = PanelHarness::start(WebPanelConfig::new(
        format!("http://{}", mock.addr),
        "test-secret",
    ));
    for (body, expected) in [
        (r#"{"starter":"rp_starter"}"#, 200),
        (r#"{"starter":"blank_sandbox"}"#, 409),
        (r#"{"starter":"rp_starter","preset":"freeroam"}"#, 400),
    ] {
        let (status, _, reply) = raw_http_request(
            panel.addr,
            "POST",
            "/api/preset",
            &[("Authorization", "Bearer test-secret")],
            Some(body),
        )
        .unwrap();
        assert_eq!(status, expected, "{reply}");
        if status == 200 {
            assert!(reply.contains("restart_required"));
        }
    }
}

#[test]
fn world_controls_and_blank_sandbox_preset_verification() {
    use std::sync::Mutex;

    let expected_api_token = "preset-api-secret";
    let stopped_log = Arc::new(Mutex::new(Vec::<String>::new()));
    let started_log = Arc::new(Mutex::new(Vec::<String>::new()));
    let switches_log = Arc::new(Mutex::new(Vec::<String>::new()));
    let console_log = Arc::new(Mutex::new(Vec::<String>::new()));

    let stopped_c = stopped_log.clone();
    let started_c = started_log.clone();
    let switches_c = switches_log.clone();
    let console_c = console_log.clone();

    let mock_admin = MockUpstream::start(move |method, path, headers, body| {
        let auth_ok = headers.lines().any(|l| {
            l.eq_ignore_ascii_case(&format!("Authorization: Bearer {expected_api_token}"))
        });
        if !auth_ok {
            return (401, r#"{"error":"unauthorized"}"#.to_owned());
        }
        match (method, path) {
            ("POST", "/v1/switches") => {
                switches_c.lock().unwrap().push(body.to_owned());
                (200, format!(r#"{{"ok":true,"updated":{body}}}"#))
            }
            ("POST", "/v1/resource/start") => {
                started_c.lock().unwrap().push(body.to_owned());
                (200, r#"{"ok":true}"#.to_owned())
            }
            ("POST", "/v1/resource/stop") => {
                stopped_c.lock().unwrap().push(body.to_owned());
                (200, r#"{"ok":true}"#.to_owned())
            }
            ("POST", "/v1/console") => {
                console_c.lock().unwrap().push(body.to_owned());
                (200, r#"{"ok":true,"output":"applied"}"#.to_owned())
            }
            _ => (404, r#"{"error":"not found"}"#.to_owned()),
        }
    });

    let cfg = WebPanelConfig::new(format!("http://{}", mock_admin.addr), expected_api_token);
    let panel = PanelHarness::start(cfg);
    let auth = [("Authorization", "Bearer preset-api-secret")];

    // 1. Blank Sandbox preset disables all 9 add-ons + zeroes ambient world & freezes clock.
    let (st, _, body) = raw_http_request(
        panel.addr,
        "POST",
        "/api/preset",
        &auth,
        Some(r#"{"preset":"blank_sandbox"}"#),
    )
    .unwrap();
    assert_eq!(st, 200, "blank_sandbox body: {body}");
    assert!(body.contains(r#""preset":"blank_sandbox""#));
    assert!(body.contains(r#""verified":true"#));
    assert!(body.contains(r#""switches_applied":true"#));
    assert!(body.contains(r#""traffic_density":0"#));
    assert!(body.contains(r#""ped_density":0"#));
    assert!(body.contains(r#""clock_frozen":true"#));
    assert!(body.contains(r#""pvp_friendly_fire":false"#));

    let stopped = stopped_log.lock().unwrap();
    assert_eq!(americasm_webpanel::OPTIONAL_ADDON_RESOURCES.len(), 16);
    assert_eq!(
        stopped.len(),
        americasm_webpanel::OPTIONAL_ADDON_RESOURCES.len()
    );
    for &res in americasm_webpanel::OPTIONAL_ADDON_RESOURCES {
        assert!(
            stopped.iter().any(|b| b.contains(res)),
            "blank_sandbox must stop {res}"
        );
    }
    drop(stopped);

    // 2. RP Starter preset re-enables all 16 add-ons and verifies.
    let (st, _, body) = raw_http_request(
        panel.addr,
        "POST",
        "/api/preset",
        &auth,
        Some(r#"{"preset":"rp_starter"}"#),
    )
    .unwrap();
    assert_eq!(st, 200);
    assert!(body.contains(r#""preset":"rp_starter""#));
    assert!(body.contains(r#""verified":true"#));
    assert_eq!(
        started_log.lock().unwrap().len(),
        americasm_webpanel::OPTIONAL_ADDON_RESOURCES.len()
    );

    // 2b. Freeroam preset stops the 7 RP-only add-ons and starts the 9 freeroam add-ons.
    let (st_fr, _, body_fr) = raw_http_request(
        panel.addr,
        "POST",
        "/api/preset",
        &auth,
        Some(r#"{"preset":"freeroam"}"#),
    )
    .unwrap();
    assert_eq!(st_fr, 200);
    assert!(body_fr.contains(r#""preset":"freeroam""#));
    assert!(body_fr.contains(r#""verified":true"#));
    assert!(body_fr.contains("americasm-inventory"));
    assert!(body_fr.contains("americasm-death-respawn"));
    assert!(body_fr.contains("americasm-queue"));

    // 3. Invalid preset returns 400.
    let (st, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/preset",
        &auth,
        Some(r#"{"preset":"nonexistent"}"#),
    )
    .unwrap();
    assert_eq!(st, 400);

    // 4. Granular live world controls (GET & POST /api/world) + invalid weather rejection.
    let (st, _, body) = raw_http_request(
        panel.addr,
        "POST",
        "/api/world",
        &auth,
        Some(r#"{"traffic_density":35,"ped_density":20,"pvp_friendly_fire":false,"clock_frozen":true,"hour":18,"minute":30,"weather":"RAIN"}"#),
    )
    .unwrap();
    assert_eq!(st, 200);
    assert!(body.contains(r#""traffic_density":35"#));
    assert!(body.contains(r#""ped_density":20"#));
    assert!(body.contains(r#""weather":"RAIN""#));
    assert!(body.contains(r#""hour":18"#));
    assert!(body.contains(r#""minute":30"#));

    let (st_get, _, get_body) =
        raw_http_request(panel.addr, "GET", "/api/world", &auth, None).unwrap();
    assert_eq!(st_get, 200);
    assert!(get_body.contains(r#""traffic_density":35"#));
    assert!(get_body.contains(r#""weather":"RAIN""#));

    let (st_bad_w, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/world",
        &auth,
        Some(r#"{"weather":"METEOR_SHOWER"}"#),
    )
    .unwrap();
    assert_eq!(st_bad_w, 400);

    let cmds = console_log.lock().unwrap();
    assert!(cmds.iter().any(|c| c.contains("time 18 30")));
    assert!(cmds.iter().any(|c| c.contains("weather RAIN")));
}

#[test]
fn sec26_sec32_https_rejection_fail_closed_throttle_framing_guards_and_token_file() {
    use americasm_webpanel::auth::AuthManager;
    use americasm_webpanel::http::parse_http_url;
    use std::net::IpAddr;

    // 1. SEC-26: `parse_http_url` explicitly rejects `https://` (no silent plaintext downgrade!)
    //    and properly parses IPv6 `[::1]` literals.
    assert!(parse_http_url("https://127.0.0.1:30123", 30123).is_err());
    assert!(parse_http_url("HTTPS://localhost:30123/v1", 30123).is_err());
    assert!(parse_http_url("http://127.0.0.1:30123\r\nX-Injected: 1", 30123).is_err());
    assert_eq!(
        parse_http_url("http://[::1]", 30123).unwrap(),
        ("[::1]:30123".to_owned(), String::new())
    );
    assert_eq!(
        parse_http_url("http://[::1]:39999/api", 30123).unwrap(),
        ("[::1]:39999".to_owned(), "/api".to_owned())
    );

    // 2. SEC-26: AuthManager NEVER evicts actively throttled IPs when table is full (fails closed!).
    let now = Instant::now();
    let mut auth = AuthManager::with_capacity("tok", 2);
    let ip1: IpAddr = "10.0.0.1".parse().unwrap();
    let ip2: IpAddr = "10.0.0.2".parse().unwrap();
    let ip3: IpAddr = "10.0.0.3".parse().unwrap();
    for ip in [ip1, ip2] {
        for _ in 0..6 {
            let _ = auth.record_auth_failure(ip, now);
        }
        assert!(!auth.can_attempt_auth(ip, now), "{ip} must be throttled");
    }
    // 3rd IP must fail closed (`false`) and MUST NOT evict ip1 or ip2!
    assert!(!auth.can_attempt_auth(ip3, now));
    assert!(!auth.record_auth_failure(ip3, now));
    assert!(!auth.can_attempt_auth(ip1, now));
    assert!(!auth.can_attempt_auth(ip2, now));

    // 3. SEC-26: Transfer-Encoding, duplicate Content-Length/Origin, and wrong Content-Type rejected!
    let cfg = WebPanelConfig::new("http://127.0.0.1:1", "panel-sec26-token");
    let panel = PanelHarness::start(cfg);
    let send_custom = |raw_req: &str| -> u16 {
        let mut s = TcpStream::connect_timeout(&panel.addr, Duration::from_secs(2)).unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        s.write_all(raw_req.as_bytes()).unwrap();
        s.flush().unwrap();
        let mut buf = Vec::new();
        let _ = s.read_to_end(&mut buf);
        let text = String::from_utf8_lossy(&buf);
        text.lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .unwrap_or(0)
    };
    let host = panel.addr.to_string();
    // Transfer-Encoding -> 400
    assert_eq!(
        send_custom(&format!(
            "POST /api/login HTTP/1.1\r\nHost: {host}\r\nTransfer-Encoding: chunked\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n"
        )),
        400
    );
    // Duplicate Content-Length -> 400
    assert_eq!(
        send_custom(&format!(
            "POST /api/login HTTP/1.1\r\nHost: {host}\r\nContent-Length: 2\r\nContent-Length: 2\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{{}}"
        )),
        400
    );
    // Duplicate Origin -> 403
    assert_eq!(
        send_custom(&format!(
            "POST /api/login HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\nOrigin: http://{host}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        )),
        403
    );
    // Non-JSON Content-Type on mutating endpoint -> 415
    assert_eq!(
        send_custom(&format!(
            "POST /api/login HTTP/1.1\r\nHost: {host}\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        )),
        415
    );

    // 4. SEC-32: `read_token_file` reads and trims trailing newlines cleanly.
    let tmp =
        std::env::temp_dir().join(format!("americasm_webpanel_tok_{}.txt", std::process::id()));
    std::fs::write(&tmp, "  my-super-secret-token\r\n").unwrap();
    assert_eq!(
        americasm_webpanel::read_token_file(&tmp).unwrap(),
        "my-super-secret-token"
    );
    let _ = std::fs::remove_file(&tmp);
}

#[test]
fn v2_4_webpanel_proxies_resmon_and_live_logs_with_flat_industrial_css() {
    assert!(
        !americasm_webpanel::STYLE_CSS
            .to_ascii_lowercase()
            .contains("gradient("),
        "americasm-webpanel CSS must have ZERO gradient("
    );
    assert!(americasm_webpanel::INDEX_HTML.contains(r#"id="view-resmon""#));
    assert!(americasm_webpanel::INDEX_HTML.contains(r#"id="live-logs-output""#));
    assert!(americasm_webpanel::APP_JS.contains("/api/resmon"));
    assert!(americasm_webpanel::APP_JS.contains("/api/logs?since="));

    let upstream = MockUpstream::start(|method, path, headers, _body| {
        if !headers.contains("Authorization: Bearer v24-tok") {
            return (401, r#"{"error":"unauthorized"}"#.to_owned());
        }
        match (method, path) {
            ("GET", "/v1/resmon") => (
                200,
                r#"{"tick_rate_hz":25,"server_tick":10,"tick_ema_us":42.5,"tick_p99_us":88,"resources":[{"name":"americasm-chat","avg_us":12.3,"peak_us":40,"memory_kb":64.0,"handles":2,"status":"running"}]}"#
                    .to_owned(),
            ),
            ("GET", "/v1/logs?since=7&limit=25") => (
                200,
                r#"{"latest_seq":9,"entries":[{"seq":8,"unix_secs":1700000100,"level":"INFO","target":"resources","message":"restarted americasm-chat"}]}"#
                    .to_owned(),
            ),
            ("GET", "/v1/logs?since=0&limit=100&before=5&level=WARN&target=res.a") => (
                200,
                r#"{"latest_seq":9,"has_more":false,"entries":[]}"#.to_owned(),
            ),
            _ => (404, format!(r#"{{"error":"unexpected {method} {path}"}}"#)),
        }
    });

    let mut cfg = WebPanelConfig::new(format!("http://{}", upstream.addr), "v24-tok");
    cfg.bind = "127.0.0.1:0".to_owned();
    cfg.audit_log_path = None;
    let panel = PanelHarness::start(cfg);
    let auth = [("Authorization", "Bearer v24-tok")];

    let (st_rm, _, rm_body) =
        raw_http_request(panel.addr, "GET", "/api/resmon", &auth, None).unwrap();
    assert_eq!(st_rm, 200, "rm_body={rm_body}");
    assert!(rm_body.contains("americasm-chat"));
    assert!(rm_body.contains(r#""tick_ema_us":42.5"#));

    let (st_lg, _, lg_body) =
        raw_http_request(panel.addr, "GET", "/api/logs?since=7&limit=25", &auth, None).unwrap();
    assert_eq!(st_lg, 200, "lg_body={lg_body}");
    assert!(lg_body.contains(r#""latest_seq":9"#));
    assert!(lg_body.contains("restarted americasm-chat"));

    // Older-page cursor and filters are forwarded.
    let (st_old, _, old_body) = raw_http_request(
        panel.addr,
        "GET",
        "/api/logs?before=5&level=WARN&target=res.a",
        &auth,
        None,
    )
    .unwrap();
    assert_eq!(st_old, 200, "old_body={old_body}");
    assert!(old_body.contains(r#""has_more":false"#));
}

#[test]
fn bytes_after_declared_content_length_are_not_treated_as_body() {
    let mock = MockUpstream::start(|_, _, _, _| (200, "{}".to_owned()));
    let cfg = WebPanelConfig::new(format!("http://{}", mock.addr), "super-secret-token");
    let panel = PanelHarness::start(cfg);
    let addr = panel.addr;
    let send = |content_length: usize| -> String {
        let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let body = r#"{"player_id":3,"reason":"x"}"#;
        let req = format!(
            "POST /api/kick HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer super-secret-token\r\nContent-Type: application/json\r\nContent-Length: {content_length}\r\nConnection: close\r\n\r\n{body}"
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    };
    // Full body declared: parsed and forwarded to the upstream.
    assert!(send(27).contains("200 OK"), "declared body must be parsed");
    // Content-Length: 0 with a smuggled trailing body: ignored, so player_id is missing.
    let resp = send(0);
    assert!(
        resp.contains("400") && resp.contains("missing valid player_id"),
        "{resp}"
    );
}

#[test]
fn mutating_routes_fail_closed_when_authorization_upstream_is_unreachable() {
    let cfg = WebPanelConfig::new("http://127.0.0.1:1", "super-secret-token");
    let panel = PanelHarness::start(cfg);
    let auth = [("Authorization", "Bearer super-secret-token")];
    let (st, _, body) = raw_http_request(
        panel.addr,
        "POST",
        "/api/kick",
        &auth,
        Some(r#"{"player_id":3,"reason":"x"}"#),
    )
    .unwrap();
    assert_eq!(st, 503, "{body}");
    assert!(body.contains("authorization service unavailable"), "{body}");
}

#[test]
fn timed_bans_preserve_the_servers_minutes_contract_and_reject_bad_intervals() {
    let mock = MockUpstream::start(|_, _, _, body| (200, body.to_owned()));
    let panel = PanelHarness::start(WebPanelConfig::new(
        format!("http://{}", mock.addr),
        "panel-test",
    ));
    let auth = [("Authorization", "Bearer panel-test")];
    let request = |field: &str| {
        let body = format!(r#"{{"player_id":7,"reason":"test",{field}}}"#);
        raw_http_request(panel.addr, "POST", "/api/ban", &auth, Some(&body)).unwrap()
    };
    for field in [
        r#""minutes":60"#,
        r#""duration_secs":3600"#,
        r#""duration_mins":60"#,
    ] {
        let (status, _, body) = request(field);
        assert_eq!(status, 200);
        assert!(body.contains(r#""minutes":60"#), "{body}");
    }
    for field in [
        r#""minutes":0"#,
        r#""minutes":525601"#,
        r#""minutes":1.5"#,
        r#""duration_secs":30"#,
        r#""duration_secs":null"#,
        r#""duration_secs":120,"minutes":2"#,
    ] {
        assert_eq!(request(field).0, 400, "{field}");
    }
}

#[test]
fn o02_world_update_validation_is_atomic_and_reconciles_upstream_policy() {
    use std::sync::Mutex;

    let post_count = Arc::new(Mutex::new(0usize));
    let post_count_c = post_count.clone();
    let upstream_state = Arc::new(Mutex::new(
        r#"{"traffic_density":65,"ped_density":55,"pvp_friendly_fire":false,"clock_frozen":true,"clock_hour":21,"clock_minute":15,"weather":"FOGGY"}"#.to_owned(),
    ));
    let upstream_state_c = upstream_state.clone();

    let mock = MockUpstream::start(move |method, path, _, body| match (method, path) {
        ("GET", "/v1/world-policy") => (200, upstream_state_c.lock().unwrap().clone()),
        ("POST", "/v1/world-policy") => {
            *post_count_c.lock().unwrap() += 1;
            // Upstream reconciles/authoritatively returns adjusted values.
            let reconciled = if body.contains(r#""weather":"RAIN""#) {
                r#"{"ok":true,"traffic_density":40,"ped_density":30,"pvp_friendly_fire":true,"clock_frozen":false,"clock_hour":17,"clock_minute":45,"weather":"OVERCAST"}"#
            } else {
                r#"{"ok":true,"traffic_density":65,"ped_density":55,"pvp_friendly_fire":false,"clock_frozen":true,"clock_hour":21,"clock_minute":15,"weather":"FOGGY"}"#
            };
            *upstream_state_c.lock().unwrap() = reconciled.to_owned();
            (200, reconciled.to_owned())
        }
        _ => (404, r#"{"error":"not found"}"#.to_owned()),
    });

    let panel = PanelHarness::start(WebPanelConfig::new(
        format!("http://{}", mock.addr),
        "o02-secret",
    ));
    let auth = [("Authorization", "Bearer o02-secret")];

    // 1. GET /api/world must read real upstream /v1/world-policy instead of stale defaults.
    let (st, _, body) = raw_http_request(panel.addr, "GET", "/api/world", &auth, None).unwrap();
    assert_eq!(st, 200, "{body}");
    assert!(body.contains(r#""traffic_density":65"#), "{body}");
    assert!(body.contains(r#""ped_density":55"#), "{body}");
    assert!(body.contains(r#""hour":21"#), "{body}");
    assert!(body.contains(r#""minute":15"#), "{body}");
    assert!(body.contains(r#""weather":"FOGGY""#), "{body}");
    assert!(body.contains(r#""synced":true"#), "{body}");

    // 2. Partial validation failure must NOT retain earlier fields or hit upstream.
    let (st_bad, _, bad_body) = raw_http_request(
        panel.addr,
        "POST",
        "/api/world",
        &auth,
        Some(r#"{"traffic_density":15,"ped_density":25,"hour":8,"weather":"METEOR_SHOWER"}"#),
    )
    .unwrap();
    assert_eq!(st_bad, 400, "{bad_body}");
    assert_eq!(*post_count.lock().unwrap(), 0, "invalid patch must not call upstream");

    let (st_after_bad, _, after_bad_body) =
        raw_http_request(panel.addr, "GET", "/api/world", &auth, None).unwrap();
    assert_eq!(st_after_bad, 200);
    assert!(
        after_bad_body.contains(r#""traffic_density":65"#)
            && after_bad_body.contains(r#""ped_density":55"#)
            && after_bad_body.contains(r#""hour":21"#)
            && after_bad_body.contains(r#""weather":"FOGGY""#),
        "earlier fields must not be retained after later validation error: {after_bad_body}"
    );

    // 3. Valid update reconciles returned upstream values instead of echoing unverified request.
    let (st_ok, _, ok_body) = raw_http_request(
        panel.addr,
        "POST",
        "/api/world",
        &auth,
        Some(r#"{"traffic_density":45,"ped_density":35,"pvp_friendly_fire":true,"clock_frozen":false,"hour":18,"minute":30,"weather":"RAIN"}"#),
    )
    .unwrap();
    assert_eq!(st_ok, 200, "{ok_body}");
    assert_eq!(*post_count.lock().unwrap(), 1);
    assert!(ok_body.contains(r#""synced":true"#), "{ok_body}");
    assert!(ok_body.contains(r#""traffic_density":40"#), "{ok_body}");
    assert!(ok_body.contains(r#""ped_density":30"#), "{ok_body}");
    assert!(ok_body.contains(r#""hour":17"#), "{ok_body}");
    assert!(ok_body.contains(r#""minute":45"#), "{ok_body}");
    assert!(ok_body.contains(r#""weather":"OVERCAST""#), "{ok_body}");
}

#[test]
fn o02_world_update_surfaces_offline_partial_and_unsupported_honestly() {
    let auth = [("Authorization", "Bearer o02-offline-secret")];

    // 1. Offline upstream must NOT return 200 OK on GET or POST /api/world.
    let offline_panel = PanelHarness::start(WebPanelConfig::new(
        "http://127.0.0.1:1",
        "o02-offline-secret",
    ));
    let (st_get_off, _, get_off_body) =
        raw_http_request(offline_panel.addr, "GET", "/api/world", &auth, None).unwrap();
    assert_eq!(st_get_off, 502, "{get_off_body}");
    assert!(get_off_body.contains(r#""offline":true"#), "{get_off_body}");

    let (st_post_off, _, post_off_body) = raw_http_request(
        offline_panel.addr,
        "POST",
        "/api/world",
        &auth,
        Some(r#"{"traffic_density":10,"weather":"RAIN"}"#),
    )
    .unwrap();
    assert_eq!(st_post_off, 502, "{post_off_body}");
    assert!(post_off_body.contains(r#""offline":true"#), "{post_off_body}");

    // 2. Legacy server without /v1/world-policy where /v1/switches succeeds but /v1/console fails:
    //    must surface partial failure (502), NOT fake 200 OK!
    let partial_mock = MockUpstream::start(|method, path, _, _| match (method, path) {
        ("POST", "/v1/switches") => (200, r#"{"ok":true}"#.to_owned()),
        ("POST", "/v1/console") => (500, r#"{"error":"console failed"}"#.to_owned()),
        _ => (404, r#"{"error":"not found"}"#.to_owned()),
    });
    let partial_panel = PanelHarness::start(WebPanelConfig::new(
        format!("http://{}", partial_mock.addr),
        "o02-offline-secret",
    ));
    let (st_partial, _, partial_body) = raw_http_request(
        partial_panel.addr,
        "POST",
        "/api/world",
        &auth,
        Some(r#"{"traffic_density":20,"weather":"RAIN"}"#),
    )
    .unwrap();
    assert_eq!(st_partial, 502, "{partial_body}");
    assert!(partial_body.contains(r#""partial":true"#), "{partial_body}");
    assert!(partial_body.contains("weather"), "{partial_body}");

    // 3. Legacy server without /v1/world-policy where legacy switches + console succeed:
    //    honestly reports upstream_supported:false and unsupported_fields.
    let legacy_mock = MockUpstream::start(|method, path, _, _| match (method, path) {
        ("POST", "/v1/switches") => (200, r#"{"ok":true}"#.to_owned()),
        ("POST", "/v1/console") => (200, r#"{"ok":true}"#.to_owned()),
        _ => (404, r#"{"error":"not found"}"#.to_owned()),
    });
    let legacy_panel = PanelHarness::start(WebPanelConfig::new(
        format!("http://{}", legacy_mock.addr),
        "o02-offline-secret",
    ));
    let (st_legacy, _, legacy_body) = raw_http_request(
        legacy_panel.addr,
        "POST",
        "/api/world",
        &auth,
        Some(r#"{"traffic_density":20,"pvp_friendly_fire":false,"weather":"RAIN"}"#),
    )
    .unwrap();
    assert_eq!(st_legacy, 200, "{legacy_body}");
    assert!(
        legacy_body.contains(r#""upstream_supported":false"#),
        "{legacy_body}"
    );
    assert!(
        legacy_body.contains(r#""unsupported_fields""#)
            && legacy_body.contains("pvp_friendly_fire"),
        "{legacy_body}"
    );
}

#[test]
fn o05_docker_compose_recipes_preserve_bundled_resources_and_document_custom_mount() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root");

    let deploy_compose = std::fs::read_to_string(repo_root.join("deploy/docker/docker-compose.yml"))
        .expect("read deploy/docker/docker-compose.yml");
    let deploy_dockerfile = std::fs::read_to_string(repo_root.join("deploy/docker/Dockerfile"))
        .expect("read deploy/docker/Dockerfile");
    let custom_compose_path = repo_root.join("deploy/docker/docker-compose.custom-resources.yml");
    let legacy_compose = std::fs::read_to_string(repo_root.join("docker/docker-compose.yml"))
        .expect("read docker/docker-compose.yml");

    // 1. Default deploy/docker/docker-compose.yml must NEVER overlay /opt/americasm/resources with a host bind mount.
    assert!(
        !deploy_compose.contains(":/opt/americasm/resources"),
        "default deploy/docker/docker-compose.yml must not mount over bundled /opt/americasm/resources"
    );
    assert!(
        deploy_compose.contains("\"/opt/americasm/resources\""),
        "default deploy/docker/docker-compose.yml must pass --resources-dir /opt/americasm/resources"
    );
    assert!(
        deploy_compose.contains("americasm_data:/data"),
        "default deploy/docker/docker-compose.yml must use named persistent volume for UID 10001 ownership"
    );
    assert!(
        deploy_compose.contains("127.0.0.1:${WEBPANEL_PORT:-40120}:"),
        "default deploy/docker/docker-compose.yml must keep web panel loopback-bound"
    );

    // 2. Explicit custom pack override must exist and mount to a distinct path without masking bundled resources.
    assert!(
        custom_compose_path.exists(),
        "deploy/docker/docker-compose.custom-resources.yml must exist for explicit custom pack mounts"
    );
    let custom_compose =
        std::fs::read_to_string(&custom_compose_path).expect("read custom-resources compose");
    assert!(
        custom_compose.contains("${CUSTOM_RESOURCES_DIR:?")
            && custom_compose.contains(":/opt/americasm/custom-resources:ro")
            && custom_compose.contains("/opt/americasm/custom-resources"),
        "custom-resources compose must require CUSTOM_RESOURCES_DIR and mount to /opt/americasm/custom-resources:ro"
    );

    // 3. deploy/docker/Dockerfile must bundle resources and include preflight ownership/resources validation.
    assert!(deploy_dockerfile.contains("COPY --chown=10001:10001 resources/ /opt/americasm/resources/"));
    assert!(deploy_dockerfile.contains("HEALTHCHECK"));
    assert!(
        deploy_dockerfile.contains("americasm-entrypoint.sh"),
        "deploy/docker/Dockerfile must run startup preflight entrypoint"
    );

    // 4. docker/docker-compose.yml must keep bundled /var/lib/americasm/resources unmasked,
    //    persist server_data, bind webpanel on loopback, and document custom pack mounting.
    assert!(!legacy_compose.contains(":/var/lib/americasm/resources"));
    assert!(legacy_compose.contains("server_data:/var/lib/americasm/data"));
    assert!(legacy_compose.contains("127.0.0.1:30140:30140/tcp"));
    assert!(
        legacy_compose.contains("CUSTOM_RESOURCES_DIR"),
        "docker/docker-compose.yml must document custom resource pack mounting"
    );
}

#[path = "panel/roles.rs"]
mod roles;
