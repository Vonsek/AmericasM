//! Standalone Design #2 Flat Steam Industrial Catalog RGBA8 software UI renderer (`overlay_ui`).
//!
//! Zero gradients, zero external font files, 100% flat Design #2 color tokens:
//! - `#171A21` app canvas (100% opaque `alpha = 255` on Startup Browser & Loading Screen)
//! - `#161C24` sidebar
//! - `#1B222C` surface cards / headers
//! - `#232C39` alternating table rows / inputs
//! - `#2A3545` hover highlight
//! - `#5B8E1C` primary connect / progress accent
//! - `#4CA3E8` focus / active tab highlight
//! - `#38B261` online / active voice status indicator

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use americasm_browser::{LanScanner, ServerFilter, fetch_masterlist_servers, filter_listings};
use americasm_proto::{ServerListing, VoiceRange, normalize_server_endpoint};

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
pub const COL_STATUS_WARN: [u8; 4] = [0xD9, 0x77, 0x06, 0xFF];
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
}

impl BrowserTab {
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "ALL",
            Self::Public => "PUBLIC",
            Self::Whitelisted => "WHITELISTED",
            Self::Favorites => "FAVORITES",
        }
    }
}

/// 4-stage Custom Loading Screen progress model.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum LoadingStage {
    SecuringSession = 1,
    VerifyingIdentity = 2,
    SyncingWorld = 3,
    EnteringWorld = 4,
}

impl LoadingStage {
    pub const fn label(self) -> &'static str {
        match self {
            Self::SecuringSession => "1/4  Securing LMP2 AEAD Session",
            Self::VerifyingIdentity => "2/4  Verifying Identity & Resources",
            Self::SyncingWorld => "3/4  Synchronizing World State",
            Self::EnteringWorld => "4/4  Entering World",
        }
    }

    pub const fn progress_pct(self) -> u8 {
        match self {
            Self::SecuringSession => 25,
            Self::VerifyingIdentity => 55,
            Self::SyncingWorld => 82,
            Self::EnteringWorld => 100,
        }
    }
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

/// Semantic action triggered when a [`HitRect`] is clicked.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum HitAction {
    SelectTab(BrowserTab),
    ToggleHideFull,
    ToggleHideEmpty,
    FocusDirectConnect,
    ClickConnectButton,
    ClickRefresh,
    SelectServerRow(usize),
    ToggleFavoriteRow(usize),
    ClickCancelLoading,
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
    pub local_nickname: String,
    pub cash: Option<i64>,
    pub bank: Option<i64>,
    pub voice_enabled: bool,
    pub voice_ptt: bool,
    pub voice_range: VoiceRange,
    pub peers: Vec<(u16, String)>,
}

