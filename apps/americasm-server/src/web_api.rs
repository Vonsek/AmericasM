//! Public JSON for server lists, status bots and dashboards: `GET /info.json`,
//! `/players.json` and `/dynamic.json`, on the same ports as the connect page.
//!
//! What may leave the server is decided here, and the default is to show less:
//! - `vars` lists only ServerInfo ConVars (`sets`, `[server_info_convars]`,
//!   `SetConvarServerInfo`), the ones an admin marked public, plus the sync mode and the enforced
//!   game builds. `set` and `setr` values never appear. A ServerInfo name or value that still
//!   looks like a secret (password, token, key, database, a URL with credentials) is dropped too.
//! - `/players.json` without the players token has one placeholder per player (`id` 0, empty
//!   name, `ping` 0), so only the count shows. With the token, sent in the `X-Players-Token`
//!   header, it has each player's server id, name and ping. No answer ever holds an IP address,
//!   an identifier, a password or a database setting.
//! - The token is compared as BLAKE3 hashes, which compare in constant time. A token in the URL
//!   counts for nothing. Wrong tokens are throttled per address.
//! - Every address has its own request budget for the three paths, on top of the asset port's
//!   own per-address limit.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::security::TokenBucket;

/// Header that carries the players token.
pub const PLAYERS_TOKEN_HEADER: &str = "X-Players-Token";

/// Shorter players tokens are ignored (with a warning), so `/players.json` stays anonymous.
pub const MIN_PLAYERS_TOKEN_LEN: usize = 16;

/// Largest server icon file that is served.
pub const MAX_ICON_BYTES: usize = 64 * 1024;

/// Requests per address: a burst of [`RATE_BURST`], then [`RATE_PER_SEC`] a second.
pub const RATE_BURST: f64 = 20.0;
pub const RATE_PER_SEC: f64 = 2.0;
/// Addresses tracked by the request budget; idle ones are forgotten first.
const MAX_TRACKED_IPS: usize = 4096;
/// An address idle this long has a full budget again and is forgotten.
const IDLE_FORGET: Duration = Duration::from_secs(30);

/// Wrong players tokens allowed per address in [`BAD_TOKEN_WINDOW`] before `429`.
pub const MAX_BAD_TOKENS: u32 = 5;
pub const BAD_TOKEN_WINDOW: Duration = Duration::from_secs(60);

/// `vars` caps, so a script cannot turn `/info.json` into a large download.
const MAX_VARS: usize = 64;
const MAX_VAR_NAME_LEN: usize = 64;
const MAX_VAR_VALUE_LEN: usize = 512;

/// `vars` names the server fills in itself; a ServerInfo ConVar cannot replace them.
pub const VAR_SYNC_MODE: &str = "sync_mode";
pub const VAR_ENFORCED_GAME_BUILD: &str = "enforced_game_build";

/// Parts of a ConVar name that mark it as private, compared without case.
const SECRET_NAME_PARTS: &[&str] = &[
    "pass",
    "pwd",
    "token",
    "key",
    "secret",
    "database",
    "db_",
    "dsn",
    "mysql",
    "postgres",
    "redis",
    "mongo",
    "connection",
    "webhook",
    "credential",
    "auth",
    "license",
    "cookie",
    "session",
    "private",
    "rcon",
    "salt",
    "cert",
];

/// What `/info.json` shows, read from the running server.
#[derive(Clone, Debug, Default)]
pub struct InfoData {
    /// Running resource names.
    pub resources: Vec<String>,
    /// ServerInfo ConVars, unfiltered: [`WebApi`] drops the ones that look private.
    pub server_info: Vec<(String, String)>,
    /// Ambient population sync mode (`off`, `vehicles`, `full`, `infinity`).
    pub sync_mode: String,
    /// Client builds the server accepts; empty = any compatible build.
    pub enforced_game_builds: Vec<String>,
    /// Owner-authored showcase (`sv_icon_url`, `sv_banner_url`, ...), so a launcher can brand a
    /// server it reached by address; sanitized before it is shown.
    pub showcase: americasm_proto::ServerMetadata,
}

