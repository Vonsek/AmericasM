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
//! - `#5B8E1C` primary connect / progress accent
//! - `#4CA3E8` focus / active tab highlight
//! - `#38B261` online / active voice status indicator

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use americasm_browser::{
    LanScanner, ServerBrowserStore, ServerFilter, fetch_masterlist_servers, filter_listings,
    ping_server_udp,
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
pub const COL_ACCENT_GREEN: [u8; 4] = [0x5B, 0x8E, 0x1C, 0xFF];
pub const COL_ACCENT_GREEN_HOVER: [u8; 4] = [0x6E, 0xAA, 0x24, 0xFF];
pub const COL_ACCENT_BLUE: [u8; 4] = [0x4C, 0xA3, 0xE8, 0xFF];
pub const COL_STATUS_ONLINE: [u8; 4] = [0x38, 0xB2, 0x61, 0xFF];
pub const COL_HEALTH_MID: [u8; 4] = [0xE0, 0xA3, 0x26, 0xFF];
pub const COL_STATUS_WARN: [u8; 4] = [0xD9, 0x77, 0x06, 0xFF];
pub const COL_DANGER: [u8; 4] = [0xD9, 0x44, 0x44, 0xFF];
/// Maximum distance in meters at which overhead player nametags are rendered.
pub const NAMETAG_MAX_DIST: f32 = 25.0;
pub const COL_TEXT_PRIMARY: [u8; 4] = [0xE6, 0xEC, 0xF5, 0xFF];
pub const COL_TEXT_MUTED: [u8; 4] = [0x8B, 0x99, 0xAD, 0xFF];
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

/// 5-stage Flat Industrial connection progress model:
/// `Resolving -> Connecting -> Authenticating -> Syncing Resources (X/Y) -> Entering Leonida`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum LoadingStage {
    Resolving = 1,
    Connecting = 2,
    Authenticating = 3,
    SyncingResources = 4,
    EnteringLeonida = 5,
}

impl LoadingStage {
    pub const fn step_index(self) -> u8 {
        self as u8
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Resolving => "Resolving",
            Self::Connecting => "Connecting",
            Self::Authenticating => "Authenticating",
            Self::SyncingResources => "Syncing Resources",
            Self::EnteringLeonida => "Entering Leonida",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Resolving => "1/5  Resolving Server Address",
            Self::Connecting => "2/5  Connecting via LMP2 UDP",
            Self::Authenticating => "3/5  Authenticating Session",
            Self::SyncingResources => "4/5  Syncing Resources",
            Self::EnteringLeonida => "5/5  Entering Leonida",
        }
    }

    pub fn label_with_progress(self, synced: usize, total: usize) -> String {
        match self {
            Self::SyncingResources if total > 0 => {
                format!("4/5  Syncing Resources ({}/{})", synced.min(total), total)
            }
            _ => self.label().to_owned(),
        }
    }

    pub const fn progress_pct(self) -> u8 {
        match self {
            Self::Resolving => 16,
            Self::Connecting => 36,
            Self::Authenticating => 58,
            Self::SyncingResources => 82,
            Self::EnteringLeonida => 100,
        }
    }

    pub fn progress_pct_with_resources(self, synced: usize, total: usize) -> u8 {
        match self {
            Self::SyncingResources if total > 0 => {
                let frac = (synced.min(total) * 24) / total;
                (68 + frac).min(94) as u8
            }
            _ => self.progress_pct(),
        }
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
        return Err("Enter a server address (e.g. play.americasm.tech or 127.0.0.1:30120).".to_owned());
    }

    // 1. Detect accidental double-paste separated by `connect`, scheme, or whitespace
    //    (e.g. "136.148.214.244connect 136.148.214.244" or "136.148.214.244 136.148.214.244").
    s = collapse_double_paste(&s);

    // Strip any trailing slash after collapse (e.g. "http://play.americasm.tech/").
    while let Some(stripped) = s.strip_suffix('/') {
        s = stripped.trim().to_owned();
    }
    if s.is_empty() {
        return Err("Enter a server address (e.g. play.americasm.tech or 127.0.0.1:30120).".to_owned());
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
                if left.eq_ignore_ascii_case(right)
                    && validate_host_and_optional_port(left).is_ok()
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
            return Err(format!(
                "Invalid IPv6 address '{s}': missing closing ']'."
            ));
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
            return Err(format!("Invalid server address '{s}': expected ':port' after ']'."));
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

/// Live-verified non-protagonist human RP citizen ped presets (zero Jason/Lucia/inmate/animals).
pub const RP_PED_PRESETS: &[(&str, u64)] = &[
    ("Leonida Citizen 01", 0x4e15_8a88_df16_bff4),
    ("Leonida Citizen 02", 0x905a_7874_6780_8668),
    ("Leonida Citizen 03", 0x16f6_88dd_327a_b1af),
    ("Leonida Citizen 04", 0x4059_bdcf_e769_db69),
    ("Leonida Citizen 05", 0x1474_05eb_1bd0_1145),
    ("Leonida Citizen 06", 0x939e_9a80_fe07_01d5),
    ("Leonida Citizen 07", 0xd80e_285d_1861_b2da),
    ("Leonida Citizen 08", 0x3586_da97_eccb_1157),
    ("Leonida Citizen 09", 0x78b2_6fde_4636_0cd8),
    ("Leonida Citizen 10", 0x83f6_7ab7_9345_8094),
    ("Leonida Citizen 11", 0x96c4_6ff5_b2df_4d34),
    ("Leonida Citizen 12", 0xfd6f_2540_6770_0879),
];

/// Default clean RP citizen model used when replacing SP protagonist on join.
pub const DEFAULT_RP_PED_MODEL: u64 = RP_PED_PRESETS[0].1;

/// Semantic action triggered when a [`HitRect`] is clicked.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum HitAction {
    SelectTab(BrowserTab),
    ToggleHideFull,
    ToggleHideEmpty,
    FocusDirectConnect,
    FocusSearch,
    ClickConnectButton,
    ClickRefresh,
    ClickQuit,
    SelectServerRow(usize),
    ToggleFavoriteRow(usize),
    ClickCancelLoading,
    ClickReconnectLast,
    ClickDismissDisconnectCard,
    ClickExportDiagnostics,
    CreatorPrevModel,
    CreatorNextModel,
    CreatorSubmit,
}

/// High-level action emitted by UI interactions for [`crate::runtime`] to execute.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OverlayCommand {
    Connect {
        endpoint: String,
        server_name: String,
    },
    CancelConnect,
    Disconnect,
    Quit,
    SendChat(String),
    RefreshDirectory,
    SetPtt(bool),
    PreviewCharacterModel(u64),
    CreateCharacter {
        name: String,
        ped_model: u64,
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
}