/// CPU-side RGBA8 overlay framebuffer rendered cleanly with zero gradients.
pub struct OverlayCanvas {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl OverlayCanvas {
    pub fn new(width: u32, height: u32) -> Self {
        let w = width.max(1);
        let h = height.max(1);
        Self {
            width: w,
            height: h,
            pixels: vec![0u8; (w as usize) * (h as usize) * 4],
        }
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        if self.width == w && self.height == h {
            return;
        }
        self.width = w;
        self.height = h;
        self.pixels.resize((w as usize) * (h as usize) * 4, 0);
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
        let x0 = x.max(0) as u32;
        let y0 = y.max(0) as u32;
        let x1 = (x.saturating_add(w)).clamp(0, self.width as i32) as u32;
        let y1 = (y.saturating_add(h)).clamp(0, self.height as i32) as u32;
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let stride = self.width as usize * 4;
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

    pub fn draw_text(&mut self, x: i32, y: i32, text: &str, scale: i32, color: [u8; 4]) {
        let s = scale.max(1);
        let adv = 6 * s;
        let mut cx = x;
        for ch in text.chars() {
            let glyph = bitmap_glyph_5x7(ch);
            for (row, &bits) in glyph.iter().enumerate() {
                for col in 0..5 {
                    if (bits & (1 << (4 - col))) != 0 {
                        self.fill_rect(cx + col * s, y + (row as i32) * s, s, s, color);
                    }
                }
            }
            cx = cx.saturating_add(adv);
            if cx >= self.width as i32 {
                break;
            }
        }
    }
}

/// Shared background directory fetch state (masterlist HTTPS/HTTP + LAN UDP).
#[derive(Default)]
struct DirectoryFetchSlot {
    listings: Vec<ServerListing>,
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
    pub selected_row: Option<usize>,
    pub scroll_offset: usize,
    pub favorites: HashSet<String>,
    pub servers: Vec<ServerListing>,
    pub loading_server_name: String,
    pub loading_endpoint: String,
    pub loading_stage: LoadingStage,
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
    pub scoreboard_open: bool,
    pub status_banner: Option<String>,
    pub cursor_x: i32,
    pub cursor_y: i32,
    pub hit_rects: Vec<(HitRect, HitAction)>,
    pub last_row_click: Option<(usize, Instant)>,
    pub masterlist_url: String,
    fetch_slot: Arc<Mutex<DirectoryFetchSlot>>,
    last_fetch_revision: u64,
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
            selected_row: None,
            scroll_offset: 0,
            favorites: HashSet::new(),
            servers: Vec::new(),
            loading_server_name: String::new(),
            loading_endpoint: String::new(),
            loading_stage: LoadingStage::SecuringSession,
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
            scoreboard_open: false,
            status_banner: None,
            cursor_x: -1,
            cursor_y: -1,
            hit_rects: Vec::with_capacity(64),
            last_row_click: None,
            masterlist_url: masterlist_url.into(),
            fetch_slot: Arc::new(Mutex::new(DirectoryFetchSlot::default())),
            last_fetch_revision: 0,
        }
    }

