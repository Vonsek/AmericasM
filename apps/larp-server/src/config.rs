//! `server.toml` configuration and resource directory discovery for `larp-server`.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use larp_mp_proto::{
    BotMode, DEFAULT_GAME_BUILD_HASH, DEFAULT_PORT, MAX_ALLOWED_PLAYERS, MAX_RESOURCES_IN_WELCOME,
    ServerProfile,
};

use crate::admin_http::DEFAULT_ADMIN_API_BIND;
use crate::rcon::DEFAULT_RCON_BIND;
use crate::security::RateLimitPolicy;

/// Default broadcast snapshot tick rate in Hz.
pub const DEFAULT_TICK_RATE_HZ: u16 = 25;

/// Default client inactivity timeout in milliseconds (15 s tolerates pauses/load screens/100+ bot bursts).
pub const DEFAULT_CLIENT_TIMEOUT_MS: u64 = 15_000;

/// Maximum entries accepted in `ServerConfig::allowed_client_builds` (DoS cap on `ClientAuth`).
pub const MAX_ALLOWED_CLIENT_BUILDS: usize = 32;

/// Deterministically resolves a build identifier string from `allowed_client_builds` into a
/// 32-byte `game_build_hash` bound into the LMP2 handshake transcript:
/// - `"default"` -> [`DEFAULT_GAME_BUILD_HASH`] (`[0u8; 32]`)
/// - 64-char hex string -> decoded 32-byte digest
/// - any other non-empty build/fork tag (e.g. `"high-v1"`) -> `BLAKE3(tag)`
pub fn resolve_client_build_hash(spec: &str) -> [u8; 32] {
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
        return DEFAULT_GAME_BUILD_HASH;
    }
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut out = [0u8; 32];
        let bytes = trimmed.as_bytes();
        let mut ok = true;
        for (i, slot) in out.iter_mut().enumerate() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i * 2..i * 2 + 2])
                && let Ok(val) = u8::from_str_radix(hex, 16)
            {
                *slot = val;
            } else {
                ok = false;
                break;
            }
        }
        if ok {
            return out;
        }
    }
    *blake3::hash(trimmed.as_bytes()).as_bytes()
}

/// Default per-client outbound snapshot bandwidth cap in bytes/sec (`128 KiB/s` = ~1 Mbps).
/// Prevents 200-player crowds from saturating client links while the priority accumulator
/// guarantees zero entity starvation. Set to `0` for unlimited egress.
pub const DEFAULT_MAX_EGRESS_BYTES_PER_SEC: u32 = 131_072;

