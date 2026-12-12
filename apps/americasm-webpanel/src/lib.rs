//! Pure-Rust AmericasM Admin Control Web Panel (`americasm-webpanel`) for dedicated multiplayer servers.
//!
//! Security & reliability guarantees:
//! - `#![forbid(unsafe_code)]`, zero new external dependencies.
//! - Loopback-default bind (`127.0.0.1:30125`).
//! - Strictly non-blocking Slowloris-safe HTTP/1.1 listener (`MAX_PENDING_CONNS = 32`,
//!   bounded request buffer `16 KiB`, per-connection deadline, per-IP token-bucket rate limits).
//! - Constant-time BLAKE3 Bearer & `HttpOnly; SameSite=Strict` session cookie authentication.
//! - Strict Content-Security-Policy (`default-src 'self'`), zero inline scripts, zero `innerHTML`.
//! - Authenticated reverse proxy to `americasm-server`'s Bearer-protected Admin REST API (`127.0.0.1:30123`)
//!   plus optional `americasm-masterlist` browser link/status and read-only `admin_audit.jsonl` viewer.

#![forbid(unsafe_code)]

pub mod audit;
pub mod auth;
pub mod http;

use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::audit::{AuditBuffer, encode_audit_json, redact_secrets};
pub use crate::auth::{AdminIdentity, AdminRole, read_token_file};
use crate::auth::{
    AuthManager, SESSION_COOKIE_NAME, SESSION_TTL, extract_bearer_token, extract_session_cookie,
};
use crate::http::{
    build_binary_http_response, build_http_response, build_json_response,
    build_json_response_with_headers, escape_json_str, is_valid_resource_name,
    parse_content_length, parse_json_bool, parse_json_str, parse_json_u16, upstream_http_request,
    upstream_http_request_with_timeout,
};

/// Maximum aggregate wall-clock time spent applying a multi-resource preset (`SEC-26`).
const PRESET_AGGREGATE_DEADLINE: Duration = Duration::from_secs(2);

/// Per-request upstream timeout used while applying a multi-resource preset (`SEC-26`).
const PRESET_STEP_TIMEOUT: Duration = Duration::from_millis(200);

/// Default loopback bind address for the Web Admin Panel.
pub const DEFAULT_WEBPANEL_BIND: &str = "127.0.0.1:30125";

/// Default `americasm-server` Admin REST API URL.
pub const DEFAULT_API_URL: &str = "http://127.0.0.1:30123";

/// Default `americasm-server` Admin REST API port.
pub const DEFAULT_API_PORT: u16 = 30123;

/// Default `americasm-masterlist` port.
pub const DEFAULT_MASTERLIST_PORT: u16 = 30121;

/// Maximum concurrent non-blocking HTTP connections tracked simultaneously.
pub const MAX_PENDING_CONNS: usize = 32;

/// Maximum incoming HTTP request size (headers + body = 16 KiB).
pub const MAX_REQ_BYTES: usize = 16_384;

/// Default Slowloris eviction deadline for incomplete connections.
pub const DEFAULT_CONN_DEADLINE: Duration = Duration::from_secs(3);

/// Embedded strict-CSP SPA HTML (`GET /`).
pub const INDEX_HTML: &str = include_str!("../web/index.html");

/// Embedded strict-CSP SPA controller (`GET /app.js` — zero `innerHTML`, `textContent`/`replaceChildren` only).
pub const APP_JS: &str = include_str!("../web/app.js");

/// Embedded dark AmericasM Admin Control stylesheet (`GET /style.css`).
pub const STYLE_CSS: &str = include_str!("../web/style.css");

/// Embedded self-hosted Outfit variable WOFF2 font subsets (SIL OFL, served from `'self'`).
pub const OUTFIT_LATIN_WOFF2: &[u8] = include_bytes!("../web/assets/outfit-latin.woff2");
pub const OUTFIT_LATIN_EXT_WOFF2: &[u8] = include_bytes!("../web/assets/outfit-latin-ext.woff2");

/// Runtime configuration for [`WebPanelServer`].
#[derive(Clone, Debug)]
pub struct WebPanelConfig {
    /// TCP bind address (loopback default `127.0.0.1:30125`).
    pub bind: String,
    /// Upstream `americasm-server` Admin REST API base URL (`http://127.0.0.1:30123`).
    pub api_url: String,
    /// Bearer token forwarded to `americasm-server`'s Admin REST API.
    pub api_token: String,
    /// Token required to authenticate with `americasm-webpanel` (defaults to `api_token`).
    pub panel_token: String,
    /// Optional `americasm-masterlist` URL (e.g. `http://127.0.0.1:30121`).
    pub masterlist_url: Option<String>,
    /// Optional path to `americasm-server`'s `admin_audit.jsonl` file.
    pub audit_log_path: Option<PathBuf>,
    /// Per-connection Slowloris deadline.
    pub conn_deadline: Duration,
    /// Optional private digest store. Use one file per panel.
    pub accounts_file: Option<PathBuf>,
    pub admin_accounts: Vec<(String, AdminRole, String)>,
}

impl WebPanelConfig {
    pub fn new(api_url: impl Into<String>, api_token: impl Into<String>) -> Self {
        let token = api_token.into();
        Self {
            bind: DEFAULT_WEBPANEL_BIND.to_owned(),
            api_url: api_url.into(),
            panel_token: token.clone(),
            api_token: token,
            masterlist_url: None,
            audit_log_path: Some(PathBuf::from("admin_audit.jsonl")),
            conn_deadline: DEFAULT_CONN_DEADLINE,
            accounts_file: None,
            admin_accounts: Vec::new(),
        }
    }

    /// Builder helper to pre-configure a multi-admin RBAC account.
    pub fn with_admin_account(
        mut self,
        username: impl Into<String>,
        role: AdminRole,
        token: impl Into<String>,
    ) -> Self {
        self.admin_accounts
            .push((username.into(), role, token.into()));
        self
    }
}

enum ConnPhase {
    Reading,
    Writing,
}

struct PendingConn {
    stream: TcpStream,
    ip: IpAddr,
    req_buf: Vec<u8>,
    expected_total_len: Option<usize>,
    oversized: bool,
    resp_buf: Vec<u8>,
    resp_written: usize,
    phase: ConnPhase,
    deadline: Instant,
}

/// Optional gameplay add-on resources toggled by World & Presets controls (16 modular add-ons).
pub const OPTIONAL_ADDON_RESOURCES: &[&str] = &[
    "americasm-character-creator",
    "americasm-economy",
    "americasm-permissions",
    "americasm-shops",
    "americasm-vehicles",
    "americasm-voice-ui",
    "americasm-chat",
    "americasm-lib",
    "americasm-spawnmanager",
    "americasm-inventory",
    "americasm-jobs-starter",
    "americasm-garage",
    "americasm-death-respawn",
    "americasm-admin-menu",
    "americasm-resmon",
    "americasm-queue",
];

/// Granular world & preset control state tracked alongside upstream server policy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorldControlState {
    pub active_preset: String,
    pub traffic_density: u8,
    pub ped_density: u8,
    pub pvp_friendly_fire: bool,
    pub clock_frozen: bool,
    pub hour: u8,
    pub minute: u8,
    pub weather: String,
}