    /// Returns `true` when mouse cursor should be shown and game input consumed.
    pub fn captures_input(&self) -> bool {
        matches!(
            self.screen,
            OverlayScreen::StartupBrowser | OverlayScreen::Loading
        ) || self.chat_open
            || self.console_open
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

        let (verb, rest) = match trimmed.split_once(char::is_whitespace) {
            Some((v, r)) => (v, r.trim()),
            None => (trimmed, ""),
        };
        match verb.to_ascii_lowercase().as_str() {
            "connect" | "join" => {
                let endpoint = normalize_server_endpoint(rest);
                if endpoint.is_empty() {
                    self.push_console_log("USAGE: CONNECT <HOST[:PORT]>");
                    return None;
                }
                self.push_console_log(format!("CONNECTING TO {endpoint}..."));
                self.console_open = false;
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
                    "COMMANDS: CONNECT <HOST> | JOIN <HOST> | DISCONNECT | STATUS | SAY <MSG> | CLEAR | QUIT",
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
            .name("cta-asi-browser-fetch".to_owned())
            .spawn(move || {
                let mut combined = Vec::new();
                let mut err_msg = None;
                match fetch_masterlist_servers(&url, Duration::from_secs(3)) {
                    Ok(list) => combined.extend(list),
                    Err(e) => err_msg = Some(e.to_string()),
                }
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
                        if !combined
                            .iter()
                            .any(|s| s.endpoint.eq_ignore_ascii_case(&ep))
                        {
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
                if let Ok(mut slot) = slot_arc.lock() {
                    slot.listings = combined;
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
            if self.servers.is_empty() {
                self.status_banner = slot.last_error.clone();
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
        let filter = ServerFilter {
            query: String::new(),
            profile: None,
            favorites_only: self.tab == BrowserTab::Favorites,
            hide_full: self.hide_full,
            hide_empty: self.hide_empty,
        };
        let mut list = filter_listings(&self.servers, &filter, &self.favorites);
        match self.tab {
            BrowserTab::Public => list.retain(|s| !s.is_whitelisted()),
            BrowserTab::Whitelisted => list.retain(ServerListing::is_whitelisted),
            BrowserTab::All | BrowserTab::Favorites => {}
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
        self.loading_stage = LoadingStage::SecuringSession;
        self.direct_connect_focused = false;
        self.chat_open = false;
    }

    pub fn set_loading_stage(&mut self, stage: LoadingStage) {
        if self.screen == OverlayScreen::Loading {
            self.loading_stage = stage;
        }
    }

    pub fn enter_world(&mut self) {
        self.screen = OverlayScreen::InWorld;
        self.direct_connect_focused = false;
        self.chat_open = false;
    }

    pub fn return_to_browser(&mut self, reason: Option<String>) {
        self.screen = OverlayScreen::StartupBrowser;
        self.chat_open = false;
        self.scoreboard_open = false;
        self.status_banner = reason;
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
            HitAction::ClickRefresh => Some(OverlayCommand::RefreshDirectory),
            HitAction::ClickCancelLoading => {
                self.return_to_browser(Some("Connection cancelled.".to_owned()));
                Some(OverlayCommand::CancelConnect)
            }
            HitAction::ToggleFavoriteRow(row_idx) => {
                let visible = self.visible_servers();
                if let Some(srv) = visible.get(row_idx) {
                    let key = srv.endpoint.to_ascii_lowercase();
                    if !self.favorites.remove(&key) {
                        self.favorites.insert(key);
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
                    self.begin_loading(&endpoint, &name);
                    return Some(OverlayCommand::Connect {
                        endpoint,
                        server_name: name,
                    });
                }
                None
            }
            HitAction::ClickConnectButton => self.submit_connect(),
        }
    }

    /// Submits the currently focused Direct Connect endpoint (or selected server row) using
    /// portless [`normalize_server_endpoint`].
    pub fn submit_connect(&mut self) -> Option<OverlayCommand> {
        let raw = self.direct_connect.trim();
        let (endpoint, name) = if !raw.is_empty() {
            let norm = normalize_server_endpoint(raw);
            if norm.is_empty() {
                self.status_banner = Some("Enter a valid server address.".to_owned());
                return None;
            }
            let display = self
                .servers
                .iter()
                .find(|s| normalize_server_endpoint(&s.endpoint).eq_ignore_ascii_case(&norm))
                .map_or_else(|| norm.clone(), |s| s.name.clone());
            (norm, display)
        } else if let Some(idx) = self.selected_row {
            let visible = self.visible_servers();
            let srv = visible.get(idx)?;
            (normalize_server_endpoint(&srv.endpoint), srv.name.clone())
        } else {
            self.status_banner = Some("Select a server or enter an address.".to_owned());
            return None;
        };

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
        if self.screen == OverlayScreen::StartupBrowser && self.direct_connect_focused {
            if self.direct_connect_select_all {
                self.direct_connect.clear();
                self.direct_connect_select_all = false;
            }
            if self.direct_connect.len() < MAX_DIRECT_CONNECT_LEN {
                self.direct_connect.push(ch);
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
        if self.screen == OverlayScreen::StartupBrowser && self.direct_connect_focused {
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
        if self.screen == OverlayScreen::StartupBrowser && self.direct_connect_focused {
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
        if self.screen == OverlayScreen::StartupBrowser && self.direct_connect_focused {
            if self.direct_connect_select_all {
                self.direct_connect.clear();
                self.direct_connect_select_all = false;
            } else {
                self.direct_connect.pop();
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
                None
            }
            _ => None,
        }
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
        match self.screen {
            OverlayScreen::StartupBrowser => self.render_startup_browser(canvas),
            OverlayScreen::Loading => self.render_loading_screen(canvas),
            OverlayScreen::InWorld => self.render_in_world_hud(canvas, hud),
        }
        if self.console_open {
            self.render_console_overlay(canvas);
        }
    }

    fn render_console_overlay(&self, canvas: &mut OverlayCanvas) {
        let w = canvas.width as i32;
        let h = canvas.height as i32;
        let panel_h = (h / 2).clamp(220, 480).min(h);
        let prompt_h = 34;
        let header_h = 28;

        // Top-half Design #2 flat `#11161E` terminal with `#2E3A4B` bottom border.
        canvas.fill_rect(0, 0, w, panel_h, COL_CONSOLE_BG);
        canvas.fill_rect(0, 0, w, header_h, COL_CONSOLE_PROMPT_BG);
        canvas.fill_rect(0, header_h - 1, w, 1, COL_CONSOLE_BORDER);
        canvas.draw_text(
            14,
            7,
            "AMERICASM CONSOLE [F8]  -  UP/DOWN HISTORY  |  WHEEL SCROLL  |  CTRL+V PASTE",
            2,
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
            } else if line.starts_with("UNKNOWN") || line.starts_with("USAGE:") {
                COL_STATUS_WARN
            } else {
                COL_TEXT_PRIMARY
            };
            canvas.draw_text(14, log_area_y + (i as i32) * line_h, line, 2, color);
        }

        // Bottom prompt bar (`#171A21`) + `#2E3A4B` 2px bottom border.
        let prompt_y = panel_h - prompt_h;
        canvas.fill_rect(0, prompt_y, w, prompt_h, COL_CONSOLE_PROMPT_BG);
        canvas.fill_rect(0, prompt_y, w, 1, COL_CONSOLE_BORDER);
        canvas.fill_rect(0, panel_h - 2, w, 2, COL_CONSOLE_BORDER);
        let prompt = format!("> {}_", self.console_input);
        canvas.draw_text(14, prompt_y + 10, &prompt, 2, COL_TEXT_PRIMARY);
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
        canvas.draw_text(20, 18, "AMERICASM", 3, COL_TEXT_PRIMARY);

        // Top clickable tabs (`ALL` / `PUBLIC` / `WHITELISTED` / `FAVORITES`).
        let mut tab_x = 220;
        for tab in [
            BrowserTab::All,
            BrowserTab::Public,
            BrowserTab::Whitelisted,
            BrowserTab::Favorites,
        ] {
            let label = tab.label();
            let tab_w = (label.len() as i32) * 12 + 28;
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
            canvas.draw_text(rect.x + 14, rect.y + 11, label, 2, COL_TEXT_PRIMARY);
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
        canvas.draw_text(
            refresh_rect.x + 16,
            refresh_rect.y + 11,
            "REFRESH",
            2,
            COL_TEXT_PRIMARY,
        );
        self.hit_rects.push((refresh_rect, HitAction::ClickRefresh));

        // Left sidebar (#161C24).
        canvas.fill_rect(0, top_h, sidebar_w, h - top_h, COL_BG_SIDEBAR);
        canvas.fill_rect(sidebar_w - 1, top_h, 1, h - top_h, COL_BORDER);

        // Sidebar: Direct Connect input + green Connect button.
        let pad = 16;
        let inner_w = sidebar_w - pad * 2;
        canvas.draw_text(pad, top_h + 20, "DIRECT CONNECT", 2, COL_TEXT_MUTED);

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
        canvas.draw_text(dc_rect.x + 10, dc_rect.y + 12, dc_text, 2, dc_col);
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
        canvas.draw_text(
            connect_rect.x + 14,
            connect_rect.y + 13,
            "CONNECT TO SERVER",
            2,
            COL_TEXT_PRIMARY,
        );
        self.hit_rects
            .push((connect_rect, HitAction::ClickConnectButton));

        // Sidebar: Filter toggles.
        canvas.draw_text(pad, top_h + 156, "FILTERS", 2, COL_TEXT_MUTED);
        let hf_rect = HitRect::new(pad, top_h + 182, inner_w, 32);
        let hf_bg = if hf_rect.contains(self.cursor_x, self.cursor_y) {
            COL_BG_HOVER
        } else {
            COL_BG_SURFACE
        };
        canvas.fill_rect(hf_rect.x, hf_rect.y, hf_rect.w, hf_rect.h, hf_bg);
        canvas.draw_text(
            hf_rect.x + 10,
            hf_rect.y + 9,
            if self.hide_full {
                "[X] HIDE FULL"
            } else {
                "[ ] HIDE FULL"
            },
            2,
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
        canvas.draw_text(
            he_rect.x + 10,
            he_rect.y + 9,
            if self.hide_empty {
                "[X] HIDE EMPTY"
            } else {
                "[ ] HIDE EMPTY"
            },
            2,
            COL_TEXT_PRIMARY,
        );
        self.hit_rects.push((he_rect, HitAction::ToggleHideEmpty));

        // Main server catalog table.
        let list_x = sidebar_w + 20;
        let list_y = top_h + 20;
        let list_w = (w - list_x - 20).max(200);
        let hdr_h = 34;

        canvas.fill_rect(list_x, list_y, list_w, hdr_h, COL_BG_SURFACE);
        canvas.stroke_rect(list_x, list_y, list_w, hdr_h, 1, COL_BORDER);
        canvas.draw_text(list_x + 14, list_y + 10, "SERVER", 2, COL_TEXT_MUTED);
        canvas.draw_text(
            list_x + list_w - 220,
            list_y + 10,
            "PLAYERS",
            2,
            COL_TEXT_MUTED,
        );
        canvas.draw_text(
            list_x + list_w - 100,
            list_y + 10,
            "ACCESS",
            2,
            COL_TEXT_MUTED,
        );

        let visible = self.visible_servers();
        let row_h = 42;
        let max_rows = ((h - (list_y + hdr_h + 44)) / row_h).max(1) as usize;

        if visible.is_empty() {
            let msg = self
                .status_banner
                .as_deref()
                .unwrap_or("NO LIVE SERVERS ONLINE YET - USE DIRECT CONNECT OR CLICK REFRESH");
            canvas.draw_text(list_x + 14, list_y + hdr_h + 24, msg, 2, COL_TEXT_MUTED);
        } else {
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
                    "UNNAMED SERVER"
                } else {
                    &srv.name
                };
                canvas.draw_text(
                    row_rect.x + 28,
                    row_rect.y + 13,
                    display_name,
                    2,
                    COL_TEXT_PRIMARY,
                );

                let players_str = format!("{}/{}", srv.players, srv.max_players);
                canvas.draw_text(
                    row_rect.x + list_w - 220,
                    row_rect.y + 13,
                    &players_str,
                    2,
                    COL_TEXT_PRIMARY,
                );
                let access = if srv.is_whitelisted() {
                    "WHITELIST"
                } else {
                    "PUBLIC"
                };
                let access_col = if srv.is_whitelisted() {
                    COL_STATUS_WARN
                } else {
                    COL_STATUS_ONLINE
                };
                canvas.draw_text(
                    row_rect.x + list_w - 100,
                    row_rect.y + 13,
                    access,
                    2,
                    access_col,
                );

                self.hit_rects
                    .push((row_rect, HitAction::SelectServerRow(slot)));
            }
        }

        // Bottom status strip.
        let foot_y = h - 30;
        canvas.fill_rect(sidebar_w, foot_y, w - sidebar_w, 30, COL_BG_SURFACE);
        let footer = format!(
            "DIRECTORY: {}   |   LMP2 AEAD ENCRYPTED",
            self.masterlist_url
        );
        canvas.draw_text(sidebar_w + 16, foot_y + 9, &footer, 2, COL_TEXT_MUTED);
    }

    fn render_loading_screen(&mut self, canvas: &mut OverlayCanvas) {
        // 100% opaque `#171A21` loading cover (`alpha = 255` on every pixel!).
        canvas.clear(COL_BG_APP);

        let w = canvas.width as i32;
        let h = canvas.height as i32;
        let card_w = (w / 2).clamp(420, 620);
        let card_h = 250;
        let cx = (w - card_w) / 2;
        let cy = (h - card_h) / 2;

        canvas.fill_rect(cx, cy, card_w, card_h, COL_BG_SURFACE);
        canvas.stroke_rect(cx, cy, card_w, card_h, 1, COL_BORDER);

        canvas.draw_text(cx + 24, cy + 24, "CONNECTING TO SERVER", 2, COL_TEXT_MUTED);
        canvas.draw_text(
            cx + 24,
            cy + 52,
            &self.loading_server_name,
            3,
            COL_TEXT_PRIMARY,
        );
        canvas.draw_text(
            cx + 24,
            cy + 96,
            self.loading_stage.label(),
            2,
            COL_ACCENT_BLUE,
        );

        // Flat `#5B8E1C` progress bar (0 gradients!).
        let bar_x = cx + 24;
        let bar_y = cy + 132;
        let bar_w = card_w - 48;
        let bar_h = 18;
        canvas.fill_rect(bar_x, bar_y, bar_w, bar_h, COL_BG_ROW_ALT);
        let fill_w = (bar_w * i32::from(self.loading_stage.progress_pct())) / 100;
        canvas.fill_rect(bar_x, bar_y, fill_w, bar_h, COL_ACCENT_GREEN);

        // Clickable Cancel button.
        let cancel_rect = HitRect::new(cx + card_w - 144, cy + card_h - 56, 120, 36);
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
        canvas.draw_text(
            cancel_rect.x + 22,
            cancel_rect.y + 11,
            "CANCEL",
            2,
            COL_TEXT_PRIMARY,
        );
        self.hit_rects
            .push((cancel_rect, HitAction::ClickCancelLoading));
    }

    fn render_in_world_hud(&mut self, canvas: &mut OverlayCanvas, hud: &InWorldHudSnapshot) {
        // Transparent background so the live 3D game world shows cleanly underneath.
        canvas.clear(COL_TRANSPARENT);

        let w = canvas.width as i32;
        let h = canvas.height as i32;

        // 1. Top-Right Cash / Bank Money HUD (state-bag driven; hidden if economy off).
        if hud.cash.is_some() || hud.bank.is_some() {
            let box_w = 220;
            let box_h = 62;
            let bx = w - box_w - 20;
            let by = 20;
            canvas.fill_rect(bx, by, box_w, box_h, COL_BG_SURFACE);
            canvas.stroke_rect(bx, by, box_w, box_h, 1, COL_BORDER);
            let cash_str = format!("CASH  ${}", hud.cash.unwrap_or(0));
            let bank_str = format!("BANK  ${}", hud.bank.unwrap_or(0));
            canvas.draw_text(bx + 12, by + 11, &cash_str, 2, COL_STATUS_ONLINE);
            canvas.draw_text(bx + 12, by + 35, &bank_str, 2, COL_ACCENT_BLUE);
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
                VoiceRange::Whisper => "WHISPER",
                VoiceRange::Normal => "NORMAL",
                VoiceRange::Shout => "SHOUT",
            };
            let label = if hud.voice_ptt {
                format!("VOICE: TALK ({range_str})")
            } else {
                format!("VOICE [N]: {range_str}")
            };
            canvas.draw_text(vx + 26, vy + 7, &label, 2, COL_TEXT_PRIMARY);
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
                canvas.draw_text(cx + 10, cy + 8 + (i as i32) * 20, line, 2, COL_TEXT_PRIMARY);
            }
            if self.chat_open {
                let iy = cy + lines_h + 8;
                canvas.fill_rect(cx + 8, iy, cw - 16, 28, COL_BG_ROW_ALT);
                canvas.stroke_rect(cx + 8, iy, cw - 16, 28, 1, COL_ACCENT_BLUE);
                let prompt = format!("> {}_", self.chat_input);
                canvas.draw_text(cx + 14, iy + 7, &prompt, 2, COL_TEXT_PRIMARY);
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
                "{}   ({}/{})   {} MS",
                hud.server_name, hud.player_count, hud.max_players, hud.rtt_ms
            );
            canvas.draw_text(sx + 16, sy + 16, &header, 2, COL_TEXT_PRIMARY);
            canvas.fill_rect(sx, sy + 44, sw, 1, COL_BORDER);
            canvas.draw_text(
                sx + 16,
                sy + 54,
                &format!("LOCAL: {}", hud.local_nickname),
                2,
                COL_ACCENT_BLUE,
            );
            for (i, (pid, nick)) in hud.peers.iter().take(16).enumerate() {
                let ry = sy + 80 + (i as i32) * 26;
                if i % 2 == 1 {
                    canvas.fill_rect(sx + 8, ry - 2, sw - 16, 24, COL_BG_ROW_ALT);
                }
                canvas.draw_text(
                    sx + 16,
                    ry + 3,
                    &format!("#{pid}  {nick}"),
                    2,
                    COL_TEXT_PRIMARY,
                );
            }
        }
    }
}

/// Compact 5x7 uppercase/ASCII bitmap font for crisp zero-dependency UI rendering.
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