/// Runtime configuration for [`crate::Server`].
#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub bind: String,
    pub profile: ServerProfile,
    pub max_players: u16,
    pub name: String,
    pub tick_rate_hz: u16,
    pub client_timeout_ms: u64,
    pub resources_dir: PathBuf,
    pub initial_bot_mode: Option<BotMode>,
    /// Verified Ed25519 `cta:...` identities allowed to invoke `admin:*` events from any IP.
    pub admin_identities: Vec<String>,
    /// Allow loopback clients (`127.0.0.1` / `::1`) to invoke `admin:*` events without listing
    /// their key in `admin_identities` (default `true` for solo local testing; non-loopback
    /// clients ALWAYS require `admin_identities`).
    pub allow_loopback_admin: bool,
    /// Optional path to crash-safe off-tick SQLite WAL database (default `Some("cta_server.db")`
    /// in CLI binary; auto-imports legacy `characters.json`/`economy.json`/`bans.json` on first boot).
    pub db_path: Option<PathBuf>,
    /// Optional path to persistent `bans.json` (default `Some("bans.json")` in CLI binary).
    pub bans_path: Option<PathBuf>,
    /// Optional path to persistent RP `characters.json` (default `Some("characters.json")` in CLI binary).
    pub characters_path: Option<PathBuf>,
    /// Optional path to persistent server-authoritative `economy.json`.
    pub economy_path: Option<PathBuf>,
    /// Optional path to append-only `admin_audit.jsonl`.
    pub admin_audit_path: Option<PathBuf>,
    /// When `true`, server owns economy & weapon loadouts (rejects firing unowned weapons!).
    pub disable_sp_economy: bool,
    /// When `true`, players without a persisted character start in a private Creator routing bucket
    /// (`10_000 + player_id`) and automatically return to bucket `0` once `CharacterCreate` succeeds.
    pub isolate_character_creator_bucket: bool,
    /// Optional 32-byte game executable build hash bound into the LMP2 handshake/AEAD transcript.
    pub expected_game_build_hash: Option<[u8; 32]>,
    /// Optional allowlist of accepted client build tags or 64-char hex BLAKE3 hashes for `ClientAuth`.
    /// Default empty = accept any compatible emulator fork/build matching `PROTOCOL_VERSION`.
    /// Non-empty = enforce allowlist so High/S and approved cross-fork clients join seamlessly.
    pub allowed_client_builds: Vec<String>,
    /// Allowlist of hostnames permitted for server-side `PerformHttpRequest` webhooks.
    /// Default empty = outbound webhooks strictly DISABLED.
    pub webhook_allowed_hosts: Vec<String>,
    /// Maximum pending clients held simultaneously in `playerConnecting` deferrals (default `128`).
    pub max_connecting_queue: usize,
    /// Maximum milliseconds a `playerConnecting` deferral may stay pending before timeout (default `30_000`).
    pub connecting_timeout_ms: u64,
    /// When `true`, only Ed25519 `cta:` identities listed in the server whitelist may connect.
    pub whitelist_only: bool,
    /// Initial seed list of whitelisted Ed25519 `cta:` identities (merged with SQLite WAL `whitelist` table).
    pub whitelist_ids: Vec<String>,
    /// Per-client outbound snapshot bandwidth budget in bytes/sec (`0` = unlimited).
    pub max_egress_bytes_per_sec: u32,
    /// Explicit allowlist of non-admin client-relayed `NetEvent` names (`EventTarget::Broadcast` /
    /// `EventTarget::Player`). Entries ending with `*` act as prefix wildcards.
    pub client_relay_event_allowlist: Vec<String>,
    /// Optional path to persistent server Ed25519 identity key.
    pub server_key_path: Option<PathBuf>,
    /// Enable server-authoritative anticheat sanity checks on `PlayerState` (default `true`).
    pub enable_anticheat: bool,
    /// Allow unauthenticated LMP2 `Discover` responses to WAN (non-loopback, non-private LAN) IPs.
    /// Loopback and private RFC 1918 LAN discovery are always allowed (rate-limited).
    pub enable_wan_discovery: bool,
    /// Per-IP and per-client rate limiting & strike escalation policy.
    pub rate_limit: RateLimitPolicy,
    /// Optional RCON password. RCON TCP listener is DISABLED unless set!
    pub rcon_password: Option<String>,
    /// TCP bind address for RCON when `rcon_password` is configured.
    pub rcon_bind: String,
    /// Optional TCP bind address for HTTP/1.1 BLAKE3 client asset server (disabled unless set).
    pub asset_http_bind: Option<String>,
    /// Optional bearer token enabling the loopback-default Admin REST API (disabled unless set).
    pub admin_api_token: Option<String>,
    /// TCP bind address for the Admin REST API when `admin_api_token` is configured.
    pub admin_api_bind: String,
    /// Optional HTTP masterlist base URL (e.g. `"http://127.0.0.1:30130"`).
    pub masterlist_url: Option<String>,
    /// Public `host:port` endpoint advertised to masterlist (defaults to `bind`).
    pub public_endpoint: Option<String>,
    /// Server discovery tags (e.g. `["freeroam", "high"]`).
    pub tags: Vec<String>,
    /// Explicit resources listed via `ensure <name>` in `server.cfg`.
    pub ensured_resources: Vec<String>,
    /// Server-only (non-replicated) ConVars loaded from `server.cfg` `set <key> <val>`.
    pub convars: BTreeMap<String, String>,
    /// Replicated global convars seeded via `setr <key> <val>` into `BagTarget::Global` State Bags.
    pub replicated_convars: BTreeMap<String, String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        let profile = ServerProfile::default();
        Self {
            bind: format!("0.0.0.0:{DEFAULT_PORT}"),
            profile,
            max_players: profile.default_max_players(),
            name: "LARP Server".to_owned(),
            tick_rate_hz: DEFAULT_TICK_RATE_HZ,
            client_timeout_ms: DEFAULT_CLIENT_TIMEOUT_MS,
            resources_dir: PathBuf::from("resources"),
            initial_bot_mode: None,
            admin_identities: Vec::new(),
            allow_loopback_admin: false,
            db_path: None,
            bans_path: None,
            characters_path: None,
            economy_path: None,
            admin_audit_path: None,
            disable_sp_economy: false,
            isolate_character_creator_bucket: false,
            expected_game_build_hash: None,
            allowed_client_builds: Vec::new(),
            webhook_allowed_hosts: Vec::new(),
            max_connecting_queue: 128,
            connecting_timeout_ms: 30_000,
            whitelist_only: false,
            whitelist_ids: Vec::new(),
            max_egress_bytes_per_sec: DEFAULT_MAX_EGRESS_BYTES_PER_SEC,
            client_relay_event_allowlist: vec![
                "player:emote".to_owned(),
                "player:ping".to_owned(),
                "client:custom:*".to_owned(),
            ],
            server_key_path: None,
            enable_anticheat: true,
            enable_wan_discovery: false,
            rate_limit: RateLimitPolicy::default(),
            rcon_password: None,
            rcon_bind: DEFAULT_RCON_BIND.to_owned(),
            asset_http_bind: None,
            admin_api_token: None,
            admin_api_bind: DEFAULT_ADMIN_API_BIND.to_owned(),
            masterlist_url: None,
            public_endpoint: None,
            tags: Vec::new(),
            ensured_resources: Vec::new(),
            convars: BTreeMap::new(),
            replicated_convars: BTreeMap::new(),
        }
    }
}

