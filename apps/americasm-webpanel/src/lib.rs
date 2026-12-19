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
pub mod authz_features_routes;
pub mod http;
pub mod map_markers_routes;
pub mod ops_features_routes;
pub mod rules_routes;
pub mod whitelist_routes;

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::audit::{AuditBuffer, encode_audit_json, redact_secrets};
pub use crate::auth::{AdminIdentity, AdminRole, read_token_file};
use crate::auth::{
    AuthManager, SESSION_COOKIE_NAME, SESSION_TTL, ct_eq_32, extract_bearer_token,
    extract_session_cookie,
};
use crate::http::{
    build_binary_http_response, build_http_response, build_json_response,
    build_json_response_with_headers, escape_json_str, has_json_field, is_valid_resource_name,
    parse_content_length, parse_json_bool, parse_json_str, parse_json_u16, upstream_http_request,
    upstream_http_request_with_headers, upstream_http_request_with_headers_and_timeout,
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
    /// Optional delegation secret authenticating `X-AmericasM-*` headers to `americasm-server`
    /// (`X-AmericasM-Delegation-Token`). Auto-loaded from `AMERICASM_WEBPANEL_DELEGATION_TOKEN`.
    pub delegation_token: Option<String>,
    /// Reverse proxies (IP or CIDR) whose client-address header is believed. Behind a proxy
    /// every visitor otherwise shares the proxy's address, so one stranger's wrong tokens would
    /// lock the real admin out. Loaded from `AMERICASM_WEBPANEL_TRUSTED_PROXIES`.
    pub trusted_proxies: Vec<(IpAddr, u8)>,
}

/// Parses a comma-separated list of IPs and CIDRs (`172.16.0.0/12, ::1`); bad entries are skipped.
pub fn parse_trusted_proxies(raw: &str) -> Vec<(IpAddr, u8)> {
    raw.split(',')
        .filter_map(|item| {
            let item = item.trim();
            let (addr, bits) = match item.split_once('/') {
                Some((a, b)) => (a.trim(), Some(b.trim().parse::<u8>().ok()?)),
                None => (item, None),
            };
            let ip = canonical_ip(addr.parse::<IpAddr>().ok()?);
            let max = if ip.is_ipv4() { 32 } else { 128 };
            let bits = bits.unwrap_or(max);
            (bits <= max).then_some((ip, bits))
        })
        .collect()
}

fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

fn ip_in_net(ip: IpAddr, (net, bits): (IpAddr, u8)) -> bool {
    match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(n)) => {
            let mask = if bits == 0 { 0 } else { u32::MAX << (32 - u32::from(bits)) };
            u32::from(a) & mask == u32::from(n) & mask
        }
        (IpAddr::V6(a), IpAddr::V6(n)) => {
            let mask = if bits == 0 { 0 } else { u128::MAX << (128 - u32::from(bits)) };
            u128::from(a) & mask == u128::from(n) & mask
        }
        _ => false,
    }
}

/// The address rate limits and the login lockout count against. For a trusted proxy that is
/// the `X-AmericasM-Client-IP` it set (the same header the site's proxy already sets for the
/// Scripts service), else the last `X-Forwarded-For` entry; for anyone else the TCP peer.
pub fn resolve_client_ip(peer: IpAddr, raw: &[u8], trusted: &[(IpAddr, u8)]) -> IpAddr {
    let peer = canonical_ip(peer);
    if !trusted.iter().any(|&net| ip_in_net(peer, net)) {
        return peer;
    }
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(raw.len());
    let Ok(headers) = std::str::from_utf8(&raw[..end]) else {
        return peer;
    };
    let parse = |v: &str| v.trim().trim_matches(['[', ']']).parse::<IpAddr>().ok();
    if let Some(ip) = extract_request_header(headers, "x-americasm-client-ip").and_then(parse) {
        return canonical_ip(ip);
    }
    headers
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .filter(|(k, _)| k.trim().eq_ignore_ascii_case("x-forwarded-for"))
        .last()
        .and_then(|(_, v)| v.rsplit(',').next().and_then(parse))
        .map_or(peer, canonical_ip)
}

