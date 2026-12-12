//! Strictly non-blocking, constant-time BLAKE3 bearer-token-protected Admin REST API.
//!
//! Security & anti-lag guarantees:
//! - Loopback-default (`127.0.0.1:30123`), **disabled unless `admin_api_token` is configured**.
//! - Constant-time BLAKE3 token digest verification (no timing side-channel, no length leak).
//! - Strictly non-blocking pending connection table (`MAX_PENDING_ADMIN_CONNS = 16`, 2 s deadline,
//!   per-IP token-bucket rate limiter) so Slowloris clients NEVER stall the UDP game loop!
//! - Endpoints: `GET /v1/status`, `GET /v1/players`, `GET /v1/resources`, `GET /v1/audit`,
//!   `GET /v1/bans`, `GET /v1/switches`, `POST /v1/kick`, `POST /v1/warn`, `POST /v1/ban`, `POST /v1/unban`,
//!   `POST /v1/announce`, `POST /v1/console`, `POST /v1/switches`, `POST /v1/resource/start`,
//!   `POST /v1/resource/stop`, `POST /v1/resource/restart`, `POST /v1/resources/upload`.
//! - Resource pack upload is the only route allowed a body above 4 KiB: the larger cap
//!   ([`MAX_UPLOAD_BYTES`]) and longer deadline are granted only after the Bearer token, Host
//!   and Origin were verified from the headers, and only one upload may be in flight at a time.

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

/// Maximum resource pack upload body (`POST /v1/resources/upload`, 64 MiB).
pub const MAX_UPLOAD_BYTES: usize = 64 * 1024 * 1024;

/// Deadline for an authenticated resource pack upload connection.
const UPLOAD_DEADLINE: Duration = Duration::from_secs(120);

/// Maximum number of files in one uploaded resource pack.
pub const MAX_UPLOAD_FILES: usize = 4096;

/// Maximum relative path length (bytes) of one uploaded file.
const MAX_UPLOAD_PATH_LEN: usize = 240;

/// Maximum directory depth of one uploaded file.
const MAX_UPLOAD_PATH_DEPTH: usize = 16;

/// File extensions a resource pack may never contain (native code / shell scripts).
const BLOCKED_UPLOAD_EXTENSIONS: &[&str] = &[
    "exe", "dll", "asi", "sys", "drv", "ocx", "cpl", "scr", "com", "msi", "msp", "bat", "cmd",
    "ps1", "psm1", "vbs", "vbe", "wsf", "wsh", "hta", "lnk", "reg", "jar", "so", "dylib", "sh",
];

/// API route for resource pack uploads.
const UPLOAD_ROUTE: &str = "/v1/resources/upload";

/// One file of an uploaded resource pack (path already validated and normalized).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UploadedFile {
    pub rel_path: String,
    pub data: Vec<u8>,
}