impl ServerConfig {
    /// Parses a simple `server.toml` file (supports `[server]` header, `#` comments,
    /// quoted strings, and integer values).
    pub fn parse_toml(text: &str) -> Self {
        let mut cfg = Self::default();
        let mut saw_profile = false;
        let mut saw_max_players = false;
        for raw in text.trim_start_matches('\u{FEFF}').lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with(['#', ';', '[']) {
                continue;
            }
            let Some((key, val)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let val = strip_comment(val).trim();
            let unquoted = unquote(val);

            match key.as_str() {
                "bind" if !unquoted.is_empty() => cfg.bind = unquoted.to_owned(),
                "name" if !unquoted.is_empty() => cfg.name = unquoted.to_owned(),
                "profile" | "server_profile" if !unquoted.is_empty() => {
                    if let Ok(p) = unquoted.parse::<ServerProfile>() {
                        cfg.profile = p;
                        saw_profile = true;
                    }
                }
                "max_players" => {
                    if let Ok(v) = unquoted.parse::<u16>() {
                        cfg.max_players = v.clamp(1, MAX_ALLOWED_PLAYERS);
                        saw_max_players = true;
                    }
                }
                "tick_rate" | "tick_rate_hz" => {
                    if let Ok(v) = unquoted.parse::<u16>() {
                        cfg.tick_rate_hz = v.clamp(5, 120);
                    }
                }
                "client_timeout_ms" => {
                    if let Ok(v) = unquoted.parse::<u64>() {
                        cfg.client_timeout_ms = v.clamp(500, 300_000);
                    }
                }
                "resources_dir" if !unquoted.is_empty() => {
                    cfg.resources_dir = PathBuf::from(unquoted);
                }
                "bot" | "bot_mode" if !unquoted.is_empty() => {
                    if let Ok(mode) = unquoted.parse::<BotMode>() {
                        cfg.initial_bot_mode = Some(mode);
                    }
                }
                "admin_identities" => {
                    let list_inner = val
                        .strip_prefix('[')
                        .and_then(|s| s.strip_suffix(']'))
                        .unwrap_or(val);
                    cfg.admin_identities = list_inner
                        .split(',')
                        .map(|item| unquote(item.trim()).trim().to_owned())
                        .filter(|s| !s.is_empty())
                        .collect();
                }
                "allow_loopback_admin" => {
                    if let Some(b) = parse_bool(unquoted) {
                        cfg.allow_loopback_admin = b;
                    }
                }
                "enable_wan_discovery" => {
                    if let Some(b) = parse_bool(unquoted) {
                        cfg.enable_wan_discovery = b;
                    }
                }
                "db_file" | "db_path" if !unquoted.is_empty() => {
                    cfg.db_path = Some(PathBuf::from(unquoted));
                }
                "bans_file" | "bans_path" if !unquoted.is_empty() => {
                    cfg.bans_path = Some(PathBuf::from(unquoted));
                }
                "characters_file" | "characters_path" if !unquoted.is_empty() => {
                    cfg.characters_path = Some(PathBuf::from(unquoted));
                }
                "economy_file" | "economy_path" if !unquoted.is_empty() => {
                    cfg.economy_path = Some(PathBuf::from(unquoted));
                }
                "admin_audit_file" | "admin_audit_path" if !unquoted.is_empty() => {
                    cfg.admin_audit_path = Some(PathBuf::from(unquoted));
                }
                "disable_sp_economy" => {
                    if let Some(b) = parse_bool(unquoted) {
                        cfg.disable_sp_economy = b;
                    }
                }
                "isolate_character_creator_bucket" => {
                    if let Some(b) = parse_bool(unquoted) {
                        cfg.isolate_character_creator_bucket = b;
                    }
                }
                "max_egress_bytes_per_sec" => {
                    if let Ok(v) = unquoted.parse::<u32>() {
                        cfg.max_egress_bytes_per_sec = v;
                    }
                }
                "allowed_client_builds" => {
                    let list_inner = val
                        .strip_prefix('[')
                        .and_then(|s| s.strip_suffix(']'))
                        .unwrap_or(val);
                    cfg.allowed_client_builds = list_inner
                        .split(',')
                        .map(|item| unquote(item.trim()).trim().to_owned())
                        .filter(|s| !s.is_empty())
                        .take(MAX_ALLOWED_CLIENT_BUILDS)
                        .collect();
                }
                "webhook_allowed_hosts" => {
                    let list_inner = val
                        .strip_prefix('[')
                        .and_then(|s| s.strip_suffix(']'))
                        .unwrap_or(val);
                    cfg.webhook_allowed_hosts = list_inner
                        .split(',')
                        .map(|item| unquote(item.trim()).trim().to_owned())
                        .filter(|s| !s.is_empty())
                        .take(64)
                        .collect();
                }
                "max_connecting_queue" => {
                    if let Ok(v) = unquoted.parse::<usize>() {
                        cfg.max_connecting_queue = v.clamp(1, 1024);
                    }
                }
                "connecting_timeout_ms" => {
                    if let Ok(v) = unquoted.parse::<u64>() {
                        cfg.connecting_timeout_ms = v.clamp(1_000, 300_000);
                    }
                }
                "whitelist_only" | "whitelisted" => {
                    if let Some(b) = parse_bool(unquoted) {
                        cfg.whitelist_only = b;
                    }
                }
                "whitelist_ids" | "whitelist" => {
                    let list_inner = val
                        .strip_prefix('[')
                        .and_then(|s| s.strip_suffix(']'))
                        .unwrap_or(val);
                    cfg.whitelist_ids = list_inner
                        .split(',')
                        .map(|item| unquote(item.trim()).trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                        .collect();
                }
                "admin_api_token" if !unquoted.is_empty() => {
                    cfg.admin_api_token = Some(unquoted.to_owned());
                }
                "admin_api_bind" if !unquoted.is_empty() => {
                    cfg.admin_api_bind = unquoted.to_owned();
                }
                "server_key_file" | "server_key_path" if !unquoted.is_empty() => {
                    cfg.server_key_path = Some(PathBuf::from(unquoted));
                }
                "enable_anticheat" | "anticheat" => {
                    if let Some(b) = parse_bool(unquoted) {
                        cfg.enable_anticheat = b;
                    }
                }
                "rcon_password" if !unquoted.is_empty() => {
                    cfg.rcon_password = Some(unquoted.to_owned());
                }
                "rcon_bind" if !unquoted.is_empty() => {
                    cfg.rcon_bind = unquoted.to_owned();
                }
                "asset_http_bind" | "sv_asset_http_bind" if !unquoted.is_empty() => {
                    cfg.asset_http_bind = Some(unquoted.to_owned());
                }
                "masterlist_url" | "sv_masterlist" if !unquoted.is_empty() => {
                    cfg.masterlist_url = Some(unquoted.to_owned());
                }
                "public_endpoint" | "sv_endpoint" if !unquoted.is_empty() => {
                    cfg.public_endpoint = Some(unquoted.to_owned());
                }
                "tags" | "sv_tags" => {
                    let list_inner = val
                        .strip_prefix('[')
                        .and_then(|s| s.strip_suffix(']'))
                        .unwrap_or(val);
                    cfg.tags = list_inner
                        .split(',')
                        .map(|item| unquote(item.trim()).trim().to_owned())
                        .filter(|s| !s.is_empty())
                        .collect();
                }
                _ => {}
            }
        }
        if saw_profile && !saw_max_players {
            cfg.max_players = cfg.profile.default_max_players();
        }
        cfg
    }

    /// Parses resource-based `server.cfg` directives (`sv_hostname`, `sv_maxclients`,
    /// `sv_profile`, `rcon_password`, `rcon_bind`, `sv_masterlist`, `ensure`, `setr`, etc.).
    pub fn parse_cfg(text: &str) -> Self {
        let mut cfg = Self::default();
        let mut saw_profile = false;
        let mut saw_max_players = false;
        for raw in text.trim_start_matches('\u{FEFF}').lines() {
            let line = strip_cfg_comment(raw).trim();
            if line.is_empty() {
                continue;
            }
            let tokens = tokenize_cfg_line(line);
            if tokens.is_empty() {
                continue;
            }
            match tokens[0].to_ascii_lowercase().as_str() {
                "sv_hostname" if tokens.len() >= 2 => {
                    cfg.name = tokens[1..].join(" ");
                }
                "sv_maxclients" if tokens.len() >= 2 => {
                    if let Ok(v) = tokens[1].parse::<u16>() {
                        cfg.max_players = v.clamp(1, MAX_ALLOWED_PLAYERS);
                        saw_max_players = true;
                    }
                }
                "sv_profile" if tokens.len() >= 2 => {
                    if let Ok(p) = tokens[1].parse::<ServerProfile>() {
                        cfg.profile = p;
                        saw_profile = true;
                    }
                }
                "sv_bind" | "endpoint_add_udp" if tokens.len() >= 2 => {
                    cfg.bind = tokens[1].clone();
                }
                "rcon_password" if tokens.len() >= 2 && !tokens[1].is_empty() => {
                    cfg.rcon_password = Some(tokens[1].clone());
                }
                "rcon_bind" if tokens.len() >= 2 => {
                    cfg.rcon_bind = tokens[1].clone();
                }
                "sv_asset_http_bind" if tokens.len() >= 2 && !tokens[1].is_empty() => {
                    cfg.asset_http_bind = Some(tokens[1].clone());
                }
                "sv_masterlist" if tokens.len() >= 2 && !tokens[1].is_empty() => {
                    cfg.masterlist_url = Some(tokens[1].clone());
                }
                "sv_endpoint" if tokens.len() >= 2 && !tokens[1].is_empty() => {
                    cfg.public_endpoint = Some(tokens[1].clone());
                }
                "sv_tags" if tokens.len() >= 2 => {
                    cfg.tags = tokens[1..]
                        .join(",")
                        .split(',')
                        .map(|t| t.trim().to_owned())
                        .filter(|t| !t.is_empty())
                        .collect();
                }
                "ensure" | "start" if tokens.len() >= 2 => {
                    let res = tokens[1].clone();
                    if !cfg.ensured_resources.contains(&res) {
                        cfg.ensured_resources.push(res);
                    }
                }
                "set" if tokens.len() >= 3 => {
                    cfg.convars
                        .insert(tokens[1].clone(), tokens[2..].join(" "));
                }
                "setr" if tokens.len() >= 3 => {
                    cfg.replicated_convars
                        .insert(tokens[1].clone(), tokens[2..].join(" "));
                }
                "add_admin" if tokens.len() >= 2 => {
                    cfg.admin_identities.push(tokens[1].clone());
                }
                "sv_allow_loopback_admin" if tokens.len() >= 2 => {
                    if let Some(b) = parse_bool(&tokens[1]) {
                        cfg.allow_loopback_admin = b;
                    }
                }
                "sv_enable_wan_discovery" if tokens.len() >= 2 => {
                    if let Some(b) = parse_bool(&tokens[1]) {
                        cfg.enable_wan_discovery = b;
                    }
                }
                "sv_db_file" if tokens.len() >= 2 && !tokens[1].is_empty() => {
                    cfg.db_path = Some(PathBuf::from(&tokens[1]));
                }
                "sv_allowed_client_builds" if tokens.len() >= 2 => {
                    cfg.allowed_client_builds = tokens[1..]
                        .join(",")
                        .split(',')
                        .map(|t| t.trim().to_owned())
                        .filter(|t| !t.is_empty())
                        .take(MAX_ALLOWED_CLIENT_BUILDS)
                        .collect();
                }
                "sv_webhook_allowed_hosts" if tokens.len() >= 2 => {
                    cfg.webhook_allowed_hosts = tokens[1..]
                        .join(",")
                        .split(',')
                        .map(|t| t.trim().to_owned())
                        .filter(|t| !t.is_empty())
                        .take(64)
                        .collect();
                }
                "sv_max_connecting_queue" if tokens.len() >= 2 => {
                    if let Ok(v) = tokens[1].parse::<usize>() {
                        cfg.max_connecting_queue = v.clamp(1, 1024);
                    }
                }
                "sv_connecting_timeout_ms" if tokens.len() >= 2 => {
                    if let Ok(v) = tokens[1].parse::<u64>() {
                        cfg.connecting_timeout_ms = v.clamp(1_000, 300_000);
                    }
                }
                "sv_whitelist_only" if tokens.len() >= 2 => {
                    if let Some(b) = parse_bool(&tokens[1]) {
                        cfg.whitelist_only = b;
                    }
                }
                "add_whitelist" if tokens.len() >= 2 => {
                    let id = tokens[1].trim().to_ascii_lowercase();
                    if !id.is_empty() && !cfg.whitelist_ids.contains(&id) {
                        cfg.whitelist_ids.push(id);
                    }
                }
                "sv_characters_file" if tokens.len() >= 2 && !tokens[1].is_empty() => {
                    cfg.characters_path = Some(PathBuf::from(&tokens[1]));
                }
                "sv_economy_file" if tokens.len() >= 2 && !tokens[1].is_empty() => {
                    cfg.economy_path = Some(PathBuf::from(&tokens[1]));
                }
                "sv_disable_sp_economy" if tokens.len() >= 2 => {
                    if let Some(b) = parse_bool(&tokens[1]) {
                        cfg.disable_sp_economy = b;
                    }
                }
                "sv_isolate_character_creator_bucket" if tokens.len() >= 2 => {
                    if let Some(b) = parse_bool(&tokens[1]) {
                        cfg.isolate_character_creator_bucket = b;
                    }
                }
                "sv_max_egress_bytes_per_sec" if tokens.len() >= 2 => {
                    if let Ok(v) = tokens[1].parse::<u32>() {
                        cfg.max_egress_bytes_per_sec = v;
                    }
                }
                "admin_api_token" if tokens.len() >= 2 && !tokens[1].is_empty() => {
                    cfg.admin_api_token = Some(tokens[1].clone());
                }
                "admin_api_bind" if tokens.len() >= 2 && !tokens[1].is_empty() => {
                    cfg.admin_api_bind = tokens[1].clone();
                }
                _ => {}
            }
        }
        if saw_profile && !saw_max_players {
            cfg.max_players = cfg.profile.default_max_players();
        }
        cfg
    }

    /// Loads `server.toml` from `path`.
    pub fn load_toml(path: &Path) -> io::Result<Self> {
        let text = fs::read_to_string(path)?;
        Ok(Self::parse_toml(&text))
    }

    /// Loads either `.cfg` (AmericasM directives) or `.toml` automatically based on extension.
    pub fn load(path: &Path) -> io::Result<Self> {
        let text = fs::read_to_string(path)?;
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("cfg"))
        {
            Ok(Self::parse_cfg(&text))
        } else {
            Ok(Self::parse_toml(&text))
        }
    }