/// Declarative floating 3D world prompt / `DrawText3D` entry registered via `RegisterWorldText`.
#[derive(Clone, Debug)]
pub struct WorldTextRender {
    pub handle: u32,
    pub pos: [f32; 3],
    pub text: String,
    pub max_dist: f32,
}

/// Overhead player nametag snapshot rendered within [`NAMETAG_MAX_DIST`] (25 m).
#[derive(Clone, Debug)]
pub struct NametagRender {
    pub player_id: u16,
    pub name: String,
    pub world_pos: [f32; 3],
    /// Normalized health ratio in `[0.0, 1.0]`.
    pub health_ratio: f32,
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
    pub cash: Option<i64>,
    pub bank: Option<i64>,
    pub voice_enabled: bool,
    pub voice_ptt: bool,
    pub voice_range: VoiceRange,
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
        if self.lmp3_caps != 0 {
            "LMP3"
        } else {
            "LMP2"
        }
    }
}

/// CPU-side RGBA8 overlay framebuffer rendered cleanly with zero gradients.
///
/// On high-DPI / 1440p / 4K displays (`phys_height > 1080`), `resize_physical(phys_w, phys_h)`
/// keeps `width × height` in logical 1080p coordinates while allocating the full native
/// `phys_width × phys_height` pixel buffer and rasterizing TTF fonts at native `px_size * dpi_scale`
/// (e.g. crisp 30px native 4K glyphs instead of blurry 1080p bilinear upscaling).
pub struct OverlayCanvas {
    pub width: u32,
    pub height: u32,
    pub phys_width: u32,
    pub phys_height: u32,
    pub dpi_scale: f32,
    pub pixels: Vec<u8>,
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
        }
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
        if self.phys_width == pw
            && self.phys_height == ph
            && self.width == lw
            && self.height == lh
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
        for px in self.pixels.chunks_exact_mut(4) {
            px.copy_from_slice(&color);
        }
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
        let stride = self.phys_width as usize * 4;
        for row in y0..y1 {
            let row_start = row as usize * stride;
            for col in x0..x1 {
                let off = row_start + col as usize * 4;
                self.pixels[off..off + 4].copy_from_slice(&color);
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
        let phys_clip_right = self.to_phys(x.saturating_add(max_w)).min(self.phys_width as i32);
        let phys_px = if (self.dpi_scale - 1.0).abs() < 0.001 {
            px_size
        } else {
            ((px_size as f32 * self.dpi_scale).round() as u16).clamp(8, 128)
        };
        let mut cx = phys_x;
        for ch in text.chars() {
            if cx >= phys_clip_right {
                break;
            }
            let glyph = get_or_rasterize_glyph(font, phys_px, weight, ch);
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
        let mut total_w: i32 = 0;
        let mut max_h: i32 = i32::from(px_size.max(8));
        for ch in text.chars() {
            let glyph = get_or_rasterize_glyph(font, px_size, weight, ch);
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
        let rw = glyph.width as i32;
        let rh = glyph.height as i32;
        let clip_right = (x.saturating_add(max_w)).min(self.phys_width as i32);
        let clip_bottom = self.phys_height as i32;
        let stride = self.phys_width as usize * 4;
        let ca = u32::from(color[3]);

        for gy in 0..rh {
            let dy = y.saturating_add(gy);
            if dy < 0 || dy >= clip_bottom {
                continue;
            }
            let row_off = (dy as usize) * stride;
            let src_row = (gy as usize) * (glyph.width as usize);
            for gx in 0..rw {
                let dx = x.saturating_add(gx);
                if dx < 0 {
                    continue;
                }
                if dx >= clip_right {
                    break;
                }
                let cov = glyph.alpha[src_row + (gx as usize)];
                if cov == 0 {
                    continue;
                }
                let src_a = (u32::from(cov) * ca + 127) / 255;
                if src_a == 0 {
                    continue;
                }
                let off = row_off + (dx as usize) * 4;
                let dst = &mut self.pixels[off..off + 4];
                if dst[3] == 255 {
                    let inv = 255 - src_a;
                    dst[0] =
                        ((u32::from(color[0]) * src_a + u32::from(dst[0]) * inv + 127) / 255) as u8;
                    dst[1] =
                        ((u32::from(color[1]) * src_a + u32::from(dst[1]) * inv + 127) / 255) as u8;
                    dst[2] =
                        ((u32::from(color[2]) * src_a + u32::from(dst[2]) * inv + 127) / 255) as u8;
                    dst[3] = 255;
                } else {
                    let inv = 255 - src_a;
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
}

/// Shared background directory fetch state (masterlist HTTPS/HTTP + LAN UDP + Ping probes).
#[derive(Default)]
struct DirectoryFetchSlot {
    listings: Vec<ServerListing>,
    pings_ms: HashMap<String, u32>,
    fetching: bool,
    last_error: Option<String>,
    revision: u64,
}

/// Complete stateful UI controller for the standalone cross-fork Design #2 overlay.
pub struct StandaloneOverlayUi {
    pub screen: OverlayScreen,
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
    pub creator_preset_idx: usize,
    pub creator_error: Option<String>,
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
    render_count: u64,
    skipped_render_count: u64,
    caret_epoch: Instant,
}

impl StandaloneOverlayUi {
    pub fn new(masterlist_url: impl Into<String>) -> Self {
        Self {
            screen: OverlayScreen::StartupBrowser,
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
            creator_preset_idx: 0,
            creator_error: None,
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
                    "COMMANDS: CONNECT <HOST> | DISCONNECT | STATUS | NETGRAPH | DEVHUD | NETDUMP [START|STOP] | RESMON | DIAG | BINDS | BIND <ACT> <KEY> | VOICE_VOL <PID> <0..2> | VOICE_MUTE <PID> | VOICE_VAD [ON|OFF] | VOICE_TEST | SAY <MSG> | CLEAR | QUIT",
                );
                None
            }
            other => {
                self.push_console_log(format!(
                    "UNKNOWN COMMAND '{}' - TYPE 'HELP'",
                    other.to_ascii_uppercase()
                ));
                None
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
        let slot_arc = Arc::clone(&self.fetch_slot);
        let _ = std::thread::Builder::new()
            .name("americasm-browser-fetch".to_owned())
            .spawn(move || {
                let mut combined = Vec::new();
                let mut pings_ms: HashMap<String, u32> = HashMap::new();
                let mut err_msg = None;
                let mut masterlist_count = 0usize;
                match fetch_masterlist_servers(&url, Duration::from_secs(3)) {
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
                        pings_ms.insert(normalize_server_endpoint(&ep).to_ascii_lowercase(), entry.rtt_ms);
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
                self.status_banner = slot.last_error.as_ref().map(|_| {
                    "Server directory offline — use Direct Connect or LAN".to_owned()
                });
            } else {
                self.status_banner = None;
            }
        }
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
                if let Some(live) = self.servers.iter().find(|s| {
                    normalize_server_endpoint(&s.endpoint).eq_ignore_ascii_case(&norm_ep)
                }) {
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
                if !merged.iter().any(|s| {
                    normalize_server_endpoint(&s.endpoint).eq_ignore_ascii_case(&norm_ep)
                }) {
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
        self.screen = OverlayScreen::Loading;
        self.loading_endpoint = normalize_server_endpoint(endpoint);
        self.loading_server_name = if name.trim().is_empty() {
            self.loading_endpoint.clone()
        } else {
            name.trim().to_owned()
        };
        self.loading_stage = LoadingStage::Resolving;
        self.loading_started_at = Some(Instant::now());
        self.loading_resource_synced = 0;
        self.loading_resource_total = 0;
        self.disconnect_card = None;
        self.direct_connect_focused = false;
        self.search_focused = false;
        self.chat_open = false;
    }

    pub fn set_loading_stage(&mut self, stage: LoadingStage) {
        if self.screen == OverlayScreen::Loading {
            self.loading_stage = stage;
        }
    }

    pub fn set_loading_resource_progress(&mut self, synced: usize, total: usize) {
        self.loading_resource_synced = synced;
        self.loading_resource_total = total;
        if self.screen == OverlayScreen::Loading && total > 0 {
            self.loading_stage = LoadingStage::SyncingResources;
        }
    }

    pub fn enter_world(&mut self) {
        self.screen = OverlayScreen::InWorld;
        self.loading_started_at = None;
        self.disconnect_card = None;
        self.direct_connect_focused = false;
        self.search_focused = false;
        self.chat_open = false;
    }

    pub fn return_to_browser(&mut self, reason: Option<String>) {
        self.screen = OverlayScreen::StartupBrowser;
        self.loading_started_at = None;
        self.disconnect_card = None;
        self.chat_open = false;
        self.scoreboard_open = false;
        self.creator_open = false;
        self.status_banner = reason;
    }

    /// Shows the Flat Industrial Reconnect / Back to Browser recovery card on unexpected disconnect.
    pub fn show_disconnect_card(
        &mut self,
        endpoint: String,
        server_name: String,
        reason: String,
    ) {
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

        if !matches!(hit, Some(HitAction::FocusDirectConnect)) {
            self.direct_connect_focused = false;
            self.direct_connect_select_all = false;
        }
        if !matches!(hit, Some(HitAction::FocusSearch)) {
            self.search_focused = false;
            self.search_select_all = false;
        }

        match hit? {
            HitAction::SelectTab(tab) => {
                self.tab = tab;
                self.scroll_offset = 0;
                self.selected_row = None;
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
                self.direct_connect_focused = true;
                self.direct_connect_select_all = false;
                None
            }
            HitAction::FocusSearch => {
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
            HitAction::ClickReconnectLast => {
                let card = self.disconnect_card.take()?;
                let lower = card.reason.to_ascii_lowercase();
                let is_key_mismatch = lower.contains("key mismatch")
                    || lower.contains("key changed")
                    || lower.contains("mitm");
                if is_key_mismatch {
                    self.clear_tofu_pin_for_endpoint(&card.endpoint);
                }
                self.record_recent_server(&card.endpoint, &card.server_name, ServerProfile::default());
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
            HitAction::ClickConnectButton => self.submit_connect(),
            HitAction::CreatorPrevModel => {
                self.creator_preset_idx = if self.creator_preset_idx == 0 {
                    RP_PED_PRESETS.len() - 1
                } else {
                    self.creator_preset_idx - 1
                };
                Some(OverlayCommand::PreviewCharacterModel(
                    RP_PED_PRESETS[self.creator_preset_idx].1,
                ))
            }
            HitAction::CreatorNextModel => {
                self.creator_preset_idx = (self.creator_preset_idx + 1) % RP_PED_PRESETS.len();
                Some(OverlayCommand::PreviewCharacterModel(
                    RP_PED_PRESETS[self.creator_preset_idx].1,
                ))
            }
            HitAction::CreatorSubmit => self.submit_character_creator(),
        }
    }

    fn submit_character_creator(&mut self) -> Option<OverlayCommand> {
        let name = self.creator_name.trim().to_owned();
        if name.len() < 2 {
            self.creator_error = Some("Enter a character name (at least 2 characters).".to_owned());
            return None;
        }
        self.creator_error = None;
        let ped_model = RP_PED_PRESETS[self.creator_preset_idx % RP_PED_PRESETS.len()].1;
        Some(OverlayCommand::CreateCharacter { name, ped_model })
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
        } else if self.screen == OverlayScreen::InWorld && self.creator_open {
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
        } else if self.screen == OverlayScreen::InWorld && self.creator_open {
            self.creator_name.pop();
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
            OverlayScreen::StartupBrowser => {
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
    pub fn compute_ui_fingerprint(
        &self,
        width: u32,
        height: u32,
        hud: &InWorldHudSnapshot,
    ) -> u64 {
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
                h.u8(match self.tab {
                    BrowserTab::All => 0,
                    BrowserTab::Public => 1,
                    BrowserTab::Whitelisted => 2,
                    BrowserTab::Favorites => 3,
                    BrowserTab::Recent => 4,
                });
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
                h.u64(
                    self.loading_started_at
                        .map_or(0, |t| t.elapsed().as_secs()),
                );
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
                h.opt_i64(hud.cash);
                h.opt_i64(hud.bank);
                h.bool(hud.voice_enabled);
                h.bool(hud.voice_ptt);
                h.u8(hud.voice_range as u8);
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
                    h.usize(self.creator_preset_idx);
                    h.opt_str(self.creator_error.as_deref());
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
                for (msg, exp) in &self.toasts {
                    h.str(msg);
                    h.bool(*exp > now);
                }
                if let Some((ref msg, exp)) = self.help_text {
                    h.str(msg);
                    h.bool(exp > now);
                }
                if let Some((fatal, exp)) = self.hitmarker {
                    h.bool(fatal);
                    h.bool(exp > now);
                }
                // 3D world overlays & Proton fallback.
                let has_3d = !hud.world_markers.is_empty()
                    || !hud.world_texts.is_empty()
                    || !hud.nametags.is_empty();
                h.bool(has_3d);
                if has_3d {
                    if let Some(ref cam) = hud.camera {
                        for col in &cam.view_proj {
                            for v in col {
                                h.u32(v.to_bits());
                            }
                        }
                    }
                    h.usize(hud.world_markers.len());
                    h.usize(hud.world_texts.len());
                    h.usize(hud.nametags.len());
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
        let (dw, dh) = OverlayCanvas::measure_text("Export Diagnostics", OverlayFont::Consolas, 12, 600);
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
        let top_h = 56;
        let sidebar_w = (w / 4).clamp(240, 320);

        // Top bar (#1B222C) + 1px bottom border.
        canvas.fill_rect(0, 0, w, top_h, COL_BG_SURFACE);
        canvas.fill_rect(0, top_h - 1, w, 1, COL_BORDER);
        let (_, brand_h) = OverlayCanvas::measure_text("AmericasM", OverlayFont::Outfit, 24, 700);
        canvas.draw_text_styled(
            20,
            (top_h - brand_h) / 2,
            "AmericasM",
            OverlayFont::Outfit,
            24,
            700,
            COL_TEXT_PRIMARY,
        );

        // Top clickable tabs (`All` / `Public` / `Whitelisted` / `Favorites` / `Recent`).
        let mut tab_x = 188;
        for tab in [
            BrowserTab::All,
            BrowserTab::Public,
            BrowserTab::Whitelisted,
            BrowserTab::Favorites,
            BrowserTab::Recent,
        ] {
            let label = tab.label();
            let (tw, th) = OverlayCanvas::measure_text(label, OverlayFont::Outfit, 16, 600);
            let tab_w = (tw + 32).max(68);
            let rect = HitRect::new(tab_x, 10, tab_w, 36);
            let hovered = rect.contains(self.cursor_x, self.cursor_y);
            let bg = if self.tab == tab {
                COL_BG_ROW_ALT
            } else if hovered {
                COL_BG_HOVER
            } else {
                COL_BG_SURFACE
            };
            canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, bg);
            if self.tab == tab {
                canvas.fill_rect(rect.x, rect.y + rect.h - 3, rect.w, 3, COL_ACCENT_BLUE);
            }
            canvas.draw_text_styled(
                rect.x + (rect.w - tw) / 2,
                rect.y + (rect.h - th) / 2,
                label,
                OverlayFont::Outfit,
                16,
                600,
                COL_TEXT_PRIMARY,
            );
            self.hit_rects.push((rect, HitAction::SelectTab(tab)));
            tab_x += tab_w + 8;
        }

        // Refresh button on top right.
        let refresh_rect = HitRect::new(w - 136, 10, 116, 36);
        let refresh_bg = if refresh_rect.contains(self.cursor_x, self.cursor_y) {
            COL_BG_HOVER
        } else {
            COL_BG_ROW_ALT
        };
        canvas.fill_rect(
            refresh_rect.x,
            refresh_rect.y,
            refresh_rect.w,
            refresh_rect.h,
            refresh_bg,
        );
        canvas.stroke_rect(
            refresh_rect.x,
            refresh_rect.y,
            refresh_rect.w,
            refresh_rect.h,
            1,
            COL_BORDER,
        );
        let (ref_w, ref_h) = OverlayCanvas::measure_text("Refresh", OverlayFont::Outfit, 15, 600);
        canvas.draw_text_styled(
            refresh_rect.x + (refresh_rect.w - ref_w) / 2,
            refresh_rect.y + (refresh_rect.h - ref_h) / 2,
            "Refresh",
            OverlayFont::Outfit,
            15,
            600,
            COL_TEXT_PRIMARY,
        );
        self.hit_rects.push((refresh_rect, HitAction::ClickRefresh));

        // Left sidebar (#161C24).
        canvas.fill_rect(0, top_h, sidebar_w, h - top_h, COL_BG_SIDEBAR);
        canvas.fill_rect(sidebar_w - 1, top_h, 1, h - top_h, COL_BORDER);

        // Sidebar: Direct Connect input + green Connect button.
        let pad = 16;
        let inner_w = sidebar_w - pad * 2;
        canvas.draw_text_styled(
            pad,
            top_h + 18,
            "Direct Connect",
            OverlayFont::Outfit,
            14,
            600,
            COL_TEXT_MUTED,
        );

        let dc_rect = HitRect::new(pad, top_h + 44, inner_w, 38);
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
                COL_BORDER
            },
        );
        let dc_text = if self.direct_connect.is_empty() {
            "play.americasm.tech"
        } else {
            &self.direct_connect
        };
        let dc_col = if self.direct_connect.is_empty() {
            COL_TEXT_MUTED
        } else {
            COL_TEXT_PRIMARY
        };
        let (_, dc_h) = OverlayCanvas::measure_text(dc_text, OverlayFont::Outfit, 15, 500);
        canvas.draw_text_clipped(
            dc_rect.x + 10,
            dc_rect.y + (dc_rect.h - dc_h) / 2,
            (dc_rect.w - 20).max(0),
            dc_text,
            OverlayFont::Outfit,
            15,
            500,
            dc_col,
        );
        self.hit_rects
            .push((dc_rect, HitAction::FocusDirectConnect));

        let connect_rect = HitRect::new(pad, top_h + 92, inner_w, 40);
        let connect_bg = if connect_rect.contains(self.cursor_x, self.cursor_y) {
            COL_ACCENT_GREEN_HOVER
        } else {
            COL_ACCENT_GREEN
        };
        canvas.fill_rect(
            connect_rect.x,
            connect_rect.y,
            connect_rect.w,
            connect_rect.h,
            connect_bg,
        );
        let (conn_w, conn_h) =
            OverlayCanvas::measure_text("Connect to Server", OverlayFont::Outfit, 15, 600);
        canvas.draw_text_styled(
            connect_rect.x + (connect_rect.w - conn_w) / 2,
            connect_rect.y + (connect_rect.h - conn_h) / 2,
            "Connect to Server",
            OverlayFont::Outfit,
            15,
            600,
            COL_TEXT_PRIMARY,
        );
        self.hit_rects
            .push((connect_rect, HitAction::ClickConnectButton));

        // Sidebar: Filter toggles.
        canvas.draw_text_styled(
            pad,
            top_h + 154,
            "Filters",
            OverlayFont::Outfit,
            14,
            600,
            COL_TEXT_MUTED,
        );
        let hf_rect = HitRect::new(pad, top_h + 182, inner_w, 32);
        let hf_bg = if hf_rect.contains(self.cursor_x, self.cursor_y) {
            COL_BG_HOVER
        } else {
            COL_BG_SURFACE
        };
        canvas.fill_rect(hf_rect.x, hf_rect.y, hf_rect.w, hf_rect.h, hf_bg);
        let hf_label = if self.hide_full {
            "[x] Hide full"
        } else {
            "[ ] Hide full"
        };
        let (_, hf_h) = OverlayCanvas::measure_text(hf_label, OverlayFont::Outfit, 15, 500);
        canvas.draw_text_styled(
            hf_rect.x + 10,
            hf_rect.y + (hf_rect.h - hf_h) / 2,
            hf_label,
            OverlayFont::Outfit,
            15,
            500,
            COL_TEXT_PRIMARY,
        );
        self.hit_rects.push((hf_rect, HitAction::ToggleHideFull));

        let he_rect = HitRect::new(pad, top_h + 222, inner_w, 32);
        let he_bg = if he_rect.contains(self.cursor_x, self.cursor_y) {
            COL_BG_HOVER
        } else {
            COL_BG_SURFACE
        };
        canvas.fill_rect(he_rect.x, he_rect.y, he_rect.w, he_rect.h, he_bg);
        let he_label = if self.hide_empty {
            "[x] Hide empty"
        } else {
            "[ ] Hide empty"
        };
        let (_, he_h) = OverlayCanvas::measure_text(he_label, OverlayFont::Outfit, 15, 500);
        canvas.draw_text_styled(
            he_rect.x + 10,
            he_rect.y + (he_rect.h - he_h) / 2,
            he_label,
            OverlayFont::Outfit,
            15,
            500,
            COL_TEXT_PRIMARY,
        );
        self.hit_rects.push((he_rect, HitAction::ToggleHideEmpty));

        // Sidebar footer: Flat Industrial Exit button.
        let quit_rect = HitRect::new(pad, (h - 54).max(top_h + 270), inner_w, 38);
        let quit_bg = if quit_rect.contains(self.cursor_x, self.cursor_y) {
            COL_DANGER
        } else {
            COL_BG_SURFACE
        };
        canvas.fill_rect(quit_rect.x, quit_rect.y, quit_rect.w, quit_rect.h, quit_bg);
        canvas.stroke_rect(
            quit_rect.x,
            quit_rect.y,
            quit_rect.w,
            quit_rect.h,
            1,
            COL_DANGER,
        );
        let (q_w, q_h) = OverlayCanvas::measure_text("Exit", OverlayFont::Outfit, 15, 600);
        canvas.draw_text_styled(
            quit_rect.x + (quit_rect.w - q_w) / 2,
            quit_rect.y + (quit_rect.h - q_h) / 2,
            "Exit",
            OverlayFont::Outfit,
            15,
            600,
            COL_TEXT_PRIMARY,
        );
        self.hit_rects.push((quit_rect, HitAction::ClickQuit));

        // Main server catalog search bar + table (Flat Industrial Design #2, 0 gradients).
        let list_x = sidebar_w + 20;
        let list_w = (w - list_x - 20).max(200);
        let search_rect = HitRect::new(list_x, top_h + 18, list_w, 34);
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
                COL_BORDER
            },
        );
        let (search_text, search_col) = if self.search_query.is_empty() {
            (
                "Search servers by name, tags, or region...",
                COL_TEXT_MUTED,
            )
        } else {
            (self.search_query.as_str(), COL_TEXT_PRIMARY)
        };
        let (_, search_th) = OverlayCanvas::measure_text(search_text, OverlayFont::Outfit, 14, 500);
        canvas.draw_text_clipped(
            search_rect.x + 12,
            search_rect.y + (search_rect.h - search_th) / 2,
            (search_rect.w - 24).max(40),
            search_text,
            OverlayFont::Outfit,
            14,
            500,
            search_col,
        );
        self.hit_rects.push((search_rect, HitAction::FocusSearch));

        let list_y = top_h + 62;
        let hdr_h = 34;

        canvas.fill_rect(list_x, list_y, list_w, hdr_h, COL_BG_SURFACE);
        canvas.stroke_rect(list_x, list_y, list_w, hdr_h, 1, COL_BORDER);
        let (_, hdr_th) = OverlayCanvas::measure_text("Server", OverlayFont::Outfit, 14, 600);
        let hdr_ty = list_y + (hdr_h - hdr_th) / 2;
        canvas.draw_text_styled(
            list_x + 14,
            hdr_ty,
            "Server",
            OverlayFont::Outfit,
            14,
            600,
            COL_TEXT_MUTED,
        );
        canvas.draw_text_styled(
            list_x + list_w - 332,
            hdr_ty,
            "Ping",
            OverlayFont::Outfit,
            14,
            600,
            COL_TEXT_MUTED,
        );
        canvas.draw_text_styled(
            list_x + list_w - 238,
            hdr_ty,
            "Players",
            OverlayFont::Outfit,
            14,
            600,
            COL_TEXT_MUTED,
        );
        canvas.draw_text_styled(
            list_x + list_w - 134,
            hdr_ty,
            "Access",
            OverlayFont::Outfit,
            14,
            600,
            COL_TEXT_MUTED,
        );
        canvas.draw_text_styled(
            list_x + list_w - 42,
            hdr_ty,
            "Fav",
            OverlayFont::Outfit,
            14,
            600,
            COL_TEXT_MUTED,
        );

        let visible = self.visible_servers();
        let row_h = 42;
        let max_rows = ((h - (list_y + hdr_h + 44)) / row_h).max(1) as usize;

        if visible.is_empty() {
            let msg = self
                .status_banner
                .as_deref()
                .unwrap_or("No live servers online yet - use Direct Connect or click Refresh");
            canvas.draw_text_clipped(
                list_x + 14,
                list_y + hdr_h + 22,
                (list_w - 28).max(0),
                msg,
                OverlayFont::Outfit,
                15,
                500,
                COL_TEXT_MUTED,
            );
        } else {
            let (_, row_th) = OverlayCanvas::measure_text("Ag", OverlayFont::Outfit, 16, 500);
            for (slot, srv) in visible
                .iter()
                .enumerate()
                .skip(self.scroll_offset)
                .take(max_rows)
            {
                let ry = list_y + hdr_h + ((slot - self.scroll_offset) as i32) * row_h;
                let row_rect = HitRect::new(list_x, ry, list_w, row_h - 2);
                let is_sel = self.selected_row == Some(slot);
                let is_hov = row_rect.contains(self.cursor_x, self.cursor_y);
                let bg = if is_sel || is_hov {
                    COL_BG_HOVER
                } else if slot % 2 == 0 {
                    COL_BG_SURFACE
                } else {
                    COL_BG_ROW_ALT
                };
                canvas.fill_rect(row_rect.x, row_rect.y, row_rect.w, row_rect.h, bg);
                if is_sel {
                    canvas.fill_rect(row_rect.x, row_rect.y, 3, row_rect.h, COL_ACCENT_BLUE);
                }

                // Online status dot (#38B261)
                canvas.fill_rect(row_rect.x + 12, row_rect.y + 16, 8, 8, COL_STATUS_ONLINE);

                let display_name = if srv.name.trim().is_empty() {
                    "Unnamed Server"
                } else {
                    &srv.name
                };
                let row_ty = row_rect.y + (row_rect.h - row_th) / 2;
                canvas.draw_text_clipped(
                    row_rect.x + 28,
                    row_ty,
                    (list_w - 372).max(40),
                    display_name,
                    OverlayFont::Outfit,
                    16,
                    500,
                    COL_TEXT_PRIMARY,
                );

                // Ping badge (`XX ms` or `--`)
                let norm_key = normalize_server_endpoint(&srv.endpoint).to_ascii_lowercase();
                let ping_opt = self.server_pings.get(&norm_key).copied();
                let (ping_str, ping_col) = match ping_opt {
                    Some(ms) if ms <= 80 => (format!("{ms} ms"), COL_STATUS_ONLINE),
                    Some(ms) if ms <= 160 => (format!("{ms} ms"), COL_HEALTH_MID),
                    Some(ms) => (format!("{ms} ms"), COL_DANGER),
                    None => ("-- ms".to_owned(), COL_TEXT_MUTED),
                };
                canvas.draw_text_styled(
                    row_rect.x + list_w - 332,
                    row_ty,
                    &ping_str,
                    OverlayFont::Outfit,
                    14,
                    600,
                    ping_col,
                );

                let players_str = format!("{}/{}", srv.players, srv.max_players);
                canvas.draw_text_styled(
                    row_rect.x + list_w - 238,
                    row_ty,
                    &players_str,
                    OverlayFont::Outfit,
                    15,
                    500,
                    COL_TEXT_PRIMARY,
                );
                let is_lan = srv.tags.iter().any(|t| t.eq_ignore_ascii_case("lan"));
                let (access, access_col) = if is_lan {
                    ("LAN", COL_ACCENT_BLUE)
                } else if srv.is_whitelisted() {
                    ("Whitelist", COL_STATUS_WARN)
                } else {
                    ("Public", COL_STATUS_ONLINE)
                };
                canvas.draw_text_styled(
                    row_rect.x + list_w - 134,
                    row_ty,
                    access,
                    OverlayFont::Outfit,
                    14,
                    600,
                    access_col,
                );

                // Clickable Favorite toggle (`[*]` gold when favorited, `[ ]` muted otherwise).
                let is_fav = self.favorites.contains(&norm_key)
                    || self.favorites.contains(&srv.endpoint.to_ascii_lowercase());
                let fav_rect = HitRect::new(row_rect.x + list_w - 44, row_rect.y + 7, 32, 26);
                let fav_bg = if fav_rect.contains(self.cursor_x, self.cursor_y) {
                    COL_BG_ROW_ALT
                } else {
                    bg
                };
                canvas.fill_rect(fav_rect.x, fav_rect.y, fav_rect.w, fav_rect.h, fav_bg);
                canvas.draw_text_styled(
                    fav_rect.x + 5,
                    fav_rect.y + 5,
                    if is_fav { "[*]" } else { "[ ]" },
                    OverlayFont::Consolas,
                    12,
                    700,
                    if is_fav { COL_HEALTH_MID } else { COL_TEXT_MUTED },
                );

                self.hit_rects
                    .push((row_rect, HitAction::SelectServerRow(slot)));
                self.hit_rects
                    .push((fav_rect, HitAction::ToggleFavoriteRow(slot)));
            }
        }

        // Bottom status strip.
        let foot_y = h - 30;
        canvas.fill_rect(sidebar_w, foot_y, w - sidebar_w, 30, COL_BG_SURFACE);
        let footer = if let Some(ref banner) = self.status_banner {
            format!("{banner}   |   LMP2 AEAD Encrypted")
        } else {
            format!(
                "Directory: {}   |   LMP2 AEAD Encrypted",
                self.masterlist_url
            )
        };
        let (_, foot_h) = OverlayCanvas::measure_text(&footer, OverlayFont::Outfit, 14, 500);
        canvas.draw_text_clipped(
            sidebar_w + 16,
            foot_y + (30 - foot_h) / 2,
            (w - sidebar_w - 32).max(0),
            &footer,
            OverlayFont::Outfit,
            14,
            500,
            if self.status_banner.is_some() {
                COL_STATUS_WARN
            } else {
                COL_TEXT_MUTED
            },
        );

        // Unexpected disconnect / server restart recovery card (Reconnect / Trust New Key / Back to Browser).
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
            canvas.stroke_rect(cx, cy, cw, ch, 2, COL_BORDER);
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
                COL_TEXT_PRIMARY,
            );
            canvas.draw_text_clipped(
                cx + 20,
                cy + 58,
                cw - 40,
                &card.server_name,
                OverlayFont::Outfit,
                18,
                600,
                COL_TEXT_PRIMARY,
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
                COL_TEXT_PRIMARY,
            );

            let back_rect = HitRect::new(cx + cw - 200, btn_y, 180, btn_h);
            let back_bg = if back_rect.contains(self.cursor_x, self.cursor_y) {
                COL_BG_HOVER
            } else {
                COL_BG_ROW_ALT
            };
            canvas.fill_rect(
                back_rect.x,
                back_rect.y,
                back_rect.w,
                back_rect.h,
                back_bg,
            );
            canvas.stroke_rect(
                back_rect.x,
                back_rect.y,
                back_rect.w,
                back_rect.h,
                1,
                COL_BORDER,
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
                COL_TEXT_PRIMARY,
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
        // 100% opaque `#171A21` loading cover (`alpha = 255` on every pixel!).
        canvas.clear(COL_BG_APP);

        let w = canvas.width as i32;
        let h = canvas.height as i32;
        let card_w = (w / 2).clamp(480, 680);
        let card_h = 330;
        let cx = (w - card_w) / 2;
        let cy = (h - card_h) / 2;

        canvas.fill_rect(cx, cy, card_w, card_h, COL_BG_SURFACE);
        canvas.stroke_rect(cx, cy, card_w, card_h, 1, COL_BORDER);

        canvas.draw_text_styled(
            cx + 24,
            cy + 22,
            "Connecting to Server",
            OverlayFont::Outfit,
            14,
            600,
            COL_TEXT_MUTED,
        );

        // Live elapsed timer on top-right of the connection card.
        let elapsed_secs = self
            .loading_started_at
            .map_or(0, |t| t.elapsed().as_secs());
        let elapsed_str = format!("Elapsed {:02}:{:02}", elapsed_secs / 60, elapsed_secs % 60);
        let (ew, _) = OverlayCanvas::measure_text(&elapsed_str, OverlayFont::Consolas, 13, 600);
        canvas.draw_text_styled(
            cx + card_w - ew - 24,
            cy + 23,
            &elapsed_str,
            OverlayFont::Consolas,
            13,
            600,
            COL_TEXT_MUTED,
        );

        canvas.draw_text_clipped(
            cx + 24,
            cy + 46,
            (card_w - 48).max(0),
            &self.loading_server_name,
            OverlayFont::Outfit,
            24,
            700,
            COL_TEXT_PRIMARY,
        );

        let stage_label = self
            .loading_stage
            .label_with_progress(self.loading_resource_synced, self.loading_resource_total);
        canvas.draw_text_clipped(
            cx + 24,
            cy + 86,
            (card_w - 48).max(0),
            &stage_label,
            OverlayFont::Outfit,
            16,
            600,
            COL_ACCENT_BLUE,
        );

        // Flat `#5B8E1C` progress bar (0 gradients!).
        let bar_x = cx + 24;
        let bar_y = cy + 118;
        let bar_w = card_w - 48;
        let bar_h = 16;
        canvas.fill_rect(bar_x, bar_y, bar_w, bar_h, COL_BG_ROW_ALT);
        let pct = self.loading_stage.progress_pct_with_resources(
            self.loading_resource_synced,
            self.loading_resource_total,
        );
        let fill_w = (bar_w * i32::from(pct)) / 100;
        canvas.fill_rect(bar_x, bar_y, fill_w, bar_h, COL_ACCENT_GREEN);

        // Step-by-step Flat Industrial stage list.
        let steps = [
            LoadingStage::Resolving,
            LoadingStage::Connecting,
            LoadingStage::Authenticating,
            LoadingStage::SyncingResources,
            LoadingStage::EnteringLeonida,
        ];
        let cur_idx = self.loading_stage.step_index();
        for (i, st) in steps.iter().enumerate() {
            let sy = cy + 148 + (i as i32) * 23;
            let idx = st.step_index();
            let (tag, col) = if idx < cur_idx {
                ("[OK]", COL_STATUS_ONLINE)
            } else if idx == cur_idx {
                ("[>>]", COL_ACCENT_BLUE)
            } else {
                ("[  ]", COL_TEXT_MUTED)
            };
            let text = if *st == LoadingStage::SyncingResources && self.loading_resource_total > 0 {
                format!(
                    "{tag}  {} ({}/{})",
                    st.short_label(),
                    self.loading_resource_synced.min(self.loading_resource_total),
                    self.loading_resource_total
                )
            } else {
                format!("{tag}  {}", st.short_label())
            };
            canvas.draw_text_clipped(
                cx + 24,
                sy,
                (card_w - 48).max(0),
                &text,
                OverlayFont::Consolas,
                13,
                if idx == cur_idx { 700 } else { 400 },
                col,
            );
        }

        // Clickable Cancel button.
        let cancel_rect = HitRect::new(cx + card_w - 144, cy + card_h - 52, 120, 34);
        let cancel_bg = if cancel_rect.contains(self.cursor_x, self.cursor_y) {
            COL_BG_HOVER
        } else {
            COL_BG_ROW_ALT
        };
        canvas.fill_rect(
            cancel_rect.x,
            cancel_rect.y,
            cancel_rect.w,
            cancel_rect.h,
            cancel_bg,
        );
        canvas.stroke_rect(
            cancel_rect.x,
            cancel_rect.y,
            cancel_rect.w,
            cancel_rect.h,
            1,
            COL_BORDER,
        );
        let (can_w, can_h) = OverlayCanvas::measure_text("Cancel", OverlayFont::Outfit, 15, 600);
        canvas.draw_text_styled(
            cancel_rect.x + (cancel_rect.w - can_w) / 2,
            cancel_rect.y + (cancel_rect.h - can_h) / 2,
            "Cancel",
            OverlayFont::Outfit,
            15,
            600,
            COL_TEXT_PRIMARY,
        );
        self.hit_rects
            .push((cancel_rect, HitAction::ClickCancelLoading));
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

        let w = canvas.width as i32;
        let h = canvas.height as i32;

        // 0. Native-framerate 3D World Overlays (ground markers, floating prompts, overhead nametags).
        render_world_3d_overlay(canvas, hud);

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

        // 1. Top-Right Cash / Bank Money HUD (state-bag driven; hidden if economy off).
        if hud.cash.is_some() || hud.bank.is_some() {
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

        // 2. Bottom-Left 3D Proximity Voice Indicator (`N` PTT).
        if hud.voice_enabled {
            let vx = 20;
            let vy = h - 48;
            let vw = 250;
            let vh = 28;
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

        // 3. Top-Left Chat (`T`) history + input box.
        if !self.chat_history.is_empty() || self.chat_open {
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
        self.toasts.retain(|(_, created)| {
            now.saturating_duration_since(*created) < Duration::from_secs(6)
        });
        for (idx, (msg, _)) in self.toasts.iter().rev().take(4).enumerate() {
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
            if now.saturating_duration_since(created) < Duration::from_millis(2600) {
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
            if now.saturating_duration_since(created) < Duration::from_millis(180) {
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

        // 7. Standalone Design #2 RP Character Creator Modal (first login on server).
        if self.creator_open {
            let mw = 420;
            let mh = 290;
            let mx = 36;
            let my = (h - mh) / 2;
            canvas.fill_rect(mx, my, mw, mh, COL_BG_APP);
            canvas.fill_rect(mx, my, mw, 42, COL_BG_SURFACE);
            canvas.stroke_rect(mx, my, mw, mh, 1, COL_BORDER);
            canvas.fill_rect(mx, my + 42, mw, 1, COL_BORDER);
            canvas.draw_text_styled(
                mx + 16,
                my + 11,
                "CREATE CHARACTER",
                OverlayFont::Outfit,
                18,
                700,
                COL_TEXT_PRIMARY,
            );

            canvas.draw_text_styled(
                mx + 16,
                my + 58,
                "CHARACTER NAME",
                OverlayFont::SegoeUi,
                13,
                600,
                COL_TEXT_MUTED,
            );
            let name_box = HitRect::new(mx + 16, my + 78, mw - 32, 34);
            canvas.fill_rect(
                name_box.x,
                name_box.y,
                name_box.w,
                name_box.h,
                COL_BG_ROW_ALT,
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

            canvas.draw_text_styled(
                mx + 16,
                my + 128,
                "APPEARANCE MODEL",
                OverlayFont::SegoeUi,
                13,
                600,
                COL_TEXT_MUTED,
            );
            let prev_btn = HitRect::new(mx + 16, my + 148, 72, 34);
            let next_btn = HitRect::new(mx + mw - 16 - 72, my + 148, 72, 34);
            let mid_x = prev_btn.x + prev_btn.w + 8;
            let mid_w = next_btn.x - mid_x - 8;
            let prev_col = if prev_btn.contains(self.cursor_x, self.cursor_y) {
                COL_BG_HOVER
            } else {
                COL_BG_SURFACE
            };
            let next_col = if next_btn.contains(self.cursor_x, self.cursor_y) {
                COL_BG_HOVER
            } else {
                COL_BG_SURFACE
            };
            canvas.fill_rect(prev_btn.x, prev_btn.y, prev_btn.w, prev_btn.h, prev_col);
            canvas.stroke_rect(
                prev_btn.x, prev_btn.y, prev_btn.w, prev_btn.h, 1, COL_BORDER,
            );
            canvas.draw_text_styled(
                prev_btn.x + 16,
                prev_btn.y + 9,
                "< Prev",
                OverlayFont::SegoeUi,
                14,
                600,
                COL_TEXT_PRIMARY,
            );
            canvas.fill_rect(next_btn.x, next_btn.y, next_btn.w, next_btn.h, next_col);
            canvas.stroke_rect(
                next_btn.x, next_btn.y, next_btn.w, next_btn.h, 1, COL_BORDER,
            );
            canvas.draw_text_styled(
                next_btn.x + 16,
                next_btn.y + 9,
                "Next >",
                OverlayFont::SegoeUi,
                14,
                600,
                COL_TEXT_PRIMARY,
            );

            canvas.fill_rect(mid_x, my + 148, mid_w, 34, COL_BG_ROW_ALT);
            canvas.stroke_rect(mid_x, my + 148, mid_w, 34, 1, COL_BORDER);
            let preset_label = RP_PED_PRESETS[self.creator_preset_idx % RP_PED_PRESETS.len()].0;
            canvas.draw_text_clipped(
                mid_x + 10,
                my + 156,
                mid_w - 20,
                preset_label,
                OverlayFont::SegoeUi,
                14,
                600,
                COL_TEXT_PRIMARY,
            );
            self.hit_rects.push((prev_btn, HitAction::CreatorPrevModel));
            self.hit_rects.push((next_btn, HitAction::CreatorNextModel));

            if let Some(ref err) = self.creator_error {
                canvas.draw_text_clipped(
                    mx + 16,
                    my + 194,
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
                COL_TEXT_PRIMARY,
            );
            self.hit_rects.push((submit_btn, HitAction::CreatorSubmit));
        }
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

fn get_or_rasterize_glyph(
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
    let cache_lock = GLOBAL_GLYPH_CACHE
        .get_or_init(|| Mutex::new(GlyphCache::new(DEFAULT_GLYPH_CACHE_CAPACITY)));
    if let Ok(mut cache) = cache_lock.lock() {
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

/// Renders native-framerate 3D ground markers, floating world prompts (`DrawText3D`),
/// overhead player nametags (within 25 m), and fallback radar blips in crisp Flat Industrial
/// Design #2 style (zero gradients).
pub fn render_world_3d_overlay(canvas: &mut OverlayCanvas, hud: &InWorldHudSnapshot) {
    let vp_w = canvas.width as f32;
    let vp_h = canvas.height as f32;

    if let Some(cam) = hud.camera {
        // 1. 3D Ground Markers (projected world-space rings / chevrons / pillars).
        for m in &hud.world_markers {
            let max_d = m.draw_dist.clamp(1.0, 500.0);
            let dist = dist_3d(cam.cam_pos, m.pos);
            if !dist.is_finite() || dist > max_d {
                continue;
            }
            let rx = m.scale[0].clamp(0.15, 25.0);
            let ry = m.scale[1].clamp(0.15, 25.0);
            let rz = m.scale[2].clamp(0.15, 25.0);
            let col = if m.color[3] == 0 {
                COL_ACCENT_BLUE
            } else {
                [m.color[0], m.color[1], m.color[2], 0xFF]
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
                        proj[i] = crate::overlay_d3d12::world_to_screen(
                            *p,
                            &cam.view_proj,
                            vp_w,
                            vp_h,
                        );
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
                // Ground ring / cylinder (0 = ground ring, 2 = double-ring pillar).
                _ => {
                    const SEGMENTS: usize = 16;
                    let mut base_ring: [Option<(f32, f32, f32)>; SEGMENTS] = [None; SEGMENTS];
                    let mut top_ring: [Option<(f32, f32, f32)>; SEGMENTS] = [None; SEGMENTS];
                    let draw_top = m.kind == 2;
                    for i in 0..SEGMENTS {
                        let angle = (i as f32) * std::f32::consts::TAU / (SEGMENTS as f32);
                        let wx = m.pos[0] + rx * angle.cos();
                        let wy = m.pos[1] + ry * angle.sin();
                        base_ring[i] = crate::overlay_d3d12::world_to_screen(
                            [wx, wy, m.pos[2] + 0.05],
                            &cam.view_proj,
                            vp_w,
                            vp_h,
                        );
                        if draw_top {
                            top_ring[i] = crate::overlay_d3d12::world_to_screen(
                                [wx, wy, m.pos[2] + rz],
                                &cam.view_proj,
                                vp_w,
                                vp_h,
                            );
                        }
                    }
                    for i in 0..SEGMENTS {
                        let next = (i + 1) % SEGMENTS;
                        if let (Some((x0, y0, _)), Some((x1, y1, _))) =
                            (base_ring[i], base_ring[next])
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
                        if draw_top {
                            if let (Some((x0, y0, _)), Some((x1, y1, _))) =
                                (top_ring[i], top_ring[next])
                            {
                                canvas.draw_line(
                                    x0.round() as i32,
                                    y0.round() as i32,
                                    x1.round() as i32,
                                    y1.round() as i32,
                                    1,
                                    col,
                                );
                            }
                            if i % 4 == 0
                                && let (Some((x0, y0, _)), Some((x1, y1, _))) =
                                    (base_ring[i], top_ring[i])
                            {
                                canvas.draw_line(
                                    x0.round() as i32,
                                    y0.round() as i32,
                                    x1.round() as i32,
                                    y1.round() as i32,
                                    1,
                                    col,
                                );
                            }
                        }
                    }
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
                projected_texts.push((dist, sx.round() as i32, sy.round() as i32, wt.text.as_str()));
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

        // 3. Overhead Player Nametags (within 25 m: `Name (#ID)`, flat health bar, downed, voice).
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
            let bar_h = 4;
            let bh = th + 14 + bar_h;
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

            // Flat health bar track + fill (`#38B261` / `#E0A326` / `#D94444`).
            let track_x = bx + 6;
            let track_y = by + bh - bar_h - 4;
            let track_w = (bw - 12).max(16);
            let ratio = tag.health_ratio.clamp(0.0, 1.0);
            let fill_w = ((track_w as f32) * ratio).round() as i32;
            canvas.fill_rect(track_x, track_y, track_w, bar_h, COL_BG_ROW_ALT);
            if fill_w > 0 {
                canvas.fill_rect(
                    track_x,
                    track_y,
                    fill_w.min(track_w),
                    bar_h,
                    health_bar_color(ratio),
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
}
