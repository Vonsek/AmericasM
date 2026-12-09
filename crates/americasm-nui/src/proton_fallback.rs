//! Proton / Wine / Steam Deck host environment detection and graceful native DX12 NUI fallback.
//!
//! When running under Wine or Steam Proton (including Steam Deck) where Microsoft Edge WebView2
//! is unavailable, [`ProtonFallbackBridge`] automatically selects
//! [`FallbackRenderMode::ProtonNativeDx12Fallback`] and maintains a clean, lock-free render-command
//! model for HUD banners, chat messages, notification toasts, server browser entries, and focus
//! lease state so Linux/Steam Deck players remain fully playable.
//!
//! All core logic is 100% safe Rust; the optional Windows `ntdll.dll!wine_get_version` export
//! probe is strictly isolated in [`probe_ntdll_wine_get_version`].

use std::collections::{BTreeMap, VecDeque};
use std::fmt;

use crate::ActiveNuiView;

/// Maximum simultaneous HUD banners rendered in fallback mode.
pub const MAX_FALLBACK_BANNERS: usize = 8;

/// Maximum retained chat messages in the fallback ring buffer.
pub const MAX_FALLBACK_CHAT_MESSAGES: usize = 64;

/// Maximum simultaneous notification toasts in the fallback queue.
pub const MAX_FALLBACK_TOASTS: usize = 8;

/// Maximum server browser entries retained in fallback mode.
pub const MAX_FALLBACK_SERVERS: usize = 128;

/// Detected host runtime environment.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum HostRuntimeEnv {
    /// Native Microsoft Windows host.
    NativeWindows,
    /// Vanilla Wine compatibility layer on Linux/macOS.
    Wine,
    /// Valve Steam Proton / Steam Deck compatibility environment.
    ProtonSteamDeck,
}

impl fmt::Display for HostRuntimeEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NativeWindows => f.write_str("NativeWindows"),
            Self::Wine => f.write_str("Wine"),
            Self::ProtonSteamDeck => f.write_str("ProtonSteamDeck"),
        }
    }
}

/// Selected NUI rendering backend mode accounting for Wine/Proton fallback.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum FallbackRenderMode {
    /// Edge WebView2 runtime is available and active.
    WebView2DirectComposition,
    /// WebView2 is unavailable under Wine/Proton; render playable UI via native DX12 overlay.
    ProtonNativeDx12Fallback,
    /// WebView2 is unavailable on native Windows or headless test environment.
    HeadlessFallback,
}

impl fmt::Display for FallbackRenderMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WebView2DirectComposition => f.write_str("WebView2DirectComposition"),
            Self::ProtonNativeDx12Fallback => f.write_str("ProtonNativeDx12Fallback"),
            Self::HeadlessFallback => f.write_str("HeadlessFallback"),
        }
    }
}

/// Snapshot of environment signals used to classify [`HostRuntimeEnv`] deterministically.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HostEnvSnapshot {
    pub wine_prefix: Option<String>,
    pub steam_compat_data_path: Option<String>,
    pub proton_version: Option<String>,
    pub steam_deck: bool,
    pub ntdll_has_wine_export: bool,
}

impl HostEnvSnapshot {
    /// Captures the live process environment (`WINEPREFIX`, `STEAM_COMPAT_DATA_PATH`,
    /// `PROTON_VERSION`, `SteamDeck`, and `ntdll.dll!wine_get_version` on Windows).
    pub fn capture_current() -> Self {
        Self {
            wine_prefix: non_empty_env("WINEPREFIX"),
            steam_compat_data_path: non_empty_env("STEAM_COMPAT_DATA_PATH"),
            proton_version: non_empty_env("PROTON_VERSION"),
            steam_deck: non_empty_env("SteamDeck").is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")),
            ntdll_has_wine_export: probe_ntdll_wine_get_version(),
        }
    }

    /// Classifies the host environment from this snapshot.
    pub fn classify(&self) -> HostRuntimeEnv {
        let is_proton = self.steam_deck
            || has_non_empty(&self.proton_version)
            || has_non_empty(&self.steam_compat_data_path);
        if is_proton {
            return HostRuntimeEnv::ProtonSteamDeck;
        }
        if has_non_empty(&self.wine_prefix) || self.ntdll_has_wine_export {
            return HostRuntimeEnv::Wine;
        }
        HostRuntimeEnv::NativeWindows
    }
}