impl Default for WorldControlState {
    fn default() -> Self {
        Self {
            active_preset: "custom".to_owned(),
            traffic_density: 100,
            ped_density: 100,
            pvp_friendly_fire: true,
            clock_frozen: false,
            hour: 12,
            minute: 0,
            weather: "CLEAR".to_owned(),
        }
    }
}

impl WorldControlState {
    pub fn to_json(&self) -> String {
        format!(
            r#"{{"active_preset":"{}","traffic_density":{},"ped_density":{},"pvp_friendly_fire":{},"clock_frozen":{},"hour":{},"minute":{},"weather":"{}"}}"#,
            escape_json_str(&self.active_preset),
            self.traffic_density,
            self.ped_density,
            self.pvp_friendly_fire,
            self.clock_frozen,
            self.hour,
            self.minute,
            escape_json_str(&self.weather),
        )
    }
}

/// Strictly non-blocking, Slowloris-safe HTTP/1.1 AmericasM Web Admin Panel server.
pub struct WebPanelServer {
    config: WebPanelConfig,
    listener: TcpListener,
    local_addr: SocketAddr,
    auth: AuthManager,
    audit: AuditBuffer,
    world: WorldControlState,
    pending: Vec<PendingConn>,
}

impl WebPanelServer {
    /// Binds a non-blocking HTTP/1.1 listener. Rejects empty API or panel tokens.
    pub fn bind(mut config: WebPanelConfig) -> io::Result<Self> {
        if config.api_token.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "api_token must not be empty (pass --api-token or set CTA_ADMIN_API_TOKEN)",
            ));
        }
        if config.panel_token.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "panel_token must not be empty",
            ));
        }
        let listener = TcpListener::bind(&config.bind)?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;
        let mut auth = AuthManager::new(&config.panel_token);
        if let Some(path) = &config.accounts_file {
            if !config.admin_accounts.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "use either a panel account file or in-memory accounts",
                ));
            }
            auth.use_accounts_file(path)?;
        }
        for (username, role, token) in config.admin_accounts.drain(..) {
            auth.upsert_account(&username, role, &token)
                .map_err(|msg| io::Error::new(io::ErrorKind::InvalidInput, msg))?;
        }
        Ok(Self {
            config,
            listener,
            local_addr,
            auth,
            audit: AuditBuffer::new(),
            world: WorldControlState::default(),
            pending: Vec::with_capacity(MAX_PENDING_CONNS),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn config(&self) -> &WebPanelConfig {
        &self.config
    }

    /// Advances all pending connections without blocking on Slowloris sockets.
    pub fn poll(&mut self, now: Instant) {
        // 1. Accept new connections up to the bounded pending cap.
        for _ in 0..16 {
            if self.pending.len() >= MAX_PENDING_CONNS {
                break;
            }
            match self.listener.accept() {
                Ok((stream, peer)) => {
                    if stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    self.pending.push(PendingConn {
                        stream,
                        ip: peer.ip(),
                        req_buf: Vec::with_capacity(1024),
                        expected_total_len: None,
                        oversized: false,
                        resp_buf: Vec::new(),
                        resp_written: 0,
                        phase: ConnPhase::Reading,
                        deadline: now + self.config.conn_deadline,
                    });
                }
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::Interrupted =>
                {
                    break;
                }
                Err(_) => break,
            }
        }

        // 2. Drive each pending connection incrementally.
        let mut idx = 0usize;
        while idx < self.pending.len() {
            if now >= self.pending[idx].deadline {
                let _ = self.pending[idx].stream.shutdown(Shutdown::Both);
                self.pending.swap_remove(idx);
                continue;
            }

            let mut done = false;
            let mut ready = false;

            if matches!(self.pending[idx].phase, ConnPhase::Reading) {
                let mut tmp = [0u8; 2048];
                loop {
                    let rem = MAX_REQ_BYTES.saturating_sub(self.pending[idx].req_buf.len());
                    if rem == 0 {
                        self.pending[idx].oversized = true;
                        ready = true;
                        break;
                    }
                    let cap = tmp.len().min(rem);
                    match self.pending[idx].stream.read(&mut tmp[..cap]) {
                        Ok(0) => {
                            ready = true;
                            break;
                        }
                        Ok(n) => {
                            let conn = &mut self.pending[idx];
                            conn.req_buf.extend_from_slice(&tmp[..n]);
                            if conn.expected_total_len.is_none()
                                && let Some(hdr_end) =
                                    conn.req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                            {
                                let content_len =
                                    parse_content_length(&conn.req_buf[..hdr_end]).unwrap_or(0);
                                let total = hdr_end.saturating_add(4).saturating_add(content_len);
                                if total > MAX_REQ_BYTES {
                                    conn.oversized = true;
                                    ready = true;
                                    break;
                                }
                                conn.expected_total_len = Some(total);
                            }
                            if let Some(target_len) = conn.expected_total_len
                                && conn.req_buf.len() >= target_len
                            {
                                ready = true;
                                break;
                            }
                        }
                        Err(e)
                            if e.kind() == io::ErrorKind::WouldBlock
                                || e.kind() == io::ErrorKind::Interrupted =>
                        {
                            break;
                        }
                        Err(_) => {
                            done = true;
                            break;
                        }
                    }
                }
            }

            if !done && ready {
                let ip = self.pending[idx].ip;
                let oversized = self.pending[idx].oversized;
                let resp = if oversized {
                    build_json_response(413, r#"{"error":"request payload too large"}"#)
                } else if !self.auth.allow_ip(ip, now) {
                    build_json_response(429, r#"{"error":"rate limit exceeded"}"#)
                } else {
                    let raw = std::mem::take(&mut self.pending[idx].req_buf);
                    self.dispatch_request(&raw, ip, now)
                };
                self.pending[idx].resp_buf = resp;
                self.pending[idx].resp_written = 0;
                self.pending[idx].phase = ConnPhase::Writing;
            }

            if !done && matches!(self.pending[idx].phase, ConnPhase::Writing) {
                loop {
                    let conn = &mut self.pending[idx];
                    if conn.resp_written >= conn.resp_buf.len() {
                        let _ = conn.stream.flush();
                        let _ = conn.stream.shutdown(Shutdown::Write);
                        done = true;
                        break;
                    }
                    match conn.stream.write(&conn.resp_buf[conn.resp_written..]) {
                        Ok(0) => {
                            done = true;
                            break;
                        }
                        Ok(n) => conn.resp_written += n,
                        Err(e)
                            if e.kind() == io::ErrorKind::WouldBlock
                                || e.kind() == io::ErrorKind::Interrupted =>
                        {
                            break;
                        }
                        Err(_) => {
                            done = true;
                            break;
                        }
                    }
                }
            }

            if done {
                self.pending.swap_remove(idx);
            } else {
                idx += 1;
            }
        }
    }

    fn dispatch_request(&mut self, raw: &[u8], ip: IpAddr, now: Instant) -> Vec<u8> {
        let Some(hdr_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            return build_json_response(400, r#"{"error":"malformed HTTP request"}"#);
        };
        let Ok(header_str) = std::str::from_utf8(&raw[..hdr_end]) else {
            return build_json_response(400, r#"{"error":"invalid UTF-8 headers"}"#);
        };
        // Only the declared `Content-Length` bytes are the body: anything a client appends after
        // it (it shares the TCP read) must never be parsed as request data.
        let declared = parse_content_length(&raw[..hdr_end]).unwrap_or(0);
        let body_end = (hdr_end + 4).saturating_add(declared).min(raw.len());
        let body_str = std::str::from_utf8(&raw[hdr_end + 4..body_end]).unwrap_or("");

        let Some(first_line) = header_str.lines().next() else {
            return build_json_response(400, r#"{"error":"empty request line"}"#);
        };
        let mut parts = first_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let raw_target = parts.next().unwrap_or("");
        let (path, query) = match raw_target.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (raw_target, None),
        };

        // Reject HTTP request smuggling ambiguities (`Transfer-Encoding` or duplicate/malformed
        // `Content-Length`) before touching auth or routing (`SEC-26`).
        if let Err(reason) = validate_framing_headers(header_str) {
            tracing::warn!(%ip, reason, "rejected ambiguous HTTP framing headers");
            return build_json_response(400, r#"{"error":"invalid or ambiguous HTTP headers"}"#);
        }

        // Strict Host header allowlist on EVERY request (blocks DNS-rebinding attacks!).
        if !self.is_allowed_host_header(header_str) {
            tracing::warn!(%ip, "rejected request with disallowed Host header");
            return build_json_response(403, r#"{"error":"disallowed Host header"}"#);
        }

        // Strict Origin & Sec-Fetch-Site checks on state-changing requests (blocks CSRF / cross-origin!).
        if method != "GET" && method != "HEAD" && !self.is_allowed_origin_headers(header_str) {
            tracing::warn!(%ip, method, path, "rejected cross-origin state-changing request");
            return build_json_response(403, r#"{"error":"cross-origin request rejected"}"#);
        }

        // Require `Content-Type: application/json` on mutating endpoints carrying a body (`SEC-26`).
        if method != "GET"
            && method != "HEAD"
            && (!body_str.is_empty() || (path.starts_with("/api/") && path != "/api/logout"))
            && !has_json_content_type(header_str)
        {
            return build_json_response(
                415,
                r#"{"error":"Content-Type must be application/json"}"#,
            );
        }

        // Public SPA assets & liveness endpoint (strict CSP applied to every response!).
        match (method, path) {
            ("GET", "/" | "/index.html") => {
                return build_http_response(200, "text/html; charset=utf-8", INDEX_HTML, &[]);
            }
            ("GET", "/app.js") => {
                return build_http_response(
                    200,
                    "application/javascript; charset=utf-8",
                    APP_JS,
                    &[],
                );
            }
            ("GET", "/style.css") => {
                return build_http_response(200, "text/css; charset=utf-8", STYLE_CSS, &[]);
            }
            ("GET", "/assets/causeway.webp") => {
                return build_binary_http_response(
                    200,
                    "image/webp",
                    "public, max-age=86400",
                    include_bytes!("../web/assets/causeway.webp"),
                );
            }
            ("GET", "/assets/outfit-latin.woff2") => {
                return build_binary_http_response(
                    200,
                    "font/woff2",
                    "public, max-age=31536000, immutable",
                    OUTFIT_LATIN_WOFF2,
                );
            }
            ("GET", "/assets/outfit-latin-ext.woff2") => {
                return build_binary_http_response(
                    200,
                    "font/woff2",
                    "public, max-age=31536000, immutable",
                    OUTFIT_LATIN_EXT_WOFF2,
                );
            }
            ("GET", "/health") => {
                return build_json_response(
                    200,
                    r#"{"status":"ok","service":"americasm-webpanel"}"#,
                );
            }
            ("POST", "/api/login") => return self.handle_login(body_str, ip, now),
            ("POST", "/api/logout") => return self.handle_logout(header_str),
            _ => {}
        }

        // Every other `/api/*` endpoint requires constant-time Bearer OR HttpOnly session auth,
        // protected by the same strict failed-auth brute-force rate limiter (`0.5/s`, burst `5`).
        if path.starts_with("/api/") {
            let bearer = extract_bearer_token(header_str);
            let session_cookie = extract_session_cookie(header_str);
            if !self.auth.can_attempt_auth(ip, now) {
                return build_json_response(429, r#"{"error":"too many failed auth attempts"}"#);
            }
            let Some(identity) = self.auth.authenticate_request(bearer, session_cookie, now) else {
                if (bearer.is_some() || session_cookie.is_some())
                    && !self.auth.record_auth_failure(ip, now)
                {
                    return build_json_response(
                        429,
                        r#"{"error":"too many failed auth attempts"}"#,
                    );
                }
                return build_json_response(401, r#"{"error":"unauthorized"}"#);
            };
            let required = required_role_for_route(method, path);
            if !identity.role.allows(required) {
                self.audit.record_as(
                    &identity.username,
                    identity.role.as_str(),
                    "rbac_denied",
                    path,
                    &format!(
                        "required={} current={}",
                        required.as_str(),
                        identity.role.as_str()
                    ),
                );
                return build_json_response(
                    403,
                    &format!(
                        r#"{{"error":"forbidden: insufficient role","required_role":"{}","current_role":"{}"}}"#,
                        required.as_str(),
                        identity.role.as_str()
                    ),
                );
            }
            let before = self.audit.sequence();
            let response = self.handle_authed_api(&identity, method, path, query, body_str);
            self.audit.finish_request(
                before,
                &identity.username,
                identity.role.as_str(),
                &response,
            );
            return response;
        }

        build_json_response(404, r#"{"error":"not found"}"#)
    }

    fn is_allowed_host_authority(&self, authority: &str) -> bool {
        let cand = authority.trim();
        if cand.is_empty() {
            return false;
        }
        let port = self.local_addr.port();
        let loopback_hosts = [
            format!("127.0.0.1:{port}"),
            format!("localhost:{port}"),
            format!("[::1]:{port}"),
            self.local_addr.to_string(),
        ];
        if loopback_hosts
            .iter()
            .any(|allowed| cand.eq_ignore_ascii_case(allowed))
        {
            return true;
        }
        if port == 80
            && (cand.eq_ignore_ascii_case("127.0.0.1")
                || cand.eq_ignore_ascii_case("localhost")
                || cand.eq_ignore_ascii_case("[::1]"))
        {
            return true;
        }
        // Allow explicitly configured non-wildcard bind host (e.g. `myhost:30125`).
        let cfg_bind = self.config.bind.trim();
        !cfg_bind.starts_with("0.0.0.0:")
            && !cfg_bind.starts_with("[::]:")
            && cand.eq_ignore_ascii_case(cfg_bind)
    }

    fn is_allowed_host_header(&self, headers: &str) -> bool {
        let mut found: Option<&str> = None;
        for line in headers.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':')
                && k.trim().eq_ignore_ascii_case("host")
            {
                if found.is_some() {
                    // Reject duplicate Host headers (HTTP request smuggling / rebinding).
                    return false;
                }
                found = Some(v.trim());
            }
        }
        found.is_some_and(|host| self.is_allowed_host_authority(host))
    }

    fn is_allowed_origin_headers(&self, headers: &str) -> bool {
        let mut seen_origin = false;
        let mut seen_fetch_site = false;
        for line in headers.lines().skip(1) {
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("origin") {
                if seen_origin {
                    return false;
                }
                seen_origin = true;
                let Some(authority) = val
                    .strip_prefix("http://")
                    .or_else(|| val.strip_prefix("https://"))
                else {
                    return false;
                };
                if authority.contains('/') || !self.is_allowed_host_authority(authority) {
                    return false;
                }
            } else if key.eq_ignore_ascii_case("sec-fetch-site") {
                if seen_fetch_site {
                    return false;
                }
                seen_fetch_site = true;
                if !val.eq_ignore_ascii_case("same-origin") && !val.eq_ignore_ascii_case("none") {
                    return false;
                }
            }
        }
        true
    }

    fn handle_login(&mut self, body: &str, ip: IpAddr, now: Instant) -> Vec<u8> {
        if !self.auth.can_attempt_auth(ip, now) {
            return build_json_response(429, r#"{"error":"too many login attempts"}"#);
        }
        let username = parse_json_str(body, "username");
        let candidate = parse_json_str(body, "token").unwrap_or_default();
        let Some(identity) = self
            .auth
            .authenticate_credentials(username.as_deref(), &candidate)
        else {
            tracing::warn!(%ip, "rejected webpanel login attempt");
            if !self.auth.record_auth_failure(ip, now) {
                return build_json_response(429, r#"{"error":"too many login attempts"}"#);
            }
            return build_json_response(401, r#"{"error":"invalid admin token"}"#);
        };
        let Some(session_token) = self.auth.create_session_for(identity.clone(), now) else {
            return build_json_response(500, r#"{"error":"failed to allocate session"}"#);
        };
        let cookie = format!(
            "{SESSION_COOKIE_NAME}={session_token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}",
            SESSION_TTL.as_secs()
        );
        self.audit.record_as(
            &identity.username,
            identity.role.as_str(),
            "panel_login",
            &ip.to_string(),
            "session created",
        );
        build_json_response_with_headers(
            200,
            &format!(
                r#"{{"ok":true,"authenticated":true,"username":"{}","role":"{}"}}"#,
                escape_json_str(&identity.username),
                identity.role.as_str()
            ),
            &[("Set-Cookie", &cookie)],
        )
    }

    fn handle_logout(&mut self, headers: &str) -> Vec<u8> {
        if let Some(sess) = extract_session_cookie(headers) {
            self.auth.revoke_session(sess);
        }
        let clear = format!("{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0");
        build_json_response_with_headers(200, r#"{"ok":true}"#, &[("Set-Cookie", &clear)])
    }

    fn handle_authed_api(
        &mut self,
        identity: &AdminIdentity,
        method: &str,
        path: &str,
        query: Option<&str>,
        body: &str,
    ) -> Vec<u8> {
        let actor = identity.username.as_str();
        let role = identity.role.as_str();
        match (method, path) {
            ("GET", "/api/session") => {
                let ml = self.config.masterlist_url.as_deref().unwrap_or("");
                let json = format!(
                    r#"{{"authenticated":true,"username":"{}","role":"{}","api_url":"{}","masterlist_url":"{}","security":{{"transport":"LMP2 ChaCha20-Poly1305 AEAD","identity":"Ed25519","csp":"default-src 'self'"}}}}"#,
                    escape_json_str(actor),
                    role,
                    escape_json_str(&self.config.api_url),
                    escape_json_str(ml),
                );
                build_json_response(200, &json)
            }
            ("GET", "/api/status") => self.proxy_admin_api("GET", "/v1/status", None),
            ("GET", "/api/players") => self.proxy_admin_api("GET", "/v1/players", None),
            ("GET", "/api/players/history") => {
                let upstream_path = match query.filter(|q| !q.is_empty()) {
                    Some(q) => format!("/v1/players/history?{q}"),
                    None => "/v1/players/history".to_owned(),
                };
                self.proxy_admin_api("GET", &upstream_path, None)
            }
            ("GET", "/api/resources") => self.proxy_admin_api("GET", "/v1/resources", None),
            ("GET", "/api/resmon") => self.proxy_admin_api("GET", "/v1/resmon", None),
            ("GET", "/api/logs") => {
                let since = query
                    .and_then(|q| parse_query_u64_param(q, "since"))
                    .unwrap_or(0);
                let limit = query
                    .and_then(|q| parse_query_u64_param(q, "limit"))
                    .unwrap_or(100)
                    .clamp(1, 256);
                let mut upstream_path = format!("/v1/logs?since={since}&limit={limit}");
                if let Some(before) = query
                    .and_then(|q| parse_query_u64_param(q, "before"))
                    .filter(|&b| b > 0)
                {
                    upstream_path.push_str(&format!("&before={before}"));
                }
                for key in ["level", "target"] {
                    if let Some(v) = query.and_then(|q| parse_query_log_filter(q, key)) {
                        upstream_path.push_str(&format!("&{key}={v}"));
                    }
                }
                self.proxy_admin_api("GET", &upstream_path, None)
            }
            ("POST", "/api/kick") => {
                let Some(pid) = parse_json_u16(body, "player_id").filter(|&id| id > 0) else {
                    return build_json_response(400, r#"{"error":"missing valid player_id"}"#);
                };
                let reason = parse_json_str(body, "reason")
                    .map(|r| r.trim().to_owned())
                    .filter(|r| !r.is_empty())
                    .unwrap_or_else(|| "Kicked via Web Admin Panel".to_owned());
                let payload = format!(
                    r#"{{"player_id":{},"reason":"{}","actor":"{}"}}"#,
                    pid,
                    escape_json_str(&reason),
                    escape_json_str(actor)
                );
                let resp = self.proxy_admin_api("POST", "/v1/kick", Some(&payload));
                self.audit
                    .record_as(actor, role, "kick", &format!("#{pid}"), &reason);
                resp
            }
            ("POST", "/api/ban") => {
                let Some(pid) = parse_json_u16(body, "player_id").filter(|&id| id > 0) else {
                    return build_json_response(400, r#"{"error":"missing valid player_id"}"#);
                };
                let reason = parse_json_str(body, "reason")
                    .map(|r| r.trim().to_owned())
                    .filter(|r| !r.is_empty())
                    .unwrap_or_else(|| "Banned via Web Admin Panel".to_owned());
                let minutes = match http::ban_minutes(body) {
                    Ok(value) => value,
                    Err(message) => {
                        return build_json_response(400, &format!(r#"{{"error":"{message}"}}"#));
                    }
                };
                let time_field = minutes
                    .map(|m| format!(r#","minutes":{m}"#))
                    .unwrap_or_default();
                let payload = format!(
                    r#"{{"player_id":{pid},"reason":"{}","actor":"{}"{time_field}}}"#,
                    escape_json_str(&reason),
                    escape_json_str(actor)
                );
                let resp = self.proxy_admin_api("POST", "/v1/ban", Some(&payload));
                let detail = match minutes {
                    Some(m) => format!("{reason} ({m} min)"),
                    None => format!("{reason} (permanent)"),
                };
                self.audit
                    .record_as(actor, role, "ban", &format!("#{pid}"), &detail);
                resp
            }
            ("POST", "/api/warn") => {
                let Some(pid) = parse_json_u16(body, "player_id").filter(|&id| id > 0) else {
                    return build_json_response(400, r#"{"error":"missing valid player_id"}"#);
                };
                let Some(reason) = parse_json_str(body, "reason")
                    .map(|r| r.trim().to_owned())
                    .filter(|r| !r.is_empty() && r.len() <= 256)
                else {
                    return build_json_response(
                        400,
                        r#"{"error":"warning reason must be 1..=256 characters"}"#,
                    );
                };
                let payload = format!(
                    r#"{{"player_id":{},"reason":"{}","actor":"{}"}}"#,
                    pid,
                    escape_json_str(&reason),
                    escape_json_str(actor)
                );
                let resp = self.proxy_admin_api("POST", "/v1/warn", Some(&payload));
                self.audit
                    .record_as(actor, role, "warn", &format!("#{pid}"), &reason);
                resp
            }
            ("POST", "/api/resource/restart") => self.proxy_resource_action(
                identity,
                body,
                "/v1/resource/restart",
                "restart_resource",
                "hot-reload requested",
            ),
            ("POST", "/api/resource/start") => self.proxy_resource_action(
                identity,
                body,
                "/v1/resource/start",
                "start_resource",
                "start requested",
            ),
            ("POST", "/api/resource/stop") => self.proxy_resource_action(
                identity,
                body,
                "/v1/resource/stop",
                "stop_resource",
                "stop requested",
            ),
            ("POST", "/api/announce") => {
                let Some(msg) = parse_json_str(body, "message")
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty() && s.len() <= 256)
                else {
                    return build_json_response(
                        400,
                        r#"{"error":"announcement message must be 1..=256 characters"}"#,
                    );
                };
                let payload = format!(r#"{{"message":"{}"}}"#, escape_json_str(&msg));
                let delivered = match upstream_http_request(
                    &self.config.api_url,
                    DEFAULT_API_PORT,
                    "POST",
                    "/v1/announce",
                    Some(&self.config.api_token),
                    Some(&payload),
                ) {
                    Ok((200, _)) => "upstream",
                    Ok((404, _)) => "panel_audit",
                    Ok((status, _)) => {
                        return build_json_response(
                            status,
                            &format!(r#"{{"ok":false,"error":"upstream returned HTTP {status}"}}"#),
                        );
                    }
                    Err(e) => {
                        return build_json_response(
                            502,
                            &format!(
                                r#"{{"ok":false,"error":"admin API unreachable: {}"}}"#,
                                escape_json_str(&e.to_string())
                            ),
                        );
                    }
                };
                self.audit.record_as(actor, role, "announce", "all", &msg);
                build_json_response(
                    200,
                    &format!(
                        r#"{{"ok":true,"delivered":"{}","message":"{}"}}"#,
                        delivered,
                        escape_json_str(&msg)
                    ),
                )
            }
            ("GET", "/api/audit") => {
                let limit = query
                    .and_then(|q| parse_query_u64_param(q, "limit"))
                    .unwrap_or(100)
                    .clamp(1, 500) as usize;
                let q_str = query.and_then(|q| parse_query_str_param(q, "q"));
                let action = query.and_then(|q| parse_query_str_param(q, "action"));
                let actor_q = query.and_then(|q| parse_query_str_param(q, "actor"));
                let upstream = upstream_http_request(
                    &self.config.api_url,
                    DEFAULT_API_PORT,
                    "GET",
                    "/v1/audit?limit=500",
                    Some(&self.config.api_token),
                    None,
                );
                let entries = self.audit.collect_filtered(
                    self.config.audit_log_path.as_deref(),
                    match &upstream {
                        Ok((200, body)) => Some(body.as_str()),
                        _ => None,
                    },
                    limit,
                    q_str.as_deref(),
                    action.as_deref(),
                    actor_q.as_deref(),
                );
                build_json_response(200, &encode_audit_json(&entries))
            }
            ("GET", "/api/bans") => self.proxy_admin_api("GET", "/v1/bans", None),
            ("POST", "/api/unban") => {
                let target = parse_json_str(body, "target")
                    .or_else(|| parse_json_str(body, "identity_id"))
                    .or_else(|| parse_json_str(body, "ip"))
                    .map(|s| s.trim().to_owned())
                    .filter(|s| {
                        !s.is_empty() && s.len() <= 128 && !s.chars().any(|c| c.is_control())
                    });
                let Some(target) = target else {
                    return build_json_response(400, r#"{"error":"missing valid unban target"}"#);
                };
                let payload = format!(
                    r#"{{"target":"{}","actor":"{}"}}"#,
                    escape_json_str(&target),
                    escape_json_str(actor)
                );
                let resp = self.proxy_admin_api("POST", "/v1/unban", Some(&payload));
                self.audit
                    .record_as(actor, role, "unban", &target, "unban requested");
                resp
            }
            ("POST", "/api/console") => {
                let command = parse_json_str(body, "command")
                    .or_else(|| parse_json_str(body, "cmd"))
                    .map(|s| s.trim().to_owned())
                    .filter(|s| {
                        !s.is_empty() && s.len() <= 512 && !s.chars().any(|c| c.is_control())
                    });
                let Some(command) = command else {
                    return build_json_response(
                        400,
                        r#"{"error":"console command must be 1..=512 printable characters"}"#,
                    );
                };
                let payload = format!(r#"{{"command":"{}"}}"#, escape_json_str(&command));
                let resp = self.proxy_admin_api("POST", "/v1/console", Some(&payload));
                self.audit
                    .record_as(actor, role, "console", "server", "console command");
                resp
            }
            ("GET", "/api/switches") => self.proxy_admin_api("GET", "/v1/switches", None),
            ("POST", "/api/switches") => self.handle_switches_update(identity, body),
            ("GET", "/api/loading-screen") => {
                self.proxy_admin_api("GET", "/v1/loading-screen", None)
            }
            ("POST", "/api/loading-screen") => {
                let resp = self.proxy_admin_api("POST", "/v1/loading-screen", Some(body));
                self.audit.record_as(
                    actor,
                    role,
                    "loading_screen",
                    "branding",
                    "updated loading screen",
                );
                resp
            }
            ("GET", "/api/whitelist") => self.proxy_admin_api("GET", "/v1/whitelist", None),
            ("POST", "/api/whitelist") => self.handle_whitelist_update(identity, body),
            ("GET", "/api/world") => build_json_response(200, &self.world.to_json()),
            ("POST", "/api/world") => self.handle_world_update(identity, body),
            ("POST", "/api/preset") => self.handle_preset_apply(identity, body),
            ("GET", "/api/schedule") => self.proxy_admin_api("GET", "/v1/schedule", None),
            ("POST", "/api/schedule") => {
                let resp = self.proxy_admin_api("POST", "/v1/schedule", Some(body));
                self.audit.record_as(
                    actor,
                    role,
                    "schedule_restart",
                    "server",
                    "updated schedule",
                );
                resp
            }
            ("GET", "/api/supervisor") => self.proxy_admin_api("GET", "/v1/supervisor", None),
            ("POST", "/api/supervisor") => {
                let resp = self.proxy_admin_api("POST", "/v1/supervisor", Some(body));
                self.audit.record_as(
                    actor,
                    role,
                    "supervisor_config",
                    "supervisor",
                    "updated supervisor policy",
                );
                resp
            }
            ("POST", "/api/backup") => {
                let resp = self.proxy_admin_api("POST", "/v1/backup", None);
                self.audit
                    .record_as(actor, role, "backup", "sqlite", "hot backup requested");
                resp
            }
            ("GET", "/api/admins") => self.handle_list_admins(),
            ("POST", "/api/admins") => self.handle_upsert_admin(identity, body),
            ("POST", "/api/admins/delete") => self.handle_delete_admin(identity, body),
            ("GET", "/api/masterlist") => self.handle_masterlist_status(),
            _ => build_json_response(404, r#"{"error":"not found"}"#),
        }
    }

    fn handle_list_admins(&self) -> Vec<u8> {
        let accounts = self.auth.list_accounts();
        let mut out = String::from("[");
        for (i, acc) in accounts.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                r#"{{"username":"{}","role":"{}","created_unix_secs":{},"builtin":{}}}"#,
                escape_json_str(&acc.username),
                acc.role.as_str(),
                acc.created_unix_secs,
                acc.builtin,
            ));
        }
        out.push(']');
        build_json_response(200, &out)
    }

    fn handle_upsert_admin(&mut self, identity: &AdminIdentity, body: &str) -> Vec<u8> {
        let Some(username) = parse_json_str(body, "username") else {
            return build_json_response(400, r#"{"error":"missing username"}"#);
        };
        let Some(role_str) = parse_json_str(body, "role") else {
            return build_json_response(400, r#"{"error":"missing role"}"#);
        };
        let Some(role) = AdminRole::parse_role(&role_str) else {
            return build_json_response(
                400,
                r#"{"error":"role must be superadmin, admin, moderator, or viewer"}"#,
            );
        };
        let Some(token) = parse_json_str(body, "token") else {
            return build_json_response(400, r#"{"error":"missing account token"}"#);
        };
        match self.auth.upsert_account(&username, role, &token) {
            Ok(info) => {
                self.audit.record_as(
                    &identity.username,
                    identity.role.as_str(),
                    "upsert_admin",
                    &info.username,
                    &format!("role={}", info.role.as_str()),
                );
                build_json_response(
                    200,
                    &format!(
                        r#"{{"ok":true,"username":"{}","role":"{}"}}"#,
                        escape_json_str(&info.username),
                        info.role.as_str()
                    ),
                )
            }
            Err(err) => build_json_response(
                if err == "could not save panel accounts" {
                    500
                } else {
                    400
                },
                &format!(r#"{{"error":"{}"}}"#, escape_json_str(err)),
            ),
        }
    }

    fn handle_delete_admin(&mut self, identity: &AdminIdentity, body: &str) -> Vec<u8> {
        let Some(username) = parse_json_str(body, "username")
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
        else {
            return build_json_response(400, r#"{"error":"missing username"}"#);
        };
        if username == "owner" {
            return build_json_response(400, r#"{"error":"cannot delete built-in owner account"}"#);
        }
        let removed = match self.auth.delete_account(&username) {
            Ok(removed) => removed,
            Err(_) => {
                return build_json_response(500, r#"{"error":"could not save panel accounts"}"#);
            }
        };
        if removed {
            self.audit.record_as(
                &identity.username,
                identity.role.as_str(),
                "delete_admin",
                &username,
                "removed=true",
            );
            build_json_response(
                200,
                &format!(
                    r#"{{"ok":true,"username":"{}","removed":true}}"#,
                    escape_json_str(&username)
                ),
            )
        } else {
            build_json_response(404, r#"{"error":"admin account not found"}"#)
        }
    }

    fn handle_switches_update(&mut self, identity: &AdminIdentity, body: &str) -> Vec<u8> {
        const ALLOWED_SWITCHES: &[&str] = &[
            "disable_wanted",
            "server_controls_time_weather",
            "server_controls_population",
            "disable_sp_economy",
            "server_controls_respawn",
            "disable_sp_criminal_profile",
            "disable_sp_story_hud",
        ];

        let mut pairs = Vec::new();
        let mut summary = Vec::new();
        for &key in ALLOWED_SWITCHES {
            if let Some(val) = parse_json_bool(body, key) {
                pairs.push(format!(r#""{key}":{val}"#));
                summary.push(format!("{key}={val}"));
            }
        }
        if pairs.is_empty() {
            return build_json_response(
                400,
                r#"{"error":"at least one valid boolean SpDisableSwitches field is required"}"#,
            );
        }
        let payload = format!("{{{}}}", pairs.join(","));
        let resp = self.proxy_admin_api("POST", "/v1/switches", Some(&payload));
        self.audit.record_as(
            &identity.username,
            identity.role.as_str(),
            "switches",
            "policy",
            &summary.join(", "),
        );
        resp
    }

    fn handle_whitelist_update(&mut self, identity: &AdminIdentity, body: &str) -> Vec<u8> {
        let mut fields = Vec::new();
        let mut summary = Vec::new();
        let mut target = "mode".to_owned();

        if let Some(enabled) = parse_json_bool(body, "whitelist_only") {
            fields.push(format!(r#""whitelist_only":{enabled}"#));
            summary.push(format!("whitelist_only={enabled}"));
        }

        let valid_id = |raw: String| -> Option<String> {
            let s = raw.trim().to_owned();
            if !s.is_empty()
                && s.len() <= 128
                && !s.chars().any(|c| c.is_control() || c.is_whitespace())
            {
                Some(s)
            } else {
                None
            }
        };

        if let Some(action_raw) = parse_json_str(body, "action") {
            let action = action_raw.trim().to_ascii_lowercase();
            match action.as_str() {
                "add" | "remove" => {
                    let Some(id) = parse_json_str(body, "identity_id")
                        .or_else(|| parse_json_str(body, "id"))
                        .and_then(valid_id)
                    else {
                        return build_json_response(
                            400,
                            r#"{"error":"valid identity_id (e.g. cta:...) is required"}"#,
                        );
                    };
                    let escaped = escape_json_str(&id);
                    if action == "add" {
                        fields.push(format!(r#""add":"{escaped}""#));
                    } else {
                        fields.push(format!(r#""remove":"{escaped}""#));
                    }
                    target = id;
                    summary.push(format!("action={action}"));
                }
                _ => {
                    return build_json_response(
                        400,
                        r#"{"error":"whitelist action must be 'add' or 'remove'"}"#,
                    );
                }
            }
        } else {
            if let Some(id) = parse_json_str(body, "add").and_then(valid_id) {
                fields.push(format!(r#""add":"{}""#, escape_json_str(&id)));
                target = id;
                summary.push("action=add".to_owned());
            }
            if let Some(id) = parse_json_str(body, "remove").and_then(valid_id) {
                fields.push(format!(r#""remove":"{}""#, escape_json_str(&id)));
                target = id;
                summary.push("action=remove".to_owned());
            }
        }

        if fields.is_empty() {
            return build_json_response(
                400,
                r#"{"error":"provide whitelist_only boolean or action (add/remove) + identity_id"}"#,
            );
        }

        let payload = format!("{{{}}}", fields.join(","));
        let resp = self.proxy_admin_api("POST", "/v1/whitelist", Some(&payload));
        self.audit.record_as(
            &identity.username,
            identity.role.as_str(),
            "whitelist",
            &target,
            &summary.join(", "),
        );
        resp
    }

    fn handle_world_update(&mut self, identity: &AdminIdentity, body: &str) -> Vec<u8> {
        let mut changed = false;
        if let Some(v) = parse_json_u16(body, "traffic_density") {
            self.world.traffic_density = (v.min(100)) as u8;
            changed = true;
        }
        if let Some(v) = parse_json_u16(body, "ped_density") {
            self.world.ped_density = (v.min(100)) as u8;
            changed = true;
        }
        if let Some(v) = parse_json_bool(body, "pvp_friendly_fire") {
            self.world.pvp_friendly_fire = v;
            changed = true;
        }
        if let Some(v) = parse_json_bool(body, "clock_frozen") {
            self.world.clock_frozen = v;
            changed = true;
        }
        let mut time_changed = false;
        if let Some(h) = parse_json_u16(body, "hour") {
            self.world.hour = (h % 24) as u8;
            changed = true;
            time_changed = true;
        }
        if let Some(m) = parse_json_u16(body, "minute") {
            self.world.minute = (m % 60) as u8;
            changed = true;
            time_changed = true;
        }
        let mut weather_changed = false;
        if let Some(w) = parse_json_str(body, "weather") {
            let upper = w.trim().to_ascii_uppercase();
            if is_valid_weather(&upper) {
                self.world.weather = upper;
                changed = true;
                weather_changed = true;
            } else {
                return build_json_response(400, r#"{"error":"invalid weather value"}"#);
            }
        }
        if !changed {
            return build_json_response(
                400,
                r#"{"error":"no valid world control fields provided"}"#,
            );
        }

        // Best-effort sync to upstream server switches & console without failing offline tests.
        let pop_override = self.world.traffic_density < 100 || self.world.ped_density < 100;
        let sw_payload = format!(
            r#"{{"server_controls_population":{pop_override},"server_controls_time_weather":true}}"#
        );
        let _ = upstream_http_request(
            &self.config.api_url,
            DEFAULT_API_PORT,
            "POST",
            "/v1/switches",
            Some(&self.config.api_token),
            Some(&sw_payload),
        );
        if time_changed {
            let cmd = format!(
                r#"{{"command":"time {} {}"}}"#,
                self.world.hour, self.world.minute
            );
            let _ = upstream_http_request(
                &self.config.api_url,
                DEFAULT_API_PORT,
                "POST",
                "/v1/console",
                Some(&self.config.api_token),
                Some(&cmd),
            );
        }
        if weather_changed {
            let cmd = format!(r#"{{"command":"weather {}"}}"#, self.world.weather);
            let _ = upstream_http_request(
                &self.config.api_url,
                DEFAULT_API_PORT,
                "POST",
                "/v1/console",
                Some(&self.config.api_token),
                Some(&cmd),
            );
        }
        self.world.active_preset = "custom".to_owned();
        self.audit.record_as(
            &identity.username,
            identity.role.as_str(),
            "world_policy",
            "world",
            &format!(
                "traffic={}%, ped={}%, pvp={}, freeze_clock={}, {:02}:{:02} {}",
                self.world.traffic_density,
                self.world.ped_density,
                self.world.pvp_friendly_fire,
                self.world.clock_frozen,
                self.world.hour,
                self.world.minute,
                self.world.weather
            ),
        );
        build_json_response(200, &self.world.to_json())
    }

    fn handle_preset_apply(&mut self, identity: &AdminIdentity, body: &str) -> Vec<u8> {
        let preset = parse_json_str(body, "preset")
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();

        // A separate field lets older servers reject this instead of doing a live switch.
        if let Some(starter) = parse_json_str(body, "starter") {
            if !preset.is_empty()
                || !matches!(
                    starter.as_str(),
                    "rp_starter" | "freeroam" | "blank_sandbox"
                )
            {
                return build_json_response(400, r#"{"error":"Choose one startup mode"}"#);
            }
            let payload = format!(r#"{{"starter":"{starter}"}}"#);
            let result = self.proxy_admin_api("POST", "/v1/setup", Some(&payload));
            self.audit
                .record("stage_starter", &starter, "next server start");
            return result;
        }

        let (sw_payload, to_start, to_stop, next_world): (
            &str,
            &[&str],
            &[&str],
            WorldControlState,
        ) = match preset.as_str() {
            "rp_starter" => (
                r#"{"disable_wanted":false,"server_controls_time_weather":true,"server_controls_population":false,"disable_sp_economy":true,"server_controls_respawn":true,"disable_sp_criminal_profile":true,"disable_sp_story_hud":true}"#,
                OPTIONAL_ADDON_RESOURCES,
                &[],
                WorldControlState {
                    active_preset: "rp_starter".to_owned(),
                    traffic_density: 100,
                    ped_density: 100,
                    pvp_friendly_fire: true,
                    clock_frozen: false,
                    hour: 12,
                    minute: 0,
                    weather: "CLEAR".to_owned(),
                },
            ),
            "freeroam" => (
                r#"{"disable_wanted":false,"server_controls_time_weather":true,"server_controls_population":false,"disable_sp_economy":false,"server_controls_respawn":true,"disable_sp_criminal_profile":true,"disable_sp_story_hud":true}"#,
                &[
                    "americasm-lib",
                    "americasm-permissions",
                    "americasm-chat",
                    "americasm-vehicles",
                    "americasm-spawnmanager",
                    "americasm-voice-ui",
                    "americasm-admin-menu",
                    "americasm-resmon",
                    "americasm-queue",
                ],
                &[
                    "americasm-character-creator",
                    "americasm-economy",
                    "americasm-shops",
                    "americasm-inventory",
                    "americasm-jobs-starter",
                    "americasm-garage",
                    "americasm-death-respawn",
                ],
                WorldControlState {
                    active_preset: "freeroam".to_owned(),
                    traffic_density: 100,
                    ped_density: 100,
                    pvp_friendly_fire: true,
                    clock_frozen: false,
                    hour: 14,
                    minute: 0,
                    weather: "EXTRASUNNY".to_owned(),
                },
            ),
            "blank_sandbox" => (
                r#"{"disable_wanted":true,"server_controls_time_weather":true,"server_controls_population":true,"disable_sp_economy":true,"server_controls_respawn":false,"disable_sp_criminal_profile":true,"disable_sp_story_hud":true}"#,
                &[],
                OPTIONAL_ADDON_RESOURCES,
                WorldControlState {
                    active_preset: "blank_sandbox".to_owned(),
                    traffic_density: 0,
                    ped_density: 0,
                    pvp_friendly_fire: false,
                    clock_frozen: true,
                    hour: 12,
                    minute: 0,
                    weather: "CLEAR".to_owned(),
                },
            ),
            _ => {
                return build_json_response(
                    400,
                    r#"{"error":"invalid preset (expected rp_starter, freeroam, or blank_sandbox)"}"#,
                );
            }
        };

        let deadline = Instant::now() + PRESET_AGGREGATE_DEADLINE;
        let step_timeout = |deadline: Instant| -> Option<Duration> {
            let rem = deadline.checked_duration_since(Instant::now())?;
            if rem.is_zero() {
                None
            } else {
                Some(rem.min(PRESET_STEP_TIMEOUT))
            }
        };

        let switches_ok = step_timeout(deadline).is_some_and(|t| {
            matches!(
                upstream_http_request_with_timeout(
                    &self.config.api_url,
                    DEFAULT_API_PORT,
                    "POST",
                    "/v1/switches",
                    Some(&self.config.api_token),
                    Some(sw_payload),
                    t,
                ),
                Ok((200, _))
            )
        });

        let mut started = Vec::new();
        for &res in to_start {
            let Some(t) = step_timeout(deadline) else {
                break;
            };
            let payload = format!(r#"{{"resource":"{res}"}}"#);
            if matches!(
                upstream_http_request_with_timeout(
                    &self.config.api_url,
                    DEFAULT_API_PORT,
                    "POST",
                    "/v1/resource/start",
                    Some(&self.config.api_token),
                    Some(&payload),
                    t,
                ),
                Ok((200, _))
            ) {
                started.push(format!(r#""{res}""#));
            }
        }

        let mut stopped = Vec::new();
        for &res in to_stop {
            let Some(t) = step_timeout(deadline) else {
                break;
            };
            let payload = format!(r#"{{"resource":"{res}"}}"#);
            if matches!(
                upstream_http_request_with_timeout(
                    &self.config.api_url,
                    DEFAULT_API_PORT,
                    "POST",
                    "/v1/resource/stop",
                    Some(&self.config.api_token),
                    Some(&payload),
                    t,
                ),
                Ok((200, _))
            ) {
                stopped.push(format!(r#""{res}""#));
            }
        }

        if !switches_ok && started.is_empty() && stopped.is_empty() {
            return build_json_response(
                502,
                r#"{"ok":false,"error":"upstream admin API unreachable while applying preset"}"#,
            );
        }

        self.world = next_world;
        let verified =
            switches_ok && started.len() == to_start.len() && stopped.len() == to_stop.len();
        self.audit.record_as(
            &identity.username,
            identity.role.as_str(),
            "apply_preset",
            &preset,
            &format!(
                "verified={verified} started={} stopped={}",
                started.len(),
                stopped.len()
            ),
        );
        build_json_response(
            200,
            &format!(
                r#"{{"ok":true,"preset":"{}","verified":{},"switches_applied":{},"resources_started":[{}],"resources_stopped":[{}],"world":{}}}"#,
                escape_json_str(&preset),
                verified,
                switches_ok,
                started.join(","),
                stopped.join(","),
                self.world.to_json()
            ),
        )
    }

    fn proxy_resource_action(
        &mut self,
        identity: &AdminIdentity,
        body: &str,
        upstream_path: &str,
        audit_action: &str,
        audit_detail: &str,
    ) -> Vec<u8> {
        let Some(res) = parse_json_str(body, "resource").filter(|s| is_valid_resource_name(s))
        else {
            return build_json_response(400, r#"{"error":"invalid resource name"}"#);
        };
        let payload = format!(r#"{{"resource":"{}"}}"#, escape_json_str(&res));
        let resp = self.proxy_admin_api("POST", upstream_path, Some(&payload));
        self.audit.record_as(
            &identity.username,
            identity.role.as_str(),
            audit_action,
            &res,
            audit_detail,
        );
        resp
    }

    fn proxy_admin_api(&self, method: &str, upstream_path: &str, body: Option<&str>) -> Vec<u8> {
        match upstream_http_request(
            &self.config.api_url,
            DEFAULT_API_PORT,
            method,
            upstream_path,
            Some(&self.config.api_token),
            body,
        ) {
            Ok((status, resp_body)) => {
                let safe_body = if resp_body.trim().is_empty() {
                    "{}".to_owned()
                } else if upstream_path.starts_with("/v1/logs?") {
                    redact_secrets(&resp_body)
                } else {
                    resp_body
                };
                build_json_response(status, &safe_body)
            }
            Err(err) => build_json_response(
                502,
                &format!(
                    r#"{{"error":"upstream admin API unreachable","detail":"{}"}}"#,
                    escape_json_str(&err.to_string())
                ),
            ),
        }
    }

    fn handle_masterlist_status(&self) -> Vec<u8> {
        let Some(url) = self.config.masterlist_url.as_deref() else {
            return build_json_response(
                200,
                r#"{"configured":false,"url":"","online":false,"servers":0}"#,
            );
        };
        let health =
            upstream_http_request(url, DEFAULT_MASTERLIST_PORT, "GET", "/health", None, None);
        match health {
            Ok((200, body)) => {
                let servers = crate::http::parse_json_u64(&body, "servers").unwrap_or(0);
                build_json_response(
                    200,
                    &format!(
                        r#"{{"configured":true,"url":"{}","online":true,"servers":{}}}"#,
                        escape_json_str(url),
                        servers
                    ),
                )
            }
            Ok((status, _)) => build_json_response(
                200,
                &format!(
                    r#"{{"configured":true,"url":"{}","online":false,"servers":0,"http_status":{}}}"#,
                    escape_json_str(url),
                    status
                ),
            ),
            Err(_) => build_json_response(
                200,
                &format!(
                    r#"{{"configured":true,"url":"{}","online":false,"servers":0}}"#,
                    escape_json_str(url)
                ),
            ),
        }
    }
}

fn is_valid_weather(w: &str) -> bool {
    matches!(
        w,
        "EXTRASUNNY"
            | "CLEAR"
            | "CLOUDS"
            | "SMOG"
            | "FOGGY"
            | "OVERCAST"
            | "RAIN"
            | "THUNDER"
            | "CLEARING"
            | "NEUTRAL"
    )
}

/// Rejects `Transfer-Encoding` and duplicate/non-numeric `Content-Length` headers (`SEC-26`).
fn validate_framing_headers(headers: &str) -> Result<(), &'static str> {
    let mut seen_cl = false;
    for line in headers.lines().skip(1) {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if key.eq_ignore_ascii_case("transfer-encoding") {
            return Err("Transfer-Encoding is forbidden");
        }
        if key.eq_ignore_ascii_case("content-length") {
            if seen_cl {
                return Err("duplicate Content-Length header");
            }
            if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                return Err("malformed Content-Length header");
            }
            seen_cl = true;
        }
    }
    Ok(())
}

/// Keep unclassified routes owner-only until explicitly reviewed.
pub fn required_role_for_route(method: &str, path: &str) -> AdminRole {
    match (method, path) {
        (
            "GET",
            "/api/session"
            | "/api/status"
            | "/api/players"
            | "/api/resources"
            | "/api/resmon"
            | "/api/world"
            | "/api/masterlist"
            | "/api/loading-screen"
            | "/api/switches"
            | "/api/schedule"
            | "/api/supervisor"
            | "/api/players/history",
        ) => AdminRole::Viewer,
        ("GET", "/api/bans")
        | ("POST", "/api/kick" | "/api/ban" | "/api/unban" | "/api/warn" | "/api/announce") => {
            AdminRole::Moderator
        }
        ("GET", "/api/whitelist" | "/api/logs" | "/api/audit")
        | (
            "POST",
            "/api/resource/start"
            | "/api/resource/stop"
            | "/api/resource/restart"
            | "/api/backup"
            | "/api/schedule"
            | "/api/supervisor"
            | "/api/switches"
            | "/api/loading-screen"
            | "/api/whitelist"
            | "/api/world"
            | "/api/preset",
        ) => AdminRole::Admin,
        _ => AdminRole::Superadmin,
    }
}

fn parse_query_str_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            let trimmed = v.trim();
            if !trimmed.is_empty() && trimmed.len() <= 256 {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn parse_query_u64_param(query: &str, key: &str) -> Option<u64> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return v.trim().parse::<u64>().ok();
        }
    }
    None
}

/// Non-empty value of `key` limited to log-filter characters, so it is safe to forward verbatim.
fn parse_query_log_filter(query: &str, key: &str) -> Option<String> {
    let (_, v) = query
        .split('&')
        .filter_map(|p| p.split_once('='))
        .find(|(k, _)| *k == key)?;
    let v: String = v
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '.' | '-'))
        .take(64)
        .collect();
    (!v.is_empty()).then_some(v)
}

fn has_json_content_type(headers: &str) -> bool {
    let mut found = false;
    for line in headers.lines().skip(1) {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("content-type") {
            if found {
                return false;
            }
            let mime = v.split(';').next().unwrap_or("").trim();
            if !mime.eq_ignore_ascii_case("application/json") {
                return false;
            }
            found = true;
        }
    }
    found
}