/// One connected player.
#[derive(Clone, Debug, Default)]
pub struct PlayerRow {
    pub id: u32,
    pub name: String,
    pub ping: u32,
}

/// What `/dynamic.json` shows.
#[derive(Clone, Debug, Default)]
pub struct DynamicData {
    pub hostname: String,
    pub clients: usize,
    pub max_clients: u16,
    pub gametype: String,
    pub mapname: String,
}

/// The running server, read when an answer is built.
pub trait WebApiSource {
    fn web_api_info(&self) -> InfoData;
    fn web_api_players(&self) -> Vec<PlayerRow>;
    fn web_api_dynamic(&self) -> DynamicData;
}

/// Which endpoints are on, the players token and the server icon.
#[derive(Clone, Default)]
pub struct WebApiSettings {
    pub info: bool,
    pub players: bool,
    pub dynamic: bool,
    pub players_token: Option<String>,
    /// PNG bytes of the server icon, already checked by [`load_icon`].
    pub icon_png: Option<Vec<u8>>,
}

impl std::fmt::Debug for WebApiSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebApiSettings")
            .field("info", &self.info)
            .field("players", &self.players)
            .field("dynamic", &self.dynamic)
            .field("players_token", &self.players_token.as_ref().map(|_| "***"))
            .field("icon_png", &self.icon_png.as_ref().map(Vec::len))
            .finish()
    }
}

/// A JSON answer; the HTTP server adds the headers.
#[derive(Debug, PartialEq, Eq)]
pub struct WebApiResponse {
    pub status: &'static str,
    pub body: String,
    /// `Access-Control-Allow-Origin: *`: public answers only, never the one the token opened.
    pub cors: bool,
}

/// The three endpoints, their switches, the players token and the per-address limits.
pub struct WebApi {
    info: bool,
    players: bool,
    dynamic: bool,
    /// BLAKE3 of the players token; `blake3::Hash` compares in constant time.
    token: Option<blake3::Hash>,
    icon_base64: Option<String>,
    /// Changes whenever the icon does; `0` without an icon.
    icon_version: u32,
    budgets: HashMap<IpAddr, (TokenBucket, Instant)>,
    bad_tokens: HashMap<IpAddr, (u32, Instant)>,
}

impl std::fmt::Debug for WebApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebApi")
            .field("info", &self.info)
            .field("players", &self.players)
            .field("dynamic", &self.dynamic)
            .field("token", &self.token.map(|_| "***"))
            .field("icon_version", &self.icon_version)
            .finish_non_exhaustive()
    }
}