/// Detects the current host runtime environment (`NativeWindows`, `Wine`, or `ProtonSteamDeck`).
pub fn detect_host_runtime_env() -> HostRuntimeEnv {
    HostEnvSnapshot::capture_current().classify()
}

/// Selects the appropriate NUI rendering mode for `env` and `webview2_available`.
pub const fn select_fallback_render_mode(
    env: HostRuntimeEnv,
    webview2_available: bool,
) -> FallbackRenderMode {
    if webview2_available {
        return FallbackRenderMode::WebView2DirectComposition;
    }
    match env {
        HostRuntimeEnv::Wine | HostRuntimeEnv::ProtonSteamDeck => {
            FallbackRenderMode::ProtonNativeDx12Fallback
        }
        HostRuntimeEnv::NativeWindows => FallbackRenderMode::HeadlessFallback,
    }
}

/// Safely probes whether `ntdll.dll` exports `wine_get_version` on Windows without loading
/// external DLLs and without executing foreign code. Always returns `false` on non-Windows.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn probe_ntdll_wine_get_version() -> bool {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

    const NTDLL_W: &[u16] = &[
        b'n' as u16,
        b't' as u16,
        b'd' as u16,
        b'l' as u16,
        b'l' as u16,
        b'.' as u16,
        b'd' as u16,
        b'l' as u16,
        b'l' as u16,
        0,
    ];
    const WINE_GET_VERSION: &[u8] = b"wine_get_version\0";

    // SAFETY: `ntdll.dll` is always mapped in Windows/Wine user-mode processes; both strings
    // are NUL-terminated static constants. We only inspect whether the export pointer exists.
    unsafe {
        let hmod = GetModuleHandleW(NTDLL_W.as_ptr());
        if hmod.is_null() {
            return false;
        }
        GetProcAddress(hmod, WINE_GET_VERSION.as_ptr()).is_some()
    }
}

/// Non-Windows stub (Wine/Proton detection uses environment variables on non-Windows hosts).
#[cfg(not(windows))]
pub fn probe_ntdll_wine_get_version() -> bool {
    false
}

/// Severity tier for a fallback notification toast.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum NotificationSeverity {
    Info,
    Success,
    Warning,
    Error,
}

/// Active HUD banner rendered by the native DX12 fallback overlay.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HudBanner {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub accent_rgba: u32,
}

/// Chat entry stored in [`ProtonFallbackBridge`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FallbackChatMessage {
    pub seq: u64,
    pub sender: String,
    pub channel: String,
    pub text: String,
    pub timestamp_ms: u64,
}

/// Expiring notification toast stored in [`ProtonFallbackBridge`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FallbackToast {
    pub id: u64,
    pub severity: NotificationSeverity,
    pub title: String,
    pub body: String,
    pub expires_at_ms: u64,
}

/// Compact server listing row for the fallback in-game Server Browser.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FallbackServerEntry {
    pub name: String,
    pub endpoint: String,
    pub players: u16,
    pub max_players: u16,
    pub ping_ms: Option<u32>,
}

/// Focus lease state tracked by [`ProtonFallbackBridge`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FallbackFocusLease {
    pub owner: Option<String>,
    pub active_view: ActiveNuiView,
    pub has_focus: bool,
    pub has_cursor: bool,
    pub keep_input: bool,
}

impl FallbackFocusLease {
    /// Returns `true` when keyboard input should be routed to the fallback UI instead of the game.
    pub const fn captures_keyboard(&self) -> bool {
        self.has_focus && !self.keep_input
    }
}

/// High-level render commands consumed by the native DX12 overlay renderer when WebView2 is absent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FallbackRenderCommand {
    DrawBanner(HudBanner),
    DrawChatLog {
        open: bool,
        entries: Vec<FallbackChatMessage>,
    },
    DrawToast(FallbackToast),
    DrawServerBrowser {
        entries: Vec<FallbackServerEntry>,
        selected_index: usize,
    },
    UpdateCursor {
        visible: bool,
        capture_keyboard: bool,
    },
}

