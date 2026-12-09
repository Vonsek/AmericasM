//! Strictly non-blocking, constant-time BLAKE3 bearer-token-protected Admin REST API.
//!
//! Security & anti-lag guarantees:
//! - Loopback-default (`127.0.0.1:30123`), **disabled unless `admin_api_token` is configured**.
//! - Constant-time BLAKE3 token digest verification (no timing side-channel, no length leak).
//! - Strictly non-blocking pending connection table (`MAX_PENDING_ADMIN_CONNS = 16`, 2 s deadline,
//!   per-IP token-bucket rate limiter) so Slowloris clients NEVER stall the UDP game loop!
//! - Endpoints: `GET /v1/status`, `GET /v1/players`, `GET /v1/resources`, `GET /v1/audit`,
//!   `GET /v1/bans`, `GET /v1/switches`, `POST /v1/kick`, `POST /v1/ban`, `POST /v1/unban`,
//!   `POST /v1/announce`, `POST /v1/console`, `POST /v1/switches`, `POST /v1/resource/start`,
//!   `POST /v1/resource/stop`, `POST /v1/resource/restart`.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

use americasm_proto::{MAX_STRING_LEN, PlayerId, SpDisableSwitches};

use crate::security::TokenBucket;

/// Default loopback bind address for the Admin REST API (disabled unless token configured).
pub const DEFAULT_ADMIN_API_BIND: &str = "127.0.0.1:30123";

/// Maximum HTTP request size (headers + JSON body = 8 KiB).
const MAX_ADMIN_REQ_BYTES: usize = 8192;

/// Maximum JSON request body size accepted by Admin REST API (4 KiB).
pub const MAX_ADMIN_BODY_BYTES: usize = 4096;

/// Maximum HTTP client response size accepted by [`admin_http_request`] (2 MiB).
const MAX_ADMIN_CLIENT_RESP_BYTES: usize = 2 * 1024 * 1024;

/// Maximum tracked distinct client IPs in the Admin HTTP rate/auth limiters.
const MAX_TRACKED_ADMIN_IPS: usize = 1024;

/// Consecutive invalid Bearer token attempts before per-IP 60 s lockout.
const MAX_ADMIN_AUTH_FAILURES: u32 = 5;

/// Per-IP auth-failure lockout duration (60 s).
const ADMIN_AUTH_LOCKOUT: Duration = Duration::from_secs(60);

/// Maximum concurrent non-blocking in-flight Admin REST API connections.
pub const MAX_PENDING_ADMIN_CONNS: usize = 16;

/// Connection deadline preventing stalled Slowloris sockets from lingering.
const CONN_DEADLINE: Duration = Duration::from_secs(2);

/// Partial update payload for `POST /v1/switches` (only supplied booleans are changed).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SwitchesPatch {
    pub disable_story_missions: Option<bool>,
    pub disable_cutscenes: Option<bool>,
    pub disable_intro_prologue: Option<bool>,
    pub disable_sp_autosave: Option<bool>,
    pub disable_character_switch: Option<bool>,
    pub disable_story_phone_sms: Option<bool>,
    pub disable_mission_markers_blips: Option<bool>,
    pub disable_sp_random_events: Option<bool>,
    pub disable_sp_criminal_profile: Option<bool>,
    pub disable_sp_story_hud: Option<bool>,
    pub disable_pause_on_menu_or_focus: Option<bool>,
    pub disable_slowmo_special_ability: Option<bool>,
    pub disable_wanted: Option<bool>,
    pub disable_sp_economy: Option<bool>,
    pub disable_sp_shops_garages: Option<bool>,
    pub disable_sp_stats: Option<bool>,
    pub server_controls_respawn: Option<bool>,
    pub disable_achievements: Option<bool>,
    pub block_platform_online: Option<bool>,
    pub server_controls_time_weather: Option<bool>,
    pub server_controls_population: Option<bool>,
}

impl SwitchesPatch {
    /// Applies every `Some(b)` field onto `target` and returns the list of modified field names.
    pub fn apply_to(&self, target: &mut SpDisableSwitches) -> Vec<&'static str> {
        let mut changed = Vec::new();
        macro_rules! apply_field {
            ($field:ident) => {
                if let Some(v) = self.$field
                    && target.$field != v
                {
                    target.$field = v;
                    changed.push(stringify!($field));
                }
            };
        }
        apply_field!(disable_story_missions);
        apply_field!(disable_cutscenes);
        apply_field!(disable_intro_prologue);
        apply_field!(disable_sp_autosave);
        apply_field!(disable_character_switch);
        apply_field!(disable_story_phone_sms);
        apply_field!(disable_mission_markers_blips);
        apply_field!(disable_sp_random_events);
        apply_field!(disable_sp_criminal_profile);
        apply_field!(disable_sp_story_hud);
        apply_field!(disable_pause_on_menu_or_focus);
        apply_field!(disable_slowmo_special_ability);
        apply_field!(disable_wanted);
        apply_field!(disable_sp_economy);
        apply_field!(disable_sp_shops_garages);
        apply_field!(disable_sp_stats);
        apply_field!(server_controls_respawn);
        apply_field!(disable_achievements);
        apply_field!(block_platform_online);
        apply_field!(server_controls_time_weather);
        apply_field!(server_controls_population);
        changed
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Allowed canonical weather preset names accepted by `POST /v1/world-policy`.
pub const VALID_WORLD_WEATHERS: &[&str] = &[
    "EXTRASUNNY",
    "CLEAR",
    "CLOUDS",
    "OVERCAST",
    "RAIN",
    "THUNDER",
    "CLEARING",
    "FOGGY",
    "SMOG",
    "SNOWLIGHT",
];

/// Partial update payload for `POST /v1/world-policy` aligned 1:1 with `americasm-webpanel` `/api/world`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WorldPolicyPatch {
    pub traffic_density: Option<u8>,
    pub ped_density: Option<u8>,
    pub enable_police: Option<bool>,
    pub purge_story: Option<bool>,
    pub disable_sp_economy: Option<bool>,
    pub pvp_friendly_fire: Option<bool>,
    pub clock_frozen: Option<bool>,
    pub clock_hour: Option<u8>,
    pub clock_minute: Option<u8>,
    pub weather: Option<String>,
}

impl WorldPolicyPatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Partial update payload for `POST /v1/whitelist`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WhitelistPatch {
    pub whitelist_only: Option<bool>,
    pub add: Option<String>,
    pub remove: Option<String>,
}

impl WhitelistPatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Partial update payload for `POST /v1/setup` (built-in txAdmin-style first-run web wizard).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SetupWizardPatch {
    pub name: Option<String>,
    pub preset: Option<String>,
    pub max_players: Option<u16>,
    pub visibility: Option<String>,
    pub bind: Option<String>,
    pub onesync_population_mode: Option<String>,
}

impl SetupWizardPatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Partial update payload for `POST /v1/loading-screen` (customizable loading screen branding).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LoadingScreenPatch {
    pub enabled: Option<bool>,
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub accent_hex: Option<String>,
    pub bg_hex: Option<String>,
    pub discord_url: Option<String>,
    pub website_url: Option<String>,
    pub tips: Option<Vec<String>>,
    pub rules: Option<Vec<String>>,
}

impl LoadingScreenPatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Parsed Admin REST request dispatched to [`crate::Server`] callback.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AdminApiRequest {
    Status,
    Metrics,
    Players,
    Resources,
    Resmon,
    Convars,
    AntiCheat,
    OneSync,
    Backup,
    Logs { since: u64, limit: usize },
    GetSetup,
    SaveSetup { patch: SetupWizardPatch },
    GetLoadingScreen,
    SetLoadingScreen { patch: LoadingScreenPatch },
    Audit { limit: usize },
    Bans,
    GetSwitches,
    SetSwitches { patch: SwitchesPatch },
    GetWorldPolicy,
    SetWorldPolicy { patch: WorldPolicyPatch },
    GetWhitelist,
    SetWhitelist { patch: WhitelistPatch },
    Kick { player_id: PlayerId, reason: String },
    Ban { player_id: PlayerId, reason: String },
    Unban { target: String },
    Announce { message: String },
    Console { command: String },
    StartResource { resource: String },
    StopResource { resource: String },
    RestartResource { resource: String },
}

enum Phase {
    Reading,
    Writing,
}

struct PendingAdminConn {
    stream: TcpStream,
    ip: IpAddr,
    req_buf: Vec<u8>,
    expected_total_len: Option<usize>,
    early_error_status: Option<(u16, &'static str)>,
    resp_buf: Vec<u8>,
    resp_written: usize,
    phase: Phase,
    deadline: Instant,
}

struct TrackedAdminBucket {
    bucket: TokenBucket,
    last_seen: Instant,
    /// Last time this bucket denied a request (such entries are evicted last).
    throttled_at: Option<Instant>,
}

struct AdminAuthFailureWindow {
    count: u32,
    window_start: Instant,
    locked_until: Option<Instant>,
}

/// Strictly non-blocking bearer-token-authenticated Admin REST API & optional built-in Web Panel server.
pub struct AdminHttpServer {
    listener: TcpListener,
    local_addr: SocketAddr,
    token_hash: [u8; 32],
    serve_web_ui: bool,
    ip_buckets: HashMap<IpAddr, TrackedAdminBucket>,
    auth_failures: HashMap<IpAddr, AdminAuthFailureWindow>,
    pending: Vec<PendingAdminConn>,
}

impl AdminHttpServer {
    /// Binds a non-blocking Admin REST API listener requiring `Authorization: Bearer <token>`.
    pub fn bind(bind_addr: &str, token: &str) -> io::Result<Self> {
        Self::bind_with_ui(bind_addr, token, false)
    }

