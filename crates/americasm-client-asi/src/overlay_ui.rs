//! Standalone Design #2 Flat Steam Industrial Catalog RGBA8 software UI renderer (`overlay_ui`).
//!
//! Zero gradients, anti-aliased Win32 GDI DIB TTF typography (embedded `Outfit` on Startup Browser
//! & Loading Screen, `Segoe UI` on In-World HUD, `Consolas` on `F8` console; 5x7 fallback only on
//! non-Windows/headless), 100% flat Design #2 color tokens:
//! - `#171A21` app canvas (100% opaque `alpha = 255` on Startup Browser & Loading Screen)
//! - `#161C24` sidebar
//! - `#1B222C` surface cards / headers
//! - `#232C39` alternating table rows / inputs
//! - `#2A3545` hover highlight
//! - `#4C7A17` primary connect / play button fill (hover `#3F6513`)
//! - `#5B8E1C` logo, accent strips and loading-screen default accent (no text on it)
//! - `#4CA3E8` focus / active tab highlight
//! - `#38B261` online / active voice status indicator

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use americasm_browser::{
    LanScanner, ServerBrowserStore, ServerFilter, fetch_masterlist_servers, fetch_masterlist_servers_cached,
    filter_listings,
    ping_server_udp,
};
use americasm_proto::ped_catalog::{
    PED_MODELS, PedGroup, PedModelInfo, is_creator_body, ped_model_info,
};
use americasm_proto::{ServerListing, ServerProfile, VoiceRange, normalize_server_endpoint};

/// Logical font family used by the standalone Design #2 overlay renderer.
#[derive(Copy, Clone, Debug, Eq, Hash, PartialEq)]
pub enum OverlayFont {
    /// Embedded `Outfit` TrueType font (Startup Server Browser & Loading Screen).
    Outfit,
    /// Native Windows `Segoe UI` (In-World HUD).
    SegoeUi,
    /// Native Windows `Consolas` monospace (`F8` drop-down client console).
    Consolas,
}

impl OverlayFont {
    /// Returns the GDI family name selected via `CreateFontW`.
    pub const fn family_name(self) -> &'static str {
        match self {
            Self::Outfit => "Outfit",
            Self::SegoeUi => "Segoe UI",
            Self::Consolas => "Consolas",
        }
    }
}

// ---- Design #2 Flat Steam Industrial Catalog Color Tokens (RGBA8, zero gradients) ----

pub const COL_BG_APP: [u8; 4] = [0x17, 0x1A, 0x21, 0xFF];
pub const COL_BG_SIDEBAR: [u8; 4] = [0x16, 0x1C, 0x24, 0xFF];
pub const COL_BG_SURFACE: [u8; 4] = [0x1B, 0x22, 0x2C, 0xFF];
pub const COL_BG_ROW_ALT: [u8; 4] = [0x23, 0x2C, 0x39, 0xFF];
pub const COL_BG_HOVER: [u8; 4] = [0x2A, 0x35, 0x45, 0xFF];
pub const COL_BORDER: [u8; 4] = [0x2E, 0x39, 0x4A, 0xFF];
/// Button fill. `COL_TEXT_CRISP` on it is 4.7:1; hover goes darker so the label stays above 4.5:1.
pub const COL_ACCENT_GREEN: [u8; 4] = [0x4C, 0x7A, 0x17, 0xFF];
pub const COL_ACCENT_GREEN_HOVER: [u8; 4] = [0x3F, 0x65, 0x13, 0xFF];
/// Brand green for the logo, accent strips and the default loading-screen accent. Never behind text.
pub const COL_ACCENT_BRAND: [u8; 4] = [0x5B, 0x8E, 0x1C, 0xFF];
pub const COL_ACCENT_BLUE: [u8; 4] = [0x4C, 0xA3, 0xE8, 0xFF];
/// Own-HUD armor bar fill.
pub const COL_ARMOR: [u8; 4] = COL_ACCENT_BLUE;
pub const COL_STATUS_ONLINE: [u8; 4] = [0x38, 0xB2, 0x61, 0xFF];
pub const COL_HEALTH_MID: [u8; 4] = [0xE0, 0xA3, 0x26, 0xFF];
pub const COL_STATUS_WARN: [u8; 4] = [0xD9, 0x77, 0x06, 0xFF];
pub const COL_DANGER: [u8; 4] = [0xD9, 0x44, 0x44, 0xFF];
/// Maximum distance in meters at which overhead player nametags are rendered.
pub const NAMETAG_MAX_DIST: f32 = 25.0;
pub const COL_TEXT_PRIMARY: [u8; 4] = [0xE6, 0xEC, 0xF5, 0xFF];
pub const COL_TEXT_CRISP: [u8; 4] = [0xF2, 0xF5, 0xF8, 0xFF];
pub const COL_TEXT_MUTED: [u8; 4] = [0x8B, 0x99, 0xAD, 0xFF];
pub const COL_LOGO_SILVER: [u8; 4] = [0xDC, 0xE2, 0xE8, 0xFF];
pub const COL_TAG_BG: [u8; 4] = [0x1C, 0x2B, 0x3F, 0xFF];
pub const COL_TAG_TEXT: [u8; 4] = [0x9F, 0xC5, 0xE8, 0xFF];
pub const COL_PILL_ACTIVE_BG: [u8; 4] = [0x22, 0x35, 0x4A, 0xFF];
pub const COL_CONSOLE_BG: [u8; 4] = [0x11, 0x16, 0x1E, 0xFF];
pub const COL_CONSOLE_PROMPT_BG: [u8; 4] = [0x17, 0x1A, 0x21, 0xFF];
pub const COL_CONSOLE_BORDER: [u8; 4] = [0x2E, 0x3A, 0x4B, 0xFF];
pub const COL_TRANSPARENT: [u8; 4] = [0x00, 0x00, 0x00, 0x00];

/// Maximum characters stored in Direct Connect input.
pub const MAX_DIRECT_CONNECT_LEN: usize = 128;
/// Maximum characters stored in Chat input.
pub const MAX_CHAT_INPUT_LEN: usize = 180;
/// Maximum characters stored in F8 console command input.
pub const MAX_CONSOLE_INPUT_LEN: usize = 200;
/// Maximum chat lines kept in the in-world HUD scrollback.
const MAX_CHAT_HISTORY: usize = 12;
/// Maximum log lines retained in the F8 drop-down console.
const MAX_CONSOLE_LOGS: usize = 256;
/// Maximum command history entries retained in the F8 drop-down console.
const MAX_CONSOLE_HISTORY: usize = 64;

/// Top-level screen state for the standalone cross-fork overlay.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum OverlayScreen {
    StartupBrowser,
    Loading,
    InWorld,
}

/// Active view inside the 2-View Startup Server Browser Platform Shell.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum BrowserView {
    /// Clean Home dashboard with Play CTA, Last Connected, Quick Access, Featured Server, and Updates.
    Home,
    /// Full-width scannable Server List table with top search bar and filter chips.
    ServerList,
}

/// Top navigation tabs in the Startup Server Browser.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum BrowserTab {
    All,
    Public,
    Whitelisted,
    Favorites,
    Recent,
}

impl BrowserTab {
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Public => "Public",
            Self::Whitelisted => "Whitelisted",
            Self::Favorites => "Favorites",
            Self::Recent => "Recent",
        }
    }
}

/// The six steps of joining a server, as the loading screen lists them:
/// `Resolving -> Connecting -> Authenticating -> Loading resources (X of Y) -> Loading the world
/// -> Entering the world`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum LoadingStage {
    Resolving = 1,
    Connecting = 2,
    Authenticating = 3,
    SyncingResources = 4,
    LoadingWorld = 5,
    EnteringWorld = 6,
}

impl LoadingStage {
    pub const ALL: [Self; 6] = [
        Self::Resolving,
        Self::Connecting,
        Self::Authenticating,
        Self::SyncingResources,
        Self::LoadingWorld,
        Self::EnteringWorld,
    ];

    pub const fn step_index(self) -> u8 {
        self as u8
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Resolving => "Finding the server",
            Self::Connecting => "Connecting",
            Self::Authenticating => "Signing in",
            Self::SyncingResources => "Loading resources",
            Self::LoadingWorld => "Loading the world",
            Self::EnteringWorld => "Entering the world",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Resolving => "1/6  Finding the server",
            Self::Connecting => "2/6  Connecting",
            Self::Authenticating => "3/6  Signing in",
            Self::SyncingResources => "4/6  Loading resources",
            Self::LoadingWorld => "5/6  Loading the world",
            Self::EnteringWorld => "6/6  Entering the world",
        }
    }

    pub fn label_with_progress(self, synced: usize, total: usize) -> String {
        match self {
            Self::SyncingResources if total > 0 => {
                format!(
                    "4/6  Loading resources ({} of {})",
                    synced.min(total),
                    total
                )
            }
            _ => self.label().to_owned(),
        }
    }

    pub const fn progress_pct(self) -> u8 {
        match self {
            Self::Resolving => 6,
            Self::Connecting => 14,
            Self::Authenticating => 22,
            Self::SyncingResources => 26,
            Self::LoadingWorld => 82,
            Self::EnteringWorld => 100,
        }
    }

    pub fn progress_pct_with_resources(self, synced: usize, total: usize) -> u8 {
        match self {
            Self::SyncingResources if total > 0 => {
                (26 + (synced.min(total) * 54) / total).min(80) as u8
            }
            _ => self.progress_pct(),
        }
    }
}

/// GlobalState bag key carrying customizable loading screen branding JSON.
pub const LOADING_SCREEN_BAG_KEY: &str = "americasm:loading_screen";

/// Parsed server-authoritative Flat Industrial loading screen theme from
/// `GlobalState["americasm:loading_screen"]` (and optional bounded companion keys).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoadingScreenTheme {
    pub enabled: bool,
    pub title: String,
    pub subtitle: String,
    pub accent_rgba: [u8; 4],
    pub bg_rgba: [u8; 4],
    pub discord_url: String,
    pub website_url: String,
    pub tips: Vec<String>,
    pub rules: Vec<String>,
}

impl Default for LoadingScreenTheme {
    fn default() -> Self {
        Self {
            enabled: true,
            title: String::new(),
            subtitle: String::new(),
            accent_rgba: COL_ACCENT_BRAND,
            bg_rgba: COL_BG_APP,
            discord_url: String::new(),
            website_url: String::new(),
            tips: Vec::new(),
            rules: Vec::new(),
        }
    }
}

/// Parses `#RRGGBB` or `RRGGBB` into an opaque RGBA8 color (`alpha = 0xFF`), or returns `fallback`.
pub fn parse_hex_rgba(raw: &str, fallback: [u8; 4]) -> [u8; 4] {
    let trimmed = raw.trim();
    let hex = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return fallback;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).unwrap_or(fallback[0]);
    let g = u8::from_str_radix(&hex[2..4], 16).unwrap_or(fallback[1]);
    let b = u8::from_str_radix(&hex[4..6], 16).unwrap_or(fallback[2]);
    [r, g, b, 0xFF]
}

fn find_json_key_val<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\"");
    let mut search_from = 0usize;
    while let Some(rel) = json[search_from..].find(&needle) {
        let abs = search_from + rel;
        let after_key = json[abs + needle.len()..].trim_start();
        if let Some(after_colon) = after_key.strip_prefix(':') {
            return Some(after_colon.trim_start());
        }
        search_from = abs + needle.len();
    }
    None
}

fn parse_theme_json_bool(json: &str, key: &str) -> Option<bool> {
    let after = find_json_key_val(json, key)?;
    if after.starts_with("true") {
        Some(true)
    } else if after.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

fn parse_theme_json_str(json: &str, key: &str) -> Option<String> {
    let after = find_json_key_val(json, key)?;
    let rest = after.strip_prefix('"')?;
    let mut out = String::new();
    let mut escaped = false;
    for ch in rest.chars() {
        if escaped {
            match ch {
                'n' => out.push(' '),
                'r' => {}
                't' => out.push(' '),
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                other => out.push(other),
            }
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return Some(out);
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    None
}

fn parse_theme_json_str_array(json: &str, key: &str) -> Option<Vec<String>> {
    let after = find_json_key_val(json, key)?;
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
                    'n' | 't' => out.push(' '),
                    'r' => {}
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    other => out.push(other),
                }
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                break;
            } else if !ch.is_control() {
                out.push(ch);
            }
        }
        let trimmed = out.trim().to_owned();
        if !trimmed.is_empty() && items.len() < 8 {
            items.push(trimmed);
        }
    }
}

impl LoadingScreenTheme {
    /// Parses a `GlobalState["americasm:loading_screen"]` JSON string into a [`LoadingScreenTheme`].
    pub fn from_json(json: &str) -> Option<Self> {
        let trimmed = json.trim();
        if !trimmed.starts_with('{') {
            return None;
        }
        let enabled = parse_theme_json_bool(trimmed, "enabled").unwrap_or(true);
        let title = parse_theme_json_str(trimmed, "title").unwrap_or_default();
        let subtitle = parse_theme_json_str(trimmed, "subtitle").unwrap_or_default();
        let accent_rgba = parse_theme_json_str(trimmed, "accent_hex")
            .map_or(COL_ACCENT_BRAND, |s| parse_hex_rgba(&s, COL_ACCENT_BRAND));
        let bg_rgba = parse_theme_json_str(trimmed, "bg_hex")
            .map_or(COL_BG_APP, |s| parse_hex_rgba(&s, COL_BG_APP));
        let discord_url = parse_theme_json_str(trimmed, "discord_url").unwrap_or_default();
        let website_url = parse_theme_json_str(trimmed, "website_url").unwrap_or_default();
        let tips = parse_theme_json_str_array(trimmed, "tips").unwrap_or_default();
        let rules = parse_theme_json_str_array(trimmed, "rules").unwrap_or_default();
        Some(Self {
            enabled,
            title,
            subtitle,
            accent_rgba,
            bg_rgba,
            discord_url,
            website_url,
            tips,
            rules,
        })
    }

    /// Reads `GlobalState["americasm:loading_screen"]` (plus optional bounded companion keys)
    /// from the replicated [`americasm_proto::StateBagStore`].
    pub fn from_state_bags(bags: &americasm_proto::StateBagStore) -> Option<Self> {
        use americasm_proto::{BagTarget, BagValue};
        let BagValue::Str(raw) = bags.get(BagTarget::Global, LOADING_SCREEN_BAG_KEY)? else {
            return None;
        };
        let mut theme = Self::from_json(raw)?;
        if let Some(BagValue::Str(links_json)) =
            bags.get(BagTarget::Global, "americasm:loading_screen:links")
        {
            if theme.discord_url.is_empty()
                && let Some(d) = parse_theme_json_str(links_json, "discord_url")
            {
                theme.discord_url = d;
            }
            if theme.website_url.is_empty()
                && let Some(w) = parse_theme_json_str(links_json, "website_url")
            {
                theme.website_url = w;
            }
        }
        if theme.tips.is_empty() {
            for i in 0..8 {
                let key = format!("{LOADING_SCREEN_BAG_KEY}:tip:{i}");
                if let Some(BagValue::Str(s)) = bags.get(BagTarget::Global, &key) {
                    let t = s.trim();
                    if !t.is_empty() {
                        theme.tips.push(t.to_owned());
                    }
                }
            }
        }
        if theme.rules.is_empty() {
            for i in 0..8 {
                let key = format!("{LOADING_SCREEN_BAG_KEY}:rule:{i}");
                if let Some(BagValue::Str(s)) = bags.get(BagTarget::Global, &key) {
                    let r = s.trim();
                    if !r.is_empty() {
                        theme.rules.push(r.to_owned());
                    }
                }
            }
        }
        Some(theme)
    }

    /// Returns the rotating tip for the given elapsed seconds (rotates every 4 seconds).
    pub fn active_tip(&self, elapsed_secs: u64) -> Option<&str> {
        if self.tips.is_empty() {
            return None;
        }
        let idx = ((elapsed_secs / 4) as usize) % self.tips.len();
        self.tips.get(idx).map(String::as_str)
    }
}

/// Unexpected disconnect / server-restart recovery card shown over the Startup Browser.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisconnectCard {
    pub endpoint: String,
    pub server_name: String,
    pub reason: String,
}

/// Pure, unit-tested Direct-Connect & F8 `connect` address sanitizer.
///
/// - Trims whitespace and surrounding quotes.
/// - Strips `connect `, `join `, `americasm://`, `http://`, `https://`, and trailing `/`.
/// - Detects & fixes accidental double-paste (e.g.
///   `"136.148.214.244connect 136.148.214.244"` -> `"136.148.214.244"`,
///   `"136.148.214.244136.148.214.244"` -> `"136.148.214.244"`).
/// - Validates IPv4 / IPv6 / hostname + optional `:port` (`1..=65535`) and returns crisp
///   human-readable errors on malformed input.
pub fn sanitize_connect_address(raw: &str) -> Result<String, String> {
    let mut s = strip_connect_prefixes(raw);
    if s.is_empty() {
        return Err(
            "Enter a server address (e.g. play.americasm.tech or 127.0.0.1:30120).".to_owned(),
        );
    }

    // 1. Detect accidental double-paste separated by `connect`, scheme, or whitespace
    //    (e.g. "136.148.214.244connect 136.148.214.244" or "136.148.214.244 136.148.214.244").
    s = collapse_double_paste(&s);

    // Strip any trailing slash after collapse (e.g. "http://play.americasm.tech/").
    while let Some(stripped) = s.strip_suffix('/') {
        s = stripped.trim().to_owned();
    }
    if s.is_empty() {
        return Err(
            "Enter a server address (e.g. play.americasm.tech or 127.0.0.1:30120).".to_owned(),
        );
    }
    if s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!(
            "Invalid server address '{s}': unexpected spaces or control characters."
        ));
    }

    validate_host_and_optional_port(&s)?;
    Ok(s)
}

fn strip_connect_prefixes(raw: &str) -> String {
    let mut s = raw
        .trim()
        .trim_matches(|c| matches!(c, '"' | '\'' | '`'))
        .trim()
        .to_owned();
    loop {
        let lower = s.to_ascii_lowercase();
        let next = if lower.starts_with("connect ") || lower.starts_with("connect\t") {
            s[7..].trim()
        } else if lower.starts_with("join ") || lower.starts_with("join\t") {
            s[4..].trim()
        } else if lower.starts_with("americasm://") {
            s[12..].trim()
        } else if lower.starts_with("https://") {
            s[8..].trim()
        } else if lower.starts_with("http://") {
            s[7..].trim()
        } else {
            break;
        };
        s = next
            .trim_matches(|c| matches!(c, '"' | '\'' | '`'))
            .trim()
            .to_owned();
    }
    while let Some(stripped) = s.strip_suffix('/') {
        s = stripped.trim().to_owned();
    }
    s
}

fn collapse_double_paste(input: &str) -> String {
    let mut cur = input.to_owned();
    for _ in 0..3 {
        let lower = cur.to_ascii_lowercase();
        // Check embedded duplicate command/scheme markers inside the string.
        let mut collapsed = None;
        for marker in ["connect ", "join ", "americasm://", "https://", "http://"] {
            if let Some(pos) = lower.find(marker)
                && pos > 0
            {
                let left = strip_connect_prefixes(&cur[..pos]);
                let right = strip_connect_prefixes(&cur[pos..]);
                if !left.is_empty() && left.eq_ignore_ascii_case(&right) {
                    collapsed = Some(left);
                    break;
                }
            }
        }
        if let Some(next) = collapsed {
            cur = next;
            continue;
        }

        // Check whitespace-separated duplicate paste (e.g. "1.2.3.4 1.2.3.4").
        if let Some((a, b)) = cur.split_once(char::is_whitespace) {
            let left = strip_connect_prefixes(a);
            let right = strip_connect_prefixes(b);
            if !left.is_empty() && left.eq_ignore_ascii_case(&right) {
                cur = left;
                continue;
            }
        }

        // Check exact adjacent concatenation (e.g. "136.148.214.244136.148.214.244").
        if cur.len() >= 6 && cur.len().is_multiple_of(2) {
            let half = cur.len() / 2;
            if cur.is_char_boundary(half) {
                let left = &cur[..half];
                let right = &cur[half..];
                if left.eq_ignore_ascii_case(right) && validate_host_and_optional_port(left).is_ok()
                {
                    cur = left.to_owned();
                    continue;
                }
            }
        }
        break;
    }
    cur
}

fn validate_host_and_optional_port(s: &str) -> Result<(), String> {
    if s.len() > 253 {
        return Err("Server address is too long (maximum 253 characters).".to_owned());
    }
    if s.contains('/') || s.contains('?') || s.contains('#') || s.contains('@') {
        return Err(format!(
            "Invalid server address '{s}': remove any URL path, query, or credentials."
        ));
    }

    let (host, port_opt) = if let Some(rest) = s.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            return Err(format!("Invalid IPv6 address '{s}': missing closing ']'."));
        };
        let ipv6_host = &rest[..end];
        if ipv6_host.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(format!("Invalid IPv6 address '[{ipv6_host}]'."));
        }
        let after = &rest[end + 1..];
        let port = if after.is_empty() {
            None
        } else if let Some(p) = after.strip_prefix(':') {
            Some(p)
        } else {
            return Err(format!(
                "Invalid server address '{s}': expected ':port' after ']'."
            ));
        };
        (ipv6_host, port)
    } else if let Some((h, p)) = s.rsplit_once(':') {
        if h.contains(':') {
            return Err(format!(
                "Wrap IPv6 addresses in brackets, e.g. '[{s}]:30120'."
            ));
        }
        (h, Some(p))
    } else {
        (s, None)
    };

    if let Some(port_str) = port_opt {
        if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!(
                "Invalid port '{port_str}' (expected a number between 1 and 65535)."
            ));
        }
        let port: u16 = port_str.parse().map_err(|_| {
            format!("Invalid port '{port_str}' (expected a number between 1 and 65535).")
        })?;
        if port == 0 {
            return Err("Invalid port '0' (expected a number between 1 and 65535).".to_owned());
        }
    }

    if host.is_empty() {
        return Err("Server hostname or IP cannot be empty.".to_owned());
    }

    // Bracketed IPv6 already validated above.
    if s.starts_with('[') {
        return Ok(());
    }

    // If every character is a digit or '.', enforce strict IPv4 format (`a.b.c.d`, 0..=255).
    if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        if host.parse::<std::net::Ipv4Addr>().is_err() {
            return Err(format!(
                "Invalid IPv4 address '{host}' (expected four 0-255 octets, e.g. 127.0.0.1)."
            ));
        }
        return Ok(());
    }

    // DNS hostname validation: labels of `[a-zA-Z0-9-]`, no empty labels, no leading/trailing `-`.
    if host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return Err(format!("Invalid server hostname '{host}'."));
    }
    for label in host.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(format!(
                "Invalid server hostname '{host}': contains unsupported characters."
            ));
        }
    }
    Ok(())
}

/// Clickable UI bounding box in canvas pixel coordinates.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct HitRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl HitRect {
    #[inline]
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    #[inline]
    pub const fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

/// The Creator's base bodies: one Male (the default) and one Female MetaPed player base.
pub const RP_PED_PRESETS: &[(&str, u64)] = &[
    // One male and one female base, both verified in game to take the Creator's clothing.
    // Other bases were removed: ambient MetaPeds never equip player items (their random
    // outfit replaced the Creator's), several showed bare body layers, the story base is
    // the female protagonist body, and `ag_beu_player02_f_00` failed to swap in.
    ("Male 1", 0x682F_7549_0EDA_43FB), // ag_beu_player01_m_00
    // Two more male player bodies, each with its own face (the game has no face items):
    // both wore every sampled top, pants, shoes, hair and accessory in the 2026-12-11 sweep.
    ("Male 2", 0x0439_4769_D393_0D70), // ag_beu_player03_m_00
    ("Male 3", 0x16B3_17AF_C9C8_EF3E), // ag_tss_player01_m_00
    ("Female", 0x7993_ED5C_A897_8529), // ag_tss_player02_f_00
];

/// Default starting model for every new character (Male, `ag_beu_player01_m_00`).
pub const DEFAULT_RP_PED_MODEL: u64 = RP_PED_PRESETS[0].1;

/// Live appearance draft edited in the standalone Character Creator and synced to the server.
///
/// Carries both legacy slot indices (`hair_style`, `top_drawable`, etc.) for wire compatibility
/// and the exact 32-bit RAGE9 MetaPed wardrobe item hashes + optional body morph floats.
#[derive(Copy, Clone, Debug, Default)]
pub struct CreatorAppearanceDraft {
    pub ped_model: u64,
    pub hair_style: u16,
    pub hair_color: u8,
    pub beard_style: u16,
    pub top_drawable: u16,
    pub top_texture: u8,
    pub pants_drawable: u16,
    pub pants_texture: u8,
    pub shoes_drawable: u16,
    pub shoes_texture: u8,
    pub accessories_drawable: u16,
    pub accessories_texture: u8,
    /// Hat and glasses slots (1-based within the gender's hats / glasses, 0 = none), worn
    /// together with the accessory.
    pub hat: u16,
    pub glasses: u16,
    /// T-shirt under an open top (1-based within the gender's undershirts, 0 = plain T-shirt).
    pub undershirt: u16,
    // Real 32-bit RAGE9 MetaPed wardrobe item hashes (0 = default / unchanged).
    pub hair_item_hash: u32,
    pub hair_color_item_hash: u32,
    pub beard_item_hash: u32,
    pub eyebrows_item_hash: u32,
    pub top_item_hash: u32,
    pub pants_item_hash: u32,
    pub shoes_item_hash: u32,
    pub accessory_item_hash: u32,
    pub hat_item_hash: u32,
    pub glasses_item_hash: u32,
    pub undershirt_item_hash: u32,
    // Optional body-shape morph sliders (`[-0.5, 1.5]`, `None` = default).
    pub body_chest: Option<f32>,
    pub body_belly: Option<f32>,
    pub body_muscle: Option<f32>,
    pub body_hip: Option<f32>,
    pub body_shoulder: Option<f32>,
    /// A game character's outfit hash (0 = its default outfit).
    pub outfit: u32,
}

/// Alias for [`CreatorAppearanceDraft`].
pub type CharacterAppearanceDraft = CreatorAppearanceDraft;

#[inline]
fn opt_f32_eq(a: Option<f32>, b: Option<f32>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            let bx = if x == 0.0 {
                0.0f32.to_bits()
            } else {
                x.to_bits()
            };
            let by = if y == 0.0 {
                0.0f32.to_bits()
            } else {
                y.to_bits()
            };
            bx == by
        }
        _ => false,
    }
}

impl PartialEq for CreatorAppearanceDraft {
    fn eq(&self, other: &Self) -> bool {
        self.ped_model == other.ped_model
            && self.hair_style == other.hair_style
            && self.hair_color == other.hair_color
            && self.beard_style == other.beard_style
            && self.top_drawable == other.top_drawable
            && self.top_texture == other.top_texture
            && self.pants_drawable == other.pants_drawable
            && self.pants_texture == other.pants_texture
            && self.shoes_drawable == other.shoes_drawable
            && self.shoes_texture == other.shoes_texture
            && self.accessories_drawable == other.accessories_drawable
            && self.accessories_texture == other.accessories_texture
            && self.hair_item_hash == other.hair_item_hash
            && self.hair_color_item_hash == other.hair_color_item_hash
            && self.beard_item_hash == other.beard_item_hash
            && self.eyebrows_item_hash == other.eyebrows_item_hash
            && self.top_item_hash == other.top_item_hash
            && self.pants_item_hash == other.pants_item_hash
            && self.shoes_item_hash == other.shoes_item_hash
            && self.accessory_item_hash == other.accessory_item_hash
            && self.hat == other.hat
            && self.glasses == other.glasses
            && self.hat_item_hash == other.hat_item_hash
            && self.glasses_item_hash == other.glasses_item_hash
            && self.undershirt == other.undershirt
            && self.undershirt_item_hash == other.undershirt_item_hash
            && opt_f32_eq(self.body_chest, other.body_chest)
            && opt_f32_eq(self.body_belly, other.body_belly)
            && opt_f32_eq(self.body_muscle, other.body_muscle)
            && opt_f32_eq(self.body_hip, other.body_hip)
            && opt_f32_eq(self.body_shoulder, other.body_shoulder)
            && self.outfit == other.outfit
    }
}

impl Eq for CreatorAppearanceDraft {}

/// Customizable MetaPed appearance attribute steppers in the Character Creator.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum CreatorField {
    HairStyle,
    HairColor,
    BeardStyle,
    EyebrowsStyle,
    TopStyle,
    TopVar,
    PantsStyle,
    PantsVar,
    ShoesStyle,
    ShoesVar,
    AccStyle,
    AccVar,
    HatStyle,
    GlassesStyle,
    UnderStyle,
    BodyChest,
    BodyBelly,
    BodyMuscle,
    BodyHip,
    BodyShoulder,
    /// A game character's outfit (presets, or random looks).
    Outfit,
}

/// Semantic action triggered when a [`HitRect`] is clicked.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum HitAction {
    SelectHome,
    SelectTab(BrowserTab),
    ToggleDirectConnect,
    ToggleHideFull,
    ToggleHideEmpty,
    FocusDirectConnect,
    FocusSearch,
    ClickConnectButton,
    ClickRefresh,
    ClickQuit,
    SelectServerRow(usize),
    ConnectServerRow(usize),
    ToggleFavoriteRow(usize),
    ConnectLastRecent,
    ToggleFavoriteLastRecent,
    ClickCancelLoading,
    /// Loading screen failure panel: fetch the resources that did not load again.
    ClickRetryResources,
    /// Loading screen failure panel: enter without the resources that did not load.
    ClickJoinAnyway,
    ClickReconnectLast,
    ClickDismissDisconnectCard,
    ClickExportDiagnostics,
    CreatorPrevModel,
    CreatorNextModel,
    CreatorAdjust(CreatorField, i8),
    CreatorRotate(i8),
    CreatorToggleZoom,
    CreatorRandomize,
    CreatorSubmit,
    /// Opens or closes the Creator's character browser.
    CreatorBrowseToggle,
    /// Browser group tab (`None` = every group).
    CreatorBrowseGroup(Option<PedGroup>),
    /// Browser row: the model at this position of `PED_MODELS`.
    CreatorBrowsePick(u16),
    CreatorBrowseFocusSearch,
}

/// High-level action emitted by UI interactions for [`crate::runtime`] to execute.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OverlayCommand {
    Connect {
        endpoint: String,
        server_name: String,
    },
    CancelConnect,
    /// Fetch the server resources that did not load again (loading screen Retry).
    RetryResources,
    /// Enter the server without the resources that did not load (loading screen Join anyway).
    JoinWithoutResources,
    Disconnect,
    Quit,
    SendChat(String),
    RefreshDirectory,
    SetPtt(bool),
    PreviewCharacterModel(u64),
    PreviewCharacterAppearance(CreatorAppearanceDraft),
    /// Becomes `model` again in another outfit: the outfit hash `outfit` (0 = the model's own
    /// pick, a new random look for a model without presets) or the model's outfit `preset`.
    PreviewCharacterOutfit {
        model: u64,
        outfit: u32,
        preset: Option<u16>,
    },
    CreatorCameraControl {
        rotate_delta_deg: i16,
        face_zoom: bool,
    },
    CreateCharacter {
        name: String,
        ped_model: u64,
        appearance: CreatorAppearanceDraft,
    },
    /// Exports a redacted `americasm-diag-<timestamp>.txt` into `<data-mp>\` and copies its path.
    ExportDiagnostics,
    /// Unblockable `Shift+Esc` emergency escape hatch releasing WebView2 NUI focus & cursor.
    EmergencyReleaseNuiFocus,
    /// Game client window moved or resized (`WM_SIZE` / `WM_MOVE`) -> resize WebView2 child HWND.
    NuiWindowResized {
        width: u32,
        height: u32,
    },
    /// Toggle or explicitly start/stop anonymized `AMPCAP01` client netdump recorder (`F8 netdump`).
    NetdumpControl(Option<bool>),
    /// List registered `RegisterKeyMapping` actions (`F8 binds`).
    ListKeybinds,
    /// Run the custom-content mount/register proof on the next in-world tick
    /// (`F8 streamproof [engine-folder]`).
    StreamProof(Option<String>),
    /// F8 `photo`: toggles photo mode.
    PhotoMode,
    /// F8 `capture`: logs every nearby player and car this client holds (also F9 when free).
    NetCapture,
    /// F8 `gadget <rod|binoculars|flashlight|off>` (chat `/gadget`): puts a handheld item in the
    /// hand, `0` puts away what the hand holds.
    Gadget(u32),
    /// Remap a keybind action (`F8 bind <action> <key>`).
    BindKey {
        action: String,
        key: String,
    },
    /// Set per-player Voice v2 volume multiplier (`volume_x100` in `0..=200`, `F8 voice_vol`).
    VoiceSetVolume {
        player_id: u16,
        volume_x100: u16,
    },
    /// Toggle per-player Voice v2 mute (`F8 voice_mute <pid>`).
    VoiceToggleMute {
        player_id: u16,
    },
    /// Toggle or explicitly enable/disable Energy+ZCR VAD (`F8 voice_vad [on|off]`).
    VoiceSetVad(Option<bool>),
    /// Play a short 440 Hz stereo audio test burst (`F8 voice_test`).
    VoiceTest,
}

/// Live camera projection state sampled from `grcViewport` for native-framerate 3D overlays.
#[derive(Copy, Clone, Debug)]
pub struct CameraProjectionSnapshot {
    pub view_proj: [[f32; 4]; 4],
    pub cam_pos: [f32; 3],
    pub cam_fwd: [f32; 3],
}

/// Declarative 3D ground/world marker registered via client Lua `RegisterWorldMarker`.
#[derive(Clone, Debug)]
pub struct WorldMarkerRender {
    pub handle: u32,
    /// `0` = ground ring/cylinder, `1` = vertical chevron/diamond, `2` = tall zone ring.
    pub kind: u8,
    pub pos: [f32; 3],
    pub scale: [f32; 3],
    pub color: [u8; 4],
    pub draw_dist: f32,
    /// The ground under the marker, probed by the game thread (`None` until found; rings then
    /// lie at `pos[2]`).
    pub ground: Option<crate::marker_ground::GroundPlane>,
    /// 0 = hidden behind a wall or the ground, 1 = in plain view (fades between).
    pub visible: f32,
}

/// Declarative floating 3D world prompt / `DrawText3D` entry registered via `RegisterWorldText`.
#[derive(Clone, Debug)]
pub struct WorldTextRender {
    pub handle: u32,
    pub pos: [f32; 3],
    pub text: String,
    pub max_dist: f32,
}

/// Overhead player nametag snapshot rendered within [`NAMETAG_MAX_DIST`] (25 m). It carries no
/// health: a player's health is shown only to that player (their own HUD bar).
#[derive(Clone, Debug)]
pub struct NametagRender {
    pub player_id: u16,
    pub name: String,
    pub world_pos: [f32; 3],
    pub downed: bool,
    pub speaking: bool,
}

/// Fallback 2D compass/radar blip entry used only if native minimap blip AOBs are absent.
#[derive(Clone, Debug)]
pub struct RadarBlipRender {
    pub id: u32,
    pub pos: [f32; 3],
    pub label: String,
    pub color: [u8; 4],
}

/// Per-resource live client telemetry entry rendered in `F8 resmon` and the Flat Industrial HUD strip.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ResmonEntryRender {
    pub name: String,
    pub avg_us: u64,
    pub peak_us: u64,
    pub memory_kb: u32,
    pub handles: u32,
    pub warnings: u32,
}

/// Live in-world HUD & console status snapshot supplied by [`crate::runtime`] on each frame.
#[derive(Clone, Debug, Default)]
pub struct InWorldHudSnapshot {
    pub connection_status: String,
    pub server_name: String,
    pub local_player_id: u16,
    pub identity_id: String,
    pub encrypted: bool,
    pub player_count: usize,
    pub max_players: u16,
    pub rtt_ms: u32,
    pub packet_loss_pct: f32,
    pub server_tick_hz: u16,
    pub active_remote_peds: u32,
    pub active_remote_vehicles: u32,
    pub active_remote_props: u32,
    pub fps: u32,
    pub local_nickname: String,
    /// The game's pause map has its cursor on the local player's own arrow: the overlay labels
    /// it with `local_nickname` next to the mouse cursor.
    pub map_self_hover: bool,
    pub cash: Option<i64>,
    pub bank: Option<i64>,
    pub voice_enabled: bool,
    pub voice_ptt: bool,
    pub voice_range: VoiceRange,
    /// The local player's own health on the server's scale (`100` = full), drawn as the HUD
    /// health bar; `None` hides it (not in the world).
    pub local_health: Option<f32>,
    /// The local player's own armor (`0..=100`); `None` or `0` draws no armor bar.
    pub local_armor: Option<f32>,
    pub peers: Vec<(u16, String)>,
    pub camera: Option<CameraProjectionSnapshot>,
    pub world_markers: Vec<WorldMarkerRender>,
    pub world_texts: Vec<WorldTextRender>,
    pub nametags: Vec<NametagRender>,
    pub radar_blips: Vec<RadarBlipRender>,
    pub resmon_entries: Vec<ResmonEntryRender>,
    /// Negotiated LMP3 capability bitmask (`0` = legacy `LMP2`, non-zero = `LMP3`).
    pub lmp3_caps: u64,
    /// Local player world position `(x, y, z)` for `F8 devhud`.
    pub local_pos: [f32; 3],
    /// Local player heading in degrees `[0, 360)` for `F8 devhud`.
    pub local_heading_deg: f32,
    /// OneSync scope tier counts around local player (`Near <= 40m`, `Mid <= 120m`, `Far <= 300m`).
    pub scope_near_count: u32,
    pub scope_mid_count: u32,
    pub scope_far_count: u32,
    /// `true` while `F8 netdump` is actively recording anonymized `AMPCAP01` frames.
    pub netdump_active: bool,
    /// Native DX12 fallback render commands emitted by `ProtonFallbackBridge` when WebView2 is absent.
    pub proton_fallback_commands: Vec<americasm_nui::FallbackRenderCommand>,
}

impl InWorldHudSnapshot {
    /// Returns `"LMP3"` when LMP3 capabilities were negotiated, or `"LMP2"` in fallback mode.
    #[inline]
    pub const fn protocol_mode_label(&self) -> &'static str {
        if self.lmp3_caps != 0 { "LMP3" } else { "LMP2" }
    }
}

/// CPU-side RGBA8 overlay framebuffer rendered cleanly with zero gradients.
///
/// On high-DPI / 1440p / 4K displays (`phys_height > 1080`), `resize_physical(phys_w, phys_h)`
/// keeps `width × height` in logical 1080p coordinates while allocating the full native
/// `phys_width × phys_height` pixel buffer and rasterizing TTF fonts at native `px_size * dpi_scale`
/// (e.g. crisp 30px native 4K glyphs instead of blurry 1080p bilinear upscaling).
///
/// The canvas also tracks which pixels it touched, so an in-world frame clears, copies and
/// uploads only the area that changed (a nametag or a marker) instead of all 33 MB of a 4K
/// buffer, and the GPU blends only the area that holds something.
pub struct OverlayCanvas {
    pub width: u32,
    pub height: u32,
    pub phys_width: u32,
    pub phys_height: u32,
    pub dpi_scale: f32,
    pub pixels: Vec<u8>,
    /// Boxes around everything drawn since the last clear: the area that holds visible pixels.
    drawn: RectSet,
    /// Pixels changed since the GPU copy of the canvas was last updated.
    pending_upload: RectSet,
    /// The buffer was just allocated or re-laid out: the next clear wipes all of it.
    needs_full_clear: bool,
    /// Fallback (`AMERICASM_OVERLAY_FULL_UPLOAD=1`): every transparent clear wipes everything.
    always_full_clear: bool,
}

/// A physical-pixel rectangle `[x0, x1) × [y0, y1)` of the overlay canvas.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PixelRect {
    pub x0: u32,
    pub y0: u32,
    pub x1: u32,
    pub y1: u32,
}

impl PixelRect {
    /// `None` when the rectangle holds no pixel.
    pub fn new(x0: u32, y0: u32, x1: u32, y1: u32) -> Option<Self> {
        (x0 < x1 && y0 < y1).then_some(Self { x0, y0, x1, y1 })
    }

    #[must_use]
    pub fn union(self, other: Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    pub fn width(&self) -> u32 {
        self.x1 - self.x0
    }

    pub fn height(&self) -> u32 {
        self.y1 - self.y0
    }

    pub fn area(&self) -> u64 {
        u64::from(self.width()) * u64::from(self.height())
    }

    /// `true` when the two boxes share a pixel or are at most `gap` pixels apart.
    fn near(&self, other: &Self, gap: u32) -> bool {
        self.x0 <= other.x1.saturating_add(gap)
            && other.x0 <= self.x1.saturating_add(gap)
            && self.y0 <= other.y1.saturating_add(gap)
            && other.y0 <= self.y1.saturating_add(gap)
    }

    /// This box clipped to `[0, w) × [0, h)`, `None` when nothing is left.
    pub fn clipped(self, w: u32, h: u32) -> Option<Self> {
        Self::new(self.x0, self.y0, self.x1.min(w), self.y1.min(h))
    }
}

/// Most boxes a [`RectSet`] keeps apart.
pub const RECT_SET_CAPACITY: usize = 8;
/// Boxes closer than this many pixels merge (the glyphs of one label, a bar and its text).
const RECT_MERGE_GAP: u32 = 24;

/// Up to [`RECT_SET_CAPACITY`] boxes that never share a pixel.
///
/// A box that touches or nearly touches another merges with it. Past capacity, the two boxes
/// whose union adds the least area merge. Nametags over three players at different places on
/// the screen therefore stay three small boxes instead of one box over most of a 4K screen,
/// which every frame would copy, upload and blend in full.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RectSet {
    rects: [PixelRect; RECT_SET_CAPACITY],
    len: usize,
}

impl RectSet {
    /// A set holding just `r`.
    pub fn single(r: PixelRect) -> Self {
        let mut set = Self::default();
        set.insert(r);
        set
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn as_slice(&self) -> &[PixelRect] {
        &self.rects[..self.len]
    }

    /// Pixels covered (the boxes never overlap).
    pub fn area(&self) -> u64 {
        self.as_slice().iter().map(PixelRect::area).sum()
    }

    /// One box around all of them.
    pub fn bounds(&self) -> Option<PixelRect> {
        self.as_slice().iter().copied().reduce(PixelRect::union)
    }

    pub fn clear(&mut self) {
        self.len = 0;
    }

    /// Every box clipped to `[0, w) × [0, h)`; boxes left empty are dropped.
    #[must_use]
    pub fn clipped(&self, w: u32, h: u32) -> Self {
        let mut out = Self::default();
        for r in self.as_slice().iter().filter_map(|r| r.clipped(w, h)) {
            out.rects[out.len] = r;
            out.len += 1;
        }
        out
    }

    fn remove(&mut self, i: usize) {
        self.rects.copy_within(i + 1..self.len, i);
        self.len -= 1;
    }

    pub fn insert(&mut self, r: PixelRect) {
        // Text, borders and icons usually fit inside the panel we just painted.
        // Only the last box can take this shortcut without changing merge order.
        if self
            .as_slice()
            .last()
            .is_some_and(|last| last.union(r) == *last)
        {
            return;
        }
        let mut r = r;
        // Absorb every box near `r`; repeat, because each absorption grows `r`.
        while let Some(i) = self
            .as_slice()
            .iter()
            .position(|e| e.near(&r, RECT_MERGE_GAP))
        {
            r = r.union(self.rects[i]);
            self.remove(i);
        }
        if self.len < RECT_SET_CAPACITY {
            self.rects[self.len] = r;
            self.len += 1;
            return;
        }
        // Full: merge `r` into one box, or two boxes together, whichever adds the least area.
        let growth =
            |a: PixelRect, b: PixelRect| a.union(b).area().saturating_sub(a.area() + b.area());
        let mut best = (u64::MAX, usize::MAX, 0);
        for i in 0..self.len {
            let g = growth(r, self.rects[i]);
            if g < best.0 {
                best = (g, usize::MAX, i);
            }
            for j in i + 1..self.len {
                let g = growth(self.rects[i], self.rects[j]);
                if g < best.0 {
                    best = (g, i, j);
                }
            }
        }
        let (_, i, j) = best;
        if i == usize::MAX {
            let merged = r.union(self.rects[j]);
            self.remove(j);
            self.insert(merged);
        } else {
            let merged = self.rects[i].union(self.rects[j]);
            self.remove(j);
            self.remove(i);
            self.rects[self.len] = r;
            self.len += 1;
            // The merged box may now overlap others: inserting it absorbs them.
            self.insert(merged);
        }
    }

    /// Adds every box of `other`.
    pub fn extend(&mut self, other: &Self) {
        for &r in other.as_slice() {
            self.insert(r);
        }
    }
}

impl OverlayCanvas {
    pub fn new(width: u32, height: u32) -> Self {
        let w = width.max(1);
        let h = height.max(1);
        Self {
            width: w,
            height: h,
            phys_width: w,
            phys_height: h,
            dpi_scale: 1.0,
            pixels: vec![0u8; (w as usize) * (h as usize) * 4],
            drawn: RectSet::default(),
            pending_upload: RectSet::default(),
            needs_full_clear: true,
            always_full_clear: false,
        }
    }

    /// Fallback to the old whole-canvas behaviour (`AMERICASM_OVERLAY_FULL_UPLOAD=1`).
    pub fn set_always_full_clear(&mut self, on: bool) {
        self.always_full_clear = on;
    }

    /// The whole physical canvas.
    pub fn full_rect(&self) -> PixelRect {
        PixelRect {
            x0: 0,
            y0: 0,
            x1: self.phys_width.max(1),
            y1: self.phys_height.max(1),
        }
    }

    /// Bounds of the visible content (everything drawn since the last clear), `None` when the
    /// canvas is fully transparent.
    pub fn content_bounds(&self) -> Option<PixelRect> {
        self.drawn.bounds()
    }

    /// Boxes holding the visible content: the only pixels the GPU needs to blend.
    pub fn content_rects(&self) -> RectSet {
        self.drawn
    }

    /// Bounds of the pixels changed since the GPU copy was last updated ([`Self::ack_upload`]).
    pub fn pending_upload(&self) -> Option<PixelRect> {
        self.pending_upload.bounds()
    }

    /// Boxes changed since the GPU copy was last updated: the only pixels to upload.
    pub fn pending_upload_rects(&self) -> RectSet {
        self.pending_upload
    }

    /// The GPU copy now matches the canvas.
    pub fn ack_upload(&mut self) {
        self.pending_upload.clear();
    }

    /// The GPU copy is new or lost: the next upload must carry the whole canvas.
    pub fn mark_all_pending(&mut self) {
        self.pending_upload = RectSet::single(self.full_rect());
    }

    /// Records that `[x0, x1) × [y0, y1)` (already clipped to the canvas) was written.
    #[inline]
    fn mark_drawn(&mut self, x0: u32, y0: u32, x1: u32, y1: u32) {
        if let Some(r) = PixelRect::new(x0, y0, x1, y1) {
            self.drawn.insert(r);
            self.pending_upload.insert(r);
        }
    }

    /// Re-laid-out buffer: forget what was drawn, wipe everything at the next clear.
    fn reset_tracking(&mut self) {
        self.drawn.clear();
        self.needs_full_clear = true;
        self.mark_all_pending();
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        if self.width == w && self.height == h && self.phys_width == w && self.phys_height == h {
            self.dpi_scale = 1.0;
            return;
        }
        self.width = w;
        self.height = h;
        self.phys_width = w;
        self.phys_height = h;
        self.dpi_scale = 1.0;
        self.pixels.resize((w as usize) * (h as usize) * 4, 0);
        self.reset_tracking();
    }

    /// Resizes the canvas to native physical swapchain dimensions (`phys_w × phys_h`) while
    /// scaling logical layout coordinates (`width × height`) cleanly to 1080p on 1440p/4K displays.
    pub fn resize_physical(&mut self, phys_w: u32, phys_h: u32) {
        let pw = phys_w.max(1);
        let ph = phys_h.max(1);
        let scale = if ph > 1080 {
            (ph as f32 / 1080.0).clamp(1.0, 2.5)
        } else {
            1.0
        };
        let lw = ((pw as f32 / scale).round() as u32).max(1);
        let lh = ((ph as f32 / scale).round() as u32).max(1);
        if self.phys_width == pw && self.phys_height == ph && self.width == lw && self.height == lh
        {
            self.dpi_scale = scale;
            return;
        }
        self.width = lw;
        self.height = lh;
        self.phys_width = pw;
        self.phys_height = ph;
        self.dpi_scale = scale;
        self.pixels.resize((pw as usize) * (ph as usize) * 4, 0);
        self.reset_tracking();
    }

    #[inline]
    fn to_phys(&self, logical: i32) -> i32 {
        if (self.dpi_scale - 1.0).abs() < 0.001 {
            logical
        } else {
            ((logical as f32) * self.dpi_scale).round() as i32
        }
    }

    pub fn clear(&mut self, color: [u8; 4]) {
        if color == [0; 4] {
            if self.needs_full_clear || self.always_full_clear {
                // Fresh or re-laid-out buffer: wipe all of it once.
                self.pixels.fill(0);
                self.mark_all_pending();
            } else {
                // Transparent in-world clear: only the boxes the last frame drew on hold pixels,
                // so a frame with nametags clears those boxes instead of the whole 33 MB 4K canvas.
                let stride = self.phys_width as usize * 4;
                for r in self.drawn.as_slice() {
                    let (c0, c1) = (r.x0 as usize * 4, r.x1 as usize * 4);
                    for row in r.y0..r.y1 {
                        let start = row as usize * stride;
                        if let Some(span) = self.pixels.get_mut(start + c0..start + c1) {
                            span.fill(0);
                        }
                    }
                }
                let drawn = self.drawn;
                self.pending_upload.extend(&drawn);
            }
            self.drawn.clear();
            self.needs_full_clear = false;
            return;
        }
        for px in self.pixels.chunks_exact_mut(4) {
            px.copy_from_slice(&color);
        }
        self.needs_full_clear = false;
        let full = self.full_rect();
        self.drawn = RectSet::single(full);
        self.pending_upload = RectSet::single(full);
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: [u8; 4]) {
        if w <= 0 || h <= 0 {
            return;
        }
        let px0 = self.to_phys(x);
        let py0 = self.to_phys(y);
        let px1 = self.to_phys(x.saturating_add(w));
        let py1 = self.to_phys(y.saturating_add(h));
        let x0 = px0.clamp(0, self.phys_width as i32) as u32;
        let y0 = py0.clamp(0, self.phys_height as i32) as u32;
        let x1 = px1.clamp(0, self.phys_width as i32) as u32;
        let y1 = py1.clamp(0, self.phys_height as i32) as u32;
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        self.mark_drawn(x0, y0, x1, y1);
        let stride = self.phys_width as usize * 4;
        let (c0, c1) = (x0 as usize * 4, x1 as usize * 4);
        for row in y0..y1 {
            let row_start = row as usize * stride;
            for px in self.pixels[row_start + c0..row_start + c1].chunks_exact_mut(4) {
                px.copy_from_slice(&color);
            }
        }
    }

    pub fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, thickness: i32, color: [u8; 4]) {
        let t = thickness.max(1);
        self.fill_rect(x, y, w, t, color);
        self.fill_rect(x, y + h - t, w, t, color);
        self.fill_rect(x, y, t, h, color);
        self.fill_rect(x + w - t, y, t, h, color);
    }

    /// Draws a crisp flat pixel line segment (Bresenham) with optional square brush thickness.
    pub fn draw_line(
        &mut self,
        mut x0: i32,
        mut y0: i32,
        x1: i32,
        y1: i32,
        thickness: i32,
        color: [u8; 4],
    ) {
        let t = thickness.max(1);
        let dx = (x1 - x0).abs();
        let dy = -(y1 - y0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        let max_steps = (dx + (-dy) + 1).min(4096);
        for _ in 0..max_steps {
            self.fill_rect(x0, y0, t, t, color);
            if x0 == x1 && y0 == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x0 += sx;
            }
            if e2 <= dx {
                err += dx;
                y0 += sy;
            }
        }
    }

    /// Rasterizes a closed 2D polygon in logical coordinates at native physical DPI using
    /// 2x2 subpixel scanline anti-aliasing (zero gradients, preserves opaque `alpha = 255`).
    pub fn fill_polygon(&mut self, points: &[(f32, f32)], color: [u8; 4]) {
        if points.len() < 3 || color[3] == 0 {
            return;
        }
        let scale = self.dpi_scale;
        let phys_pts: Vec<(f32, f32)> = points
            .iter()
            .map(|&(px, py)| (px * scale, py * scale))
            .collect();

        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for &(px, py) in &phys_pts {
            min_x = min_x.min(px);
            max_x = max_x.max(px);
            min_y = min_y.min(py);
            max_y = max_y.max(py);
        }

        let x0 = (min_x.floor() as i32).clamp(0, self.phys_width as i32);
        let x1 = (max_x.ceil() as i32).clamp(0, self.phys_width as i32);
        let y0 = (min_y.floor() as i32).clamp(0, self.phys_height as i32);
        let y1 = (max_y.ceil() as i32).clamp(0, self.phys_height as i32);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        self.mark_drawn(x0 as u32, y0 as u32, x1 as u32, y1 as u32);

        let n = phys_pts.len();
        let stride = self.phys_width as usize * 4;
        let ca = u32::from(color[3]);
        let mut x_nodes = Vec::with_capacity(n);

        for py in y0..y1 {
            let row_off = (py as usize) * stride;
            let span_len = (x1 - x0) as usize;
            let mut cov_row = vec![0u8; span_len];

            // 2x2 subpixel grid (y offsets 0.25 and 0.75, x offsets 0.25 and 0.75).
            for sy in [0.25f32, 0.75f32] {
                let scan_y = (py as f32) + sy;
                x_nodes.clear();
                let mut j = n - 1;
                for i in 0..n {
                    let (xi, yi) = phys_pts[i];
                    let (xj, yj) = phys_pts[j];
                    if (yi < scan_y && yj >= scan_y) || (yj < scan_y && yi >= scan_y) {
                        let denom = yj - yi;
                        if denom.abs() > 1e-6 {
                            x_nodes.push(xi + (scan_y - yi) / denom * (xj - xi));
                        }
                    }
                    j = i;
                }
                x_nodes.sort_by(|a, b| a.total_cmp(b));
                for pair in x_nodes.chunks_exact(2) {
                    let xa = pair[0];
                    let xb = pair[1];
                    if xb <= xa {
                        continue;
                    }
                    let sx_start = (xa.floor() as i32).max(x0);
                    let sx_end = (xb.ceil() as i32).min(x1);
                    for px in sx_start..sx_end {
                        let idx = (px - x0) as usize;
                        let fx = px as f32;
                        if fx + 0.25 >= xa && fx + 0.25 < xb {
                            cov_row[idx] += 1;
                        }
                        if fx + 0.75 >= xa && fx + 0.75 < xb {
                            cov_row[idx] += 1;
                        }
                    }
                }
            }

            for (idx, &hits) in cov_row.iter().enumerate() {
                if hits == 0 {
                    continue;
                }
                let off = row_off + ((x0 as usize) + idx) * 4;
                if hits == 4 && ca == 255 {
                    self.pixels[off..off + 4].copy_from_slice(&color);
                    continue;
                }
                let src_a = (u32::from(hits) * ca + 2) / 4;
                let dst = &mut self.pixels[off..off + 4];
                let inv = 255 - src_a;
                if dst[3] == 255 {
                    dst[0] =
                        ((u32::from(color[0]) * src_a + u32::from(dst[0]) * inv + 127) / 255) as u8;
                    dst[1] =
                        ((u32::from(color[1]) * src_a + u32::from(dst[1]) * inv + 127) / 255) as u8;
                    dst[2] =
                        ((u32::from(color[2]) * src_a + u32::from(dst[2]) * inv + 127) / 255) as u8;
                    dst[3] = 255;
                } else {
                    let dst_w = (u32::from(dst[3]) * inv + 127) / 255;
                    let out_a = (src_a + dst_w).clamp(1, 255);
                    dst[0] = ((u32::from(color[0]) * src_a + u32::from(dst[0]) * dst_w + out_a / 2)
                        / out_a) as u8;
                    dst[1] = ((u32::from(color[1]) * src_a + u32::from(dst[1]) * dst_w + out_a / 2)
                        / out_a) as u8;
                    dst[2] = ((u32::from(color[2]) * src_a + u32::from(dst[2]) * dst_w + out_a / 2)
                        / out_a) as u8;
                    dst[3] = out_a as u8;
                }
            }
        }
    }

    /// Draws the crisp geometric AmericasM A1 folded-ribbon "A" logo mark at `(x, y)` with
    /// logical square dimensions `size × size` (automatically razor-sharp at 1080p/1440p/4K).
    pub fn draw_a1_logo_mark(&mut self, x: i32, y: i32, size: i32) {
        if size <= 4 {
            return;
        }
        let ox = x as f32;
        let oy = y as f32;
        let s = size as f32;
        let pt = |u: f32, v: f32| -> (f32, f32) { (ox + u * s, oy + v * s) };

        // 1. Cool silver lower crossbar fold (#DCE2E8) — drawn first so outer legs sit cleanly over it.
        self.fill_polygon(
            &[
                pt(0.32, 0.62),
                pt(0.68, 0.62),
                pt(0.74, 0.76),
                pt(0.26, 0.76),
            ],
            COL_LOGO_SILVER,
        );
        // 2. Crisp white left ascending ribbon leg (#F2F5F8).
        self.fill_polygon(
            &[
                pt(0.08, 0.92),
                pt(0.28, 0.92),
                pt(0.54, 0.14),
                pt(0.42, 0.08),
            ],
            COL_TEXT_CRISP,
        );
        // 3. Primary green peak fold (#5B8E1C).
        self.fill_polygon(
            &[
                pt(0.42, 0.08),
                pt(0.58, 0.08),
                pt(0.75, 0.50),
                pt(0.56, 0.50),
            ],
            COL_ACCENT_BRAND,
        );
        // 4. Crisp white right descending ribbon leg (#F2F5F8).
        self.fill_polygon(
            &[
                pt(0.56, 0.50),
                pt(0.75, 0.50),
                pt(0.92, 0.92),
                pt(0.72, 0.92),
            ],
            COL_TEXT_CRISP,
        );
    }

    pub fn draw_text(&mut self, x: i32, y: i32, text: &str, scale: i32, color: [u8; 4]) {
        let px_size = (scale.max(1) * 8).clamp(10, 64) as u16;
        self.draw_text_styled(x, y, text, OverlayFont::Outfit, px_size, 500, color);
    }

    /// Draws anti-aliased mixed-case text using the requested [`OverlayFont`], pixel size, and weight.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text_styled(
        &mut self,
        x: i32,
        y: i32,
        text: &str,
        font: OverlayFont,
        px_size: u16,
        weight: u16,
        color: [u8; 4],
    ) {
        let max_w = (self.width as i32).saturating_sub(x).max(0);
        self.draw_text_clipped(x, y, max_w, text, font, px_size, weight, color);
    }

    /// Draws anti-aliased mixed-case text clipped horizontally to `max_w` logical pixels using the
    /// bounded per-glyph LRU bitmap cache (`GlyphCache`) at native physical DPI resolution.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text_clipped(
        &mut self,
        x: i32,
        y: i32,
        max_w: i32,
        text: &str,
        font: OverlayFont,
        px_size: u16,
        weight: u16,
        color: [u8; 4],
    ) {
        if text.is_empty() || max_w <= 0 || color[3] == 0 {
            return;
        }
        let phys_x = self.to_phys(x);
        let phys_y = self.to_phys(y);
        let phys_clip_right = self
            .to_phys(x.saturating_add(max_w))
            .min(self.phys_width as i32);
        let phys_px = if (self.dpi_scale - 1.0).abs() < 0.001 {
            px_size
        } else {
            ((px_size as f32 * self.dpi_scale).round() as u16).clamp(8, 128)
        };
        let mut cache = glyph_cache_for_run();
        let mut cx = phys_x;
        for ch in text.chars() {
            if cx >= phys_clip_right {
                break;
            }
            let glyph = get_or_rasterize_glyph(cache.as_deref_mut(), font, phys_px, weight, ch);
            let avail_w = phys_clip_right.saturating_sub(cx);
            if avail_w > 0 && glyph.width > 0 && glyph.height > 0 {
                self.blit_glyph_alpha(cx, phys_y, avail_w, &glyph, color);
            }
            cx = cx.saturating_add(glyph.advance.max(1));
        }
    }

    /// Measures `(width, height)` in pixels of `text` rendered with `(font, px_size, weight)`
    /// using cached glyph metrics (zero re-rasterization on warm glyphs).
    pub fn measure_text(text: &str, font: OverlayFont, px_size: u16, weight: u16) -> (i32, i32) {
        if text.is_empty() {
            return (0, i32::from(px_size.max(8)));
        }
        let mut cache = glyph_cache_for_run();
        let mut total_w: i32 = 0;
        let mut max_h: i32 = i32::from(px_size.max(8));
        for ch in text.chars() {
            let glyph = get_or_rasterize_glyph(cache.as_deref_mut(), font, px_size, weight, ch);
            total_w = total_w.saturating_add(glyph.advance.max(1));
            max_h = max_h.max(glyph.height as i32);
        }
        (total_w, max_h)
    }

    fn blit_glyph_alpha(
        &mut self,
        x: i32,
        y: i32,
        max_w: i32,
        glyph: &CachedGlyph,
        color: [u8; 4],
    ) {
        let clip_right = x.saturating_add(max_w).min(self.phys_width as i32);
        let x0 = x.max(0);
        let x1 = x.saturating_add(glyph.width as i32).min(clip_right);
        let y0 = y.max(0);
        let y1 = y
            .saturating_add(glyph.height as i32)
            .min(self.phys_height as i32);
        let ca = u32::from(color[3]);
        if ca == 0 || x0 >= x1 || y0 >= y1 {
            return;
        }
        self.mark_drawn(x0 as u32, y0 as u32, x1 as u32, y1 as u32);

        // Clip once per glyph, then walk only the visible spans of both buffers.
        let width = (x1 - x0) as usize;
        for dy in y0..y1 {
            let src = (dy - y) as usize * glyph.width as usize + (x0 - x) as usize;
            let start = (dy as usize * self.phys_width as usize + x0 as usize) * 4;
            let row = &mut self.pixels[start..start + width * 4];
            for (&cov, dst) in glyph.alpha[src..src + width]
                .iter()
                .zip(row.chunks_exact_mut(4))
            {
                if cov == 0 {
                    continue;
                }
                let src_a = (u32::from(cov) * ca + 127) / 255;
                if src_a == 0 {
                    continue;
                }
                if src_a == 255 || dst[3] == 0 {
                    dst.copy_from_slice(&[color[0], color[1], color[2], src_a as u8]);
                } else if dst[3] == 255 {
                    let inv = 255 - src_a;
                    dst[0] =
                        ((u32::from(color[0]) * src_a + u32::from(dst[0]) * inv + 127) / 255) as u8;
                    dst[1] =
                        ((u32::from(color[1]) * src_a + u32::from(dst[1]) * inv + 127) / 255) as u8;
                    dst[2] =
                        ((u32::from(color[2]) * src_a + u32::from(dst[2]) * inv + 127) / 255) as u8;
                    dst[3] = 255;
                } else {
                    blend_over(dst, [color[0], color[1], color[2]], src_a);
                }
            }
        }
    }
}

/// Shared background directory fetch state (masterlist HTTPS/HTTP + LAN UDP + Ping probes).
#[derive(Default)]
struct DirectoryFetchSlot {
    listings: Vec<ServerListing>,
    pings_ms: HashMap<String, u32>,
    fetching: bool,
    last_error: Option<String>,
    stale: bool,
    revision: u64,
}

/// Complete stateful UI controller for the standalone cross-fork Design #2 overlay.
pub struct StandaloneOverlayUi {
    pub screen: OverlayScreen,
    pub browser_view: BrowserView,
    pub direct_connect_open: bool,
    pub tab: BrowserTab,
    pub hide_full: bool,
    pub hide_empty: bool,
    pub direct_connect: String,
    pub direct_connect_focused: bool,
    pub direct_connect_select_all: bool,
    pub search_query: String,
    pub search_focused: bool,
    pub search_select_all: bool,
    pub selected_row: Option<usize>,
    pub scroll_offset: usize,
    pub favorites: HashSet<String>,
    pub servers: Vec<ServerListing>,
    pub server_pings: HashMap<String, u32>,
    pub browser_store: ServerBrowserStore,
    known_servers_path: Option<std::path::PathBuf>,
    pub loading_server_name: String,
    pub loading_endpoint: String,
    pub loading_stage: LoadingStage,
    pub loading_started_at: Option<Instant>,
    pub loading_resource_synced: usize,
    pub loading_resource_total: usize,
    /// The running resource download, while one runs.
    pub loading_download: Option<crate::join_gate::LoadingDownload>,
    /// Resources that did not load, with why: shows the Retry / Join anyway panel.
    pub loading_failures: Vec<(String, String)>,
    /// When the current step began, for "taking longer than usual".
    pub loading_stage_since: Option<Instant>,
    pub loading_theme: Option<LoadingScreenTheme>,
    pub disconnect_card: Option<DisconnectCard>,
    pub chat_open: bool,
    pub chat_input: String,
    pub chat_select_all: bool,
    pub chat_history: Vec<String>,
    pub console_open: bool,
    pub console_input: String,
    pub console_select_all: bool,
    pub console_logs: Vec<String>,
    pub console_history: Vec<String>,
    pub console_history_idx: Option<usize>,
    pub console_scroll: usize,
    pub cached_status_summary: String,
    pub resmon_hud_open: bool,
    pub netgraph_open: bool,
    pub devhud_open: bool,
    pub cached_resmon_entries: Vec<ResmonEntryRender>,
    pub scoreboard_open: bool,
    pub creator_open: bool,
    pub creator_name: String,
    pub creator_name_select_all: bool,
    pub creator_preset_idx: usize,
    pub creator_appearance: CreatorAppearanceDraft,
    pub creator_face_zoom: bool,
    pub creator_rand_seed: u64,
    pub creator_error: Option<String>,
    /// Character browser beside the Creator: open, group tab, search text and focus, first row.
    pub creator_browse_open: bool,
    pub creator_browse_group: Option<PedGroup>,
    pub creator_browse_query: String,
    pub creator_browse_focused: bool,
    pub creator_browse_scroll: usize,
    /// Rows the browser list showed last frame (for the mouse wheel).
    pub creator_browse_visible: usize,
    /// Outfit preset worn by a game character that has presets.
    pub creator_outfit_idx: u16,
    /// Looks a game character without presets wore in this visit, and the one it wears.
    pub creator_looks: Vec<u32>,
    pub creator_look_pos: usize,
    /// The server's `[characters]` rules: game characters allowed, and groups it locks.
    pub creator_game_characters: bool,
    pub creator_locked_groups: Vec<PedGroup>,
    pub toasts: Vec<(String, Instant)>,
    pub help_text: Option<(String, Instant)>,
    pub hitmarker: Option<(bool, Instant)>,
    pub status_banner: Option<String>,
    pub cursor_x: i32,
    pub cursor_y: i32,
    pub hit_rects: Vec<(HitRect, HitAction)>,
    pub last_row_click: Option<(usize, Instant)>,
    pub masterlist_url: String,
    fetch_slot: Arc<Mutex<DirectoryFetchSlot>>,
    last_fetch_revision: u64,
    last_render_fingerprint: Option<u64>,
    last_marker_camera: Option<CameraProjectionSnapshot>,
    render_count: u64,
    skipped_render_count: u64,
    caret_epoch: Instant,
}

impl StandaloneOverlayUi {
    pub fn new(masterlist_url: impl Into<String>) -> Self {
        Self {
            screen: OverlayScreen::StartupBrowser,
            browser_view: BrowserView::Home,
            direct_connect_open: false,
            tab: BrowserTab::All,
            hide_full: false,
            hide_empty: false,
            direct_connect: String::new(),
            direct_connect_focused: false,
            direct_connect_select_all: false,
            search_query: String::new(),
            search_focused: false,
            search_select_all: false,
            selected_row: None,
            scroll_offset: 0,
            favorites: HashSet::new(),
            servers: Vec::new(),
            server_pings: HashMap::new(),
            browser_store: ServerBrowserStore::new(),
            known_servers_path: None,
            loading_server_name: String::new(),
            loading_endpoint: String::new(),
            loading_stage: LoadingStage::Resolving,
            loading_started_at: None,
            loading_resource_synced: 0,
            loading_resource_total: 0,
            loading_download: None,
            loading_failures: Vec::new(),
            loading_stage_since: None,
            loading_theme: None,
            disconnect_card: None,
            chat_open: false,
            chat_input: String::new(),
            chat_select_all: false,
            chat_history: Vec::new(),
            console_open: false,
            console_input: String::new(),
            console_select_all: false,
            console_logs: vec![
                "AMERICASM CLIENT CONSOLE (F8) - TYPE 'HELP' FOR COMMANDS".to_owned(),
            ],
            console_history: Vec::new(),
            console_history_idx: None,
            console_scroll: 0,
            cached_status_summary: "STATUS: DISCONNECTED | PING: 0 MS | ID: 0 | VOICE: OFF"
                .to_owned(),
            resmon_hud_open: false,
            netgraph_open: false,
            devhud_open: false,
            cached_resmon_entries: Vec::new(),
            scoreboard_open: false,
            creator_open: false,
            creator_name: String::new(),
            creator_name_select_all: false,
            creator_preset_idx: 0,
            creator_appearance: CreatorAppearanceDraft {
                ped_model: DEFAULT_RP_PED_MODEL,
                ..CreatorAppearanceDraft::default()
            },
            creator_face_zoom: false,
            creator_rand_seed: 0x9E37_79B9_7F4A_7C15,
            creator_error: None,
            creator_browse_open: false,
            creator_browse_group: None,
            creator_browse_query: String::new(),
            creator_browse_focused: false,
            creator_browse_scroll: 0,
            creator_browse_visible: 12,
            creator_outfit_idx: 0,
            creator_looks: Vec::new(),
            creator_look_pos: 0,
            creator_game_characters: true,
            creator_locked_groups: Vec::new(),
            toasts: Vec::new(),
            help_text: None,
            hitmarker: None,
            status_banner: None,
            cursor_x: -1,
            cursor_y: -1,
            hit_rects: Vec::with_capacity(64),
            last_row_click: None,
            masterlist_url: masterlist_url.into(),
            fetch_slot: Arc::new(Mutex::new(DirectoryFetchSlot::default())),
            last_fetch_revision: 0,
            last_render_fingerprint: None,
            last_marker_camera: None,
            render_count: 0,
            skipped_render_count: 0,
            caret_epoch: Instant::now(),
        }
    }

    /// Loads persisted Favorites & Recent Servers from `<data-mp>\known_servers.json`
    /// (never touching Singleplayer `data\`).
    pub fn configure_known_servers_path(&mut self, path: &Path) {
        let Ok(safe_path) = crate::sp_isolation::guard_mp_write_path(path) else {
            return;
        };
        self.known_servers_path = Some(safe_path.clone());
        self.browser_store = ServerBrowserStore::load_or_empty(&safe_path);
        self.favorites = self.browser_store.favorite_endpoints();
    }

    /// Clears a stale TOFU Ed25519 key pin for `endpoint` on explicit user confirmation
    /// ("Trust New Key"), preserving favorites/recents metadata and SP isolation.
    fn clear_tofu_pin_for_endpoint(&mut self, endpoint: &str) {
        let Some(ref path) = self.known_servers_path else {
            return;
        };
        let Ok(safe_path) = crate::sp_isolation::guard_mp_write_path(path) else {
            return;
        };
        let norm = normalize_server_endpoint(endpoint);
        if let Ok(mut store) = americasm_proto::KnownServersStore::load(&safe_path) {
            let mut changed = store.clear_pin(endpoint);
            if !norm.is_empty() && store.clear_pin(&norm) {
                changed = true;
            }
            if changed {
                let _ = store.save(&safe_path);
            }
        }
    }

    /// Records a server connection in `<data-mp>\known_servers.json` recent history.
    pub fn record_recent_server(&mut self, endpoint: &str, name: &str, profile: ServerProfile) {
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
            .max(1);
        let norm = normalize_server_endpoint(endpoint);
        if norm.is_empty() {
            return;
        }
        self.browser_store
            .record_connect(&norm, name, profile, now_unix);
        self.favorites = self.browser_store.favorite_endpoints();
    }

    /// Returns `true` when mouse cursor should be shown and game input consumed.
    pub fn captures_input(&self) -> bool {
        matches!(
            self.screen,
            OverlayScreen::StartupBrowser | OverlayScreen::Loading
        ) || self.chat_open
            || self.console_open
            || self.creator_open
    }

    pub fn open_character_creator(&mut self, default_name: &str) {
        self.creator_open = true;
        self.creator_error = None;
        if self.creator_name.trim().is_empty() {
            let trimmed = default_name.trim();
            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("Player") {
                self.creator_name = trimmed.chars().take(28).collect();
            }
        }
    }

    /// Applies a uniform, plain starter outfit when all clothing slots are still at bare default `0`
    /// (Plain White Tee + Plain Black Joggers + Plain Low-Top Sneakers, zero random accessories)
    /// so every player begins from the exact same clean canvas.
    pub fn apply_default_starter_outfit(&mut self) {
        if self.creator_appearance.top_drawable == 0
            && self.creator_appearance.pants_drawable == 0
            && self.creator_appearance.shoes_drawable == 0
        {
            self.creator_appearance.top_drawable = 2; // White T-Shirt (both Male & Female)
            self.creator_appearance.pants_drawable = 3; // Plain Black Joggers / Cargos
            self.creator_appearance.shoes_drawable = 5; // Plain Low-Top Sneakers
            self.creator_appearance.accessories_drawable = 0;
            self.sync_creator_wardrobe_hashes();
        }
    }

    pub fn close_character_creator(&mut self) {
        self.creator_open = false;
        self.creator_error = None;
    }

    pub fn set_creator_error(&mut self, msg: String) {
        self.creator_error = Some(msg);
    }

    pub fn push_toast(&mut self, text: String) {
        if text.trim().is_empty() {
            return;
        }
        if self.toasts.len() >= 5 {
            self.toasts.remove(0);
        }
        self.toasts.push((text, Instant::now()));
    }

    pub fn set_help_text(&mut self, text: String) {
        if text.trim().is_empty() {
            self.help_text = None;
        } else {
            self.help_text = Some((text, Instant::now()));
        }
    }

    /// Triggers a crisp Flat Industrial hitmarker flash (`180 ms`; crimson when `lethal`).
    pub fn trigger_hitmarker(&mut self, lethal: bool) {
        self.hitmarker = Some((lethal, Instant::now()));
    }

    /// Toggles the drop-down `F8` client console overlay.
    pub fn toggle_console(&mut self) {
        self.console_open = !self.console_open;
        self.console_select_all = false;
        self.console_history_idx = None;
        if self.console_open {
            self.console_scroll = 0;
        }
    }

    /// Appends a line to the `F8` console log buffer (bounded to `MAX_CONSOLE_LOGS`).
    pub fn push_console_log(&mut self, line: impl Into<String>) {
        let text = line.into();
        if text.is_empty() {
            return;
        }
        if self.console_logs.len() >= MAX_CONSOLE_LOGS {
            self.console_logs.remove(0);
        }
        self.console_logs.push(text);
    }

    /// Recalls the previous command in `F8` console history (`Up` arrow).
    pub fn console_history_up(&mut self) {
        if self.console_history.is_empty() {
            return;
        }
        let next = match self.console_history_idx {
            None => self.console_history.len() - 1,
            Some(i) => i.saturating_sub(1),
        };
        self.console_history_idx = Some(next);
        self.console_input = self.console_history[next].clone();
        self.console_select_all = false;
    }

    /// Advances forward in `F8` console history (`Down` arrow).
    pub fn console_history_down(&mut self) {
        let Some(cur) = self.console_history_idx else {
            return;
        };
        if cur + 1 >= self.console_history.len() {
            self.console_history_idx = None;
            self.console_input.clear();
        } else {
            let next = cur + 1;
            self.console_history_idx = Some(next);
            self.console_input = self.console_history[next].clone();
        }
        self.console_select_all = false;
    }

    /// Executes a command entered into the `F8` client console.
    pub fn execute_console_command(&mut self, raw: &str) -> Option<OverlayCommand> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if self.console_history.last().map(String::as_str) != Some(trimmed) {
            if self.console_history.len() >= MAX_CONSOLE_HISTORY {
                self.console_history.remove(0);
            }
            self.console_history.push(trimmed.to_owned());
        }
        self.console_history_idx = None;
        self.console_scroll = 0;
        self.push_console_log(format!("> {trimmed}"));
        crate::diag_log::log("console_cmd", trimmed);

        let (verb, rest) = match trimmed.split_once(char::is_whitespace) {
            Some((v, r)) => (v, r.trim()),
            None => (trimmed, ""),
        };
        match verb.to_ascii_lowercase().as_str() {
            "connect" | "join" => {
                let sanitized = match sanitize_connect_address(rest) {
                    Ok(addr) => addr,
                    Err(err) => {
                        self.push_console_log(format!("CONNECT ERROR: {err}"));
                        return None;
                    }
                };
                let endpoint = normalize_server_endpoint(&sanitized);
                self.push_console_log(format!("CONNECTING TO {endpoint}..."));
                self.console_open = false;
                self.record_recent_server(&endpoint, &endpoint, ServerProfile::default());
                self.begin_loading(&endpoint, &endpoint);
                Some(OverlayCommand::Connect {
                    server_name: endpoint.clone(),
                    endpoint,
                })
            }
            "disconnect" => {
                self.push_console_log("DISCONNECTING FROM SERVER...");
                self.return_to_browser(Some("Disconnected via console.".to_owned()));
                Some(OverlayCommand::Disconnect)
            }
            "quit" | "exit" => {
                self.push_console_log("SHUTTING DOWN CLIENT...");
                Some(OverlayCommand::Quit)
            }
            "status" => {
                let line = self.cached_status_summary.clone();
                self.push_console_log(line);
                None
            }
            "netgraph" => {
                match rest.to_ascii_lowercase().as_str() {
                    "on" | "1" | "show" => self.netgraph_open = true,
                    "off" | "0" | "hide" => self.netgraph_open = false,
                    _ => self.netgraph_open = !self.netgraph_open,
                }
                let state_str = if self.netgraph_open { "ON" } else { "OFF" };
                self.push_console_log(format!("NETGRAPH TELEMETRY: {state_str}"));
                None
            }
            "devhud" => {
                match rest.to_ascii_lowercase().as_str() {
                    "on" | "1" | "show" => self.devhud_open = true,
                    "off" | "0" | "hide" => self.devhud_open = false,
                    _ => self.devhud_open = !self.devhud_open,
                }
                let state_str = if self.devhud_open { "ON" } else { "OFF" };
                self.push_console_log(format!("DEVHUD OVERLAY: {state_str}"));
                None
            }
            "netdump" => {
                let mode = match rest.to_ascii_lowercase().as_str() {
                    "start" | "on" | "1" => Some(true),
                    "stop" | "off" | "0" => Some(false),
                    "" => None,
                    _ => {
                        self.push_console_log("USAGE: NETDUMP [START|STOP]");
                        return None;
                    }
                };
                Some(OverlayCommand::NetdumpControl(mode))
            }
            "binds" => Some(OverlayCommand::ListKeybinds),
            "photo" | "photomode" => Some(OverlayCommand::PhotoMode),
            "capture" | "netcapture" => Some(OverlayCommand::NetCapture),
            "hudhide" => {
                match crate::hud_parts::parse_mask(rest) {
                    Some(mask) => {
                        crate::hud_parts::set_mask(mask);
                        self.push_console_log(format!("HUDHIDE: MASK {mask:#018x}"));
                    }
                    None => self.push_console_log("USAGE: HUDHIDE <WHEEL|OFF|ID,ID,...>"),
                }
                None
            }
            "hudshow" => {
                match crate::hud_parts::parse_force_show(rest) {
                    Some(id) => {
                        crate::hud_parts::set_force_show(id);
                        let what = id.map_or_else(|| "OFF".to_owned(), |i| format!("PART {i}"));
                        self.push_console_log(format!("HUDSHOW: {what}"));
                    }
                    None => self.push_console_log("USAGE: HUDSHOW <PART ID|OFF>"),
                }
                None
            }
            "gadget" => match parse_gadget_arg(rest) {
                Some(item) => Some(OverlayCommand::Gadget(item)),
                None => {
                    self.push_console_log("USAGE: GADGET <ROD|BINOCULARS|FLASHLIGHT|OFF>");
                    None
                }
            },
            "streamproof" => Some(OverlayCommand::StreamProof(
                (!rest.trim().is_empty()).then(|| rest.trim().to_owned()),
            )),
            "bind" => {
                let mut parts = rest.split_whitespace();
                let (Some(action), Some(key)) = (parts.next(), parts.next()) else {
                    self.push_console_log("USAGE: BIND <ACTION> <KEY>");
                    return None;
                };
                Some(OverlayCommand::BindKey {
                    action: action.to_owned(),
                    key: key.to_owned(),
                })
            }
            "voice_vol" => {
                let mut parts = rest.split_whitespace();
                let (Some(pid_str), Some(vol_str)) = (parts.next(), parts.next()) else {
                    self.push_console_log("USAGE: VOICE_VOL <PID> <0.0..2.0>");
                    return None;
                };
                let Ok(player_id) = pid_str.parse::<u16>() else {
                    self.push_console_log("VOICE_VOL ERROR: INVALID PLAYER ID");
                    return None;
                };
                let Ok(vol) = vol_str.parse::<f32>() else {
                    self.push_console_log("VOICE_VOL ERROR: INVALID VOLUME (0.0..2.0)");
                    return None;
                };
                if !vol.is_finite() || !(0.0..=2.0).contains(&vol) {
                    self.push_console_log("VOICE_VOL ERROR: VOLUME MUST BE IN 0.0..2.0");
                    return None;
                }
                let volume_x100 = (vol * 100.0).round() as u16;
                Some(OverlayCommand::VoiceSetVolume {
                    player_id,
                    volume_x100,
                })
            }
            "voice_mute" => {
                let Ok(player_id) = rest.parse::<u16>() else {
                    self.push_console_log("USAGE: VOICE_MUTE <PID>");
                    return None;
                };
                Some(OverlayCommand::VoiceToggleMute { player_id })
            }
            "voice_vad" => {
                let mode = match rest.to_ascii_lowercase().as_str() {
                    "on" | "1" | "true" => Some(true),
                    "off" | "0" | "false" => Some(false),
                    "" => None,
                    _ => {
                        self.push_console_log("USAGE: VOICE_VAD [ON|OFF]");
                        return None;
                    }
                };
                Some(OverlayCommand::VoiceSetVad(mode))
            }
            "voice_test" => Some(OverlayCommand::VoiceTest),
            "diag" | "diagnostics" => {
                self.push_console_log("EXPORTING REDACTED DIAGNOSTICS REPORT...");
                Some(OverlayCommand::ExportDiagnostics)
            }
            "resmon" => {
                match rest.to_ascii_lowercase().as_str() {
                    "on" | "1" | "show" => self.resmon_hud_open = true,
                    "off" | "0" | "hide" => self.resmon_hud_open = false,
                    _ => self.resmon_hud_open = !self.resmon_hud_open,
                }
                let state_str = if self.resmon_hud_open { "ON" } else { "OFF" };
                let total_us: u64 = self.cached_resmon_entries.iter().map(|e| e.avg_us).sum();
                let total_kb: u32 = self.cached_resmon_entries.iter().map(|e| e.memory_kb).sum();
                let total_handles: u32 = self.cached_resmon_entries.iter().map(|e| e.handles).sum();
                self.push_console_log(format!(
                    "RESMON HUD: {state_str} | CLIENT VMs: {} | CPU: {total_us} / 480 US | RAM: {total_kb} KIB | HANDLES: {total_handles}",
                    self.cached_resmon_entries.len()
                ));
                let snapshot = self.cached_resmon_entries.clone();
                for entry in snapshot.iter().take(12) {
                    self.push_console_log(format!(
                        "  {:<26} avg={:>4}us peak={:>4}us mem={:>5}KiB handles={}",
                        entry.name, entry.avg_us, entry.peak_us, entry.memory_kb, entry.handles
                    ));
                }
                None
            }
            "clear" => {
                self.console_logs.clear();
                self.console_scroll = 0;
                None
            }
            // Debug only: crashes on purpose to check the crash reports (needs AMERICASM_CRASH_TEST=1).
            "crashtest" => {
                if let Err(msg) = crate::crash::run_crash_test(rest) {
                    self.push_console_log(msg);
                }
                None
            }
            "say" => {
                if rest.is_empty() {
                    self.push_console_log("USAGE: SAY <MESSAGE>");
                    None
                } else {
                    self.push_console_log(format!("CHAT: {rest}"));
                    Some(OverlayCommand::SendChat(rest.to_owned()))
                }
            }
            "help" => {
                self.push_console_log(
                    "COMMANDS: CONNECT <HOST> | DISCONNECT | STATUS | NETGRAPH | DEVHUD | NETDUMP [START|STOP] | RESMON | DIAG | BINDS | BIND <ACT> <KEY> | PHOTO | CAPTURE | GADGET <ROD|BINOCULARS|FLASHLIGHT|OFF> | VOICE_VOL <PID> <0..2> | VOICE_MUTE <PID> | VOICE_VAD [ON|OFF] | VOICE_TEST | SAY <MSG> | CLEAR | QUIT",
                );
                self.push_console_log(
                    "ANY OTHER LINE GOES TO RESOURCES AND THE SERVER AS /<LINE> (HELD WHILE JOINING)",
                );
                None
            }
            _ => {
                // Not a client console command: pass it on as a slash command. The runtime tries
                // client resource commands first, then the server (held while a join is in progress).
                let line = if trimmed.starts_with('/') {
                    trimmed.to_owned()
                } else {
                    format!("/{trimmed}")
                };
                self.push_console_log(format!("-> {line}"));
                Some(OverlayCommand::SendChat(line))
            }
        }
    }

    /// Starts an asynchronous non-blocking fetch from `masterlist_url` (`/v1/servers`) + LAN UDP.
    pub fn trigger_directory_refresh(&mut self) {
        let Ok(mut slot) = self.fetch_slot.lock() else {
            return;
        };
        if slot.fetching {
            return;
        }
        slot.fetching = true;
        drop(slot);

        let url = self.masterlist_url.clone();
        let cache_path = self
            .known_servers_path
            .as_ref()
            .map(|p| p.with_file_name("masterlist_cache.txt"));
        let slot_arc = Arc::clone(&self.fetch_slot);
        let _ = std::thread::Builder::new()
            .name("americasm-browser-fetch".to_owned())
            .spawn(move || {
                let mut combined = Vec::new();
                let mut pings_ms: HashMap<String, u32> = HashMap::new();
                let mut err_msg = None;
                let mut masterlist_count = 0usize;
                let mut stale = false;
                let fetched = match &cache_path {
                    Some(p) => fetch_masterlist_servers_cached(&url, Duration::from_secs(3), p)
                        .map(|r| {
                            stale = r.stale;
                            r.servers
                        }),
                    None => fetch_masterlist_servers(&url, Duration::from_secs(3)),
                };
                match fetched {
                    Ok(list) => {
                        masterlist_count = list.len();
                        combined.extend(list);
                    }
                    Err(e) => err_msg = Some(e.to_string()),
                }
                let mut lan_count = 0usize;
                let mut lan = LanScanner::new();
                let bcast = std::net::SocketAddr::from((
                    [255, 255, 255, 255],
                    americasm_proto::DEFAULT_PORT,
                ));
                if lan.start_scan(bcast).is_ok() {
                    let deadline = Instant::now() + Duration::from_millis(350);
                    while Instant::now() < deadline {
                        let _ = lan.poll();
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    for entry in lan.entries() {
                        let ep = entry.addr.to_string();
                        pings_ms.insert(
                            normalize_server_endpoint(&ep).to_ascii_lowercase(),
                            entry.rtt_ms,
                        );
                        if !combined
                            .iter()
                            .any(|s| s.endpoint.eq_ignore_ascii_case(&ep))
                        {
                            lan_count += 1;
                            combined.push(ServerListing {
                                server_id: format!("lan:{ep}"),
                                name: format!("[LAN] {}", entry.name),
                                endpoint: ep,
                                profile: entry.profile,
                                players: entry.players,
                                max_players: entry.max_players,
                                tags: vec!["lan".to_owned()],
                                last_seen_unix: 0,
                            });
                        }
                    }
                }
                // Probe UDP ping for up to 16 non-LAN servers with a short 220 ms timeout each.
                for srv in combined.iter().take(16) {
                    let key = normalize_server_endpoint(&srv.endpoint).to_ascii_lowercase();
                    if pings_ms.contains_key(&key) {
                        continue;
                    }
                    if let Ok(res) = ping_server_udp(&srv.endpoint, Duration::from_millis(220)) {
                        pings_ms.insert(key, res.rtt_ms);
                    }
                }
                match &err_msg {
                    Some(err) => crate::diag_log::log(
                        "masterlist",
                        &format!("url={url} status=err lan={lan_count} err={err}"),
                    ),
                    None => crate::diag_log::log(
                        "masterlist",
                        &format!("url={url} status=ok servers={masterlist_count} lan={lan_count}"),
                    ),
                }
                if let Ok(mut slot) = slot_arc.lock() {
                    slot.listings = combined;
                    slot.pings_ms = pings_ms;
                    slot.last_error = err_msg;
                    slot.stale = stale;
                    slot.fetching = false;
                    slot.revision = slot.revision.wrapping_add(1);
                }
            });
    }

    /// Pulls any completed asynchronous directory fetch into `self.servers`.
    pub fn poll_directory_results(&mut self) {
        let Ok(slot) = self.fetch_slot.lock() else {
            return;
        };
        if slot.revision != self.last_fetch_revision {
            self.last_fetch_revision = slot.revision;
            self.servers = slot.listings.clone();
            self.server_pings = slot.pings_ms.clone();
            if self.servers.is_empty() {
                self.status_banner = slot
                    .last_error
                    .as_ref()
                    .map(|_| "Server directory offline — use Direct Connect or LAN".to_owned());
            } else if slot.stale {
                self.status_banner = Some("Offline \u{2013} cached list".to_owned());
            } else {
                self.status_banner = None;
            }
        }
    }

    /// Forgets what belongs to the session that is ending: chat lines, a half-typed chat line,
    /// and the chat, scoreboard and Creator panels.
    pub fn clear_session_panels(&mut self) {
        self.chat_history.clear();
        self.chat_input.clear();
        self.chat_open = false;
        self.scoreboard_open = false;
        self.creator_open = false;
    }

    pub fn push_chat_line(&mut self, line: impl Into<String>) {
        let text = line.into();
        if text.is_empty() {
            return;
        }
        if self.chat_history.len() >= MAX_CHAT_HISTORY {
            self.chat_history.remove(0);
        }
        self.chat_history.push(text);
    }

    pub fn visible_servers(&self) -> Vec<ServerListing> {
        if self.tab == BrowserTab::Recent {
            let mut recent_out = Vec::new();
            for saved in self.browser_store.recent_history(32) {
                let norm_ep = normalize_server_endpoint(&saved.endpoint).to_ascii_lowercase();
                if let Some(live) = self
                    .servers
                    .iter()
                    .find(|s| normalize_server_endpoint(&s.endpoint).eq_ignore_ascii_case(&norm_ep))
                {
                    recent_out.push(live.clone());
                } else {
                    recent_out.push(ServerListing {
                        server_id: format!("recent:{norm_ep}"),
                        name: if saved.name.trim().is_empty() {
                            saved.endpoint.clone()
                        } else {
                            saved.name.clone()
                        },
                        endpoint: saved.endpoint.clone(),
                        profile: saved.profile,
                        players: 0,
                        max_players: saved.profile.default_max_players(),
                        tags: vec!["recent".to_owned()],
                        last_seen_unix: saved.last_connected_unix,
                    });
                }
            }
            if self.hide_full {
                recent_out.retain(|s| s.players < s.max_players);
            }
            if self.hide_empty {
                recent_out.retain(|s| s.players > 0);
            }
            return recent_out;
        }

        let mut merged = self.servers.clone();
        if self.tab == BrowserTab::Favorites {
            for saved in self.browser_store.favorites() {
                let norm_ep = normalize_server_endpoint(&saved.endpoint).to_ascii_lowercase();
                if !merged
                    .iter()
                    .any(|s| normalize_server_endpoint(&s.endpoint).eq_ignore_ascii_case(&norm_ep))
                {
                    merged.push(ServerListing {
                        server_id: format!("fav:{norm_ep}"),
                        name: if saved.name.trim().is_empty() {
                            saved.endpoint.clone()
                        } else {
                            saved.name.clone()
                        },
                        endpoint: saved.endpoint.clone(),
                        profile: saved.profile,
                        players: 0,
                        max_players: saved.profile.default_max_players(),
                        tags: vec!["favorite".to_owned()],
                        last_seen_unix: saved.last_connected_unix,
                    });
                }
            }
        }
        let mut fav_keys = self.favorites.clone();
        for f in &self.favorites {
            fav_keys.insert(normalize_server_endpoint(f).to_ascii_lowercase());
        }
        let filter = ServerFilter {
            query: self.search_query.clone(),
            profile: None,
            favorites_only: self.tab == BrowserTab::Favorites,
            hide_full: self.hide_full,
            hide_empty: self.hide_empty,
        };
        let mut list = filter_listings(&merged, &filter, &fav_keys);
        match self.tab {
            BrowserTab::Public => list.retain(|s| !s.is_whitelisted()),
            BrowserTab::Whitelisted => list.retain(ServerListing::is_whitelisted),
            BrowserTab::All | BrowserTab::Favorites | BrowserTab::Recent => {}
        }
        list
    }

    pub fn begin_loading(&mut self, endpoint: &str, name: &str) {
        let norm = normalize_server_endpoint(endpoint);
        let same_loading = self.screen == OverlayScreen::Loading && self.loading_endpoint == norm;
        self.screen = OverlayScreen::Loading;
        self.loading_endpoint = norm;
        if !same_loading || self.loading_server_name == self.loading_endpoint {
            self.loading_server_name = if name.trim().is_empty() {
                self.loading_endpoint.clone()
            } else {
                name.trim().to_owned()
            };
        }
        if !same_loading {
            // A new join is a new session: the last server's chat, an open chat line, the
            // scoreboard and the Creator modal never carry over (the new server reopens the
            // Creator itself when this player has no character there).
            self.clear_session_panels();
            self.loading_stage = LoadingStage::Resolving;
            self.loading_started_at = Some(Instant::now());
            self.loading_stage_since = self.loading_started_at;
            self.loading_resource_synced = 0;
            self.loading_resource_total = 0;
            self.loading_download = None;
            self.loading_failures.clear();
            self.loading_theme = None;
        }
        self.disconnect_card = None;
        self.direct_connect_open = false;
        self.direct_connect_focused = false;
        self.search_focused = false;
        self.chat_open = false;
    }

    pub fn set_loading_stage(&mut self, stage: LoadingStage) {
        if self.screen == OverlayScreen::Loading {
            if self.loading_stage != stage {
                self.loading_stage_since = Some(Instant::now());
            }
            self.loading_stage = stage;
            if stage != LoadingStage::SyncingResources {
                self.loading_download = None;
                self.loading_failures.clear();
            }
        }
    }

    pub fn set_loading_resource_progress(&mut self, synced: usize, total: usize) {
        self.loading_resource_synced = synced;
        self.loading_resource_total = total;
        // Resource counts arrive every tick: they move the screen on to the resources step, never
        // back from a later one.
        if self.screen == OverlayScreen::Loading
            && total > 0
            && self.loading_stage.step_index() < LoadingStage::SyncingResources.step_index()
        {
            self.set_loading_stage(LoadingStage::SyncingResources);
        }
    }

    /// The running resource download (`None` when none runs).
    pub fn set_loading_download(&mut self, download: Option<crate::join_gate::LoadingDownload>) {
        self.loading_download = download;
    }

    /// Resources that did not load; a non-empty list shows Retry / Join anyway.
    pub fn set_loading_failures(&mut self, failures: Vec<(String, String)>) {
        self.loading_failures = failures;
    }

    /// Seconds the current step has lasted.
    fn loading_stage_secs(&self) -> u64 {
        self.loading_stage_since
            .or(self.loading_started_at)
            .map_or(0, |t| t.elapsed().as_secs())
    }

    /// How full the loading bar is: by bytes while downloading, by time while the world loads.
    pub fn loading_progress_pct(&self) -> u8 {
        match self.loading_stage {
            LoadingStage::SyncingResources => {
                let frac = match &self.loading_download {
                    Some(d) if d.bytes_total > 0 => {
                        Some((d.bytes_done.min(d.bytes_total) * 54 / d.bytes_total) as u8)
                    }
                    Some(d) if d.files_total > 0 => {
                        Some((d.files_done.min(d.files_total) * 54 / d.files_total) as u8)
                    }
                    _ => None,
                };
                match frac {
                    Some(f) => (26 + f).min(80),
                    None => self.loading_stage.progress_pct_with_resources(
                        self.loading_resource_synced,
                        self.loading_resource_total,
                    ),
                }
            }
            LoadingStage::LoadingWorld => 82 + (self.loading_stage_secs().min(60) * 12 / 60) as u8,
            st => st.progress_pct(),
        }
    }

    pub fn set_loading_theme(&mut self, theme: Option<LoadingScreenTheme>) {
        self.loading_theme = theme;
    }

    pub fn enter_world(&mut self) {
        let was_in_world = self.screen == OverlayScreen::InWorld;
        self.screen = OverlayScreen::InWorld;
        self.loading_started_at = None;
        self.loading_theme = None;
        self.disconnect_card = None;
        self.direct_connect_open = false;
        self.direct_connect_focused = false;
        self.search_focused = false;
        if !was_in_world {
            self.chat_open = false;
        }
    }

    pub fn return_to_browser(&mut self, reason: Option<String>) {
        self.screen = OverlayScreen::StartupBrowser;
        self.loading_started_at = None;
        self.loading_theme = None;
        self.disconnect_card = None;
        self.clear_session_panels();
        self.status_banner = reason;
    }

    /// Shows the Flat Industrial Reconnect / Back to Browser recovery card on unexpected disconnect.
    pub fn show_disconnect_card(&mut self, endpoint: String, server_name: String, reason: String) {
        self.screen = OverlayScreen::StartupBrowser;
        self.loading_started_at = None;
        self.chat_open = false;
        self.scoreboard_open = false;
        self.creator_open = false;
        self.status_banner = Some(reason.clone());
        let ep = if endpoint.trim().is_empty() {
            self.loading_endpoint.clone()
        } else {
            normalize_server_endpoint(&endpoint)
        };
        let name = if server_name.trim().is_empty() {
            if self.loading_server_name.is_empty() {
                ep.clone()
            } else {
                self.loading_server_name.clone()
            }
        } else {
            server_name
        };
        if !ep.is_empty() {
            self.disconnect_card = Some(DisconnectCard {
                endpoint: ep,
                server_name: name,
                reason,
            });
        }
    }

    /// Handles mouse move for crisp hover highlighting.
    pub fn on_mouse_move(&mut self, x: i32, y: i32) {
        self.cursor_x = x;
        self.cursor_y = y;
    }

    /// Handles mouse wheel scrolling inside the `F8` console or Startup Server Browser.
    pub fn on_mouse_wheel(&mut self, delta: i32) {
        if !self.console_open
            && self.screen == OverlayScreen::InWorld
            && self.creator_open
            && self.creator_browse_open
        {
            let len = self.creator_model_list().len();
            let max_scroll = len.saturating_sub(self.creator_browse_visible.max(1));
            if delta < 0 {
                self.creator_browse_scroll = (self.creator_browse_scroll + 3).min(max_scroll);
            } else if delta > 0 {
                self.creator_browse_scroll = self.creator_browse_scroll.saturating_sub(3);
            }
            return;
        }
        if self.console_open {
            let max_scroll = self.console_logs.len().saturating_sub(1);
            if delta > 0 {
                self.console_scroll = (self.console_scroll + 2).min(max_scroll);
            } else if delta < 0 {
                self.console_scroll = self.console_scroll.saturating_sub(2);
            }
            return;
        }
        if self.screen != OverlayScreen::StartupBrowser {
            return;
        }
        let max_scroll = self.visible_servers().len().saturating_sub(1);
        if delta < 0 {
            self.scroll_offset = (self.scroll_offset + 1).min(max_scroll);
        } else if delta > 0 {
            self.scroll_offset = self.scroll_offset.saturating_sub(1);
        }
    }

    /// Handles left mouse click at `(x, y)` against recorded [`HitRect`]s, returning any
    /// resulting [`OverlayCommand`] (including double-click connect on a server row).
    pub fn on_left_click(&mut self, x: i32, y: i32, now: Instant) -> Option<OverlayCommand> {
        self.cursor_x = x;
        self.cursor_y = y;
        let hit = self
            .hit_rects
            .iter()
            .rev()
            .find_map(|&(rect, action)| rect.contains(x, y).then_some(action));

        if !matches!(
            hit,
            Some(HitAction::FocusDirectConnect | HitAction::ToggleDirectConnect)
        ) {
            self.direct_connect_focused = false;
            self.direct_connect_select_all = false;
        }
        if !matches!(hit, Some(HitAction::CreatorBrowseFocusSearch)) {
            self.creator_browse_focused = false;
        }
        if !matches!(hit, Some(HitAction::FocusSearch)) {
            self.search_focused = false;
            self.search_select_all = false;
        }

        match hit? {
            HitAction::SelectHome => {
                self.browser_view = BrowserView::Home;
                self.selected_row = None;
                self.scroll_offset = 0;
                None
            }
            HitAction::SelectTab(tab) => {
                self.tab = tab;
                self.browser_view = BrowserView::ServerList;
                self.scroll_offset = 0;
                self.selected_row = None;
                None
            }
            HitAction::ToggleDirectConnect => {
                self.direct_connect_open = !self.direct_connect_open;
                self.direct_connect_focused = self.direct_connect_open;
                self.direct_connect_select_all = false;
                None
            }
            HitAction::ToggleHideFull => {
                self.hide_full = !self.hide_full;
                self.scroll_offset = 0;
                None
            }
            HitAction::ToggleHideEmpty => {
                self.hide_empty = !self.hide_empty;
                self.scroll_offset = 0;
                None
            }
            HitAction::FocusDirectConnect => {
                let has_recent = !self.browser_store.recent_history(1).is_empty();
                if self.browser_view == BrowserView::ServerList || has_recent {
                    self.direct_connect_open = true;
                }
                self.direct_connect_focused = true;
                self.direct_connect_select_all = false;
                None
            }
            HitAction::FocusSearch => {
                self.browser_view = BrowserView::ServerList;
                self.search_focused = true;
                self.search_select_all = false;
                None
            }
            HitAction::ClickRefresh => Some(OverlayCommand::RefreshDirectory),
            HitAction::ClickQuit => Some(OverlayCommand::Quit),
            HitAction::ClickCancelLoading => {
                self.return_to_browser(Some("Connection cancelled.".to_owned()));
                Some(OverlayCommand::CancelConnect)
            }
            HitAction::ClickRetryResources => {
                self.loading_failures.clear();
                self.loading_download = None;
                Some(OverlayCommand::RetryResources)
            }
            HitAction::ClickJoinAnyway => {
                self.loading_failures.clear();
                Some(OverlayCommand::JoinWithoutResources)
            }
            HitAction::ClickReconnectLast => {
                let card = self.disconnect_card.take()?;
                let lower = card.reason.to_ascii_lowercase();
                let is_key_mismatch = lower.contains("key mismatch")
                    || lower.contains("key changed")
                    || lower.contains("mitm");
                if is_key_mismatch {
                    self.clear_tofu_pin_for_endpoint(&card.endpoint);
                }
                self.record_recent_server(
                    &card.endpoint,
                    &card.server_name,
                    ServerProfile::default(),
                );
                self.begin_loading(&card.endpoint, &card.server_name);
                Some(OverlayCommand::Connect {
                    endpoint: card.endpoint,
                    server_name: card.server_name,
                })
            }
            HitAction::ClickDismissDisconnectCard => {
                self.disconnect_card = None;
                None
            }
            HitAction::ClickExportDiagnostics => {
                self.push_console_log("EXPORTING REDACTED DIAGNOSTICS REPORT...");
                Some(OverlayCommand::ExportDiagnostics)
            }
            HitAction::ToggleFavoriteRow(row_idx) => {
                let visible = self.visible_servers();
                if let Some(srv) = visible.get(row_idx) {
                    let norm = normalize_server_endpoint(&srv.endpoint);
                    let key = norm.to_ascii_lowercase();
                    let now_fav = self
                        .browser_store
                        .toggle_favorite(&norm, &srv.name, srv.profile);
                    if now_fav {
                        self.favorites.insert(key);
                        self.favorites.insert(srv.endpoint.to_ascii_lowercase());
                    } else {
                        self.favorites.remove(&key);
                        self.favorites.remove(&srv.endpoint.to_ascii_lowercase());
                    }
                }
                None
            }
            HitAction::SelectServerRow(row_idx) => {
                let visible = self.visible_servers();
                let srv = visible.get(row_idx)?;
                let is_double = self.last_row_click.is_some_and(|(prev_idx, prev_t)| {
                    prev_idx == row_idx
                        && now.saturating_duration_since(prev_t) <= Duration::from_millis(450)
                });
                self.selected_row = Some(row_idx);
                self.last_row_click = Some((row_idx, now));
                if is_double {
                    let endpoint = normalize_server_endpoint(&srv.endpoint);
                    let name = srv.name.clone();
                    let profile = srv.profile;
                    self.record_recent_server(&endpoint, &name, profile);
                    self.begin_loading(&endpoint, &name);
                    return Some(OverlayCommand::Connect {
                        endpoint,
                        server_name: name,
                    });
                }
                None
            }
            HitAction::ConnectServerRow(row_idx) => {
                let visible = self.visible_servers();
                let srv = visible.get(row_idx)?;
                let endpoint = normalize_server_endpoint(&srv.endpoint);
                let name = srv.name.clone();
                let profile = srv.profile;
                self.record_recent_server(&endpoint, &name, profile);
                self.begin_loading(&endpoint, &name);
                Some(OverlayCommand::Connect {
                    endpoint,
                    server_name: name,
                })
            }
            HitAction::ConnectLastRecent => {
                let saved = self.browser_store.recent_history(1).into_iter().next()?;
                let endpoint = normalize_server_endpoint(&saved.endpoint);
                let name = if saved.name.trim().is_empty() {
                    endpoint.clone()
                } else {
                    saved.name.clone()
                };
                self.record_recent_server(&endpoint, &name, saved.profile);
                self.begin_loading(&endpoint, &name);
                Some(OverlayCommand::Connect {
                    endpoint,
                    server_name: name,
                })
            }
            HitAction::ToggleFavoriteLastRecent => {
                if let Some(saved) = self.browser_store.recent_history(1).into_iter().next() {
                    let norm = normalize_server_endpoint(&saved.endpoint);
                    let key = norm.to_ascii_lowercase();
                    let now_fav =
                        self.browser_store
                            .toggle_favorite(&norm, &saved.name, saved.profile);
                    if now_fav {
                        self.favorites.insert(key);
                        self.favorites.insert(saved.endpoint.to_ascii_lowercase());
                    } else {
                        self.favorites.remove(&key);
                        self.favorites.remove(&saved.endpoint.to_ascii_lowercase());
                    }
                }
                None
            }
            HitAction::ClickConnectButton => self.submit_connect(),
            HitAction::CreatorPrevModel => self.step_creator_model(-1),
            HitAction::CreatorNextModel => self.step_creator_model(1),
            HitAction::CreatorBrowseToggle => {
                self.creator_browse_open = !self.creator_browse_open;
                self.creator_browse_focused = self.creator_browse_open;
                if self.creator_browse_open {
                    self.scroll_browser_to_current();
                }
                None
            }
            HitAction::CreatorBrowseGroup(group) => {
                self.creator_browse_group = group;
                self.creator_browse_scroll = 0;
                self.scroll_browser_to_current();
                None
            }
            HitAction::CreatorBrowsePick(pos) => PED_MODELS
                .get(usize::from(pos))
                .and_then(|m| self.set_creator_model(m.key)),
            HitAction::CreatorBrowseFocusSearch => {
                self.creator_browse_focused = true;
                None
            }
            HitAction::CreatorAdjust(CreatorField::Outfit, delta) => {
                self.step_creator_outfit(delta)
            }
            HitAction::CreatorAdjust(field, delta) => {
                self.step_creator_field(field, delta);
                Some(OverlayCommand::PreviewCharacterAppearance(
                    self.creator_appearance,
                ))
            }
            HitAction::CreatorRotate(dir) => Some(OverlayCommand::CreatorCameraControl {
                rotate_delta_deg: i16::from(dir) * 25,
                face_zoom: self.creator_face_zoom,
            }),
            HitAction::CreatorToggleZoom => {
                self.creator_face_zoom = !self.creator_face_zoom;
                Some(OverlayCommand::CreatorCameraControl {
                    rotate_delta_deg: 0,
                    face_zoom: self.creator_face_zoom,
                })
            }
            HitAction::CreatorRandomize => {
                use crate::metaped_wardrobe::{
                    WardrobeSlot, count_for_slot_and_gender, model_gender,
                };
                self.creator_rand_seed = self
                    .creator_rand_seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                let s = self.creator_rand_seed;
                // A game character: Randomize picks another character from the browser's list.
                if !is_creator_body(self.creator_appearance.ped_model) {
                    let list = self.creator_model_list();
                    if list.is_empty() {
                        return None;
                    }
                    let key = list[((s >> 20) as usize) % list.len()].key;
                    return self.set_creator_model(key);
                }
                self.creator_preset_idx = ((s >> 32) as usize) % RP_PED_PRESETS.len();
                let model = RP_PED_PRESETS[self.creator_preset_idx].1;
                let gender = model_gender(model);
                let pick = |shift: u32, slot: WardrobeSlot| -> u16 {
                    let count = count_for_slot_and_gender(slot, gender);
                    if count == 0 {
                        0
                    } else {
                        (((s >> shift) as usize) % count + 1) as u16
                    }
                };
                self.creator_appearance = CreatorAppearanceDraft {
                    ped_model: model,
                    hair_style: pick(4, WardrobeSlot::Hair),
                    hair_color: pick(10, WardrobeSlot::HairColor) as u8,
                    beard_style: pick(14, WardrobeSlot::FacialHair),
                    top_drawable: pick(18, WardrobeSlot::Top),
                    top_texture: pick(24, WardrobeSlot::Eyebrows) as u8,
                    pants_drawable: pick(27, WardrobeSlot::Pants),
                    pants_texture: ((s >> 33) % 8) as u8,
                    shoes_drawable: pick(36, WardrobeSlot::Shoes),
                    shoes_texture: ((s >> 42) % 8) as u8,
                    accessories_drawable: pick(45, WardrobeSlot::Accessory),
                    accessories_texture: ((s >> 51) % 8) as u8,
                    ..CreatorAppearanceDraft::default()
                };
                // A hat or glasses one time in three each.
                let pick_group = |shift: u32, group: crate::metaped_wardrobe::AccessoryGroup| {
                    let count = crate::metaped_wardrobe::count_for_group_and_gender(group, gender);
                    if count == 0 || !(s >> shift).is_multiple_of(3) {
                        0
                    } else {
                        (((s >> (shift + 2)) as usize) % count + 1) as u16
                    }
                };
                self.creator_appearance.hat =
                    pick_group(54, crate::metaped_wardrobe::AccessoryGroup::Hat);
                self.creator_appearance.glasses =
                    pick_group(58, crate::metaped_wardrobe::AccessoryGroup::Glasses);
                self.sync_creator_wardrobe_hashes();
                Some(OverlayCommand::PreviewCharacterAppearance(
                    self.creator_appearance,
                ))
            }
            HitAction::CreatorSubmit => self.submit_character_creator(),
        }
    }

    fn sync_creator_wardrobe_hashes(&mut self) {
        use crate::metaped_wardrobe::{
            WardrobeSlot, count_for_slot_and_gender, item_at_slot_and_gender, model_gender,
        };
        let app = &mut self.creator_appearance;
        let gender = model_gender(app.ped_model);

        let resolve_u16 = |idx: &mut u16, slot: WardrobeSlot| -> u32 {
            let count = count_for_slot_and_gender(slot, gender);
            if count == 0 {
                *idx = 0;
                return 0;
            }
            if usize::from(*idx) > count {
                *idx = count as u16;
            }
            if *idx == 0 {
                0
            } else {
                item_at_slot_and_gender(slot, gender, usize::from(*idx) - 1)
                    .map_or(0, |item| item.hash)
            }
        };
        let resolve_u8 = |idx: &mut u8, slot: WardrobeSlot| -> u32 {
            let count = count_for_slot_and_gender(slot, gender);
            if count == 0 {
                *idx = 0;
                return 0;
            }
            if usize::from(*idx) > count {
                *idx = count as u8;
            }
            if *idx == 0 {
                0
            } else {
                item_at_slot_and_gender(slot, gender, usize::from(*idx) - 1)
                    .map_or(0, |item| item.hash)
            }
        };

        app.hair_item_hash = resolve_u16(&mut app.hair_style, WardrobeSlot::Hair);
        app.hair_color_item_hash = resolve_u8(&mut app.hair_color, WardrobeSlot::HairColor);
        app.beard_item_hash = resolve_u16(&mut app.beard_style, WardrobeSlot::FacialHair);
        app.eyebrows_item_hash = resolve_u8(&mut app.top_texture, WardrobeSlot::Eyebrows);
        app.top_item_hash = resolve_u16(&mut app.top_drawable, WardrobeSlot::Top);
        app.pants_item_hash = resolve_u16(&mut app.pants_drawable, WardrobeSlot::Pants);
        app.shoes_item_hash = resolve_u16(&mut app.shoes_drawable, WardrobeSlot::Shoes);
        app.accessory_item_hash =
            resolve_u16(&mut app.accessories_drawable, WardrobeSlot::Accessory);
        // Hats and glasses have their own slots: the plain accessory never holds one (after a
        // body change the same index can land on a hat).
        if crate::metaped_wardrobe::find_item_by_hash(app.accessory_item_hash)
            .is_some_and(crate::metaped_wardrobe::is_grouped_accessory)
        {
            app.accessories_drawable =
                crate::metaped_wardrobe::step_plain_accessory(app.accessories_drawable, 1, gender);
            app.accessory_item_hash =
                resolve_u16(&mut app.accessories_drawable, WardrobeSlot::Accessory);
        }
        let resolve_group =
            |idx: &mut u16, group: crate::metaped_wardrobe::AccessoryGroup| -> u32 {
                let count = crate::metaped_wardrobe::count_for_group_and_gender(group, gender);
                if usize::from(*idx) > count {
                    *idx = count as u16;
                }
                if *idx == 0 {
                    0
                } else {
                    crate::metaped_wardrobe::item_at_group_and_gender(
                        group,
                        gender,
                        usize::from(*idx) - 1,
                    )
                    .map_or(0, |item| item.hash)
                }
            };
        app.hat_item_hash =
            resolve_group(&mut app.hat, crate::metaped_wardrobe::AccessoryGroup::Hat);
        app.glasses_item_hash = resolve_group(
            &mut app.glasses,
            crate::metaped_wardrobe::AccessoryGroup::Glasses,
        );
        let under_count = crate::metaped_wardrobe::undershirt_count(gender);
        if usize::from(app.undershirt) > under_count {
            app.undershirt = under_count as u16;
        }
        app.undershirt_item_hash = crate::metaped_wardrobe::undershirt_at(gender, app.undershirt);
        // Pack Body Muscle / Chest / Belly into unused texture bytes for zero-breakage MP & SQLite sync.
        app.pants_texture = crate::metaped_wardrobe::encode_body_slider_u8(app.body_muscle);
        app.shoes_texture = crate::metaped_wardrobe::encode_body_slider_u8(app.body_chest);
        app.accessories_texture = crate::metaped_wardrobe::encode_body_slider_u8(app.body_belly);
    }

    fn step_creator_field(&mut self, field: CreatorField, delta: i8) {
        use crate::metaped_wardrobe::{
            BODY_SLIDER_MAX, BODY_SLIDER_MIN, WardrobeSlot, count_for_slot_and_gender,
            model_gender, step_skipping_never_shows,
        };
        fn wrap_u16(cur: u16, delta: i8, max_inclusive: u16) -> u16 {
            let span = i32::from(max_inclusive) + 1;
            let next = (i32::from(cur) + i32::from(delta)).rem_euclid(span);
            next as u16
        }
        fn wrap_u8(cur: u8, delta: i8, max_inclusive: u8) -> u8 {
            let span = i32::from(max_inclusive) + 1;
            let next = (i32::from(cur) + i32::from(delta)).rem_euclid(span);
            next as u8
        }
        fn step_morph(cur: Option<f32>, delta: i8) -> Option<f32> {
            let base = cur.unwrap_or(0.0);
            let stepped = ((base + f32::from(delta) * 0.1) * 10.0).round() / 10.0;
            let clamped = stepped.clamp(BODY_SLIDER_MIN, BODY_SLIDER_MAX);
            if clamped.abs() < 0.01 {
                None
            } else {
                Some(clamped)
            }
        }
        let gender = model_gender(self.creator_appearance.ped_model);
        let max_for = |slot: WardrobeSlot| count_for_slot_and_gender(slot, gender) as u16;
        let app = &mut self.creator_appearance;
        match field {
            CreatorField::HairStyle => {
                app.hair_style = step_skipping_never_shows(
                    WardrobeSlot::Hair,
                    gender,
                    app.hair_style,
                    delta,
                    max_for(WardrobeSlot::Hair),
                );
            }
            CreatorField::HairColor => {
                app.hair_color = wrap_u8(
                    app.hair_color,
                    delta,
                    max_for(WardrobeSlot::HairColor) as u8,
                );
            }
            CreatorField::BeardStyle => {
                app.beard_style =
                    wrap_u16(app.beard_style, delta, max_for(WardrobeSlot::FacialHair));
            }
            CreatorField::EyebrowsStyle | CreatorField::TopVar => {
                app.top_texture = step_skipping_never_shows(
                    WardrobeSlot::Eyebrows,
                    gender,
                    u16::from(app.top_texture),
                    delta,
                    max_for(WardrobeSlot::Eyebrows),
                ) as u8;
            }
            CreatorField::TopStyle => {
                app.top_drawable = step_skipping_never_shows(
                    WardrobeSlot::Top,
                    gender,
                    app.top_drawable,
                    delta,
                    max_for(WardrobeSlot::Top),
                );
            }
            CreatorField::PantsStyle => {
                app.pants_drawable =
                    wrap_u16(app.pants_drawable, delta, max_for(WardrobeSlot::Pants));
            }
            CreatorField::PantsVar => app.pants_texture = wrap_u8(app.pants_texture, delta, 7),
            CreatorField::ShoesStyle => {
                app.shoes_drawable =
                    wrap_u16(app.shoes_drawable, delta, max_for(WardrobeSlot::Shoes));
            }
            CreatorField::ShoesVar => app.shoes_texture = wrap_u8(app.shoes_texture, delta, 7),
            CreatorField::AccStyle => {
                app.accessories_drawable = crate::metaped_wardrobe::step_plain_accessory(
                    app.accessories_drawable,
                    delta,
                    gender,
                );
            }
            CreatorField::UnderStyle => {
                let max = crate::metaped_wardrobe::undershirt_count(gender) as u16;
                app.undershirt = wrap_u16(app.undershirt, delta, max);
            }
            CreatorField::HatStyle => {
                let max = crate::metaped_wardrobe::count_for_group_and_gender(
                    crate::metaped_wardrobe::AccessoryGroup::Hat,
                    gender,
                ) as u16;
                app.hat = wrap_u16(app.hat, delta, max);
            }
            CreatorField::GlassesStyle => {
                let max = crate::metaped_wardrobe::count_for_group_and_gender(
                    crate::metaped_wardrobe::AccessoryGroup::Glasses,
                    gender,
                ) as u16;
                app.glasses = wrap_u16(app.glasses, delta, max);
            }
            CreatorField::AccVar => {
                app.accessories_texture = wrap_u8(app.accessories_texture, delta, 7);
            }
            CreatorField::BodyChest => app.body_chest = step_morph(app.body_chest, delta),
            CreatorField::BodyBelly => app.body_belly = step_morph(app.body_belly, delta),
            CreatorField::BodyMuscle => app.body_muscle = step_morph(app.body_muscle, delta),
            CreatorField::BodyHip => app.body_hip = step_morph(app.body_hip, delta),
            CreatorField::BodyShoulder => app.body_shoulder = step_morph(app.body_shoulder, delta),
            // Outfits re-create the ped: see `step_creator_outfit`.
            CreatorField::Outfit => {}
        }
        self.sync_creator_wardrobe_hashes();
    }

    /// Characters the Creator offers on this server, filtered by the browser's group and
    /// search text (only the player bodies when the server allows no game characters).
    pub fn creator_model_list(&self) -> Vec<&'static PedModelInfo> {
        if !self.creator_game_characters {
            return PED_MODELS
                .iter()
                .filter(|m| is_creator_body(m.key))
                .collect();
        }
        americasm_proto::ped_catalog::search(self.creator_browse_group, &self.creator_browse_query)
    }

    /// Scrolls the browser so the Creator's character is in view (or to the top).
    fn scroll_browser_to_current(&mut self) {
        let key = self.creator_appearance.ped_model;
        self.creator_browse_scroll = self
            .creator_model_list()
            .iter()
            .position(|m| m.key == key)
            .map_or(0, |i| i.saturating_sub(3));
    }

    /// Makes `key` the Creator's character. A game character starts in its own clothes and
    /// outfit (every clothing row on "own"), a player body in the starter outfit; switching
    /// between player bodies keeps the clothes.
    pub fn set_creator_model(&mut self, key: u64) -> Option<OverlayCommand> {
        if key == 0 || key == self.creator_appearance.ped_model {
            return None;
        }
        let was_body = is_creator_body(self.creator_appearance.ped_model);
        let body = is_creator_body(key);
        if let Some(i) = RP_PED_PRESETS.iter().position(|&(_, m)| m == key) {
            self.creator_preset_idx = i;
        }
        if body && was_body {
            self.creator_appearance.ped_model = key;
        } else {
            self.creator_appearance = CreatorAppearanceDraft {
                ped_model: key,
                ..CreatorAppearanceDraft::default()
            };
            if body {
                self.apply_default_starter_outfit();
            }
        }
        self.creator_appearance.outfit = 0;
        self.creator_outfit_idx = 0;
        self.creator_looks.clear();
        self.creator_look_pos = 0;
        self.creator_error = None;
        self.sync_creator_wardrobe_hashes();
        // The whole draft, not just the model: the new body must get its own gender's clothes
        // (sending the model alone kept the male T-shirt on the female body).
        Some(OverlayCommand::PreviewCharacterAppearance(
            self.creator_appearance,
        ))
    }

    /// `<` / `>` on the character row: the previous or next character of the browser's list.
    fn step_creator_model(&mut self, delta: i32) -> Option<OverlayCommand> {
        let list = self.creator_model_list();
        if list.is_empty() {
            return None;
        }
        let n = list.len() as i32;
        let cur = list
            .iter()
            .position(|m| m.key == self.creator_appearance.ped_model);
        let next = match cur {
            Some(i) => (i as i32 + delta).rem_euclid(n),
            None if delta > 0 => 0,
            None => n - 1,
        } as usize;
        let key = list[next].key;
        let visible = self.creator_browse_visible.max(1);
        if next < self.creator_browse_scroll || next >= self.creator_browse_scroll + visible {
            self.creator_browse_scroll = next.saturating_sub(visible / 2);
        }
        self.set_creator_model(key)
    }

    /// `<` / `>` on the outfit row of a game character. With presets it steps through them;
    /// without, `>` asks for a new random look and `<` goes back to the looks seen before.
    fn step_creator_outfit(&mut self, delta: i8) -> Option<OverlayCommand> {
        let model = self.creator_appearance.ped_model;
        if is_creator_body(model) {
            return None;
        }
        let presets = ped_model_info(model).map_or(0, |i| u16::from(i.outfits));
        if presets > 0 {
            let next = (i32::from(self.creator_outfit_idx) + i32::from(delta))
                .rem_euclid(i32::from(presets));
            self.creator_outfit_idx = next as u16;
            return Some(OverlayCommand::PreviewCharacterOutfit {
                model,
                outfit: 0,
                preset: Some(self.creator_outfit_idx),
            });
        }
        if delta < 0 {
            if self.creator_look_pos == 0 || self.creator_looks.is_empty() {
                return None;
            }
            self.creator_look_pos -= 1;
        } else if self.creator_look_pos + 1 < self.creator_looks.len() {
            self.creator_look_pos += 1;
        } else {
            // A new random look: its outfit arrives with `note_creator_outfit`.
            self.creator_look_pos = self.creator_looks.len();
            return Some(OverlayCommand::PreviewCharacterOutfit {
                model,
                outfit: 0,
                preset: None,
            });
        }
        Some(OverlayCommand::PreviewCharacterOutfit {
            model,
            outfit: self.creator_looks[self.creator_look_pos],
            preset: None,
        })
    }

    /// The outfit the Creator's new ped wears (read back from the game after each swap).
    pub fn note_creator_outfit(&mut self, model: u64, outfit: u32) {
        if model != self.creator_appearance.ped_model || is_creator_body(model) || outfit == 0 {
            return;
        }
        self.creator_appearance.outfit = outfit;
        if ped_model_info(model).is_some_and(|i| i.outfits == 0) {
            match self.creator_looks.iter().position(|&h| h == outfit) {
                Some(p) => self.creator_look_pos = p,
                None => {
                    self.creator_looks.push(outfit);
                    self.creator_look_pos = self.creator_looks.len() - 1;
                }
            }
        }
    }

    /// The server's `[characters]` rules (GlobalState `americasm:characters`).
    pub fn set_creator_character_rules(&mut self, game_characters: bool, locked: Vec<PedGroup>) {
        self.creator_game_characters = game_characters;
        self.creator_locked_groups = locked;
    }

    fn submit_character_creator(&mut self) -> Option<OverlayCommand> {
        let name = self.creator_name.trim().to_owned();
        if name.len() < 2 {
            self.creator_error = Some("Enter a character name (at least 2 characters).".to_owned());
            return None;
        }
        self.creator_error = None;
        let ped_model = if self.creator_appearance.ped_model != 0 {
            self.creator_appearance.ped_model
        } else {
            RP_PED_PRESETS[self.creator_preset_idx % RP_PED_PRESETS.len()].1
        };
        let mut appearance = self.creator_appearance;
        appearance.ped_model = ped_model;
        Some(OverlayCommand::CreateCharacter {
            name,
            ped_model,
            appearance,
        })
    }

    /// Submits the currently focused Direct Connect endpoint (or selected server row) using
    /// [`sanitize_connect_address`] and portless [`normalize_server_endpoint`].
    pub fn submit_connect(&mut self) -> Option<OverlayCommand> {
        let raw = self.direct_connect.trim();
        let (endpoint, name, profile) = if !raw.is_empty() {
            let clean = match sanitize_connect_address(raw) {
                Ok(c) => c,
                Err(err) => {
                    self.status_banner = Some(err);
                    return None;
                }
            };
            self.direct_connect = clean.clone();
            let norm = normalize_server_endpoint(&clean);
            let (display, prof) = self
                .servers
                .iter()
                .find(|s| normalize_server_endpoint(&s.endpoint).eq_ignore_ascii_case(&norm))
                .map_or_else(
                    || (norm.clone(), ServerProfile::default()),
                    |s| (s.name.clone(), s.profile),
                );
            (norm, display, prof)
        } else if let Some(idx) = self.selected_row {
            let visible = self.visible_servers();
            let srv = visible.get(idx)?;
            (
                normalize_server_endpoint(&srv.endpoint),
                srv.name.clone(),
                srv.profile,
            )
        } else {
            self.status_banner = Some("Select a server or enter an address.".to_owned());
            return None;
        };

        self.record_recent_server(&endpoint, &name, profile);
        self.begin_loading(&endpoint, &name);
        Some(OverlayCommand::Connect {
            endpoint,
            server_name: name,
        })
    }

    /// Inserts a printable character into the active text input (`F8 Console`, `Direct Connect`, or `Chat`).
    pub fn on_text_char(&mut self, ch: char) {
        if ch.is_control() {
            return;
        }
        if self.console_open {
            if self.console_select_all {
                self.console_input.clear();
                self.console_select_all = false;
            }
            if self.console_input.len() < MAX_CONSOLE_INPUT_LEN {
                self.console_input.push(ch);
            }
            return;
        }
        if self.screen == OverlayScreen::StartupBrowser && self.search_focused {
            if self.search_select_all {
                self.search_query.clear();
                self.search_select_all = false;
            }
            if self.search_query.len() < 64 {
                self.search_query.push(ch);
                self.scroll_offset = 0;
            }
        } else if self.screen == OverlayScreen::StartupBrowser && self.direct_connect_focused {
            if self.direct_connect_select_all {
                self.direct_connect.clear();
                self.direct_connect_select_all = false;
            }
            if self.direct_connect.len() < MAX_DIRECT_CONNECT_LEN {
                self.direct_connect.push(ch);
            }
        } else if self.screen == OverlayScreen::InWorld
            && self.creator_open
            && self.creator_browse_focused
        {
            if self.creator_browse_query.len() < 40 {
                self.creator_browse_query.push(ch);
                self.creator_browse_scroll = 0;
            }
        } else if self.screen == OverlayScreen::InWorld && self.creator_open {
            if self.creator_name_select_all {
                self.creator_name.clear();
                self.creator_name_select_all = false;
            }
            if self.creator_name.len() < 28 {
                self.creator_name.push(ch);
            }
        } else if self.screen == OverlayScreen::InWorld && self.chat_open {
            if self.chat_select_all {
                self.chat_input.clear();
                self.chat_select_all = false;
            }
            if self.chat_input.len() < MAX_CHAT_INPUT_LEN {
                self.chat_input.push(ch);
            }
        }
    }

    /// Handles `Ctrl+V` clipboard paste into the active text input.
    pub fn on_paste(&mut self, sanitized: &str) {
        if sanitized.is_empty() {
            return;
        }
        if self.console_open {
            if self.console_select_all {
                self.console_input.clear();
                self.console_select_all = false;
            }
            for ch in sanitized.chars() {
                if self.console_input.len() >= MAX_CONSOLE_INPUT_LEN {
                    break;
                }
                self.console_input.push(ch);
            }
            return;
        }
        if self.screen == OverlayScreen::StartupBrowser && self.search_focused {
            if self.search_select_all {
                self.search_query.clear();
                self.search_select_all = false;
            }
            for ch in sanitized.chars() {
                if self.search_query.len() >= 64 {
                    break;
                }
                self.search_query.push(ch);
            }
            self.scroll_offset = 0;
        } else if self.screen == OverlayScreen::StartupBrowser && self.direct_connect_focused {
            if self.direct_connect_select_all {
                self.direct_connect.clear();
                self.direct_connect_select_all = false;
            }
            for ch in sanitized.chars() {
                if self.direct_connect.len() >= MAX_DIRECT_CONNECT_LEN {
                    break;
                }
                self.direct_connect.push(ch);
            }
        } else if self.screen == OverlayScreen::InWorld
            && self.creator_open
            && self.creator_browse_focused
        {
            for ch in sanitized.chars() {
                if self.creator_browse_query.len() >= 40 {
                    break;
                }
                self.creator_browse_query.push(ch);
            }
            self.creator_browse_scroll = 0;
        } else if self.screen == OverlayScreen::InWorld && self.creator_open {
            if self.creator_name_select_all {
                self.creator_name.clear();
                self.creator_name_select_all = false;
            }
            for ch in sanitized.chars() {
                if self.creator_name.len() >= 28 {
                    break;
                }
                self.creator_name.push(ch);
            }
        } else if self.screen == OverlayScreen::InWorld && self.chat_open {
            if self.chat_select_all {
                self.chat_input.clear();
                self.chat_select_all = false;
            }
            for ch in sanitized.chars() {
                if self.chat_input.len() >= MAX_CHAT_INPUT_LEN {
                    break;
                }
                self.chat_input.push(ch);
            }
        }
    }

    /// Handles `Ctrl+A` select-all on the active text input.
    pub fn on_select_all(&mut self) {
        if self.console_open {
            self.console_select_all = true;
            return;
        }
        if self.screen == OverlayScreen::StartupBrowser && self.search_focused {
            self.search_select_all = true;
        } else if self.screen == OverlayScreen::StartupBrowser && self.direct_connect_focused {
            self.direct_connect_select_all = true;
        } else if self.screen == OverlayScreen::InWorld
            && self.creator_open
            && self.creator_browse_focused
        {
            self.creator_browse_query.clear();
            self.creator_browse_scroll = 0;
        } else if self.screen == OverlayScreen::InWorld && self.creator_open {
            self.creator_name_select_all = true;
        } else if self.screen == OverlayScreen::InWorld && self.chat_open {
            self.chat_select_all = true;
        }
    }

    /// Handles `Backspace` on the active text input.
    pub fn on_backspace(&mut self) {
        if self.console_open {
            if self.console_select_all {
                self.console_input.clear();
                self.console_select_all = false;
            } else {
                self.console_input.pop();
            }
            return;
        }
        if self.screen == OverlayScreen::StartupBrowser && self.search_focused {
            if self.search_select_all {
                self.search_query.clear();
                self.search_select_all = false;
            } else {
                self.search_query.pop();
            }
            self.scroll_offset = 0;
        } else if self.screen == OverlayScreen::StartupBrowser && self.direct_connect_focused {
            if self.direct_connect_select_all {
                self.direct_connect.clear();
                self.direct_connect_select_all = false;
            } else {
                self.direct_connect.pop();
            }
        } else if self.screen == OverlayScreen::InWorld
            && self.creator_open
            && self.creator_browse_focused
        {
            self.creator_browse_query.pop();
            self.creator_browse_scroll = 0;
        } else if self.screen == OverlayScreen::InWorld && self.creator_open {
            if self.creator_name_select_all {
                self.creator_name.clear();
                self.creator_name_select_all = false;
            } else {
                self.creator_name.pop();
            }
        } else if self.screen == OverlayScreen::InWorld && self.chat_open {
            if self.chat_select_all {
                self.chat_input.clear();
                self.chat_select_all = false;
            } else {
                self.chat_input.pop();
            }
        }
    }

    /// Handles `Enter` to execute `F8` console command, submit Direct Connect, or send Chat.
    pub fn on_enter(&mut self) -> Option<OverlayCommand> {
        if self.console_open {
            let cmd = std::mem::take(&mut self.console_input);
            self.console_select_all = false;
            return self.execute_console_command(&cmd);
        }
        if self.screen == OverlayScreen::StartupBrowser {
            return self.submit_connect();
        }
        if self.screen == OverlayScreen::InWorld && self.creator_open {
            return self.submit_character_creator();
        }
        if self.screen == OverlayScreen::InWorld && self.chat_open {
            let msg = self.chat_input.trim().to_owned();
            self.chat_input.clear();
            self.chat_open = false;
            self.chat_select_all = false;
            if !msg.is_empty() {
                return Some(OverlayCommand::SendChat(msg));
            }
        }
        None
    }

    /// Handles `Esc` to close `F8` console, cancel Loading, close Chat, or blur Direct Connect.
    pub fn on_escape(&mut self) -> Option<OverlayCommand> {
        if self.console_open {
            self.console_open = false;
            self.console_select_all = false;
            return None;
        }
        match self.screen {
            OverlayScreen::Loading => {
                self.return_to_browser(Some("Connection cancelled.".to_owned()));
                Some(OverlayCommand::CancelConnect)
            }
            OverlayScreen::InWorld if self.chat_open => {
                self.chat_open = false;
                self.chat_input.clear();
                self.chat_select_all = false;
                None
            }
            OverlayScreen::InWorld if self.creator_open && self.creator_browse_open => {
                self.creator_browse_open = false;
                self.creator_browse_focused = false;
                None
            }
            OverlayScreen::StartupBrowser => {
                self.direct_connect_open = false;
                self.direct_connect_focused = false;
                self.direct_connect_select_all = false;
                self.search_focused = false;
                self.search_select_all = false;
                None
            }
            _ => None,
        }
    }

    /// Returns the interactive [`HitAction`] currently under `(cursor_x, cursor_y)`, if any.
    pub fn hovered_hit_action(&self) -> Option<HitAction> {
        self.hit_rects
            .iter()
            .rev()
            .find(|(rect, _)| rect.contains(self.cursor_x, self.cursor_y))
            .map(|(_, action)| *action)
    }

    /// Returns total software canvas rasterizations performed since creation.
    pub const fn render_count(&self) -> u64 {
        self.render_count
    }

    /// Returns total idle frames skipped via dirty-fingerprint hit since creation.
    pub const fn skipped_render_count(&self) -> u64 {
        self.skipped_render_count
    }

    /// Forces the next [`render_if_dirty`] call to re-rasterize even if state appears unchanged.
    pub fn invalidate_render_cache(&mut self) {
        self.last_render_fingerprint = None;
    }

    /// Computes a fast 64-bit FNV-1a dirty fingerprint covering all visible UI state for
    /// `(width, height, hud)`. Identical fingerprints guarantee identical rendered RGBA8 pixels
    /// so `overlay_d3d12` can skip BOTH CPU software rasterization AND GPU texture upload.
    pub fn compute_ui_fingerprint(&self, width: u32, height: u32, hud: &InWorldHudSnapshot) -> u64 {
        let mut h = FnvHasher64::new();
        h.u32(width);
        h.u32(height);
        h.u8(match self.screen {
            OverlayScreen::StartupBrowser => 1,
            OverlayScreen::Loading => 2,
            OverlayScreen::InWorld => 3,
        });
        h.bool(self.console_open);
        if self.console_open {
            h.str(&self.console_input);
            h.bool(self.console_select_all);
            h.usize(self.console_scroll);
            h.usize(self.console_logs.len());
            if let Some(last) = self.console_logs.last() {
                h.str(last);
            }
            h.str(&self.cached_status_summary);
        }

        // Caret blink phase ONLY when a text input is actively focused (zero idle churn!).
        let text_focused = match self.screen {
            OverlayScreen::StartupBrowser => {
                self.direct_connect_focused || self.search_focused || self.console_open
            }
            OverlayScreen::Loading => self.console_open,
            OverlayScreen::InWorld => self.chat_open || self.console_open || self.creator_open,
        };
        if text_focused {
            let phase = ((self.caret_epoch.elapsed().as_millis() / 500) & 1) as u8;
            h.u8(phase);
        } else {
            h.u8(0);
        }

        match self.screen {
            OverlayScreen::StartupBrowser => {
                h.u8(match self.browser_view {
                    BrowserView::Home => 0,
                    BrowserView::ServerList => 1,
                });
                h.bool(self.direct_connect_open);
                h.u8(match self.tab {
                    BrowserTab::All => 0,
                    BrowserTab::Public => 1,
                    BrowserTab::Whitelisted => 2,
                    BrowserTab::Favorites => 3,
                    BrowserTab::Recent => 4,
                });
                if let Some(last_recent) = self.browser_store.recent_history(1).first() {
                    h.bool(true);
                    h.str(&last_recent.endpoint);
                    h.str(&last_recent.name);
                } else {
                    h.bool(false);
                }
                h.bool(self.hide_full);
                h.bool(self.hide_empty);
                h.str(&self.direct_connect);
                h.bool(self.direct_connect_focused);
                h.bool(self.direct_connect_select_all);
                h.str(&self.search_query);
                h.bool(self.search_focused);
                h.bool(self.search_select_all);
                h.opt_usize(self.selected_row);
                h.usize(self.scroll_offset);
                h.opt_hit_action(self.hovered_hit_action());
                h.opt_str(self.status_banner.as_deref());
                if let Some(ref card) = self.disconnect_card {
                    h.bool(true);
                    h.str(&card.endpoint);
                    h.str(&card.server_name);
                    h.str(&card.reason);
                } else {
                    h.bool(false);
                }
                h.u64(self.last_fetch_revision);
                h.usize(self.servers.len());
                h.usize(self.favorites.len());
                h.usize(self.server_pings.len());
                for srv in &self.servers {
                    h.str(&srv.endpoint);
                    h.str(&srv.name);
                    h.u16(srv.players);
                    h.u16(srv.max_players);
                    h.bool(self.favorites.contains(&srv.endpoint));
                    if let Some(&ping) = self.server_pings.get(&srv.endpoint) {
                        h.u32(ping);
                    }
                }
            }
            OverlayScreen::Loading => {
                h.str(&self.loading_server_name);
                h.str(&self.loading_endpoint);
                h.u8(self.loading_stage.step_index());
                h.usize(self.loading_resource_synced);
                h.usize(self.loading_resource_total);
                h.u8(self.loading_progress_pct());
                h.u64(self.loading_stage_secs());
                if let Some(d) = &self.loading_download {
                    h.usize(d.files_done);
                    h.usize(d.files_total);
                    h.u64(d.bytes_done >> 16);
                    h.u64(d.bytes_per_sec.unwrap_or(0) >> 14);
                    h.u64(d.stalled_secs);
                    h.str(&d.current);
                }
                h.usize(self.loading_failures.len());
                for (name, why) in &self.loading_failures {
                    h.str(name);
                    h.str(why);
                }
                let elapsed_secs = self.loading_started_at.map_or(0, |t| t.elapsed().as_secs());
                h.u64(elapsed_secs);
                h.u64(elapsed_secs / 4);
                if let Some(theme) = &self.loading_theme {
                    h.bool(true);
                    h.bool(theme.enabled);
                    h.str(&theme.title);
                    h.str(&theme.subtitle);
                    for b in theme.accent_rgba {
                        h.u8(b);
                    }
                    for b in theme.bg_rgba {
                        h.u8(b);
                    }
                    h.str(&theme.discord_url);
                    h.str(&theme.website_url);
                    h.usize(theme.tips.len());
                    for tip in &theme.tips {
                        h.str(tip);
                    }
                    h.usize(theme.rules.len());
                    for rule in &theme.rules {
                        h.str(rule);
                    }
                } else {
                    h.bool(false);
                }
                h.opt_hit_action(self.hovered_hit_action());
                h.opt_str(self.status_banner.as_deref());
            }
            OverlayScreen::InWorld => {
                h.str(&hud.connection_status);
                h.str(&hud.server_name);
                h.u16(hud.local_player_id);
                h.bool(hud.encrypted);
                h.usize(hud.player_count);
                h.u16(hud.max_players);
                h.u32(hud.rtt_ms);
                h.u32(hud.packet_loss_pct.to_bits());
                h.u16(hud.server_tick_hz);
                h.u32(hud.active_remote_peds);
                h.u32(hud.active_remote_vehicles);
                h.u32(hud.active_remote_props);
                h.str(&hud.local_nickname);
                h.bool(hud.map_self_hover);
                if hud.map_self_hover {
                    h.u32(self.cursor_x as u32);
                    h.u32(self.cursor_y as u32);
                }
                h.opt_i64(hud.cash);
                h.opt_i64(hud.bank);
                h.bool(hud.voice_enabled);
                h.bool(hud.voice_ptt);
                h.u8(hud.voice_range as u8);
                h.u32(
                    hud.local_health
                        .map_or(u32::MAX, |v| v.max(0.0).round() as u32),
                );
                h.u32(
                    hud.local_armor
                        .map_or(u32::MAX, |v| v.max(0.0).round() as u32),
                );
                h.u64(hud.lmp3_caps);
                h.bool(hud.netdump_active);
                h.bool(self.resmon_hud_open);
                h.bool(self.netgraph_open);
                h.bool(self.devhud_open);
                h.bool(self.scoreboard_open);
                h.bool(self.chat_open);
                if self.chat_open {
                    h.str(&self.chat_input);
                    h.bool(self.chat_select_all);
                }
                h.usize(self.chat_history.len());
                if let Some(last) = self.chat_history.last() {
                    h.str(last);
                }
                h.bool(self.creator_open);
                if self.creator_open {
                    h.str(&self.creator_name);
                    h.bool(self.creator_name_select_all);
                    h.usize(self.creator_preset_idx);
                    h.bool(self.creator_face_zoom);
                    h.u32(u32::from(self.creator_appearance.hair_style));
                    h.u8(self.creator_appearance.hair_color);
                    h.u32(u32::from(self.creator_appearance.beard_style));
                    h.u32(u32::from(self.creator_appearance.top_drawable));
                    h.u8(self.creator_appearance.top_texture);
                    h.u32(u32::from(self.creator_appearance.pants_drawable));
                    h.u8(self.creator_appearance.pants_texture);
                    h.u32(u32::from(self.creator_appearance.shoes_drawable));
                    h.u8(self.creator_appearance.shoes_texture);
                    h.u32(u32::from(self.creator_appearance.accessories_drawable));
                    h.u8(self.creator_appearance.accessories_texture);
                    h.u32(u32::from(self.creator_appearance.hat));
                    h.u32(u32::from(self.creator_appearance.glasses));
                    h.u32(u32::from(self.creator_appearance.undershirt));
                    h.u32(self.creator_appearance.hair_item_hash);
                    h.u32(self.creator_appearance.hair_color_item_hash);
                    h.u32(self.creator_appearance.beard_item_hash);
                    h.u32(self.creator_appearance.eyebrows_item_hash);
                    h.u32(self.creator_appearance.top_item_hash);
                    h.u32(self.creator_appearance.pants_item_hash);
                    h.u32(self.creator_appearance.shoes_item_hash);
                    h.u32(self.creator_appearance.accessory_item_hash);
                    h.u32(self.creator_appearance.body_chest.map_or(0, f32::to_bits));
                    h.u32(self.creator_appearance.body_belly.map_or(0, f32::to_bits));
                    h.u32(self.creator_appearance.body_muscle.map_or(0, f32::to_bits));
                    h.u32(self.creator_appearance.body_hip.map_or(0, f32::to_bits));
                    h.u32(
                        self.creator_appearance
                            .body_shoulder
                            .map_or(0, f32::to_bits),
                    );
                    h.opt_str(self.creator_error.as_deref());
                    h.u32(self.creator_appearance.outfit);
                    h.bool(self.creator_browse_open);
                    h.u8(self.creator_browse_group.map_or(255, |g| g as u8));
                    h.str(&self.creator_browse_query);
                    h.bool(self.creator_browse_focused);
                    h.usize(self.creator_browse_scroll);
                    h.u32(u32::from(self.creator_outfit_idx));
                    h.usize(self.creator_looks.len());
                    h.usize(self.creator_look_pos);
                    h.bool(self.creator_game_characters);
                    h.usize(self.creator_locked_groups.len());
                    h.opt_hit_action(self.hovered_hit_action());
                }
                if self.netgraph_open || self.devhud_open {
                    h.u32(hud.fps);
                }
                if self.devhud_open {
                    for v in hud.local_pos {
                        h.u32(v.to_bits());
                    }
                    h.u32(hud.local_heading_deg.to_bits());
                    h.u32(hud.scope_near_count);
                    h.u32(hud.scope_mid_count);
                    h.u32(hud.scope_far_count);
                }
                if self.scoreboard_open {
                    h.usize(hud.peers.len());
                    for (pid, name) in &hud.peers {
                        h.u16(*pid);
                        h.str(name);
                    }
                }
                if self.resmon_hud_open {
                    h.usize(hud.resmon_entries.len());
                    for e in &hud.resmon_entries {
                        h.str(&e.name);
                        h.u64(e.avg_us);
                        h.u64(e.peak_us);
                        h.u32(e.memory_kb);
                        h.u32(e.handles);
                        h.u32(e.warnings);
                    }
                }
                // Ephemeral HUD overlays (toasts, help text, hitmarker).
                let now = Instant::now();
                h.usize(self.toasts.len());
                // Each entry stores its creation time; hash "still on screen" with the same
                // lifetimes `render_in_world_hud` uses so an expiry re-rasterizes and the
                // toast / prompt / hitmarker actually disappears on an otherwise idle HUD.
                for (msg, created) in &self.toasts {
                    h.str(msg);
                    h.bool(now.saturating_duration_since(*created) < TOAST_LIFETIME);
                }
                if let Some((ref msg, created)) = self.help_text {
                    h.str(msg);
                    h.bool(now.saturating_duration_since(created) < HELP_TEXT_LIFETIME);
                }
                if let Some((fatal, created)) = self.hitmarker {
                    h.bool(fatal);
                    h.bool(now.saturating_duration_since(created) < HITMARKER_LIFETIME);
                }
                // 3D world overlays & Proton fallback (hidden while the Creator is open).
                h.bool(self.creator_open);
                if !self.creator_open {
                    hash_visible_world_3d(
                        &mut h,
                        hud,
                        width as f32,
                        height as f32,
                        self.last_marker_camera.as_ref(),
                    );
                }
                h.usize(hud.radar_blips.len());
                if !hud.radar_blips.is_empty() {
                    for v in hud.local_pos {
                        h.u32(((v * 10.0).round() as i32) as u32);
                    }
                    h.u32(((hud.local_heading_deg * 2.0).round() as i32) as u32);
                    if let Some(ref cam) = hud.camera {
                        h.bool(true);
                        for v in cam.cam_pos {
                            h.u32(((v * 10.0).round() as i32) as u32);
                        }
                        for v in cam.cam_fwd {
                            h.u32(((v * 100.0).round() as i32) as u32);
                        }
                    } else {
                        h.bool(false);
                    }
                    for blip in hud.radar_blips.iter().take(16) {
                        h.u32(((blip.pos[0] * 10.0).round() as i32) as u32);
                        h.u32(((blip.pos[1] * 10.0).round() as i32) as u32);
                        for c in blip.color {
                            h.u8(c);
                        }
                    }
                }
                h.usize(hud.proton_fallback_commands.len());
                for cmd in &hud.proton_fallback_commands {
                    h.str(&format!("{cmd:?}"));
                }
            }
        }
        h.finish()
    }

    /// Paints into `canvas` ONLY when the dirty fingerprint changed since the last render
    /// (or when `force` is `true`, e.g. immediately after swapchain/texture resize).
    /// Returns `true` if `canvas` was re-rasterized and needs GPU upload, `false` if skipped.
    pub fn render_if_dirty(
        &mut self,
        canvas: &mut OverlayCanvas,
        hud: &InWorldHudSnapshot,
        force: bool,
    ) -> bool {
        let fp = self.compute_ui_fingerprint(canvas.width, canvas.height, hud);
        if !force && self.last_render_fingerprint == Some(fp) {
            self.skipped_render_count = self.skipped_render_count.saturating_add(1);
            return false;
        }
        self.render(canvas, hud);
        // Re-hash after render because first-frame render populates `self.hit_rects`.
        self.last_marker_camera = hud.camera;
        let post_fp = self.compute_ui_fingerprint(canvas.width, canvas.height, hud);
        self.last_render_fingerprint = Some(post_fp);
        self.render_count = self.render_count.saturating_add(1);
        true
    }

    /// Paints the active Design #2 flat screen into `canvas` and rebuilds `self.hit_rects`.
    pub fn render(&mut self, canvas: &mut OverlayCanvas, hud: &InWorldHudSnapshot) {
        self.hit_rects.clear();
        let status_label = if hud.connection_status.is_empty() {
            "DISCONNECTED"
        } else {
            &hud.connection_status
        };
        let srv = if hud.server_name.is_empty() {
            "NONE"
        } else {
            &hud.server_name
        };
        let id_str = if hud.identity_id.is_empty() {
            "NONE"
        } else {
            &hud.identity_id
        };
        let voice_str = if hud.voice_enabled {
            if hud.voice_ptt { "PTT-TX" } else { "READY" }
        } else {
            "OFF"
        };
        self.cached_status_summary = format!(
            "STATUS: {status_label} | SRV: {srv} | PING: {} MS | PID: {} | ED25519: {id_str} | AEAD: {} | VOICE: {voice_str}",
            hud.rtt_ms,
            hud.local_player_id,
            if hud.encrypted { "ON" } else { "OFF" }
        );
        self.cached_resmon_entries = hud.resmon_entries.clone();
        match self.screen {
            OverlayScreen::StartupBrowser => self.render_startup_browser(canvas),
            OverlayScreen::Loading => self.render_loading_screen(canvas),
            OverlayScreen::InWorld => self.render_in_world_hud(canvas, hud),
        }
        if self.console_open {
            self.render_console_overlay(canvas);
        }
    }

    fn render_console_overlay(&mut self, canvas: &mut OverlayCanvas) {
        let w = canvas.width as i32;
        let h = canvas.height as i32;
        let panel_h = (h / 2).clamp(220, 480).min(h);
        let prompt_h = 34;
        let header_h = 28;

        // Top-half Design #2 flat `#11161E` terminal with `#2E3A4B` bottom border.
        canvas.fill_rect(0, 0, w, panel_h, COL_CONSOLE_BG);
        canvas.fill_rect(0, 0, w, header_h, COL_CONSOLE_PROMPT_BG);
        canvas.fill_rect(0, header_h - 1, w, 1, COL_CONSOLE_BORDER);
        canvas.draw_text_clipped(
            14,
            6,
            (w - 28).max(0),
            "AmericasM Console [F8]  -  Up/Down History  |  Wheel Scroll  |  Ctrl+V Paste",
            OverlayFont::Consolas,
            14,
            700,
            COL_ACCENT_BLUE,
        );

        let log_area_y = header_h + 6;
        let log_area_h = (panel_h - header_h - prompt_h - 12).max(20);
        let line_h = 18;
        let max_lines = (log_area_h / line_h).max(1) as usize;

        let total = self.console_logs.len();
        let end = total.saturating_sub(self.console_scroll);
        let start = end.saturating_sub(max_lines);
        for (i, line) in self.console_logs[start..end].iter().enumerate() {
            let color = if line.starts_with("> ") {
                COL_ACCENT_BLUE
            } else if line.starts_with("UNKNOWN")
                || line.starts_with("USAGE:")
                || line.starts_with("CONNECT ERROR:")
            {
                COL_STATUS_WARN
            } else {
                COL_TEXT_PRIMARY
            };
            canvas.draw_text_clipped(
                14,
                log_area_y + (i as i32) * line_h,
                (w - 28).max(0),
                line,
                OverlayFont::Consolas,
                14,
                400,
                color,
            );
        }

        // Bottom prompt bar (`#171A21`) + clickable Export Diagnostics footer button + `#2E3A4B` border.
        let prompt_y = panel_h - prompt_h;
        canvas.fill_rect(0, prompt_y, w, prompt_h, COL_CONSOLE_PROMPT_BG);
        canvas.fill_rect(0, prompt_y, w, 1, COL_CONSOLE_BORDER);
        canvas.fill_rect(0, panel_h - 2, w, 2, COL_CONSOLE_BORDER);

        let diag_btn_w = 166;
        let diag_btn_h = 24;
        let diag_btn = HitRect::new(w - diag_btn_w - 12, prompt_y + 5, diag_btn_w, diag_btn_h);
        let diag_bg = if diag_btn.contains(self.cursor_x, self.cursor_y) {
            COL_BG_HOVER
        } else {
            COL_BG_ROW_ALT
        };
        canvas.fill_rect(diag_btn.x, diag_btn.y, diag_btn.w, diag_btn.h, diag_bg);
        canvas.stroke_rect(
            diag_btn.x,
            diag_btn.y,
            diag_btn.w,
            diag_btn.h,
            1,
            COL_CONSOLE_BORDER,
        );
        let (dw, dh) =
            OverlayCanvas::measure_text("Export Diagnostics", OverlayFont::Consolas, 12, 600);
        canvas.draw_text_styled(
            diag_btn.x + (diag_btn.w - dw) / 2,
            diag_btn.y + (diag_btn.h - dh) / 2,
            "Export Diagnostics",
            OverlayFont::Consolas,
            12,
            600,
            COL_TEXT_PRIMARY,
        );
        self.hit_rects
            .push((diag_btn, HitAction::ClickExportDiagnostics));

        let prompt = format!("> {}_", self.console_input);
        canvas.draw_text_clipped(
            14,
            prompt_y + 9,
            (w - diag_btn_w - 36).max(40),
            &prompt,
            OverlayFont::Consolas,
            14,
            400,
            COL_TEXT_PRIMARY,
        );
    }

    fn render_startup_browser(&mut self, canvas: &mut OverlayCanvas) {
        // 100% opaque Design #2 app backdrop (`alpha = 255` on every pixel!).
        canvas.clear(COL_BG_APP);

        let w = canvas.width as i32;
        let h = canvas.height as i32;
        let top_h = 54;

        let total_servers = self.servers.len();
        let total_players: usize = self.servers.iter().map(|s| usize::from(s.players)).sum();

        self.render_browser_topbar(canvas, w, top_h, total_servers, total_players);

        let dc_bar_h = if self.direct_connect_open {
            self.render_direct_connect_bar(canvas, w, top_h);
            52
        } else {
            0
        };

        let content_y = top_h + dc_bar_h;
        match self.browser_view {
            BrowserView::Home => {
                self.render_browser_home(canvas, w, h, content_y, total_servers, total_players);
            }
            BrowserView::ServerList => {
                self.render_browser_server_list(canvas, w, h, content_y, total_players);
            }
        }

        // Bottom status strip (full width, clean 1px top border).
        let foot_h = 28;
        let foot_y = h - foot_h;
        canvas.fill_rect(0, foot_y, w, foot_h, COL_BG_APP);
        canvas.fill_rect(0, foot_y, w, 1, COL_CONSOLE_BORDER);
        let left_footer = if let Some(ref banner) = self.status_banner {
            banner.clone()
        } else {
            format!("Directory: {}", self.masterlist_url)
        };
        let right_footer = if self.browser_view == BrowserView::ServerList {
            "Double-click server or press Enter to connect  |  LMP3 AEAD"
        } else {
            concat!(
                "AmericasM v",
                env!("CARGO_PKG_VERSION"),
                "  |  LMP3 AEAD Encrypted"
            )
        };
        let (rf_w, rf_h) = OverlayCanvas::measure_text(right_footer, OverlayFont::Outfit, 13, 500);
        let (_, lf_h) = OverlayCanvas::measure_text(&left_footer, OverlayFont::Outfit, 13, 500);
        canvas.draw_text_clipped(
            20,
            foot_y + (foot_h - lf_h) / 2,
            (w - rf_w - 60).max(80),
            &left_footer,
            OverlayFont::Outfit,
            13,
            500,
            if self.status_banner.is_some() {
                COL_STATUS_WARN
            } else {
                COL_TEXT_MUTED
            },
        );
        canvas.draw_text_styled(
            (w - rf_w - 20).max(20),
            foot_y + (foot_h - rf_h) / 2,
            right_footer,
            OverlayFont::Outfit,
            13,
            500,
            COL_TEXT_MUTED,
        );

        // Unexpected disconnect / server restart recovery card (Reconnect / Trust New Key / Back to Browser).
        self.render_disconnect_modal(canvas, w, h);
    }

    fn render_browser_topbar(
        &mut self,
        canvas: &mut OverlayCanvas,
        w: i32,
        top_h: i32,
        total_servers: usize,
        total_players: usize,
    ) {
        canvas.fill_rect(0, 0, w, top_h, COL_BG_APP);
        canvas.fill_rect(0, top_h - 1, w, 1, COL_CONSOLE_BORDER);

        // Left: clickable A1 Logo Mark + AmericasM wordmark (returns to Home View).
        let brand_rect = HitRect::new(14, 8, 154, 38);
        if brand_rect.contains(self.cursor_x, self.cursor_y) {
            canvas.fill_rect(
                brand_rect.x,
                brand_rect.y,
                brand_rect.w,
                brand_rect.h,
                COL_BG_SURFACE,
            );
        }
        canvas.draw_a1_logo_mark(20, 13, 28);
        let (_, brand_h) = OverlayCanvas::measure_text("AmericasM", OverlayFont::Outfit, 19, 700);
        canvas.draw_text_styled(
            55,
            (top_h - brand_h) / 2,
            "AmericasM",
            OverlayFont::Outfit,
            19,
            700,
            COL_TEXT_CRISP,
        );
        self.hit_rects.push((brand_rect, HitAction::SelectHome));

        // Compact Navigation Tabs: Home · Play · Favorites · History.
        let mut nav_x = 182;
        let nav_items: [(&str, bool, HitAction); 4] = [
            (
                "Home",
                self.browser_view == BrowserView::Home,
                HitAction::SelectHome,
            ),
            (
                "Play",
                self.browser_view == BrowserView::ServerList
                    && matches!(
                        self.tab,
                        BrowserTab::All | BrowserTab::Public | BrowserTab::Whitelisted
                    ),
                HitAction::SelectTab(BrowserTab::All),
            ),
            (
                "Favorites",
                self.browser_view == BrowserView::ServerList && self.tab == BrowserTab::Favorites,
                HitAction::SelectTab(BrowserTab::Favorites),
            ),
            (
                "History",
                self.browser_view == BrowserView::ServerList && self.tab == BrowserTab::Recent,
                HitAction::SelectTab(BrowserTab::Recent),
            ),
        ];
        for (label, active, action) in nav_items {
            let (tw, th) = OverlayCanvas::measure_text(label, OverlayFont::Outfit, 15, 600);
            let tab_w = (tw + 26).max(64);
            let rect = HitRect::new(nav_x, 9, tab_w, 36);
            let hovered = rect.contains(self.cursor_x, self.cursor_y);
            let bg = if active {
                COL_BG_ROW_ALT
            } else if hovered {
                COL_BG_SURFACE
            } else {
                COL_BG_APP
            };
            canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, bg);
            if active {
                canvas.fill_rect(rect.x, rect.y + rect.h - 2, rect.w, 2, COL_ACCENT_BLUE);
            }
            canvas.draw_text_styled(
                rect.x + (rect.w - tw) / 2,
                rect.y + (rect.h - th) / 2,
                label,
                OverlayFont::Outfit,
                15,
                600,
                if active || hovered {
                    COL_TEXT_CRISP
                } else {
                    COL_TEXT_MUTED
                },
            );
            self.hit_rects.push((rect, action));
            nav_x += tab_w + 6;
        }

        // Right controls laid out right-to-left so 1280px and 1920px never collide.
        let mut rx = w - 16;

        // Crisp red-hover X Exit button.
        let quit_w = 34;
        rx -= quit_w;
        let quit_rect = HitRect::new(rx, 11, quit_w, 32);
        let quit_hov = quit_rect.contains(self.cursor_x, self.cursor_y);
        canvas.fill_rect(
            quit_rect.x,
            quit_rect.y,
            quit_rect.w,
            quit_rect.h,
            if quit_hov { COL_DANGER } else { COL_BG_ROW_ALT },
        );
        canvas.stroke_rect(
            quit_rect.x,
            quit_rect.y,
            quit_rect.w,
            quit_rect.h,
            1,
            if quit_hov {
                COL_DANGER
            } else {
                COL_CONSOLE_BORDER
            },
        );
        let (xw, xh) = OverlayCanvas::measure_text("X", OverlayFont::Outfit, 14, 700);
        canvas.draw_text_styled(
            quit_rect.x + (quit_rect.w - xw) / 2,
            quit_rect.y + (quit_rect.h - xh) / 2,
            "X",
            OverlayFont::Outfit,
            14,
            700,
            COL_TEXT_CRISP,
        );
        self.hit_rects.push((quit_rect, HitAction::ClickQuit));
        rx -= 8;

        // Refresh pill.
        let ref_w = 78;
        rx -= ref_w;
        let refresh_rect = HitRect::new(rx, 11, ref_w, 32);
        let ref_hov = refresh_rect.contains(self.cursor_x, self.cursor_y);
        canvas.fill_rect(
            refresh_rect.x,
            refresh_rect.y,
            refresh_rect.w,
            refresh_rect.h,
            if ref_hov {
                COL_BG_HOVER
            } else {
                COL_BG_ROW_ALT
            },
        );
        canvas.stroke_rect(
            refresh_rect.x,
            refresh_rect.y,
            refresh_rect.w,
            refresh_rect.h,
            1,
            COL_CONSOLE_BORDER,
        );
        let (rtw, rth) = OverlayCanvas::measure_text("Refresh", OverlayFont::Outfit, 14, 600);
        canvas.draw_text_styled(
            refresh_rect.x + (refresh_rect.w - rtw) / 2,
            refresh_rect.y + (refresh_rect.h - rth) / 2,
            "Refresh",
            OverlayFont::Outfit,
            14,
            600,
            COL_TEXT_CRISP,
        );
        self.hit_rects.push((refresh_rect, HitAction::ClickRefresh));
        rx -= 8;

        // + Direct Connect pill.
        let dc_label = "+ Direct Connect";
        let (dctw, dcth) = OverlayCanvas::measure_text(dc_label, OverlayFont::Outfit, 14, 600);
        let dc_btn_w = dctw + 22;
        rx -= dc_btn_w;
        let dc_btn_rect = HitRect::new(rx, 11, dc_btn_w, 32);
        let dc_hov = dc_btn_rect.contains(self.cursor_x, self.cursor_y);
        let dc_bg = if self.direct_connect_open {
            COL_PILL_ACTIVE_BG
        } else if dc_hov {
            COL_BG_HOVER
        } else {
            COL_BG_ROW_ALT
        };
        canvas.fill_rect(
            dc_btn_rect.x,
            dc_btn_rect.y,
            dc_btn_rect.w,
            dc_btn_rect.h,
            dc_bg,
        );
        canvas.stroke_rect(
            dc_btn_rect.x,
            dc_btn_rect.y,
            dc_btn_rect.w,
            dc_btn_rect.h,
            1,
            if self.direct_connect_open {
                COL_ACCENT_BLUE
            } else {
                COL_CONSOLE_BORDER
            },
        );
        canvas.draw_text_styled(
            dc_btn_rect.x + (dc_btn_rect.w - dctw) / 2,
            dc_btn_rect.y + (dc_btn_rect.h - dcth) / 2,
            dc_label,
            OverlayFont::Outfit,
            14,
            600,
            COL_TEXT_CRISP,
        );
        self.hit_rects
            .push((dc_btn_rect, HitAction::ToggleDirectConnect));
        rx -= 12;

        // Live online counter (`N online · M servers`) on Home or wide ServerList view.
        if self.browser_view == BrowserView::Home || w >= 1540 {
            let stats_text = format!("{total_players} online · {total_servers} servers");
            let (stw, sth) = OverlayCanvas::measure_text(&stats_text, OverlayFont::Outfit, 13, 500);
            let pill_w = stw + 26;
            if rx - pill_w > nav_x + 16 {
                rx -= pill_w;
                canvas.fill_rect(rx, 13, pill_w, 28, COL_BG_SURFACE);
                canvas.stroke_rect(rx, 13, pill_w, 28, 1, COL_CONSOLE_BORDER);
                canvas.fill_rect(rx + 8, 24, 6, 6, COL_STATUS_ONLINE);
                canvas.draw_text_styled(
                    rx + 19,
                    13 + (28 - sth) / 2,
                    &stats_text,
                    OverlayFont::Outfit,
                    13,
                    500,
                    COL_TEXT_MUTED,
                );
                rx -= 12;
            }
        }

        // Center (in Play / Server List view): sleek Search Bar.
        if self.browser_view == BrowserView::ServerList {
            let avail = rx - (nav_x + 16);
            if avail >= 180 {
                let search_w = avail.min(540);
                let search_x = nav_x + 16 + (avail - search_w) / 2;
                let search_rect = HitRect::new(search_x, 10, search_w, 34);
                let search_bg = if search_rect.contains(self.cursor_x, self.cursor_y) {
                    COL_BG_HOVER
                } else {
                    COL_BG_ROW_ALT
                };
                canvas.fill_rect(
                    search_rect.x,
                    search_rect.y,
                    search_rect.w,
                    search_rect.h,
                    search_bg,
                );
                canvas.stroke_rect(
                    search_rect.x,
                    search_rect.y,
                    search_rect.w,
                    search_rect.h,
                    if self.search_focused { 2 } else { 1 },
                    if self.search_focused {
                        COL_ACCENT_BLUE
                    } else {
                        COL_CONSOLE_BORDER
                    },
                );
                let caret_on = self.search_focused
                    && ((self.caret_epoch.elapsed().as_millis() / 500) & 1) == 0;
                let search_display = if self.search_query.is_empty() && !self.search_focused {
                    "Search servers by name, tags, or IP...".to_owned()
                } else if caret_on {
                    format!("{}|", self.search_query)
                } else {
                    self.search_query.clone()
                };
                let search_col = if self.search_query.is_empty() && !self.search_focused {
                    COL_TEXT_MUTED
                } else {
                    COL_TEXT_CRISP
                };
                let (_, sth) =
                    OverlayCanvas::measure_text(&search_display, OverlayFont::Outfit, 14, 500);
                canvas.draw_text_clipped(
                    search_rect.x + 12,
                    search_rect.y + (search_rect.h - sth) / 2,
                    (search_rect.w - 24).max(40),
                    &search_display,
                    OverlayFont::Outfit,
                    14,
                    500,
                    search_col,
                );
                self.hit_rects.push((search_rect, HitAction::FocusSearch));
            }
        }
    }

    fn render_direct_connect_bar(&mut self, canvas: &mut OverlayCanvas, w: i32, y: i32) {
        let bar_h = 52;
        canvas.fill_rect(0, y, w, bar_h, COL_BG_SURFACE);
        canvas.fill_rect(0, y + bar_h - 1, w, 1, COL_CONSOLE_BORDER);

        let inner_w = 1360.min(w - 56).max(600);
        let ix = (w - inner_w) / 2;
        let label = "Direct Connect";
        let (lw, lh) = OverlayCanvas::measure_text(label, OverlayFont::Outfit, 14, 600);
        canvas.draw_text_styled(
            ix,
            y + (bar_h - lh) / 2,
            label,
            OverlayFont::Outfit,
            14,
            600,
            COL_TEXT_CRISP,
        );

        let close_w = 68;
        let conn_w = 112;
        let input_x = ix + lw + 16;
        let input_w = (inner_w - lw - close_w - conn_w - 36).max(180);
        let dc_rect = HitRect::new(input_x, y + 9, input_w, 34);
        let dc_bg = if dc_rect.contains(self.cursor_x, self.cursor_y) {
            COL_BG_HOVER
        } else {
            COL_BG_ROW_ALT
        };
        canvas.fill_rect(dc_rect.x, dc_rect.y, dc_rect.w, dc_rect.h, dc_bg);
        canvas.stroke_rect(
            dc_rect.x,
            dc_rect.y,
            dc_rect.w,
            dc_rect.h,
            if self.direct_connect_focused { 2 } else { 1 },
            if self.direct_connect_focused {
                COL_ACCENT_BLUE
            } else {
                COL_CONSOLE_BORDER
            },
        );
        let caret_on = self.direct_connect_focused
            && ((self.caret_epoch.elapsed().as_millis() / 500) & 1) == 0;
        let dc_display = if self.direct_connect.is_empty() && !self.direct_connect_focused {
            "play.americasm.tech or 127.0.0.1:30120".to_owned()
        } else if caret_on {
            format!("{}|", self.direct_connect)
        } else {
            self.direct_connect.clone()
        };
        let dc_col = if self.direct_connect.is_empty() && !self.direct_connect_focused {
            COL_TEXT_MUTED
        } else {
            COL_TEXT_CRISP
        };
        let (_, dch) = OverlayCanvas::measure_text(&dc_display, OverlayFont::Outfit, 14, 500);
        canvas.draw_text_clipped(
            dc_rect.x + 12,
            dc_rect.y + (dc_rect.h - dch) / 2,
            (dc_rect.w - 24).max(40),
            &dc_display,
            OverlayFont::Outfit,
            14,
            500,
            dc_col,
        );
        self.hit_rects
            .push((dc_rect, HitAction::FocusDirectConnect));

        let conn_rect = HitRect::new(dc_rect.x + dc_rect.w + 10, y + 9, conn_w, 34);
        let conn_bg = if conn_rect.contains(self.cursor_x, self.cursor_y) {
            COL_ACCENT_GREEN_HOVER
        } else {
            COL_ACCENT_GREEN
        };
        canvas.fill_rect(conn_rect.x, conn_rect.y, conn_rect.w, conn_rect.h, conn_bg);
        let (cw, ch) = OverlayCanvas::measure_text("Connect", OverlayFont::Outfit, 14, 600);
        canvas.draw_text_styled(
            conn_rect.x + (conn_rect.w - cw) / 2,
            conn_rect.y + (conn_rect.h - ch) / 2,
            "Connect",
            OverlayFont::Outfit,
            14,
            600,
            COL_TEXT_CRISP,
        );
        self.hit_rects
            .push((conn_rect, HitAction::ClickConnectButton));

        let close_rect = HitRect::new(conn_rect.x + conn_rect.w + 8, y + 9, close_w, 34);
        let close_bg = if close_rect.contains(self.cursor_x, self.cursor_y) {
            COL_BG_HOVER
        } else {
            COL_BG_ROW_ALT
        };
        canvas.fill_rect(
            close_rect.x,
            close_rect.y,
            close_rect.w,
            close_rect.h,
            close_bg,
        );
        canvas.stroke_rect(
            close_rect.x,
            close_rect.y,
            close_rect.w,
            close_rect.h,
            1,
            COL_CONSOLE_BORDER,
        );
        let (clw, clh) = OverlayCanvas::measure_text("Close", OverlayFont::Outfit, 13, 600);
        canvas.draw_text_styled(
            close_rect.x + (close_rect.w - clw) / 2,
            close_rect.y + (close_rect.h - clh) / 2,
            "Close",
            OverlayFont::Outfit,
            13,
            600,
            COL_TEXT_MUTED,
        );
        self.hit_rects
            .push((close_rect, HitAction::ToggleDirectConnect));
    }

    fn render_browser_home(
        &mut self,
        canvas: &mut OverlayCanvas,
        w: i32,
        _h: i32,
        content_y: i32,
        total_servers: usize,
        total_players: usize,
    ) {
        let container_w = 1360.min(w - 48).max(760);
        let cx = (w - container_w) / 2;
        let cy = content_y + 22;
        let col_gap = 20;
        let left_w = (container_w * 68) / 100;
        let right_x = cx + left_w + col_gap;
        let right_w = container_w - left_w - col_gap;

        // ---- Left Column Row 1: 3 Action Cards (Play CTA | Last Connected | Quick Access) ----
        let row1_h = 176;
        let card_gap = 14;
        let usable_row1 = left_w - card_gap * 2;
        let w_play = (usable_row1 * 30) / 100;
        let w_last = (usable_row1 * 39) / 100;
        let w_quick = usable_row1 - w_play - w_last;

        // 1A. Big Play CTA Card (#232C39 with #5B8E1C left accent stripe).
        let play_rect = HitRect::new(cx, cy, w_play, row1_h);
        let play_hov = play_rect.contains(self.cursor_x, self.cursor_y);
        canvas.fill_rect(
            play_rect.x,
            play_rect.y,
            play_rect.w,
            play_rect.h,
            if play_hov {
                COL_BG_HOVER
            } else {
                COL_BG_ROW_ALT
            },
        );
        canvas.stroke_rect(
            play_rect.x,
            play_rect.y,
            play_rect.w,
            play_rect.h,
            1,
            if play_hov {
                COL_ACCENT_BRAND
            } else {
                COL_CONSOLE_BORDER
            },
        );
        canvas.fill_rect(play_rect.x, play_rect.y, 4, play_rect.h, COL_ACCENT_BRAND);
        canvas.draw_text_styled(
            play_rect.x + 18,
            play_rect.y + 18,
            "Play",
            OverlayFont::Outfit,
            24,
            700,
            COL_TEXT_CRISP,
        );
        let srv_sub = format!(
            "Browse {} {}",
            total_servers,
            if total_servers == 1 {
                "server"
            } else {
                "servers"
            }
        );
        canvas.draw_text_clipped(
            play_rect.x + 18,
            play_rect.y + 52,
            play_rect.w - 30,
            &srv_sub,
            OverlayFont::Outfit,
            14,
            500,
            COL_TEXT_MUTED,
        );
        let online_sub = format!("{total_players} players online");
        canvas.draw_text_clipped(
            play_rect.x + 18,
            play_rect.y + 74,
            play_rect.w - 30,
            &online_sub,
            OverlayFont::Outfit,
            13,
            600,
            COL_STATUS_ONLINE,
        );
        let play_cta_rect = HitRect::new(
            play_rect.x + 18,
            play_rect.y + play_rect.h - 46,
            (play_rect.w - 36).max(90),
            32,
        );
        canvas.fill_rect(
            play_cta_rect.x,
            play_cta_rect.y,
            play_cta_rect.w,
            play_cta_rect.h,
            if play_hov {
                COL_ACCENT_GREEN_HOVER
            } else {
                COL_ACCENT_GREEN
            },
        );
        let (pcw, pch) =
            OverlayCanvas::measure_text("Browse Servers", OverlayFont::Outfit, 14, 600);
        canvas.draw_text_styled(
            play_cta_rect.x + (play_cta_rect.w - pcw) / 2,
            play_cta_rect.y + (play_cta_rect.h - pch) / 2,
            "Browse Servers",
            OverlayFont::Outfit,
            14,
            600,
            COL_TEXT_CRISP,
        );
        self.hit_rects
            .push((play_rect, HitAction::SelectTab(BrowserTab::All)));

        // 1B. Last Connected Card (or inline Direct Connect CTA when no history yet).
        let last_x = cx + w_play + card_gap;
        let last_rect = HitRect::new(last_x, cy, w_last, row1_h);
        canvas.fill_rect(
            last_rect.x,
            last_rect.y,
            last_rect.w,
            last_rect.h,
            COL_BG_SURFACE,
        );
        canvas.stroke_rect(
            last_rect.x,
            last_rect.y,
            last_rect.w,
            last_rect.h,
            1,
            COL_CONSOLE_BORDER,
        );
        canvas.draw_text_styled(
            last_rect.x + 16,
            last_rect.y + 14,
            "LAST CONNECTED",
            OverlayFont::Outfit,
            12,
            700,
            COL_TEXT_MUTED,
        );

        let last_recent = self.browser_store.recent_history(1).into_iter().next();
        if let Some(saved) = last_recent {
            let norm_ep = normalize_server_endpoint(&saved.endpoint).to_ascii_lowercase();
            let live_match = self
                .servers
                .iter()
                .find(|s| normalize_server_endpoint(&s.endpoint).eq_ignore_ascii_case(&norm_ep));
            let display_name = live_match
                .map(|s| s.name.as_str())
                .filter(|n| !n.trim().is_empty())
                .unwrap_or(if saved.name.trim().is_empty() {
                    saved.endpoint.as_str()
                } else {
                    saved.name.as_str()
                });
            let players_str = live_match.map_or_else(
                || format!("0/{}", saved.profile.default_max_players()),
                |s| format!("{}/{}", s.players, s.max_players),
            );
            let ping_opt = self.server_pings.get(&norm_ep).copied();
            let (ping_str, ping_col) = format_ping_badge(ping_opt);

            canvas.draw_text_clipped(
                last_rect.x + 16,
                last_rect.y + 38,
                last_rect.w - 32,
                display_name,
                OverlayFont::Outfit,
                17,
                600,
                COL_TEXT_CRISP,
            );
            canvas.draw_text_clipped(
                last_rect.x + 16,
                last_rect.y + 64,
                last_rect.w - 32,
                &saved.endpoint,
                OverlayFont::Consolas,
                12,
                400,
                COL_TEXT_MUTED,
            );

            // Players & Ping badges.
            let p_label = format!("{players_str} players");
            canvas.draw_text_styled(
                last_rect.x + 16,
                last_rect.y + 92,
                &p_label,
                OverlayFont::Outfit,
                13,
                500,
                COL_TEXT_PRIMARY,
            );
            let (pw, _) = OverlayCanvas::measure_text(&p_label, OverlayFont::Outfit, 13, 500);
            canvas.draw_text_styled(
                last_rect.x + 28 + pw,
                last_rect.y + 92,
                &ping_str,
                OverlayFont::Outfit,
                13,
                600,
                ping_col,
            );

            // Bottom buttons: Favorite toggle + 1-click green Connect.
            let btn_y = last_rect.y + last_rect.h - 46;
            let fav_rect = HitRect::new(last_rect.x + 16, btn_y, 38, 32);
            let is_fav = self.favorites.contains(&norm_ep)
                || self
                    .favorites
                    .contains(&saved.endpoint.to_ascii_lowercase());
            let fav_hov = fav_rect.contains(self.cursor_x, self.cursor_y);
            canvas.fill_rect(
                fav_rect.x,
                fav_rect.y,
                fav_rect.w,
                fav_rect.h,
                if fav_hov {
                    COL_BG_HOVER
                } else {
                    COL_BG_ROW_ALT
                },
            );
            canvas.stroke_rect(
                fav_rect.x,
                fav_rect.y,
                fav_rect.w,
                fav_rect.h,
                1,
                COL_CONSOLE_BORDER,
            );
            canvas.draw_text_styled(
                fav_rect.x + 8,
                fav_rect.y + 8,
                if is_fav { "[*]" } else { "[ ]" },
                OverlayFont::Consolas,
                12,
                700,
                if is_fav {
                    COL_HEALTH_MID
                } else {
                    COL_TEXT_MUTED
                },
            );
            self.hit_rects
                .push((fav_rect, HitAction::ToggleFavoriteLastRecent));

            let conn_rect = HitRect::new(
                fav_rect.x + fav_rect.w + 10,
                btn_y,
                (last_rect.w - 32 - fav_rect.w - 10).max(90),
                32,
            );
            let conn_hov = conn_rect.contains(self.cursor_x, self.cursor_y);
            canvas.fill_rect(
                conn_rect.x,
                conn_rect.y,
                conn_rect.w,
                conn_rect.h,
                if conn_hov {
                    COL_ACCENT_GREEN_HOVER
                } else {
                    COL_ACCENT_GREEN
                },
            );
            let (cw, ch) = OverlayCanvas::measure_text("Connect", OverlayFont::Outfit, 14, 600);
            canvas.draw_text_styled(
                conn_rect.x + (conn_rect.w - cw) / 2,
                conn_rect.y + (conn_rect.h - ch) / 2,
                "Connect",
                OverlayFont::Outfit,
                14,
                600,
                COL_TEXT_CRISP,
            );
            self.hit_rects
                .push((conn_rect, HitAction::ConnectLastRecent));
        } else {
            // No recent server yet -> inline Direct Connect input + green Connect CTA!
            canvas.draw_text_clipped(
                last_rect.x + 16,
                last_rect.y + 38,
                last_rect.w - 32,
                "Connect directly by hostname or IP",
                OverlayFont::Outfit,
                13,
                500,
                COL_TEXT_MUTED,
            );
            let dc_rect = HitRect::new(last_rect.x + 16, last_rect.y + 66, last_rect.w - 32, 34);
            let dc_bg = if dc_rect.contains(self.cursor_x, self.cursor_y) {
                COL_BG_HOVER
            } else {
                COL_BG_ROW_ALT
            };
            canvas.fill_rect(dc_rect.x, dc_rect.y, dc_rect.w, dc_rect.h, dc_bg);
            canvas.stroke_rect(
                dc_rect.x,
                dc_rect.y,
                dc_rect.w,
                dc_rect.h,
                if self.direct_connect_focused { 2 } else { 1 },
                if self.direct_connect_focused {
                    COL_ACCENT_BLUE
                } else {
                    COL_CONSOLE_BORDER
                },
            );
            let caret_on = self.direct_connect_focused
                && ((self.caret_epoch.elapsed().as_millis() / 500) & 1) == 0;
            let dc_display = if self.direct_connect.is_empty() && !self.direct_connect_focused {
                "play.americasm.tech".to_owned()
            } else if caret_on {
                format!("{}|", self.direct_connect)
            } else {
                self.direct_connect.clone()
            };
            let dc_col = if self.direct_connect.is_empty() && !self.direct_connect_focused {
                COL_TEXT_MUTED
            } else {
                COL_TEXT_CRISP
            };
            let (_, dch) = OverlayCanvas::measure_text(&dc_display, OverlayFont::Outfit, 14, 500);
            canvas.draw_text_clipped(
                dc_rect.x + 10,
                dc_rect.y + (dc_rect.h - dch) / 2,
                (dc_rect.w - 20).max(40),
                &dc_display,
                OverlayFont::Outfit,
                14,
                500,
                dc_col,
            );
            self.hit_rects
                .push((dc_rect, HitAction::FocusDirectConnect));

            let conn_rect = HitRect::new(
                last_rect.x + 16,
                last_rect.y + last_rect.h - 46,
                last_rect.w - 32,
                32,
            );
            let conn_hov = conn_rect.contains(self.cursor_x, self.cursor_y);
            canvas.fill_rect(
                conn_rect.x,
                conn_rect.y,
                conn_rect.w,
                conn_rect.h,
                if conn_hov {
                    COL_ACCENT_GREEN_HOVER
                } else {
                    COL_ACCENT_GREEN
                },
            );
            let (cw, ch) =
                OverlayCanvas::measure_text("Direct Connect", OverlayFont::Outfit, 14, 600);
            canvas.draw_text_styled(
                conn_rect.x + (conn_rect.w - cw) / 2,
                conn_rect.y + (conn_rect.h - ch) / 2,
                "Direct Connect",
                OverlayFont::Outfit,
                14,
                600,
                COL_TEXT_CRISP,
            );
            self.hit_rects
                .push((conn_rect, HitAction::ClickConnectButton));
        }

        // 1C. Quick Access Stack Card.
        let quick_x = last_x + w_last + card_gap;
        let quick_rect = HitRect::new(quick_x, cy, w_quick, row1_h);
        canvas.fill_rect(
            quick_rect.x,
            quick_rect.y,
            quick_rect.w,
            quick_rect.h,
            COL_BG_SURFACE,
        );
        canvas.stroke_rect(
            quick_rect.x,
            quick_rect.y,
            quick_rect.w,
            quick_rect.h,
            1,
            COL_CONSOLE_BORDER,
        );
        canvas.draw_text_styled(
            quick_rect.x + 14,
            quick_rect.y + 14,
            "QUICK ACCESS",
            OverlayFont::Outfit,
            12,
            700,
            COL_TEXT_MUTED,
        );

        let fav_count = self
            .browser_store
            .favorites()
            .len()
            .max(self.favorites.len());
        let recent_count = self.browser_store.recent_history(32).len();
        let wl_count = self.servers.iter().filter(|s| s.is_whitelisted()).count();
        let quick_rows: [(String, HitAction); 4] = [
            ("Direct Connect".to_owned(), HitAction::FocusDirectConnect),
            (
                format!("Favorites ({fav_count})"),
                HitAction::SelectTab(BrowserTab::Favorites),
            ),
            (
                format!("History ({recent_count})"),
                HitAction::SelectTab(BrowserTab::Recent),
            ),
            (
                format!("Whitelisted ({wl_count})"),
                HitAction::SelectTab(BrowserTab::Whitelisted),
            ),
        ];
        let mut qy = quick_rect.y + 38;
        for (label, action) in quick_rows {
            let r = HitRect::new(quick_rect.x + 12, qy, quick_rect.w - 24, 28);
            let hov = r.contains(self.cursor_x, self.cursor_y);
            canvas.fill_rect(
                r.x,
                r.y,
                r.w,
                r.h,
                if hov { COL_BG_HOVER } else { COL_BG_ROW_ALT },
            );
            let (_, th) = OverlayCanvas::measure_text(&label, OverlayFont::Outfit, 13, 500);
            canvas.draw_text_clipped(
                r.x + 10,
                r.y + (r.h - th) / 2,
                r.w - 20,
                &label,
                OverlayFont::Outfit,
                13,
                500,
                if hov {
                    COL_TEXT_CRISP
                } else {
                    COL_TEXT_PRIMARY
                },
            );
            self.hit_rects.push((r, action));
            qy += 32;
        }

        // ---- Left Column Row 2: Featured / Top Server Spotlight Card ----
        let row2_y = cy + row1_h + 16;
        let row2_h = 196;
        canvas.fill_rect(cx, row2_y, left_w, row2_h, COL_BG_SURFACE);
        canvas.stroke_rect(cx, row2_y, left_w, row2_h, 1, COL_CONSOLE_BORDER);
        canvas.fill_rect(cx, row2_y, left_w, 3, COL_ACCENT_BLUE);

        canvas.draw_text_styled(
            cx + 18,
            row2_y + 14,
            "FEATURED SERVER",
            OverlayFont::Outfit,
            12,
            700,
            COL_TEXT_MUTED,
        );

        let visible = self.visible_servers();
        let featured = visible
            .iter()
            .enumerate()
            .max_by(|(ia, a), (ib, b)| a.players.cmp(&b.players).then_with(|| ib.cmp(ia)));

        if let Some((featured_idx, srv)) = featured {
            canvas.fill_rect(cx + 136, row2_y + 17, 7, 7, COL_STATUS_ONLINE);
            canvas.draw_text_styled(
                cx + 148,
                row2_y + 14,
                "LIVE DIRECTORY",
                OverlayFont::Outfit,
                12,
                600,
                COL_STATUS_ONLINE,
            );

            // Large 54x54 monogram emblem badge on left.
            let badge_x = cx + 18;
            let badge_y = row2_y + 44;
            draw_server_monogram(canvas, badge_x, badge_y, 54, &srv.name);

            let info_x = badge_x + 70;
            let display_name = if srv.name.trim().is_empty() {
                "Unnamed Server"
            } else {
                &srv.name
            };
            canvas.draw_text_clipped(
                info_x,
                badge_y,
                (left_w - 110).max(120),
                display_name,
                OverlayFont::Outfit,
                20,
                700,
                COL_TEXT_CRISP,
            );
            canvas.draw_text_clipped(
                info_x,
                badge_y + 28,
                (left_w - 110).max(120),
                &srv.endpoint,
                OverlayFont::Consolas,
                12,
                400,
                COL_TEXT_MUTED,
            );

            // Tag pills row (`roleplay`, `onesync`, `LMP3`, `public`/`whitelisted`).
            let mut tags: Vec<String> = srv
                .tags
                .iter()
                .filter(|t| !t.trim().is_empty())
                .take(4)
                .cloned()
                .collect();
            let access_tag = if srv.tags.iter().any(|t| t.eq_ignore_ascii_case("lan")) {
                "lan"
            } else if srv.is_whitelisted() {
                "whitelisted"
            } else {
                "public"
            };
            if !tags.iter().any(|t| t.eq_ignore_ascii_case(access_tag)) {
                tags.push(access_tag.to_owned());
            }
            if !tags.iter().any(|t| t.eq_ignore_ascii_case("lmp3")) {
                tags.push("LMP3".to_owned());
            }
            let mut tx = info_x;
            let ty = badge_y + 54;
            let max_tx = cx + left_w - 20;
            for tag in &tags {
                let (tw, th) = OverlayCanvas::measure_text(tag, OverlayFont::Outfit, 12, 600);
                let pw = tw + 16;
                if tx + pw > max_tx {
                    break;
                }
                canvas.fill_rect(tx, ty, pw, 22, COL_TAG_BG);
                canvas.stroke_rect(tx, ty, pw, 22, 1, COL_CONSOLE_BORDER);
                canvas.draw_text_styled(
                    tx + 8,
                    ty + (22 - th) / 2,
                    tag,
                    OverlayFont::Outfit,
                    12,
                    600,
                    COL_TAG_TEXT,
                );
                tx += pw + 6;
            }

            // Bottom action strip inside Spotlight Card: players + ping + Favorite + Connect.
            let bar_y = row2_y + row2_h - 48;
            canvas.fill_rect(cx + 18, bar_y - 10, left_w - 36, 1, COL_CONSOLE_BORDER);

            let players_str = format!("{}/{} players online", srv.players, srv.max_players);
            canvas.draw_text_styled(
                cx + 18,
                bar_y + 7,
                &players_str,
                OverlayFont::Outfit,
                14,
                600,
                COL_TEXT_CRISP,
            );
            let (pw, _) = OverlayCanvas::measure_text(&players_str, OverlayFont::Outfit, 14, 600);
            let norm_key = normalize_server_endpoint(&srv.endpoint).to_ascii_lowercase();
            let (ping_str, ping_col) = format_ping_badge(self.server_pings.get(&norm_key).copied());
            canvas.draw_text_styled(
                cx + 34 + pw,
                bar_y + 7,
                &ping_str,
                OverlayFont::Outfit,
                14,
                600,
                ping_col,
            );

            // Green 1-click Connect button on bottom-right.
            let conn_rect = HitRect::new(cx + left_w - 148, bar_y, 130, 34);
            let conn_hov = conn_rect.contains(self.cursor_x, self.cursor_y);
            canvas.fill_rect(
                conn_rect.x,
                conn_rect.y,
                conn_rect.w,
                conn_rect.h,
                if conn_hov {
                    COL_ACCENT_GREEN_HOVER
                } else {
                    COL_ACCENT_GREEN
                },
            );
            let (cw, ch) = OverlayCanvas::measure_text("Connect", OverlayFont::Outfit, 14, 600);
            canvas.draw_text_styled(
                conn_rect.x + (conn_rect.w - cw) / 2,
                conn_rect.y + (conn_rect.h - ch) / 2,
                "Connect",
                OverlayFont::Outfit,
                14,
                600,
                COL_TEXT_CRISP,
            );
            self.hit_rects
                .push((conn_rect, HitAction::ConnectServerRow(featured_idx)));

            // Favorite toggle button left of Connect.
            let is_fav = self.favorites.contains(&norm_key)
                || self.favorites.contains(&srv.endpoint.to_ascii_lowercase());
            let fav_rect = HitRect::new(conn_rect.x - 48, bar_y, 38, 34);
            let fav_hov = fav_rect.contains(self.cursor_x, self.cursor_y);
            canvas.fill_rect(
                fav_rect.x,
                fav_rect.y,
                fav_rect.w,
                fav_rect.h,
                if fav_hov {
                    COL_BG_HOVER
                } else {
                    COL_BG_ROW_ALT
                },
            );
            canvas.stroke_rect(
                fav_rect.x,
                fav_rect.y,
                fav_rect.w,
                fav_rect.h,
                1,
                COL_CONSOLE_BORDER,
            );
            canvas.draw_text_styled(
                fav_rect.x + 8,
                fav_rect.y + 9,
                if is_fav { "[*]" } else { "[ ]" },
                OverlayFont::Consolas,
                12,
                700,
                if is_fav {
                    COL_HEALTH_MID
                } else {
                    COL_TEXT_MUTED
                },
            );
            self.hit_rects
                .push((fav_rect, HitAction::ToggleFavoriteRow(featured_idx)));
        } else {
            let msg = self
                .status_banner
                .as_deref()
                .unwrap_or("No live servers online yet - use Direct Connect or click Refresh");
            canvas.draw_text_clipped(
                cx + 18,
                row2_y + 62,
                left_w - 36,
                msg,
                OverlayFont::Outfit,
                15,
                500,
                COL_TEXT_MUTED,
            );
            canvas.draw_text_clipped(
                cx + 18,
                row2_y + 92,
                left_w - 36,
                "Click Play to inspect the full server catalog or click Refresh to query masterlist + LAN.",
                OverlayFont::Outfit,
                13,
                500,
                COL_TEXT_MUTED,
            );
        }

        // ---- Left Column Row 3: Compact Action Bar ----
        let row3_y = row2_y + row2_h + 16;
        let row3_h = 54;
        canvas.fill_rect(cx, row3_y, left_w, row3_h, COL_BG_SURFACE);
        canvas.stroke_rect(cx, row3_y, left_w, row3_h, 1, COL_CONSOLE_BORDER);
        canvas.draw_text_styled(
            cx + 18,
            row3_y + 9,
            "Create a Server",
            OverlayFont::Outfit,
            14,
            600,
            COL_TEXT_CRISP,
        );
        canvas.draw_text_clipped(
            cx + 18,
            row3_y + 29,
            (left_w - 230).max(120),
            "Run americasm-server --init to launch a dedicated LMP3 server",
            OverlayFont::Outfit,
            12,
            500,
            COL_TEXT_MUTED,
        );

        let diag_rect = HitRect::new(cx + left_w - 200, row3_y + 11, 184, 32);
        let diag_hov = diag_rect.contains(self.cursor_x, self.cursor_y);
        canvas.fill_rect(
            diag_rect.x,
            diag_rect.y,
            diag_rect.w,
            diag_rect.h,
            if diag_hov {
                COL_BG_HOVER
            } else {
                COL_BG_ROW_ALT
            },
        );
        canvas.stroke_rect(
            diag_rect.x,
            diag_rect.y,
            diag_rect.w,
            diag_rect.h,
            1,
            COL_CONSOLE_BORDER,
        );
        let (dw, dh) =
            OverlayCanvas::measure_text("Export Diagnostics (F8)", OverlayFont::Outfit, 13, 600);
        canvas.draw_text_styled(
            diag_rect.x + (diag_rect.w - dw) / 2,
            diag_rect.y + (diag_rect.h - dh) / 2,
            "Export Diagnostics (F8)",
            OverlayFont::Outfit,
            13,
            600,
            COL_TEXT_CRISP,
        );
        self.hit_rects
            .push((diag_rect, HitAction::ClickExportDiagnostics));

        // ---- Right Rail: AmericasM Updates Feed ----
        canvas.draw_text_styled(
            right_x,
            cy + 2,
            "AMERICASM UPDATES",
            OverlayFont::Outfit,
            12,
            700,
            COL_TEXT_MUTED,
        );

        let updates: [(&str, &str, &str, [u8; 4]); 3] = [
            (
                concat!(
                    "AmericasM v",
                    env!("CARGO_PKG_VERSION"),
                    " - OneSync & LMP3"
                ),
                "Encrypted LMP3 AEAD transport, spatial Voice v2 DSP, and smooth entity sync.",
                "PLATFORM",
                COL_ACCENT_BRAND,
            ),
            (
                "Save-Free Isolated Multiplayer",
                "Zero touches to Singleplayer saves or settings. Dedicated isolated data-mp storage.",
                "SAFETY",
                COL_ACCENT_BLUE,
            ),
            (
                "Host Your Own Dedicated Server",
                "Run americasm-server --init for Lua scripting, hot-reload VFS, and NUI.",
                "CREATORS",
                COL_STATUS_ONLINE,
            ),
        ];
        let mut uy = cy + 24;
        let card_h = 114;
        for (title, body, badge, accent) in updates {
            canvas.fill_rect(right_x, uy, right_w, card_h, COL_BG_SURFACE);
            canvas.stroke_rect(right_x, uy, right_w, card_h, 1, COL_CONSOLE_BORDER);
            canvas.fill_rect(right_x, uy, 3, card_h, accent);

            canvas.draw_text_styled(
                right_x + 14,
                uy + 12,
                badge,
                OverlayFont::Outfit,
                11,
                700,
                accent,
            );
            canvas.draw_text_clipped(
                right_x + 14,
                uy + 30,
                right_w - 26,
                title,
                OverlayFont::Outfit,
                15,
                600,
                COL_TEXT_CRISP,
            );
            draw_wrapped_two_lines(
                canvas,
                right_x + 14,
                uy + 56,
                right_w - 26,
                body,
                13,
                COL_TEXT_MUTED,
            );
            uy += card_h + 12;
        }

        // Version badge at bottom-right of rail.
        let ver_label = concat!("v", env!("CARGO_PKG_VERSION"), " · LMP3 AEAD");
        let (vw, vh) = OverlayCanvas::measure_text(ver_label, OverlayFont::Consolas, 12, 600);
        let badge_w = vw + 20;
        let badge_x = right_x + right_w - badge_w;
        let badge_y = uy + 4;
        canvas.fill_rect(badge_x, badge_y, badge_w, 26, COL_BG_ROW_ALT);
        canvas.stroke_rect(badge_x, badge_y, badge_w, 26, 1, COL_CONSOLE_BORDER);
        canvas.draw_text_styled(
            badge_x + 10,
            badge_y + (26 - vh) / 2,
            ver_label,
            OverlayFont::Consolas,
            12,
            600,
            COL_TEXT_MUTED,
        );
    }

    fn render_browser_server_list(
        &mut self,
        canvas: &mut OverlayCanvas,
        w: i32,
        h: i32,
        content_y: i32,
        total_players: usize,
    ) {
        let margin = 28;
        let list_x = margin;
        let list_w = (w - margin * 2).max(400);

        // Compact sub-toolbar: Scope pills on left | Filter chips + live count on right.
        let toolbar_y = content_y + 14;
        let mut pill_x = list_x;
        for (tab, label) in [
            (BrowserTab::All, "All"),
            (BrowserTab::Public, "Public"),
            (BrowserTab::Whitelisted, "Whitelisted"),
            (BrowserTab::Favorites, "Favorites"),
            (BrowserTab::Recent, "History"),
        ] {
            let (tw, th) = OverlayCanvas::measure_text(label, OverlayFont::Outfit, 13, 600);
            let pw = tw + 22;
            let rect = HitRect::new(pill_x, toolbar_y, pw, 30);
            let active = self.tab == tab;
            let hov = rect.contains(self.cursor_x, self.cursor_y);
            canvas.fill_rect(
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                if active {
                    COL_PILL_ACTIVE_BG
                } else if hov {
                    COL_BG_HOVER
                } else {
                    COL_BG_SURFACE
                },
            );
            canvas.stroke_rect(
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                1,
                if active {
                    COL_ACCENT_BLUE
                } else {
                    COL_CONSOLE_BORDER
                },
            );
            canvas.draw_text_styled(
                rect.x + (rect.w - tw) / 2,
                rect.y + (rect.h - th) / 2,
                label,
                OverlayFont::Outfit,
                13,
                600,
                if active || hov {
                    COL_TEXT_CRISP
                } else {
                    COL_TEXT_MUTED
                },
            );
            self.hit_rects.push((rect, HitAction::SelectTab(tab)));
            pill_x += pw + 8;
        }

        // Right-aligned filter chips: Hide Empty · Hide Full.
        let mut fx = list_x + list_w;
        for (active, label, action) in [
            (self.hide_empty, "Hide Empty", HitAction::ToggleHideEmpty),
            (self.hide_full, "Hide Full", HitAction::ToggleHideFull),
        ] {
            let chip_text = if active {
                format!("[x] {label}")
            } else {
                label.to_owned()
            };
            let (tw, th) = OverlayCanvas::measure_text(&chip_text, OverlayFont::Outfit, 13, 600);
            let cw = tw + 20;
            fx -= cw;
            let rect = HitRect::new(fx, toolbar_y, cw, 30);
            let hov = rect.contains(self.cursor_x, self.cursor_y);
            canvas.fill_rect(
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                if active {
                    COL_PILL_ACTIVE_BG
                } else if hov {
                    COL_BG_HOVER
                } else {
                    COL_BG_SURFACE
                },
            );
            canvas.stroke_rect(
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                1,
                if active {
                    COL_ACCENT_BLUE
                } else {
                    COL_CONSOLE_BORDER
                },
            );
            canvas.draw_text_styled(
                rect.x + (rect.w - tw) / 2,
                rect.y + (rect.h - th) / 2,
                &chip_text,
                OverlayFont::Outfit,
                13,
                600,
                if active || hov {
                    COL_TEXT_CRISP
                } else {
                    COL_TEXT_MUTED
                },
            );
            self.hit_rects.push((rect, action));
            fx -= 8;
        }

        let visible = self.visible_servers();
        let count_text = format!("{} servers · {} online", visible.len(), total_players);
        let (ctw, cth) = OverlayCanvas::measure_text(&count_text, OverlayFont::Outfit, 13, 500);
        if fx - ctw - 14 > pill_x {
            canvas.draw_text_styled(
                fx - ctw - 10,
                toolbar_y + (30 - cth) / 2,
                &count_text,
                OverlayFont::Outfit,
                13,
                500,
                COL_TEXT_MUTED,
            );
        }

        // Table header: Server | Tags | Ping | Players | Fav.
        let list_y = toolbar_y + 40;
        let hdr_h = 34;
        canvas.fill_rect(list_x, list_y, list_w, hdr_h, COL_BG_SURFACE);
        canvas.stroke_rect(list_x, list_y, list_w, hdr_h, 1, COL_CONSOLE_BORDER);
        let (_, hdr_th) = OverlayCanvas::measure_text("Server", OverlayFont::Outfit, 13, 600);
        let hdr_ty = list_y + (hdr_h - hdr_th) / 2;

        let col_fav_x = list_x + list_w - 50;
        let col_players_x = list_x + list_w - 148;
        let col_ping_x = list_x + list_w - 236;
        let col_tags_right = col_ping_x - 20;

        canvas.draw_text_styled(
            list_x + 16,
            hdr_ty,
            "Server",
            OverlayFont::Outfit,
            13,
            600,
            COL_TEXT_MUTED,
        );
        let (tags_hdr_w, _) = OverlayCanvas::measure_text("Tags", OverlayFont::Outfit, 13, 600);
        canvas.draw_text_styled(
            (col_tags_right - tags_hdr_w).max(list_x + 260),
            hdr_ty,
            "Tags",
            OverlayFont::Outfit,
            13,
            600,
            COL_TEXT_MUTED,
        );
        canvas.draw_text_styled(
            col_ping_x,
            hdr_ty,
            "Ping",
            OverlayFont::Outfit,
            13,
            600,
            COL_TEXT_MUTED,
        );
        canvas.draw_text_styled(
            col_players_x,
            hdr_ty,
            "Players",
            OverlayFont::Outfit,
            13,
            600,
            COL_TEXT_MUTED,
        );
        canvas.draw_text_styled(
            col_fav_x + 6,
            hdr_ty,
            "Fav",
            OverlayFont::Outfit,
            13,
            600,
            COL_TEXT_MUTED,
        );

        let row_h = 44;
        let max_rows = ((h - 32 - (list_y + hdr_h)) / row_h).max(1) as usize;

        if visible.is_empty() {
            let msg = self
                .status_banner
                .as_deref()
                .unwrap_or("No matching servers found - adjust filters, use + Direct Connect, or click Refresh");
            canvas.fill_rect(list_x, list_y + hdr_h, list_w, 64, COL_BG_SURFACE);
            canvas.stroke_rect(list_x, list_y + hdr_h, list_w, 64, 1, COL_CONSOLE_BORDER);
            canvas.draw_text_clipped(
                list_x + 18,
                list_y + hdr_h + 22,
                (list_w - 36).max(60),
                msg,
                OverlayFont::Outfit,
                15,
                500,
                COL_TEXT_MUTED,
            );
            return;
        }

        let (_, name_th) = OverlayCanvas::measure_text("Ag", OverlayFont::Outfit, 15, 600);
        let (_, meta_th) = OverlayCanvas::measure_text("Ag", OverlayFont::Outfit, 14, 500);
        for (slot, srv) in visible
            .iter()
            .enumerate()
            .skip(self.scroll_offset)
            .take(max_rows)
        {
            let ry = list_y + hdr_h + ((slot - self.scroll_offset) as i32) * row_h;
            let row_rect = HitRect::new(list_x, ry, list_w, row_h);
            let is_sel = self.selected_row == Some(slot);
            let is_hov = row_rect.contains(self.cursor_x, self.cursor_y);
            let bg = if is_sel || is_hov {
                COL_BG_ROW_ALT
            } else if slot % 2 == 0 {
                COL_BG_SURFACE
            } else {
                COL_BG_APP
            };
            canvas.fill_rect(row_rect.x, row_rect.y, row_rect.w, row_rect.h, bg);
            canvas.fill_rect(
                row_rect.x,
                row_rect.y + row_rect.h - 1,
                row_rect.w,
                1,
                COL_CONSOLE_BORDER,
            );
            if is_sel {
                canvas.fill_rect(row_rect.x, row_rect.y, 3, row_rect.h, COL_ACCENT_BLUE);
            }

            // Monogram server icon badge on the left (28x28).
            draw_server_monogram(canvas, row_rect.x + 14, row_rect.y + 8, 28, &srv.name);

            // Right-aligned dark-blue/slate pill tags (computed first so server name clips cleanly).
            let mut tags: Vec<&str> = srv
                .tags
                .iter()
                .map(String::as_str)
                .filter(|t| !t.trim().is_empty())
                .take(3)
                .collect();
            let access_tag = if srv.tags.iter().any(|t| t.eq_ignore_ascii_case("lan")) {
                "lan"
            } else if srv.is_whitelisted() {
                "whitelisted"
            } else {
                "public"
            };
            if !tags.iter().any(|t| t.eq_ignore_ascii_case(access_tag)) {
                tags.push(access_tag);
            }

            let min_name_end = row_rect.x + 280;
            let mut tag_right = col_tags_right;
            for tag in tags.iter().rev() {
                let (tw, th) = OverlayCanvas::measure_text(tag, OverlayFont::Outfit, 12, 600);
                let pw = tw + 14;
                if tag_right - pw < min_name_end {
                    break;
                }
                let px = tag_right - pw;
                let py = row_rect.y + (row_rect.h - 22) / 2;
                canvas.fill_rect(px, py, pw, 22, COL_TAG_BG);
                canvas.stroke_rect(px, py, pw, 22, 1, COL_CONSOLE_BORDER);
                canvas.draw_text_styled(
                    px + 7,
                    py + (22 - th) / 2,
                    tag,
                    OverlayFont::Outfit,
                    12,
                    600,
                    COL_TAG_TEXT,
                );
                tag_right = px - 6;
            }

            // Bold server name + subtle endpoint subtitle.
            let display_name = if srv.name.trim().is_empty() {
                "Unnamed Server"
            } else {
                &srv.name
            };
            let name_max_w = (tag_right - (row_rect.x + 54) - 12).max(120);
            canvas.draw_text_clipped(
                row_rect.x + 54,
                row_rect.y + 6,
                name_max_w,
                display_name,
                OverlayFont::Outfit,
                15,
                600,
                COL_TEXT_CRISP,
            );
            canvas.draw_text_clipped(
                row_rect.x + 54,
                row_rect.y + 6 + name_th + 1,
                name_max_w,
                &srv.endpoint,
                OverlayFont::Consolas,
                11,
                400,
                COL_TEXT_MUTED,
            );

            // Color-coded ping (`<=60ms` green, `<=140ms` amber, `>140ms` red).
            let norm_key = normalize_server_endpoint(&srv.endpoint).to_ascii_lowercase();
            let (ping_str, ping_col) = format_ping_badge(self.server_pings.get(&norm_key).copied());
            let row_ty = row_rect.y + (row_rect.h - meta_th) / 2;
            canvas.draw_text_styled(
                col_ping_x,
                row_ty,
                &ping_str,
                OverlayFont::Outfit,
                14,
                600,
                ping_col,
            );

            // Players count.
            let players_str = format!("{}/{}", srv.players, srv.max_players);
            canvas.draw_text_styled(
                col_players_x,
                row_ty,
                &players_str,
                OverlayFont::Outfit,
                14,
                600,
                COL_TEXT_CRISP,
            );

            // Favorite star toggle.
            let is_fav = self.favorites.contains(&norm_key)
                || self.favorites.contains(&srv.endpoint.to_ascii_lowercase());
            let fav_rect = HitRect::new(col_fav_x, row_rect.y + 9, 36, 26);
            let fav_bg = if fav_rect.contains(self.cursor_x, self.cursor_y) {
                COL_BG_HOVER
            } else {
                bg
            };
            canvas.fill_rect(fav_rect.x, fav_rect.y, fav_rect.w, fav_rect.h, fav_bg);
            canvas.draw_text_styled(
                fav_rect.x + 7,
                fav_rect.y + 6,
                if is_fav { "[*]" } else { "[ ]" },
                OverlayFont::Consolas,
                12,
                700,
                if is_fav {
                    COL_HEALTH_MID
                } else {
                    COL_TEXT_MUTED
                },
            );

            self.hit_rects
                .push((row_rect, HitAction::SelectServerRow(slot)));
            self.hit_rects
                .push((fav_rect, HitAction::ToggleFavoriteRow(slot)));
        }
    }

    fn render_disconnect_modal(&mut self, canvas: &mut OverlayCanvas, w: i32, h: i32) {
        if let Some(card) = self.disconnect_card.clone() {
            let lower = card.reason.to_ascii_lowercase();
            let is_key_mismatch = lower.contains("key mismatch")
                || lower.contains("key changed")
                || lower.contains("mitm");
            let cw = 560.min(w - 40).max(340);
            let ch = if is_key_mismatch { 236 } else { 216 };
            let cx = (w - cw) / 2;
            let cy = (h - ch) / 2;

            canvas.fill_rect(cx, cy, cw, ch, COL_BG_APP);
            canvas.fill_rect(cx, cy, cw, 42, COL_BG_SURFACE);
            canvas.stroke_rect(cx, cy, cw, ch, 2, COL_CONSOLE_BORDER);
            canvas.fill_rect(cx, cy, cw, 3, COL_STATUS_WARN);

            canvas.draw_text_styled(
                cx + 20,
                cy + 12,
                if is_key_mismatch {
                    "Server Identity Key Changed"
                } else {
                    "Disconnected from Server"
                },
                OverlayFont::Outfit,
                17,
                700,
                COL_TEXT_CRISP,
            );
            canvas.draw_text_clipped(
                cx + 20,
                cy + 58,
                cw - 40,
                &card.server_name,
                OverlayFont::Outfit,
                18,
                600,
                COL_TEXT_CRISP,
            );
            if is_key_mismatch {
                canvas.draw_text_clipped(
                    cx + 20,
                    cy + 90,
                    cw - 40,
                    "This server's Ed25519 security key changed since your last visit.",
                    OverlayFont::Outfit,
                    14,
                    500,
                    COL_TEXT_PRIMARY,
                );
                canvas.draw_text_clipped(
                    cx + 20,
                    cy + 114,
                    cw - 40,
                    "Click 'Trust New Key' if this server was reinstalled or restarted cleanly.",
                    OverlayFont::Outfit,
                    13,
                    500,
                    COL_TEXT_MUTED,
                );
            } else {
                canvas.draw_text_clipped(
                    cx + 20,
                    cy + 90,
                    cw - 40,
                    &card.reason,
                    OverlayFont::Outfit,
                    14,
                    500,
                    COL_TEXT_MUTED,
                );
            }

            let btn_y = cy + ch - 54;
            let btn_h = 36;
            let primary_label = if is_key_mismatch {
                "Trust New Key"
            } else {
                "Reconnect"
            };
            let recon_rect = HitRect::new(cx + 20, btn_y, 190, btn_h);
            let recon_bg = if recon_rect.contains(self.cursor_x, self.cursor_y) {
                COL_ACCENT_GREEN_HOVER
            } else {
                COL_ACCENT_GREEN
            };
            canvas.fill_rect(
                recon_rect.x,
                recon_rect.y,
                recon_rect.w,
                recon_rect.h,
                recon_bg,
            );
            let (rw, rh) = OverlayCanvas::measure_text(primary_label, OverlayFont::Outfit, 15, 600);
            canvas.draw_text_styled(
                recon_rect.x + (recon_rect.w - rw) / 2,
                recon_rect.y + (recon_rect.h - rh) / 2,
                primary_label,
                OverlayFont::Outfit,
                15,
                600,
                COL_TEXT_CRISP,
            );

            let back_rect = HitRect::new(cx + cw - 200, btn_y, 180, btn_h);
            let back_bg = if back_rect.contains(self.cursor_x, self.cursor_y) {
                COL_BG_HOVER
            } else {
                COL_BG_ROW_ALT
            };
            canvas.fill_rect(back_rect.x, back_rect.y, back_rect.w, back_rect.h, back_bg);
            canvas.stroke_rect(
                back_rect.x,
                back_rect.y,
                back_rect.w,
                back_rect.h,
                1,
                COL_CONSOLE_BORDER,
            );
            let (bw, bh) =
                OverlayCanvas::measure_text("Back to Browser", OverlayFont::Outfit, 15, 600);
            canvas.draw_text_styled(
                back_rect.x + (back_rect.w - bw) / 2,
                back_rect.y + (back_rect.h - bh) / 2,
                "Back to Browser",
                OverlayFont::Outfit,
                15,
                600,
                COL_TEXT_CRISP,
            );

            // Replace hit_rects so modal captures all clicks cleanly until dismissed.
            self.hit_rects.clear();
            self.hit_rects
                .push((recon_rect, HitAction::ClickReconnectLast));
            self.hit_rects
                .push((back_rect, HitAction::ClickDismissDisconnectCard));
        }
    }

    fn render_loading_screen(&mut self, canvas: &mut OverlayCanvas) {
        let active_theme = self.loading_theme.clone().filter(|t| t.enabled);
        let active_theme = active_theme.as_ref();
        let bg_col = active_theme.map_or(COL_BG_APP, |t| t.bg_rgba);
        let accent_col = active_theme.map_or(COL_ACCENT_BRAND, |t| t.accent_rgba);

        // 100% opaque loading cover (`alpha = 255` on every pixel, 0 gradients!).
        canvas.clear([bg_col[0], bg_col[1], bg_col[2], 0xFF]);

        let w = canvas.width as i32;
        let h = canvas.height as i32;
        let failing = !self.loading_failures.is_empty();
        let has_rules = !failing && active_theme.is_some_and(|t| !t.rules.is_empty());
        let has_tips = active_theme.is_some_and(|t| !t.tips.is_empty());
        let has_subtitle = active_theme.is_some_and(|t| !t.subtitle.is_empty());
        let card_w = if has_rules {
            (w * 2 / 3).clamp(640, 880).min((w - 32).max(420))
        } else {
            (w / 2).clamp(520, 700).min((w - 32).max(420))
        };
        // Top to bottom: header, title, (subtitle), step label, bar, two detail lines, the step
        // list (or the failure panel), (tip), buttons.
        let content_top = if has_subtitle { 98 } else { 80 };
        let steps_top_rel = content_top + 100;
        let steps_h = LoadingStage::ALL.len() as i32 * 22;
        let tip_h = if has_tips { 40 } else { 0 };
        let card_h = (steps_top_rel + steps_h + 12 + tip_h + 34 + 18).min((h - 32).max(320));
        let cx = (w - card_w) / 2;
        let cy = (h - card_h) / 2;

        canvas.fill_rect(cx, cy, card_w, card_h, COL_BG_SURFACE);
        canvas.stroke_rect(cx, cy, card_w, card_h, 1, COL_BORDER);
        // Flat 4px top accent bar (0 gradients!).
        canvas.fill_rect(
            cx,
            cy,
            card_w,
            4,
            if failing { COL_DANGER } else { accent_col },
        );

        canvas.draw_text_styled(
            cx + 24,
            cy + 20,
            "Joining server",
            OverlayFont::Outfit,
            14,
            600,
            COL_TEXT_MUTED,
        );

        // Live elapsed timer on top-right of the connection card.
        let elapsed_secs = self.loading_started_at.map_or(0, |t| t.elapsed().as_secs());
        let elapsed_str = format!("Elapsed {:02}:{:02}", elapsed_secs / 60, elapsed_secs % 60);
        let (ew, _) = OverlayCanvas::measure_text(&elapsed_str, OverlayFont::Consolas, 13, 600);
        canvas.draw_text_styled(
            cx + card_w - ew - 24,
            cy + 21,
            &elapsed_str,
            OverlayFont::Consolas,
            13,
            600,
            COL_TEXT_MUTED,
        );

        let display_title = active_theme
            .filter(|t| !t.title.is_empty())
            .map_or(self.loading_server_name.as_str(), |t| t.title.as_str())
            .to_owned();
        canvas.draw_text_clipped(
            cx + 24,
            cy + 44,
            (card_w - 48).max(0),
            &display_title,
            OverlayFont::Outfit,
            24,
            700,
            COL_TEXT_PRIMARY,
        );
        if let Some(sub) = active_theme
            .filter(|t| !t.subtitle.is_empty())
            .map(|t| t.subtitle.as_str())
        {
            canvas.draw_text_clipped(
                cx + 24,
                cy + 74,
                (card_w - 48).max(0),
                sub,
                OverlayFont::Outfit,
                14,
                500,
                COL_TEXT_MUTED,
            );
        }

        // Current step, in words, with its count while resources load.
        let content_y = cy + content_top;
        let stage_label = self
            .loading_stage
            .label_with_progress(self.loading_resource_synced, self.loading_resource_total);
        canvas.draw_text_clipped(
            cx + 24,
            content_y,
            (card_w - 48).max(0),
            &stage_label,
            OverlayFont::Outfit,
            16,
            600,
            if failing { COL_DANGER } else { COL_ACCENT_BLUE },
        );

        // Flat solid progress bar (0 gradients!).
        let bar_x = cx + 24;
        let bar_y = content_y + 28;
        let bar_w = card_w - 48;
        let bar_h = 16;
        canvas.fill_rect(bar_x, bar_y, bar_w, bar_h, COL_BG_ROW_ALT);
        let pct = self.loading_progress_pct();
        let fill_w = (bar_w * i32::from(pct)) / 100;
        canvas.fill_rect(
            bar_x,
            bar_y,
            fill_w,
            bar_h,
            if failing { COL_DANGER } else { accent_col },
        );

        // What is happening right now, so a long step never looks stuck.
        let (line1, line2) = self.loading_detail_lines();
        if let Some((text, col)) = line1 {
            canvas.draw_text_clipped(
                cx + 24,
                bar_y + 25,
                (card_w - 48).max(0),
                &text,
                OverlayFont::Outfit,
                14,
                600,
                col,
            );
        }
        if let Some((text, col)) = line2 {
            canvas.draw_text_clipped(
                cx + 24,
                bar_y + 46,
                (card_w - 48).max(0),
                &text,
                OverlayFont::Consolas,
                12,
                400,
                col,
            );
        }

        let steps_top_y = cy + steps_top_rel;
        let left_w = if has_rules {
            (card_w - 64) / 2
        } else {
            card_w - 48
        };
        if failing {
            self.render_loading_failures(
                canvas,
                cx + 24,
                steps_top_y - 4,
                card_w - 48,
                steps_h + 4,
            );
        } else {
            // Step list: done, current, still to come.
            let cur_idx = self.loading_stage.step_index();
            for (i, st) in LoadingStage::ALL.iter().enumerate() {
                let sy = steps_top_y + (i as i32) * 22;
                let idx = st.step_index();
                let (tag, col) = if idx < cur_idx {
                    ("[OK]", COL_STATUS_ONLINE)
                } else if idx == cur_idx {
                    ("[>>]", COL_ACCENT_BLUE)
                } else {
                    ("[  ]", COL_TEXT_MUTED)
                };
                let text =
                    if *st == LoadingStage::SyncingResources && self.loading_resource_total > 0 {
                        // Done means every resource is downloaded: they start once the world is
                        // in, so the started count would still read 0 here.
                        let shown = if idx < cur_idx {
                            self.loading_resource_total
                        } else {
                            self.loading_resource_synced
                                .min(self.loading_resource_total)
                        };
                        format!(
                            "{tag}  {} ({shown} of {})",
                            st.short_label(),
                            self.loading_resource_total
                        )
                    } else {
                        format!("{tag}  {}", st.short_label())
                    };
                canvas.draw_text_clipped(
                    cx + 24,
                    sy,
                    left_w.max(0),
                    &text,
                    OverlayFont::Consolas,
                    13,
                    if idx == cur_idx { 700 } else { 400 },
                    col,
                );
            }
        }

        // Right column (optional): Server Rules panel.
        if let Some(theme) = active_theme.filter(|t| has_rules && !t.rules.is_empty()) {
            let rx = cx + 24 + left_w + 16;
            let rw = (card_w - 48 - left_w - 16).max(120);
            let rh = steps_h + 4;
            canvas.fill_rect(rx, steps_top_y - 4, rw, rh, COL_BG_ROW_ALT);
            canvas.stroke_rect(rx, steps_top_y - 4, rw, rh, 1, COL_BORDER);
            canvas.draw_text_styled(
                rx + 10,
                steps_top_y + 2,
                "SERVER RULES",
                OverlayFont::Outfit,
                12,
                700,
                accent_col,
            );
            for (idx, rule) in theme.rules.iter().take(5).enumerate() {
                let already_numbered =
                    rule.chars().next().is_some_and(|c| c.is_ascii_digit()) && rule.contains(". ");
                let line = if already_numbered {
                    rule.clone()
                } else {
                    format!("{}. {rule}", idx + 1)
                };
                canvas.draw_text_clipped(
                    rx + 10,
                    steps_top_y + 22 + (idx as i32) * 20,
                    (rw - 20).max(0),
                    &line,
                    OverlayFont::Outfit,
                    13,
                    400,
                    COL_TEXT_PRIMARY,
                );
            }
        }

        // Rotating Tip bar (rotates every 4 seconds).
        if let Some(tip) = active_theme.and_then(|t| t.active_tip(elapsed_secs)) {
            let tip_y = cy + card_h - 92;
            canvas.fill_rect(cx + 24, tip_y, card_w - 48, 28, COL_BG_ROW_ALT);
            canvas.fill_rect(cx + 24, tip_y, 3, 28, accent_col);
            let tip_line = format!("TIP: {tip}");
            canvas.draw_text_clipped(
                cx + 34,
                tip_y + 6,
                (card_w - 68).max(0),
                &tip_line,
                OverlayFont::Outfit,
                13,
                500,
                COL_TEXT_PRIMARY,
            );
        }

        // Buttons: Cancel always; Retry and Join anyway while resources failed.
        let btn_y = cy + card_h - 52;
        let cancel_rect = HitRect::new(cx + card_w - 144, btn_y, 120, 34);
        let mut left_edge = cancel_rect.x;
        if failing {
            let join_rect = HitRect::new(cancel_rect.x - 8 - 132, btn_y, 132, 34);
            let retry_rect = HitRect::new(join_rect.x - 8 - 104, btn_y, 104, 34);
            self.loading_button(
                canvas,
                retry_rect,
                "Retry",
                true,
                HitAction::ClickRetryResources,
            );
            self.loading_button(
                canvas,
                join_rect,
                "Join anyway",
                false,
                HitAction::ClickJoinAnyway,
            );
            left_edge = retry_rect.x;
        }
        self.loading_button(
            canvas,
            cancel_rect,
            "Cancel",
            false,
            HitAction::ClickCancelLoading,
        );

        // Discord / Website footer badge strip on the bottom-left.
        if let Some(theme) = active_theme {
            let mut badges = Vec::new();
            if !theme.discord_url.is_empty() {
                badges.push(format!("DISCORD: {}", theme.discord_url));
            }
            if !theme.website_url.is_empty() {
                badges.push(format!("WEB: {}", theme.website_url));
            }
            let badge_max_w = (left_edge - 16 - (cx + 24)).max(0);
            if !badges.is_empty() && badge_max_w > 80 {
                let badge_text = badges.join("   |   ");
                canvas.draw_text_clipped(
                    cx + 24,
                    cy + card_h - 42,
                    badge_max_w,
                    &badge_text,
                    OverlayFont::Consolas,
                    12,
                    600,
                    COL_TAG_TEXT,
                );
            }
        }
    }

    /// The two lines under the loading bar: what is happening now, and either a detail or a
    /// "still trying" notice once a step takes long.
    #[allow(clippy::type_complexity)]
    fn loading_detail_lines(&self) -> (Option<(String, [u8; 4])>, Option<(String, [u8; 4])>) {
        let secs = self.loading_stage_secs();
        let slow =
            |after: u64, text: &str| (secs >= after).then(|| (text.to_owned(), COL_STATUS_WARN));
        match self.loading_stage {
            LoadingStage::Resolving => (
                Some((
                    format!("Looking up {}", self.loading_endpoint),
                    COL_TEXT_PRIMARY,
                )),
                slow(8, "The address is slow to answer. Still trying..."),
            ),
            LoadingStage::Connecting => (
                Some((
                    format!("Reaching {}", self.loading_endpoint),
                    COL_TEXT_PRIMARY,
                )),
                slow(8, "The server is slow to answer. Still trying..."),
            ),
            LoadingStage::Authenticating => (
                Some((
                    "Signing in with your AmericasM identity".to_owned(),
                    COL_TEXT_PRIMARY,
                )),
                slow(8, "The server is slow to answer. Still trying..."),
            ),
            LoadingStage::SyncingResources => {
                let n = self.loading_failures.len();
                if n > 0 {
                    return (
                        Some((
                            "Loading stopped. Choose Retry, Join anyway or Cancel below."
                                .to_owned(),
                            COL_DANGER,
                        )),
                        None,
                    );
                }
                match &self.loading_download {
                    Some(d) => (
                        Some((d.summary_line(), COL_TEXT_PRIMARY)),
                        d.stall_line()
                            .map(|t| (t, COL_STATUS_WARN))
                            .or_else(|| d.current_line().map(|t| (t, COL_TEXT_MUTED))),
                    ),
                    None if self.loading_resource_total == 0 => (
                        Some((
                            "Getting the server's resource list...".to_owned(),
                            COL_TEXT_PRIMARY,
                        )),
                        slow(
                            10,
                            "The server is slow to send its resource list. Still trying...",
                        ),
                    ),
                    None => (
                        Some((
                            format!(
                                "Starting resources: {} of {} running",
                                self.loading_resource_synced
                                    .min(self.loading_resource_total),
                                self.loading_resource_total
                            ),
                            COL_TEXT_PRIMARY,
                        )),
                        None,
                    ),
                }
            }
            LoadingStage::LoadingWorld => (
                Some((
                    "Streaming the area around you. You go in as soon as it's ready.".to_owned(),
                    COL_TEXT_PRIMARY,
                )),
                (secs >= 12).then(|| {
                    (
                        "The first join to a server can take up to a minute here.".to_owned(),
                        COL_TEXT_MUTED,
                    )
                }),
            ),
            LoadingStage::EnteringWorld => (
                Some(("Placing your character".to_owned(), COL_TEXT_PRIMARY)),
                None,
            ),
        }
    }

    /// The failure panel: which resources did not load and why, in place of the step list.
    fn render_loading_failures(&self, canvas: &mut OverlayCanvas, x: i32, y: i32, w: i32, h: i32) {
        canvas.fill_rect(x, y, w, h, COL_BG_ROW_ALT);
        canvas.stroke_rect(x, y, w, h, 1, COL_BORDER);
        canvas.fill_rect(x, y, 3, h, COL_DANGER);
        let n = self.loading_failures.len();
        let title = if n == 1 {
            "1 resource did not load".to_owned()
        } else {
            format!("{n} resources did not load")
        };
        canvas.draw_text_clipped(
            x + 14,
            y + 10,
            (w - 28).max(0),
            &title,
            OverlayFont::Outfit,
            15,
            700,
            COL_TEXT_PRIMARY,
        );
        let shown = 3;
        for (i, (name, why)) in self.loading_failures.iter().take(shown).enumerate() {
            canvas.draw_text_clipped(
                x + 14,
                y + 36 + (i as i32) * 19,
                (w - 28).max(0),
                &format!("{name}: {why}"),
                OverlayFont::Consolas,
                12,
                400,
                COL_TEXT_PRIMARY,
            );
        }
        if n > shown {
            canvas.draw_text_clipped(
                x + 14,
                y + 36 + (shown as i32) * 19,
                (w - 28).max(0),
                &format!("and {} more", n - shown),
                OverlayFont::Consolas,
                12,
                400,
                COL_TEXT_MUTED,
            );
        }
        canvas.draw_text_clipped(
            x + 14,
            y + h - 26,
            (w - 28).max(0),
            "Retry fetches them again. Join anyway goes in without them, so parts of the server may not work.",
            OverlayFont::Outfit,
            13,
            400,
            COL_TEXT_MUTED,
        );
    }

    /// A loading screen button: green for the main action, flat grey otherwise.
    fn loading_button(
        &mut self,
        canvas: &mut OverlayCanvas,
        rect: HitRect,
        label: &str,
        primary: bool,
        action: HitAction,
    ) {
        let hovered = rect.contains(self.cursor_x, self.cursor_y);
        let bg = match (primary, hovered) {
            (true, false) => COL_ACCENT_GREEN,
            (true, true) => COL_ACCENT_GREEN_HOVER,
            (false, false) => COL_BG_ROW_ALT,
            (false, true) => COL_BG_HOVER,
        };
        canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, bg);
        if !primary {
            canvas.stroke_rect(rect.x, rect.y, rect.w, rect.h, 1, COL_BORDER);
        }
        let (tw, th) = OverlayCanvas::measure_text(label, OverlayFont::Outfit, 15, 600);
        canvas.draw_text_styled(
            rect.x + (rect.w - tw) / 2,
            rect.y + (rect.h - th) / 2,
            label,
            OverlayFont::Outfit,
            15,
            600,
            if primary {
                COL_TEXT_CRISP
            } else {
                COL_TEXT_PRIMARY
            },
        );
        self.hit_rects.push((rect, action));
    }

    /// Renders a compact Flat Industrial `netgraph` corner strip in the bottom-right corner
    /// (zero gradients), showing Ping, Packet Loss %, Server Tick Hz, Active Remote Entities, and FPS.
    fn render_netgraph_strip(&self, canvas: &mut OverlayCanvas, hud: &InWorldHudSnapshot) {
        let w = canvas.width as i32;
        let h = canvas.height as i32;
        let loss = if hud.packet_loss_pct.is_finite() {
            hud.packet_loss_pct.clamp(0.0, 100.0)
        } else {
            0.0
        };
        let netdump_tag = if hud.netdump_active { " | REC" } else { "" };
        let line = format!(
            "NET {} | PING {}ms | LOSS {:.1}% | TICK {}Hz | P:{} V:{} O:{} | FPS {}{}",
            hud.protocol_mode_label(),
            hud.rtt_ms,
            loss,
            hud.server_tick_hz,
            hud.active_remote_peds,
            hud.active_remote_vehicles,
            hud.active_remote_props,
            hud.fps,
            netdump_tag,
        );
        let (tw, th) = OverlayCanvas::measure_text(&line, OverlayFont::Consolas, 12, 600);
        let strip_w = (tw + 24).clamp(320, (w - 40).max(320));
        let strip_h = 28;
        let sx = (w - strip_w - 20).max(20);
        let sy = (h - strip_h - 20).max(20);

        canvas.fill_rect(sx, sy, strip_w, strip_h, COL_BG_APP);
        canvas.stroke_rect(sx, sy, strip_w, strip_h, 1, COL_CONSOLE_BORDER);
        let indicator_col = if hud.rtt_ms > 180 || loss >= 5.0 {
            COL_DANGER
        } else if hud.rtt_ms > 90 || loss >= 1.0 {
            COL_STATUS_WARN
        } else {
            COL_STATUS_ONLINE
        };
        canvas.fill_rect(sx, sy, 3, strip_h, indicator_col);
        canvas.draw_text_clipped(
            sx + 10,
            sy + (strip_h - th) / 2,
            (strip_w - 18).max(20),
            &line,
            OverlayFont::Consolas,
            12,
            600,
            COL_TEXT_PRIMARY,
        );
    }

    /// Renders a compact Flat Industrial `devhud` developer telemetry strip in the top-center
    /// (zero gradients), showing local coords `(x, y, z, heading)`, active remote ped/vehicle/prop
    /// counts, OneSync scope tier counts (`Near 40m / Mid 120m / Far 300m`), and active `LMP2/LMP3`.
    fn render_devhud_strip(&self, canvas: &mut OverlayCanvas, hud: &InWorldHudSnapshot) {
        let w = canvas.width as i32;
        let line1 = format!(
            "DEVHUD {} | POS ({:.1}, {:.1}, {:.1}) HDG {:.0}°",
            hud.protocol_mode_label(),
            hud.local_pos[0],
            hud.local_pos[1],
            hud.local_pos[2],
            hud.local_heading_deg,
        );
        let line2 = format!(
            "ENT P:{} V:{} O:{} | SCOPE N40:{} M120:{} F300:{}",
            hud.active_remote_peds,
            hud.active_remote_vehicles,
            hud.active_remote_props,
            hud.scope_near_count,
            hud.scope_mid_count,
            hud.scope_far_count,
        );
        let (w1, _) = OverlayCanvas::measure_text(&line1, OverlayFont::Consolas, 12, 600);
        let (w2, _) = OverlayCanvas::measure_text(&line2, OverlayFont::Consolas, 12, 500);
        let strip_w = (w1.max(w2) + 28).clamp(360, (w - 40).max(360));
        let strip_h = 46;
        let sx = ((w - strip_w) / 2).max(20);
        let sy = 16;

        canvas.fill_rect(sx, sy, strip_w, strip_h, COL_BG_APP);
        canvas.stroke_rect(sx, sy, strip_w, strip_h, 1, COL_CONSOLE_BORDER);
        let proto_col = if hud.lmp3_caps != 0 {
            COL_STATUS_ONLINE
        } else {
            COL_ACCENT_BLUE
        };
        canvas.fill_rect(sx, sy, 3, strip_h, proto_col);
        canvas.draw_text_clipped(
            sx + 10,
            sy + 6,
            (strip_w - 18).max(20),
            &line1,
            OverlayFont::Consolas,
            12,
            600,
            COL_TEXT_PRIMARY,
        );
        canvas.draw_text_clipped(
            sx + 10,
            sy + 24,
            (strip_w - 18).max(20),
            &line2,
            OverlayFont::Consolas,
            12,
            500,
            COL_TEXT_MUTED,
        );
    }

    /// Renders native DX12 fallback UI commands emitted by `americasm_nui::ProtonFallbackBridge`
    /// when Edge WebView2 is absent (e.g. Wine/Proton/Steam Deck), using Flat Industrial styling.
    fn render_proton_fallback_commands(
        &self,
        canvas: &mut OverlayCanvas,
        commands: &[americasm_nui::FallbackRenderCommand],
    ) {
        use americasm_nui::{FallbackRenderCommand, NotificationSeverity};

        let w = canvas.width as i32;
        let h = canvas.height as i32;
        let mut banner_y = 74;
        let mut toast_y = (h - 110).max(100);

        for cmd in commands {
            match cmd {
                FallbackRenderCommand::DrawBanner(banner) => {
                    let bw = 380.min((w - 40).max(200));
                    let bh = 42;
                    let bx = (w - bw - 20).max(20);
                    let accent = [
                        ((banner.accent_rgba >> 24) & 0xFF) as u8,
                        ((banner.accent_rgba >> 16) & 0xFF) as u8,
                        ((banner.accent_rgba >> 8) & 0xFF) as u8,
                        (banner.accent_rgba & 0xFF).max(200) as u8,
                    ];
                    canvas.fill_rect(bx, banner_y, bw, bh, COL_BG_SURFACE);
                    canvas.stroke_rect(bx, banner_y, bw, bh, 1, COL_BORDER);
                    canvas.fill_rect(bx, banner_y, 4, bh, accent);
                    canvas.draw_text_clipped(
                        bx + 12,
                        banner_y + 5,
                        bw - 20,
                        &banner.title,
                        OverlayFont::Outfit,
                        13,
                        600,
                        COL_TEXT_PRIMARY,
                    );
                    if !banner.subtitle.is_empty() {
                        canvas.draw_text_clipped(
                            bx + 12,
                            banner_y + 22,
                            bw - 20,
                            &banner.subtitle,
                            OverlayFont::Consolas,
                            11,
                            500,
                            COL_TEXT_MUTED,
                        );
                    }
                    banner_y += bh + 8;
                }
                FallbackRenderCommand::DrawToast(toast) => {
                    let tw = 340.min((w - 40).max(200));
                    let th = 42;
                    let tx = (w - tw - 20).max(20);
                    let accent = match toast.severity {
                        NotificationSeverity::Info => COL_ACCENT_BLUE,
                        NotificationSeverity::Success => COL_STATUS_ONLINE,
                        NotificationSeverity::Warning => COL_STATUS_WARN,
                        NotificationSeverity::Error => COL_DANGER,
                    };
                    canvas.fill_rect(tx, toast_y, tw, th, COL_BG_SURFACE);
                    canvas.stroke_rect(tx, toast_y, tw, th, 1, COL_BORDER);
                    canvas.fill_rect(tx, toast_y, 4, th, accent);
                    canvas.draw_text_clipped(
                        tx + 12,
                        toast_y + 5,
                        tw - 20,
                        &toast.title,
                        OverlayFont::Outfit,
                        13,
                        600,
                        COL_TEXT_PRIMARY,
                    );
                    canvas.draw_text_clipped(
                        tx + 12,
                        toast_y + 22,
                        tw - 20,
                        &toast.body,
                        OverlayFont::SegoeUi,
                        12,
                        400,
                        COL_TEXT_MUTED,
                    );
                    toast_y = (toast_y - th - 8).max(80);
                }
                FallbackRenderCommand::DrawChatLog { open, entries } => {
                    if !open && entries.is_empty() {
                        continue;
                    }
                    let cw = 420.min((w - 40).max(220));
                    let visible = entries.len().min(6);
                    let ch = 26 + (visible.max(1) as i32) * 18;
                    let cx = 20;
                    let cy = 84;
                    canvas.fill_rect(cx, cy, cw, ch, COL_BG_APP);
                    canvas.stroke_rect(cx, cy, cw, ch, 1, COL_BORDER);
                    let hdr = if *open {
                        "PROTON FALLBACK CHAT (OPEN)"
                    } else {
                        "PROTON FALLBACK CHAT"
                    };
                    canvas.draw_text_clipped(
                        cx + 10,
                        cy + 5,
                        cw - 20,
                        hdr,
                        OverlayFont::Consolas,
                        11,
                        600,
                        COL_ACCENT_BLUE,
                    );
                    let start = entries.len().saturating_sub(visible);
                    for (i, msg) in entries[start..].iter().enumerate() {
                        let line = format!("[{}] {}: {}", msg.channel, msg.sender, msg.text);
                        canvas.draw_text_clipped(
                            cx + 10,
                            cy + 22 + (i as i32) * 18,
                            cw - 20,
                            &line,
                            OverlayFont::Consolas,
                            12,
                            400,
                            COL_TEXT_PRIMARY,
                        );
                    }
                }
                FallbackRenderCommand::DrawServerBrowser {
                    entries,
                    selected_index,
                } => {
                    let bw = 460.min((w - 40).max(240));
                    let rows = entries.len().min(6);
                    let bh = 30 + (rows.max(1) as i32) * 22;
                    let bx = ((w - bw) / 2).max(20);
                    let by = ((h - bh) / 2).max(60);
                    canvas.fill_rect(bx, by, bw, bh, COL_BG_APP);
                    canvas.stroke_rect(bx, by, bw, bh, 1, COL_BORDER);
                    canvas.draw_text_clipped(
                        bx + 10,
                        by + 6,
                        bw - 20,
                        "SERVERS (PROTON DX12 FALLBACK)",
                        OverlayFont::Outfit,
                        13,
                        600,
                        COL_TEXT_PRIMARY,
                    );
                    for (i, srv) in entries.iter().take(rows).enumerate() {
                        let ry = by + 28 + (i as i32) * 22;
                        if i == *selected_index {
                            canvas.fill_rect(bx + 2, ry - 2, bw - 4, 20, COL_BG_HOVER);
                        }
                        let row_txt = format!(
                            "{}  ({}/{})  {}",
                            srv.name, srv.players, srv.max_players, srv.endpoint
                        );
                        canvas.draw_text_clipped(
                            bx + 10,
                            ry,
                            bw - 20,
                            &row_txt,
                            OverlayFont::Consolas,
                            12,
                            500,
                            COL_TEXT_PRIMARY,
                        );
                    }
                }
                FallbackRenderCommand::UpdateCursor { .. } => {}
            }
        }
    }

    /// Renders a crisp Flat Industrial resmon HUD strip in the top-left corner (zero gradients).
    fn render_resmon_hud_strip(&self, canvas: &mut OverlayCanvas, hud: &InWorldHudSnapshot) {
        let rows = hud.resmon_entries.len().min(8);
        let strip_w = 420.min((canvas.width as i32) - 40).max(240);
        let header_h = 26;
        let row_h = 20;
        let strip_h = header_h + 10 + (rows.max(1) as i32) * row_h;
        let sx = 20;
        let sy = 20;

        canvas.fill_rect(sx, sy, strip_w, strip_h, COL_BG_APP);
        canvas.stroke_rect(sx, sy, strip_w, strip_h, 1, COL_BORDER);
        canvas.fill_rect(sx + 1, sy + 1, strip_w - 2, header_h - 1, COL_BG_SURFACE);

        let total_us: u64 = hud.resmon_entries.iter().map(|e| e.avg_us).sum();
        let total_kb: u32 = hud.resmon_entries.iter().map(|e| e.memory_kb).sum();
        let total_handles: u32 = hud.resmon_entries.iter().map(|e| e.handles).sum();
        let budget_col = if total_us > 480 {
            COL_DANGER
        } else if total_us > 250 {
            COL_STATUS_WARN
        } else {
            COL_STATUS_ONLINE
        };
        let header = format!(
            "RESMON  {} VMs | {}us / 480us | {} KiB | {} hdl",
            hud.resmon_entries.len(),
            total_us,
            total_kb,
            total_handles
        );
        canvas.draw_text_clipped(
            sx + 10,
            sy + 6,
            (strip_w - 20).max(0),
            &header,
            OverlayFont::Consolas,
            13,
            600,
            budget_col,
        );

        if hud.resmon_entries.is_empty() {
            canvas.draw_text_clipped(
                sx + 10,
                sy + header_h + 6,
                (strip_w - 20).max(0),
                "No active client Lua resources",
                OverlayFont::Consolas,
                12,
                400,
                COL_TEXT_MUTED,
            );
            return;
        }

        let mut sorted = hud.resmon_entries.clone();
        sorted.sort_by(|a, b| b.avg_us.cmp(&a.avg_us).then_with(|| a.name.cmp(&b.name)));
        for (i, entry) in sorted.iter().take(8).enumerate() {
            let ry = sy + header_h + 4 + (i as i32) * row_h;
            if i % 2 == 1 {
                canvas.fill_rect(sx + 1, ry, strip_w - 2, row_h, COL_BG_SIDEBAR);
            }
            let row_col = if entry.avg_us > 480 {
                COL_DANGER
            } else if entry.avg_us > 250 || entry.warnings > 0 {
                COL_STATUS_WARN
            } else {
                COL_TEXT_PRIMARY
            };
            let line = format!(
                "{:<22} {:>4}us (pk {:>4}) {:>4}K h:{}",
                entry.name.chars().take(22).collect::<String>(),
                entry.avg_us,
                entry.peak_us,
                entry.memory_kb,
                entry.handles
            );
            canvas.draw_text_clipped(
                sx + 10,
                ry + 3,
                (strip_w - 20).max(0),
                &line,
                OverlayFont::Consolas,
                12,
                400,
                row_col,
            );
        }
    }

    fn render_in_world_hud(&mut self, canvas: &mut OverlayCanvas, hud: &InWorldHudSnapshot) {
        // Transparent background so the live 3D game world shows cleanly underneath.
        canvas.clear(COL_TRANSPARENT);

        // Photo mode: nothing of ours on screen except a short key legend after it opens.
        let (photo_active, photo_hint) = crate::overlay_d3d12::photo_mode_state();
        if photo_active && !self.chat_open {
            if photo_hint {
                let h = canvas.height as i32;
                let (bx, bw, bh) = (24, 640, 34);
                let by = h - bh - 24;
                canvas.fill_rect(bx, by, bw, bh, COL_BG_SURFACE);
                canvas.stroke_rect(bx, by, bw, bh, 1, COL_BORDER);
                canvas.draw_text_styled(
                    bx + 12,
                    by + 9,
                    "PHOTO MODE",
                    OverlayFont::SegoeUi,
                    13,
                    700,
                    COL_TEXT_PRIMARY,
                );
                canvas.draw_text_styled(
                    bx + 112,
                    by + 9,
                    "WASD move   Q/E down/up   Arrows look   Shift fast   Ctrl slow   F6 exit",
                    OverlayFont::SegoeUi,
                    13,
                    500,
                    COL_TEXT_MUTED,
                );
            }
            return;
        }

        let w = canvas.width as i32;
        let h = canvas.height as i32;

        // 0. Native-framerate 3D World Overlays (ground markers, floating prompts, overhead nametags).
        // The overlay has no depth test, so in the Creator's close-up a far ring or prompt would
        // be painted across the character: leave them out until the Creator closes. The same
        // goes for the game's pause menu, which covers the world they belong to.
        if !self.creator_open && !crate::overlay_d3d12::is_game_paused() {
            render_world_3d_overlay(canvas, hud);
        }

        // 0a. The pause map's cursor rests on the player's own arrow: show their name beside it,
        // the way other players' names show over their heads.
        if hud.map_self_hover {
            render_map_self_label(canvas, &hud.local_nickname, self.cursor_x, self.cursor_y);
        }

        // 0b. Flat Industrial Resmon HUD Strip (toggled via F8 `resmon` command, zero gradients).
        if self.resmon_hud_open {
            self.render_resmon_hud_strip(canvas, hud);
        }

        // 0c. Flat Industrial Netgraph Telemetry Strip (toggled via F8 `netgraph` command, zero gradients).
        if self.netgraph_open {
            self.render_netgraph_strip(canvas, hud);
        }

        // 0d. Flat Industrial Developer HUD Strip (toggled via F8 `devhud` command, zero gradients).
        if self.devhud_open {
            self.render_devhud_strip(canvas, hud);
        }

        // 0e. Native DX12 Proton/Wine NUI fallback render commands (when Edge WebView2 is absent).
        if !hud.proton_fallback_commands.is_empty() {
            self.render_proton_fallback_commands(canvas, &hud.proton_fallback_commands);
        }

        // 1. Top-Right Cash / Bank Money HUD (state-bag driven; hidden if economy off). Shown only
        //    in the Esc / pause menu so it stays off the gameplay screen.
        if (hud.cash.is_some() || hud.bank.is_some()) && crate::overlay_d3d12::is_game_paused() {
            let box_w = 230;
            let box_h = 62;
            let bx = w - box_w - 20;
            let by = 20;
            canvas.fill_rect(bx, by, box_w, box_h, COL_BG_SURFACE);
            canvas.stroke_rect(bx, by, box_w, box_h, 1, COL_BORDER);
            let cash_val = format_dollars(hud.cash.unwrap_or(0));
            let bank_val = format_dollars(hud.bank.unwrap_or(0));
            canvas.draw_text_styled(
                bx + 12,
                by + 10,
                "CASH",
                OverlayFont::SegoeUi,
                14,
                600,
                COL_TEXT_MUTED,
            );
            canvas.draw_text_styled(
                bx + 76,
                by + 9,
                &cash_val,
                OverlayFont::SegoeUi,
                16,
                700,
                COL_STATUS_ONLINE,
            );
            canvas.draw_text_styled(
                bx + 12,
                by + 35,
                "BANK",
                OverlayFont::SegoeUi,
                14,
                600,
                COL_TEXT_MUTED,
            );
            canvas.draw_text_styled(
                bx + 76,
                by + 34,
                &bank_val,
                OverlayFont::SegoeUi,
                16,
                700,
                COL_TEXT_PRIMARY,
            );
        }

        // The voice and health boxes sit over the pause menu's bottom-right buttons (Restore
        // Defaults in Settings): leave them out while it is open.
        let paused = crate::overlay_d3d12::is_game_paused();

        // 2. Bottom-Right 3D Proximity Voice Indicator (`N` PTT), clear of the native bottom-left
        //    street/zone name popups.
        if hud.voice_enabled && !paused {
            let vw = 230;
            let vh = 28;
            let vx = w - vw - 20;
            let vy = h - vh - 20;
            canvas.fill_rect(vx, vy, vw, vh, COL_BG_SURFACE);
            canvas.stroke_rect(vx, vy, vw, vh, 1, COL_BORDER);
            let dot_col = if hud.voice_ptt {
                COL_STATUS_ONLINE
            } else {
                COL_TEXT_MUTED
            };
            canvas.fill_rect(vx + 10, vy + 10, 8, 8, dot_col);
            let range_str = match hud.voice_range {
                VoiceRange::Whisper => "Whisper",
                VoiceRange::Normal => "Normal",
                VoiceRange::Shout => "Shout",
            };
            let label = if hud.voice_ptt {
                format!("Voice: Talk ({range_str})")
            } else {
                format!("Voice [N]: {range_str}")
            };
            let (_, vth) = OverlayCanvas::measure_text(&label, OverlayFont::SegoeUi, 14, 600);
            canvas.draw_text_styled(
                vx + 26,
                vy + (vh - vth) / 2,
                &label,
                OverlayFont::SegoeUi,
                14,
                600,
                COL_TEXT_PRIMARY,
            );
        }

        // 2b. Bottom-Right own health (and armor) bar, above the voice indicator. Only the
        //     local player's own: nobody sees another player's health.
        if let Some(hp) = hud.local_health.filter(|v| v.is_finite() && !paused) {
            let armor = hud.local_armor.filter(|a| a.is_finite() && *a > 0.0);
            let hw = 230;
            let hh = if armor.is_some() { 30 } else { 22 };
            let hx = w - hw - 20;
            let hy = h - 20 - if hud.voice_enabled { 28 + 6 } else { 0 } - hh;
            canvas.fill_rect(hx, hy, hw, hh, COL_BG_SURFACE);
            canvas.stroke_rect(hx, hy, hw, hh, 1, COL_BORDER);
            let value = format!("{:.0}", hp.max(0.0));
            let (lw, lh) = OverlayCanvas::measure_text("HP", OverlayFont::SegoeUi, 12, 700);
            canvas.draw_text_styled(
                hx + 10,
                hy + (22 - lh) / 2,
                "HP",
                OverlayFont::SegoeUi,
                12,
                700,
                COL_TEXT_MUTED,
            );
            let (vw, _) = OverlayCanvas::measure_text(&value, OverlayFont::SegoeUi, 12, 700);
            canvas.draw_text_styled(
                hx + hw - 10 - vw,
                hy + (22 - lh) / 2,
                &value,
                OverlayFont::SegoeUi,
                12,
                700,
                COL_TEXT_PRIMARY,
            );
            let track_x = hx + 10 + lw + 8;
            let track_w = (hw - (track_x - hx) - vw - 18).max(16);
            let ratio = (hp / 100.0).clamp(0.0, 1.0);
            let fill_w = ((track_w as f32) * ratio).round() as i32;
            canvas.fill_rect(track_x, hy + 8, track_w, 6, COL_BG_ROW_ALT);
            if fill_w > 0 {
                canvas.fill_rect(
                    track_x,
                    hy + 8,
                    fill_w.min(track_w),
                    6,
                    health_bar_color(ratio),
                );
            }
            if let Some(ap) = armor {
                let afill = ((track_w as f32) * (ap / 100.0).clamp(0.0, 1.0)).round() as i32;
                canvas.fill_rect(track_x, hy + 20, track_w, 4, COL_BG_ROW_ALT);
                if afill > 0 {
                    canvas.fill_rect(track_x, hy + 20, afill.min(track_w), 4, COL_ARMOR);
                }
            }
        }

        // 3. Top-Left Chat (`T`) history + input box. The history waits while the pause menu is
        //    open (it covers the menu's title); an open chat box still shows.
        if (!self.chat_history.is_empty() && !paused) || self.chat_open {
            let cx = 20;
            let cy = 20;
            let cw = 440;
            let lines_h = (self.chat_history.len().min(6) as i32) * 20;
            let ch = lines_h + if self.chat_open { 44 } else { 14 };
            canvas.fill_rect(cx, cy, cw, ch, COL_BG_SURFACE);
            canvas.stroke_rect(cx, cy, cw, ch, 1, COL_BORDER);
            let start = self.chat_history.len().saturating_sub(6);
            for (i, line) in self.chat_history[start..].iter().enumerate() {
                canvas.draw_text_clipped(
                    cx + 10,
                    cy + 6 + (i as i32) * 20,
                    cw - 20,
                    line,
                    OverlayFont::SegoeUi,
                    15,
                    400,
                    COL_TEXT_PRIMARY,
                );
            }
            if self.chat_open {
                let iy = cy + lines_h + 8;
                canvas.fill_rect(cx + 8, iy, cw - 16, 28, COL_BG_ROW_ALT);
                canvas.stroke_rect(cx + 8, iy, cw - 16, 28, 1, COL_ACCENT_BLUE);
                let prompt = format!("> {}_", self.chat_input);
                let (_, pth) = OverlayCanvas::measure_text(&prompt, OverlayFont::SegoeUi, 15, 400);
                canvas.draw_text_clipped(
                    cx + 14,
                    iy + (28 - pth) / 2,
                    cw - 28,
                    &prompt,
                    OverlayFont::SegoeUi,
                    15,
                    400,
                    COL_TEXT_PRIMARY,
                );
            }
        }

        // 4. Center Scoreboard (`Z` held).
        if self.scoreboard_open {
            let sw = 520;
            let rows = hud.peers.len().min(16) as i32;
            let sh = 90 + rows * 26;
            let sx = (w - sw) / 2;
            let sy = (h - sh) / 2;
            canvas.fill_rect(sx, sy, sw, sh, COL_BG_SURFACE);
            canvas.stroke_rect(sx, sy, sw, sh, 1, COL_BORDER);
            let header = format!(
                "{}   ({}/{})   {} ms",
                hud.server_name, hud.player_count, hud.max_players, hud.rtt_ms
            );
            canvas.draw_text_clipped(
                sx + 16,
                sy + 14,
                sw - 32,
                &header,
                OverlayFont::SegoeUi,
                16,
                600,
                COL_TEXT_PRIMARY,
            );
            canvas.fill_rect(sx, sy + 44, sw, 1, COL_BORDER);
            canvas.draw_text_clipped(
                sx + 16,
                sy + 52,
                sw - 32,
                &format!("Local: {}", hud.local_nickname),
                OverlayFont::SegoeUi,
                15,
                600,
                COL_ACCENT_BLUE,
            );
            for (i, (pid, nick)) in hud.peers.iter().take(16).enumerate() {
                let ry = sy + 80 + (i as i32) * 26;
                if i % 2 == 1 {
                    canvas.fill_rect(sx + 8, ry - 2, sw - 16, 24, COL_BG_ROW_ALT);
                }
                canvas.draw_text_clipped(
                    sx + 16,
                    ry + 2,
                    sw - 32,
                    &format!("#{pid}  {nick}"),
                    OverlayFont::SegoeUi,
                    15,
                    400,
                    COL_TEXT_PRIMARY,
                );
            }
        }
        // 5. Client Lua Toasts (`ShowNotification`) stacked above bottom-left voice indicator.
        let now = Instant::now();
        self.toasts
            .retain(|(_, created)| now.saturating_duration_since(*created) < TOAST_LIFETIME);
        let shown = if paused { 0 } else { 4 };
        for (idx, (msg, _)) in self.toasts.iter().rev().take(shown).enumerate() {
            let tw = 420;
            let th = 30;
            let tx = 20;
            let ty = h - 88 - (idx as i32) * (th + 6);
            canvas.fill_rect(tx, ty, tw, th, COL_BG_SURFACE);
            canvas.fill_rect(tx, ty, 3, th, COL_ACCENT_BLUE);
            canvas.stroke_rect(tx, ty, tw, th, 1, COL_BORDER);
            canvas.draw_text_clipped(
                tx + 12,
                ty + 7,
                tw - 20,
                msg,
                OverlayFont::SegoeUi,
                14,
                600,
                COL_TEXT_PRIMARY,
            );
        }

        // 6. Client Lua Help Prompt (`ShowHelpText`) top-center.
        if let Some((ref help, created)) = self.help_text {
            if now.saturating_duration_since(created) < HELP_TEXT_LIFETIME {
                let hw = 460;
                let hh = 32;
                let hx = (w - hw) / 2;
                let hy = 20;
                canvas.fill_rect(hx, hy, hw, hh, COL_BG_SURFACE);
                canvas.stroke_rect(hx, hy, hw, hh, 1, COL_ACCENT_BLUE);
                canvas.draw_text_clipped(
                    hx + 14,
                    hy + 8,
                    hw - 28,
                    help,
                    OverlayFont::SegoeUi,
                    14,
                    600,
                    COL_TEXT_PRIMARY,
                );
            } else {
                self.help_text = None;
            }
        }

        // 6b. Flat Industrial combat hitmarker flash (`180 ms`, crisp 2px crosshair ticks).
        if let Some((lethal, created)) = self.hitmarker {
            if now.saturating_duration_since(created) < HITMARKER_LIFETIME {
                let cx = w / 2;
                let cy = h / 2;
                let col = if lethal { COL_DANGER } else { COL_TEXT_PRIMARY };
                let arm = if lethal { 8 } else { 6 };
                let gap = 5;
                for i in 0..arm {
                    let d = gap + i;
                    canvas.fill_rect(cx - d - 1, cy - d - 1, 2, 2, col);
                    canvas.fill_rect(cx + d - 1, cy - d - 1, 2, 2, col);
                    canvas.fill_rect(cx - d - 1, cy + d - 1, 2, 2, col);
                    canvas.fill_rect(cx + d - 1, cy + d - 1, 2, 2, col);
                }
            } else {
                self.hitmarker = None;
            }
        }

        // 7. Standalone Design #2 Custom RP Character Studio (first login on server).
        if self.creator_open {
            let mw = 460;
            let mh = 760.min(h - 32);
            let mx = 36;
            let my = ((h - mh) / 2).max(16);
            canvas.fill_rect(mx, my, mw, mh, COL_BG_APP);
            canvas.fill_rect(mx, my, mw, 44, COL_BG_SURFACE);
            canvas.stroke_rect(mx, my, mw, mh, 1, COL_BORDER);
            canvas.fill_rect(mx, my + 44, mw, 1, COL_BORDER);
            canvas.draw_text_styled(
                mx + 16,
                my + 12,
                "CREATE CHARACTER",
                OverlayFont::Outfit,
                18,
                700,
                COL_TEXT_PRIMARY,
            );
            let rand_btn = HitRect::new(mx + mw - 108, my + 8, 92, 28);
            let rand_col = if rand_btn.contains(self.cursor_x, self.cursor_y) {
                COL_BG_HOVER
            } else {
                COL_BG_ROW_ALT
            };
            canvas.fill_rect(rand_btn.x, rand_btn.y, rand_btn.w, rand_btn.h, rand_col);
            canvas.stroke_rect(
                rand_btn.x, rand_btn.y, rand_btn.w, rand_btn.h, 1, COL_BORDER,
            );
            canvas.draw_text_styled(
                rand_btn.x + 12,
                rand_btn.y + 6,
                "Randomize",
                OverlayFont::SegoeUi,
                13,
                600,
                COL_TEXT_PRIMARY,
            );
            self.hit_rects.push((rand_btn, HitAction::CreatorRandomize));

            let mut cy = my + 56;
            // Character Name
            canvas.draw_text_styled(
                mx + 16,
                cy,
                "CHARACTER NAME",
                OverlayFont::SegoeUi,
                12,
                600,
                COL_TEXT_MUTED,
            );
            cy += 18;
            let name_box = HitRect::new(mx + 16, cy, mw - 32, 34);
            canvas.fill_rect(
                name_box.x,
                name_box.y,
                name_box.w,
                name_box.h,
                if self.creator_name_select_all {
                    COL_BG_HOVER
                } else {
                    COL_BG_ROW_ALT
                },
            );
            canvas.stroke_rect(
                name_box.x,
                name_box.y,
                name_box.w,
                name_box.h,
                1,
                COL_ACCENT_BLUE,
            );
            let name_disp = format!("{}_", self.creator_name);
            canvas.draw_text_clipped(
                name_box.x + 10,
                name_box.y + 8,
                name_box.w - 20,
                &name_disp,
                OverlayFont::SegoeUi,
                15,
                600,
                COL_TEXT_PRIMARY,
            );
            cy += 44;

            // Camera / Preview Controls
            let cam_gap = 8;
            let cam_w = (mw - 32 - cam_gap * 2) / 3;
            let rot_l = HitRect::new(mx + 16, cy, cam_w, 30);
            let zoom_b = HitRect::new(rot_l.x + cam_w + cam_gap, cy, cam_w, 30);
            let rot_r = HitRect::new(
                zoom_b.x + cam_w + cam_gap,
                cy,
                mw - 32 - cam_w * 2 - cam_gap * 2,
                30,
            );
            for (rect, label, act) in [
                (rot_l, "< Rotate", HitAction::CreatorRotate(-1)),
                (
                    zoom_b,
                    if self.creator_face_zoom {
                        "View: Face"
                    } else {
                        "View: Body"
                    },
                    HitAction::CreatorToggleZoom,
                ),
                (rot_r, "Rotate >", HitAction::CreatorRotate(1)),
            ] {
                let col = if rect.contains(self.cursor_x, self.cursor_y) {
                    COL_BG_HOVER
                } else {
                    COL_BG_SURFACE
                };
                canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, col);
                canvas.stroke_rect(rect.x, rect.y, rect.w, rect.h, 1, COL_BORDER);
                let (tw, th) = OverlayCanvas::measure_text(label, OverlayFont::SegoeUi, 13, 600);
                canvas.draw_text_styled(
                    rect.x + (rect.w - tw) / 2,
                    rect.y + (rect.h - th) / 2,
                    label,
                    OverlayFont::SegoeUi,
                    13,
                    600,
                    COL_TEXT_PRIMARY,
                );
                self.hit_rects.push((rect, act));
            }
            cy += 40;

            // Character: the game character or player body, stepped through the browser's list.
            let cur_model = self.creator_appearance.ped_model;
            let cur_info = ped_model_info(cur_model);
            canvas.draw_text_styled(
                mx + 16,
                cy,
                "CHARACTER",
                OverlayFont::SegoeUi,
                12,
                600,
                COL_TEXT_MUTED,
            );
            if let Some(info) = cur_info {
                let locked = self.creator_locked_groups.contains(&info.group);
                let tag = if locked {
                    format!("{} (locked)", info.group.label())
                } else {
                    info.group.label().to_owned()
                };
                let (tw, _) = OverlayCanvas::measure_text(&tag, OverlayFont::SegoeUi, 12, 600);
                canvas.draw_text_styled(
                    mx + mw - 16 - tw,
                    cy,
                    &tag,
                    OverlayFont::SegoeUi,
                    12,
                    600,
                    if locked {
                        COL_STATUS_WARN
                    } else {
                        COL_TEXT_MUTED
                    },
                );
            }
            cy += 18;
            let browse_w = 112;
            let prev_btn = HitRect::new(mx + 16, cy, 40, 30);
            let browse_btn = HitRect::new(mx + mw - 16 - browse_w, cy, browse_w, 30);
            let next_btn = HitRect::new(browse_btn.x - 8 - 40, cy, 40, 30);
            let mid_x = prev_btn.x + prev_btn.w + 6;
            let mid_w = next_btn.x - mid_x - 6;
            let browse_label = if self.creator_browse_open {
                "Close list"
            } else {
                "All characters"
            };
            for (rect, label, act) in [
                (prev_btn, "<", HitAction::CreatorPrevModel),
                (next_btn, ">", HitAction::CreatorNextModel),
                (browse_btn, browse_label, HitAction::CreatorBrowseToggle),
            ] {
                let col = if rect.contains(self.cursor_x, self.cursor_y) {
                    COL_BG_HOVER
                } else if act == HitAction::CreatorBrowseToggle && self.creator_browse_open {
                    COL_BG_ROW_ALT
                } else {
                    COL_BG_SURFACE
                };
                canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, col);
                canvas.stroke_rect(
                    rect.x,
                    rect.y,
                    rect.w,
                    rect.h,
                    1,
                    if act == HitAction::CreatorBrowseToggle {
                        COL_ACCENT_BLUE
                    } else {
                        COL_BORDER
                    },
                );
                let size = if act == HitAction::CreatorBrowseToggle {
                    13
                } else {
                    14
                };
                let (tw, th) = OverlayCanvas::measure_text(label, OverlayFont::SegoeUi, size, 700);
                canvas.draw_text_styled(
                    rect.x + (rect.w - tw) / 2,
                    rect.y + (rect.h - th) / 2,
                    label,
                    OverlayFont::SegoeUi,
                    size,
                    700,
                    COL_TEXT_PRIMARY,
                );
                self.hit_rects.push((rect, act));
            }
            canvas.fill_rect(mid_x, cy, mid_w, 30, COL_BG_ROW_ALT);
            canvas.stroke_rect(mid_x, cy, mid_w, 30, 1, COL_BORDER);
            let preset_label = cur_info.map_or_else(
                || RP_PED_PRESETS[self.creator_preset_idx % RP_PED_PRESETS.len()].0,
                |info| info.name,
            );
            canvas.draw_text_clipped(
                mid_x + 10,
                cy + 7,
                mid_w - 20,
                preset_label,
                OverlayFont::SegoeUi,
                13,
                600,
                COL_TEXT_PRIMARY,
            );
            cy += 42;

            // Hair, Beard, Eyebrows, Layered Clothing & Body Morph Customization Grid
            let app = self.creator_appearance;
            let ped_gender = crate::metaped_wardrobe::model_gender(app.ped_model);
            // A game character keeps its own piece where no item is picked.
            let own = !is_creator_body(app.ped_model);
            let slot_label = |hash: u32, fallback: &str| -> String {
                crate::metaped_wardrobe::find_item_by_hash(hash).map_or_else(
                    || {
                        if own {
                            "Character's own".to_owned()
                        } else {
                            fallback.to_owned()
                        }
                    },
                    |item| item.display_name.to_owned(),
                )
            };
            let morph_label = |v: Option<f32>| -> String {
                match v {
                    None => "Default (0.0)".to_owned(),
                    Some(x) => format!("{x:+.1}"),
                }
            };
            let beard_label = if crate::metaped_wardrobe::count_for_slot_and_gender(
                crate::metaped_wardrobe::WardrobeSlot::FacialHair,
                ped_gender,
            ) == 0
            {
                "N/A (Female)".to_owned()
            } else {
                slot_label(app.beard_item_hash, "None")
            };
            let half_gap = 12;
            let col_w = (mw - 32 - half_gap) / 2;
            let outfit_label = if own {
                let presets = cur_info.map_or(0, |i| u16::from(i.outfits));
                if presets > 0 {
                    format!("Outfit {} of {presets}", self.creator_outfit_idx + 1)
                } else if self.creator_look_pos + 1 >= self.creator_looks.len() {
                    format!("Look {}   (> for a new one)", self.creator_look_pos + 1)
                } else {
                    format!(
                        "Look {} of {}",
                        self.creator_look_pos + 1,
                        self.creator_looks.len()
                    )
                }
            } else {
                String::new()
            };
            let mut rows: Vec<(
                &str,
                String,
                CreatorField,
                Option<(&str, String, CreatorField)>,
            )> = Vec::with_capacity(10);
            if own {
                rows.push(("OUTFIT", outfit_label, CreatorField::Outfit, None));
            }
            rows.extend([
                (
                    "HAIR STYLE",
                    slot_label(app.hair_item_hash, "Default Hair"),
                    CreatorField::HairStyle,
                    Some((
                        "HAIR COLOR",
                        slot_label(app.hair_color_item_hash, "Default Color"),
                        CreatorField::HairColor,
                    )),
                ),
                (
                    "FACIAL HAIR",
                    beard_label,
                    CreatorField::BeardStyle,
                    Some((
                        "EYEBROWS",
                        slot_label(app.eyebrows_item_hash, "Default Brows"),
                        CreatorField::EyebrowsStyle,
                    )),
                ),
                (
                    "TOP / JACKET",
                    slot_label(app.top_item_hash, "Default Top"),
                    CreatorField::TopStyle,
                    None,
                ),
                (
                    "T-SHIRT UNDER",
                    {
                        let name = slot_label(app.undershirt_item_hash, "Plain T-Shirt");
                        if crate::metaped_wardrobe::top_shows_undershirt(app.top_item_hash) {
                            name
                        } else {
                            format!("{name} (hidden by top)")
                        }
                    },
                    CreatorField::UnderStyle,
                    None,
                ),
                (
                    "PANTS",
                    slot_label(app.pants_item_hash, "Default Pants"),
                    CreatorField::PantsStyle,
                    Some((
                        "SHOES",
                        slot_label(app.shoes_item_hash, "Default Shoes"),
                        CreatorField::ShoesStyle,
                    )),
                ),
                (
                    "HAT",
                    slot_label(app.hat_item_hash, "None"),
                    CreatorField::HatStyle,
                    Some((
                        "GLASSES",
                        slot_label(app.glasses_item_hash, "None"),
                        CreatorField::GlassesStyle,
                    )),
                ),
                (
                    "ACCESSORY",
                    slot_label(app.accessory_item_hash, "None"),
                    CreatorField::AccStyle,
                    None,
                ),
            ]);
            // Body sliders shape only the player bodies.
            if !own {
                rows.push((
                    "BODY MUSCLE",
                    morph_label(app.body_muscle),
                    CreatorField::BodyMuscle,
                    Some((
                        "BODY CHEST",
                        morph_label(app.body_chest),
                        CreatorField::BodyChest,
                    )),
                ));
                rows.push((
                    "BODY BELLY",
                    morph_label(app.body_belly),
                    CreatorField::BodyBelly,
                    Some(("BODY HIP", morph_label(app.body_hip), CreatorField::BodyHip)),
                ));
            }
            let mut draw_stepper = |x: i32,
                                    y: i32,
                                    w_box: i32,
                                    title: &str,
                                    val: &str,
                                    field: CreatorField| {
                canvas.draw_text_styled(x, y, title, OverlayFont::SegoeUi, 11, 600, COL_TEXT_MUTED);
                let sy = y + 16;
                let bw = 28;
                let lb = HitRect::new(x, sy, bw, 28);
                let rb = HitRect::new(x + w_box - bw, sy, bw, 28);
                let mx2 = lb.x + bw + 4;
                let mw2 = rb.x - mx2 - 4;
                for (rect, sym, delta) in [(lb, "<", -1i8), (rb, ">", 1i8)] {
                    let c = if rect.contains(self.cursor_x, self.cursor_y) {
                        COL_BG_HOVER
                    } else {
                        COL_BG_SURFACE
                    };
                    canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, c);
                    canvas.stroke_rect(rect.x, rect.y, rect.w, rect.h, 1, COL_BORDER);
                    let (tw, th) = OverlayCanvas::measure_text(sym, OverlayFont::SegoeUi, 13, 700);
                    canvas.draw_text_styled(
                        rect.x + (rect.w - tw) / 2,
                        rect.y + (rect.h - th) / 2,
                        sym,
                        OverlayFont::SegoeUi,
                        13,
                        700,
                        COL_TEXT_PRIMARY,
                    );
                    self.hit_rects
                        .push((rect, HitAction::CreatorAdjust(field, delta)));
                }
                canvas.fill_rect(mx2, sy, mw2, 28, COL_BG_ROW_ALT);
                canvas.stroke_rect(mx2, sy, mw2, 28, 1, COL_BORDER);
                canvas.draw_text_clipped(
                    mx2 + 8,
                    sy + 6,
                    mw2 - 16,
                    val,
                    OverlayFont::SegoeUi,
                    13,
                    600,
                    COL_TEXT_PRIMARY,
                );
            };
            for (l_title, l_val, l_field, right_opt) in &rows {
                if let Some((r_title, r_val, r_field)) = right_opt {
                    draw_stepper(mx + 16, cy, col_w, l_title, l_val, *l_field);
                    draw_stepper(
                        mx + 16 + col_w + half_gap,
                        cy,
                        col_w,
                        r_title,
                        r_val,
                        *r_field,
                    );
                } else {
                    draw_stepper(mx + 16, cy, mw - 32, l_title, l_val, *l_field);
                }
                cy += 52;
            }

            if let Some(ref err) = self.creator_error {
                canvas.draw_text_clipped(
                    mx + 16,
                    my + mh - 74,
                    mw - 32,
                    err,
                    OverlayFont::SegoeUi,
                    13,
                    600,
                    COL_STATUS_WARN,
                );
            }

            let submit_btn = HitRect::new(mx + 16, my + mh - 52, mw - 32, 36);
            let submit_col = if submit_btn.contains(self.cursor_x, self.cursor_y) {
                COL_ACCENT_GREEN_HOVER
            } else {
                COL_ACCENT_GREEN
            };
            canvas.fill_rect(
                submit_btn.x,
                submit_btn.y,
                submit_btn.w,
                submit_btn.h,
                submit_col,
            );
            let lbl = "CREATE & ENTER WORLD";
            let (lw, lh) = OverlayCanvas::measure_text(lbl, OverlayFont::Outfit, 15, 700);
            canvas.draw_text_styled(
                submit_btn.x + (submit_btn.w - lw) / 2,
                submit_btn.y + (submit_btn.h - lh) / 2,
                lbl,
                OverlayFont::Outfit,
                15,
                700,
                COL_TEXT_CRISP,
            );
            self.hit_rects.push((submit_btn, HitAction::CreatorSubmit));

            if self.creator_browse_open {
                self.draw_creator_browser(canvas, mx + mw + 12, my, w, mh);
            }
        }
    }

    /// The Creator's character browser: group tabs, a search box and the list of characters
    /// (click one to become it), drawn to the right of the Creator panel.
    fn draw_creator_browser(
        &mut self,
        canvas: &mut OverlayCanvas,
        bx: i32,
        by: i32,
        w: i32,
        bh: i32,
    ) {
        let bw = 400.min(w - bx - 16);
        if bw < 240 {
            return;
        }
        canvas.fill_rect(bx, by, bw, bh, COL_BG_APP);
        canvas.fill_rect(bx, by, bw, 44, COL_BG_SURFACE);
        canvas.stroke_rect(bx, by, bw, bh, 1, COL_BORDER);
        canvas.fill_rect(bx, by + 44, bw, 1, COL_BORDER);
        let list = self.creator_model_list();
        canvas.draw_text_styled(
            bx + 16,
            by + 12,
            "ALL CHARACTERS",
            OverlayFont::Outfit,
            18,
            700,
            COL_TEXT_PRIMARY,
        );
        let close_btn = HitRect::new(bx + bw - 84, by + 8, 68, 28);
        canvas.fill_rect(
            close_btn.x,
            close_btn.y,
            close_btn.w,
            close_btn.h,
            if close_btn.contains(self.cursor_x, self.cursor_y) {
                COL_BG_HOVER
            } else {
                COL_BG_ROW_ALT
            },
        );
        canvas.stroke_rect(
            close_btn.x,
            close_btn.y,
            close_btn.w,
            close_btn.h,
            1,
            COL_BORDER,
        );
        let (tw, th) = OverlayCanvas::measure_text("Close", OverlayFont::SegoeUi, 13, 600);
        canvas.draw_text_styled(
            close_btn.x + (close_btn.w - tw) / 2,
            close_btn.y + (close_btn.h - th) / 2,
            "Close",
            OverlayFont::SegoeUi,
            13,
            600,
            COL_TEXT_PRIMARY,
        );
        self.hit_rects
            .push((close_btn, HitAction::CreatorBrowseToggle));

        let mut cy = by + 56;
        // Search box.
        let search = HitRect::new(bx + 16, cy, bw - 32, 32);
        canvas.fill_rect(search.x, search.y, search.w, search.h, COL_BG_ROW_ALT);
        canvas.stroke_rect(
            search.x,
            search.y,
            search.w,
            search.h,
            1,
            if self.creator_browse_focused {
                COL_ACCENT_BLUE
            } else {
                COL_BORDER
            },
        );
        let (text, col) = if self.creator_browse_query.is_empty() && !self.creator_browse_focused {
            ("Search by name".to_owned(), COL_TEXT_MUTED)
        } else if self.creator_browse_focused {
            (format!("{}_", self.creator_browse_query), COL_TEXT_PRIMARY)
        } else {
            (self.creator_browse_query.clone(), COL_TEXT_PRIMARY)
        };
        canvas.draw_text_clipped(
            search.x + 10,
            search.y + 7,
            search.w - 20,
            &text,
            OverlayFont::SegoeUi,
            14,
            600,
            col,
        );
        self.hit_rects
            .push((search, HitAction::CreatorBrowseFocusSearch));
        cy += 42;

        // Group tabs, wrapped over as many lines as they need.
        let mut tabs: Vec<(Option<PedGroup>, String)> = vec![(None, "All".to_owned())];
        if self.creator_game_characters {
            for g in PedGroup::ALL {
                let short = match g {
                    PedGroup::Player => "Player",
                    PedGroup::Story => "Story",
                    PedGroup::Police => "Police",
                    _ => g.label(),
                };
                let lock = if self.creator_locked_groups.contains(&g) {
                    " (locked)"
                } else {
                    ""
                };
                tabs.push((Some(g), format!("{short}{lock}")));
            }
        }
        let mut tx = bx + 16;
        for (group, label) in &tabs {
            let (lw, lh) = OverlayCanvas::measure_text(label, OverlayFont::SegoeUi, 13, 600);
            let tab_w = lw + 20;
            if tx + tab_w > bx + bw - 16 {
                tx = bx + 16;
                cy += 32;
            }
            let rect = HitRect::new(tx, cy, tab_w, 26);
            let selected = self.creator_browse_group == *group;
            let bg = if selected {
                COL_ACCENT_BLUE
            } else if rect.contains(self.cursor_x, self.cursor_y) {
                COL_BG_HOVER
            } else {
                COL_BG_SURFACE
            };
            canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, bg);
            canvas.stroke_rect(rect.x, rect.y, rect.w, rect.h, 1, COL_BORDER);
            canvas.draw_text_styled(
                rect.x + 10,
                rect.y + (rect.h - lh) / 2,
                label,
                OverlayFont::SegoeUi,
                13,
                600,
                if selected {
                    COL_TEXT_CRISP
                } else {
                    COL_TEXT_PRIMARY
                },
            );
            self.hit_rects
                .push((rect, HitAction::CreatorBrowseGroup(*group)));
            tx += tab_w + 6;
        }
        cy += 36;

        // What the list shows, and what a locked group needs.
        let count_line = if self.creator_game_characters {
            format!("{} characters", list.len())
        } else {
            "This server only allows the player bodies".to_owned()
        };
        canvas.draw_text_styled(
            bx + 16,
            cy,
            &count_line,
            OverlayFont::SegoeUi,
            12,
            600,
            COL_TEXT_MUTED,
        );
        cy += 18;
        if let Some(g) = self.creator_browse_group
            && self.creator_locked_groups.contains(&g)
        {
            canvas.draw_text_clipped(
                bx + 16,
                cy,
                bw - 32,
                "Locked here: needs the server's permission",
                OverlayFont::SegoeUi,
                12,
                600,
                COL_STATUS_WARN,
            );
            cy += 18;
        }
        cy += 4;

        // The list.
        let row_h = 30;
        let list_bottom = by + bh - 12;
        let visible = usize::try_from(((list_bottom - cy) / row_h).max(1)).unwrap_or(1);
        self.creator_browse_visible = visible;
        let max_scroll = list.len().saturating_sub(visible);
        if self.creator_browse_scroll > max_scroll {
            self.creator_browse_scroll = max_scroll;
        }
        let first = self.creator_browse_scroll;
        let current = self.creator_appearance.ped_model;
        let show_group = self.creator_browse_group.is_none();
        let rows_w = bw - 32 - 8;
        for (i, info) in list.iter().enumerate().skip(first).take(visible) {
            let ry = cy + (i - first) as i32 * row_h;
            let rect = HitRect::new(bx + 16, ry, rows_w, row_h - 2);
            let selected = info.key == current;
            let bg = if rect.contains(self.cursor_x, self.cursor_y) {
                COL_BG_HOVER
            } else if selected {
                COL_BG_ROW_ALT
            } else {
                COL_BG_SURFACE
            };
            canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, bg);
            if selected {
                canvas.fill_rect(rect.x, rect.y, 3, rect.h, COL_ACCENT_BLUE);
            }
            let right = if show_group {
                match info.group {
                    PedGroup::Player => "Player",
                    PedGroup::Story => "Story",
                    PedGroup::Police => "Police",
                    g => g.label(),
                }
            } else {
                ""
            };
            let (rw, _) = OverlayCanvas::measure_text(right, OverlayFont::SegoeUi, 12, 600);
            canvas.draw_text_clipped(
                rect.x + 12,
                rect.y + 6,
                rect.w - 24 - rw - 8,
                info.name,
                OverlayFont::SegoeUi,
                14,
                600,
                COL_TEXT_PRIMARY,
            );
            if !right.is_empty() {
                canvas.draw_text_styled(
                    rect.x + rect.w - 12 - rw,
                    rect.y + 7,
                    right,
                    OverlayFont::SegoeUi,
                    12,
                    600,
                    COL_TEXT_MUTED,
                );
            }
            if let Some(pos) = americasm_proto::ped_catalog::ped_model_position(info.key)
                .and_then(|p| u16::try_from(p).ok())
            {
                self.hit_rects
                    .push((rect, HitAction::CreatorBrowsePick(pos)));
            }
        }
        // Scrollbar.
        if list.len() > visible {
            let track_x = bx + bw - 16 - 4;
            let track_h = visible as i32 * row_h - 2;
            canvas.fill_rect(track_x, cy, 4, track_h, COL_BG_SURFACE);
            let thumb_h = ((track_h as usize * visible) / list.len()).max(24) as i32;
            let thumb_y = cy + ((track_h - thumb_h) as usize * first / max_scroll.max(1)) as i32;
            canvas.fill_rect(track_x, thumb_y, 4, thumb_h, COL_TEXT_MUTED);
        }
        if list.is_empty() {
            canvas.draw_text_styled(
                bx + 16,
                cy + 8,
                "No character matches that search",
                OverlayFont::SegoeUi,
                14,
                600,
                COL_TEXT_MUTED,
            );
        }
    }
}

/// Formats a ping value into `(label, color)` using Flat Industrial thresholds:
/// `<=60ms` green, `<=140ms` amber, `>140ms` red.
fn format_ping_badge(ping_opt: Option<u32>) -> (String, [u8; 4]) {
    match ping_opt {
        Some(ms) if ms <= 60 => (format!("{ms} ms"), COL_STATUS_ONLINE),
        Some(ms) if ms <= 140 => (format!("{ms} ms"), COL_HEALTH_MID),
        Some(ms) => (format!("{ms} ms"), COL_DANGER),
        None => ("-- ms".to_owned(), COL_TEXT_MUTED),
    }
}

/// Draws a flat deterministic colored 2-letter monogram icon badge for a server.
fn draw_server_monogram(canvas: &mut OverlayCanvas, x: i32, y: i32, size: i32, server_name: &str) {
    const PALETTE: [[u8; 4]; 6] = [
        [0x2A, 0x4E, 0x24, 0xFF], // muted industrial green
        [0x22, 0x47, 0x6B, 0xFF], // muted steel blue
        [0x4C, 0x3A, 0x24, 0xFF], // muted bronze/amber
        [0x33, 0x3D, 0x52, 0xFF], // slate blue
        [0x27, 0x4C, 0x49, 0xFF], // muted teal
        [0x4A, 0x2D, 0x3B, 0xFF], // muted crimson-slate
    ];
    let mut hash: usize = 5381;
    for b in server_name.bytes() {
        hash = hash.wrapping_mul(33).wrapping_add(usize::from(b));
    }
    let bg = PALETTE[hash % PALETTE.len()];

    let mut initials = String::with_capacity(2);
    for word in server_name.split_whitespace() {
        if let Some(ch) = word.chars().find(|c| c.is_ascii_alphanumeric()) {
            initials.push(ch.to_ascii_uppercase());
            if initials.len() == 2 {
                break;
            }
        }
    }
    if initials.is_empty() {
        initials.push_str("AM");
    }

    canvas.fill_rect(x, y, size, size, bg);
    canvas.stroke_rect(x, y, size, size, 1, COL_CONSOLE_BORDER);
    let px_size = if size >= 44 { 20 } else { 12 };
    let (tw, th) = OverlayCanvas::measure_text(&initials, OverlayFont::Outfit, px_size, 700);
    canvas.draw_text_styled(
        x + (size - tw) / 2,
        y + (size - th) / 2,
        &initials,
        OverlayFont::Outfit,
        px_size,
        700,
        COL_TEXT_CRISP,
    );
}

/// Draws short card body copy cleanly across up to two lines within `max_w`.
fn draw_wrapped_two_lines(
    canvas: &mut OverlayCanvas,
    x: i32,
    y: i32,
    max_w: i32,
    text: &str,
    px_size: u16,
    color: [u8; 4],
) {
    if max_w <= 20 || text.is_empty() {
        return;
    }
    let mut line1 = String::new();
    let mut line2 = String::new();
    let mut on_second = false;
    for word in text.split_whitespace() {
        if !on_second {
            let candidate = if line1.is_empty() {
                word.to_owned()
            } else {
                format!("{line1} {word}")
            };
            let (cw, _) =
                OverlayCanvas::measure_text(&candidate, OverlayFont::Outfit, px_size, 400);
            if cw <= max_w || line1.is_empty() {
                line1 = candidate;
            } else {
                on_second = true;
                line2.push_str(word);
            }
        } else {
            if !line2.is_empty() {
                line2.push(' ');
            }
            line2.push_str(word);
        }
    }
    canvas.draw_text_clipped(
        x,
        y,
        max_w,
        &line1,
        OverlayFont::Outfit,
        px_size,
        400,
        color,
    );
    if !line2.is_empty() {
        canvas.draw_text_clipped(
            x,
            y + i32::from(px_size) + 4,
            max_w,
            &line2,
            OverlayFont::Outfit,
            px_size,
            400,
            color,
        );
    }
}

fn format_dollars(amount: i64) -> String {
    let neg = amount < 0;
    let digits = amount.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 2);
    if neg {
        out.push('-');
    }
    out.push('$');
    let len = digits.len();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Key uniquely identifying a single cached glyph bitmap `(font, px_size, weight, ch)`.
#[derive(Copy, Clone, Debug, Eq, Hash, PartialEq)]
pub struct GlyphKey {
    pub font: OverlayFont,
    pub px_size: u16,
    pub weight: u16,
    pub ch: char,
}

/// Cached anti-aliased alpha-coverage bitmap for a single glyph.
#[derive(Clone, Debug)]
pub struct CachedGlyph {
    pub width: u32,
    pub height: u32,
    pub advance: i32,
    pub alpha: Vec<u8>,
}

/// Default bounded capacity for the per-glyph LRU bitmap cache.
pub const DEFAULT_GLYPH_CACHE_CAPACITY: usize = 1024;

/// Bounded LRU HashMap cache for per-glyph alpha bitmaps so each `(font, px_size, weight, char)`
/// is rasterized ONCE instead of thousands of times per frame.
pub struct GlyphCache {
    capacity: usize,
    clock: u64,
    hits: u64,
    misses: u64,
    entries: HashMap<GlyphKey, (u64, Arc<CachedGlyph>)>,
}

impl GlyphCache {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            clock: 0,
            hits: 0,
            misses: 0,
            entries: HashMap::with_capacity(cap.min(256)),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    pub const fn hits(&self) -> u64 {
        self.hits
    }

    pub const fn misses(&self) -> u64 {
        self.misses
    }

    pub fn get_or_insert_with<F>(&mut self, key: GlyphKey, rasterize: F) -> Arc<CachedGlyph>
    where
        F: FnOnce(GlyphKey) -> CachedGlyph,
    {
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;
        if let Some((last_used, glyph)) = self.entries.get_mut(&key) {
            *last_used = tick;
            self.hits = self.hits.saturating_add(1);
            return Arc::clone(glyph);
        }
        self.misses = self.misses.saturating_add(1);
        if self.entries.len() >= self.capacity
            && let Some(lru_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (used, _))| *used)
                .map(|(k, _)| *k)
        {
            self.entries.remove(&lru_key);
        }
        let arc = Arc::new(rasterize(key));
        self.entries.insert(key, (tick, Arc::clone(&arc)));
        arc
    }
}

fn rasterize_bitmap_fallback_glyph(px_size: u16, ch: char) -> CachedGlyph {
    let s = (i32::from(px_size) / 8).max(1);
    let w = (5 * s) as u32;
    let h = (7 * s) as u32;
    let adv = 6 * s;
    let mut alpha = vec![0u8; (w as usize) * (h as usize)];
    let bits_rows = bitmap_glyph_5x7(ch);
    for (row, &bits) in bits_rows.iter().enumerate() {
        for col in 0..5 {
            if (bits & (1 << (4 - col))) != 0 {
                for sy in 0..s {
                    let dy = (row as i32 * s + sy) as usize;
                    let dst_row = dy * (w as usize);
                    for sx in 0..s {
                        let dx = (col * s + sx) as usize;
                        alpha[dst_row + dx] = 255;
                    }
                }
            }
        }
    }
    CachedGlyph {
        width: w,
        height: h,
        advance: adv,
        alpha,
    }
}

static GLOBAL_GLYPH_CACHE: std::sync::OnceLock<Mutex<GlyphCache>> = std::sync::OnceLock::new();

#[cfg(test)]
thread_local! {
    static CACHE_LOCKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn glyph_cache_for_run() -> Option<std::sync::MutexGuard<'static, GlyphCache>> {
    #[cfg(test)]
    CACHE_LOCKS.set(CACHE_LOCKS.get() + 1);
    GLOBAL_GLYPH_CACHE
        .get_or_init(|| Mutex::new(GlyphCache::new(DEFAULT_GLYPH_CACHE_CAPACITY)))
        .lock()
        .ok()
}

fn get_or_rasterize_glyph(
    cache: Option<&mut GlyphCache>,
    font: OverlayFont,
    px_size: u16,
    weight: u16,
    ch: char,
) -> Arc<CachedGlyph> {
    let key = GlyphKey {
        font,
        px_size,
        weight,
        ch,
    };
    if let Some(cache) = cache {
        return cache.get_or_insert_with(key, |k| {
            #[cfg(windows)]
            {
                if let Some(g) = gdi_text::rasterize_glyph(k.font, k.px_size, k.weight, k.ch) {
                    return g;
                }
            }
            rasterize_bitmap_fallback_glyph(k.px_size, k.ch)
        });
    }
    Arc::new(rasterize_bitmap_fallback_glyph(px_size, ch))
}

/// Returns `(entries, hits, misses)` for the global overlay glyph cache (for telemetry & tests).
pub fn glyph_cache_stats() -> (usize, u64, u64) {
    let Some(lock) = GLOBAL_GLYPH_CACHE.get() else {
        return (0, 0, 0);
    };
    lock.lock()
        .map_or((0, 0, 0), |c| (c.len(), c.hits(), c.misses()))
}

/// Fast zero-allocation 64-bit FNV-1a hasher for UI dirty-fingerprint computation.
struct FnvHasher64(u64);

impl FnvHasher64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    #[inline]
    const fn new() -> Self {
        Self(Self::OFFSET_BASIS)
    }

    #[inline]
    fn bytes(&mut self, data: &[u8]) {
        let mut h = self.0;
        for &b in data {
            h ^= u64::from(b);
            h = h.wrapping_mul(Self::PRIME);
        }
        self.0 = h;
    }

    #[inline]
    fn u8(&mut self, v: u8) {
        self.bytes(&[v]);
    }

    #[inline]
    fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }

    #[inline]
    fn u16(&mut self, v: u16) {
        self.bytes(&v.to_le_bytes());
    }

    #[inline]
    fn u32(&mut self, v: u32) {
        self.bytes(&v.to_le_bytes());
    }

    #[inline]
    fn u64(&mut self, v: u64) {
        self.bytes(&v.to_le_bytes());
    }

    #[inline]
    fn usize(&mut self, v: usize) {
        self.u64(v as u64);
    }

    #[inline]
    fn opt_usize(&mut self, v: Option<usize>) {
        match v {
            Some(n) => {
                self.u8(1);
                self.usize(n);
            }
            None => self.u8(0),
        }
    }

    #[inline]
    fn opt_i64(&mut self, v: Option<i64>) {
        match v {
            Some(n) => {
                self.u8(1);
                self.bytes(&n.to_le_bytes());
            }
            None => self.u8(0),
        }
    }

    #[inline]
    fn str(&mut self, s: &str) {
        self.usize(s.len());
        self.bytes(s.as_bytes());
    }

    #[inline]
    fn opt_str(&mut self, s: Option<&str>) {
        match s {
            Some(text) => {
                self.u8(1);
                self.str(text);
            }
            None => self.u8(0),
        }
    }

    #[inline]
    fn opt_hit_action(&mut self, act: Option<HitAction>) {
        match act {
            None => self.u8(0),
            Some(HitAction::SelectTab(t)) => {
                self.u8(1);
                self.u8(t as u8);
            }
            Some(HitAction::ToggleHideFull) => self.u8(2),
            Some(HitAction::ToggleHideEmpty) => self.u8(3),
            Some(HitAction::FocusDirectConnect) => self.u8(4),
            Some(HitAction::FocusSearch) => self.u8(5),
            Some(HitAction::ClickConnectButton) => self.u8(6),
            Some(HitAction::ClickRefresh) => self.u8(7),
            Some(HitAction::ClickQuit) => self.u8(8),
            Some(HitAction::SelectServerRow(r)) => {
                self.u8(9);
                self.usize(r);
            }
            Some(HitAction::ToggleFavoriteRow(r)) => {
                self.u8(10);
                self.usize(r);
            }
            Some(HitAction::ClickCancelLoading) => self.u8(11),
            Some(HitAction::ClickReconnectLast) => self.u8(12),
            Some(HitAction::ClickDismissDisconnectCard) => self.u8(13),
            Some(HitAction::ClickExportDiagnostics) => self.u8(14),
            Some(HitAction::CreatorPrevModel) => self.u8(15),
            Some(HitAction::CreatorNextModel) => self.u8(16),
            Some(HitAction::CreatorSubmit) => self.u8(17),
            Some(HitAction::SelectHome) => self.u8(18),
            Some(HitAction::ToggleDirectConnect) => self.u8(19),
            Some(HitAction::ConnectServerRow(r)) => {
                self.u8(20);
                self.usize(r);
            }
            Some(HitAction::ConnectLastRecent) => self.u8(21),
            Some(HitAction::ToggleFavoriteLastRecent) => self.u8(22),
            Some(HitAction::CreatorAdjust(f, d)) => {
                self.u8(23);
                self.u8(f as u8);
                self.u8(d as u8);
            }
            Some(HitAction::CreatorRotate(d)) => {
                self.u8(24);
                self.u8(d as u8);
            }
            Some(HitAction::CreatorToggleZoom) => self.u8(25),
            Some(HitAction::CreatorRandomize) => self.u8(26),
            Some(HitAction::ClickRetryResources) => self.u8(27),
            Some(HitAction::ClickJoinAnyway) => self.u8(28),
            Some(HitAction::CreatorBrowseToggle) => self.u8(29),
            Some(HitAction::CreatorBrowseGroup(g)) => {
                self.u8(30);
                self.u8(g.map_or(255, |g| g as u8));
            }
            Some(HitAction::CreatorBrowsePick(i)) => {
                self.u8(31);
                self.u32(u32::from(i));
            }
            Some(HitAction::CreatorBrowseFocusSearch) => self.u8(32),
        }
    }

    #[inline]
    const fn finish(self) -> u64 {
        self.0
    }
}

/// Win32 GDI DIB anti-aliased TrueType glyph rasterizer with embedded `Outfit.ttf`
/// (`AddFontMemResourceEx`) and per-glyph bitmap rasterization for zero-cost steady-state frames.
#[cfg(windows)]
mod gdi_text {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::{Mutex, OnceLock};

    use windows_sys::Win32::Foundation::{RECT, SIZE};
    use windows_sys::Win32::Graphics::Gdi::{
        ANTIALIASED_QUALITY, AddFontMemResourceEx, BI_RGB, BITMAPINFO, BITMAPINFOHEADER,
        CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection, CreateFontW, DEFAULT_CHARSET,
        DEFAULT_PITCH, DIB_RGB_COLORS, DeleteDC, DeleteObject, ETO_CLIPPED, ExtTextOutW,
        FF_DONTCARE, GdiFlush, GetTextExtentPoint32W, GetTextFaceW, HBITMAP, HDC, HFONT,
        OUT_TT_PRECIS, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
    };

    use super::OverlayFont;

    /// Embedded Outfit TrueType variable font (SIL OFL) registered once via `AddFontMemResourceEx`.
    static OUTFIT_TTF_BYTES: &[u8] = include_bytes!("../assets/fonts/Outfit.ttf");

    const MAX_DIB_W: i32 = 2048;
    const MAX_DIB_H: i32 = 96;

    static OUTFIT_REGISTERED: OnceLock<bool> = OnceLock::new();

    fn ensure_outfit_registered() -> bool {
        *OUTFIT_REGISTERED.get_or_init(|| {
            let mut installed_count: u32 = 0;
            // SAFETY: `OUTFIT_TTF_BYTES` is a `'static` valid TTF byte slice.
            let handle = unsafe {
                AddFontMemResourceEx(
                    OUTFIT_TTF_BYTES.as_ptr().cast::<c_void>(),
                    OUTFIT_TTF_BYTES.len() as u32,
                    ptr::null(),
                    &raw mut installed_count,
                )
            };
            !handle.is_null() && installed_count > 0
        })
    }

    struct GdiRasterizer {
        hdc: HDC,
        dib: HBITMAP,
        dib_bits: *mut u32,
        dib_w: i32,
        dib_h: i32,
        fonts: HashMap<(OverlayFont, u16, u16), HFONT>,
    }

    // SAFETY: `GdiRasterizer` is accessed exclusively behind the `RASTERIZER` mutex.
    unsafe impl Send for GdiRasterizer {}

    impl Drop for GdiRasterizer {
        fn drop(&mut self) {
            // SAFETY: releasing GDI objects exclusively owned by this rasterizer.
            unsafe {
                for (_, hfont) in self.fonts.drain() {
                    if !hfont.is_null() {
                        let _ = DeleteObject(hfont);
                    }
                }
                if !self.dib.is_null() {
                    let _ = DeleteObject(self.dib);
                    self.dib = ptr::null_mut();
                }
                if !self.hdc.is_null() {
                    let _ = DeleteDC(self.hdc);
                    self.hdc = ptr::null_mut();
                }
            }
        }
    }

    impl GdiRasterizer {
        fn new() -> Option<Self> {
            let _ = ensure_outfit_registered();
            // SAFETY: creating a memory device context compatible with the primary display.
            let hdc = unsafe { CreateCompatibleDC(ptr::null_mut()) };
            if hdc.is_null() {
                return None;
            }
            let mut this = Self {
                hdc,
                dib: ptr::null_mut(),
                dib_bits: ptr::null_mut(),
                dib_w: 0,
                dib_h: 0,
                fonts: HashMap::new(),
            };
            if !this.ensure_dib(512, 48) {
                return None;
            }
            Some(this)
        }

        fn ensure_dib(&mut self, min_w: i32, min_h: i32) -> bool {
            let need_w = min_w.clamp(64, MAX_DIB_W);
            let need_h = min_h.clamp(32, MAX_DIB_H);
            if !self.dib.is_null() && self.dib_w >= need_w && self.dib_h >= need_h {
                return true;
            }
            let new_w = ((need_w.max(self.dib_w) as u32).next_power_of_two() as i32).min(MAX_DIB_W);
            let new_h = ((need_h.max(self.dib_h) as u32).next_power_of_two() as i32).min(MAX_DIB_H);

            let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: new_w,
                biHeight: -new_h, // Top-down 32-bit BGRA DIB.
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            };
            let mut bits: *mut c_void = ptr::null_mut();
            // SAFETY: creating a top-down 32-bit DIB section owned by `self`.
            let dib = unsafe {
                CreateDIBSection(
                    self.hdc,
                    &raw const bmi,
                    DIB_RGB_COLORS,
                    &raw mut bits,
                    ptr::null_mut(),
                    0,
                )
            };
            if dib.is_null() || bits.is_null() {
                return false;
            }
            // SAFETY: selecting the new DIB into our memory DC and deleting any previous DIB.
            unsafe {
                let _ = SelectObject(self.hdc, dib);
                if !self.dib.is_null() {
                    let _ = DeleteObject(self.dib);
                }
            }
            self.dib = dib;
            self.dib_bits = bits.cast::<u32>();
            self.dib_w = new_w;
            self.dib_h = new_h;
            true
        }

        fn get_or_create_font(&mut self, font: OverlayFont, px_size: u16, weight: u16) -> HFONT {
            let key = (font, px_size, weight);
            if let Some(&hfont) = self.fonts.get(&key) {
                return hfont;
            }
            let face_w: Vec<u16> = font
                .family_name()
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            // SAFETY: creating a GDI anti-aliased TrueType logical font; destroyed in `Drop`.
            let hfont = unsafe {
                CreateFontW(
                    -(i32::from(px_size)),
                    0,
                    0,
                    0,
                    i32::from(weight),
                    0,
                    0,
                    0,
                    u32::from(DEFAULT_CHARSET),
                    u32::from(OUT_TT_PRECIS),
                    u32::from(CLIP_DEFAULT_PRECIS),
                    u32::from(ANTIALIASED_QUALITY),
                    u32::from(DEFAULT_PITCH | FF_DONTCARE),
                    face_w.as_ptr(),
                )
            };
            if !hfont.is_null() {
                self.fonts.insert(key, hfont);
            }
            hfont
        }

        fn rasterize_glyph(
            &mut self,
            font: OverlayFont,
            px_size: u16,
            weight: u16,
            ch: char,
        ) -> Option<super::CachedGlyph> {
            let hfont = self.get_or_create_font(font, px_size, weight);
            if hfont.is_null() {
                return None;
            }
            let mut wide_buf = [0u16; 2];
            let wide = ch.encode_utf16(&mut wide_buf);
            if wide.is_empty() {
                return None;
            }

            // SAFETY: `self.hdc` and `hfont` are valid; `wide` length is 1 or 2.
            let (adv, w, h) = unsafe {
                let _ = SelectObject(self.hdc, hfont);
                let mut sz = SIZE { cx: 0, cy: 0 };
                if GetTextExtentPoint32W(self.hdc, wide.as_ptr(), wide.len() as i32, &raw mut sz)
                    == 0
                {
                    return None;
                }
                let adv = sz.cx.max(1);
                let w = (sz.cx + 1).clamp(1, MAX_DIB_W);
                let h = sz.cy.clamp(1, MAX_DIB_H);
                (adv, w, h)
            };

            if ch == ' ' {
                return Some(super::CachedGlyph {
                    width: 0,
                    height: h as u32,
                    advance: adv,
                    alpha: Vec::new(),
                });
            }

            if !self.ensure_dib(w, h) {
                return None;
            }

            // SAFETY: `dib_bits` has at least `dib_w * dib_h` u32 pixels with `w <= dib_w`, `h <= dib_h`.
            unsafe {
                let _ = SelectObject(self.hdc, hfont);
                for row in 0..(h as usize) {
                    let row_ptr = self.dib_bits.add(row * (self.dib_w as usize));
                    ptr::write_bytes(row_ptr, 0, w as usize);
                }
                let _ = SetBkMode(self.hdc, TRANSPARENT as i32);
                let _ = SetTextColor(self.hdc, 0x00FF_FFFF);
                let clip = RECT {
                    left: 0,
                    top: 0,
                    right: w,
                    bottom: h,
                };
                let ok = ExtTextOutW(
                    self.hdc,
                    0,
                    0,
                    ETO_CLIPPED,
                    &raw const clip,
                    wide.as_ptr(),
                    wide.len() as u32,
                    ptr::null(),
                );
                let _ = GdiFlush();
                if ok == 0 {
                    return None;
                }

                let mut alpha = vec![0u8; (w as usize) * (h as usize)];
                for row in 0..(h as usize) {
                    let src_row = self.dib_bits.add(row * (self.dib_w as usize));
                    let dst_off = row * (w as usize);
                    for col in 0..(w as usize) {
                        let px = *src_row.add(col);
                        let b = (px & 0xFF) as u8;
                        let g = ((px >> 8) & 0xFF) as u8;
                        let r = ((px >> 16) & 0xFF) as u8;
                        alpha[dst_off + col] = r.max(g).max(b);
                    }
                }

                Some(super::CachedGlyph {
                    width: w as u32,
                    height: h as u32,
                    advance: adv,
                    alpha,
                })
            }
        }

        fn active_face_name(
            &mut self,
            font: OverlayFont,
            px_size: u16,
            weight: u16,
        ) -> Option<String> {
            let hfont = self.get_or_create_font(font, px_size, weight);
            if hfont.is_null() {
                return None;
            }
            let mut buf = [0u16; 64];
            // SAFETY: `self.hdc` and `hfont` are valid; `buf` holds up to 64 UTF-16 code units.
            let len = unsafe {
                let _ = SelectObject(self.hdc, hfont);
                GetTextFaceW(self.hdc, buf.len() as i32, buf.as_mut_ptr())
            };
            if len <= 0 {
                return None;
            }
            let n = (len as usize).min(buf.len());
            let end = buf[..n].iter().position(|&c| c == 0).unwrap_or(n);
            Some(String::from_utf16_lossy(&buf[..end]))
        }
    }

    static RASTERIZER: OnceLock<Mutex<Option<GdiRasterizer>>> = OnceLock::new();

    pub fn rasterize_glyph(
        font: OverlayFont,
        px_size: u16,
        weight: u16,
        ch: char,
    ) -> Option<super::CachedGlyph> {
        let lock = RASTERIZER.get_or_init(|| Mutex::new(GdiRasterizer::new()));
        let mut guard = lock.lock().ok()?;
        guard.as_mut()?.rasterize_glyph(font, px_size, weight, ch)
    }

    pub fn active_face_name(font: OverlayFont, px_size: u16, weight: u16) -> Option<String> {
        let lock = RASTERIZER.get_or_init(|| Mutex::new(GdiRasterizer::new()));
        let mut guard = lock.lock().ok()?;
        guard.as_mut()?.active_face_name(font, px_size, weight)
    }

    pub fn is_outfit_loaded() -> bool {
        ensure_outfit_registered()
    }
}

/// Returns the active Win32 GDI face name resolved for `(font, px_size, weight)` (for testing & diagnostics).
pub fn active_font_face_name(font: OverlayFont, px_size: u16, weight: u16) -> Option<String> {
    #[cfg(windows)]
    {
        gdi_text::active_face_name(font, px_size, weight)
    }
    #[cfg(not(windows))]
    {
        let _ = (font, px_size, weight);
        None
    }
}

/// Returns `true` when the embedded `Outfit.ttf` memory font is registered with Windows GDI.
pub fn is_embedded_outfit_loaded() -> bool {
    #[cfg(windows)]
    {
        gdi_text::is_outfit_loaded()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Selects the flat Design #2 health bar color for a normalized ratio in `[0.0, 1.0]`.
#[inline]
pub fn health_bar_color(ratio: f32) -> [u8; 4] {
    if ratio >= 0.60 {
        COL_STATUS_ONLINE
    } else if ratio >= 0.30 {
        COL_HEALTH_MID
    } else {
        COL_DANGER
    }
}

#[inline]
fn dist_3d(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

/// On-screen lifetimes of the ephemeral in-world HUD elements (shared by the dirty fingerprint
/// and `render_in_world_hud` so both always agree on when an element expires).
const TOAST_LIFETIME: Duration = Duration::from_secs(6);
const HELP_TEXT_LIFETIME: Duration = Duration::from_millis(2600);
const HITMARKER_LIFETIME: Duration = Duration::from_millis(180);

// Geometry is part of the dirty key. Reprojecting it with the last painted camera
// recovers the previous screen positions without allocating a per-marker cache.
// Compare against the paint, not the last poll, so slow pans accumulate.
fn marker_moved(
    m: &WorldMarkerRender,
    cam: &CameraProjectionSnapshot,
    painted: &CameraProjectionSnapshot,
    w: f32,
    h: f32,
) -> bool {
    if cam.view_proj == painted.view_proj {
        return false;
    }
    let moved = |point| {
        let project = |c: &CameraProjectionSnapshot| {
            crate::overlay_d3d12::world_to_screen(point, &c.view_proj, w, h)
        };
        match (project(cam), project(painted)) {
            (Some((x, y, _)), Some((u, v, _))) => (x - u) * (x - u) + (y - v) * (y - v) > 1.5 * 1.5,
            (None, None) => false,
            _ => true,
        }
    };
    let [x, y, z] = m.pos;
    let [rx, ry, rz] = m.scale.map(|r| r.clamp(0.15, 25.0));
    if m.kind == 1 {
        return moved([x, y, z + 1.4 * rz])
            || moved([x, y, z + 0.4 * rz])
            || moved([x - 0.5 * rx, y, z + 0.9 * rz])
            || moved([x + 0.5 * rx, y, z + 0.9 * rz]);
    }
    let plane = m
        .ground
        .unwrap_or(crate::marker_ground::GroundPlane::level(z));
    [(0., 0.), (rx, 0.), (-rx, 0.), (0., ry), (0., -ry)]
        .into_iter()
        .any(|(dx, dy)| {
            let z = plane.z_at(dx, dy);
            moved([x + dx, y + dy, z + RING_LIFT_M])
                || (m.kind == 2 && moved([x + dx, y + dy, z + rz]))
        })
}

/// Hashes exactly what [`render_world_3d_overlay`] would draw: markers in draw range and
/// world texts / nametags that are in range and on screen, at their projected pixel position.
///
/// Registered-but-distant markers and off-screen players therefore never force a full-canvas
/// re-raster on camera motion, while a remote player walking under a still camera still
/// refreshes their nametag (position, health, downed and speaking state are all hashed).
fn hash_visible_world_3d(
    h: &mut FnvHasher64,
    hud: &InWorldHudSnapshot,
    vp_w: f32,
    vp_h: f32,
    painted: Option<&CameraProjectionSnapshot>,
) {
    let Some(cam) = hud.camera else {
        h.bool(false);
        return;
    };
    h.bool(true);

    let mut has_marker = false;
    for m in &hud.world_markers {
        let dist = dist_3d(cam.cam_pos, m.pos);
        if !dist.is_finite() || dist > m.draw_dist.clamp(1.0, 500.0) {
            continue;
        }
        // Rings reach up to 25 m from their centre, so only skip markers whose centre is both
        // farther than that and well outside the view.
        let centre_near_view =
            crate::overlay_d3d12::world_to_screen(m.pos, &cam.view_proj, vp_w, vp_h).is_some_and(
                |(sx, sy, _)| {
                    sx >= -vp_w * 0.5 && sx <= vp_w * 1.5 && sy >= -vp_h * 0.5 && sy <= vp_h * 1.5
                },
            );
        if dist > 30.0 && !centre_near_view {
            continue;
        }
        has_marker = true;
        h.bool(painted.is_some_and(|prev| marker_moved(m, &cam, prev, vp_w, vp_h)));
        h.u32(m.handle);
        h.u8(m.kind);
        h.u8((m.visible.clamp(0.0, 1.0) * 16.0).round() as u8);
        for v in m.pos.iter().chain(&m.scale) {
            h.u32(v.to_bits());
        }
        for c in m.color {
            h.u8(c);
        }
        if let Some(g) = m.ground {
            for v in [g.z, g.slope_x, g.slope_y] {
                h.u32(v.to_bits());
            }
        }
    }
    if has_marker {
        // A player standing in a ring hides part of it: their position (to 2 cm) matters.
        for v in hud.local_pos {
            h.u32(((v * 50.0).round() as i32) as u32);
        }
    }

    for wt in &hud.world_texts {
        if wt.text.is_empty() {
            continue;
        }
        let dist = dist_3d(cam.cam_pos, wt.pos);
        if !dist.is_finite() || dist > wt.max_dist.clamp(1.0, 250.0) {
            continue;
        }
        if let Some((sx, sy, _)) =
            crate::overlay_d3d12::world_to_screen(wt.pos, &cam.view_proj, vp_w, vp_h)
            && !(sx < -200.0 || sx > vp_w + 200.0 || sy < -64.0 || sy > vp_h + 64.0)
        {
            h.u32(wt.handle);
            h.u32(sx.round() as i32 as u32);
            h.u32(sy.round() as i32 as u32);
            h.str(&wt.text);
        }
    }

    for tag in &hud.nametags {
        let dist = dist_3d(cam.cam_pos, tag.world_pos);
        if !dist.is_finite() || dist > NAMETAG_MAX_DIST {
            continue;
        }
        if let Some((sx, sy, _)) =
            crate::overlay_d3d12::world_to_screen(tag.world_pos, &cam.view_proj, vp_w, vp_h)
            && !(sx < -180.0 || sx > vp_w + 180.0 || sy < -80.0 || sy > vp_h + 80.0)
        {
            h.u16(tag.player_id);
            h.u32(sx.round() as i32 as u32);
            h.u32(sy.round() as i32 as u32);
            h.str(&tag.name);
            h.bool(tag.downed);
            h.bool(tag.speaking);
        }
    }
}

/// Renders native-framerate 3D ground markers, floating world prompts (`DrawText3D`),
/// overhead player nametags (within 25 m), and fallback radar blips in crisp Flat Industrial
/// Design #2 style (zero gradients).
/// `true` when a world-anchored marker, prompt or nametag is within its draw distance. These
/// must re-project every frame or they visibly trail the camera.
pub fn world_3d_overlay_in_range(hud: &InWorldHudSnapshot) -> bool {
    let Some(cam) = hud.camera else {
        return false;
    };
    !hud.nametags.is_empty()
        || hud
            .world_markers
            .iter()
            .any(|m| dist_3d(cam.cam_pos, m.pos) <= m.draw_dist.clamp(1.0, 500.0))
        || hud.world_texts.iter().any(|t| {
            !t.text.is_empty() && dist_3d(cam.cam_pos, t.pos) <= t.max_dist.clamp(1.0, 250.0)
        })
}

/// Ground rings are not drawn beyond this distance (no ring shows through a block of houses).
pub const RING_MAX_DIST_M: f32 = 45.0;
/// Corners of a ring's outline.
const RING_SEGMENTS: usize = 48;
/// Rings sit this far above the ground they lie on.
const RING_LIFT_M: f32 = 0.02;
/// Dark edge outside the band that keeps it readable on pale pavement.
const RING_RIM_M: f32 = 0.015;
/// A ped, for hiding the part of a ring behind it: an upright cylinder.
const PED_RADIUS_M: f32 = 0.25;
/// A ped origin stands this high above the ground.
const PED_ORIGIN_ABOVE_GROUND_M: f32 = 1.0;
/// Peds this far outside a ring can still stand between the camera and it.
const PED_OCCLUDE_RANGE_M: f32 = 15.0;

/// Width of a ring's solid band for radius `r` (metres).
pub fn ring_band_width(r: f32) -> f32 {
    (0.09 * r + 0.04).clamp(0.07, 0.16)
}

/// Flat colours of a ring: the area inside the band, the band, and the edge outside it.
#[derive(Clone, Copy, Debug)]
struct RingStyle {
    disc: [u8; 4],
    band: [u8; 4],
    rim: [u8; 4],
}

/// Clip-space `(x, y, z, w)` of a world point (same layout as `world_to_screen`).
fn clip_of(vp: &[[f32; 4]; 4], p: [f32; 3]) -> [f32; 4] {
    let mut c = [0.0f32; 4];
    for (i, ci) in c.iter_mut().enumerate() {
        *ci = vp[0][i] * p[0] + vp[1][i] * p[1] + vp[2][i] * p[2] + vp[3][i];
    }
    c
}

/// Projects a closed world-space polygon to physical canvas pixels, keeping only the part in
/// front of the camera. A convex polygon stays convex. Empty when all of it is behind.
fn project_closed(
    vp: &[[f32; 4]; 4],
    pts: &[[f32; 3]],
    vp_w: f32,
    vp_h: f32,
    scale: f32,
    out: &mut Vec<(f32, f32)>,
) {
    const NEAR_W: f32 = 0.05;
    out.clear();
    let clips: Vec<[f32; 4]> = pts.iter().map(|&p| clip_of(vp, p)).collect();
    let to_px = |c: [f32; 4]| {
        (
            (c[0] / c[3] * 0.5 + 0.5) * vp_w * scale,
            (0.5 - c[1] / c[3] * 0.5) * vp_h * scale,
        )
    };
    let n = clips.len();
    for i in 0..n {
        let (a, b) = (clips[i], clips[(i + 1) % n]);
        let (a_in, b_in) = (a[3] >= NEAR_W, b[3] >= NEAR_W);
        if a_in {
            out.push(to_px(a));
        }
        if a_in != b_in {
            let t = (NEAR_W - a[3]) / (b[3] - a[3]);
            let mut c = [0.0f32; 4];
            for k in 0..4 {
                c[k] = a[k] + (b[k] - a[k]) * t;
            }
            out.push(to_px(c));
        }
    }
    if out.iter().any(|&(x, y)| !x.is_finite() || !y.is_finite()) {
        out.clear();
    }
}

/// Straight-alpha "over" of `rgb` at alpha `a` onto one canvas pixel.
#[inline]
fn blend_over(dst: &mut [u8], rgb: [u8; 3], a: u32) {
    if a == 0 {
        return;
    }
    if dst[3] == 0 {
        dst.copy_from_slice(&[rgb[0], rgb[1], rgb[2], a as u8]);
        return;
    }
    let inv = 255 - a;
    let dst_w = (u32::from(dst[3]) * inv + 127) / 255;
    let out_a = (a + dst_w).clamp(1, 255);
    for k in 0..3 {
        dst[k] = ((u32::from(rgb[k]) * a + u32::from(dst[k]) * dst_w + out_a / 2) / out_a) as u8;
    }
    dst[3] = out_a as u8;
}

/// Per quarter-row `(left, right)` of a convex outline for rows `y0..y0 + rows` (physical
/// pixels); sub-row `k` samples `y = y0 + (k + 0.5) / 4`. Empty sub-rows are `(INF, -INF)`.
fn edge_table(poly: &[(f32, f32)], y0: i32, rows: usize) -> Vec<(f32, f32)> {
    let n_sub = rows * 4;
    let mut t = vec![(f32::INFINITY, f32::NEG_INFINITY); n_sub];
    let n = poly.len();
    if n < 3 {
        return t;
    }
    let top = y0 as f32;
    for i in 0..n {
        let (xa, ya) = poly[i];
        let (xb, yb) = poly[(i + 1) % n];
        if ya == yb {
            continue;
        }
        let (ylo, yhi) = if ya < yb { (ya, yb) } else { (yb, ya) };
        let k0 = (((ylo - top) * 4.0 - 0.5).ceil().max(0.0) as usize).min(n_sub);
        let k1 = (((yhi - top) * 4.0 - 0.5).ceil().max(0.0) as usize).min(n_sub);
        let slope = (xb - xa) / (yb - ya);
        for (k, e) in t.iter_mut().enumerate().take(k1).skip(k0) {
            let y = top + (k as f32 + 0.5) * 0.25;
            let x = xa + (y - ya) * slope;
            e.0 = e.0.min(x);
            e.1 = e.1.max(x);
        }
    }
    t
}

/// Fills nested convex outlines `rim ⊇ outer ⊇ inner` (physical pixels): inside `inner` with
/// `style.disc`, between `outer` and `inner` with `style.band`, between `rim` and `outer` with
/// `style.rim`. Flat colours; only the edges are worked out per pixel (four sub-rows, exact
/// horizontal coverage), the rest are runs of one colour. Returns the pixel box written.
fn raster_ring(
    canvas: &mut OverlayCanvas,
    rim: &[(f32, f32)],
    outer: &[(f32, f32)],
    inner: &[(f32, f32)],
    style: RingStyle,
) -> Option<PixelRect> {
    if rim.len() < 3 {
        return None;
    }
    let (w, h) = (canvas.phys_width as i32, canvas.phys_height as i32);
    let (mut min_x, mut max_x, mut min_y, mut max_y) = (
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::INFINITY,
        f32::NEG_INFINITY,
    );
    for &(x, y) in rim {
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    let y0 = (min_y.floor() as i32).clamp(0, h);
    let y1 = (max_y.ceil() as i32).clamp(0, h);
    let bx0 = (min_x.floor() as i32).clamp(0, w);
    let bx1 = (max_x.ceil() as i32).clamp(0, w);
    if y0 >= y1 || bx0 >= bx1 {
        return None;
    }
    // Nothing drawn under this ring yet (the usual case): pixels are written, not blended.
    let fresh = PixelRect::new(bx0 as u32, y0 as u32, bx1 as u32, y1 as u32).is_some_and(|b| {
        !canvas
            .drawn
            .as_slice()
            .iter()
            .any(|r| r.x0 < b.x1 && b.x0 < r.x1 && r.y0 < b.y1 && b.y0 < r.y1)
    });
    let rows = (y1 - y0) as usize;
    let (t_rim, t_out, t_in) = (
        edge_table(rim, y0, rows),
        edge_table(outer, y0, rows),
        edge_table(inner, y0, rows),
    );
    let stride = canvas.phys_width as usize * 4;
    let put = |px: &mut [u8], c: [u8; 4]| {
        if fresh || px[3] == 0 {
            px.copy_from_slice(&c);
        } else {
            blend_over(px, [c[0], c[1], c[2]], u32::from(c[3]));
        }
    };
    let cov = |(lo, hi): (f32, f32), x: f32| (hi.min(x + 1.0) - lo.max(x)).clamp(0.0, 1.0);
    let mut written: Option<PixelRect> = None;
    for r in 0..rows {
        let py = y0 + r as i32;
        let ks = r * 4..r * 4 + 4;
        let any = |t: &[(f32, f32)]| {
            t[ks.clone()]
                .iter()
                .fold((f32::INFINITY, f32::NEG_INFINITY), |a, e| {
                    (a.0.min(e.0), a.1.max(e.1))
                })
        };
        let full = |t: &[(f32, f32)]| {
            t[ks.clone()]
                .iter()
                .fold((f32::NEG_INFINITY, f32::INFINITY), |a, e| {
                    (a.0.max(e.0), a.1.min(e.1))
                })
        };
        let rim_any = any(&t_rim);
        if rim_any.0 >= rim_any.1 {
            continue;
        }
        let x0 = (rim_any.0.floor() as i32).clamp(0, w);
        let x1 = (rim_any.1.ceil() as i32).clamp(0, w);
        if x0 >= x1 {
            continue;
        }
        // Runs of one colour: pixels wholly in the band (inside `outer`, clear of `inner`) and
        // wholly in the disc (inside `inner`), on all four sub-rows.
        let (of, ia, inf) = (full(&t_out), any(&t_in), full(&t_in));
        let px_in =
            |(lo, hi): (f32, f32)| ((lo.ceil() as i32).max(x0), (hi.floor() as i32).min(x1));
        let (o_lo, o_hi) = px_in(of);
        let mut runs: [(i32, i32, [u8; 4]); 3] = [(0, 0, style.band); 3];
        if ia.0 < ia.1 {
            let (ia_lo, ia_hi) = ((ia.0.floor() as i32).max(x0), (ia.1.ceil() as i32).min(x1));
            runs[0] = (o_lo, o_hi.min(ia_lo), style.band);
            let (d_lo, d_hi) = px_in(inf);
            runs[1] = (d_lo, d_hi, style.disc);
            runs[2] = (o_lo.max(ia_hi), o_hi, style.band);
        } else {
            runs[0] = (o_lo, o_hi, style.band);
        }
        let row = py as usize * stride;
        let edge_px = |canvas: &mut OverlayCanvas, from: i32, to: i32| {
            for px in from.max(x0)..to.min(x1) {
                let x = px as f32;
                let (mut cr, mut co, mut ci) = (0.0f32, 0.0f32, 0.0f32);
                for k in ks.clone() {
                    cr += cov(t_rim[k], x);
                    co += cov(t_out[k], x);
                    ci += cov(t_in[k], x);
                }
                let cr = cr * 0.25;
                let co = (co * 0.25).min(cr);
                let ci = (ci * 0.25).min(co);
                let parts = [
                    (style.disc, ci),
                    (style.band, co - ci),
                    (style.rim, cr - co),
                ];
                let a: f32 = parts.iter().map(|(c, f)| f32::from(c[3]) * f).sum();
                if a < 0.5 {
                    continue;
                }
                let mut rgb = [0.0f32; 3];
                for (c, f) in parts {
                    let wgt = f32::from(c[3]) * f;
                    for (k, v) in rgb.iter_mut().enumerate() {
                        *v += f32::from(c[k]) * wgt;
                    }
                }
                let c = rgb.map(|v| (v / a + 0.5) as u8); // saturating, rounds without libm
                let off = row + px as usize * 4;
                put(
                    &mut canvas.pixels[off..off + 4],
                    [c[0], c[1], c[2], (a + 0.5) as u8],
                );
            }
        };
        let mut at = x0;
        for (lo, hi, c) in runs {
            if lo >= hi {
                continue;
            }
            edge_px(canvas, at, lo);
            if c[3] > 0 {
                let span = &mut canvas.pixels[row + lo as usize * 4..row + hi as usize * 4];
                if fresh {
                    for px in span.chunks_exact_mut(4) {
                        px.copy_from_slice(&c);
                    }
                } else {
                    for px in span.chunks_exact_mut(4) {
                        put(px, c);
                    }
                }
            }
            at = hi;
        }
        edge_px(canvas, at, x1);
        written = union_opt(
            written,
            PixelRect::new(x0 as u32, py as u32, x1 as u32, py as u32 + 1),
        );
    }
    if let Some(r) = written {
        canvas.mark_drawn(r.x0, r.y0, r.x1, r.y1);
    }
    written
}

fn union_opt(a: Option<PixelRect>, b: Option<PixelRect>) -> Option<PixelRect> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.union(b)),
        (a, None) => a,
        (None, b) => b,
    }
}

/// Points of an ellipse with radii `(rx, ry)` around `(cx, cy)` lying on `plane`, `lift`
/// above it.
fn ellipse_on_plane(
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
    plane: crate::marker_ground::GroundPlane,
    lift: f32,
) -> [[f32; 3]; RING_SEGMENTS] {
    std::array::from_fn(|i| {
        let a = i as f32 * std::f32::consts::TAU / RING_SEGMENTS as f32;
        let (dx, dy) = (rx * a.cos(), ry * a.sin());
        [cx + dx, cy + dy, plane.z_at(dx, dy) + lift]
    })
}

/// A standing ped as upright capsules above its ground: `(bottom, top, radius)` in metres.
/// Legs, torso with the upper arms, neck and head; tight on purpose, because a cut-out wider
/// than the body shows as a hole in the ring.
const PED_SHAPE: [(f32, f32, f32); 4] = [
    (0.14, 0.86, 0.14),
    (0.86, 1.38, 0.2),
    (1.38, 1.56, 0.075),
    (1.65, 1.65, 0.12),
];

/// One of [`PED_SHAPE`]'s capsules on screen (physical pixels): the axis from `a` to `b`, the
/// radius at each end and the width of its soft edge.
#[derive(Clone, Copy)]
struct ScreenCapsule {
    a: (f32, f32),
    b: (f32, f32),
    ra: f32,
    rb: f32,
    soft: f32,
    inv_soft: f32,
    /// `1 / |b - a|²`, or 0 for a sphere.
    inv_len2: f32,
    /// Screen box the capsule and its soft edge stay within: `(x0, y0, x1, y1)`.
    bounds: (f32, f32, f32, f32),
}

impl ScreenCapsule {
    fn new(a: (f32, f32), b: (f32, f32), ra: f32, rb: f32) -> Self {
        // Soft edge: a quarter of the radius, at least about a pixel.
        let soft = (ra.min(rb) * 0.25).max(1.25);
        let (ea, eb) = (ra + soft, rb + soft);
        let bounds = (
            (a.0 - ea).min(b.0 - eb),
            (a.1 - ea).min(b.1 - eb),
            (a.0 + ea).max(b.0 + eb),
            (a.1 + ea).max(b.1 + eb),
        );
        let len2 = (b.0 - a.0).powi(2) + (b.1 - a.1).powi(2);
        let inv_len2 = if len2 > 1e-6 { len2.recip() } else { 0.0 };
        Self {
            a,
            b,
            ra,
            rb,
            soft,
            inv_soft: soft.recip(),
            inv_len2,
            bounds,
        }
    }

    /// Where row `y` can touch the capsule or its soft edge: an `(x0, x1)` that contains every
    /// such pixel centre (a little more near slanted ends).
    fn row_span(&self, y: f32) -> Option<(f32, f32)> {
        let (bx0, by0, bx1, by1) = self.bounds;
        if y < by0 || y > by1 {
            return None;
        }
        let (ea, eb) = (self.ra + self.soft, self.rb + self.soft);
        let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
        for (c, r) in [(self.a, ea), (self.b, eb)] {
            let dy = y - c.1;
            if dy.abs() < r {
                let h = (r * r - dy * dy).sqrt();
                lo = lo.min(c.0 - h);
                hi = hi.max(c.0 + h);
            }
        }
        // The sides: a point at distance r from the axis lies at most r / cos(slant) beside
        // the axis on its row, also just past either end.
        let (dx, dy) = (self.b.0 - self.a.0, self.b.1 - self.a.1);
        let len = (dx * dx + dy * dy).sqrt();
        if len > 1e-3 {
            let t = if dy.abs() > 1e-6 {
                ((y - self.a.1) / dy).clamp(0.0, 1.0)
            } else {
                0.5
            };
            let x = self.a.0 + t * dx;
            let half = if dy.abs() > 1e-3 * len {
                ea.max(eb) * len / dy.abs()
            } else {
                f32::INFINITY
            };
            lo = lo.min(x - half);
            hi = hi.max(x + half);
        }
        let (lo, hi) = (lo.max(bx0), hi.min(bx1));
        (lo < hi).then_some((lo, hi))
    }

    /// Part of row `y` the capsule covers fully (past its soft edge), if any: every pixel centre
    /// in it has a cover of 1 (a little less than all such pixels).
    fn row_core(&self, y: f32) -> Option<(f32, f32)> {
        let (dx, dy) = (self.b.0 - self.a.0, self.b.1 - self.a.1);
        let len = (dx * dx + dy * dy).sqrt();
        // Fully covered within `r - soft / 2` of the axis (the smaller end's r).
        let r_in = self.ra.min(self.rb) - 0.5 * self.soft;
        if len < 1e-3 || dy.abs() < 1e-3 * len || r_in <= 0.0 {
            return None;
        }
        let t = (y - self.a.1) / dy;
        // A point h beside the axis on this row is h * |dy| / len from it, and its nearest axis
        // point is h * |dx| / len further along: keep that within the segment.
        let h = r_in * len / dy.abs();
        let slack = h * dx.abs() / (len * len);
        if t < slack || t > 1.0 - slack {
            return None;
        }
        let x = self.a.0 + t * dx;
        Some((x - h, x + h))
    }

    /// How much of pixel centre `(x, y)` the capsule covers, 0 to 1, soft at its edge.
    fn cover(&self, x: f32, y: f32) -> f32 {
        let (x0, y0, x1, y1) = self.bounds;
        if x < x0 || x > x1 || y < y0 || y > y1 {
            return 0.0;
        }
        let (dx, dy) = (self.b.0 - self.a.0, self.b.1 - self.a.1);
        let t = (((x - self.a.0) * dx + (y - self.a.1) * dy) * self.inv_len2).clamp(0.0, 1.0);
        let (ex, ey) = (x - (self.a.0 + t * dx), y - (self.a.1 + t * dy));
        let d = (ex * ex + ey * ey).sqrt();
        let r = self.ra + t * (self.rb - self.ra);
        ((r - d) * self.inv_soft + 0.5).clamp(0.0, 1.0)
    }
}

/// Removes ring pixels that a ped standing at the ring's level hides, in it or between it and
/// the camera. Ground behind a ped lands on screen inside the ped's outline, ground in front
/// of it below the feet; so the ring fades out inside a body-shaped outline (capsules for the
/// legs, torso, neck and head), with soft edges that hide the small mismatch between that
/// shape and the real pose.
#[allow(clippy::too_many_arguments)]
fn hide_ring_behind_peds(
    canvas: &mut OverlayCanvas,
    cam: &CameraProjectionSnapshot,
    vp_w: f32,
    vp_h: f32,
    center: [f32; 2],
    plane: crate::marker_ground::GroundPlane,
    reach: [f32; 2],
    peds: &[[f32; 3]],
    drawn: PixelRect,
) {
    let c = cam.cam_pos;
    let scale = canvas.dpi_scale;
    let stride = canvas.phys_width as usize * 4;
    let to_screen = |wp: [f32; 3]| {
        crate::overlay_d3d12::world_to_screen(wp, &cam.view_proj, vp_w, vp_h)
            .map(|(x, y, _)| (x * scale, y * scale))
    };
    'peds: for p in peds {
        let (pdx, pdy) = (p[0] - center[0], p[1] - center[1]);
        // The ring's ground under the ped, or at the ring's edge nearest a ped outside it.
        let outside = (pdx / reach[0]).powi(2) + (pdy / reach[1]).powi(2);
        let k = if outside > 1.0 {
            outside.sqrt().recip()
        } else {
            1.0
        };
        let ground = plane.z_at(pdx * k, pdy * k);
        let near_ring = pdx.hypot(pdy) <= reach[0].max(reach[1]) + PED_OCCLUDE_RANGE_M;
        let standing_here = (p[2] - PED_ORIGIN_ABOVE_GROUND_M - ground).abs() < 0.8;
        let (tx, ty) = (p[0] - c[0], p[1] - c[1]);
        let away = tx.hypot(ty);
        if !near_ring || !standing_here || away <= PED_RADIUS_M {
            continue;
        }
        // Sideways as seen from the camera, to measure each capsule's radius on screen.
        let side = (ty / away, -tx / away);
        let mut caps = [ScreenCapsule::new((0.0, 0.0), (0.0, 0.0), 0.0, 0.0); PED_SHAPE.len()];
        for (cap, &(lo, hi, r)) in caps.iter_mut().zip(PED_SHAPE.iter()) {
            let end = |z: f32| [p[0], p[1], ground + z];
            let off = |z: f32| [p[0] + side.0 * r, p[1] + side.1 * r, ground + z];
            let (Some(a), Some(b), Some(ae), Some(be)) = (
                to_screen(end(lo)),
                to_screen(end(hi)),
                to_screen(off(lo)),
                to_screen(off(hi)),
            ) else {
                continue 'peds;
            };
            let ra = (ae.0 - a.0).hypot(ae.1 - a.1);
            let rb = (be.0 - b.0).hypot(be.1 - b.1);
            *cap = ScreenCapsule::new(a, b, ra, rb);
        }
        // Capsule by capsule, row by row over just its span; where capsules overlap their
        // fades multiply, which only matters in the soft edges.
        let clamp_x = |v: f32| (v.max(drawn.x0 as f32) as u32).min(drawn.x1);
        let clamp_y = |v: f32| (v.max(drawn.y0 as f32) as u32).min(drawn.y1);
        for cap in &caps {
            let (by0, by1) = (clamp_y(cap.bounds.1.floor()), clamp_y(cap.bounds.3.ceil()));
            for py in by0..by1 {
                let fy = py as f32 + 0.5;
                let Some((lo, hi)) = cap.row_span(fy) else {
                    continue;
                };
                let row = py as usize * stride;
                // Pixels whose centres are in the core are cleared outright.
                let (core_lo, core_hi) = cap.row_core(fy).map_or((u32::MAX, 0), |(l, h)| {
                    (clamp_x((l - 0.5).ceil()), clamp_x((h - 0.5).floor() + 1.0))
                });
                for px in clamp_x((lo - 0.5).floor())..clamp_x((hi - 0.5).ceil() + 1.0) {
                    let off = row + px as usize * 4;
                    if canvas.pixels[off + 3] == 0 {
                        continue;
                    }
                    if px >= core_lo && px < core_hi {
                        canvas.pixels[off..off + 4].copy_from_slice(&[0; 4]);
                        continue;
                    }
                    let covered = cap.cover(px as f32 + 0.5, fy);
                    if covered <= 0.0 {
                        continue;
                    }
                    // `+ 0.5` then truncate: rounds without a libm call.
                    let a = &mut canvas.pixels[off + 3];
                    *a = (f32::from(*a) * (1.0 - covered) + 0.5) as u8;
                    if *a == 0 {
                        canvas.pixels[off..off + 3].copy_from_slice(&[0; 3]);
                    }
                }
            }
        }
    }
}

/// Draws a marker's ring lying on the ground: a soft flat fill inside a solid band with a thin
/// dark edge, perspective-correct, following the fitted ground plane, faded out towards its
/// draw distance and hidden behind players standing in it. Kind `2` adds a thinner ring at
/// the marker's height.
fn draw_ground_ring(
    canvas: &mut OverlayCanvas,
    cam: &CameraProjectionSnapshot,
    vp_w: f32,
    vp_h: f32,
    m: &WorldMarkerRender,
    peds: &[[f32; 3]],
    col: [u8; 4],
) {
    let rx = m.scale[0].clamp(0.15, 25.0);
    let ry = m.scale[1].clamp(0.15, 25.0);
    let rz = m.scale[2].clamp(0.15, 25.0);
    let plane = m
        .ground
        .unwrap_or(crate::marker_ground::GroundPlane::level(m.pos[2]));
    let center = [m.pos[0], m.pos[1], plane.z];
    let max_d = m.draw_dist.clamp(1.0, RING_MAX_DIST_M);
    let dist = dist_3d(cam.cam_pos, center);
    // Distance fade, times the colour's alpha (lowered for a ring behind a wall).
    let fade = ((max_d - dist) / (0.25 * max_d)).clamp(0.0, 1.0) * (f32::from(col[3]) / 255.0);
    if !dist.is_finite() || fade <= 0.0 {
        return;
    }
    let alpha = |a: f32| (a * fade).round() as u8;
    let band_w = ring_band_width(rx.min(ry));
    let rgb = [col[0], col[1], col[2]];
    let scale = canvas.dpi_scale;
    let vp = &cam.view_proj;
    let (mut rim, mut outer, mut inner) = (Vec::new(), Vec::new(), Vec::new());
    let mut ring_at =
        |canvas: &mut OverlayCanvas, lift: f32, width: f32, rim_w: f32, style: RingStyle| {
            let e = |d: f32| ellipse_on_plane(center[0], center[1], rx + d, ry + d, plane, lift);
            project_closed(vp, &e(rim_w), vp_w, vp_h, scale, &mut rim);
            project_closed(vp, &e(0.0), vp_w, vp_h, scale, &mut outer);
            project_closed(vp, &e(-width), vp_w, vp_h, scale, &mut inner);
            raster_ring(canvas, &rim, &outer, &inner, style)
        };
    let drawn = ring_at(
        canvas,
        RING_LIFT_M,
        band_w,
        RING_RIM_M,
        RingStyle {
            disc: [rgb[0], rgb[1], rgb[2], alpha(46.0)],
            band: [rgb[0], rgb[1], rgb[2], alpha(215.0)],
            rim: [12, 16, 22, alpha(70.0)],
        },
    );
    if let Some(drawn) = drawn {
        hide_ring_behind_peds(
            canvas,
            cam,
            vp_w,
            vp_h,
            [center[0], center[1]],
            plane,
            [rx + RING_RIM_M, ry + RING_RIM_M],
            peds,
            drawn,
        );
    }
    if m.kind == 2 {
        ring_at(
            canvas,
            rz,
            band_w * 0.6,
            0.0,
            RingStyle {
                disc: [0; 4],
                band: [rgb[0], rgb[1], rgb[2], alpha(110.0)],
                rim: [0; 4],
            },
        );
    }
}

/// The player's own name in a small card to the right of the pause map cursor (`x`, `y` in canvas
/// coordinates), kept on screen. Nothing is drawn without a name or a cursor position.
pub fn render_map_self_label(canvas: &mut OverlayCanvas, name: &str, x: i32, y: i32) {
    let name = name.trim();
    if name.is_empty() || x < 0 || y < 0 {
        return;
    }
    let label: String = name.chars().take(32).collect();
    let (tw, th) = OverlayCanvas::measure_text(&label, OverlayFont::SegoeUi, 16, 700);
    let (pad_x, pad_y) = (12, 7);
    let (bw, bh) = (tw + 2 * pad_x, th + 2 * pad_y);
    let (w, h) = (canvas.width as i32, canvas.height as i32);
    // Clear of the game's cursor ring (about 24 px across at 1080p).
    let mut bx = x + 28;
    if bx + bw > w - 8 {
        bx = x - 28 - bw;
    }
    let by = (y - bh / 2).clamp(8, (h - bh - 8).max(8));
    canvas.fill_rect(bx, by, bw, bh, COL_BG_SURFACE);
    canvas.stroke_rect(bx, by, bw, bh, 1, COL_BORDER);
    canvas.draw_text_styled(
        bx + pad_x,
        by + pad_y,
        &label,
        OverlayFont::SegoeUi,
        16,
        700,
        COL_TEXT_PRIMARY,
    );
}

pub fn render_world_3d_overlay(canvas: &mut OverlayCanvas, hud: &InWorldHudSnapshot) {
    let vp_w = canvas.width as f32;
    let vp_h = canvas.height as f32;

    if let Some(cam) = hud.camera {
        // Players standing in a ring hide the part of it behind them: the local player and
        // every remote player with a nametag (`world_pos` is 1.15 m above the ped's origin).
        let peds: Vec<[f32; 3]> = std::iter::once(hud.local_pos)
            .chain(
                hud.nametags
                    .iter()
                    .map(|t| [t.world_pos[0], t.world_pos[1], t.world_pos[2] - 1.15]),
            )
            .filter(|p| p.iter().all(|v| v.is_finite()) && *p != [0.0; 3])
            .collect();
        // 1. 3D Ground Markers (rings on the ground, chevrons).
        for m in &hud.world_markers {
            let max_d = m.draw_dist.clamp(1.0, 500.0);
            let dist = dist_3d(cam.cam_pos, m.pos);
            if !dist.is_finite() || dist > max_d {
                continue;
            }
            // Behind a wall: faded by the game thread's line probe.
            let visible = m.visible.clamp(0.0, 1.0);
            if visible <= 0.02 {
                continue;
            }
            let rx = m.scale[0].clamp(0.15, 25.0);
            let rz = m.scale[2].clamp(0.15, 25.0);
            let alpha = (visible * 255.0).round() as u8;
            let col = if m.color[3] == 0 {
                [
                    COL_ACCENT_BLUE[0],
                    COL_ACCENT_BLUE[1],
                    COL_ACCENT_BLUE[2],
                    alpha,
                ]
            } else {
                [m.color[0], m.color[1], m.color[2], alpha]
            };

            match m.kind {
                // Chevron / floating diamond marker above world point.
                1 => {
                    let top = [m.pos[0], m.pos[1], m.pos[2] + rz * 1.4];
                    let bot = [m.pos[0], m.pos[1], m.pos[2] + rz * 0.4];
                    let left = [m.pos[0] - rx * 0.5, m.pos[1], m.pos[2] + rz * 0.9];
                    let right = [m.pos[0] + rx * 0.5, m.pos[1], m.pos[2] + rz * 0.9];
                    let pts = [top, right, bot, left];
                    let mut proj = [None; 4];
                    for (i, p) in pts.iter().enumerate() {
                        proj[i] =
                            crate::overlay_d3d12::world_to_screen(*p, &cam.view_proj, vp_w, vp_h);
                    }
                    for i in 0..4 {
                        if let (Some((x0, y0, _)), Some((x1, y1, _))) = (proj[i], proj[(i + 1) % 4])
                        {
                            canvas.draw_line(
                                x0.round() as i32,
                                y0.round() as i32,
                                x1.round() as i32,
                                y1.round() as i32,
                                2,
                                col,
                            );
                        }
                    }
                }
                // Ground ring (0) or tall zone ring (2): lies on the ground under the marker.
                _ => {
                    draw_ground_ring(canvas, &cam, vp_w, vp_h, m, &peds, col);
                }
            }
        }

        // 2. Floating 3D World Prompts & `DrawText3D` (`#171A21` + `1px #2E3A4B`).
        let mut projected_texts: Vec<(f32, i32, i32, &str)> = Vec::new();
        for wt in &hud.world_texts {
            if wt.text.is_empty() {
                continue;
            }
            let max_d = wt.max_dist.clamp(1.0, 250.0);
            let dist = dist_3d(cam.cam_pos, wt.pos);
            if !dist.is_finite() || dist > max_d {
                continue;
            }
            if let Some((sx, sy, _)) =
                crate::overlay_d3d12::world_to_screen(wt.pos, &cam.view_proj, vp_w, vp_h)
            {
                if sx < -200.0 || sx > vp_w + 200.0 || sy < -64.0 || sy > vp_h + 64.0 {
                    continue;
                }
                projected_texts.push((
                    dist,
                    sx.round() as i32,
                    sy.round() as i32,
                    wt.text.as_str(),
                ));
            }
        }
        // Back-to-front ordering so nearer prompts draw over farther ones cleanly.
        projected_texts.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (_, sx, sy, text) in projected_texts {
            let (tw, th) = OverlayCanvas::measure_text(text, OverlayFont::SegoeUi, 14, 600);
            let pad_x = 10;
            let pad_y = 5;
            let bw = (tw + pad_x * 2).clamp(48, 380);
            let bh = (th + pad_y * 2).max(24);
            let bx = sx - bw / 2;
            let by = sy - bh / 2;
            canvas.fill_rect(bx, by, bw, bh, COL_BG_APP);
            canvas.stroke_rect(bx, by, bw, bh, 1, COL_CONSOLE_BORDER);
            canvas.draw_text_clipped(
                bx + pad_x,
                by + (bh - th) / 2,
                bw - pad_x * 2,
                text,
                OverlayFont::SegoeUi,
                14,
                600,
                COL_TEXT_PRIMARY,
            );
        }

        // 3. Overhead Player Nametags (within 25 m: `Name (#ID)`, downed, voice; no health).
        let mut projected_tags: Vec<(f32, i32, i32, &NametagRender)> = Vec::new();
        for tag in &hud.nametags {
            let dist = dist_3d(cam.cam_pos, tag.world_pos);
            if !dist.is_finite() || dist > NAMETAG_MAX_DIST {
                continue;
            }
            if let Some((sx, sy, _)) =
                crate::overlay_d3d12::world_to_screen(tag.world_pos, &cam.view_proj, vp_w, vp_h)
            {
                if sx < -180.0 || sx > vp_w + 180.0 || sy < -80.0 || sy > vp_h + 80.0 {
                    continue;
                }
                projected_tags.push((dist, sx.round() as i32, sy.round() as i32, tag));
            }
        }
        projected_tags.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (_, sx, sy, tag) in projected_tags {
            let label = format!("{} (#{})", tag.name, tag.player_id);
            let (tw, th) = OverlayCanvas::measure_text(&label, OverlayFont::SegoeUi, 14, 600);
            let voice_extra = if tag.speaking { 18 } else { 0 };
            let downed_extra = if tag.downed { 64 } else { 0 };
            let pad_x = 8;
            let bw = (tw + pad_x * 2 + voice_extra + downed_extra).clamp(96, 300);
            let bh = th + 12;
            let bx = sx - bw / 2;
            let by = sy - bh;

            // Flat Industrial #171A21 badge + 1px #2E3A4B border.
            canvas.fill_rect(bx, by, bw, bh, COL_BG_APP);
            canvas.stroke_rect(bx, by, bw, bh, 1, COL_CONSOLE_BORDER);

            let mut text_x = bx + pad_x;
            if tag.speaking {
                // Crisp 3-bar flat speaker activity icon (#38B261).
                let iy = by + 6;
                canvas.fill_rect(text_x, iy + 5, 3, 5, COL_STATUS_ONLINE);
                canvas.fill_rect(text_x + 4, iy + 2, 3, 8, COL_STATUS_ONLINE);
                canvas.fill_rect(text_x + 8, iy, 3, 10, COL_STATUS_ONLINE);
                text_x += voice_extra;
            }

            canvas.draw_text_clipped(
                text_x,
                by + 4,
                (bw - (text_x - bx) - pad_x - downed_extra).max(20),
                &label,
                OverlayFont::SegoeUi,
                14,
                600,
                COL_TEXT_PRIMARY,
            );

            if tag.downed {
                let dx = bx + bw - downed_extra;
                let dy = by + 4;
                canvas.fill_rect(dx, dy, 56, 16, COL_DANGER);
                canvas.draw_text_clipped(
                    dx + 4,
                    dy + 1,
                    48,
                    "DOWNED",
                    OverlayFont::SegoeUi,
                    11,
                    700,
                    COL_TEXT_PRIMARY,
                );
            }
        }
    }

    // 4. Fallback 2D Compass / Radar Blip strip (active only when native minimap blips unavailable).
    if !hud.radar_blips.is_empty()
        && let Some(cam) = hud.camera
    {
        let compass_w = 340;
        let compass_h = 22;
        let cx0 = (canvas.width as i32 - compass_w) / 2;
        let cy0 = 58;
        canvas.fill_rect(cx0, cy0, compass_w, compass_h, COL_BG_APP);
        canvas.stroke_rect(cx0, cy0, compass_w, compass_h, 1, COL_CONSOLE_BORDER);

        let cam_yaw = cam.cam_fwd[1].atan2(cam.cam_fwd[0]);
        for blip in hud.radar_blips.iter().take(16) {
            let dx = blip.pos[0] - cam.cam_pos[0];
            let dy = blip.pos[1] - cam.cam_pos[1];
            let target_yaw = dy.atan2(dx);
            let mut rel = target_yaw - cam_yaw;
            while rel > std::f32::consts::PI {
                rel -= std::f32::consts::TAU;
            }
            while rel < -std::f32::consts::PI {
                rel += std::f32::consts::TAU;
            }
            // Map [-PI/2, +PI/2] across compass bar.
            let norm = (rel / (std::f32::consts::FRAC_PI_2)).clamp(-1.0, 1.0);
            let px = cx0 + compass_w / 2 - (norm * ((compass_w / 2 - 10) as f32)).round() as i32;
            let col = if blip.color[3] == 0 {
                COL_ACCENT_BLUE
            } else {
                [blip.color[0], blip.color[1], blip.color[2], 0xFF]
            };
            canvas.fill_rect(px - 3, cy0 + 7, 6, 8, col);
        }
    }
}

/// Compact 5x7 uppercase/ASCII bitmap font fallback used ONLY on non-Windows/headless builds.
fn bitmap_glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x0E, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '$' => [0x04, 0x0F, 0x14, 0x0E, 0x05, 0x1E, 0x04],
        '#' => [0x0A, 0x1F, 0x0A, 0x0A, 0x1F, 0x0A, 0x00],
        '[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        ']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '>' => [0x10, 0x08, 0x04, 0x02, 0x04, 0x08, 0x10],
        '|' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        _ => [0x00; 7],
    }
}

/// `gadget` argument: a handheld item's name, or `off` / `none` / `away` (or nothing) for empty
/// hands (`Some(0)`); `None` for anything else.
pub fn parse_gadget_arg(arg: &str) -> Option<u32> {
    match arg.trim().to_ascii_lowercase().as_str() {
        "" | "off" | "none" | "away" => Some(0),
        name => americasm_proto::game_weapons::handheld_item_named(name),
    }
}

#[cfg(test)]
mod gadget_command_tests {
    use super::parse_gadget_arg;

    #[test]
    fn gadget_names_and_off() {
        assert_eq!(parse_gadget_arg(" binoculars"), Some(0xA120_AF7B));
        assert_eq!(parse_gadget_arg("ROD"), Some(0xCCCA_787D));
        assert_eq!(parse_gadget_arg("off"), Some(0));
        assert_eq!(parse_gadget_arg(""), Some(0));
        assert_eq!(parse_gadget_arg("rpg"), None);
    }
}

#[cfg(test)]
mod browser_perf_tests {
    use super::*;

    fn sample_listing(idx: usize) -> ServerListing {
        ServerListing {
            server_id: format!("srv-{idx}"),
            name: format!("Leonida RP #{idx}"),
            endpoint: format!("127.0.0.1:{}", 30120 + idx),
            players: (idx % 32) as u16,
            max_players: 64,
            tags: vec!["rp".to_owned()],
            profile: ServerProfile::default(),
            last_seen_unix: 1_700_000_000,
        }
    }

    #[test]
    fn switching_server_drops_the_old_servers_chat_and_panels() {
        let mut ui = StandaloneOverlayUi::new("https://masterlist.example/servers");
        ui.begin_loading("127.0.0.1:30140", "Server A");
        ui.push_chat_line("[Garage] Bought sultan for $2500");
        ui.chat_open = true;
        ui.chat_input = "/garage sp".to_owned();
        ui.creator_open = true;
        // A repeated begin for the server already loading keeps its state.
        ui.begin_loading("127.0.0.1:30140", "Server A");
        assert_eq!(ui.chat_history.len(), 1);
        ui.begin_loading("127.0.0.1:30150", "Server B");
        assert!(ui.chat_history.is_empty(), "server A's chat leaked into B");
        assert!(ui.chat_input.is_empty());
        assert!(!ui.chat_open && !ui.creator_open);
    }

    #[test]
    fn idle_browser_skips_100_consecutive_renders_and_uploads() {
        let mut ui = StandaloneOverlayUi::new("https://masterlist.example/servers");
        ui.servers = (0..12).map(sample_listing).collect();
        let mut canvas = OverlayCanvas::new(1280, 720);
        let hud = InWorldHudSnapshot::default();

        // Initial frame must render once and populate hit_rects.
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
        assert_eq!(ui.render_count(), 1);
        assert_eq!(ui.skipped_render_count(), 0);
        assert!(!ui.hit_rects.is_empty());

        // 100 consecutive idle frames must trigger ZERO re-rasterizations & ZERO GPU uploads.
        let mut uploads = 0usize;
        for _ in 0..100 {
            if ui.render_if_dirty(&mut canvas, &hud, false) {
                uploads += 1;
            }
        }
        assert_eq!(uploads, 0, "100 idle frames must produce 0 uploads");
        assert_eq!(ui.render_count(), 1);
        assert_eq!(ui.skipped_render_count(), 100);
    }

    #[test]
    fn hover_scroll_and_typing_immediately_invalidate_fingerprint() {
        let mut ui = StandaloneOverlayUi::new("https://masterlist.example/servers");
        ui.servers = (0..20).map(sample_listing).collect();
        let mut canvas = OverlayCanvas::new(1280, 720);
        let hud = InWorldHudSnapshot::default();

        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
        assert!(!ui.render_if_dirty(&mut canvas, &hud, false));

        // 1. Hovering a clickable button/row invalidates immediately and re-renders in 1 frame.
        let (btn_rect, _) = ui
            .hit_rects
            .iter()
            .find(|(_, act)| matches!(act, HitAction::ClickRefresh))
            .copied()
            .expect("refresh button hit rect");
        ui.on_mouse_move(btn_rect.x + 2, btn_rect.y + 2);
        assert!(
            ui.render_if_dirty(&mut canvas, &hud, false),
            "hovering Refresh must invalidate immediately"
        );
        // Staying hovered on the same button on the next frame skips re-render.
        assert!(!ui.render_if_dirty(&mut canvas, &hud, false));

        // 2. Mouse wheel scroll invalidates immediately and re-renders in 1 frame.
        ui.scroll_offset = ui.scroll_offset.saturating_add(1);
        assert!(
            ui.render_if_dirty(&mut canvas, &hud, false),
            "scroll change must invalidate immediately"
        );
        assert!(!ui.render_if_dirty(&mut canvas, &hud, false));

        // 3. Typing into search immediately invalidates and re-renders in 1 frame.
        ui.search_query.push_str("RP");
        assert!(
            ui.render_if_dirty(&mut canvas, &hud, false),
            "typing into search must invalidate immediately"
        );

        // 4. Resize (force = true or different canvas WxH) immediately re-renders.
        canvas.resize(1920, 1080);
        assert!(
            ui.render_if_dirty(&mut canvas, &hud, false),
            "viewport resize must invalidate immediately"
        );
    }

    #[test]
    fn glyph_blit_matches_straight_alpha_at_every_clipped_edge() {
        let glyph = CachedGlyph {
            width: 5,
            height: 3,
            advance: 5,
            alpha: vec![0, 1, 127, 254, 255, 255, 194, 66, 128, 1, 0, 0, 127, 255, 0],
        };
        for alpha in [0, 1, 127, 254, 255] {
            for background in [[0; 4], [83, 4, 17, 91], [1, 2, 3, 255]] {
                for (x, y, limit) in [(-2, -1, 6), (0, 0, 3), (2, 2, 10), (6, 1, 1), (0, 4, 9)] {
                    let mut canvas = OverlayCanvas::new(6, 4);
                    canvas.clear(background);
                    canvas.ack_upload();
                    let mut expected = canvas.pixels.clone();
                    for (i, dst) in expected.chunks_exact_mut(4).enumerate() {
                        let dx = i as i32 % 6 - x;
                        let dy = i as i32 / 6 - y;
                        if (0..5).contains(&dx) && dx < limit && (0..3).contains(&dy) {
                            let coverage = u32::from(glyph.alpha[(dy * 5 + dx) as usize]);
                            let a = (coverage * u32::from(alpha) + 127) / 255;
                            blend_over(dst, [10, 131, 224], a);
                        }
                    }
                    canvas.blit_glyph_alpha(x, y, limit, &glyph, [10, 131, 224, alpha]);
                    assert_eq!(canvas.pixels, expected);
                    if alpha == 0 || x >= 6 || y >= 4 {
                        assert!(canvas.pending_upload().is_none());
                    }
                }
            }
        }
    }

    #[test]
    fn measuring_a_label_locks_the_cache_once() {
        CACHE_LOCKS.set(0);
        OverlayCanvas::measure_text("Riverside 14 (#15)", OverlayFont::SegoeUi, 14, 600);
        assert_eq!(CACHE_LOCKS.get(), 1);
    }

    #[test]
    fn glyph_cache_hits_cleanly_and_bounds_lru_growth() {
        let mut cache = GlyphCache::new(4);
        let mut rasterize_calls = 0u64;
        let make_key = |ch| GlyphKey {
            font: OverlayFont::Outfit,
            px_size: 16,
            weight: 500,
            ch,
        };

        // Insert 4 distinct glyphs -> 4 misses, 0 hits.
        for ch in ['A', 'B', 'C', 'D'] {
            let _ = cache.get_or_insert_with(make_key(ch), |k| {
                rasterize_calls += 1;
                rasterize_bitmap_fallback_glyph(k.px_size, k.ch)
            });
        }
        assert_eq!(cache.len(), 4);
        assert_eq!(cache.misses(), 4);
        assert_eq!(cache.hits(), 0);
        assert_eq!(rasterize_calls, 4);

        // Repeated lookups of 'A' and 'B' must hit without rasterizing again.
        for _ in 0..25 {
            let _ = cache.get_or_insert_with(make_key('A'), |k| {
                rasterize_calls += 1;
                rasterize_bitmap_fallback_glyph(k.px_size, k.ch)
            });
            let _ = cache.get_or_insert_with(make_key('B'), |k| {
                rasterize_calls += 1;
                rasterize_bitmap_fallback_glyph(k.px_size, k.ch)
            });
        }
        assert_eq!(cache.hits(), 50);
        assert_eq!(rasterize_calls, 4);

        // Inserting 'E' evicts LRU ('C'), keeping cache bounded at capacity == 4.
        let _ = cache.get_or_insert_with(make_key('E'), |k| {
            rasterize_calls += 1;
            rasterize_bitmap_fallback_glyph(k.px_size, k.ch)
        });
        assert_eq!(cache.len(), 4);
        assert_eq!(rasterize_calls, 5);

        // 'A' is still hot (hit), while 'C' was evicted (miss).
        let before_hits = cache.hits();
        let _ = cache.get_or_insert_with(make_key('A'), |k| {
            rasterize_calls += 1;
            rasterize_bitmap_fallback_glyph(k.px_size, k.ch)
        });
        assert_eq!(cache.hits(), before_hits + 1);
        assert_eq!(rasterize_calls, 5);
    }

    #[test]
    fn radar_blip_movement_invalidates_fingerprint_while_stationary_skips_redraws() {
        let mut ui = StandaloneOverlayUi::new("https://masterlist.example/servers");
        ui.enter_world();
        let mut canvas = OverlayCanvas::new(1280, 720);
        let mut hud = InWorldHudSnapshot {
            local_pos: [100.0, 200.0, 10.0],
            local_heading_deg: 45.0,
            camera: Some(CameraProjectionSnapshot {
                view_proj: [[0.0; 4]; 4],
                cam_pos: [100.0, 200.0, 12.0],
                cam_fwd: [0.0, 1.0, 0.0],
            }),
            radar_blips: vec![RadarBlipRender {
                id: 1,
                pos: [120.0, 240.0, 10.0],
                label: "Target".to_owned(),
                color: [0x2F, 0x80, 0xED, 0xFF],
            }],
            ..InWorldHudSnapshot::default()
        };

        // Initial frame renders once.
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));

        // 20 stationary idle frames must produce 0 redraws.
        let mut stationary_redraws = 0usize;
        for _ in 0..20 {
            if ui.render_if_dirty(&mut canvas, &hud, false) {
                stationary_redraws += 1;
            }
        }
        assert_eq!(
            stationary_redraws, 0,
            "stationary radar blips must produce 0 redraws"
        );

        // Moving the radar blip must immediately invalidate the fingerprint and redraw.
        hud.radar_blips[0].pos[0] = 155.0;
        assert!(
            ui.render_if_dirty(&mut canvas, &hud, false),
            "moving radar blip must trigger redraw"
        );
        // Next frame at the new stationary position skips redraw again.
        assert!(!ui.render_if_dirty(&mut canvas, &hud, false));

        // Rotating local heading with radar visible must also invalidate.
        hud.local_heading_deg = 90.0;
        assert!(
            ui.render_if_dirty(&mut canvas, &hud, false),
            "local heading change with radar visible must trigger redraw"
        );
        assert!(!ui.render_if_dirty(&mut canvas, &hud, false));
    }

    #[test]
    fn two_view_home_and_server_list_navigation_and_cards() {
        let mut ui = StandaloneOverlayUi::new("https://masterlist.example/servers");
        assert_eq!(ui.browser_view, BrowserView::Home);
        ui.servers = vec![
            ServerListing {
                server_id: "srv-a".to_owned(),
                name: "Leonida Metro RP".to_owned(),
                endpoint: "10.0.0.10:30120".to_owned(),
                players: 12,
                max_players: 64,
                tags: vec!["roleplay".to_owned(), "onesync".to_owned()],
                profile: ServerProfile::default(),
                last_seen_unix: 1_700_000_000,
            },
            ServerListing {
                server_id: "srv-b".to_owned(),
                name: "Vice Drift Club".to_owned(),
                endpoint: "10.0.0.20:30120".to_owned(),
                players: 48,
                max_players: 64,
                tags: vec!["freeroam".to_owned(), "drift".to_owned()],
                profile: ServerProfile::default(),
                last_seen_unix: 1_700_000_000,
            },
        ];
        ui.server_pings.insert("10.0.0.10:30120".to_owned(), 32);
        ui.server_pings.insert("10.0.0.20:30120".to_owned(), 95);
        ui.record_recent_server(
            "10.0.0.10:30120",
            "Leonida Metro RP",
            ServerProfile::default(),
        );

        let mut canvas = OverlayCanvas::new(1920, 1080);
        let hud = InWorldHudSnapshot::default();
        ui.render(&mut canvas, &hud);
        assert!(
            canvas.pixels.chunks_exact(4).all(|px| px[3] == 255),
            "Home view canvas must be 100% opaque"
        );

        // Featured server picks highest-player server (sorted to index 0: Vice Drift Club) with 1-click Connect.
        let feat_conn = ui
            .hit_rects
            .iter()
            .find_map(|&(r, a)| (a == HitAction::ConnectServerRow(0)).then_some(r))
            .expect("Featured Server 1-click Connect rect for top server");
        assert!(
            ui.hit_rects
                .iter()
                .any(|&(_, a)| a == HitAction::ConnectLastRecent),
            "Last Connected card must expose 1-click Connect when history exists"
        );
        assert!(
            ui.hit_rects
                .iter()
                .any(|&(_, a)| a == HitAction::ClickExportDiagnostics),
            "Home compact action bar must expose Export Diagnostics button"
        );

        // Clicking Play CTA switches smoothly to ServerList view.
        let play_rect = ui
            .hit_rects
            .iter()
            .find_map(|&(r, a)| (a == HitAction::SelectTab(BrowserTab::All)).then_some(r))
            .expect("Play CTA / nav tab rect");
        let t0 = Instant::now();
        assert_eq!(ui.on_left_click(play_rect.x + 8, play_rect.y + 8, t0), None);
        assert_eq!(ui.browser_view, BrowserView::ServerList);

        ui.render(&mut canvas, &hud);
        assert!(
            canvas.pixels.chunks_exact(4).all(|px| px[3] == 255),
            "ServerList view canvas must be 100% opaque"
        );
        assert!(
            ui.hit_rects
                .iter()
                .any(|&(_, a)| a == HitAction::FocusSearch),
            "ServerList view must render top search bar"
        );
        assert!(
            ui.hit_rects
                .iter()
                .any(|&(_, a)| a == HitAction::ToggleHideFull),
            "ServerList view must render Hide Full chip"
        );
        assert!(
            ui.hit_rects
                .iter()
                .any(|&(_, a)| a == HitAction::ToggleHideEmpty),
            "ServerList view must render Hide Empty chip"
        );
        assert!(
            ui.hit_rects
                .iter()
                .any(|&(_, a)| a == HitAction::SelectServerRow(0)),
            "ServerList view must render server rows"
        );

        // Clicking A1 Logo / Home returns to Home view.
        let home_rect = ui
            .hit_rects
            .iter()
            .find_map(|&(r, a)| (a == HitAction::SelectHome).then_some(r))
            .expect("Home / A1 logo rect");
        assert_eq!(ui.on_left_click(home_rect.x + 6, home_rect.y + 6, t0), None);
        assert_eq!(ui.browser_view, BrowserView::Home);

        // Re-render Home and verify 1-click Featured Server Connect emits Connect command.
        ui.render(&mut canvas, &hud);
        let cmd = ui.on_left_click(feat_conn.x + 5, feat_conn.y + 5, t0);
        assert_eq!(
            cmd,
            Some(OverlayCommand::Connect {
                endpoint: "10.0.0.20:30120".to_owned(),
                server_name: "Vice Drift Club".to_owned(),
            })
        );
    }

    #[test]
    fn direct_connect_bar_toggle_escape_and_double_paste_sanitize() {
        let mut ui = StandaloneOverlayUi::new("https://masterlist.example/servers");
        let mut canvas = OverlayCanvas::new(1920, 1080);
        let hud = InWorldHudSnapshot::default();
        let t0 = Instant::now();

        ui.render(&mut canvas, &hud);
        assert!(!ui.direct_connect_open);

        // Clicking `+ Direct Connect` opens the bar and focuses the input.
        let dc_toggle = ui
            .hit_rects
            .iter()
            .find_map(|&(r, a)| (a == HitAction::ToggleDirectConnect).then_some(r))
            .expect("+ Direct Connect pill rect");
        assert_eq!(ui.on_left_click(dc_toggle.x + 6, dc_toggle.y + 6, t0), None);
        assert!(ui.direct_connect_open);
        assert!(ui.direct_connect_focused);

        // Pasting a double-pasted address and pressing Enter sanitizes cleanly and connects.
        ui.on_paste("136.148.214.244connect 136.148.214.244");
        let cmd = ui.on_enter();
        assert_eq!(
            cmd,
            Some(OverlayCommand::Connect {
                endpoint: "136.148.214.244:30120".to_owned(),
                server_name: "136.148.214.244:30120".to_owned(),
            })
        );
        assert!(!ui.direct_connect_open);

        // Returning to browser, reopening Direct Connect, and pressing Esc closes it cleanly.
        ui.return_to_browser(None);
        ui.direct_connect_open = true;
        ui.direct_connect_focused = true;
        assert_eq!(ui.on_escape(), None);
        assert!(!ui.direct_connect_open);
        assert!(!ui.direct_connect_focused);
    }

    #[test]
    fn a1_logo_mark_rasterizes_crisp_colors_at_1080p_and_4k() {
        for (pw, ph) in [(1920u32, 1080u32), (3840u32, 2160u32)] {
            let mut canvas = OverlayCanvas::new(1920, 1080);
            canvas.resize_physical(pw, ph);
            canvas.clear(COL_BG_APP);
            canvas.draw_a1_logo_mark(20, 13, 28);

            assert!(
                canvas.pixels.chunks_exact(4).all(|px| px[3] == 255),
                "A1 logo mark at {pw}x{ph} must preserve 100% opaque alpha=255"
            );
            let mut has_white = false;
            let mut has_green = false;
            let mut has_silver = false;
            for px in canvas.pixels.chunks_exact(4) {
                if px == COL_TEXT_CRISP {
                    has_white = true;
                } else if px == COL_ACCENT_BRAND {
                    has_green = true;
                } else if px == COL_LOGO_SILVER {
                    has_silver = true;
                }
            }
            assert!(
                has_white,
                "A1 logo mark at {pw}x{ph} must rasterize white legs"
            );
            assert!(
                has_green,
                "A1 logo mark at {pw}x{ph} must rasterize green peak fold"
            );
            assert!(
                has_silver,
                "A1 logo mark at {pw}x{ph} must rasterize silver lower fold"
            );
        }
    }

    #[test]
    fn view_switch_and_direct_connect_toggle_invalidate_fingerprint_and_idle_stays_zero_upload() {
        let mut ui = StandaloneOverlayUi::new("https://masterlist.example/servers");
        ui.servers = (0..6).map(sample_listing).collect();
        let mut canvas = OverlayCanvas::new(1920, 1080);
        let hud = InWorldHudSnapshot::default();

        // 1. Initial Home render + 20 idle frames -> 0 uploads.
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
        for _ in 0..20 {
            assert!(!ui.render_if_dirty(&mut canvas, &hud, false));
        }

        // 2. Switching to ServerList immediately invalidates dirty fingerprint, then 20 idle -> 0 uploads.
        ui.browser_view = BrowserView::ServerList;
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
        for _ in 0..20 {
            assert!(!ui.render_if_dirty(&mut canvas, &hud, false));
        }

        // 3. Toggling Direct Connect popover open immediately invalidates dirty fingerprint.
        ui.direct_connect_open = true;
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
        assert!(!ui.render_if_dirty(&mut canvas, &hud, false));

        // 4. Closing Direct Connect immediately invalidates dirty fingerprint.
        ui.direct_connect_open = false;
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
        assert!(!ui.render_if_dirty(&mut canvas, &hud, false));
    }

    #[test]
    fn in_world_fingerprint_tracks_visible_3d_items_and_ignores_distant_ones() {
        let identity = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let mut ui = StandaloneOverlayUi::new("https://masterlist.example/servers");
        ui.enter_world();
        let mut canvas = OverlayCanvas::new(1920, 1080);
        let mut hud = InWorldHudSnapshot {
            camera: Some(CameraProjectionSnapshot {
                view_proj: identity,
                cam_pos: [0.0; 3],
                cam_fwd: [0.0, 1.0, 0.0],
            }),
            nametags: vec![NametagRender {
                player_id: 7,
                name: "Remote".to_owned(),
                world_pos: [0.1, 0.0, 0.5],
                downed: false,
                speaking: false,
            }],
            ..InWorldHudSnapshot::default()
        };
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
        assert!(!ui.render_if_dirty(&mut canvas, &hud, false));

        // A remote player walking under a perfectly still camera must refresh their nametag.
        hud.nametags[0].world_pos = [0.3, 0.0, 0.5];
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
        assert!(!ui.render_if_dirty(&mut canvas, &hud, false));
        hud.nametags[0].speaking = true;
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
        hud.local_health = Some(50.0);
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
        assert!(!ui.render_if_dirty(&mut canvas, &hud, false));

        // A marker registered far outside its draw distance draws nothing, so camera motion
        // with only that marker present must not re-rasterize the (up to 4K) canvas.
        hud.nametags.clear();
        hud.world_markers.push(WorldMarkerRender {
            handle: 1,
            kind: 0,
            pos: [900.0, 900.0, 0.0],
            scale: [1.0; 3],
            color: [255, 255, 255, 255],
            draw_dist: 50.0,
            ground: None,
            visible: 1.0,
        });
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
        let mut moved = identity;
        moved[3][0] = 0.25;
        hud.camera = Some(CameraProjectionSnapshot {
            view_proj: moved,
            cam_pos: [1.0, 0.0, 0.0],
            cam_fwd: [0.0, 1.0, 0.0],
        });
        assert!(!ui.render_if_dirty(&mut canvas, &hud, false));

        // Once inside draw range the same camera motion is visible again.
        hud.world_markers[0].pos = [2.0, 2.0, 0.0];
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
        hud.camera = Some(CameraProjectionSnapshot {
            view_proj: identity,
            cam_pos: [0.0; 3],
            cam_fwd: [0.0, 1.0, 0.0],
        });
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
    }

    #[test]
    fn expired_toast_help_text_and_hitmarker_dirty_the_fingerprint() {
        let mut ui = StandaloneOverlayUi::new("https://masterlist.example/servers");
        ui.enter_world();
        let mut canvas = OverlayCanvas::new(1280, 720);
        let hud = InWorldHudSnapshot::default();
        let long_ago = Instant::now()
            .checked_sub(Duration::from_secs(60))
            .expect("monotonic clock is more than a minute old");

        ui.hitmarker = Some((false, Instant::now()));
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
        assert!(!ui.render_if_dirty(&mut canvas, &hud, false));
        // Expiry alone (no other HUD change) must trigger the re-raster that removes it.
        ui.hitmarker = Some((false, long_ago));
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
        assert!(ui.hitmarker.is_none());
        assert!(!ui.render_if_dirty(&mut canvas, &hud, false));

        ui.help_text = Some(("Press E".to_owned(), Instant::now()));
        ui.toasts.push(("Saved".to_owned(), Instant::now()));
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
        assert!(!ui.render_if_dirty(&mut canvas, &hud, false));
        ui.help_text = Some(("Press E".to_owned(), long_ago));
        ui.toasts[0].1 = long_ago;
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
        assert!(ui.help_text.is_none() && ui.toasts.is_empty());
        assert!(!ui.render_if_dirty(&mut canvas, &hud, false));
    }

    #[test]
    fn enter_world_is_idempotent_and_preserves_open_chat() {
        let mut ui = StandaloneOverlayUi::new("https://masterlist.example/servers");
        ui.chat_open = true;
        ui.enter_world();
        assert_eq!(ui.screen, OverlayScreen::InWorld);
        assert!(
            !ui.chat_open,
            "transitioning from browser into world resets stale chat_open"
        );

        ui.chat_open = true;
        ui.chat_input = "/veh cheetah".to_owned();
        ui.enter_world();
        assert!(
            ui.chat_open,
            "repeated enter_world while already InWorld must never close active chat"
        );
        assert_eq!(ui.chat_input, "/veh cheetah");
    }

    #[test]
    fn loading_screen_theme_parsing_tip_rotation_and_dirty_fingerprint() {
        let json = r##"{"enabled":true,"title":"Vice Metro RP","subtitle":"64-Slot Serious RP","accent_hex":"#4CA3E8","bg_hex":"#12161E","discord_url":"https://discord.gg/vicemetro","website_url":"https://vicemetro.example","tips":["Press F8 for console","Press T to chat"],"rules":["No RDM","Respect staff"]}"##;
        let theme = LoadingScreenTheme::from_json(json).expect("valid loading theme json");
        assert!(theme.enabled);
        assert_eq!(theme.title, "Vice Metro RP");
        assert_eq!(theme.subtitle, "64-Slot Serious RP");
        assert_eq!(theme.accent_rgba, [0x4C, 0xA3, 0xE8, 0xFF]);
        assert_eq!(theme.bg_rgba, [0x12, 0x16, 0x1E, 0xFF]);
        assert_eq!(theme.active_tip(0), Some("Press F8 for console"));
        assert_eq!(theme.active_tip(3), Some("Press F8 for console"));
        assert_eq!(theme.active_tip(4), Some("Press T to chat"));
        assert_eq!(theme.active_tip(8), Some("Press F8 for console"));

        let mut ui = StandaloneOverlayUi::new("https://masterlist.example/servers");
        let mut canvas = OverlayCanvas::new(1280, 720);
        let hud = InWorldHudSnapshot::default();
        ui.begin_loading("127.0.0.1:30120", "Fallback Server");
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
        assert!(!ui.render_if_dirty(&mut canvas, &hud, false));

        // Applying custom theme immediately invalidates dirty fingerprint and paints custom bg.
        ui.set_loading_theme(Some(theme));
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
        assert!(!ui.render_if_dirty(&mut canvas, &hud, false));
        // Top-left corner pixel uses custom opaque bg `#12161E` (`alpha = 255`).
        assert_eq!(&canvas.pixels[0..4], &[0x12, 0x16, 0x1E, 0xFF]);
    }

    /// Replays the GPU side of the overlay: the texture only ever receives the pending boxes.
    /// Returns their bounds.
    fn upload_into(tex: &mut [u8], canvas: &mut OverlayCanvas) -> Option<PixelRect> {
        let rects = canvas.pending_upload_rects();
        let stride = canvas.phys_width as usize * 4;
        for r in rects.as_slice() {
            for row in r.y0 as usize..r.y1 as usize {
                let a = row * stride + r.x0 as usize * 4;
                let b = row * stride + r.x1 as usize * 4;
                tex[a..b].copy_from_slice(&canvas.pixels[a..b]);
            }
        }
        canvas.ack_upload();
        rects.bounds()
    }

    #[test]
    fn canvas_partial_clear_and_upload_keep_gpu_copy_identical() {
        let mut canvas = OverlayCanvas::new(320, 200);
        let mut tex = vec![0xAAu8; 320 * 200 * 4];
        // Fresh canvas: the first clear covers (and uploads) everything.
        canvas.clear([0; 4]);
        assert_eq!(canvas.pending_upload(), Some(canvas.full_rect()));
        assert_eq!(canvas.content_bounds(), None);
        upload_into(&mut tex, &mut canvas);
        assert_eq!(tex, canvas.pixels);

        // A "nametag" moving across frames, plus text: each frame uploads only the box
        // around the old and the new position, and the GPU copy always equals the canvas.
        let frames: [(i32, i32); 5] = [(10, 10), (40, 30), (41, 30), (200, 150), (300, 190)];
        for &(x, y) in &frames {
            canvas.clear([0; 4]);
            canvas.fill_rect(x, y, 30, 12, [255, 0, 0, 200]);
            canvas.draw_text(x, y + 14, "Lucas", 1, [255, 255, 255, 255]);
            let content = canvas.content_bounds().expect("drew something");
            let up = upload_into(&mut tex, &mut canvas).expect("changed");
            assert!(up.area() < canvas.full_rect().area());
            assert_eq!(up.union(content), up, "upload covers the content");
            assert_eq!(tex, canvas.pixels, "gpu copy diverged at {x},{y}");
        }

        // A fresh canvas that drew only the last frame holds the same pixels: no stale trails.
        let mut fresh = OverlayCanvas::new(320, 200);
        fresh.clear([0; 4]);
        let (x, y) = frames[frames.len() - 1];
        fresh.fill_rect(x, y, 30, 12, [255, 0, 0, 200]);
        fresh.draw_text(x, y + 14, "Lucas", 1, [255, 255, 255, 255]);
        assert_eq!(fresh.pixels, canvas.pixels);

        // An empty frame after content clears it and leaves nothing to blend.
        canvas.clear([0; 4]);
        assert_eq!(canvas.content_bounds(), None);
        assert!(upload_into(&mut tex, &mut canvas).is_some());
        assert!(canvas.pixels.iter().all(|&b| b == 0));
        assert_eq!(tex, canvas.pixels);
        // And an empty frame after an empty frame has nothing at all to do.
        canvas.clear([0; 4]);
        assert_eq!(canvas.pending_upload(), None);
    }

    #[test]
    fn canvas_skipped_upload_accumulates_until_taken() {
        let mut canvas = OverlayCanvas::new(200, 100);
        let mut tex = vec![0u8; 200 * 100 * 4];
        canvas.clear([0; 4]);
        upload_into(&mut tex, &mut canvas);
        canvas.clear([0; 4]);
        canvas.fill_rect(5, 5, 10, 10, [1, 2, 3, 255]);
        // The upload of this frame is skipped (busy GPU slot): the next one must carry both.
        canvas.clear([0; 4]);
        canvas.fill_rect(150, 60, 10, 10, [4, 5, 6, 255]);
        // Two far-apart boxes stay two boxes.
        let rects = canvas.pending_upload_rects();
        assert_eq!(
            rects.as_slice(),
            [
                PixelRect::new(5, 5, 15, 15).unwrap(),
                PixelRect::new(150, 60, 160, 70).unwrap()
            ]
        );
        let up = upload_into(&mut tex, &mut canvas).unwrap();
        assert_eq!((up.x0, up.y0, up.x1, up.y1), (5, 5, 160, 70));
        assert_eq!(tex, canvas.pixels);
    }

    #[test]
    fn rect_set_keeps_far_boxes_apart_and_never_overlaps() {
        let r = |x0, y0, x1, y1| PixelRect::new(x0, y0, x1, y1).unwrap();
        let mut set = RectSet::default();
        // Glyphs of one label merge into one box.
        for i in 0..10 {
            set.insert(r(100 + i * 12, 100, 110 + i * 12, 116));
        }
        assert_eq!(set.as_slice(), [r(100, 100, 218, 116)]);
        // Three nametags at different places on a 4K screen stay three boxes.
        set.insert(r(3000, 200, 3200, 260));
        set.insert(r(1800, 1500, 2000, 1560));
        assert_eq!(set.as_slice().len(), 3);
        assert_eq!(set.area(), 118 * 16 + 200 * 60 + 200 * 60);

        // Any sequence of inserts: never more than the capacity, never two boxes sharing a
        // pixel, and every inserted box covered.
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = |m: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % u64::from(m)) as u32
        };
        for _ in 0..200 {
            let mut set = RectSet::default();
            let mut inserted = Vec::new();
            for _ in 0..40 {
                let (x, y) = (next(3800), next(2100));
                let b = r(x, y, x + 1 + next(300), y + 1 + next(120));
                set.insert(b);
                inserted.push(b);
            }
            let boxes = set.as_slice();
            assert!(boxes.len() <= RECT_SET_CAPACITY);
            for (i, a) in boxes.iter().enumerate() {
                for b in &boxes[i + 1..] {
                    let overlap = a.x0 < b.x1 && b.x0 < a.x1 && a.y0 < b.y1 && b.y0 < a.y1;
                    assert!(!overlap, "{a:?} overlaps {b:?}");
                }
            }
            for b in &inserted {
                assert!(boxes.iter().any(|c| c.union(*b) == *c), "{b:?} lost");
            }
        }
    }

    #[test]
    fn three_nametags_upload_their_own_boxes_not_the_screen() {
        let mut canvas = OverlayCanvas::new(1, 1);
        canvas.resize_physical(3840, 2160);
        let mut tex = vec![0u8; 3840 * 2160 * 4];
        canvas.clear([0; 4]);
        upload_into(&mut tex, &mut canvas);
        let tags = |canvas: &mut OverlayCanvas, dx: i32| {
            canvas.clear([0; 4]);
            for (x, y) in [(200, 150), (1500, 300), (900, 900)] {
                canvas.fill_rect(x + dx, y, 90, 6, [40, 200, 90, 230]);
                canvas.draw_text(x + dx, y + 8, "AuditBot", 1, [255, 255, 255, 255]);
            }
        };
        tags(&mut canvas, 0);
        upload_into(&mut tex, &mut canvas);
        // The players walk: last frame's and this frame's boxes, far less than the screen.
        tags(&mut canvas, 3);
        let up = canvas.pending_upload_rects();
        let blend = canvas.content_rects();
        assert!(up.area() * 50 < canvas.full_rect().area(), "upload {up:?}");
        assert!(
            blend.area() * 50 < canvas.full_rect().area(),
            "blend {blend:?}"
        );
        upload_into(&mut tex, &mut canvas);
        assert_eq!(tex, canvas.pixels);
    }

    #[test]
    fn canvas_resize_and_opaque_clear_mark_everything() {
        let mut canvas = OverlayCanvas::new(64, 64);
        canvas.clear([0; 4]);
        canvas.ack_upload();
        canvas.resize_physical(3840, 2160);
        assert_eq!(canvas.pending_upload(), Some(canvas.full_rect()));
        canvas.clear([0; 4]);
        canvas.ack_upload();
        canvas.clear([0x12, 0x16, 0x1E, 0xFF]);
        assert_eq!(canvas.content_bounds(), Some(canvas.full_rect()));
        assert_eq!(canvas.pending_upload(), Some(canvas.full_rect()));
        // Back to a transparent HUD: the whole opaque screen is cleared away.
        canvas.ack_upload();
        canvas.clear([0; 4]);
        assert!(canvas.pixels.iter().all(|&b| b == 0));
        assert_eq!(canvas.pending_upload(), Some(canvas.full_rect()));
    }

    #[test]
    fn in_world_4k_hud_frame_uploads_a_small_fraction() {
        let mut ui = StandaloneOverlayUi::new("https://example.invalid");
        ui.screen = OverlayScreen::InWorld;
        let mut canvas = OverlayCanvas::new(1, 1);
        canvas.resize_physical(3840, 2160);
        let hud = InWorldHudSnapshot::default();
        assert!(ui.render_if_dirty(&mut canvas, &hud, true));
        canvas.ack_upload();
        // Content of an idle in-world HUD is far smaller than the 4K screen.
        if let Some(c) = canvas.content_bounds() {
            assert!(c.area() < canvas.full_rect().area(), "{c:?}");
        }
    }
}

#[cfg(test)]
mod ground_ring_tests {
    use super::*;
    use crate::marker_ground::GroundPlane;

    fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
        [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
    }
    fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
        a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
    }
    fn norm(a: [f32; 3]) -> [f32; 3] {
        let l = dot(a, a).sqrt();
        [a[0] / l, a[1] / l, a[2] / l]
    }
    fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    }

    /// A z-up perspective camera at `eye` looking at `target`, in `world_to_screen`'s layout.
    fn camera(eye: [f32; 3], target: [f32; 3], aspect: f32) -> CameraProjectionSnapshot {
        let f = norm(sub(target, eye));
        let r = norm(cross(f, [0.0, 0.0, 1.0]));
        let u = cross(r, f);
        let sy = 1.0 / (50f32.to_radians() * 0.5).tan();
        let sx = sy / aspect;
        let rows = [
            [r[0] * sx, r[1] * sx, r[2] * sx, -dot(r, eye) * sx],
            [u[0] * sy, u[1] * sy, u[2] * sy, -dot(u, eye) * sy],
            [f[0], f[1], f[2], -dot(f, eye) - 0.1],
            [f[0], f[1], f[2], -dot(f, eye)],
        ];
        let mut view_proj = [[0.0f32; 4]; 4];
        for (c, col) in view_proj.iter_mut().enumerate() {
            for (row, v) in col.iter_mut().enumerate() {
                *v = rows[row][c];
            }
        }
        CameraProjectionSnapshot {
            view_proj,
            cam_pos: eye,
            cam_fwd: f,
        }
    }

    fn hud_with(
        cam: CameraProjectionSnapshot,
        ground: Option<GroundPlane>,
        me: [f32; 3],
    ) -> InWorldHudSnapshot {
        let mut hud = InWorldHudSnapshot {
            camera: Some(cam),
            local_pos: me,
            ..InWorldHudSnapshot::default()
        };
        hud.world_markers.push(WorldMarkerRender {
            handle: 7,
            kind: 0,
            pos: [0.0, 0.0, 1.0],
            scale: [1.5, 1.5, 1.0],
            color: [0x4C, 0xA3, 0xE8, 0xFF],
            draw_dist: 20.0,
            ground,
            visible: 1.0,
        });
        hud
    }

    #[test]
    fn review_marker_motion_uses_last_painted_pixels() {
        let mut ui = StandaloneOverlayUi::new("");
        ui.enter_world();
        let mut canvas = OverlayCanvas::new(960, 540);
        let base = camera([0., -5., 3.], [0., 0., 1.], 960. / 540.);
        let mut hud = hud_with(base, None, [0.; 3]);
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
        let mut moved = |px: f32| {
            let mut cam = base;
            for col in &mut cam.view_proj {
                col[0] += 2. * px / 960. * col[3];
            }
            hud.camera = Some(cam);
            ui.render_if_dirty(&mut canvas, &hud, false)
        };
        let redraws = (0..60)
            .filter(|i| moved(if i % 2 == 0 { 0.5 } else { -0.5 }))
            .count();
        eprintln!("idle marker redraws: {redraws}/60");
        assert_eq!(redraws, 0);
        assert!(!moved(1.4));
        assert!(moved(1.7));
        assert!(!moved(2.2));
        hud.world_markers[0].color[0] ^= 1;
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
        assert!(!ui.render_if_dirty(&mut canvas, &hud, false));
    }

    fn pixel_at(canvas: &OverlayCanvas, cam: &CameraProjectionSnapshot, p: [f32; 3]) -> [u8; 4] {
        let (x, y, _) = crate::overlay_d3d12::world_to_screen(
            p,
            &cam.view_proj,
            canvas.width as f32,
            canvas.height as f32,
        )
        .expect("on screen");
        let (px, py) = (
            (x * canvas.dpi_scale) as usize,
            (y * canvas.dpi_scale) as usize,
        );
        let off = (py * canvas.phys_width as usize + px) * 4;
        canvas.pixels[off..off + 4].try_into().unwrap()
    }

    /// The most opaque pixel within `r` pixels of where `p` lands (thin, foreshortened bands
    /// cover only part of a pixel).
    fn most_opaque_near(
        canvas: &OverlayCanvas,
        cam: &CameraProjectionSnapshot,
        p: [f32; 3],
        r: i32,
    ) -> [u8; 4] {
        let (x, y, _) = crate::overlay_d3d12::world_to_screen(
            p,
            &cam.view_proj,
            canvas.width as f32,
            canvas.height as f32,
        )
        .expect("on screen");
        let mut best = [0u8; 4];
        for dy in -r..=r {
            for dx in -r..=r {
                let (px, py) = (x as i32 + dx, y as i32 + dy);
                if px < 0
                    || py < 0
                    || px >= canvas.phys_width as i32
                    || py >= canvas.phys_height as i32
                {
                    continue;
                }
                let off = (py as usize * canvas.phys_width as usize + px as usize) * 4;
                if canvas.pixels[off + 3] > best[3] {
                    best = canvas.pixels[off..off + 4].try_into().unwrap();
                }
            }
        }
        best
    }

    fn render(hud: &InWorldHudSnapshot, w: u32, h: u32) -> OverlayCanvas {
        let mut canvas = OverlayCanvas::new(w, h);
        canvas.clear([0; 4]);
        render_world_3d_overlay(&mut canvas, hud);
        canvas
    }

    const FAR_AWAY: [f32; 3] = [60.0, 60.0, 1.0];

    #[test]
    fn ring_lies_on_the_ground_with_band_fill_and_edge() {
        let cam = camera([0.0, -6.0, 2.6], [0.0, 0.0, 0.0], 16.0 / 9.0);
        let hud = hud_with(cam, Some(GroundPlane::level(0.0)), FAR_AWAY);
        let canvas = render(&hud, 1920, 1080);
        let band_mid = 1.5 - ring_band_width(1.5) * 0.5;
        for a in [0.0f32, 1.3, 2.6, 4.0, 5.2] {
            let p = [band_mid * a.cos(), band_mid * a.sin(), 0.0];
            let px = most_opaque_near(&canvas, &cam, p, 1);
            assert!(px[3] >= 200, "band at angle {a}: {px:?}");
            assert_eq!(&px[..3], &[0x4C, 0xA3, 0xE8]);
        }
        // A soft flat fill inside, nothing outside, and nothing where the old ring floated.
        let centre = pixel_at(&canvas, &cam, [0.0, 0.0, 0.0]);
        assert!((40..=52).contains(&centre[3]), "fill {centre:?}");
        assert_eq!(pixel_at(&canvas, &cam, [2.2, 0.0, 0.0])[3], 0);
        assert_eq!(pixel_at(&canvas, &cam, [0.0, 2.0, 1.05])[3], 0);
        // The same flat fill everywhere inside (no gradient).
        let a = pixel_at(&canvas, &cam, [0.5, 0.3, 0.0]);
        let b = pixel_at(&canvas, &cam, [-0.6, -0.4, 0.0]);
        assert_eq!(a, b);
    }

    #[test]
    fn ring_without_ground_lies_at_the_marker_height() {
        let cam = camera([0.0, -6.0, 3.6], [0.0, 0.0, 1.0], 16.0 / 9.0);
        let canvas = render(&hud_with(cam, None, FAR_AWAY), 640, 360);
        let band_mid = 1.5 - ring_band_width(1.5) * 0.5;
        assert!(pixel_at(&canvas, &cam, [band_mid, 0.0, 1.0])[3] >= 200);
    }

    #[test]
    fn player_standing_in_the_ring_hides_the_part_behind_them() {
        let cam = camera([0.0, -6.0, 2.6], [0.0, 0.0, 0.8], 16.0 / 9.0);
        // The local player's origin stands 1 m above the ground at the ring's centre.
        let hud = hud_with(cam, Some(GroundPlane::level(0.0)), [0.0, 0.0, 1.0]);
        let canvas = render(&hud, 960, 540);
        let band_mid = 1.5 - ring_band_width(1.5) * 0.5;
        assert_eq!(
            pixel_at(&canvas, &cam, [0.0, band_mid, 0.0])[3],
            0,
            "far side hidden"
        );
        assert_eq!(
            pixel_at(&canvas, &cam, [0.0, 0.25, 0.0])[3],
            0,
            "behind the heels hidden"
        );
        assert!(
            pixel_at(&canvas, &cam, [0.0, -band_mid, 0.0])[3] >= 200,
            "near side kept"
        );
        assert!(
            pixel_at(&canvas, &cam, [band_mid, 0.0, 0.0])[3] >= 200,
            "sides kept"
        );
        assert!(
            pixel_at(&canvas, &cam, [-band_mid, 0.0, 0.0])[3] >= 200,
            "sides kept"
        );
    }

    #[test]
    fn player_just_outside_the_ring_hides_the_edge_behind_their_legs() {
        let cam = camera([0.0, -6.0, 2.6], [0.0, 0.0, 0.8], 16.0 / 9.0);
        // Standing 0.5 m outside the near edge, between the camera and the ring.
        let hud = hud_with(cam, Some(GroundPlane::level(0.0)), [0.0, -2.0, 1.0]);
        let canvas = render(&hud, 960, 540);
        let band_mid = 1.5 - ring_band_width(1.5) * 0.5;
        assert_eq!(
            pixel_at(&canvas, &cam, [0.0, -band_mid, 0.0])[3],
            0,
            "edge behind the legs"
        );
        assert!(
            pixel_at(&canvas, &cam, [0.0, band_mid, 0.0])[3] < 200,
            "far edge behind them too"
        );
        assert!(
            pixel_at(&canvas, &cam, [band_mid, 0.0, 0.0])[3] >= 200,
            "sides kept"
        );
        assert!(
            pixel_at(&canvas, &cam, [-1.0, -1.0, 0.0])[3] >= 200,
            "near band beside the legs kept"
        );

        // On a balcony 3 m up they hide nothing.
        let hud = hud_with(cam, Some(GroundPlane::level(0.0)), [0.0, -2.0, 4.0]);
        let canvas = render(&hud, 960, 540);
        assert!(pixel_at(&canvas, &cam, [0.0, -band_mid, 0.0])[3] >= 200);
    }

    #[test]
    fn from_a_high_camera_only_the_body_is_cut_out_with_soft_edges() {
        // Looking steeply down at a player standing in the ring's middle (Lucas's view).
        let cam = camera([0.0, -2.0, 6.0], [0.0, 0.0, 0.0], 16.0 / 9.0);
        let hud = hud_with(cam, Some(GroundPlane::level(0.0)), [0.0, 0.0, 1.0]);
        let canvas = render(&hud, 1920, 1080);
        // Ground whose line of sight passes the player's head: hidden.
        assert!(
            pixel_at(&canvas, &cam, [0.0, 0.76, 0.0])[3] <= 4,
            "behind the head"
        );
        // 20 cm beside the head (inside the old 50 cm wide box): the fill stays.
        let beside_head = pixel_at(&canvas, &cam, [0.28, 0.76, 0.0]);
        assert!(beside_head[3] >= 35, "{beside_head:?}");
        // Beside the legs too.
        let beside_legs = pixel_at(&canvas, &cam, [0.35, 0.1, 0.0]);
        assert!(beside_legs[3] >= 35, "{beside_legs:?}");
        // The edge is soft: some pixel between the head and its side is partly faded.
        let partial = (0..=40).map(|i| pixel_at(&canvas, &cam, [0.006 * i as f32, 0.76, 0.0])[3]);
        assert!(
            partial.clone().any(|a| a > 2 && a < 44),
            "{:?}",
            partial.collect::<Vec<_>>()
        );
    }

    #[test]
    fn far_rings_fade_and_rings_behind_the_camera_draw_nothing() {
        let away = camera([0.0, -6.0, 2.6], [0.0, -20.0, 0.0], 16.0 / 9.0);
        let canvas = render(
            &hud_with(away, Some(GroundPlane::level(0.0)), FAR_AWAY),
            320,
            180,
        );
        assert!(canvas.pixels.iter().all(|&b| b == 0));

        let far = camera([0.0, -21.0, 2.6], [0.0, 0.0, 0.0], 16.0 / 9.0);
        let canvas = render(
            &hud_with(far, Some(GroundPlane::level(0.0)), FAR_AWAY),
            320,
            180,
        );
        assert!(
            canvas.pixels.iter().all(|&b| b == 0),
            "beyond the draw distance"
        );

        let fading = camera([0.0, -18.0, 2.6], [0.0, 0.0, 0.0], 16.0 / 9.0);
        let canvas = render(
            &hud_with(fading, Some(GroundPlane::level(0.0)), FAR_AWAY),
            1280,
            720,
        );
        let max_a = canvas.pixels.chunks_exact(4).map(|p| p[3]).max().unwrap();
        assert!(max_a > 0 && max_a < 200, "fading out: {max_a}");
    }

    #[test]
    fn camera_inside_a_large_ring_is_clipped_cleanly() {
        let cam = camera([0.0, 0.0, 1.7], [4.0, 0.0, 0.0], 16.0 / 9.0);
        let mut hud = hud_with(cam, Some(GroundPlane::level(0.0)), FAR_AWAY);
        hud.world_markers[0].scale = [6.0, 6.0, 1.0];
        let canvas = render(&hud, 1280, 720);
        let inside = pixel_at(&canvas, &cam, [3.0, 0.0, 0.0]);
        assert!((40..=52).contains(&inside[3]), "{inside:?}");
        let band = most_opaque_near(
            &canvas,
            &cam,
            [6.0 - ring_band_width(6.0) * 0.5, 0.0, 0.0],
            1,
        );
        assert!(band[3] >= 200, "{band:?}");
    }

    #[test]
    fn sloped_ground_tilts_the_ring() {
        let cam = camera([0.0, -6.0, 3.0], [0.0, 0.0, 0.3], 16.0 / 9.0);
        let slope = GroundPlane {
            z: 0.0,
            slope_x: 0.3,
            slope_y: 0.0,
        };
        let canvas = render(&hud_with(cam, Some(slope), FAR_AWAY), 960, 540);
        let r = 1.5 - ring_band_width(1.5) * 0.5;
        assert!(pixel_at(&canvas, &cam, [r, 0.0, 0.3 * r])[3] >= 200);
        assert!(pixel_at(&canvas, &cam, [-r, 0.0, -0.3 * r])[3] >= 200);
    }

    #[test]
    fn ring_on_a_4k_canvas_stays_within_its_own_box() {
        let cam = camera([0.0, -6.0, 2.6], [0.0, 0.0, 0.0], 16.0 / 9.0);
        let hud = hud_with(cam, Some(GroundPlane::level(0.0)), FAR_AWAY);
        let mut canvas = OverlayCanvas::new(1, 1);
        canvas.resize_physical(3840, 2160);
        canvas.clear([0; 4]);
        canvas.ack_upload();
        render_world_3d_overlay(&mut canvas, &hud);
        let drawn = canvas.content_rects();
        assert!(drawn.area() * 6 < canvas.full_rect().area(), "{drawn:?}");
        let px = pixel_at(&canvas, &cam, [1.5 - ring_band_width(1.5) * 0.5, 0.0, 0.0]);
        assert!(px[3] >= 200);
    }
}