/// Graceful state & render-command bridge used automatically when Edge WebView2 is unavailable
/// under Wine/Proton (`mode=ProtonNativeDx12Fallback`).
#[derive(Clone, Debug)]
pub struct ProtonFallbackBridge {
    env: HostRuntimeEnv,
    mode: FallbackRenderMode,
    banners: BTreeMap<String, HudBanner>,
    chat: VecDeque<FallbackChatMessage>,
    toasts: VecDeque<FallbackToast>,
    servers: Vec<FallbackServerEntry>,
    selected_server: usize,
    focus: FallbackFocusLease,
    next_seq: u64,
}

impl ProtonFallbackBridge {
    /// Creates a fallback bridge for an explicit [`HostRuntimeEnv`] and WebView2 availability flag.
    pub fn new(env: HostRuntimeEnv, webview2_available: bool) -> Self {
        let mode = select_fallback_render_mode(env, webview2_available);
        Self {
            env,
            mode,
            banners: BTreeMap::new(),
            chat: VecDeque::with_capacity(MAX_FALLBACK_CHAT_MESSAGES),
            toasts: VecDeque::with_capacity(MAX_FALLBACK_TOASTS),
            servers: Vec::new(),
            selected_server: 0,
            focus: FallbackFocusLease::default(),
            next_seq: 1,
        }
    }

    /// Detects the live host runtime environment and constructs a [`ProtonFallbackBridge`].
    pub fn detect_default(webview2_available: bool) -> Self {
        Self::new(detect_host_runtime_env(), webview2_available)
    }

    pub const fn host_env(&self) -> HostRuntimeEnv {
        self.env
    }

    pub const fn mode(&self) -> FallbackRenderMode {
        self.mode
    }

    pub const fn is_proton_dx12_fallback(&self) -> bool {
        matches!(self.mode, FallbackRenderMode::ProtonNativeDx12Fallback)
    }

    /// Inserts or updates a HUD banner, capping active banners at [`MAX_FALLBACK_BANNERS`].
    pub fn set_banner(
        &mut self,
        id: &str,
        title: &str,
        subtitle: &str,
        accent_rgba: u32,
    ) -> bool {
        let clean_id = sanitize_line(id, 48);
        if clean_id.is_empty() {
            return false;
        }
        if !self.banners.contains_key(&clean_id)
            && self.banners.len() >= MAX_FALLBACK_BANNERS
            && let Some(first_key) = self.banners.keys().next().cloned()
        {
            self.banners.remove(&first_key);
        }
        self.banners.insert(
            clean_id.clone(),
            HudBanner {
                id: clean_id,
                title: sanitize_line(title, 96),
                subtitle: sanitize_line(subtitle, 160),
                accent_rgba,
            },
        );
        true
    }

    /// Removes a HUD banner by `id`.
    pub fn clear_banner(&mut self, id: &str) -> bool {
        self.banners.remove(id).is_some()
    }

    pub fn banners(&self) -> Vec<HudBanner> {
        self.banners.values().cloned().collect()
    }

    /// Appends a sanitized chat message to the bounded ring buffer and returns its sequence number.
    pub fn push_chat(
        &mut self,
        sender: &str,
        channel: &str,
        text: &str,
        timestamp_ms: u64,
    ) -> u64 {
        let seq = self.alloc_seq();
        while self.chat.len() >= MAX_FALLBACK_CHAT_MESSAGES {
            self.chat.pop_front();
        }
        self.chat.push_back(FallbackChatMessage {
            seq,
            sender: sanitize_line(sender, 48),
            channel: sanitize_line(channel, 24),
            text: sanitize_line(text, 256),
            timestamp_ms,
        });
        seq
    }

    pub fn chat_messages(&self) -> &VecDeque<FallbackChatMessage> {
        &self.chat
    }

    /// Pushes a notification toast with TTL `ttl_ms`, dropping the oldest toast if full.
    pub fn push_toast(
        &mut self,
        severity: NotificationSeverity,
        title: &str,
        body: &str,
        now_ms: u64,
        ttl_ms: u64,
    ) -> u64 {
        let id = self.alloc_seq();
        while self.toasts.len() >= MAX_FALLBACK_TOASTS {
            self.toasts.pop_front();
        }
        self.toasts.push_back(FallbackToast {
            id,
            severity,
            title: sanitize_line(title, 80),
            body: sanitize_line(body, 200),
            expires_at_ms: now_ms.saturating_add(ttl_ms),
        });
        id
    }