/// Parsed `POST /v1/resources/upload` body (`AMPACK1` framing).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UploadedPack {
    pub name: String,
    pub overwrite: bool,
    pub start: bool,
    pub files: Vec<UploadedFile>,
}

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
    Logs {
        since: u64,
        before: u64,
        limit: usize,
        level: String,
        target: String,
    },
    GetSetup,
    StageStarter(crate::config::WorldPreset),
    SaveSetup {
        patch: SetupWizardPatch,
    },
    GetLoadingScreen,
    SetLoadingScreen {
        patch: LoadingScreenPatch,
    },
    Maintenance {
        supervisor: bool,
        body: Option<String>,
    },
    PlayerHistory {
        search: String,
        event: String,
        limit: usize,
    },
    Audit {
        limit: usize,
    },
    Bans,
    GetSwitches,
    SetSwitches {
        patch: SwitchesPatch,
    },
    GetWorldPolicy,
    SetWorldPolicy {
        patch: WorldPolicyPatch,
    },
    GetWhitelist,
    SetWhitelist {
        patch: WhitelistPatch,
    },
    Warn {
        player_id: PlayerId,
        actor: String,
        reason: String,
    },
    Kick {
        actor: String,
        player_id: PlayerId,
        reason: String,
    },
    /// `minutes` set: the ban ends by itself after that time.
    Ban {
        actor: String,
        player_id: PlayerId,
        reason: String,
        minutes: Option<u32>,
    },
    Unban {
        actor: String,
        target: String,
    },
    Announce {
        message: String,
    },
    Console {
        command: String,
    },
    StartResource {
        resource: String,
    },
    StopResource {
        resource: String,
    },
    RestartResource {
        resource: String,
    },
    UploadResource {
        pack: UploadedPack,
    },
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
    /// Read cap for this connection (raised only for an authenticated upload).
    max_total: usize,
    /// `true` once the headers of an authenticated upload were admitted.
    upload: bool,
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
                        max_total: MAX_ADMIN_REQ_BYTES,
                        upload: false,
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
                let mut tmp = [0u8; 16 * 1024];
                loop {
                    let rem = self.pending[idx]
                        .max_total
                        .saturating_sub(self.pending[idx].req_buf.len());
                    if rem == 0 {
                        if self.pending[idx].expected_total_len.is_some() {
                            ready = true;
                        } else {
                            self.pending[idx].early_error_status =
                                Some((413, r#"{"error":"payload too large"}"#));
                            ready = true;
                        }
                        break;
                    }
                    let cap = tmp.len().min(rem);
                    match self.pending[idx].stream.read(&mut tmp[..cap]) {
                        Ok(0) => {
                            ready = true;
                            break;
                        }
                        Ok(n) => {
                            self.pending[idx].req_buf.extend_from_slice(&tmp[..n]);
                            if self.pending[idx].expected_total_len.is_none()
                                && let Some(hdr_end) = self.pending[idx]
                                    .req_buf
                                    .windows(4)
                                    .position(|w| w == b"\r\n\r\n")
                            {
                                match parse_content_length_strict(
                                    &self.pending[idx].req_buf[..hdr_end],
                                ) {
                                    Ok(cl) => {
                                        let total = hdr_end.saturating_add(4).saturating_add(cl);
                                        if (cl > MAX_ADMIN_BODY_BYTES
                                            || total > MAX_ADMIN_REQ_BYTES)
                                            && let Err(early) =
                                                self.admit_upload(idx, hdr_end, cl, now)
                                        {
                                            self.pending[idx].early_error_status = Some(early);
                                            ready = true;
                                            break;
                                        }
                                        self.pending[idx].expected_total_len = Some(total);
                                    }
                                    Err(msg) => {
                                        self.pending[idx].early_error_status = Some((400, msg));
                                        ready = true;
                                        break;
                                    }
                                }
                            }
                            let conn = &self.pending[idx];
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
                    let upload = self.pending[idx].upload;
                    self.process_request(&raw, ip, now, upload, &mut handler)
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

    /// Decides from the headers alone whether a request with a body above the normal 4 KiB cap
    /// may continue: only an authenticated `POST /v1/resources/upload` from an allowed Host and
    /// Origin, at most [`MAX_UPLOAD_BYTES`], with no other upload in flight.
    fn admit_upload(
        &mut self,
        idx: usize,
        hdr_end: usize,
        content_length: usize,
        now: Instant,
    ) -> Result<(), (u16, &'static str)> {
        const TOO_LARGE: (u16, &str) = (413, r#"{"error":"payload too large"}"#);
        let ip = self.pending[idx].ip;
        let Ok(headers) = std::str::from_utf8(&self.pending[idx].req_buf[..hdr_end]) else {
            return Err((400, r#"{"error":"invalid UTF-8 headers"}"#));
        };
        let headers = headers.to_owned();
        let mut first = headers.lines().next().unwrap_or("").split_whitespace();
        let method = first.next().unwrap_or("");
        let path = first.next().unwrap_or("").split('?').next().unwrap_or("");
        if method != "POST" || path != UPLOAD_ROUTE {
            return Err(TOO_LARGE);
        }
        if has_duplicate_security_header(&headers) {
            return Err((400, r#"{"error":"duplicate security header"}"#));
        }
        if !is_allowed_admin_host(extract_header(&headers, "host"), self.local_addr) {
            return Err((403, r#"{"error":"forbidden host"}"#));
        }
        if !is_allowed_admin_origin(extract_header(&headers, "origin"), self.local_addr) {
            return Err((403, r#"{"error":"forbidden origin"}"#));
        }
        if self.is_auth_locked_out(ip, now) {
            return Err((429, r#"{"error":"auth throttled"}"#));
        }
        let token = extract_bearer_token(&headers).unwrap_or("");
        if !verify_token_hash_ct(&self.token_hash, token) {
            let _ = self.record_auth_failure(ip, now);
            return Err((401, r#"{"error":"unauthorized"}"#));
        }
        if content_length > MAX_UPLOAD_BYTES {
            return Err(TOO_LARGE);
        }
        if self
            .pending
            .iter()
            .enumerate()
            .any(|(i, c)| i != idx && c.upload)
        {
            return Err((503, r#"{"error":"another upload is in progress"}"#));
        }
        let conn = &mut self.pending[idx];
        let total = hdr_end + 4 + content_length;
        conn.max_total = total;
        conn.upload = true;
        conn.deadline = now + UPLOAD_DEADLINE;
        conn.req_buf
            .reserve(total.saturating_sub(conn.req_buf.len()));
        Ok(())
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
        upload_admitted: bool,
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
        if body_bytes.len() > MAX_ADMIN_BODY_BYTES && !upload_admitted {
            return build_json_response(413, r#"{"error":"payload too large"}"#);
        }
        let body_str = if body_bytes.len() > MAX_ADMIN_BODY_BYTES {
            ""
        } else {
            std::str::from_utf8(body_bytes).unwrap_or("")
        };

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
                    return build_static_response(
                        200,
                        "text/html; charset=utf-8",
                        BUILTIN_PANEL_HTML,
                    );
                }
                ("GET", "/setup") => {
                    return build_static_response(
                        200,
                        "text/html; charset=utf-8",
                        BUILTIN_SETUP_HTML,
                    );
                }
                ("GET", "/panel.css") => {
                    return build_static_response(
                        200,
                        "text/css; charset=utf-8",
                        BUILTIN_PANEL_CSS,
                    );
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
            // Only a wrong token is a guess. A request with no token is refused without counting:
            // any web page the admin opens can send those to 127.0.0.1 (no-cors fetch, CORS
            // preflight), and counting them let a page lock the admin out of their own panel.
            if !provided_token.is_empty() {
                let _ = self.record_auth_failure(ip, now);
            }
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
                let since = query.and_then(|q| parse_query_u64(q, "since")).unwrap_or(0);
                let limit = query
                    .and_then(|q| parse_query_usize(q, "limit"))
                    .unwrap_or(100)
                    .clamp(1, 256);
                let before = query.and_then(|q| parse_query_u64(q, "before")).unwrap_or(0);
                let level = query.and_then(|q| parse_query_str(q, "level")).unwrap_or_default();
                let target = query.and_then(|q| parse_query_str(q, "target")).unwrap_or_default();
                AdminApiRequest::Logs {
                    since,
                    before,
                    limit,
                    level,
                    target,
                }
            }
            ("GET", "/v1/setup") => AdminApiRequest::GetSetup,
            ("POST", "/v1/setup") => {
                let patch = parse_setup_wizard_patch(body_str);
                if find_json_field_value(body_str, "starter").is_some() {
                    use crate::config::WorldPreset;
                    let starter = parse_json_str(body_str, "starter")
                        .and_then(|value| value.parse::<WorldPreset>().ok());
                    let Some(mode) =
                        starter.filter(|m| *m != WorldPreset::Custom && patch.is_empty())
                    else {
                        return build_json_response(
                            400,
                            r#"{"error":"Choose a starter separately from live settings"}"#,
                        );
                    };
                    AdminApiRequest::StageStarter(mode)
                } else {
                    if patch.is_empty() {
                        return build_json_response(
                            400,
                            r#"{"error":"missing valid setup fields"}"#,
                        );
                    }
                    AdminApiRequest::SaveSetup { patch }
                }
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
            ("GET" | "POST", "/v1/schedule" | "/v1/supervisor") => {
                AdminApiRequest::Maintenance {
                    supervisor: path == "/v1/supervisor",
                    body: (method == "POST").then(|| body_str.to_owned()),
                }
            }
            ("GET", "/v1/players/history") => {
                let query = query.unwrap_or_default();
                let mut search = String::new();
                let mut event = "all";
                for (key, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
                    match key {
                        "q" => match decode_search(value) {
                            Some(q) => search = q,
                            None => {
                                return build_json_response(400, r#"{"error":"invalid search"}"#);
                            }
                        },
                        "type" => event = value,
                        _ => {}
                    }
                }
                AdminApiRequest::PlayerHistory {
                    search,
                    event: event.to_owned(),
                    limit: parse_query_usize(query, "limit").unwrap_or(100),
                }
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
            ("POST", "/v1/warn") => match parse_warning(body_str) {
                Ok(warning) => warning,
                Err(msg) => return build_json_response(400, &format!(r#"{{"error":"{msg}"}}"#)),
            },
            ("POST", "/v1/kick") => {
                let Some(pid) = parse_json_u16(body_str, "player_id").filter(|&id| id > 0) else {
                    return build_json_response(400, r#"{"error":"missing valid player_id"}"#);
                };
                let reason = parse_json_str(body_str, "reason")
                    .unwrap_or_else(|| "kicked via admin API".to_owned());
                AdminApiRequest::Kick {
                    actor: match staff_actor(body_str) {
                        Ok(a) => a,
                        Err(_) => return build_json_response(400, r#"{"error":"invalid actor"}"#),
                    },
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
                let minutes = match find_json_field_value(body_str, "minutes") {
                    None => None,
                    Some(_) => match parse_json_u32(body_str, "minutes")
                        .filter(|m| (1..=MAX_BAN_MINUTES).contains(m))
                    {
                        Some(m) => Some(m),
                        None => {
                            return build_json_response(
                                400,
                                r#"{"error":"minutes must be 1 to 525600 (one year)"}"#,
                            );
                        }
                    },
                };
                AdminApiRequest::Ban {
                    actor: match staff_actor(body_str) {
                        Ok(a) => a,
                        Err(_) => return build_json_response(400, r#"{"error":"invalid actor"}"#),
                    },
                    player_id: PlayerId(pid),
                    reason,
                    minutes,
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
                AdminApiRequest::Unban {
                    actor: match staff_actor(body_str) {
                        Ok(a) => a,
                        Err(_) => return build_json_response(400, r#"{"error":"invalid actor"}"#),
                    },
                    target,
                }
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
            ("POST", UPLOAD_ROUTE) => match parse_upload_pack(body_bytes) {
                Ok(pack) => AdminApiRequest::UploadResource { pack },
                Err(msg) => {
                    return build_json_response(
                        400,
                        &format!(r#"{{"error":"{}"}}"#, json_escape_min(&msg)),
                    );
                }
            },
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

/// Minimal JSON string escaping for error messages built in this module.
fn json_escape_min(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Validates one uploaded file path: relative, no `..`, no drive/UNC/absolute prefix, no control
/// characters, bounded length and depth, and not a native-code or shell-script extension.
pub fn validate_upload_path(raw: &str) -> Result<String, String> {
    if raw.contains('\\') {
        return Err(format!(
            "unsafe path '{}': backslashes are not allowed",
            raw.escape_debug()
        ));
    }
    let norm = americasm_resources::validate_relative_path(raw)
        .map_err(|_| format!("unsafe path '{}'", raw.escape_debug()))?;
    if norm.len() > MAX_UPLOAD_PATH_LEN {
        return Err(format!("path too long: '{}'", raw.escape_debug()));
    }
    if norm.split('/').count() > MAX_UPLOAD_PATH_DEPTH {
        return Err(format!("path too deep: '{}'", raw.escape_debug()));
    }
    let file_name = norm.rsplit('/').next().unwrap_or("");
    if let Some((_, ext)) = file_name.rsplit_once('.') {
        let ext = ext.to_ascii_lowercase();
        if BLOCKED_UPLOAD_EXTENSIONS.contains(&ext.as_str()) {
            return Err(format!(
                "file type .{ext} is not allowed in a resource: '{norm}'"
            ));
        }
    }
    Ok(norm)
}

/// Parses an `AMPACK1` resource pack upload body.
///
/// ```text
/// AMPACK1\n
/// name <resource-name>\n
/// overwrite 0|1\n          (optional, default 0)
/// start 0|1\n              (optional, default 1)
/// file <byte-length> <relative/path>\n<exactly byte-length bytes>   (repeated)
/// end\n
/// ```
pub fn parse_upload_pack(body: &[u8]) -> Result<UploadedPack, String> {
    fn next_line<'a>(body: &'a [u8], pos: &mut usize) -> Result<&'a str, String> {
        let rest = &body[*pos..];
        let limit = rest.len().min(512);
        let Some(nl) = rest[..limit].iter().position(|&b| b == b'\n') else {
            return Err("malformed upload: missing line end".to_owned());
        };
        let line = std::str::from_utf8(&rest[..nl])
            .map_err(|_| "malformed upload: header line is not UTF-8".to_owned())?;
        *pos += nl + 1;
        Ok(line)
    }
    fn parse_flag(v: &str) -> Result<bool, String> {
        match v {
            "0" => Ok(false),
            "1" => Ok(true),
            _ => Err("malformed upload: flags must be 0 or 1".to_owned()),
        }
    }

    let mut pos = 0usize;
    if next_line(body, &mut pos)? != "AMPACK1" {
        return Err("not an AMPACK1 upload".to_owned());
    }
    let mut pack = UploadedPack {
        start: true,
        ..UploadedPack::default()
    };
    let mut seen_lower: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut ended = false;
    while pos < body.len() {
        let line = next_line(body, &mut pos)?;
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        match key {
            "name" if pack.files.is_empty() => {
                let name = value.to_owned();
                americasm_resources::validate_resource_name(&name).map_err(|_| {
                    "invalid resource name (use letters, digits, - and _)".to_owned()
                })?;
                if name != name.trim() {
                    return Err("invalid resource name".to_owned());
                }
                pack.name = name;
            }
            "overwrite" if pack.files.is_empty() => pack.overwrite = parse_flag(value)?,
            "start" if pack.files.is_empty() => pack.start = parse_flag(value)?,
            "file" => {
                let (len_str, path) = value.split_once(' ').ok_or_else(|| {
                    "malformed upload: file line needs a length and a path".to_owned()
                })?;
                if len_str.is_empty()
                    || !len_str.bytes().all(|b| b.is_ascii_digit())
                    || len_str.len() > 10
                {
                    return Err("malformed upload: bad file length".to_owned());
                }
                let len: usize = len_str
                    .parse()
                    .map_err(|_| "malformed upload: bad file length".to_owned())?;
                let rel_path = validate_upload_path(path)?;
                if !seen_lower.insert(rel_path.to_ascii_lowercase()) {
                    return Err(format!("duplicate file in upload: '{rel_path}'"));
                }
                if pack.files.len() >= MAX_UPLOAD_FILES {
                    return Err(format!("too many files (max {MAX_UPLOAD_FILES})"));
                }
                let end = pos
                    .checked_add(len)
                    .filter(|&e| e <= body.len())
                    .ok_or_else(|| format!("upload truncated inside '{rel_path}'"))?;
                let data = &body[pos..end];
                if data.starts_with(b"MZ") || data.starts_with(b"\x7fELF") {
                    return Err(format!("native executables are not allowed: '{rel_path}'"));
                }
                pack.files.push(UploadedFile {
                    rel_path,
                    data: data.to_vec(),
                });
                pos = end;
            }
            "end" if value.is_empty() => {
                ended = true;
                break;
            }
            _ => {
                return Err(format!(
                    "malformed upload: unexpected line '{}'",
                    line.escape_debug()
                ));
            }
        }
    }
    if !ended || pos != body.len() {
        return Err("malformed upload: missing end marker or trailing data".to_owned());
    }
    if pack.name.is_empty() {
        return Err("missing resource name".to_owned());
    }
    if pack.files.is_empty() {
        return Err("upload contains no files".to_owned());
    }
    let has_manifest = pack.files.iter().any(|f| {
        matches!(
            f.rel_path.as_str(),
            "resource.toml" | "fxmanifest.lua" | "__resource.lua"
        )
    });
    if !has_manifest {
        return Err(
            "no resource.toml or fxmanifest.lua at the top of the folder (pick the resource folder itself)"
                .to_owned(),
        );
    }
    Ok(pack)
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

/// Raw value of `key`, restricted to log-filter characters (no percent-decoding).
fn parse_query_str(query: &str, key: &str) -> Option<String> {
    let (_, v) = query
        .split('&')
        .filter_map(|p| p.split_once('='))
        .find(|(k, _)| *k == key)?;
    Some(
        v.chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '.' | '-'))
            .take(64)
            .collect(),
    )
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

fn parse_json_u32(json: &str, key: &str) -> Option<u32> {
    let after = find_json_field_value(json, key)?;
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u32>().ok()
}

/// Longest timed ban: one year. Longer means permanent (leave the time out).
pub const MAX_BAN_MINUTES: u32 = 525_600;

fn parse_json_u16(json: &str, key: &str) -> Option<u16> {
    let after = find_json_field_value(json, key)?;
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u16>().ok()
}

fn decode_search(raw: &str) -> Option<String> {
    if raw.len() > 768 {
        return None;
    }
    let mut bytes = raw.bytes();
    let mut out = Vec::new();
    while let Some(b) = bytes.next() {
        out.push(match b {
            b'+' => b' ',
            b'%' => {
                let high = char::from(bytes.next()?).to_digit(16)?;
                let low = char::from(bytes.next()?).to_digit(16)?;
                u8::try_from(high * 16 + low).ok()?
            }
            _ => b,
        });
    }
    String::from_utf8(out)
        .ok()
        .filter(|s| s.len() <= 256 && !s.chars().any(char::is_control))
}

fn staff_actor(body: &str) -> Result<String, &'static str> {
    let actor = if find_json_field_value(body, "actor").is_some() {
        parse_json_str(body, "actor")
            .filter(|name| {
                (1..=32).contains(&name.len())
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            })
            .ok_or("invalid actor")?
    } else {
        "admin_http".to_owned()
    };
    Ok(actor)
}

fn parse_warning(body: &str) -> Result<AdminApiRequest, &'static str> {
    let target = find_json_field_value(body, "player_id").ok_or("missing player_id")?;
    let digits = target.bytes().take_while(u8::is_ascii_digit).count();
    if !target[digits..].trim_start().starts_with([',', '}']) {
        return Err("invalid player_id");
    }
    let player_id = target[..digits]
        .parse::<u16>()
        .ok()
        .filter(|&id| id > 0)
        .ok_or("invalid player_id")?;
    let reason = parse_json_str(body, "reason").ok_or("missing reason")?;
    let reason = reason.trim();
    if reason.is_empty() || reason.len() > 256 || reason.chars().any(char::is_control) {
        return Err("expected a single line of 1 to 256 bytes");
    }
    let actor = staff_actor(body)?;
    Ok(AdminApiRequest::Warn {
        player_id: PlayerId(player_id),
        actor,
        reason: reason.to_owned(),
    })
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
        503 => "Service Unavailable",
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
      <h2>Sign in</h2>
      <p class="muted">Paste the admin token from <code>admin_token.txt</code> in your server folder.</p>
      <form id="auth-form" class="row" autocomplete="off">
        <input id="token-input" type="password" class="input" placeholder="Admin token" aria-label="Admin token" required autofocus>
        <button id="auth-btn" type="submit" class="btn btn-primary">Sign in</button>
      </form>
      <div id="auth-err" class="err hidden" role="alert"></div>
    </section>

    <main id="panel-main" class="hidden">
      <nav class="tabbar" role="tablist" aria-label="Panel sections">
        <button type="button" class="tab-btn active" role="tab" aria-selected="true" aria-controls="tab-overview" data-tab="overview">Overview &amp; Resmon</button>
        <button type="button" class="tab-btn" role="tab" aria-selected="false" aria-controls="tab-onesync" data-tab="onesync">OneSync Infinity</button>
        <button type="button" class="tab-btn" role="tab" aria-selected="false" aria-controls="tab-anticheat" data-tab="anticheat">Anti-Cheat v2 &amp; Backups</button>
      </nav>

      <div id="tab-overview" class="tab-pane stack" role="tabpanel">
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
          <div class="card-h"><h2>Upload Resource Pack</h2></div>
          <p class="muted">Pick a resource folder that has resource.toml or fxmanifest.lua at its top (up to 64 MiB). Programs and shell scripts (.exe, .dll, .asi, .bat, .sh...) are refused. Hidden files such as .git are skipped.</p>
          <form id="up-form" class="row" autocomplete="off">
            <input id="up-files" type="file" class="input" webkitdirectory multiple aria-label="Resource folder" required>
            <input id="up-name" type="text" class="input mono" placeholder="resource name" aria-label="Resource name" maxlength="64" required>
            <label class="check"><input id="up-overwrite" type="checkbox"> Replace existing</label>
            <label class="check"><input id="up-start" type="checkbox" checked> Start it</label>
            <button id="up-btn" type="submit" class="btn btn-primary">Upload</button>
          </form>
          <div id="up-msg" class="msg" role="status" aria-live="polite"></div>
        </section>

        <section class="card">
          <div class="card-h"><h2>Live Console &amp; Log Stream</h2></div>
          <div id="log-box" class="console-box" role="log" aria-live="polite"></div>
          <form id="cmd-form" class="row" autocomplete="off">
            <input id="cmd-input" type="text" class="input mono" placeholder="status | players | resources | pcap start | backup..." aria-label="Console command" required>
            <button type="submit" class="btn btn-primary">Run</button>
          </form>
        </section>
      </div>

      <div id="tab-onesync" class="tab-pane stack hidden" role="tabpanel">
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

      <div id="tab-anticheat" class="tab-pane stack hidden" role="tabpanel">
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
          <div id="backup-msg" class="msg" role="status">No backup triggered this session.</div>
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
        <input id="setup-token" type="password" class="input" placeholder="Admin token" aria-label="Admin token" autocomplete="off">
        <button id="setup-load-btn" type="button" class="btn">Load current settings</button>
      </div>
    </section>

    <section class="card">
      <h2>Server Profile</h2>
      <form id="setup-form" class="stack">
        <label class="field"><span>Server Name</span><input id="s-name" type="text" class="input" value="AmericasM Dedicated Server" required></label>
        <div class="grid2">
          <label class="field"><span>Max Players (1 to 1024)</span><input id="s-max" type="number" min="1" max="1024" class="input" value="64"></label>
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
        <button id="setup-save-btn" type="submit" class="btn btn-primary">Save Configuration</button>
        <div id="setup-msg" class="msg" role="status" aria-live="polite"></div>
      </form>
    </section>
    <section class="card stack">
      <h2>Resources for next start</h2>
      <p>Current server setting <strong id="active-starter">Unknown</strong></p>
      <p>Save a bundled startup list and its economy settings separately. Running scripts stay active until restart. Edit custom lists in server.toml.</p>
      <label class="field"><span>Startup mode</span>
        <select id="s-preset" class="input">
          <option value="" selected>Choose a mode</option>
          <option value="rp-starter">RP Starter</option>
          <option value="freeroam">Freeroam</option>
          <option value="blank-sandbox">Blank Sandbox (no resources)</option>
        </select>
      </label>
      <button id="starter-save-btn" type="button" class="btn btn-primary">Save for next start</button>
      <div id="starter-msg" class="msg" role="status" aria-live="polite"></div>
    </section>
  </div>
  <script src="/panel.js"></script>
</body>
</html>
"#;

/// Built-in Flat Industrial Design #2 stylesheet (ZERO CSS `gradient(`!).
pub const BUILTIN_PANEL_CSS: &str = r#"* { box-sizing: border-box; margin: 0; padding: 0; }
html { color-scheme: dark; }
body { background-color: #171A21; color: #E6ECF5; font-family: "Segoe UI", system-ui, sans-serif; font-size: 14px; line-height: 1.45; }
.shell { max-width: 1120px; margin: 0 auto; padding: 20px; display: flex; flex-direction: column; gap: 16px; }
.shell.narrow { max-width: 720px; }
.topbar { display: flex; justify-content: space-between; align-items: center; gap: 12px; background-color: #161C24; border: 1px solid #2E3A4B; padding: 14px 16px; }
.brand { display: flex; align-items: center; gap: 12px; min-width: 0; }
.logo { display: inline-flex; flex: 0 0 auto; align-items: center; justify-content: center; width: 34px; height: 34px; background-color: #4C7A17; color: #FFFFFF; font-weight: 700; }
h1 { font-size: 18px; font-weight: 700; }
h2 { font-size: 15px; font-weight: 700; margin-bottom: 8px; }
.muted { color: #8B99AD; font-size: 13px; }
.mono { font-family: Consolas, ui-monospace, monospace; }
.err { color: #FCA5A5; margin-top: 8px; font-size: 13px; }
.msg { font-size: 13px; color: #9AB0C4; min-height: 19px; }
.msg.ok { color: #38B261; }
.msg.err { color: #FCA5A5; margin-top: 0; }
.card { background-color: #1B222C; border: 1px solid #2E3A4B; padding: 16px; }
.card-h { display: flex; justify-content: space-between; align-items: center; gap: 8px; margin-bottom: 10px; }
.kpis { display: grid; grid-template-columns: repeat(auto-fit, minmax(180px, 1fr)); gap: 12px; }
.kpi { background-color: #1B222C; border: 1px solid #2E3A4B; padding: 14px; }
.kpi-l { font-size: 11px; text-transform: uppercase; letter-spacing: 0.06em; color: #8B99AD; }
.kpi-v { font-size: 20px; font-weight: 700; margin-top: 4px; font-variant-numeric: tabular-nums; }
.row { display: flex; gap: 8px; align-items: center; margin-top: 8px; }
.check { display: inline-flex; gap: 6px; align-items: center; font-size: 13px; color: #C9D4E3; white-space: nowrap; }
.actions { display: flex; gap: 8px; align-items: center; }
.stack { display: flex; flex-direction: column; gap: 12px; }
.grid2 { display: grid; grid-template-columns: minmax(0, 1fr) minmax(0, 1fr); gap: 12px; }
.field { display: flex; flex-direction: column; gap: 4px; font-size: 13px; min-width: 0; }
.input { background-color: #11161E; color: #E6ECF5; border: 1px solid #2E3A4B; padding: 8px 10px; font-size: 13px; font-family: inherit; flex: 1 1 auto; min-width: 0; }
.input.mono { font-family: Consolas, ui-monospace, monospace; }
.field .input { width: 100%; }
.input::placeholder { color: #6B7E91; }
.btn { display: inline-flex; align-items: center; justify-content: center; background-color: #232C39; color: #E6ECF5; border: 1px solid #2E3A4B; padding: 8px 12px; font-size: 13px; font-weight: 600; font-family: inherit; cursor: pointer; text-decoration: none; white-space: nowrap; }
.btn:hover { background-color: #2A3545; }
.btn-primary { background-color: #4C7A17; border-color: #4C7A17; color: #FFFFFF; }
.btn-primary:hover { background-color: #3F6513; border-color: #3F6513; }
.btn-primary:active { background-color: #375811; border-color: #375811; }
.btn-danger { background-color: #7F1D1D; border-color: #D94444; color: #FFFFFF; }
.btn-danger:hover { background-color: #991B1B; }
.btn:disabled { opacity: 0.5; cursor: not-allowed; pointer-events: none; }
.btn-sm { padding: 4px 8px; font-size: 12px; }
:focus-visible { outline: 2px solid #4CA3E8; outline-offset: 2px; }
.input:focus-visible { outline: 1px solid #4CA3E8; outline-offset: 0; border-color: #4CA3E8; }
.table-wrap { overflow-x: auto; }
table { width: 100%; border-collapse: collapse; font-size: 13px; font-variant-numeric: tabular-nums; }
th, td { text-align: left; padding: 8px 10px; border-bottom: 1px solid #2E3A4B; }
th { background-color: #161C24; color: #8B99AD; font-size: 11px; text-transform: uppercase; white-space: nowrap; }
td.cell-actions { white-space: nowrap; }
.console-box { background-color: #11161E; border: 1px solid #2E3A4B; height: 240px; overflow-y: auto; padding: 10px; font-family: Consolas, ui-monospace, monospace; font-size: 12px; }
.log-row { white-space: pre-wrap; margin-bottom: 3px; }
.tabbar { display: flex; gap: 6px; border-bottom: 1px solid #2E3A4B; padding-bottom: 8px; overflow-x: auto; }
.tab-btn { background-color: #1B222C; color: #9AB0C4; border: 1px solid #2E3A4B; padding: 7px 14px; font-size: 13px; font-weight: 600; font-family: inherit; cursor: pointer; white-space: nowrap; }
.tab-btn:hover { color: #E6ECF5; background-color: #232C39; }
.tab-btn.active { background-color: #2A3545; border-color: #4CA3E8; color: #F0F4F8; }
@media (max-width: 640px) {
  .shell { padding: 12px; gap: 12px; }
  .topbar { flex-wrap: wrap; }
  .grid2 { grid-template-columns: minmax(0, 1fr); }
  .row { flex-wrap: wrap; }
  .row .btn { flex: 1 1 auto; }
}
.hidden { display: none; }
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
    let res;
    try {
      res = await fetch(path, opts);
    } catch (_) {
      return { ok: false, status: 0, data: {} };
    }
    const data = await res.json().catch(function () { return {}; });
    return { ok: res.ok, status: res.status, data: data || {} };
  }
  function describe(r) {
    if (r.status === 0) { return "Can't reach the server. Check that americasm-server is still running."; }
    if (r.status === 401 || r.status === 403) { return "That admin token isn't right. Copy it again from admin_token.txt."; }
    if (r.status === 429) { return "Too many wrong tokens. Wait a minute, then try again."; }
    return String((r.data && r.data.error) || ("Request failed (HTTP " + r.status + ")."));
  }
  function setMsg(node, text, kind) {
    node.textContent = text;
    node.classList.toggle("ok", kind === "ok");
    node.classList.toggle("err", kind === "err");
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
      const msg = el("setup-msg");
      if (!token) { setMsg(msg, "Paste the admin token first.", "err"); tokIn.focus(); return; }
      sessionStorage.setItem(KEY, token);
      const r = await api("GET", "/v1/setup");
      if (r.status === 401 || r.status === 403) { sessionStorage.removeItem(KEY); }
      if (!r.ok) { setMsg(msg, describe(r), "err"); return; }
      const d = r.data || {};
      if (d.name) { el("s-name").value = d.name; }
      el("active-starter").textContent = d.preset || "Unknown";
      if (d.max_players) { el("s-max").value = String(d.max_players); }
      if (d.bind) { el("s-bind").value = d.bind; }
      if (d.visibility) { el("s-vis").value = d.visibility; }
      if (d.onesync_population_mode) { el("s-onesync").value = d.onesync_population_mode; }
      updatePortHint();
      setMsg(msg, "Loaded the current settings.", "");
    }
    updatePortHint();
    el("setup-load-btn").addEventListener("click", loadSetup);
    const starterBtn = el("starter-save-btn");
    starterBtn.addEventListener("click", async function () {
      token = tokIn.value.trim();
      const msg = el("starter-msg");
      const starter = el("s-preset").value;
      if (!token) { setMsg(msg, "Paste the admin token first.", "err"); tokIn.focus(); return; }
      if (!starter) { setMsg(msg, "Choose a startup mode.", "err"); return; }
      starterBtn.disabled = true;
      const r = await api("POST", "/v1/setup", { starter });
      starterBtn.disabled = false;
      if (r.ok && r.data && r.data.restart_required === true) {
        setMsg(msg, "Saved " + starter + " for next start. Running resources are unchanged.", "ok");
      } else {
        setMsg(msg, r.ok ? "The server did not confirm the startup list." : describe(r), "err");
      }
    });
    el("setup-form").addEventListener("submit", async function (ev) {
      ev.preventDefault();
      token = tokIn.value.trim();
      const msg = el("setup-msg");
      if (!token) { setMsg(msg, "Paste the admin token first.", "err"); tokIn.focus(); return; }
      sessionStorage.setItem(KEY, token);
      const saveBtn = el("setup-save-btn");
      saveBtn.disabled = true;
      saveBtn.textContent = "Saving...";
      const r = await api("POST", "/v1/setup", {
        name: el("s-name").value.trim(),
        max_players: Number(el("s-max").value) || 64,
        bind: el("s-bind").value.trim(),
        visibility: el("s-vis").value,
        onesync_population_mode: el("s-onesync").value
      });
      saveBtn.disabled = false;
      saveBtn.textContent = "Save Configuration";
      if (r.ok && r.data && r.data.saved_file === false) {
        setMsg(msg, "Applied to the running server, but not saved: this server reads server.cfg (or its config file is not writable). Put the same values in that file to keep them after a restart.", "err");
      } else if (r.ok) {
        setMsg(msg, "Saved to server.toml.", "ok");
      } else {
        setMsg(msg, "Couldn't save: " + describe(r), "err");
      }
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

  let armedStop = "";
  let armTimer = 0;
  function rowButton(label, cls, key) {
    const b = document.createElement("button");
    b.type = "button";
    b.className = cls;
    b.textContent = label;
    b.dataset.key = key;
    return b;
  }
  async function resourceAction(action, name, btn) {
    btn.disabled = true;
    const r = await api("POST", "/v1/resource/" + action, { resource: name });
    btn.disabled = false;
    appendLog(r.ok ? ((action === "restart" ? "Restarted " : "Stopped ") + name) : ("Couldn't " + action + " " + name + ": " + describe(r)));
    refresh();
  }

  async function refresh() {
    if (!token) { return; }
    // One request first: a wrong token must cost one failed attempt, not three (the server
    // locks the address out after five), and must not stay saved for the next poll.
    const st = await api("GET", "/v1/status");
    if (st.status === 401 || st.status === 403) {
      token = "";
      sessionStorage.removeItem(KEY);
    }
    const [rm, lg] = st.ok ? await Promise.all([
      api("GET", "/v1/resmon"),
      api("GET", "/v1/logs?since=" + logSeq + "&limit=80")
    ]) : [{ ok: false }, { ok: false }];
    if (!st.ok) {
      el("auth-card").classList.remove("hidden");
      el("panel-main").classList.add("hidden");
      el("auth-err").textContent = describe(st);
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
        tdA.className = "cell-actions";
        const name = String(r.name || "");
        const bR = rowButton("Restart", "btn btn-sm", "restart:" + name);
        bR.setAttribute("aria-label", "Restart " + name);
        bR.addEventListener("click", function () { resourceAction("restart", name, bR); });
        const armed = armedStop === name;
        const bS = rowButton(armed ? "Confirm stop" : "Stop", "btn btn-sm btn-danger", "stop:" + name);
        bS.setAttribute("aria-label", armed ? ("Confirm stopping " + name) : ("Stop " + name));
        bS.addEventListener("click", function () {
          window.clearTimeout(armTimer);
          if (armedStop !== name) {
            // Stopping a resource kicks its features for everyone: ask for a second click.
            armedStop = name;
            bS.textContent = "Confirm stop";
            bS.setAttribute("aria-label", "Confirm stopping " + name);
            armTimer = window.setTimeout(function () { armedStop = ""; refresh(); }, 4000);
            return;
          }
          armedStop = "";
          resourceAction("stop", name, bS);
        });
        tdA.appendChild(bR); tdA.appendChild(document.createTextNode(" ")); tdA.appendChild(bS);
        tr.appendChild(tdA);
        rows.push(tr);
      }
      if (rows.length === 0) {
        const tr = document.createElement("tr"); const td = document.createElement("td"); td.colSpan = 7; td.className = "muted"; td.textContent = "No running resources."; tr.appendChild(td); rows.push(tr);
      }
      // Polling rebuilds the rows: keep keyboard focus on the same button.
      const active = document.activeElement;
      const focusKey = active && tbody.contains(active) && active.dataset ? active.dataset.key : "";
      tbody.replaceChildren.apply(tbody, rows);
      if (focusKey) {
        const again = Array.prototype.find.call(tbody.querySelectorAll("button"), function (b) { return b.dataset.key === focusKey; });
        if (again) { again.focus(); }
      }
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
      for (const b of document.querySelectorAll(".tab-btn")) {
        b.classList.toggle("active", b === btn);
        b.setAttribute("aria-selected", b === btn ? "true" : "false");
      }
      for (const p of document.querySelectorAll(".tab-pane")) { p.classList.toggle("hidden", p.id !== ("tab-" + target)); }
    });
  }
  const btnBackup = el("btn-backup");
  if (btnBackup) {
    btnBackup.addEventListener("click", async function () {
      btnBackup.disabled = true;
      setMsg(el("backup-msg"), "Running SQLite hot backup...", "");
      const r = await api("POST", "/v1/backup", {});
      btnBackup.disabled = false;
      setMsg(el("backup-msg"), r.ok ? ("Backup saved: " + String(r.data.path || "OK")) : ("Backup failed: " + describe(r)), r.ok ? "ok" : "err");
      refresh();
    });
  }

  el("auth-form").addEventListener("submit", function (ev) {
    ev.preventDefault();
    token = el("token-input").value.trim();
    if (!token) {
      el("auth-err").textContent = "Paste the admin token first.";
      el("auth-err").classList.remove("hidden");
      el("token-input").focus();
      return;
    }
    sessionStorage.setItem(KEY, token);
    el("auth-err").classList.add("hidden");
    refresh();
  });
  el("btn-refresh").addEventListener("click", refresh);
  const upFiles = el("up-files");
  upFiles.addEventListener("change", function () {
    const f = upFiles.files && upFiles.files[0];
    if (f && f.webkitRelativePath) {
      const root = f.webkitRelativePath.split("/")[0];
      el("up-name").value = root.replace(/[^A-Za-z0-9_-]/g, "_").slice(0, 64);
    }
  });
  el("up-form").addEventListener("submit", async function (ev) {
    ev.preventDefault();
    const msg = el("up-msg");
    const btn = el("up-btn");
    const name = el("up-name").value.trim();
    const all = Array.prototype.slice.call(upFiles.files || []);
    const parts = ["AMPACK1\nname " + name + "\noverwrite " + (el("up-overwrite").checked ? "1" : "0") + "\nstart " + (el("up-start").checked ? "1" : "0") + "\n"];
    let total = 0;
    let count = 0;
    let skipped = 0;
    for (const f of all) {
      let rel = f.webkitRelativePath || f.name;
      const slash = rel.indexOf("/");
      if (f.webkitRelativePath && slash >= 0) { rel = rel.slice(slash + 1); }
      if (rel.split("/").some(function (p) { return p.charAt(0) === "."; })) { skipped++; continue; }
      parts.push("file " + f.size + " " + rel + "\n");
      parts.push(f);
      total += f.size;
      count++;
    }
    parts.push("end\n");
    if (!count) { setMsg(msg, "Pick a resource folder first.", "err"); return; }
    if (total > 63 * 1024 * 1024) { setMsg(msg, "That folder is too big (" + Math.round(total / 1048576) + " MiB). The limit is 64 MiB.", "err"); return; }
    btn.disabled = true;
    setMsg(msg, "Uploading " + count + " files (" + Math.max(1, Math.round(total / 1024)) + " KiB)...", "");
    let r;
    try {
      const res = await fetch("/v1/resources/upload", {
        method: "POST",
        headers: { Authorization: "Bearer " + token, "Content-Type": "application/octet-stream" },
        body: new Blob(parts, { type: "application/octet-stream" }),
        cache: "no-store"
      });
      const data = await res.json().catch(function () { return {}; });
      r = { ok: res.ok, status: res.status, data: data || {} };
    } catch (_) {
      r = { ok: false, status: 0, data: {} };
    }
    btn.disabled = false;
    if (r.ok) {
      const d = r.data;
      setMsg(msg, (d.replaced ? "Replaced " : "Installed ") + d.resource + " (" + d.files + " files)" + (d.started ? " and started it." : ".") + (skipped ? " Skipped " + skipped + " hidden files." : ""), "ok");
      appendLog("Uploaded resource " + d.resource);
    } else if (r.status === 409) {
      setMsg(msg, describe(r), "err");
    } else {
      setMsg(msg, "Upload refused: " + describe(r), "err");
    }
    refresh();
  });
  el("cmd-form").addEventListener("submit", async function (ev) {
    ev.preventDefault();
    const cmd = el("cmd-input").value.trim();
    if (!cmd) { return; }
    el("cmd-input").value = "";
    appendLog("> " + cmd);
    const r = await api("POST", "/v1/console", { command: cmd });
    appendLog(r.ok ? String(r.data.output || "OK") : ("ERROR: " + describe(r)));
    refresh();
  });
  if (token) { refresh(); }
  setInterval(refresh, 2500);
})();
"#;

#[cfg(test)]
mod tests {
    #[test]
    fn warning_route_dispatches_one_named_target_and_rejects_bad_requests() {
        use super::AdminHttpServer;
        let mut http = AdminHttpServer::bind("127.0.0.1:0", "test-admin").unwrap();
        let mut actions = Vec::new();
        let mut dispatch = |token: &str, body: &str| {
            let req = format!(
                "POST /v1/warn HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body}",
                http.local_addr(),
                body.len()
            );
            let response = http.process_request(
                req.as_bytes(),
                "127.0.0.1".parse().unwrap(),
                std::time::Instant::now(),
                false,
                &mut |request| {
                    actions.push(request);
                    (200, "{}".to_owned())
                },
            );
            String::from_utf8(response).unwrap()
        };
        let valid = r#"{"player_id":7,"actor":"moderator_1","reason":"  Mind the queue  "}"#;
        assert!(dispatch("wrong", valid).starts_with("HTTP/1.1 401"));
        let response = dispatch("test-admin", valid);
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        for invalid in [
            r#"{"player_id":0,"reason":"Hello"}"#,
            r#"{"player_id":7.5,"reason":"Hello"}"#,
            r#"{"player_id":65536,"reason":"Hello"}"#,
            r#"{"player_id":7,"reason":"  "}"#,
            r#"{"player_id":7,"reason":"line\nbreak"}"#,
            r#"{"player_id":7,"actor":"bad name","reason":"Hello"}"#,
        ] {
            let response = dispatch("test-admin", invalid);
            assert!(response.starts_with("HTTP/1.1 400"), "{response}");
        }
        assert_eq!(actions.len(), 1);
        assert_eq!(
            actions[0],
            super::AdminApiRequest::Warn {
                player_id: super::PlayerId(7),
                actor: "moderator_1".to_owned(),
                reason: "Mind the queue".to_owned(),
            }
        );
    }

    fn upload_body(name: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut b = format!("AMPACK1\nname {name}\noverwrite 0\nstart 1\n").into_bytes();
        for (p, d) in files {
            b.extend_from_slice(format!("file {} {p}\n", d.len()).as_bytes());
            b.extend_from_slice(d);
        }
        b.extend_from_slice(b"end\n");
        b
    }

    #[test]
    fn upload_pack_parses_valid_folder() {
        let body = upload_body(
            "radio",
            &[
                ("fxmanifest.lua", b"fx_version 'cerulean'\n"),
                ("html/a b.html", b"<p>"),
            ],
        );
        let pack = super::parse_upload_pack(&body).expect("valid pack");
        assert_eq!(pack.name, "radio");
        assert!(pack.start && !pack.overwrite);
        assert_eq!(pack.files[1].rel_path, "html/a b.html");
    }

    #[test]
    fn upload_pack_rejects_unsafe_content() {
        let m: (&str, &[u8]) = ("fxmanifest.lua", b"x");
        for bad in [
            upload_body("r", &[m, ("../x.lua", b"x")]),
            upload_body("r", &[m, ("/abs.lua", b"x")]),
            upload_body("r", &[m, ("C:/x.lua", b"x")]),
            upload_body("r", &[m, ("a\\b.lua", b"x")]),
            upload_body("r", &[m, ("x.DLL", b"x")]),
            upload_body("r", &[m, ("x.lua", b"MZ\x90")]),
            upload_body("r", &[m, ("FXMANIFEST.lua", b"x")]),
            upload_body("../r", &[m]),
            upload_body("r", &[("server.lua", b"x")]),
        ] {
            assert!(super::parse_upload_pack(&bad).is_err());
        }
        let mut trailing = upload_body("r", &[m]);
        trailing.extend_from_slice(b"junk");
        assert!(super::parse_upload_pack(&trailing).is_err());
        let full = upload_body("r", &[m]);
        assert!(super::parse_upload_pack(&full[..full.len() - 4]).is_err());
    }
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

        // Requests with no token (what a web page can send) never lock the admin out.
        let tokenless = |srv: &mut AdminHttpServer, ts: Instant| -> u16 {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let req =
                format!("GET /v1/status HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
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
        for i in 0..8 {
            assert_eq!(tokenless(&mut srv, t0), 401, "tokenless attempt {i}");
        }
        assert_eq!(call(&mut srv, "real-admin-token-123", t0), 200);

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

        assert_eq!(
            post_with_origin(&mut srv, Some("https://evil.attacker.com")),
            403
        );
        assert_eq!(post_with_origin(&mut srv, Some("null")), 403);
        assert_eq!(
            post_with_origin(&mut srv, Some(&format!("http://{addr}"))),
            200
        );
        assert_eq!(
            post_with_origin(&mut srv, Some("http://localhost:40120")),
            200
        );
        assert_eq!(post_with_origin(&mut srv, None), 200);
    }

    #[test]
    fn health_endpoint_is_unauthenticated_and_host_check_respects_bind_scope() {
        // Loopback bind strictly blocks non-loopback Host headers.
        let loopback: SocketAddr = "127.0.0.1:40120".parse().unwrap();
        assert!(is_allowed_admin_host(Some("127.0.0.1:40120"), loopback));
        assert!(is_allowed_admin_host(Some("localhost:40120"), loopback));
        assert!(!is_allowed_admin_host(Some("203.0.113.10:40120"), loopback));
        assert!(!is_allowed_admin_host(
            Some("panel.example.com:40120"),
            loopback
        ));

        // Explicit non-loopback bind (Docker/Pterodactyl 0.0.0.0) allows remote Host headers.
        let wildcard: SocketAddr = "0.0.0.0:40120".parse().unwrap();
        assert!(is_allowed_admin_host(Some("203.0.113.10:40120"), wildcard));
        assert!(is_allowed_admin_host(
            Some("panel.example.com:40120"),
            wildcard
        ));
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