    /// Clamps configurable numeric fields to safe bounds.
    pub fn sanitize(&mut self) {
        self.max_players = self.max_players.clamp(1, MAX_ALLOWED_PLAYERS);
        self.tick_rate_hz = self.tick_rate_hz.clamp(5, 120);
        self.client_timeout_ms = self.client_timeout_ms.clamp(500, 300_000);
        if self.name.is_empty() {
            self.name = "LARP Server".to_owned();
        }
        if self.bind.is_empty() {
            self.bind = format!("0.0.0.0:{DEFAULT_PORT}");
        }
        if self.allowed_client_builds.len() > MAX_ALLOWED_CLIENT_BUILDS {
            self.allowed_client_builds
                .truncate(MAX_ALLOWED_CLIENT_BUILDS);
        }
        if self.webhook_allowed_hosts.len() > 64 {
            self.webhook_allowed_hosts.truncate(64);
        }
        self.max_connecting_queue = self.max_connecting_queue.clamp(1, 1024);
        self.connecting_timeout_ms = self.connecting_timeout_ms.clamp(1_000, 300_000);
    }

    /// Discovers resource-based resource package directories under `resources_dir`.
    pub fn discover_resources(&self) -> Vec<String> {
        let Ok(entries) = fs::read_dir(&self.resources_dir) else {
            return Vec::new();
        };
        let mut names = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if let Some(name) = entry.file_name().to_str()
                && !name.starts_with('.')
            {
                names.push(name.to_owned());
            }
        }
        names.sort();
        names.truncate(MAX_RESOURCES_IN_WELCOME);
        names
    }
}

fn strip_comment(s: &str) -> &str {
    let mut in_quotes = false;
    for (idx, ch) in s.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &s[..idx],
            _ => {}
        }
    }
    s
}

fn strip_cfg_comment(s: &str) -> &str {
    let mut in_quotes = false;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => in_quotes = !in_quotes,
            b'#' if !in_quotes => return &s[..i],
            b'/' if !in_quotes && i + 1 < bytes.len() && bytes[i + 1] == b'/' => return &s[..i],
            _ => {}
        }
        i += 1;
    }
    s
}

fn tokenize_cfg_line(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in line.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
            }
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn unquote(s: &str) -> &str {
    s.strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .or_else(|| s.strip_prefix('\'').and_then(|inner| inner.strip_suffix('\'')))
        .unwrap_or(s)
}

fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}