    /// Prunes expired toasts at `now_ms`, returning the number removed.
    pub fn tick_expire_toasts(&mut self, now_ms: u64) -> usize {
        let before = self.toasts.len();
        self.toasts.retain(|t| t.expires_at_ms > now_ms);
        before - self.toasts.len()
    }

    pub fn active_toasts(&self) -> &VecDeque<FallbackToast> {
        &self.toasts
    }

    /// Replaces the fallback Server Browser listing, clamping to [`MAX_FALLBACK_SERVERS`].
    pub fn set_server_browser_entries(&mut self, entries: Vec<FallbackServerEntry>) {
        self.servers = entries
            .into_iter()
            .take(MAX_FALLBACK_SERVERS)
            .map(|mut e| {
                e.name = sanitize_line(&e.name, 96);
                e.endpoint = sanitize_line(&e.endpoint, 128);
                e
            })
            .collect();
        if self.servers.is_empty() {
            self.selected_server = 0;
        } else if self.selected_server >= self.servers.len() {
            self.selected_server = self.servers.len() - 1;
        }
    }

    /// Updates the selected server browser row (clamped to valid bounds).
    pub fn select_server(&mut self, index: usize) {
        if self.servers.is_empty() {
            self.selected_server = 0;
        } else {
            self.selected_server = index.min(self.servers.len() - 1);
        }
    }

    pub fn selected_server(&self) -> Option<&FallbackServerEntry> {
        self.servers.get(self.selected_server)
    }

    /// Acquires or updates the fallback focus lease for `owner` and `view`.
    pub fn acquire_focus(
        &mut self,
        owner: Option<&str>,
        view: ActiveNuiView,
        has_focus: bool,
        has_cursor: bool,
        keep_input: bool,
    ) {
        self.focus = FallbackFocusLease {
            owner: owner.map(|o| sanitize_line(o, 64)),
            active_view: view,
            has_focus,
            has_cursor,
            keep_input,
        };
    }

    /// Releases the focus lease if currently owned by `owner`, returning `true` if released.
    pub fn release_focus_for(&mut self, owner: &str) -> bool {
        if self.focus.owner.as_deref() == Some(owner) {
            self.focus = FallbackFocusLease::default();
            return true;
        }
        false
    }

    /// Unblockable emergency escape hatch (`Shift+Esc`): immediately clears focus & cursor.
    pub fn emergency_release_focus(&mut self) {
        self.focus = FallbackFocusLease::default();
    }

    pub fn focus(&self) -> &FallbackFocusLease {
        &self.focus
    }

    /// Builds the deterministic list of native DX12 overlay render commands for the current frame.
    pub fn build_render_commands(&self, now_ms: u64) -> Vec<FallbackRenderCommand> {
        let mut cmds = Vec::with_capacity(self.banners.len() + self.toasts.len() + 3);
        for banner in self.banners.values() {
            cmds.push(FallbackRenderCommand::DrawBanner(banner.clone()));
        }
        if !self.chat.is_empty() || self.focus.active_view == ActiveNuiView::Chat {
            cmds.push(FallbackRenderCommand::DrawChatLog {
                open: self.focus.active_view == ActiveNuiView::Chat,
                entries: self.chat.iter().cloned().collect(),
            });
        }
        for toast in &self.toasts {
            if toast.expires_at_ms > now_ms {
                cmds.push(FallbackRenderCommand::DrawToast(toast.clone()));
            }
        }
        if self.focus.active_view == ActiveNuiView::ServerBrowser {
            cmds.push(FallbackRenderCommand::DrawServerBrowser {
                entries: self.servers.clone(),
                selected_index: self.selected_server,
            });
        }
        cmds.push(FallbackRenderCommand::UpdateCursor {
            visible: self.focus.has_cursor,
            capture_keyboard: self.focus.captures_keyboard(),
        });
        cmds
    }

    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        seq
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn has_non_empty(opt: &Option<String>) -> bool {
    opt.as_deref().is_some_and(|s| !s.trim().is_empty())
}

fn sanitize_line(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|&c| !c.is_control() && c != '\r' && c != '\n')
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_owned()
}