impl WebPanelConfig {
    pub fn new(api_url: impl Into<String>, api_token: impl Into<String>) -> Self {
        let token = api_token.into();
        let delegation_token = std::env::var("AMERICASM_WEBPANEL_DELEGATION_TOKEN")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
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
            delegation_token,
            trusted_proxies: std::env::var("AMERICASM_WEBPANEL_TRUSTED_PROXIES")
                .map(|raw| parse_trusted_proxies(&raw))
                .unwrap_or_default(),
        }
    }

    /// Builder helper to configure a dedicated `X-AmericasM-Delegation-Token` shared with `americasm-server`.
    pub fn with_delegation_token(mut self, tok: impl Into<String>) -> Self {
        let trimmed = tok.into().trim().to_owned();
        self.delegation_token = (!trimmed.is_empty()).then_some(trimmed);
        self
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

    fn reconcile_from_json(&mut self, body: &str) {
        if let Some(v) = parse_json_u16(body, "traffic_density").filter(|&v| v <= 100) {
            self.traffic_density = v as u8;
        }
        if let Some(v) = parse_json_u16(body, "ped_density").filter(|&v| v <= 100) {
            self.ped_density = v as u8;
        }
        if let Some(v) = parse_json_bool(body, "pvp_friendly_fire") {
            self.pvp_friendly_fire = v;
        }
        if let Some(v) = parse_json_bool(body, "clock_frozen") {
            self.clock_frozen = v;
        }
        if let Some(h) = parse_json_u16(body, "clock_hour")
            .or_else(|| parse_json_u16(body, "hour"))
            .filter(|&h| h <= 23)
        {
            self.hour = h as u8;
        }
        if let Some(m) = parse_json_u16(body, "clock_minute")
            .or_else(|| parse_json_u16(body, "minute"))
            .filter(|&m| m <= 59)
        {
            self.minute = m as u8;
        }
        if let Some(w) = parse_json_str(body, "weather") {
            let upper = w.trim().to_ascii_uppercase();
            if is_valid_weather(&upper) {
                self.weather = upper;
            }
        }
    }

    fn to_json_with_sync(
        &self,
        synced: bool,
        upstream_supported: bool,
        partial: bool,
        unsupported_fields: &[&str],
        warning: Option<&str>,
    ) -> String {
        let unsupported_json: String = unsupported_fields
            .iter()
            .map(|f| format!(r#""{}""#, escape_json_str(f)))
            .collect::<Vec<_>>()
            .join(",");
        let warning_field = match warning {
            Some(msg) => format!(r#","warning":"{}""#, escape_json_str(msg)),
            None => String::new(),
        };
        format!(
            r#"{{"active_preset":"{}","traffic_density":{},"ped_density":{},"pvp_friendly_fire":{},"clock_frozen":{},"hour":{},"minute":{},"weather":"{}","synced":{},"upstream_supported":{},"partial":{},"unsupported_fields":[{}]{}}}"#,
            escape_json_str(&self.active_preset),
            self.traffic_density,
            self.ped_density,
            self.pvp_friendly_fire,
            self.clock_frozen,
            self.hour,
            self.minute,
            escape_json_str(&self.weather),
            synced,
            upstream_supported,
            partial,
            unsupported_json,
            warning_field,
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
    authz_features: authz_features_routes::AuthzFeaturesState,
    active_upstream_headers: Vec<(&'static str, String)>,
    /// Ephemeral in-memory vault holding pending `modify_admin_account` plaintext tokens keyed by
    /// opaque CSPRNG `secret_ref` alongside their domain-separated BLAKE3 digest, so plaintext
    /// tokens NEVER enter F18 approval proposals, JSON API responses, or disk stores (`SEC-HIGH-08`).
    pending_account_secrets: HashMap<String, (String, [u8; 32])>,
    /// Tracks the last authoritative `/v1/approvals/policy` enabled state so upstream stalls fail closed.
    last_known_upstream_policy_enabled: Option<bool>,
    clock_override: Option<u64>,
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
            authz_features: authz_features_routes::AuthzFeaturesState::new(),
            active_upstream_headers: Vec::new(),
            pending_account_secrets: HashMap::new(),
            last_known_upstream_policy_enabled: None,
            clock_override: None,
            pending: Vec::with_capacity(MAX_PENDING_CONNS),
        })
    }

    /// Overrides the UTC wall clock used by F18/F20 approval & temp-shift checks (deterministic test helper).
    pub fn set_clock_override(&mut self, now_unix: Option<u64>) {
        self.clock_override = now_unix;
    }

    /// Mutable access to F18/F20 authorization feature state (e.g. registering identity aliases).
    pub fn authz_features_mut(&mut self) -> &mut authz_features_routes::AuthzFeaturesState {
        &mut self.authz_features
    }

    /// Processes a single raw HTTP/1.1 request in-process without opening a client TCP socket.
    pub fn dispatch_in_process(&mut self, raw: &[u8], ip: IpAddr, now: Instant) -> Vec<u8> {
        let ip = resolve_client_ip(ip, raw, &self.config.trusted_proxies);
        self.dispatch_request(raw, ip, now)
    }

    fn now_unix_secs(&self) -> u64 {
        self.clock_override.unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs())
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
                let ip = resolve_client_ip(
                    self.pending[idx].ip,
                    &self.pending[idx].req_buf,
                    &self.config.trusted_proxies,
                );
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
            ("GET", "/compat_report.js") => {
                return build_http_response(
                    200,
                    "application/javascript; charset=utf-8",
                    include_str!("../web/compat_report.js"),
                    &[],
                );
            }
            ("GET", "/whitelist_apps.js") => {
                return build_http_response(
                    200,
                    "application/javascript; charset=utf-8",
                    whitelist_routes::WHITELIST_APPS_JS,
                    &[],
                );
            }
            ("GET", "/server_rules.js") => {
                return build_http_response(
                    200,
                    "application/javascript; charset=utf-8",
                    rules_routes::SERVER_RULES_JS,
                    &[],
                );
            }
            ("GET", "/ops_features.js") => {
                return build_http_response(
                    200,
                    "application/javascript; charset=utf-8",
                    ops_features_routes::OPS_FEATURES_JS,
                    &[],
                );
            }
            ("GET", "/map_markers.js") => {
                return build_http_response(
                    200,
                    "application/javascript; charset=utf-8",
                    map_markers_routes::MAP_MARKERS_JS,
                    &[],
                );
            }
            ("GET", "/authz_features.js") => {
                return authz_features_routes::serve_authz_features_js();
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
            ("POST", "/api/login") => return self.handle_login(header_str, body_str, ip, now),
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
            let now_unix = self.now_unix_secs();
            let required = required_role_for_route(method, path);
            let required_perm = route_permission_name(method, path);
            // F20 live execution-time UTC recheck WITHOUT requiring logout or rotating the
            // 12-hour `cta_session` cookie. Queries authoritative `americasm-server`
            // `/v1/temp-permissions/check` first (eliminating WebPanel/server split-brain!) and
            // falls back to local `AuthzFeaturesState` only if upstream returns 404/unreachable.
            let (effective_role, upstream_perm_allowed, explicitly_denied, upstream_down) = self
                .query_authoritative_temp_shift(
                    &identity,
                    required,
                    required_perm,
                    now_unix,
                );
            let is_perm_only = authz_features_routes::is_permanent_only_governance_route(method, path);
            let allowed = if explicitly_denied {
                false
            } else if is_perm_only {
                identity.role.allows(required)
            } else {
                effective_role.allows(required) || upstream_perm_allowed
            };
            // Fail closed: the server holds explicit ACE denies the local state cannot see, so a
            // mutating request the local state would allow must not proceed without the
            // authoritative answer. Local denials stay 403 below.
            if allowed && upstream_down && !matches!(method, "GET" | "HEAD") {
                return build_json_response(
                    503,
                    r#"{"error":"authorization service unavailable, try again"}"#,
                );
            }
            if !allowed {
                let reported_role = if is_perm_only {
                    identity.role
                } else {
                    effective_role
                };
                self.audit.record_as(
                    &identity.username,
                    reported_role.as_str(),
                    "rbac_denied",
                    path,
                    &format!(
                        "required={} current={} ace_denied={}",
                        required.as_str(),
                        reported_role.as_str(),
                        explicitly_denied,
                    ),
                );
                return build_json_response(
                    403,
                    &format!(
                        r#"{{"error":"forbidden: insufficient role","required_role":"{}","current_role":"{}"}}"#,
                        required.as_str(),
                        reported_role.as_str()
                    ),
                );
            }
            // Parsers disagree on which duplicate key wins; the panel and server must never
            // see different `action` values in one body.
            if method == "POST" && http::has_duplicate_json_field(body_str, "action") {
                return build_json_response(400, r#"{"error":"duplicate action field"}"#);
            }
            if method == "POST"
                && matches!(path, "/api/approvals/propose" | "/api/approvals/amend")
                && authz_features_routes::checked_proposal_params(body_str).is_err()
            {
                return build_json_response(400, r#"{"error":"invalid proposal params or expected_identity_id"}"#);
            }
            // SEC-HIGH-05: Superadmin-tier F18 actions (`console_command`, `modify_admin_account`,
            // `modify_approval_policy`, `modify_permissions`) MUST require PERMANENT `Superadmin` rank!
            if method == "POST"
                && (path == "/api/approvals/propose" || path == "/api/approvals/amend")
                && parse_json_str(body_str, "action")
                    .is_some_and(|a| authz_features_routes::is_superadmin_approval_action(&a))
                && identity.role < AdminRole::Superadmin
            {
                return build_json_response(
                    403,
                    r#"{"error":"forbidden: permanent superadmin role required for this approval action"}"#,
                );
            }
            let effective_identity = AdminIdentity {
                username: identity.username.clone(),
                role: effective_role,
            };
            let proposal_id_hdr = extract_request_header(header_str, "x-americasm-proposal-id")
                .map(str::to_owned)
                .or_else(|| parse_json_str(body_str, "proposal_id"));
            let account_cred_fp = self.auth.credential_fingerprint_for(&identity.username);
            self.active_upstream_headers = build_actor_upstream_headers(
                &identity,
                effective_role,
                required,
                required_perm,
                bearer,
                session_cookie,
                account_cred_fp,
                proposal_id_hdr.as_deref(),
                self.config.delegation_token.as_deref(),
            );
            // SEC-HIGH-08: Strip plaintext `"token"` out of `modify_admin_account` proposals BEFORE
            // forwarding to upstream or storing locally, replacing it with `(secret_ref, token_blake3)`.
            let sanitized_authz_body = self.scrub_modify_admin_account_secret(method, path, body_str);
            let effective_body = sanitized_authz_body.as_deref().unwrap_or(body_str);
            let before = self.audit.sequence();
            // 1. F18 & F20 routes: proxy to authoritative `americasm-server` `/v1/approvals/*` &
            //    `/v1/temp-permissions/*` first so WebPanel & game server share ONE source of truth!
            let authz_identity = if is_perm_only {
                &identity
            } else {
                &effective_identity
            };
            let response = if let Some(resp) = self.try_proxy_authoritative_authz_route(
                authz_identity,
                method,
                path,
                effective_body,
            ) {
                resp
            } else if let Some(resp) = {
                let cfg = &self.config;
                let auth = &mut self.auth;
                let world = &mut self.world;
                let audit = &mut self.audit;
                let secrets = &mut self.pending_account_secrets;
                let exec_actor = effective_identity.clone();
                let fwd_hdrs = self.active_upstream_headers.clone();
                self.authz_features.handle_route_with_executor(
                    authz_identity,
                    bearer,
                    session_cookie,
                    audit,
                    method,
                    path,
                    effective_body,
                    now_unix,
                    |action, target, params| {
                        execute_approved_panel_action(
                            cfg,
                            auth,
                            world,
                            secrets,
                            &exec_actor,
                            &fwd_hdrs,
                            action,
                            target,
                            params,
                        )
                    },
                )
            } {
                resp
            } else if let Some(gated_action) =
                authz_features_routes::required_approval_action_for_route(method, path, body_str)
                && let Some(block_resp) = self.enforce_webpanel_approval_gate(
                    &effective_identity,
                    path,
                    gated_action,
                )
            {
                block_resp
            } else if let Some(resp) = {
                let extra: Vec<(&str, &str)> = self
                    .active_upstream_headers
                    .iter()
                    .map(|(k, v)| (*k, v.as_str()))
                    .collect();
                whitelist_routes::handle_route_with_headers(
                    &self.config.api_url,
                    &self.config.api_token,
                    &mut self.audit,
                    &effective_identity,
                    whitelist_routes::WhitelistRouteRequest {
                        method,
                        path,
                        query,
                        body: body_str,
                    },
                    &extra,
                )
            } {
                resp
            } else if let Some(resp) = {
                let extra: Vec<(&str, &str)> = self
                    .active_upstream_headers
                    .iter()
                    .map(|(k, v)| (*k, v.as_str()))
                    .collect();
                rules_routes::handle_rules_api_with_headers(
                    &self.config.api_url,
                    &self.config.api_token,
                    &mut self.audit,
                    &effective_identity,
                    &rules_routes::RulesApiRequest {
                        method,
                        path,
                        query,
                        body: body_str,
                    },
                    &extra,
                )
            } {
                resp
            } else if let Some(resp) = {
                let extra: Vec<(&str, &str)> = self
                    .active_upstream_headers
                    .iter()
                    .map(|(k, v)| (*k, v.as_str()))
                    .collect();
                ops_features_routes::handle_ops_api_with_headers(
                    &self.config,
                    &mut self.audit,
                    &effective_identity,
                    method,
                    path,
                    query,
                    body_str,
                    &extra,
                )
            } {
                resp
            } else if let Some(resp) = {
                let extra: Vec<(&str, &str)> = self
                    .active_upstream_headers
                    .iter()
                    .map(|(k, v)| (*k, v.as_str()))
                    .collect();
                map_markers_routes::handle_map_markers_api_with_headers(
                    &self.config,
                    &mut self.audit,
                    &effective_identity,
                    method,
                    path,
                    body_str,
                    &extra,
                )
            } {
                resp
            } else {
                self.handle_authed_api(
                    &effective_identity,
                    &identity,
                    method,
                    path,
                    query,
                    body_str,
                )
            };
            self.active_upstream_headers.clear();
            self.audit.finish_request(
                before,
                &identity.username,
                effective_role.as_str(),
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

    fn handle_login(&mut self, headers: &str, body: &str, ip: IpAddr, now: Instant) -> Vec<u8> {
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
        let secure_attr = if is_https_request(headers) {
            "; Secure"
        } else {
            ""
        };
        let cookie = format!(
            "{SESSION_COOKIE_NAME}={session_token}; HttpOnly; SameSite=Strict{secure_attr}; Path=/; Max-Age={}",
            SESSION_TTL.as_secs()
        );
        self.audit.record_as(
            &identity.username,
            identity.role.as_str(),
            "panel_login",
            &ip.to_string(),
            "session created",
        );
        let caps_json = encode_capabilities_json(identity.role);
        build_json_response_with_headers(
            200,
            &format!(
                r#"{{"ok":true,"authenticated":true,"username":"{}","role":"{}","capabilities":[{caps_json}]}}"#,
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
        let secure_attr = if is_https_request(headers) {
            "; Secure"
        } else {
            ""
        };
        let clear = format!(
            "{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Strict{secure_attr}; Path=/; Max-Age=0"
        );
        build_json_response_with_headers(200, r#"{"ok":true}"#, &[("Set-Cookie", &clear)])
    }

    fn handle_authed_api(
        &mut self,
        identity: &AdminIdentity,
        permanent_identity: &AdminIdentity,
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
                let temp_elevated = identity.role > permanent_identity.role;
                let caps_json = encode_capabilities_json(identity.role);
                let json = format!(
                    r#"{{"authenticated":true,"username":"{}","role":"{}","permanent_role":"{}","temporary_elevated":{},"capabilities":[{caps_json}],"api_url":"{}","masterlist_url":"{}","security":{{"transport":"LMP2 ChaCha20-Poly1305 AEAD","identity":"Ed25519","csp":"default-src 'self'"}}}}"#,
                    escape_json_str(actor),
                    role,
                    permanent_identity.role.as_str(),
                    temp_elevated,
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
                let Ok(guard) = moderation_guard(body) else {
                    return build_json_response(400, r#"{"error":"invalid expected_identity_id"}"#);
                };
                let Some(pid) = parse_json_u16(body, "player_id").filter(|&id| id > 0) else {
                    return build_json_response(400, r#"{"error":"missing valid player_id"}"#);
                };
                let reason = parse_json_str(body, "reason")
                    .map(|r| r.trim().to_owned())
                    .filter(|r| !r.is_empty())
                    .unwrap_or_else(|| "Kicked via Web Admin Panel".to_owned());
                let payload = format!(
                    r#"{{"player_id":{},"reason":"{}","actor":"{}"{guard}}}"#,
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
                let Ok(guard) = moderation_guard(body) else {
                    return build_json_response(400, r#"{"error":"invalid expected_identity_id"}"#);
                };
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
                    r#"{{"player_id":{pid},"reason":"{}","actor":"{}"{time_field}{guard}}}"#,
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
                let Ok(guard) = moderation_guard(body) else {
                    return build_json_response(400, r#"{"error":"invalid expected_identity_id"}"#);
                };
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
                    r#"{{"player_id":{},"reason":"{}","actor":"{}"{guard}}}"#,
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
                let extra: Vec<(&str, &str)> = self
                    .active_upstream_headers
                    .iter()
                    .map(|(k, v)| (*k, v.as_str()))
                    .collect();
                let delivered = match upstream_http_request_with_headers(
                    &self.config.api_url,
                    DEFAULT_API_PORT,
                    "POST",
                    "/v1/announce",
                    Some(&self.config.api_token),
                    &extra,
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
                let extra: Vec<(&str, &str)> = self
                    .active_upstream_headers
                    .iter()
                    .map(|(k, v)| (*k, v.as_str()))
                    .collect();
                let upstream = upstream_http_request_with_headers(
                    &self.config.api_url,
                    DEFAULT_API_PORT,
                    "GET",
                    "/v1/audit?limit=500",
                    Some(&self.config.api_token),
                    &extra,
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
            ("GET", "/api/world") => self.handle_world_get(),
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
            ("POST", "/api/admins") => self.handle_upsert_admin(permanent_identity, body),
            ("POST", "/api/admins/delete") => self.handle_delete_admin(permanent_identity, body),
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
            "disable_highlight_mode",
            "disable_alarm_highlight",
            "disable_focus_mode",
            "disable_native_weapon_wheel",
            "disable_native_radio_panel",
            "disable_native_phone",
            "disable_open_interiors",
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

    fn handle_world_get(&mut self) -> Vec<u8> {
        let extra: Vec<(&str, &str)> = self
            .active_upstream_headers
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();
        match upstream_http_request_with_headers(
            &self.config.api_url,
            DEFAULT_API_PORT,
            "GET",
            "/v1/world-policy",
            Some(&self.config.api_token),
            &extra,
            None,
        ) {
            Ok((200, resp_body)) => {
                self.world.reconcile_from_json(&resp_body);
                build_json_response(
                    200,
                    &self.world.to_json_with_sync(true, true, false, &[], None),
                )
            }
            Ok((404 | 405 | 501, _)) => build_json_response(
                200,
                &self.world.to_json_with_sync(
                    false,
                    false,
                    false,
                    &[],
                    Some("upstream server does not expose /v1/world-policy; showing cached panel state"),
                ),
            ),
            Ok((status, resp_body)) => {
                let safe_body = if resp_body.trim().is_empty() {
                    r#"{"error":"upstream world-policy request failed"}"#.to_owned()
                } else {
                    resp_body
                };
                build_json_response(status, &safe_body)
            }
            Err(err) => build_json_response(
                502,
                &format!(
                    r#"{{"ok":false,"synced":false,"offline":true,"error":"upstream admin API unreachable","detail":"{}"}}"#,
                    escape_json_str(&err.to_string())
                ),
            ),
        }
    }

    fn handle_world_update(&mut self, identity: &AdminIdentity, body: &str) -> Vec<u8> {
        // Validate every supplied field into a staged copy so a later validation error
        // never retains partial mutations on `self.world`.
        let mut next = self.world.clone();
        let mut patch_fields: Vec<String> = Vec::new();
        let mut unsupported_legacy: Vec<&'static str> = Vec::new();
        let mut time_changed = false;
        let mut weather_changed = false;

        if has_json_field(body, "traffic_density") {
            let Some(v) = parse_json_u16(body, "traffic_density").filter(|&v| v <= 100) else {
                return build_json_response(
                    400,
                    r#"{"error":"invalid traffic_density (expected 0..=100)"}"#,
                );
            };
            next.traffic_density = v as u8;
            patch_fields.push(format!(r#""traffic_density":{}"#, next.traffic_density));
            unsupported_legacy.push("traffic_density");
        }
        if has_json_field(body, "ped_density") {
            let Some(v) = parse_json_u16(body, "ped_density").filter(|&v| v <= 100) else {
                return build_json_response(
                    400,
                    r#"{"error":"invalid ped_density (expected 0..=100)"}"#,
                );
            };
            next.ped_density = v as u8;
            patch_fields.push(format!(r#""ped_density":{}"#, next.ped_density));
            unsupported_legacy.push("ped_density");
        }
        if has_json_field(body, "pvp_friendly_fire") {
            let Some(v) = parse_json_bool(body, "pvp_friendly_fire") else {
                return build_json_response(
                    400,
                    r#"{"error":"invalid pvp_friendly_fire (expected boolean)"}"#,
                );
            };
            next.pvp_friendly_fire = v;
            patch_fields.push(format!(r#""pvp_friendly_fire":{v}"#));
            unsupported_legacy.push("pvp_friendly_fire");
        }
        if has_json_field(body, "clock_frozen") {
            let Some(v) = parse_json_bool(body, "clock_frozen") else {
                return build_json_response(
                    400,
                    r#"{"error":"invalid clock_frozen (expected boolean)"}"#,
                );
            };
            next.clock_frozen = v;
            patch_fields.push(format!(r#""clock_frozen":{v}"#));
            unsupported_legacy.push("clock_frozen");
        }
        if has_json_field(body, "clock_hour") || has_json_field(body, "hour") {
            let Some(h) = parse_json_u16(body, "clock_hour")
                .or_else(|| parse_json_u16(body, "hour"))
                .filter(|&h| h <= 23)
            else {
                return build_json_response(400, r#"{"error":"invalid hour (expected 0..=23)"}"#);
            };
            next.hour = h as u8;
            patch_fields.push(format!(r#""clock_hour":{}"#, next.hour));
            time_changed = true;
        }
        if has_json_field(body, "clock_minute") || has_json_field(body, "minute") {
            let Some(m) = parse_json_u16(body, "clock_minute")
                .or_else(|| parse_json_u16(body, "minute"))
                .filter(|&m| m <= 59)
            else {
                return build_json_response(400, r#"{"error":"invalid minute (expected 0..=59)"}"#);
            };
            next.minute = m as u8;
            patch_fields.push(format!(r#""clock_minute":{}"#, next.minute));
            time_changed = true;
        }
        if has_json_field(body, "weather") {
            let Some(w) = parse_json_str(body, "weather") else {
                return build_json_response(400, r#"{"error":"invalid weather value"}"#);
            };
            let upper = w.trim().to_ascii_uppercase();
            if is_valid_weather(&upper) {
                next.weather = upper;
                patch_fields.push(format!(r#""weather":"{}""#, escape_json_str(&next.weather)));
                weather_changed = true;
            } else {
                return build_json_response(400, r#"{"error":"invalid weather value"}"#);
            }
        }
        if patch_fields.is_empty() {
            return build_json_response(
                400,
                r#"{"error":"no valid world control fields provided"}"#,
            );
        }

        let patch_payload = format!("{{{}}}", patch_fields.join(","));
        let extra: Vec<(&str, &str)> = self
            .active_upstream_headers
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();
        match upstream_http_request_with_headers(
            &self.config.api_url,
            DEFAULT_API_PORT,
            "POST",
            "/v1/world-policy",
            Some(&self.config.api_token),
            &extra,
            Some(&patch_payload),
        ) {
            Ok((200, resp_body)) => {
                next.reconcile_from_json(&resp_body);
                next.active_preset = "custom".to_owned();
                self.world = next;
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
                build_json_response(
                    200,
                    &self.world.to_json_with_sync(true, true, false, &[], None),
                )
            }
            Ok((404 | 405 | 501, _)) => {
                // Legacy upstream without /v1/world-policy: attempt switches + console fallback
                // and surface any step failure or unsupported fields honestly.
                let pop_override = next.traffic_density < 100 || next.ped_density < 100;
                let sw_payload = format!(
                    r#"{{"server_controls_population":{pop_override},"server_controls_time_weather":true}}"#
                );
                let mut succeeded_steps = 0usize;
                let mut failed_steps: Vec<&'static str> = Vec::new();

                match upstream_http_request_with_headers(
                    &self.config.api_url,
                    DEFAULT_API_PORT,
                    "POST",
                    "/v1/switches",
                    Some(&self.config.api_token),
                    &extra,
                    Some(&sw_payload),
                ) {
                    Ok((200, _)) => succeeded_steps += 1,
                    _ => failed_steps.push("switches"),
                }
                if time_changed {
                    let cmd = format!(r#"{{"command":"time {} {}"}}"#, next.hour, next.minute);
                    match upstream_http_request_with_headers(
                        &self.config.api_url,
                        DEFAULT_API_PORT,
                        "POST",
                        "/v1/console",
                        Some(&self.config.api_token),
                        &extra,
                        Some(&cmd),
                    ) {
                        Ok((200, _)) => succeeded_steps += 1,
                        _ => failed_steps.push("time"),
                    }
                }
                if weather_changed {
                    let cmd = format!(r#"{{"command":"weather {}"}}"#, next.weather);
                    match upstream_http_request_with_headers(
                        &self.config.api_url,
                        DEFAULT_API_PORT,
                        "POST",
                        "/v1/console",
                        Some(&self.config.api_token),
                        &extra,
                        Some(&cmd),
                    ) {
                        Ok((200, _)) => succeeded_steps += 1,
                        _ => failed_steps.push("weather"),
                    }
                }

                if !failed_steps.is_empty() {
                    let failed_json: String = failed_steps
                        .iter()
                        .map(|s| format!(r#""{s}""#))
                        .collect::<Vec<_>>()
                        .join(",");
                    return build_json_response(
                        502,
                        &format!(
                            r#"{{"ok":false,"synced":false,"upstream_supported":false,"partial":{},"failed_steps":[{}],"error":"upstream legacy world sync failed"}}"#,
                            succeeded_steps > 0,
                            failed_json
                        ),
                    );
                }

                next.active_preset = "custom".to_owned();
                self.world = next;
                self.audit.record_as(
                    &identity.username,
                    identity.role.as_str(),
                    "world_policy",
                    "world",
                    &format!(
                        "legacy_fallback traffic={}%, ped={}%, pvp={}, freeze_clock={}, {:02}:{:02} {}",
                        self.world.traffic_density,
                        self.world.ped_density,
                        self.world.pvp_friendly_fire,
                        self.world.clock_frozen,
                        self.world.hour,
                        self.world.minute,
                        self.world.weather
                    ),
                );
                build_json_response(
                    200,
                    &self.world.to_json_with_sync(
                        false,
                        false,
                        !unsupported_legacy.is_empty(),
                        &unsupported_legacy,
                        Some(
                            "upstream server lacks /v1/world-policy; applied legacy switches/console fallback",
                        ),
                    ),
                )
            }
            Ok((status, resp_body)) => {
                let safe_body = if resp_body.trim().is_empty() {
                    r#"{"ok":false,"synced":false,"error":"upstream rejected world policy update"}"#
                        .to_owned()
                } else {
                    resp_body
                };
                build_json_response(status, &safe_body)
            }
            Err(err) => build_json_response(
                502,
                &format!(
                    r#"{{"ok":false,"synced":false,"offline":true,"error":"upstream admin API unreachable","detail":"{}"}}"#,
                    escape_json_str(&err.to_string())
                ),
            ),
        }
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

        let extra: Vec<(&str, &str)> = self
            .active_upstream_headers
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();
        let switches_ok = step_timeout(deadline).is_some_and(|t| {
            matches!(
                upstream_http_request_with_headers_and_timeout(
                    &self.config.api_url,
                    DEFAULT_API_PORT,
                    "POST",
                    "/v1/switches",
                    Some(&self.config.api_token),
                    &extra,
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
                upstream_http_request_with_headers_and_timeout(
                    &self.config.api_url,
                    DEFAULT_API_PORT,
                    "POST",
                    "/v1/resource/start",
                    Some(&self.config.api_token),
                    &extra,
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
                upstream_http_request_with_headers_and_timeout(
                    &self.config.api_url,
                    DEFAULT_API_PORT,
                    "POST",
                    "/v1/resource/stop",
                    Some(&self.config.api_token),
                    &extra,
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
        let extra: Vec<(&str, &str)> = self
            .active_upstream_headers
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();
        match upstream_http_request_with_headers(
            &self.config.api_url,
            DEFAULT_API_PORT,
            method,
            upstream_path,
            Some(&self.config.api_token),
            &extra,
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

    /// Queries `americasm-server`'s authoritative `/v1/temp-permissions/check` for live UTC F20
    /// elevation and explicit ACE `deny` precedence, falling back to local `AuthzFeaturesState`
    /// only if upstream returns 404 or is unreachable.
    fn query_authoritative_temp_shift(
        &mut self,
        identity: &AdminIdentity,
        required: AdminRole,
        required_perm: Option<&str>,
        now_unix: u64,
    ) -> (AdminRole, bool, bool, bool) {
        if identity.role == AdminRole::Superadmin && required_perm.is_none() {
            return (AdminRole::Superadmin, true, false, false);
        }
        let perm_field = required_perm
            .map(|p| format!(r#","permission":"{}""#, escape_json_str(p)))
            .unwrap_or_default();
        let payload = format!(
            r#"{{"subject":"{}","permanent_role":"{}","required_role":"{}"{perm_field}}}"#,
            escape_json_str(&identity.username),
            identity.role.as_str(),
            required.as_str(),
        );
        let reply = upstream_http_request_with_headers_and_timeout(
            &self.config.api_url,
            DEFAULT_API_PORT,
            "POST",
            "/v1/temp-permissions/check",
            Some(&self.config.api_token),
            &[],
            Some(&payload),
            Duration::from_millis(300),
        );
        // Transport errors, timeouts and 5xx/auth failures mean the server's answer (including
        // explicit ACE denies) is unknown. An older upstream without the endpoint (404) or any
        // other well-formed reply is a legitimate reason to use local authz.
        let upstream_down = match &reply {
            Err(_) => true,
            Ok((status, _)) => *status >= 500 || matches!(*status, 401 | 403),
        };
        if let Ok((200, body)) = reply
            && let Some(role_name) = parse_json_str(&body, "effective_role_name")
            && let Some(eff_role) = AdminRole::parse_role(&role_name)
        {
            let explicitly_denied = parse_json_bool(&body, "explicitly_denied").unwrap_or(false);
            let perm_ok = !explicitly_denied
                && parse_json_bool(&body, "permission_allowed").unwrap_or(false);
            return (
                eff_role.max(identity.role),
                perm_ok,
                explicitly_denied,
                false,
            );
        }

        if identity.role == AdminRole::Superadmin {
            return (AdminRole::Superadmin, true, false, upstream_down);
        }
        let eff = self.authz_features.effective_role_for(identity, now_unix);
        let perm_ok = self
            .authz_features
            .is_route_allowed_at(identity, required, required_perm, now_unix);
        (eff, perm_ok, false, upstream_down)
    }

    /// Proxies `/api/approvals*` and `/api/temp-permissions*` directly to `americasm-server`'s
    /// authoritative `/v1/approvals*` and `/v1/temp-permissions*` endpoints (eliminating split-brain
    /// between WebPanel and game server). Returns `None` if path is not an authz route OR if an
    /// older mock upstream returns 404 (allowing local fallback in standalone mock tests).
    fn try_proxy_authoritative_authz_route(
        &mut self,
        identity: &AdminIdentity,
        method: &str,
        path: &str,
        body: &str,
    ) -> Option<Vec<u8>> {
        let upstream_path = if let Some(rest) = path.strip_prefix("/api/approvals") {
            format!("/v1/approvals{rest}")
        } else {
            let rest = path.strip_prefix("/api/temp-permissions")?;
            format!("/v1/temp-permissions{rest}")
        };

        let extra: Vec<(&str, &str)> = self
            .active_upstream_headers
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();
        let req_body = if method == "POST" { Some(body) } else { None };
        let Ok((status, resp_body)) = upstream_http_request_with_headers(
            &self.config.api_url,
            DEFAULT_API_PORT,
            method,
            &upstream_path,
            Some(&self.config.api_token),
            &extra,
            req_body,
        ) else {
            return None;
        };
        if status == 404
            && resp_body.contains("not found")
            && !resp_body.contains("proposal not found")
            && !resp_body.contains("grant not found")
        {
            return None;
        }
        // If `POST /v1/approvals/execute` atomically authorized a WebPanel-owned `modify_admin_account`
        // proposal, apply the local `AuthManager` mutation once right here.
        if method == "POST"
            && path == "/api/approvals/execute"
            && status == 200
            && resp_body.contains(r#""delegate":"webpanel_auth""#)
            && let Some(op_err) = self.apply_delegated_account_mutation(&resp_body)
        {
            return Some(build_json_response(
                500,
                &format!(
                    r#"{{"ok":false,"error":"{}"}}"#,
                    escape_json_str(&op_err)
                ),
            ));
        }
        if method == "POST" && (200..300).contains(&status) {
            self.audit.record_as(
                &identity.username,
                identity.role.as_str(),
                path.trim_start_matches("/api/"),
                "authoritative_server",
                &format!("HTTP {status}"),
            );
        }
        let safe_body = if resp_body.trim().is_empty() {
            "{}".to_owned()
        } else {
            resp_body
        };
        Some(build_json_response(status, &safe_body))
    }

    fn apply_delegated_account_mutation(&mut self, resp_body: &str) -> Option<String> {
        let username = parse_json_str(resp_body, "username")
            .or_else(|| parse_json_str(resp_body, "target"))?;
        let op = parse_json_str(resp_body, "op")
            .unwrap_or_else(|| "upsert".to_owned())
            .to_ascii_lowercase();
        if op == "delete" {
            if username.eq_ignore_ascii_case("owner") {
                return Some("cannot delete built-in owner account".to_owned());
            }
            if let Err(e) = self.auth.delete_account(&username.to_ascii_lowercase()) {
                return Some(e.to_owned());
            }
            return None;
        }
        let role_str = parse_json_str(resp_body, "role")?;
        let role = AdminRole::parse_role(&role_str)?;
        let secret_ref = parse_json_str(resp_body, "secret_ref")
            .ok_or_else(|| "missing secret_ref for delegated modify_admin_account".to_owned());
        let secret_ref = match secret_ref {
            Ok(r) => r,
            Err(e) => return Some(e),
        };
        let token_blake3 = parse_json_str(resp_body, "token_blake3");
        let token = match resolve_pending_account_secret(
            &mut self.pending_account_secrets,
            &secret_ref,
            token_blake3.as_deref(),
        ) {
            Ok(t) => t,
            Err(e) => return Some(e),
        };
        if let Err(e) = self.auth.upsert_account(&username, role, &token) {
            return Some(e.to_owned());
        }
        None
    }

    /// Strips plaintext `"token"` out of `modify_admin_account` proposal/amend payloads BEFORE
    /// forwarding or storing in the F18 approval queue, replacing it with an opaque CSPRNG
    /// `secret_ref` and a domain-separated `token_blake3` commitment (`SEC-HIGH-08`).
    fn scrub_modify_admin_account_secret(
        &mut self,
        method: &str,
        path: &str,
        body_str: &str,
    ) -> Option<String> {
        if method != "POST"
            || (path != "/api/approvals/propose" && path != "/api/approvals/amend")
        {
            return None;
        }
        let is_acct = parse_json_str(body_str, "action").is_some_and(|a| {
            let l = a.trim().to_ascii_lowercase();
            l == "modify_admin_account" || l == "admin_account"
        });
        if !is_acct && path == "/api/approvals/propose" {
            return None;
        }
        let params_obj = extract_top_level_json_object_panel(body_str, "params")?;
        let plaintext_token = parse_json_str(&params_obj, "token")?;
        let token_digest = hash_account_proposal_token(&plaintext_token);
        let token_digest_hex = hex_encode_32(&token_digest);
        let mut raw_id = [0u8; 16];
        getrandom::fill(&mut raw_id).ok()?;
        let secret_ref = format!("sec_{}", hex_encode_16(&raw_id));
        if self.pending_account_secrets.len() >= 64
            && let Some(oldest) = self.pending_account_secrets.keys().next().cloned()
        {
            self.pending_account_secrets.remove(&oldest);
        }
        self.pending_account_secrets
            .insert(secret_ref.clone(), (plaintext_token, token_digest));

        // Rebuild `"params"` without `"token"`, inserting `"secret_ref"` and `"token_blake3"`.
        let scrubbed_params = rebuild_params_without_token(&params_obj, &secret_ref, &token_digest_hex);
        Some(body_str.replacen(&params_obj, &scrubbed_params, 1))
    }

    /// Enforces F18 dual-control gating at the WebPanel edge, failing closed on upstream policy
    /// outages for local mutations (`/api/admins*`) or whenever upstream F18 was known active (`SEC-HIGH-06`).
    fn enforce_webpanel_approval_gate(
        &mut self,
        effective_identity: &AdminIdentity,
        path: &str,
        gated_action: &str,
    ) -> Option<Vec<u8>> {
        let is_local_only = path == "/api/admins" || path == "/api/admins/delete";
        let decision = match upstream_http_request_with_headers_and_timeout(
            &self.config.api_url,
            DEFAULT_API_PORT,
            "GET",
            "/v1/approvals/policy",
            Some(&self.config.api_token),
            &[],
            None,
            Duration::from_millis(300),
        ) {
            Ok((200, body)) => {
                if let Some(enabled) = parse_json_bool(&body, "enabled") {
                    self.last_known_upstream_policy_enabled = Some(enabled);
                    if !enabled {
                        ApprovalPolicyDecision::NotRequired
                    } else {
                        let action_quoted = format!(r#""{}""#, escape_json_str(gated_action));
                        if body.contains(&action_quoted) && body.contains(r#""webpanel""#) {
                            ApprovalPolicyDecision::Required
                        } else {
                            ApprovalPolicyDecision::NotRequired
                        }
                    }
                } else {
                    ApprovalPolicyDecision::UpstreamUnavailable
                }
            }
            // Explicit 404: older/mock upstream does not expose `/v1/approvals/policy` -> use local policy.
            Ok((404, _)) => {
                if self
                    .authz_features
                    .policy()
                    .requires_approval(gated_action, "webpanel")
                {
                    ApprovalPolicyDecision::Required
                } else {
                    ApprovalPolicyDecision::NotRequired
                }
            }
            // Timeout, network error, 5xx, 401/403 -> UpstreamUnavailable.
            Ok(_) | Err(_) => ApprovalPolicyDecision::UpstreamUnavailable,
        };

        match decision {
            ApprovalPolicyDecision::NotRequired => None,
            ApprovalPolicyDecision::Required => {
                self.audit.record_as(
                    &effective_identity.username,
                    effective_identity.role.as_str(),
                    "approval_gate_blocked",
                    path,
                    &format!("action={gated_action} requires dual approval"),
                );
                Some(build_json_response(
                    409,
                    &format!(
                        r#"{{"error":"dual approval required: submit a proposal via /api/approvals/propose and execute via /api/approvals/execute after second-admin approval","requires_approval":true,"action":"{}"}}"#,
                        escape_json_str(gated_action)
                    ),
                ))
            }
            ApprovalPolicyDecision::UpstreamUnavailable => {
                if is_local_only || self.last_known_upstream_policy_enabled == Some(true) {
                    self.audit.record_as(
                        &effective_identity.username,
                        effective_identity.role.as_str(),
                        "approval_gate_fail_closed",
                        path,
                        &format!("action={gated_action} blocked: upstream approval policy unreachable"),
                    );
                    Some(build_json_response(
                        503,
                        &format!(
                            r#"{{"error":"dual approval policy could not be verified: upstream server unavailable","requires_approval":true,"action":"{}"}}"#,
                            escape_json_str(gated_action)
                        ),
                    ))
                } else {
                    // Upstream-proxied route while server has never been observed enabled: let the
                    // upstream handler attempt the call and surface honest 502 {"offline":true}.
                    None
                }
            }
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

/// Canonical capability definition shared between backend route enforcement, `/api/session`, UI, and docs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CapabilitySpec {
    pub id: &'static str,
    pub min_role: AdminRole,
    pub label: &'static str,
}

/// Single authoritative capability matrix for `americasm-webpanel`.
pub const CAPABILITIES: &[CapabilitySpec] = &[
    CapabilitySpec {
        id: "status.read",
        min_role: AdminRole::Viewer,
        label: "Read status, players, recent history, resources, resmon, world, and supervision state",
    },
    CapabilitySpec {
        id: "moderation.act",
        min_role: AdminRole::Moderator,
        label: "View bans and issue warnings, kicks, bans, unbans, and announcements",
    },
    CapabilitySpec {
        id: "resources.manage",
        min_role: AdminRole::Admin,
        label: "Start, stop, and restart Lua resources",
    },
    CapabilitySpec {
        id: "world.manage",
        min_role: AdminRole::Admin,
        label: "Update world policy, presets, switches, and loading screen",
    },
    CapabilitySpec {
        id: "access.manage",
        min_role: AdminRole::Admin,
        label: "View and update whitelist access controls",
    },
    CapabilitySpec {
        id: "logs.read",
        min_role: AdminRole::Admin,
        label: "View server logs and combined audit trail",
    },
    CapabilitySpec {
        id: "supervision.manage",
        min_role: AdminRole::Admin,
        label: "Configure scheduled restarts and crash recovery supervision policy",
    },
    CapabilitySpec {
        id: "backup.create",
        min_role: AdminRole::Admin,
        label: "Trigger hot SQLite backups and view backup receipts",
    },
    CapabilitySpec {
        id: "console.execute",
        min_role: AdminRole::Superadmin,
        label: "Run arbitrary server console commands and console-backed player controls",
    },
    CapabilitySpec {
        id: "admins.manage",
        min_role: AdminRole::Superadmin,
        label: "List, create, rotate, and delete staff panel accounts",
    },
];

/// Returns all canonical capability identifiers granted to `role`.
pub fn capabilities_for_role(role: AdminRole) -> Vec<&'static str> {
    CAPABILITIES
        .iter()
        .filter(|spec| role.allows(spec.min_role))
        .map(|spec| spec.id)
        .collect()
}

fn encode_capabilities_json(role: AdminRole) -> String {
    capabilities_for_role(role)
        .into_iter()
        .map(|cap| format!(r#""{cap}""#))
        .collect::<Vec<_>>()
        .join(",")
}

/// Maps every panel API route to its single canonical capability (fail-closed to `admins.manage`).
pub fn required_capability_for_route(method: &str, path: &str) -> &'static str {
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
        ) => "status.read",
        ("GET", "/api/bans")
        | ("POST", "/api/kick" | "/api/ban" | "/api/unban" | "/api/warn" | "/api/announce") => {
            "moderation.act"
        }
        ("POST", "/api/resource/start" | "/api/resource/stop" | "/api/resource/restart") => {
            "resources.manage"
        }
        ("POST", "/api/switches" | "/api/loading-screen" | "/api/world" | "/api/preset") => {
            "world.manage"
        }
        ("GET" | "POST", "/api/whitelist") => "access.manage",
        ("GET", "/api/logs" | "/api/audit") => "logs.read",
        ("POST", "/api/schedule" | "/api/supervisor") => "supervision.manage",
        ("POST", "/api/backup") => "backup.create",
        ("POST", "/api/console") => "console.execute",
        _ => "admins.manage",
    }
}

/// Keep unclassified routes owner-only until explicitly reviewed.
pub fn required_role_for_route(method: &str, path: &str) -> AdminRole {
    if let Some(role) = authz_features_routes::required_role_for_authz_route(method, path) {
        return role;
    }
    if let Some(role) = whitelist_routes::required_role_for_route(method, path) {
        return role;
    }
    if let Some(role) = rules_routes::required_role_for_rules_route(method, path) {
        return role;
    }
    if let Some(role) = ops_features_routes::required_role_for_ops_route(method, path) {
        return role;
    }
    if let Some(role) = map_markers_routes::required_role_for_map_markers_route(method, path) {
        return role;
    }
    let cap = required_capability_for_route(method, path);
    CAPABILITIES
        .iter()
        .find(|spec| spec.id == cap)
        .map(|spec| spec.min_role)
        .unwrap_or(AdminRole::Superadmin)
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

/// Extracts a header value (case-insensitive) from raw HTTP request headers.
fn extract_request_header<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    for line in headers.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case(name)
        {
            return Some(v.trim());
        }
    }
    None
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ApprovalPolicyDecision {
    NotRequired,
    Required,
    UpstreamUnavailable,
}

fn is_https_request(headers: &str) -> bool {
    if let Some(proto) = extract_request_header(headers, "x-forwarded-proto")
        && proto
            .split(',')
            .next()
            .is_some_and(|p| p.trim().eq_ignore_ascii_case("https"))
    {
        return true;
    }
    if let Some(fwd) = extract_request_header(headers, "forwarded")
        && fwd
            .to_ascii_lowercase()
            .split([';', ','])
            .any(|part| part.trim() == "proto=https")
    {
        return true;
    }
    false
}

fn hash_account_proposal_token(token: &str) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"americasm-f18-acct-tok-v1\0");
    h.update(token.as_bytes());
    *h.finalize().as_bytes()
}

fn hex_encode_32(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn hex_encode_16(bytes: &[u8; 16]) -> String {
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    let s = hex.trim();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn resolve_pending_account_secret(
    vault: &mut HashMap<String, (String, [u8; 32])>,
    secret_ref: &str,
    expected_blake3_hex: Option<&str>,
) -> Result<String, String> {
    let Some((plaintext, stored_digest)) = vault.remove(secret_ref.trim()) else {
        return Err("pending admin account secret_ref not found or already consumed".to_owned());
    };
    if let Some(hex) = expected_blake3_hex {
        let Some(expected) = decode_hex_32(hex) else {
            return Err("invalid token_blake3 commitment in modify_admin_account proposal".to_owned());
        };
        if !ct_eq_32(&stored_digest, &expected) {
            return Err("token_blake3 mismatch for pending modify_admin_account secret".to_owned());
        }
    }
    Ok(plaintext)
}

fn extract_top_level_json_object_panel(body: &str, field_name: &str) -> Option<String> {
    let needle = format!(r#""{field_name}""#);
    let idx = body.find(&needle)?;
    let rest = &body[idx + needle.len()..];
    let colon = rest.find(':')?;
    json_object_prefix(rest[colon + 1..].trim_start()).map(str::to_owned)
}

fn json_object_prefix(after: &str) -> Option<&str> {
    if !after.starts_with('{') {
        return None;
    }
    let bytes = after.as_bytes();
    let mut depth = 0usize;
    let mut in_str = false;
    let mut esc = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
        } else {
            match b {
                b'"' => in_str = true,
                b'{' => depth += 1,
                b'}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(&after[..=i]);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

fn rebuild_params_without_token(params_obj: &str, secret_ref: &str, token_blake3: &str) -> String {
    let mut kept = Vec::new();
    for key in ["op", "username", "role", "reason"] {
        if let Some(val) = parse_json_str(params_obj, key) {
            kept.push(format!(r#""{key}":"{}""#, escape_json_str(&val)));
        }
    }
    kept.push(format!(r#""secret_ref":"{}""#, escape_json_str(secret_ref)));
    kept.push(format!(r#""token_blake3":"{}""#, escape_json_str(token_blake3)));
    format!("{{{}}}", kept.join(","))
}

/// Builds authenticated `X-AmericasM-*` identity/role/session/credential fingerprint headers
/// forwarded from `WebPanelServer` to `AdminHttpServer` (raw cookies/tokens are NEVER forwarded;
/// only BLAKE3 hashes are sent for anti-self-approval fingerprinting).
#[allow(clippy::too_many_arguments)]
fn build_actor_upstream_headers(
    permanent: &AdminIdentity,
    effective_role: AdminRole,
    required_role: AdminRole,
    required_perm: Option<&str>,
    bearer: Option<&str>,
    session_cookie: Option<&str>,
    account_cred_fp: [u8; 32],
    proposal_id: Option<&str>,
    delegation_token: Option<&str>,
) -> Vec<(&'static str, String)> {
    let mut hdrs = vec![
        ("X-AmericasM-Actor", permanent.username.clone()),
        (
            "X-AmericasM-Permanent-Role",
            permanent.role.as_str().to_owned(),
        ),
        ("X-AmericasM-Actor-Role", effective_role.as_str().to_owned()),
        (
            "X-AmericasM-Required-Role",
            required_role.as_str().to_owned(),
        ),
        ("X-AmericasM-Interface", "webpanel".to_owned()),
    ];
    if let Some(perm) = required_perm.filter(|s| !s.is_empty()) {
        hdrs.push(("X-AmericasM-Required-Perm", perm.to_owned()));
    }
    if let Some(sess) = session_cookie.filter(|s| !s.is_empty()) {
        let mut h = blake3::Hasher::new();
        h.update(b"americasm-webpanel-sess-v1\0");
        h.update(sess.as_bytes());
        hdrs.push(("X-AmericasM-Session", h.finalize().to_hex().to_string()));
    }
    // ALWAYS emit a deterministic account-bound `X-AmericasM-Cred-Fp` (even for cookie sessions)
    // so the server's anti-self-approval check binds across both Bearer & cookie logins!
    let cred_fp_hex = if let Some(tok) = bearer.filter(|s| !s.is_empty()) {
        let mut h = blake3::Hasher::new();
        h.update(b"americasm-webpanel-cred-v1\0");
        h.update(tok.as_bytes());
        h.finalize().to_hex().to_string()
    } else {
        hex_encode_32(&account_cred_fp)
    };
    hdrs.push(("X-AmericasM-Cred-Fp", cred_fp_hex));
    if let Some(pid) = proposal_id.map(str::trim).filter(|s| !s.is_empty()) {
        hdrs.push(("X-AmericasM-Proposal-Id", pid.to_owned()));
    }
    if let Some(del_tok) = delegation_token.map(str::trim).filter(|s| !s.is_empty()) {
        hdrs.push(("X-AmericasM-Delegation-Token", del_tok.to_owned()));
    }
    hdrs
}

/// Maps a WebPanel API route to an optional fine-grained F20 temporary permission name.
fn route_permission_name(method: &str, path: &str) -> Option<&'static str> {
    match (method, path) {
        ("POST", "/api/kick") => Some("command.kick"),
        ("POST", "/api/ban") => Some("command.ban"),
        ("POST", "/api/unban") => Some("command.unban"),
        ("POST", "/api/warn") => Some("command.warn"),
        ("POST", "/api/announce") => Some("command.announce"),
        ("POST", "/api/console") => Some("command.console"),
        ("POST", "/api/resource/start") => Some("resource.start"),
        ("POST", "/api/resource/stop") => Some("resource.stop"),
        ("POST", "/api/resource/restart") => Some("resource.restart"),
        ("GET", "/api/resmon") => Some("admin.resmon"),
        ("GET", "/api/logs") => Some("admin.logs"),
        ("GET", "/api/audit") => Some("admin.audit"),
        ("POST", "/api/whitelist/applications/review") => Some("whitelist.review"),
        ("POST", "/api/ops/resource-config/apply") => Some("resource.config"),
        ("GET", "/api/ops/webhooks" | "/api/ops/webhooks/detail") => Some("admin.webhooks"),
        ("GET", "/api/ops/map-markers") => Some("admin.map_markers"),
        (
            "POST",
            "/api/ops/map-markers/add"
                | "/api/ops/map-markers/update"
                | "/api/ops/map-markers/remove",
        ) => Some("command.marker"),
        _ => None,
    }
}

const EXPECTED_IDENTITY: &str = "expected_identity_id";

fn validated_identity(id: &str) -> Result<&str, &'static str> {
    if id.is_empty() || id.len() > 256 || id.trim() != id || id.chars().any(char::is_control) {
        return Err("invalid expected_identity_id");
    }
    Ok(id)
}

fn moderation_identity(body: &str) -> Result<Option<String>, &'static str> {
    if !has_json_field(body, EXPECTED_IDENTITY) {
        return Ok(None);
    }
    if http::has_duplicate_json_field(body, EXPECTED_IDENTITY) {
        return Err("duplicate expected_identity_id");
    }
    let id = parse_json_str(body, EXPECTED_IDENTITY).ok_or("invalid expected_identity_id")?;
    validated_identity(&id)?;
    Ok(Some(id))
}

fn identity_field(id: &str) -> String {
    format!(r#","expected_identity_id":"{}""#, escape_json_str(id))
}

fn moderation_guard(body: &str) -> Result<String, &'static str> {
    Ok(moderation_identity(body)?
        .as_deref()
        .map(identity_field)
        .unwrap_or_default())
}

/// Real single-use executor for approved F18 proposals invoked by `POST /api/approvals/execute`.
///
/// Dispatches the actual upstream `americasm-server` HTTP API mutation or real panel state update,
/// failing closed (`Err`) on invalid parameters, non-2xx upstream status, or unsupported actions.
#[allow(clippy::too_many_arguments)]
fn execute_approved_panel_action(
    config: &WebPanelConfig,
    auth: &mut AuthManager,
    world: &mut WorldControlState,
    pending_secrets: &mut HashMap<String, (String, [u8; 32])>,
    executor: &AdminIdentity,
    extra_headers: &[(&'static str, String)],
    action: &str,
    target: &str,
    params: &BTreeMap<String, String>,
) -> Result<String, String> {
    let hdr_refs: Vec<(&str, &str)> = extra_headers
        .iter()
        .map(|(k, v)| (*k, v.as_str()))
        .collect();
    let call_upstream = |path: &str, payload: Option<&str>| -> Result<String, String> {
        let (status, resp_body) = upstream_http_request_with_headers(
            &config.api_url,
            DEFAULT_API_PORT,
            "POST",
            path,
            Some(&config.api_token),
            &hdr_refs,
            payload,
        )
        .map_err(|e| format!("upstream {path} failed: {e}"))?;
        if (200..300).contains(&status) {
            Ok(format!("upstream {path} HTTP {status}"))
        } else if status == 409 && matches!(path, "/v1/ban" | "/v1/kick") {
            Err(format!(
                "{} {path}: {}",
                authz_features_routes::MODERATION_CONFLICT,
                resp_body.chars().take(160).collect::<String>()
            ))
        } else {
            Err(format!(
                "upstream {path} returned HTTP {status}: {}",
                resp_body.chars().take(160).collect::<String>()
            ))
        }
    };

    let parse_pid = || -> Result<u16, String> {
        let raw = params
            .get("player_id")
            .map(String::as_str)
            .unwrap_or_else(|| target.strip_prefix("player:").unwrap_or(target).trim_start_matches('#'));
        raw.trim()
            .parse::<u16>()
            .ok()
            .filter(|&id| id > 0)
            .ok_or_else(|| format!("missing valid numeric player_id for target '{target}'"))
    };

    match action {
        "ban_permanent" | "mass_kick" | "kick" => {
            let (path, default_reason) = if action == "ban_permanent" {
                ("/v1/ban", "Approved permanent ban")
            } else {
                ("/v1/kick", "Approved kick")
            };
            let pid = parse_pid()?;
            let reason = params
                .get("reason")
                .map(String::as_str)
                .unwrap_or(default_reason);
            let guard = params
                .get(EXPECTED_IDENTITY)
                .map(|id| validated_identity(id).map(identity_field))
                .transpose()?
                .unwrap_or_default();
            let payload = format!(
                r#"{{"player_id":{pid},"reason":"{}","actor":"{}"{guard}}}"#,
                escape_json_str(reason),
                escape_json_str(&executor.username)
            );
            call_upstream(path, Some(&payload))
        }
        "unban" => {
            let unban_target = params
                .get("target")
                .map(String::as_str)
                .unwrap_or(target)
                .trim();
            if unban_target.is_empty() {
                return Err("missing unban target".to_owned());
            }
            let payload = format!(
                r#"{{"target":"{}","actor":"{}"}}"#,
                escape_json_str(unban_target),
                escape_json_str(&executor.username)
            );
            call_upstream("/v1/unban", Some(&payload))
        }
        "stop_resource" => {
            let resource = params
                .get("resource")
                .map(String::as_str)
                .unwrap_or(target)
                .trim();
            if !is_valid_resource_name(resource) {
                return Err(format!("invalid resource name '{resource}'"));
            }
            let payload = format!(r#"{{"resource":"{}"}}"#, escape_json_str(resource));
            call_upstream("/v1/resource/stop", Some(&payload))
        }
        "console_command" => {
            let cmd = params
                .get("command")
                .or_else(|| params.get("cmd"))
                .map(String::as_str)
                .unwrap_or(target)
                .trim();
            if cmd.is_empty() || cmd.len() > 512 {
                return Err("console command must be 1..=512 characters".to_owned());
            }
            let payload = format!(r#"{{"command":"{}"}}"#, escape_json_str(cmd));
            call_upstream("/v1/console", Some(&payload))
        }
        "modify_whitelist" => {
            let mut fields = Vec::new();
            if let Some(wl) = params.get("whitelist_only")
                && matches!(wl.as_str(), "true" | "false")
            {
                fields.push(format!(r#""whitelist_only":{wl}"#));
            }
            if let Some(add) = params.get("add").filter(|s| !s.trim().is_empty()) {
                fields.push(format!(r#""add":"{}""#, escape_json_str(add.trim())));
            }
            if let Some(rem) = params.get("remove").filter(|s| !s.trim().is_empty()) {
                fields.push(format!(r#""remove":"{}""#, escape_json_str(rem.trim())));
            }
            if fields.is_empty() {
                return Err(
                    "modify_whitelist proposal requires whitelist_only, add, or remove param"
                        .to_owned(),
                );
            }
            let payload = format!("{{{}}}", fields.join(","));
            call_upstream("/v1/whitelist", Some(&payload))
        }
        "modify_server_policy" => {
            if let Some(weather) = params.get("weather") {
                let upper = weather.trim().to_ascii_uppercase();
                if !is_valid_weather(&upper) {
                    return Err(format!("invalid weather preset '{upper}'"));
                }
                world.weather = upper.clone();
                let payload = format!(r#"{{"weather":"{}"}}"#, escape_json_str(&upper));
                return call_upstream("/v1/world-policy", Some(&payload));
            }
            if let Some(route) = params.get("route") {
                let allowed_routes = [
                    "/v1/switches",
                    "/v1/world-policy",
                    "/v1/loading-screen",
                    "/v1/supervisor",
                    "/v1/rules/config",
                    "/v1/rules/publish",
                    "/v1/ops/resource-config/apply",
                    "/v1/ops/resource-config/reset",
                    "/v1/ops/resource-config/rollback",
                ];
                if !allowed_routes.contains(&route.as_str()) {
                    return Err(format!("disallowed policy execution route '{route}'"));
                }
                let payload = params.get("payload").map(String::as_str).unwrap_or("{}");
                return call_upstream(route, Some(payload));
            }
            Err("modify_server_policy proposal requires weather or route+payload params".to_owned())
        }
        "modify_admin_account" => {
            let op = params
                .get("op")
                .map(String::as_str)
                .unwrap_or("upsert")
                .trim()
                .to_ascii_lowercase();
            let username = params
                .get("username")
                .map(String::as_str)
                .unwrap_or(target)
                .trim();
            if username.is_empty() {
                return Err("missing username for modify_admin_account".to_owned());
            }
            if op == "delete" {
                if username.eq_ignore_ascii_case("owner") {
                    return Err("cannot delete built-in owner account".to_owned());
                }
                let removed = auth
                    .delete_account(&username.to_ascii_lowercase())
                    .map_err(|_| "could not save panel accounts".to_owned())?;
                if removed {
                    Ok(format!("deleted admin account '{username}'"))
                } else {
                    Err(format!("admin account '{username}' not found"))
                }
            } else {
                let role_str = params
                    .get("role")
                    .map(String::as_str)
                    .ok_or_else(|| "missing role param for modify_admin_account".to_owned())?;
                let role = AdminRole::parse_role(role_str)
                    .ok_or_else(|| format!("invalid role '{role_str}'"))?;
                let token = if let Some(secret_ref) = params.get("secret_ref") {
                    resolve_pending_account_secret(
                        pending_secrets,
                        secret_ref,
                        params.get("token_blake3").map(String::as_str),
                    )?
                } else {
                    return Err(
                        "missing secret_ref for modify_admin_account (plaintext token params are forbidden)"
                            .to_owned(),
                    );
                };
                let info = auth
                    .upsert_account(username, role, &token)
                    .map_err(str::to_owned)?;
                Ok(format!(
                    "upserted admin account '{}' ({})",
                    info.username,
                    info.role.as_str()
                ))
            }
        }
        "trigger_backup" => call_upstream("/v1/backup", None),
        "schedule_restart" => {
            let payload = params.get("payload").map(String::as_str).unwrap_or("{}");
            call_upstream("/v1/schedule", Some(payload))
        }
        other => Err(format!(
            "unsupported approved action '{other}' — refusing stub execution"
        )),
    }
}