    /// Binds the built-in localhost Web Admin Panel + `/setup` first-run web wizard listener
    /// (Flat Industrial Design #2, strict CSP `default-src 'self'`, Bearer auth on `/v1/*`).
    pub fn bind_web_panel(bind_addr: &str, token: &str) -> io::Result<Self> {
        Self::bind_with_ui(bind_addr, token, true)
    }

    fn bind_with_ui(bind_addr: &str, token: &str, serve_web_ui: bool) -> io::Result<Self> {
        if token.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "admin_api_token must not be empty",
            ));
        }
        let listener = TcpListener::bind(bind_addr)?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;
        let token_hash = *blake3::hash(token.as_bytes()).as_bytes();
        Ok(Self {
            listener,
            local_addr,
            token_hash,
            serve_web_ui,
            ip_buckets: HashMap::new(),
            auth_failures: HashMap::new(),
            pending: Vec::with_capacity(MAX_PENDING_ADMIN_CONNS),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Advances non-blocking Admin REST connections without ever blocking `Server::step()`.
    pub fn poll<F>(&mut self, now: Instant, mut handler: F)
    where
        F: FnMut(AdminApiRequest) -> (u16, String),
    {
        for _ in 0..8 {
            if self.pending.len() >= MAX_PENDING_ADMIN_CONNS {
                break;
            }
            match self.listener.accept() {
                Ok((stream, peer)) => {
                    if stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    self.pending.push(PendingAdminConn {
                        stream,
                        ip: crate::bans::canonicalize_ip(peer.ip()),
                        req_buf: Vec::with_capacity(512),
                        expected_total_len: None,
                        early_error_status: None,
                        resp_buf: Vec::new(),
                        resp_written: 0,
                        phase: Phase::Reading,
                        deadline: now + CONN_DEADLINE,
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

        let mut idx = 0usize;
        while idx < self.pending.len() {
            if now >= self.pending[idx].deadline {
                let _ = self.pending[idx].stream.shutdown(Shutdown::Both);
                self.pending.swap_remove(idx);
                continue;
            }

            let mut done = false;
            let mut ready = false;

            if matches!(self.pending[idx].phase, Phase::Reading) {
                let mut tmp = [0u8; 1024];
                loop {
                    let rem = MAX_ADMIN_REQ_BYTES.saturating_sub(self.pending[idx].req_buf.len());
                    if rem == 0 {
                        self.pending[idx].early_error_status =
                            Some((413, r#"{"error":"payload too large"}"#));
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
                                match parse_content_length_strict(&conn.req_buf[..hdr_end]) {
                                    Ok(cl) if cl > MAX_ADMIN_BODY_BYTES => {
                                        conn.early_error_status =
                                            Some((413, r#"{"error":"payload too large"}"#));
                                        ready = true;
                                        break;
                                    }
                                    Ok(cl) => {
                                        let total = hdr_end.saturating_add(4).saturating_add(cl);
                                        if total > MAX_ADMIN_REQ_BYTES {
                                            conn.early_error_status =
                                                Some((413, r#"{"error":"payload too large"}"#));
                                            ready = true;
                                            break;
                                        }
                                        conn.expected_total_len = Some(total);
                                    }
                                    Err(msg) => {
                                        conn.early_error_status = Some((400, msg));
                                        ready = true;
                                        break;
                                    }
                                }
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
                let early = self.pending[idx].early_error_status;
                let allowed = self.allow_ip(ip, now);
                let resp = if !allowed {
                    build_json_response(429, r#"{"error":"rate limit exceeded"}"#)
                } else if let Some((status, err_json)) = early {
                    build_json_response(status, err_json)
                } else {
                    let raw = std::mem::take(&mut self.pending[idx].req_buf);
                    self.process_request(&raw, ip, now, &mut handler)
                };
                self.pending[idx].resp_buf = resp;
                self.pending[idx].resp_written = 0;
                self.pending[idx].phase = Phase::Writing;
            }

            if !done && matches!(self.pending[idx].phase, Phase::Writing) {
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

    fn allow_ip(&mut self, ip: IpAddr, now: Instant) -> bool {
        let ip = crate::asset_http::limiter_key(ip);
        if self.ip_buckets.len() >= MAX_TRACKED_ADMIN_IPS && !self.ip_buckets.contains_key(&ip) {
            self.ip_buckets.retain(|_, b| {
                now.saturating_duration_since(b.last_seen) < Duration::from_secs(60)
            });
            if self.ip_buckets.len() >= MAX_TRACKED_ADMIN_IPS {
                // Admit the new source by evicting the least-recently-seen entry, sparing
                // recently throttled ones so an IP rotation flood cannot reset active limits.
                let victim = self
                    .ip_buckets
                    .iter()
                    .min_by_key(|(_, b)| {
                        let throttled = b.throttled_at.is_some_and(|t| {
                            now.saturating_duration_since(t) < Duration::from_secs(60)
                        });
                        (throttled, b.last_seen)
                    })
                    .map(|(k, _)| *k);
                if let Some(k) = victim {
                    self.ip_buckets.remove(&k);
                }
            }
        }
        let tracked = self
            .ip_buckets
            .entry(ip)
            .or_insert_with(|| TrackedAdminBucket {
                bucket: TokenBucket::new(30.0, 15.0, now),
                last_seen: now,
                throttled_at: None,
            });
        tracked.last_seen = now;
        let ok = tracked.bucket.allow(1.0, now);
        if !ok {
            tracked.throttled_at = Some(now);
        }
        ok
    }

    fn is_auth_locked_out(&mut self, ip: IpAddr, now: Instant) -> bool {
        let ip = crate::asset_http::limiter_key(ip);
        // An untracked source (including when the table is full) has no recorded failures.
        self.auth_failures
            .get(&ip)
            .is_some_and(|w| w.locked_until.is_some_and(|until| now < until))
    }

    fn record_auth_failure(&mut self, ip: IpAddr, now: Instant) -> bool {
        let ip = crate::asset_http::limiter_key(ip);
        if self.auth_failures.len() >= MAX_TRACKED_ADMIN_IPS
            && !self.auth_failures.contains_key(&ip)
        {
            self.auth_failures.retain(|_, w| {
                w.locked_until.is_some_and(|until| now < until)
                    || now.saturating_duration_since(w.window_start) < ADMIN_AUTH_LOCKOUT
            });
            if self.auth_failures.len() >= MAX_TRACKED_ADMIN_IPS {
                // Evict an unlocked entry first (oldest window); only if every entry is an
                // active lockout drop the one expiring soonest. Never refuse a new source.
                let victim = self
                    .auth_failures
                    .iter()
                    .min_by_key(|(_, w)| {
                        (
                            w.locked_until.is_some(),
                            w.locked_until.unwrap_or(w.window_start),
                        )
                    })
                    .map(|(k, _)| *k);
                if let Some(k) = victim {
                    self.auth_failures.remove(&k);
                }
            }
        }
        let w = self
            .auth_failures
            .entry(ip)
            .or_insert_with(|| AdminAuthFailureWindow {
                count: 0,
                window_start: now,
                locked_until: None,
            });
        if now.saturating_duration_since(w.window_start) >= ADMIN_AUTH_LOCKOUT {
            w.count = 0;
            w.window_start = now;
            w.locked_until = None;
        }
        w.count = w.count.saturating_add(1);
        if w.count >= MAX_ADMIN_AUTH_FAILURES {
            w.locked_until = Some(now + ADMIN_AUTH_LOCKOUT);
            return true;
        }
        false
    }

    fn process_request<F>(
        &mut self,
        raw: &[u8],
        ip: IpAddr,
        now: Instant,
        handler: &mut F,
    ) -> Vec<u8>
    where
        F: FnMut(AdminApiRequest) -> (u16, String),
    {
        let Some(hdr_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            return build_json_response(400, r#"{"error":"malformed HTTP request"}"#);
        };
        let Ok(header_str) = std::str::from_utf8(&raw[..hdr_end]) else {
            return build_json_response(400, r#"{"error":"invalid UTF-8 headers"}"#);
        };
        if let Err(err_json) = parse_content_length_strict(&raw[..hdr_end]) {
            return build_json_response(400, err_json);
        }
        if has_duplicate_security_header(header_str) {
            return build_json_response(400, r#"{"error":"duplicate security header"}"#);
        }
        if !is_allowed_admin_host(extract_header(header_str, "host"), self.local_addr) {
            return build_json_response(403, r#"{"error":"forbidden host"}"#);
        }
        let body_bytes = &raw[hdr_end + 4..];
        if body_bytes.len() > MAX_ADMIN_BODY_BYTES {
            return build_json_response(413, r#"{"error":"payload too large"}"#);
        }
        let body_str = std::str::from_utf8(body_bytes).unwrap_or("");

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

        // Defense-in-depth CSRF protection: reject non-loopback Origin headers on POST /v1/*
        if method == "POST"
            && path.starts_with("/v1/")
            && !is_allowed_admin_origin(extract_header(header_str, "origin"), self.local_addr)
        {
            return build_json_response(403, r#"{"error":"forbidden origin"}"#);
        }

        // Lightweight unauthenticated liveness probe (zero secrets leaked) for Docker / Pterodactyl.
        if method == "GET" && path == "/health" {
            return build_json_response(200, r#"{"ok":true}"#);
        }

        // Public static UI assets when serving the built-in localhost Web Admin Panel / /setup wizard.
        // Every `/v1/*` API route STILL requires constant-time BLAKE3 Bearer token verification below!
        if self.serve_web_ui {
            match (method, path) {
                ("GET", "/" | "/index.html") => {
                    return build_static_response(200, "text/html; charset=utf-8", BUILTIN_PANEL_HTML);
                }
                ("GET", "/setup") => {
                    return build_static_response(200, "text/html; charset=utf-8", BUILTIN_SETUP_HTML);
                }
                ("GET", "/panel.css") => {
                    return build_static_response(200, "text/css; charset=utf-8", BUILTIN_PANEL_CSS);
                }
                ("GET", "/panel.js") => {
                    return build_static_response(
                        200,
                        "application/javascript; charset=utf-8",
                        BUILTIN_PANEL_JS,
                    );
                }
                _ => {}
            }
        }

        // Per-IP brute-force lockout checked BEFORE accepting any Bearer token.
        if self.is_auth_locked_out(ip, now) {
            return build_json_response(429, r#"{"error":"auth throttled"}"#);
        }

        // Constant-time BLAKE3 bearer token verification on EVERY API request!
        let provided_token = extract_bearer_token(header_str).unwrap_or("");
        if !verify_token_hash_ct(&self.token_hash, provided_token) {
            let _ = self.record_auth_failure(ip, now);
            return build_json_response(401, r#"{"error":"unauthorized"}"#);
        }

        let req = match (method, path) {
            ("GET", "/metrics") => AdminApiRequest::Metrics,
            ("GET", "/v1/status") => AdminApiRequest::Status,
            ("GET", "/v1/players") => AdminApiRequest::Players,
            ("GET", "/v1/resources") => AdminApiRequest::Resources,
            ("GET", "/v1/resmon") => AdminApiRequest::Resmon,
            ("GET", "/v1/convars") => AdminApiRequest::Convars,
            ("GET", "/v1/anticheat") => AdminApiRequest::AntiCheat,
            ("GET", "/v1/onesync") => AdminApiRequest::OneSync,
            ("POST", "/v1/backup") => AdminApiRequest::Backup,
            ("GET", "/v1/logs") => {
                let since = query
                    .and_then(|q| parse_query_u64(q, "since"))
                    .unwrap_or(0);
                let limit = query
                    .and_then(|q| parse_query_usize(q, "limit"))
                    .unwrap_or(100)
                    .clamp(1, 256);
                AdminApiRequest::Logs { since, limit }
            }
            ("GET", "/v1/setup") => AdminApiRequest::GetSetup,
            ("POST", "/v1/setup") => {
                let patch = parse_setup_wizard_patch(body_str);
                if patch.is_empty() {
                    return build_json_response(400, r#"{"error":"missing valid setup fields"}"#);
                }
                AdminApiRequest::SaveSetup { patch }
            }
            ("GET", "/v1/loading-screen") => AdminApiRequest::GetLoadingScreen,
            ("POST", "/v1/loading-screen") => {
                let patch = parse_loading_screen_patch(body_str);
                if patch.is_empty() {
                    return build_json_response(
                        400,
                        r#"{"error":"missing valid loading_screen fields"}"#,
                    );
                }
                AdminApiRequest::SetLoadingScreen { patch }
            }
            ("GET", "/v1/audit") => {
                let limit = query
                    .and_then(|q| parse_query_usize(q, "limit"))
                    .unwrap_or(50)
                    .clamp(1, 256);
                AdminApiRequest::Audit { limit }
            }
            ("GET", "/v1/bans") => AdminApiRequest::Bans,
            ("GET", "/v1/switches") => AdminApiRequest::GetSwitches,
            ("POST", "/v1/switches") => {
                let patch = parse_switches_patch(body_str);
                if patch.is_empty() {
                    return build_json_response(
                        400,
                        r#"{"error":"missing valid boolean switch fields"}"#,
                    );
                }
                AdminApiRequest::SetSwitches { patch }
            }
            ("GET", "/v1/world-policy") => AdminApiRequest::GetWorldPolicy,
            ("POST", "/v1/world-policy") => match parse_world_policy_patch(body_str) {
                Ok(patch) if !patch.is_empty() => AdminApiRequest::SetWorldPolicy { patch },
                Ok(_) => {
                    return build_json_response(
                        400,
                        r#"{"error":"missing valid world-policy fields"}"#,
                    );
                }
                Err(msg) => {
                    return build_json_response(400, &format!(r#"{{"error":"{msg}"}}"#));
                }
            },
            ("GET", "/v1/whitelist") => AdminApiRequest::GetWhitelist,
            ("POST", "/v1/whitelist") => match parse_whitelist_patch(body_str) {
                Ok(patch) if !patch.is_empty() => AdminApiRequest::SetWhitelist { patch },
                Ok(_) => {
                    return build_json_response(
                        400,
                        r#"{"error":"missing valid whitelist fields"}"#,
                    );
                }
                Err(msg) => {
                    return build_json_response(400, &format!(r#"{{"error":"{msg}"}}"#));
                }
            },
            ("POST", "/v1/kick") => {
                let Some(pid) = parse_json_u16(body_str, "player_id").filter(|&id| id > 0) else {
                    return build_json_response(400, r#"{"error":"missing valid player_id"}"#);
                };
                let reason = parse_json_str(body_str, "reason")
                    .unwrap_or_else(|| "kicked via admin API".to_owned());
                AdminApiRequest::Kick {
                    player_id: PlayerId(pid),
                    reason,
                }
            }
            ("POST", "/v1/ban") => {
                let Some(pid) = parse_json_u16(body_str, "player_id").filter(|&id| id > 0) else {
                    return build_json_response(400, r#"{"error":"missing valid player_id"}"#);
                };
                let reason = parse_json_str(body_str, "reason")
                    .unwrap_or_else(|| "banned via admin API".to_owned());
                AdminApiRequest::Ban {
                    player_id: PlayerId(pid),
                    reason,
                }
            }
            ("POST", "/v1/unban") => {
                let target = parse_json_str(body_str, "target")
                    .or_else(|| parse_json_str(body_str, "identity_id"))
                    .or_else(|| parse_json_str(body_str, "cta_id"))
                    .or_else(|| parse_json_str(body_str, "ip"))
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                let Some(target) = target else {
                    return build_json_response(400, r#"{"error":"missing unban target"}"#);
                };
                if target.len() > MAX_STRING_LEN {
                    return build_json_response(400, r#"{"error":"unban target too long"}"#);
                }
                AdminApiRequest::Unban { target }
            }
            ("POST", "/v1/console") => {
                let command = parse_json_str(body_str, "command")
                    .or_else(|| parse_json_str(body_str, "cmd"))
                    .or_else(|| parse_json_str(body_str, "line"))
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                let Some(command) = command else {
                    return build_json_response(400, r#"{"error":"missing console command"}"#);
                };
                if command.len() > MAX_STRING_LEN {
                    return build_json_response(400, r#"{"error":"console command too long"}"#);
                }
                AdminApiRequest::Console { command }
            }
            ("POST", "/v1/announce") => {
                let message = parse_json_str(body_str, "message")
                    .or_else(|| parse_json_str(body_str, "text"))
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                let Some(message) = message else {
                    return build_json_response(400, r#"{"error":"missing announcement message"}"#);
                };
                if message.len() > MAX_STRING_LEN {
                    return build_json_response(
                        400,
                        r#"{"error":"announcement message too long"}"#,
                    );
                }
                AdminApiRequest::Announce { message }
            }
            ("POST", "/v1/resource/start") => {
                let Some(resource) = parse_json_str(body_str, "resource")
                    .or_else(|| parse_json_str(body_str, "name"))
                    .filter(|s| !s.is_empty())
                else {
                    return build_json_response(400, r#"{"error":"missing resource name"}"#);
                };
                AdminApiRequest::StartResource { resource }
            }
            ("POST", "/v1/resource/stop") => {
                let Some(resource) = parse_json_str(body_str, "resource")
                    .or_else(|| parse_json_str(body_str, "name"))
                    .filter(|s| !s.is_empty())
                else {
                    return build_json_response(400, r#"{"error":"missing resource name"}"#);
                };
                AdminApiRequest::StopResource { resource }
            }
            ("POST", "/v1/resource/restart") => {
                let Some(resource) = parse_json_str(body_str, "resource")
                    .or_else(|| parse_json_str(body_str, "name"))
                    .filter(|s| !s.is_empty())
                else {
                    return build_json_response(400, r#"{"error":"missing resource name"}"#);
                };
                AdminApiRequest::RestartResource { resource }
            }
            _ => return build_json_response(404, r#"{"error":"not found"}"#),
        };

        let is_metrics = matches!(req, AdminApiRequest::Metrics);
        let (status, body) = handler(req);
        if is_metrics {
            build_static_response(status, "text/plain; version=0.0.4; charset=utf-8", &body)
        } else {
            build_json_response(status, &body)
        }
    }
}

/// Constant-time BLAKE3 comparison between expected token hash and candidate bearer token.
pub fn verify_token_hash_ct(expected_hash: &[u8; 32], candidate: &str) -> bool {
    let cand_hash = blake3::hash(candidate.as_bytes());
    let mut diff = 0u8;
    for (&a, &b) in expected_hash.iter().zip(cand_hash.as_bytes().iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Convenience helper for integration tests & CLI tools issuing authenticated Admin REST requests.
pub fn admin_http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    bearer_token: Option<&str>,
    body: Option<&str>,
) -> io::Result<(u16, String)> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let body_bytes = body.unwrap_or("").as_bytes();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(tok) = bearer_token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    if !body_bytes.is_empty() {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body_bytes.len()
        ));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes())?;
    if !body_bytes.is_empty() {
        stream.write_all(body_bytes)?;
    }
    stream.flush()?;

    let mut resp = Vec::new();
    (&mut stream)
        .take((MAX_ADMIN_CLIENT_RESP_BYTES as u64) + 1)
        .read_to_end(&mut resp)?;
    if resp.len() > MAX_ADMIN_CLIENT_RESP_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Admin HTTP response exceeds maximum allowed size",
        ));
    }
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed HTTP response"))?;
    let hdr = std::str::from_utf8(&resp[..split])
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let status = hdr
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing status"))?;
    let resp_body = String::from_utf8(resp[split + 4..].to_vec())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok((status, resp_body))
}

fn parse_content_length_strict(headers: &[u8]) -> Result<usize, &'static str> {
    let s = std::str::from_utf8(headers).map_err(|_| r#"{"error":"invalid UTF-8 headers"}"#)?;
    let mut cl: Option<usize> = None;
    for line in s.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            let name = k.trim();
            if name.eq_ignore_ascii_case("transfer-encoding") {
                return Err(r#"{"error":"transfer-encoding not supported"}"#);
            }
            if name.eq_ignore_ascii_case("content-length") {
                if cl.is_some() {
                    return Err(r#"{"error":"duplicate content-length"}"#);
                }
                let parsed = v
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| r#"{"error":"invalid content-length"}"#)?;
                cl = Some(parsed);
            }
        }
    }
    Ok(cl.unwrap_or(0))
}

fn has_duplicate_security_header(headers: &str) -> bool {
    let mut seen_host = false;
    let mut seen_auth = false;
    for line in headers.lines().skip(1) {
        if let Some((k, _)) = line.split_once(':') {
            let name = k.trim();
            if name.eq_ignore_ascii_case("host") {
                if seen_host {
                    return true;
                }
                seen_host = true;
            } else if name.eq_ignore_ascii_case("authorization") {
                if seen_auth {
                    return true;
                }
                seen_auth = true;
            }
        }
    }
    false
}

fn extract_header<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    for line in headers.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case(name)
        {
            return Some(v.trim());
        }
    }
    None
}

fn is_allowed_admin_host(host_header: Option<&str>, local_addr: SocketAddr) -> bool {
    let Some(raw) = host_header.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if raw.bytes().any(|b| b <= 0x20 || b == 0x7F) {
        return false;
    }
    let port_str = local_addr.port().to_string();
    let (host, port) = if let Some(rest) = raw.strip_prefix('[') {
        match rest.find(']') {
            Some(end) => {
                let h = &raw[..=end + 1];
                let after = &rest[end + 1..];
                (h, after.strip_prefix(':'))
            }
            None => return false,
        }
    } else if let Some((h, p)) = raw.rsplit_once(':')
        && !h.contains(':')
    {
        (h, Some(p))
    } else {
        (raw, None)
    };
    if !local_addr.ip().is_loopback() {
        // Explicitly bound to a non-loopback interface (e.g. 0.0.0.0 in Docker/Pterodactyl):
        // accept any syntactically safe Host header so remote operators and reverse proxies work.
        return !host.is_empty()
            && !host
                .bytes()
                .any(|b| b <= 0x20 || b == 0x7F || matches!(b, b'/' | b'\\' | b'@' | b'?' | b'#'));
    }
    match port {
        Some(p) if p == port_str => {}
        Some(_) => return false,
        None if local_addr.port() == 80 => {}
        None => return false,
    }
    let ip_str = crate::bans::canonicalize_ip(local_addr.ip()).to_string();
    let host_lc = host.to_ascii_lowercase();
    host_lc == "localhost"
        || host_lc == "127.0.0.1"
        || host_lc == "[::1]"
        || host_lc == ip_str
        || host_lc == format!("[{ip_str}]")
}

fn is_allowed_admin_origin(origin_header: Option<&str>, local_addr: SocketAddr) -> bool {
    let Some(raw) = origin_header.map(str::trim).filter(|s| !s.is_empty()) else {
        // Non-browser clients (curl, CLI, server-to-server) omit Origin.
        return true;
    };
    if raw.bytes().any(|b| b <= 0x20 || b == 0x7F) {
        return false;
    }
    let rest = if let Some(r) = raw.strip_prefix("http://") {
        r
    } else if let Some(r) = raw.strip_prefix("https://") {
        r
    } else {
        return false;
    };
    if rest.is_empty() || rest.contains('/') || rest.contains('@') {
        return false;
    }
    let host = if let Some(after_open) = rest.strip_prefix('[') {
        match after_open.find(']') {
            Some(end) => &rest[..=end + 1],
            None => return false,
        }
    } else if let Some((h, _p)) = rest.rsplit_once(':')
        && !h.contains(':')
    {
        h
    } else {
        rest
    };
    let ip_str = crate::bans::canonicalize_ip(local_addr.ip()).to_string();
    let host_lc = host.to_ascii_lowercase();
    host_lc == "localhost"
        || host_lc == "127.0.0.1"
        || host_lc == "[::1]"
        || host_lc == ip_str
        || host_lc == format!("[{ip_str}]")
}

fn extract_bearer_token(headers: &str) -> Option<&str> {
    for line in headers.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("authorization")
        {
            let val = v.trim();
            if let Some(prefix) = val.get(..7)
                && prefix.eq_ignore_ascii_case("bearer ")
            {
                return val.get(7..).map(str::trim);
            }
        }
    }
    None
}

fn parse_query_usize(query: &str, key: &str) -> Option<usize> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return v.trim().parse::<usize>().ok();
        }
    }
    None
}

fn parse_query_u64(query: &str, key: &str) -> Option<u64> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return v.trim().parse::<u64>().ok();
        }
    }
    None
}

/// Locates the value slice immediately following `"key" :` (skipping string values or escaped quotes
/// that happen to equal `key`).
fn find_json_field_value<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\"");
    let mut offset = 0usize;
    while let Some(haystack) = json.get(offset..) {
        let rel = haystack.find(&needle)?;
        let abs = offset.checked_add(rel)?;
        // Reject escaped quotes immediately before the key (count consecutive backslashes).
        let backslashes = json.as_bytes().get(..abs).map_or(0, |prefix| {
            prefix.iter().rev().take_while(|&&b| b == b'\\').count()
        });
        let after_key = abs.checked_add(needle.len())?;
        if backslashes % 2 == 0
            && let Some(rest) = json.get(after_key..)
            && let Some(after_colon) = rest.trim_start().strip_prefix(':')
        {
            return Some(after_colon.trim_start());
        }
        offset = after_key;
    }
    None
}

fn parse_json_str(json: &str, key: &str) -> Option<String> {
    let after_colon = find_json_field_value(json, key)?;
    let after_quote = after_colon.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = after_quote.chars();
    while let Some(ch) = chars.next() {
        if out.len() > MAX_ADMIN_REQ_BYTES {
            return None;
        }
        match ch {
            '\\' => match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('/') => out.push('/'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => break,
            },
            '"' => return Some(out),
            c => out.push(c),
        }
    }
    None
}

fn parse_json_u16(json: &str, key: &str) -> Option<u16> {
    let after = find_json_field_value(json, key)?;
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u16>().ok()
}

fn parse_world_policy_patch(json: &str) -> Result<WorldPolicyPatch, &'static str> {
    let weather = if let Some(raw) = parse_json_str(json, "weather") {
        let upper = raw.trim().to_ascii_uppercase();
        if !VALID_WORLD_WEATHERS.contains(&upper.as_str()) {
            return Err("invalid weather value");
        }
        Some(upper)
    } else {
        None
    };
    let traffic_density = parse_json_u16(json, "traffic_density").map(|v| v.min(100) as u8);
    let ped_density = parse_json_u16(json, "ped_density").map(|v| v.min(100) as u8);
    let clock_hour = parse_json_u16(json, "clock_hour")
        .or_else(|| parse_json_u16(json, "hour"))
        .map(|h| (h % 24) as u8);
    let clock_minute = parse_json_u16(json, "clock_minute")
        .or_else(|| parse_json_u16(json, "minute"))
        .map(|m| (m % 60) as u8);

    Ok(WorldPolicyPatch {
        traffic_density,
        ped_density,
        enable_police: parse_json_bool(json, "enable_police"),
        purge_story: parse_json_bool(json, "purge_story"),
        disable_sp_economy: parse_json_bool(json, "disable_sp_economy"),
        pvp_friendly_fire: parse_json_bool(json, "pvp_friendly_fire"),
        clock_frozen: parse_json_bool(json, "clock_frozen"),
        clock_hour,
        clock_minute,
        weather,
    })
}

fn parse_whitelist_patch(json: &str) -> Result<WhitelistPatch, &'static str> {
    let whitelist_only = parse_json_bool(json, "whitelist_only")
        .or_else(|| parse_json_bool(json, "whitelisted"))
        .or_else(|| parse_json_bool(json, "enabled"));
    let add = parse_json_str(json, "add")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let remove = parse_json_str(json, "remove")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    if let Some(ref a) = add
        && (a.len() > 128 || a.chars().any(|c| c.is_control() || c.is_whitespace()))
    {
        return Err("invalid whitelist add cta_id");
    }
    if let Some(ref r) = remove
        && (r.len() > 128 || r.chars().any(|c| c.is_control() || c.is_whitespace()))
    {
        return Err("invalid whitelist remove cta_id");
    }
    Ok(WhitelistPatch {
        whitelist_only,
        add,
        remove,
    })
}

fn parse_json_bool(json: &str, key: &str) -> Option<bool> {
    let after = find_json_field_value(json, key)?;
    if let Some(rest) = after.strip_prefix("true")
        && rest
            .as_bytes()
            .first()
            .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')
    {
        return Some(true);
    }
    if let Some(rest) = after.strip_prefix("false")
        && rest
            .as_bytes()
            .first()
            .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')
    {
        return Some(false);
    }
    None
}

fn parse_json_string_array(json: &str, key: &str) -> Option<Vec<String>> {
    let after = find_json_field_value(json, key)?;
    let rest = after.strip_prefix('[')?;
    let mut items = Vec::new();
    let mut chars = rest.chars();
    loop {
        let mut ch = loop {
            match chars.next() {
                Some(c) if c.is_ascii_whitespace() || c == ',' => continue,
                Some(c) => break c,
                None => return None,
            }
        };
        if ch == ']' {
            return Some(items);
        }
        if ch != '"' {
            return None;
        }
        let mut out = String::new();
        let mut escaped = false;
        loop {
            ch = chars.next()?;
            if escaped {
                match ch {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    other => out.push(other),
                }
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                break;
            } else {
                out.push(ch);
            }
        }
        items.push(out);
    }
}

fn parse_loading_screen_patch(json: &str) -> LoadingScreenPatch {
    LoadingScreenPatch {
        enabled: parse_json_bool(json, "enabled"),
        title: parse_json_str(json, "title"),
        subtitle: parse_json_str(json, "subtitle"),
        accent_hex: parse_json_str(json, "accent_hex"),
        bg_hex: parse_json_str(json, "bg_hex"),
        discord_url: parse_json_str(json, "discord_url"),
        website_url: parse_json_str(json, "website_url"),
        tips: parse_json_string_array(json, "tips"),
        rules: parse_json_string_array(json, "rules"),
    }
}

fn parse_switches_patch(json: &str) -> SwitchesPatch {
    SwitchesPatch {
        disable_story_missions: parse_json_bool(json, "disable_story_missions"),
        disable_cutscenes: parse_json_bool(json, "disable_cutscenes"),
        disable_intro_prologue: parse_json_bool(json, "disable_intro_prologue"),
        disable_sp_autosave: parse_json_bool(json, "disable_sp_autosave"),
        disable_character_switch: parse_json_bool(json, "disable_character_switch"),
        disable_story_phone_sms: parse_json_bool(json, "disable_story_phone_sms"),
        disable_mission_markers_blips: parse_json_bool(json, "disable_mission_markers_blips"),
        disable_sp_random_events: parse_json_bool(json, "disable_sp_random_events"),
        disable_sp_criminal_profile: parse_json_bool(json, "disable_sp_criminal_profile"),
        disable_sp_story_hud: parse_json_bool(json, "disable_sp_story_hud"),
        disable_pause_on_menu_or_focus: parse_json_bool(json, "disable_pause_on_menu_or_focus"),
        disable_slowmo_special_ability: parse_json_bool(json, "disable_slowmo_special_ability"),
        disable_wanted: parse_json_bool(json, "disable_wanted"),
        disable_sp_economy: parse_json_bool(json, "disable_sp_economy"),
        disable_sp_shops_garages: parse_json_bool(json, "disable_sp_shops_garages"),
        disable_sp_stats: parse_json_bool(json, "disable_sp_stats"),
        server_controls_respawn: parse_json_bool(json, "server_controls_respawn"),
        disable_achievements: parse_json_bool(json, "disable_achievements"),
        block_platform_online: parse_json_bool(json, "block_platform_online"),
        server_controls_time_weather: parse_json_bool(json, "server_controls_time_weather"),
        server_controls_population: parse_json_bool(json, "server_controls_population"),
    }
}

fn build_json_response(status: u16, body: &str) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nX-Frame-Options: DENY\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut out = Vec::with_capacity(head.len() + body.len());
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(body.as_bytes());
    out
}

fn build_static_response(status: u16, content_type: &str, body: &str) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Content-Security-Policy: default-src 'self'; style-src 'self'; script-src 'self'; frame-ancestors 'none'\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let mut out = Vec::with_capacity(head.len() + body.len());
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(body.as_bytes());
    out
}

fn parse_setup_wizard_patch(body: &str) -> SetupWizardPatch {
    SetupWizardPatch {
        name: parse_json_str(body, "name")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && s.len() <= MAX_STRING_LEN),
        preset: parse_json_str(body, "preset")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
        max_players: parse_json_u16(body, "max_players").filter(|&n| (1..=1024).contains(&n)),
        visibility: parse_json_str(body, "visibility")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
        bind: parse_json_str(body, "bind")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && s.len() <= 64),
        onesync_population_mode: parse_json_str(body, "onesync_population_mode")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
    }
}

/// Built-in localhost Web Admin Panel HTML (Flat Industrial Design #2, strict CSP, zero inline JS).
pub const BUILTIN_PANEL_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>AmericasM Localhost Admin Panel</title>
  <link rel="stylesheet" href="/panel.css">
</head>
<body data-page="panel">
  <div class="shell">
    <header class="topbar">
      <div class="brand">
        <span class="logo">AM</span>
        <div>
          <h1>AmericasM Server Admin</h1>
          <div id="srv-sub" class="muted">Built-in Localhost Control Plane</div>
        </div>
      </div>
      <div class="actions">
        <a href="/setup" class="btn">Setup Wizard</a>
        <button id="btn-refresh" type="button" class="btn btn-primary">Refresh</button>
      </div>
    </header>

    <section id="auth-card" class="card">
      <h2>Authenticate (admin_token.txt)</h2>
      <p class="muted">Paste the Bearer token from <code>admin_token.txt</code> in your server folder.</p>
      <form id="auth-form" class="row" autocomplete="off">
        <input id="token-input" type="password" class="input" placeholder="Admin Bearer token..." required>
        <button type="submit" class="btn btn-primary">Connect</button>
      </form>
      <div id="auth-err" class="err hidden"></div>
    </section>

    <main id="panel-main" class="hidden">
      <nav class="tabbar" role="tablist">
        <button type="button" class="tab-btn active" data-tab="overview">Overview &amp; Resmon</button>
        <button type="button" class="tab-btn" data-tab="onesync">OneSync Infinity</button>
        <button type="button" class="tab-btn" data-tab="anticheat">Anti-Cheat v2 &amp; Backups</button>
      </nav>

      <div id="tab-overview" class="tab-pane stack">
        <div class="kpis">
          <div class="kpi"><div class="kpi-l">Players</div><div id="k-players" class="kpi-v">0 / 64</div></div>
          <div class="kpi"><div class="kpi-l">Tick Health</div><div id="k-tick" class="kpi-v">25 Hz · 0 us</div></div>
          <div class="kpi"><div class="kpi-l">Resources</div><div id="k-res" class="kpi-v">0</div></div>
          <div class="kpi"><div class="kpi-l">Entities</div><div id="k-ent" class="kpi-v">0</div></div>
        </div>

        <section class="card">
          <div class="card-h"><h2>Performance (resmon) &amp; Hot-Reload</h2></div>
          <div class="table-wrap">
            <table>
              <thead><tr><th>Resource</th><th>Avg (us)</th><th>Peak (us)</th><th>RAM (KiB)</th><th>Handles</th><th>Status</th><th>Actions</th></tr></thead>
              <tbody id="resmon-rows"><tr><td colspan="7" class="muted">Loading...</td></tr></tbody>
            </table>
          </div>
        </section>

        <section class="card">
          <div class="card-h"><h2>Live Console &amp; Log Stream</h2></div>
          <div id="log-box" class="console-box"></div>
          <form id="cmd-form" class="row" autocomplete="off">
            <input id="cmd-input" type="text" class="input mono" placeholder="status | players | resources | pcap start | backup..." required>
            <button type="submit" class="btn btn-primary">Run</button>
          </form>
        </section>
      </div>

      <div id="tab-onesync" class="tab-pane stack hidden">
        <div class="kpis">
          <div class="kpi"><div class="kpi-l">OneSync Mode</div><div id="os-mode" class="kpi-v">vehicles</div></div>
          <div class="kpi"><div class="kpi-l">Spatial Grid</div><div id="os-grid" class="kpi-v">0 ent · 0 cells</div></div>
          <div class="kpi"><div class="kpi-l">LOD Tiers (N/M/F)</div><div id="os-lod" class="kpi-v">0 / 0 / 0</div></div>
          <div class="kpi"><div class="kpi-l">LMP3 / V2 Peers</div><div id="os-proto" class="kpi-v">0 / 0</div></div>
        </div>
        <section class="card">
          <div class="card-h"><h2>OneSync Infinity Spatial &amp; Epoch Telemetry</h2></div>
          <div class="table-wrap">
            <table>
              <thead><tr><th>Metric</th><th>Value</th></tr></thead>
              <tbody id="onesync-rows"><tr><td colspan="2" class="muted">Loading...</td></tr></tbody>
            </table>
          </div>
        </section>
      </div>

      <div id="tab-anticheat" class="tab-pane stack hidden">
        <div class="kpis">
          <div class="kpi"><div class="kpi-l">Anti-Cheat v2</div><div id="ac-state" class="kpi-v">Enabled</div></div>
          <div class="kpi"><div class="kpi-l">Violations</div><div id="ac-count" class="kpi-v">0</div></div>
          <div class="kpi"><div class="kpi-l">Salted Bans</div><div id="ac-bans" class="kpi-v">0</div></div>
          <div class="kpi"><div class="kpi-l">PCAP Clips</div><div id="ac-pcap" class="kpi-v">0</div></div>
        </div>
        <section class="card">
          <div class="card-h">
            <h2>SQLite Hot Backup &amp; Packet Capture</h2>
            <div class="actions">
              <button id="btn-backup" type="button" class="btn btn-primary btn-sm">Run SQLite Backup</button>
            </div>
          </div>
          <div id="backup-msg" class="muted">No backup triggered this session.</div>
        </section>
        <section class="card">
          <div class="card-h"><h2>Recent Anti-Cheat v2 Findings</h2></div>
          <div class="table-wrap">
            <table>
              <thead><tr><th>Player</th><th>Rule</th><th>Action</th><th>Detail</th><th>PCAP Clip</th></tr></thead>
              <tbody id="ac-rows"><tr><td colspan="5" class="muted">No violations recorded.</td></tr></tbody>
            </table>
          </div>
        </section>
      </div>
    </main>
  </div>
  <script src="/panel.js"></script>
</body>
</html>
"#;

/// Built-in txAdmin-style First-Run Web Setup Wizard HTML (`/setup`, Flat Industrial Design #2).
pub const BUILTIN_SETUP_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>AmericasM First-Run Setup Wizard</title>
  <link rel="stylesheet" href="/panel.css">
</head>
<body data-page="setup">
  <div class="shell narrow">
    <header class="topbar">
      <div class="brand">
        <span class="logo">AM</span>
        <div>
          <h1>AmericasM Setup Wizard</h1>
          <div class="muted">Configure server.toml without editing files manually</div>
        </div>
      </div>
      <a href="/" class="btn">Back to Admin Panel</a>
    </header>

    <section class="card">
      <h2>Admin Token</h2>
      <p class="muted">Required to read and save <code>server.toml</code> (copied from <code>admin_token.txt</code>).</p>
      <div class="row">
        <input id="setup-token" type="password" class="input" placeholder="Paste admin_token.txt value...">
        <button id="setup-load-btn" type="button" class="btn">Load Current</button>
      </div>
    </section>

    <section class="card">
      <h2>Server Profile</h2>
      <form id="setup-form" class="stack">
        <label class="field"><span>Server Name</span><input id="s-name" type="text" class="input" value="AmericasM Dedicated Server" required></label>
        <label class="field"><span>Gameplay Preset</span>
          <select id="s-preset" class="input">
            <option value="rp-starter">rp-starter (Full 19-resource RP City)</option>
            <option value="freeroam" selected>freeroam (Open Sandbox + Vehicles/Chat/Voice)</option>
            <option value="blank-sandbox">blank-sandbox (Minimal Clean World)</option>
          </select>
        </label>
        <div class="grid2">
          <label class="field"><span>Max Players (1..1024)</span><input id="s-max" type="number" min="1" max="1024" class="input" value="64"></label>
          <label class="field"><span>UDP Bind Address</span><input id="s-bind" type="text" class="input mono" value="0.0.0.0:30120"></label>
        </div>
        <div class="grid2">
          <label class="field"><span>Visibility</span>
            <select id="s-vis" class="input">
              <option value="private">private (Direct Connect / LAN)</option>
              <option value="public">public (Listed on americasm.tech)</option>
              <option value="public-whitelisted">public-whitelisted (Listed + Whitelist)</option>
            </select>
          </label>
          <label class="field"><span>OneSync Population Mode</span>
            <select id="s-onesync" class="input">
              <option value="infinity">infinity (V3 80m Spatial Grid + 4-Tier LOD)</option>
              <option value="vehicles" selected>vehicles (Synced parked &amp; street cars)</option>
              <option value="full">full (Synced ambient vehicles + NPC peds)</option>
              <option value="off">off (Server-spawned entities only)</option>
            </select>
          </label>
        </div>
        <div class="card" id="setup-port-hint">Public Hosting: Open UDP 30120 (gameplay) + TCP 30122 (resource assets)</div>
        <button type="submit" class="btn btn-primary">Save Configuration</button>
        <div id="setup-msg" class="muted"></div>
      </form>
    </section>
  </div>
  <script src="/panel.js"></script>
</body>
</html>
"#;

/// Built-in Flat Industrial Design #2 stylesheet (ZERO CSS `gradient(`!).
pub const BUILTIN_PANEL_CSS: &str = r#"* { box-sizing: border-box; margin: 0; padding: 0; }
body { background-color: #171A21; color: #E6ECF5; font-family: "Segoe UI", system-ui, sans-serif; font-size: 14px; line-height: 1.45; }
.shell { max-width: 1120px; margin: 0 auto; padding: 20px; display: flex; flex-direction: column; gap: 16px; }
.shell.narrow { max-width: 720px; }
.topbar { display: flex; justify-content: space-between; align-items: center; gap: 12px; background-color: #161C24; border: 1px solid #2E3A4B; padding: 14px 16px; }
.brand { display: flex; align-items: center; gap: 12px; }
.logo { display: inline-flex; align-items: center; justify-content: center; width: 34px; height: 34px; background-color: #5B8E1C; color: #FFFFFF; font-weight: 700; border: 1px solid #6EAA24; }
h1 { font-size: 18px; font-weight: 700; }
h2 { font-size: 15px; font-weight: 700; margin-bottom: 8px; }
.muted { color: #8B99AD; font-size: 13px; }
.mono { font-family: Consolas, ui-monospace, monospace; }
.hidden { display: none; }
.err { color: #FCA5A5; margin-top: 8px; font-size: 13px; }
.card { background-color: #1B222C; border: 1px solid #2E3A4B; padding: 16px; }
.card-h { display: flex; justify-content: space-between; align-items: center; margin-bottom: 10px; }
.kpis { display: grid; grid-template-columns: repeat(auto-fit, minmax(180px, 1fr)); gap: 12px; }
.kpi { background-color: #1B222C; border: 1px solid #2E3A4B; padding: 14px; }
.kpi-l { font-size: 11px; text-transform: uppercase; letter-spacing: 0.06em; color: #8B99AD; }
.kpi-v { font-size: 20px; font-weight: 700; margin-top: 4px; font-variant-numeric: tabular-nums; }
.row { display: flex; gap: 8px; align-items: center; margin-top: 8px; }
.actions { display: flex; gap: 8px; align-items: center; }
.stack { display: flex; flex-direction: column; gap: 12px; }
.grid2 { display: grid; grid-template-columns: 1fr 1fr; gap: 12px; }
.field { display: flex; flex-direction: column; gap: 4px; font-size: 13px; }
.input { background-color: #11161E; color: #E6ECF5; border: 1px solid #2E3A4B; padding: 8px 10px; font-size: 13px; flex: 1 1 auto; }
.btn { display: inline-flex; align-items: center; justify-content: center; background-color: #232C39; color: #E6ECF5; border: 1px solid #2E3A4B; padding: 8px 12px; font-size: 13px; font-weight: 600; cursor: pointer; text-decoration: none; }
.btn:hover { background-color: #2A3545; }
.btn-primary { background-color: #5B8E1C; border-color: #6EAA24; color: #FFFFFF; }
.btn-primary:hover { background-color: #6EAA24; }
.btn-danger { background-color: #7F1D1D; border-color: #D94444; color: #FFFFFF; }
.btn-sm { padding: 4px 8px; font-size: 12px; }
.table-wrap { overflow-x: auto; }
table { width: 100%; border-collapse: collapse; font-size: 13px; font-variant-numeric: tabular-nums; }
th, td { text-align: left; padding: 8px 10px; border-bottom: 1px solid #2E3A4B; }
th { background-color: #161C24; color: #8B99AD; font-size: 11px; text-transform: uppercase; }
.console-box { background-color: #11161E; border: 1px solid #2E3A4B; height: 240px; overflow-y: auto; padding: 10px; font-family: Consolas, ui-monospace, monospace; font-size: 12px; }
.log-row { white-space: pre-wrap; margin-bottom: 3px; }
.tabbar { display: flex; gap: 6px; border-bottom: 1px solid #2E3A4B; padding-bottom: 8px; }
.tab-btn { background-color: #1B222C; color: #8B99AD; border: 1px solid #2E3A4B; padding: 7px 14px; font-size: 13px; font-weight: 600; cursor: pointer; }
.tab-btn:hover { color: #E6ECF5; background-color: #232C39; }
.tab-btn.active { background-color: #5B8E1C; border-color: #6EAA24; color: #FFFFFF; }
"#;

/// Built-in localhost Web Admin Panel + `/setup` controller (zero `innerHTML`, strict CSP).
pub const BUILTIN_PANEL_JS: &str = r#""use strict";
(function () {
  const page = document.body.dataset.page || "panel";
  const KEY = "americasm_builtin_token";
  let token = sessionStorage.getItem(KEY) || "";
  let logSeq = 0;

  function el(id) { return document.getElementById(id); }
  async function api(method, path, body) {
    const headers = { Authorization: "Bearer " + token };
    const opts = { method: method, headers: headers, cache: "no-store" };
    if (body !== undefined) {
      headers["Content-Type"] = "application/json";
      opts.body = JSON.stringify(body);
    }
    const res = await fetch(path, opts);
    const data = await res.json().catch(function () { return {}; });
    return { ok: res.ok, status: res.status, data: data };
  }

  if (page === "setup") {
    const tokIn = el("setup-token");
    if (token) { tokIn.value = token; }
    function updatePortHint() {
      const bindVal = (el("s-bind").value || "").trim();
      const parts = bindVal.split(":");
      const parsed = Number(parts[parts.length - 1]);
      const udpPort = Number.isInteger(parsed) && parsed > 0 && parsed <= 65535 ? parsed : 30120;
      const assetPort = Math.min(65535, udpPort + 2);
      const hint = el("setup-port-hint");
      if (hint) {
        hint.textContent = "Public Hosting: Open UDP " + udpPort + " (gameplay) + TCP " + assetPort + " (resource assets)";
      }
    }
    el("s-bind").addEventListener("input", updatePortHint);
    async function loadSetup() {
      token = tokIn.value.trim();
      if (token) { sessionStorage.setItem(KEY, token); }
      const r = await api("GET", "/v1/setup");
      const msg = el("setup-msg");
      if (!r.ok) { msg.textContent = "Auth failed (" + r.status + ")"; return; }
      const d = r.data || {};
      if (d.name) { el("s-name").value = d.name; }
      if (d.preset) { el("s-preset").value = d.preset; }
      if (d.max_players) { el("s-max").value = String(d.max_players); }
      if (d.bind) { el("s-bind").value = d.bind; }
      if (d.visibility) { el("s-vis").value = d.visibility; }
      if (d.onesync_population_mode) { el("s-onesync").value = d.onesync_population_mode; }
      updatePortHint();
      msg.textContent = "Loaded current configuration.";
    }
    updatePortHint();
    el("setup-load-btn").addEventListener("click", loadSetup);
    el("setup-form").addEventListener("submit", async function (ev) {
      ev.preventDefault();
      token = tokIn.value.trim();
      if (token) { sessionStorage.setItem(KEY, token); }
      const r = await api("POST", "/v1/setup", {
        name: el("s-name").value.trim(),
        preset: el("s-preset").value,
        max_players: Number(el("s-max").value) || 64,
        bind: el("s-bind").value.trim(),
        visibility: el("s-vis").value,
        onesync_population_mode: el("s-onesync").value
      });
      el("setup-msg").textContent = r.ok ? "Saved configuration successfully." : ("Error: " + (r.data.error || r.status));
    });
    if (token) { loadSetup(); }
    return;
  }

  function appendLog(text) {
    const box = el("log-box");
    const div = document.createElement("div");
    div.className = "log-row";
    div.textContent = String(text);
    box.appendChild(div);
    while (box.childNodes.length > 250) { box.removeChild(box.firstChild); }
    box.scrollTop = box.scrollHeight;
  }

  async function refresh() {
    if (!token) { return; }
    const [st, rm, lg] = await Promise.all([
      api("GET", "/v1/status"),
      api("GET", "/v1/resmon"),
      api("GET", "/v1/logs?since=" + logSeq + "&limit=80")
    ]);
    if (!st.ok) {
      el("auth-card").classList.remove("hidden");
      el("panel-main").classList.add("hidden");
      el("auth-err").textContent = "Unauthorized (" + st.status + ")";
      el("auth-err").classList.remove("hidden");
      return;
    }
    el("auth-card").classList.add("hidden");
    el("panel-main").classList.remove("hidden");
    el("srv-sub").textContent = String(st.data.name || "AmericasM Server") + " · " + String(st.data.profile || "high");
    el("k-players").textContent = String(st.data.players || 0) + " / " + String(st.data.max_players || 64);
    el("k-res").textContent = String(st.data.running_resources || 0);
    if (rm.ok && rm.data) {
      el("k-tick").textContent = String(rm.data.tick_rate_hz || 25) + " Hz · " + Number(rm.data.tick_ema_us || 0).toFixed(1) + " us";
      const ent = Number(rm.data.active_vehicles || 0) + Number(rm.data.active_world_props || 0) + Number(rm.data.active_server_peds || 0);
      el("k-ent").textContent = String(ent);
      const tbody = el("resmon-rows");
      const rows = [];
      for (const r of (rm.data.resources || [])) {
        const tr = document.createElement("tr");
        const cols = [r.name, Number(r.avg_us || 0).toFixed(1), String(r.peak_us || 0), Number(r.memory_kb || 0).toFixed(1), String(r.handles || 0), r.status || "running"];
        for (const c of cols) { const td = document.createElement("td"); td.textContent = String(c); tr.appendChild(td); }
        const tdA = document.createElement("td");
        const bR = document.createElement("button"); bR.type = "button"; bR.className = "btn btn-sm"; bR.textContent = "Restart";
        bR.addEventListener("click", async function () { await api("POST", "/v1/resource/restart", { resource: r.name }); refresh(); });
        const bS = document.createElement("button"); bS.type = "button"; bS.className = "btn btn-sm btn-danger"; bS.textContent = "Stop";
        bS.addEventListener("click", async function () { await api("POST", "/v1/resource/stop", { resource: r.name }); refresh(); });
        tdA.appendChild(bR); tdA.appendChild(document.createTextNode(" ")); tdA.appendChild(bS);
        tr.appendChild(tdA);
        rows.push(tr);
      }
      if (rows.length === 0) {
        const tr = document.createElement("tr"); const td = document.createElement("td"); td.colSpan = 7; td.className = "muted"; td.textContent = "No running resources."; tr.appendChild(td); rows.push(tr);
      }
      tbody.replaceChildren.apply(tbody, rows);
    }
    if (lg.ok && lg.data && Array.isArray(lg.data.entries)) {
      if (typeof lg.data.latest_seq === "number" && lg.data.latest_seq > logSeq) { logSeq = lg.data.latest_seq; }
      for (const e of lg.data.entries) {
        appendLog("[" + String(e.level || "INFO") + "] [" + String(e.target || "server") + "] " + String(e.message || ""));
      }
    }
    const [os, ac] = await Promise.all([api("GET", "/v1/onesync"), api("GET", "/v1/anticheat")]);
    if (os.ok && os.data) {
      el("os-mode").textContent = String(os.data.mode || "vehicles");
      el("os-grid").textContent = String(os.data.entities || 0) + " ent · " + String(os.data.cells || 0) + " cells";
      el("os-lod").textContent = String(os.data.near_scoped || 0) + " / " + String(os.data.mid_scoped || 0) + " / " + String(os.data.far_scoped || 0);
      el("os-proto").textContent = String(os.data.lmp3_clients || 0) + " / " + String(os.data.v2_clients || 0);
      const osBody = el("onesync-rows");
      const osRows = [];
      const pairs = [
        ["Population Zones (160m)", os.data.population_zones],
        ["Scope Enters (total)", os.data.scope_enters_total],
        ["Scope Leaves (total)", os.data.scope_leaves_total],
        ["Epoch Migrations (total)", os.data.epoch_migrations_total],
        ["Stale Epoch Rejects (total)", os.data.stale_epoch_rejects_total],
        ["Hard Caps (peds / vehicles)", String(os.data.max_peds_cap || 64) + " / " + String(os.data.max_vehicles_cap || 64)]
      ];
      for (const p of pairs) {
        const tr = document.createElement("tr");
        const td1 = document.createElement("td"); td1.textContent = String(p[0]);
        const td2 = document.createElement("td"); td2.className = "mono"; td2.textContent = String(p[1] ?? 0);
        tr.appendChild(td1); tr.appendChild(td2); osRows.push(tr);
      }
      osBody.replaceChildren.apply(osBody, osRows);
    }
    if (ac.ok && ac.data) {
      el("ac-state").textContent = ac.data.enabled ? "Enabled" : "Disabled";
      el("ac-count").textContent = String(ac.data.violations_total || 0);
      el("ac-bans").textContent = String(ac.data.salted_ban_records || 0);
      el("ac-pcap").textContent = String(ac.data.pcap_clips_captured || 0);
      if (ac.data.last_backup_path) {
        el("backup-msg").textContent = "Last backup: " + String(ac.data.last_backup_path);
      }
      const acBody = el("ac-rows");
      const acRows = [];
      for (const f of (ac.data.recent || [])) {
        const tr = document.createElement("tr");
        const cols = [String(f.player_id || 0), String(f.rule || ""), String(f.action || ""), String(f.detail || ""), String(f.clip_path || "-")];
        for (const c of cols) { const td = document.createElement("td"); td.textContent = c; tr.appendChild(td); }
        acRows.push(tr);
      }
      if (acRows.length === 0) {
        const tr = document.createElement("tr"); const td = document.createElement("td"); td.colSpan = 5; td.className = "muted"; td.textContent = "No violations recorded."; tr.appendChild(td); acRows.push(tr);
      }
      acBody.replaceChildren.apply(acBody, acRows);
    }
  }

  for (const btn of document.querySelectorAll(".tab-btn")) {
    btn.addEventListener("click", function () {
      const target = btn.dataset.tab;
      for (const b of document.querySelectorAll(".tab-btn")) { b.classList.toggle("active", b === btn); }
      for (const p of document.querySelectorAll(".tab-pane")) { p.classList.toggle("hidden", p.id !== ("tab-" + target)); }
    });
  }
  const btnBackup = el("btn-backup");
  if (btnBackup) {
    btnBackup.addEventListener("click", async function () {
      el("backup-msg").textContent = "Running SQLite hot backup...";
      const r = await api("POST", "/v1/backup", {});
      el("backup-msg").textContent = r.ok ? ("Backup saved: " + String(r.data.path || "OK")) : ("Backup failed: " + String(r.data.error || r.status));
      refresh();
    });
  }

  el("auth-form").addEventListener("submit", function (ev) {
    ev.preventDefault();
    token = el("token-input").value.trim();
    sessionStorage.setItem(KEY, token);
    el("auth-err").classList.add("hidden");
    refresh();
  });
  el("btn-refresh").addEventListener("click", refresh);
  el("cmd-form").addEventListener("submit", async function (ev) {
    ev.preventDefault();
    const cmd = el("cmd-input").value.trim();
    if (!cmd) { return; }
    el("cmd-input").value = "";
    appendLog("> " + cmd);
    const r = await api("POST", "/v1/console", { command: cmd });
    appendLog(r.ok ? String(r.data.output || "OK") : ("ERROR: " + String(r.data.error || r.status)));
    refresh();
  });
  if (token) { refresh(); }
  setInterval(refresh, 2500);
})();
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_blake3_token_verification() {
        let hash = *blake3::hash(b"super-secret-admin-token").as_bytes();
        assert!(verify_token_hash_ct(&hash, "super-secret-admin-token"));
        assert!(!verify_token_hash_ct(&hash, "super-secret-admin-tokeN"));
        assert!(!verify_token_hash_ct(&hash, "short"));
        assert!(!verify_token_hash_ct(&hash, ""));
    }

    #[test]
    fn extract_bearer_token_handles_multibyte_utf8_without_panic() {
        // Multi-byte UTF-8 straddling byte index 7 must never panic.
        assert_eq!(
            extract_bearer_token(
                "GET /v1/status HTTP/1.1\r\nAuthorization: \u{00e5}\u{00e4}\u{00f6}\u{00e5}\u{00e4}\u{00f6}\r\n"
            ),
            None
        );
        assert_eq!(
            extract_bearer_token("GET /v1/status HTTP/1.1\r\nAuthorization: Bearer tok-123\r\n"),
            Some("tok-123")
        );
    }

    #[test]
    fn json_field_parser_ignores_matching_string_values_and_escaped_keys() {
        let body = r#"{"reason":"player_id","note":"\"message\": \"fake\"","player_id":7,"message":"real"}"#;
        assert_eq!(parse_json_u16(body, "player_id"), Some(7));
        assert_eq!(parse_json_str(body, "message").as_deref(), Some("real"));
        assert_eq!(parse_json_str(body, "reason").as_deref(), Some("player_id"));
    }

    #[test]
    fn switches_patch_parses_and_applies_booleans_strictly() {
        let body = r#"{"disable_wanted":true,"server_controls_population":false,"disable_sp_criminal_profile":false,"disable_sp_story_hud":false,"note":"\"disable_wanted\":false"}"#;
        let patch = parse_switches_patch(body);
        assert_eq!(patch.disable_wanted, Some(true));
        assert_eq!(patch.server_controls_population, Some(false));
        assert_eq!(patch.disable_sp_criminal_profile, Some(false));
        assert_eq!(patch.disable_sp_story_hud, Some(false));
        assert_eq!(patch.disable_sp_economy, None);
        let mut sw = SpDisableSwitches::default();
        let changed = patch.apply_to(&mut sw);
        assert!(sw.disable_wanted);
        assert!(!sw.server_controls_population);
        assert!(!sw.disable_sp_criminal_profile);
        assert!(!sw.disable_sp_story_hud);
        assert_eq!(
            changed,
            vec![
                "disable_sp_criminal_profile",
                "disable_sp_story_hud",
                "disable_wanted"
            ]
        );
    }

    #[test]
    fn rejects_duplicate_content_length_transfer_encoding_and_oversized_body() {
        let mut srv = AdminHttpServer::bind("127.0.0.1:0", "sec15-admin-secret-token").unwrap();
        let addr = srv.local_addr();
        let t0 = Instant::now();

        let send_raw = |srv: &mut AdminHttpServer, raw: &str| -> String {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            s.write_all(raw.as_bytes()).unwrap();
            for _ in 0..40 {
                srv.poll(t0, |_| (200, r#"{"ok":true}"#.to_owned()));
                std::thread::sleep(Duration::from_millis(2));
            }
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            out
        };

        // Duplicate Content-Length -> 400
        let dup_cl = format!(
            "POST /v1/announce HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer sec15-admin-secret-token\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\n{{}}"
        );
        assert!(send_raw(&mut srv, &dup_cl).starts_with("HTTP/1.1 400"));

        // Transfer-Encoding -> 400
        let te = format!(
            "POST /v1/announce HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer sec15-admin-secret-token\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
        );
        assert!(send_raw(&mut srv, &te).starts_with("HTTP/1.1 400"));

        // Oversized Content-Length > MAX_ADMIN_BODY_BYTES -> 413
        let big = format!(
            "POST /v1/announce HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer sec15-admin-secret-token\r\nContent-Length: {}\r\n\r\n",
            MAX_ADMIN_BODY_BYTES + 100
        );
        assert!(send_raw(&mut srv, &big).starts_with("HTTP/1.1 413"));

        // Foreign Host (DNS rebinding) -> 403
        let bad_host = "GET /v1/status HTTP/1.1\r\nHost: evil.attacker.tld\r\nAuthorization: Bearer sec15-admin-secret-token\r\n\r\n";
        assert!(send_raw(&mut srv, bad_host).starts_with("HTTP/1.1 403"));
    }

    #[test]
    fn auth_failure_throttle_locks_out_after_five_bad_tokens() {
        let mut srv = AdminHttpServer::bind("127.0.0.1:0", "real-admin-token-123").unwrap();
        let addr = srv.local_addr();
        let t0 = Instant::now();

        let call = |srv: &mut AdminHttpServer, tok: &str, ts: Instant| -> u16 {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let req = format!(
                "GET /v1/status HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {tok}\r\nConnection: close\r\n\r\n"
            );
            s.write_all(req.as_bytes()).unwrap();
            for _ in 0..40 {
                srv.poll(ts, |_| (200, r#"{"ok":true}"#.to_owned()));
                std::thread::sleep(Duration::from_millis(2));
            }
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            out.lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|c| c.parse().ok())
                .unwrap_or(0)
        };

        for i in 0..5 {
            assert_eq!(call(&mut srv, "wrong-token", t0), 401, "attempt {i}");
        }
        // 6th request even with VALID token returns 429 until lockout expires!
        assert_eq!(call(&mut srv, "real-admin-token-123", t0), 429);
        // After 61 s window expires, valid token succeeds (200)
        assert_eq!(
            call(
                &mut srv,
                "real-admin-token-123",
                t0 + Duration::from_secs(61)
            ),
            200
        );
    }

    #[test]
    fn post_v1_rejects_non_loopback_origin_with_403_and_allows_loopback() {
        let mut srv = AdminHttpServer::bind("127.0.0.1:0", "origin-test-token").unwrap();
        let addr = srv.local_addr();
        let t0 = Instant::now();

        let post_with_origin = |srv: &mut AdminHttpServer, origin: Option<&str>| -> u16 {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let body = r#"{"command":"status"}"#;
            let origin_hdr = origin
                .map(|o| format!("Origin: {o}\r\n"))
                .unwrap_or_default();
            let req = format!(
                "POST /v1/console HTTP/1.1\r\nHost: {addr}\r\n{origin_hdr}Authorization: Bearer origin-test-token\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            s.write_all(req.as_bytes()).unwrap();
            for _ in 0..40 {
                srv.poll(t0, |_| (200, r#"{"ok":true}"#.to_owned()));
                std::thread::sleep(Duration::from_millis(2));
            }
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            out.lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|c| c.parse().ok())
                .unwrap_or(0)
        };

        assert_eq!(post_with_origin(&mut srv, Some("https://evil.attacker.com")), 403);
        assert_eq!(post_with_origin(&mut srv, Some("null")), 403);
        assert_eq!(post_with_origin(&mut srv, Some(&format!("http://{addr}"))), 200);
        assert_eq!(post_with_origin(&mut srv, Some("http://localhost:40120")), 200);
        assert_eq!(post_with_origin(&mut srv, None), 200);
    }

    #[test]
    fn health_endpoint_is_unauthenticated_and_host_check_respects_bind_scope() {
        // Loopback bind strictly blocks non-loopback Host headers.
        let loopback: SocketAddr = "127.0.0.1:40120".parse().unwrap();
        assert!(is_allowed_admin_host(Some("127.0.0.1:40120"), loopback));
        assert!(is_allowed_admin_host(Some("localhost:40120"), loopback));
        assert!(!is_allowed_admin_host(Some("203.0.113.10:40120"), loopback));
        assert!(!is_allowed_admin_host(Some("panel.example.com:40120"), loopback));

        // Explicit non-loopback bind (Docker/Pterodactyl 0.0.0.0) allows remote Host headers.
        let wildcard: SocketAddr = "0.0.0.0:40120".parse().unwrap();
        assert!(is_allowed_admin_host(Some("203.0.113.10:40120"), wildcard));
        assert!(is_allowed_admin_host(Some("panel.example.com:40120"), wildcard));
        assert!(is_allowed_admin_host(Some("127.0.0.1:40120"), wildcard));
        assert!(!is_allowed_admin_host(Some("evil/path:40120"), wildcard));
        assert!(!is_allowed_admin_host(None, wildcard));

        // Live unauthenticated GET /health returns 200 {"ok":true} even on non-WebPanel admin listener.
        let mut srv = AdminHttpServer::bind("127.0.0.1:0", "health-secret-token").unwrap();
        let addr = srv.local_addr();
        let t0 = Instant::now();
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let req = format!("GET /health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        s.write_all(req.as_bytes()).unwrap();
        for _ in 0..40 {
            srv.poll(t0, |_| (500, "should not invoke authed handler".to_owned()));
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        assert!(out.starts_with("HTTP/1.1 200 OK"), "got: {out}");
        assert!(out.contains(r#"{"ok":true}"#), "got: {out}");
    }

    #[test]
    fn auth_lockout_is_keyed_on_ipv6_slash64() {
        let mut srv = AdminHttpServer::bind("127.0.0.1:0", "tok").expect("bind admin http");
        let now = Instant::now();
        let a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:dead:beef::7".parse().unwrap();
        for _ in 0..MAX_ADMIN_AUTH_FAILURES {
            let _ = srv.record_auth_failure(a, now);
        }
        // Rotating the interface id inside the same /64 must not escape the lockout.
        assert!(srv.is_auth_locked_out(b, now));
        assert!(!srv.is_auth_locked_out("2001:db8:1:3::1".parse().unwrap(), now));
    }

    #[test]
    fn full_limiter_tables_admit_new_sources_and_keep_active_lockouts() {
        let mut srv = AdminHttpServer::bind("127.0.0.1:0", "tok").expect("bind admin http");
        let now = Instant::now();
        let locked = IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 9));
        for _ in 0..MAX_ADMIN_AUTH_FAILURES {
            let _ = srv.record_auth_failure(locked, now);
        }
        assert!(srv.is_auth_locked_out(locked, now));
        let t1 = now + Duration::from_millis(1);
        for i in 0..(MAX_TRACKED_ADMIN_IPS + 200) {
            let decoy = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, (i >> 8) as u8, i as u8));
            let _ = srv.record_auth_failure(decoy, t1);
            let _ = srv.allow_ip(decoy, t1);
        }
        assert!(srv.auth_failures.len() <= MAX_TRACKED_ADMIN_IPS);
        assert!(srv.ip_buckets.len() <= MAX_TRACKED_ADMIN_IPS);
        // The real lockout survives the flood (idle decoys are evicted first).
        let t2 = now + Duration::from_millis(2);
        assert!(srv.is_auth_locked_out(locked, t2));
        // A brand-new legitimate source is neither locked out nor throttled.
        let fresh = IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, 99));
        assert!(!srv.is_auth_locked_out(fresh, t2));
        assert!(srv.allow_ip(fresh, t2));
        assert!(!srv.record_auth_failure(fresh, t2));
    }
}