/// Reads a server icon: a PNG file of at most [`MAX_ICON_BYTES`].
pub fn load_icon(path: &Path) -> Result<Vec<u8>, String> {
    let meta =
        std::fs::metadata(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if meta.len() > MAX_ICON_BYTES as u64 {
        return Err(format!(
            "{} is larger than {} KiB",
            path.display(),
            MAX_ICON_BYTES / 1024
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if bytes.len() > MAX_ICON_BYTES || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(format!("{} is not a PNG file", path.display()));
    }
    Ok(bytes)
}

impl WebApi {
    /// `None` when all three endpoints are off.
    pub fn new(settings: WebApiSettings) -> Option<Self> {
        if !(settings.info || settings.players || settings.dynamic) {
            return None;
        }
        let token = match settings.players_token.as_deref().map(str::trim) {
            Some(t) if t.chars().count() >= MIN_PLAYERS_TOKEN_LEN => {
                Some(blake3::hash(t.as_bytes()))
            }
            Some(t) if !t.is_empty() => {
                tracing::warn!(
                    "web API: webapi_players_token is shorter than {MIN_PLAYERS_TOKEN_LEN} characters and is ignored; /players.json shows only the player count"
                );
                None
            }
            _ => None,
        };
        let (icon_base64, icon_version) = match &settings.icon_png {
            Some(png) => {
                let hash = blake3::hash(png);
                let b = hash.as_bytes();
                // Never 0, which means "no icon".
                let version = u32::from_le_bytes([b[0], b[1], b[2], b[3]]).max(1);
                (Some(crate::pg_wire::base64_encode(png)), version)
            }
            None => (None, 0),
        };
        Some(Self {
            info: settings.info,
            players: settings.players,
            dynamic: settings.dynamic,
            token,
            icon_base64,
            icon_version,
            budgets: HashMap::new(),
            bad_tokens: HashMap::new(),
        })
    }

    /// Answers `path` (query already stripped) if it is one of the three; `None` otherwise.
    /// `limiter_ip` is the client's rate-limit key; `token_header` the `X-Players-Token` value.
    pub fn route(
        &mut self,
        method: &str,
        path: &str,
        token_header: Option<&str>,
        limiter_ip: IpAddr,
        now: Instant,
        source: Option<&dyn WebApiSource>,
    ) -> Option<WebApiResponse> {
        let enabled = match path {
            "/info.json" => self.info,
            "/players.json" => self.players,
            "/dynamic.json" => self.dynamic,
            _ => return None,
        };
        if !enabled {
            return Some(plain("404 Not Found", r#"{"error":"not found"}"#));
        }
        if method != "GET" {
            return Some(plain(
                "405 Method Not Allowed",
                r#"{"error":"method not allowed"}"#,
            ));
        }
        if !self.allow(limiter_ip, now) {
            return Some(plain(
                "429 Too Many Requests",
                r#"{"error":"too many requests"}"#,
            ));
        }
        let Some(source) = source else {
            return Some(plain(
                "503 Service Unavailable",
                r#"{"error":"unavailable"}"#,
            ));
        };
        let (body, cors) = match path {
            "/info.json" => (
                info_json(&source.web_api_info(), self.icon_base64.as_deref()),
                true,
            ),
            "/dynamic.json" => (
                dynamic_json(&source.web_api_dynamic(), self.icon_version),
                true,
            ),
            _ => match self.check_token(token_header, limiter_ip, now) {
                TokenCheck::Valid => (players_json(&source.web_api_players(), true), false),
                TokenCheck::Anonymous => (players_json(&source.web_api_players(), false), true),
                TokenCheck::Throttled => {
                    return Some(plain(
                        "429 Too Many Requests",
                        r#"{"error":"too many wrong tokens"}"#,
                    ));
                }
            },
        };
        Some(WebApiResponse {
            status: "200 OK",
            body,
            cors,
        })
    }

    /// Charges one request to `ip`'s budget.
    fn allow(&mut self, ip: IpAddr, now: Instant) -> bool {
        if self.budgets.len() >= MAX_TRACKED_IPS && !self.budgets.contains_key(&ip) {
            self.budgets
                .retain(|_, (_, seen)| now.saturating_duration_since(*seen) < IDLE_FORGET);
            if self.budgets.len() >= MAX_TRACKED_IPS {
                // Still full of busy addresses: refuse newcomers rather than reset a busy one.
                return false;
            }
        }
        let (bucket, seen) = self
            .budgets
            .entry(ip)
            .or_insert_with(|| (TokenBucket::new(RATE_BURST, RATE_PER_SEC, now), now));
        *seen = now;
        bucket.allow(1.0, now)
    }

    fn check_token(&mut self, header: Option<&str>, ip: IpAddr, now: Instant) -> TokenCheck {
        let Some(sent) = header.map(str::trim).filter(|t| !t.is_empty()) else {
            return TokenCheck::Anonymous;
        };
        if let Some((count, since)) = self.bad_tokens.get(&ip)
            && *count >= MAX_BAD_TOKENS
            && now.saturating_duration_since(*since) < BAD_TOKEN_WINDOW
        {
            return TokenCheck::Throttled;
        }
        if let Some(expected) = self.token
            && blake3::hash(sent.as_bytes()) == expected
        {
            return TokenCheck::Valid;
        }
        if self.bad_tokens.len() >= MAX_TRACKED_IPS && !self.bad_tokens.contains_key(&ip) {
            self.bad_tokens
                .retain(|_, (_, since)| now.saturating_duration_since(*since) < BAD_TOKEN_WINDOW);
            if self.bad_tokens.len() >= MAX_TRACKED_IPS {
                return TokenCheck::Throttled;
            }
        }
        let entry = self.bad_tokens.entry(ip).or_insert((0, now));
        if now.saturating_duration_since(entry.1) >= BAD_TOKEN_WINDOW {
            *entry = (0, now);
        }
        entry.0 += 1;
        TokenCheck::Anonymous
    }
}

enum TokenCheck {
    Valid,
    Anonymous,
    Throttled,
}

fn plain(status: &'static str, body: &str) -> WebApiResponse {
    WebApiResponse {
        status,
        body: body.to_owned(),
        cors: false,
    }
}

/// `true` for a ConVar name that looks like it holds a password, key or database setting.
pub fn is_secret_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SECRET_NAME_PARTS.iter().any(|part| lower.contains(part))
}

/// `true` for a value that must not be public whatever its name: a URL with credentials.
fn is_secret_value(value: &str) -> bool {
    value.split_once("://").is_some_and(|(_, rest)| {
        rest.split(['/', '?', '#'])
            .next()
            .unwrap_or("")
            .contains('@')
    })
}

fn public_var(name: &str, value: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_VAR_NAME_LEN
        && value.len() <= MAX_VAR_VALUE_LEN
        && !name.eq_ignore_ascii_case(VAR_SYNC_MODE)
        && !name.eq_ignore_ascii_case(VAR_ENFORCED_GAME_BUILD)
        && !is_secret_name(name)
        && !is_secret_value(value)
}

/// `/info.json`. `version` is a hash of the rest, so it changes exactly when the content does.
fn info_json(data: &InfoData, icon_base64: Option<&str>) -> String {
    let mut vars: Vec<(&str, &str)> = Vec::new();
    for (name, value) in &data.server_info {
        if public_var(name, value) && !vars.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)) {
            vars.push((name, value));
        }
    }
    vars.sort_unstable();
    vars.truncate(MAX_VARS);
    let builds = data.enforced_game_builds.join(",");
    vars.push((VAR_SYNC_MODE, &data.sync_mode));
    if !builds.is_empty() {
        vars.push((VAR_ENFORCED_GAME_BUILD, &builds));
    }
    vars.sort_unstable();

    let mut rest = String::with_capacity(512 + icon_base64.map_or(0, str::len));
    if let Some(icon) = icon_base64 {
        rest.push_str("\"icon\":");
        push_json_str(&mut rest, icon);
        rest.push(',');
    }
    rest.push_str("\"resources\":[");
    for (i, name) in data.resources.iter().enumerate() {
        if i > 0 {
            rest.push(',');
        }
        push_json_str(&mut rest, name);
    }
    rest.push_str("],\"server\":");
    push_json_str(&mut rest, concat!("AmericasM ", env!("CARGO_PKG_VERSION")));
    rest.push_str(",\"vars\":{");
    for (i, (name, value)) in vars.iter().enumerate() {
        if i > 0 {
            rest.push(',');
        }
        push_json_str(&mut rest, name);
        rest.push(':');
        push_json_str(&mut rest, value);
    }
    rest.push('}');
    let showcase = data.showcase.sanitized();
    for (key, value) in [
        ("banner_url", &showcase.banner_url),
        ("description", &showcase.description),
        ("discord", &showcase.discord),
        ("icon_url", &showcase.icon_url),
        ("website", &showcase.website),
    ] {
        if let Some(v) = value {
            rest.push(',');
            push_json_str(&mut rest, key);
            rest.push(':');
            push_json_str(&mut rest, v);
        }
    }
    let hash = blake3::hash(rest.as_bytes());
    let b = hash.as_bytes();
    let version = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    format!("{{{rest},\"version\":{version}}}")
}

/// `/players.json`: id, name and ping with the token, else one placeholder per player.
fn players_json(players: &[PlayerRow], full: bool) -> String {
    let mut sorted: Vec<&PlayerRow> = players.iter().collect();
    sorted.sort_by_key(|p| p.id);
    let mut out = String::with_capacity(2 + players.len() * 48);
    out.push('[');
    for (i, p) in sorted.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        if !full {
            out.push_str("{\"id\":0,\"name\":\"\",\"ping\":0}");
            continue;
        }
        out.push_str(&format!("{{\"id\":{},\"name\":", p.id));
        push_json_str(&mut out, &p.name);
        out.push_str(&format!(",\"ping\":{}}}", p.ping));
    }
    out.push(']');
    out
}

/// `/dynamic.json`; `sv_maxclients` and `iv` are strings, as server-list tools expect.
fn dynamic_json(data: &DynamicData, icon_version: u32) -> String {
    let mut out = String::with_capacity(256);
    out.push_str(&format!("{{\"clients\":{},\"gametype\":", data.clients));
    push_json_str(&mut out, &data.gametype);
    out.push_str(",\"hostname\":");
    push_json_str(&mut out, &data.hostname);
    out.push_str(&format!(",\"iv\":\"{icon_version}\",\"mapname\":"));
    push_json_str(&mut out, &data.mapname);
    out.push_str(&format!(",\"sv_maxclients\":\"{}\"}}", data.max_clients));
    out
}

/// Appends `s` as a JSON string. `<`, `>` and `&` are escaped too, so the JSON is safe to paste
/// into HTML.
fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20
                || c == '<'
                || c == '>'
                || c == '&'
                || c == '\u{2028}'
                || c == '\u{2029}'
                || c == '\u{7f}' =>
            {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    const TOKEN: &str = "players-token-0123456789";
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfake-icon";

    struct Fake;

    impl WebApiSource for Fake {
        fn web_api_info(&self) -> InfoData {
            InfoData {
                resources: vec!["chat".to_owned(), "map\"x".to_owned()],
                server_info: vec![
                    ("sv_projectName".to_owned(), "Harbor <City>".to_owned()),
                    ("players_token".to_owned(), "leak-1".to_owned()),
                    ("discord_webhook".to_owned(), "leak-2".to_owned()),
                    ("mysql_connection_string".to_owned(), "leak-3".to_owned()),
                    ("Steam_WebApiKey".to_owned(), "leak-4".to_owned()),
                    ("backend".to_owned(), "postgres://u:leak-5@db/x".to_owned()),
                    ("admin_password".to_owned(), "leak-6".to_owned()),
                    ("sync_mode".to_owned(), "spoofed".to_owned()),
                ],
                sync_mode: "vehicles".to_owned(),
                enforced_game_builds: vec!["retail-1.0".to_owned(), "steam-1.0".to_owned()],
                showcase: americasm_proto::ServerMetadata {
                    icon_url: Some("https://cdn.example.com/i.png".to_owned()),
                    banner_url: Some("http://insecure.example.com/b.png".to_owned()),
                    ..Default::default()
                },
            }
        }
        fn web_api_players(&self) -> Vec<PlayerRow> {
            vec![
                PlayerRow {
                    id: 7,
                    name: "Ann \"A\"\n".to_owned(),
                    ping: 42,
                },
                PlayerRow {
                    id: 3,
                    name: "Bob".to_owned(),
                    ping: 9,
                },
            ]
        }
        fn web_api_dynamic(&self) -> DynamicData {
            DynamicData {
                hostname: "Harbor".to_owned(),
                clients: 2,
                max_clients: 48,
                gametype: "Roleplay".to_owned(),
                mapname: String::new(),
            }
        }
    }

    fn api(token: Option<&str>, icon: Option<&[u8]>) -> WebApi {
        WebApi::new(WebApiSettings {
            info: true,
            players: true,
            dynamic: true,
            players_token: token.map(str::to_owned),
            icon_png: icon.map(<[u8]>::to_vec),
        })
        .expect("on")
    }

    fn ip(last: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(198, 51, 100, last))
    }

    fn get(api: &mut WebApi, path: &str, token: Option<&str>, now: Instant) -> WebApiResponse {
        api.route("GET", path, token, ip(7), now, Some(&Fake))
            .expect("web API path")
    }

    #[test]
    fn info_lists_public_vars_sync_mode_builds_and_icon() {
        let now = Instant::now();
        let mut api = api(None, Some(PNG));
        let r = get(&mut api, "/info.json", None, now);
        assert_eq!(r.status, "200 OK");
        assert!(r.cors);
        let icon = crate::pg_wire::base64_encode(PNG);
        let body = r.body;
        assert!(
            body.contains(",\"icon_url\":\"https://cdn.example.com/i.png\""),
            "{body}"
        );
        assert!(!body.contains("banner_url"), "{body}");
        assert!(
            body.starts_with(&format!(
                "{{\"icon\":\"{icon}\",\"resources\":[\"chat\",\"map\\\"x\"],\"server\":\"AmericasM {}\",\"vars\":{{",
                env!("CARGO_PKG_VERSION")
            )),
            "{body}"
        );
        assert!(body.contains(
            "\"vars\":{\"enforced_game_build\":\"retail-1.0,steam-1.0\",\"sv_projectName\":\"Harbor \\u003cCity\\u003e\",\"sync_mode\":\"vehicles\"}"
        ), "{body}");
        for leak in [
            "leak-1", "leak-2", "leak-3", "leak-4", "leak-5", "leak-6", "spoofed",
        ] {
            assert!(!body.contains(leak), "{leak} in {body}");
        }
        let version = body
            .rsplit("\"version\":")
            .next()
            .unwrap()
            .trim_end_matches('}');
        assert!(version.parse::<u32>().is_ok(), "{body}");
    }

    #[test]
    fn info_without_icon_or_builds_leaves_them_out() {
        struct Bare;
        impl WebApiSource for Bare {
            fn web_api_info(&self) -> InfoData {
                InfoData {
                    sync_mode: "off".to_owned(),
                    ..InfoData::default()
                }
            }
            fn web_api_players(&self) -> Vec<PlayerRow> {
                Vec::new()
            }
            fn web_api_dynamic(&self) -> DynamicData {
                DynamicData::default()
            }
        }
        let mut api = api(None, None);
        let r = api.route(
            "GET",
            "/info.json",
            None,
            ip(1),
            Instant::now(),
            Some(&Bare),
        );
        let body = r.unwrap().body;
        assert!(body.starts_with("{\"resources\":[],\"server\":"), "{body}");
        assert!(body.contains("\"vars\":{\"sync_mode\":\"off\"}"), "{body}");
        assert!(!body.contains("icon") && !body.contains("enforced_game_build"));
    }

    #[test]
    fn players_are_placeholders_without_the_right_token() {
        let now = Instant::now();
        let mut api = api(Some(TOKEN), None);
        let anon = "[{\"id\":0,\"name\":\"\",\"ping\":0},{\"id\":0,\"name\":\"\",\"ping\":0}]";
        let none = get(&mut api, "/players.json", None, now);
        assert_eq!(
            (none.status, none.body.as_str(), none.cors),
            ("200 OK", anon, true)
        );
        let wrong = get(
            &mut api,
            "/players.json",
            Some("wrong-token-0123456789"),
            now,
        );
        assert_eq!((wrong.status, wrong.body.as_str()), ("200 OK", anon));
        let full = get(&mut api, "/players.json", Some(TOKEN), now);
        assert_eq!(
            full.body,
            "[{\"id\":3,\"name\":\"Bob\",\"ping\":9},{\"id\":7,\"name\":\"Ann \\\"A\\\"\\n\",\"ping\":42}]"
        );
        assert!(
            !full.cors,
            "a page on another site must not read the full list"
        );
    }

    #[test]
    fn without_a_configured_token_nothing_opens_the_full_list() {
        let now = Instant::now();
        for configured in [None, Some("short")] {
            let mut api = api(configured, None);
            for sent in ["", "short", TOKEN] {
                let r = get(&mut api, "/players.json", Some(sent), now);
                assert!(!r.body.contains("Bob"), "{configured:?} {sent}");
            }
        }
    }

    #[test]
    fn wrong_tokens_are_throttled_per_address() {
        let now = Instant::now();
        let mut api = api(Some(TOKEN), None);
        for _ in 0..MAX_BAD_TOKENS {
            get(
                &mut api,
                "/players.json",
                Some("wrong-token-0123456789"),
                now,
            );
        }
        let r = get(&mut api, "/players.json", Some(TOKEN), now);
        assert_eq!(r.status, "429 Too Many Requests");
        assert_eq!(get(&mut api, "/players.json", None, now).status, "200 OK");
        let other = api.route("GET", "/players.json", Some(TOKEN), ip(8), now, Some(&Fake));
        assert!(other.unwrap().body.contains("Bob"));
        let later = now + BAD_TOKEN_WINDOW;
        assert!(
            get(&mut api, "/players.json", Some(TOKEN), later)
                .body
                .contains("Bob")
        );
    }

    #[test]
    fn each_address_has_its_own_request_budget() {
        let now = Instant::now();
        let mut api = api(None, None);
        for i in 0..RATE_BURST as usize {
            assert_eq!(
                get(&mut api, "/dynamic.json", None, now).status,
                "200 OK",
                "{i}"
            );
        }
        let r = get(&mut api, "/info.json", None, now);
        assert_eq!(r.status, "429 Too Many Requests");
        assert!(!r.cors);
        let other = api.route("GET", "/info.json", None, ip(9), now, Some(&Fake));
        assert_eq!(other.unwrap().status, "200 OK");
        let later = now + Duration::from_secs(1);
        assert_eq!(get(&mut api, "/info.json", None, later).status, "200 OK");
    }

    #[test]
    fn switches_methods_and_other_paths() {
        let now = Instant::now();
        let settings = |info, players, dynamic| WebApiSettings {
            info,
            players,
            dynamic,
            ..WebApiSettings::default()
        };
        assert!(WebApi::new(settings(false, false, false)).is_none());
        let mut only_players = WebApi::new(settings(false, true, false)).unwrap();
        assert_eq!(
            get(&mut only_players, "/info.json", None, now).status,
            "404 Not Found"
        );
        assert_eq!(
            get(&mut only_players, "/dynamic.json", None, now).status,
            "404 Not Found"
        );
        assert_eq!(
            get(&mut only_players, "/players.json", None, now).status,
            "200 OK"
        );
        let post = only_players.route("POST", "/players.json", None, ip(1), now, Some(&Fake));
        assert_eq!(post.unwrap().status, "405 Method Not Allowed");
        assert!(
            only_players
                .route("GET", "/other.json", None, ip(1), now, Some(&Fake))
                .is_none()
        );
        let off = api(None, None).route("GET", "/info.json", None, ip(1), now, None);
        assert_eq!(off.unwrap().status, "503 Service Unavailable");
    }

    #[test]
    fn dynamic_has_the_usual_shape_and_the_icon_version() {
        assert_eq!(
            dynamic_json(&Fake.web_api_dynamic(), 0),
            "{\"clients\":2,\"gametype\":\"Roleplay\",\"hostname\":\"Harbor\",\"iv\":\"0\",\
             \"mapname\":\"\",\"sv_maxclients\":\"48\"}"
        );
        let now = Instant::now();
        let with_icon = get(&mut api(None, Some(PNG)), "/dynamic.json", None, now).body;
        let iv = with_icon
            .split("\"iv\":\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        assert_ne!(iv.parse::<u32>().unwrap(), 0);
        let other = get(
            &mut api(None, Some(b"\x89PNG\r\n\x1a\nother")),
            "/dynamic.json",
            None,
            now,
        );
        assert!(!other.body.contains(&format!("\"iv\":\"{iv}\"")));
    }

    #[test]
    fn the_token_stays_out_of_debug_output() {
        let api = api(Some(TOKEN), None);
        assert!(!format!("{api:?}").contains(TOKEN));
        let settings = WebApiSettings {
            players_token: Some(TOKEN.to_owned()),
            ..WebApiSettings::default()
        };
        assert!(!format!("{settings:?}").contains(TOKEN));
    }

    #[test]
    fn icons_must_be_small_pngs() {
        let dir =
            std::env::temp_dir().join(format!("americasm-webapi-icon-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("good.png");
        std::fs::write(&good, PNG).unwrap();
        assert_eq!(load_icon(&good).unwrap(), PNG);
        let text = dir.join("text.png");
        std::fs::write(&text, b"hello").unwrap();
        assert!(load_icon(&text).is_err());
        let big = dir.join("big.png");
        let mut bytes = PNG.to_vec();
        bytes.resize(MAX_ICON_BYTES + 1, 0);
        std::fs::write(&big, bytes).unwrap();
        assert!(load_icon(&big).is_err());
        assert!(load_icon(&dir.join("missing.png")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
