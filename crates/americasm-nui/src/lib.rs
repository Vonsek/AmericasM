//! Zero-lag WebView2 NUI transparent overlay manager, strict `https://americasm-nui.local/`
//! virtual-host CSP enforcement, `SendNuiMessage` / `RegisterNuiCallback` JSON bridge,
//! focus/input routing, and RP-locked UI access gating.

pub mod host;
pub mod platform;
pub mod security;

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use americasm_proto::ShopKind;
use thiserror::Error;

pub use host::{VirtualAssetResponse, VirtualHostMapper};
pub use platform::{
    NuiBackendMode, OverlaySurface, detect_webview2_runtime, probe_system32_dll_datafile,
};
pub use security::{
    MAX_NUI_MESSAGE_BYTES, NUI_REFERRER_POLICY, NUI_X_CONTENT_TYPE_OPTIONS, STRICT_NUI_CSP,
    STRICT_SVG_NUI_CSP, VIRTUAL_HOST_ORIGIN, VIRTUAL_HOST_PREFIX, audit_nui_asset_csp,
    contains_xss_or_unsafe_script, mime_type_for_path, validate_callback_name,
    validate_nui_json_payload, validate_nui_origin, validate_nui_url,
};

/// Maximum queued outbound NUI messages before dropping oldest stale frames.
const MAX_OUTBOUND_QUEUE: usize = 256;

/// Errors returned by NUI security, callback, or RP-lock guards.
#[derive(Debug, Error, Eq, PartialEq)]
pub enum NuiError {
    #[error(
        "forbidden NUI URL (only https://americasm-nui.local/<resource>/<path> allowed): '{0}'"
    )]
    ForbiddenUrl(String),
    #[error("untrusted NUI message origin '{0}' (expected https://americasm-nui.local)")]
    UntrustedOrigin(String),
    #[error("invalid NUI callback name '{0}'")]
    InvalidCallbackName(String),
    #[error("NUI message too large ({got} > {max} bytes)")]
    MessageTooLarge { got: usize, max: usize },
    #[error("invalid NUI JSON payload: {0}")]
    InvalidPayload(String),
    #[error("strict CSP violation in '{file}': {reason}")]
    CspViolation { file: String, reason: String },
    #[error("NUI asset not found or not a FileKind::NuiFile: '{0}'")]
    AssetNotFound(String),
    #[error("BLAKE3 integrity mismatch for '{path}' (expected {expected}, got {actual})")]
    IntegrityMismatch {
        path: String,
        expected: String,
        actual: String,
    },
    #[error("unknown NUI callback '{0}'")]
    UnknownCallback(String),
    #[error("RP-locked UI action denied: {0}")]
    RpPolicyDenied(String),
}

/// Active high-level overlay view tracked by [`NuiManager`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum ActiveNuiView {
    #[default]
    None,
    LoadingScreen,
    ServerBrowser,
    Chat,
    Scoreboard,
    CharacterCreator,
    ClothingShop,
    BarberShop,
}

/// Focus & input routing state (`SetNuiFocus(has_focus, has_cursor)`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct NuiFocusState {
    pub has_focus: bool,
    pub has_cursor: bool,
    pub visible: bool,
    pub active_view: ActiveNuiView,
}

impl NuiFocusState {
    pub const fn should_route_keyboard_to_nui(self) -> bool {
        self.visible && self.has_focus
    }

    pub const fn should_route_mouse_to_nui(self) -> bool {
        self.visible && self.has_focus && self.has_cursor
    }

    pub const fn should_pass_input_to_game(self) -> bool {
        !self.should_route_keyboard_to_nui()
    }
}

/// Server-authoritative RP UI permissions synced from `ClientTransport`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RpUiPolicyState {
    /// True once the server confirms this Ed25519 `cta:` identity has permanently locked its character.
    pub character_locked: bool,
    /// Server-verified shop zone the player is currently standing inside (if any).
    pub active_shop_zone: Option<(String, ShopKind)>,
}

/// Callback handler signature for `RegisterNuiCallback`.
pub type NuiCallbackFn = Arc<dyn Fn(&str) -> Result<String, NuiError> + Send + Sync>;

/// Manages the WebView2 NUI overlay lifecycle, focus/input routing, outbound `SendNuiMessage`
/// queue, `RegisterNuiCallback` dispatch, and RP-locked character/shop UI guards.
pub struct NuiManager {
    surface: OverlaySurface,
    focus: NuiFocusState,
    rp_policy: RpUiPolicyState,
    active_url: Option<String>,
    callbacks: HashMap<String, NuiCallbackFn>,
    outbound_messages: VecDeque<String>,
}

impl Default for NuiManager {
    fn default() -> Self {
        Self::new_headless()
    }
}

impl NuiManager {
    /// Creates a headless NUI manager (safe for unit tests and systems without WebView2).
    pub fn new_headless() -> Self {
        Self::with_surface(OverlaySurface::headless())
    }

    /// Creates a NUI manager attached to a game `HWND` (auto-falls back to headless if WebView2 absent).
    pub fn attach_to_hwnd(parent_hwnd: usize) -> Self {
        Self::with_surface(OverlaySurface::attach_to_hwnd(parent_hwnd))
    }

    fn with_surface(surface: OverlaySurface) -> Self {
        Self {
            surface,
            focus: NuiFocusState::default(),
            rp_policy: RpUiPolicyState::default(),
            active_url: None,
            callbacks: HashMap::new(),
            outbound_messages: VecDeque::with_capacity(64),
        }
    }

    pub fn backend_mode(&self) -> NuiBackendMode {
        self.surface.backend
    }

    pub fn surface(&self) -> &OverlaySurface {
        &self.surface
    }

    pub fn focus(&self) -> NuiFocusState {
        self.focus
    }

    pub fn active_url(&self) -> Option<&str> {
        self.active_url.as_deref()
    }

    pub fn rp_policy(&self) -> &RpUiPolicyState {
        &self.rp_policy
    }

    /// Updates server-authoritative RP policy (character lock & active verified shop zone).
    /// Automatically closes forbidden UI views if the player walks out of a shop or locks their character!
    pub fn set_rp_policy(&mut self, policy: RpUiPolicyState) {
        self.rp_policy = policy;
        match self.focus.active_view {
            ActiveNuiView::CharacterCreator if self.rp_policy.character_locked => {
                self.close_view();
            }
            ActiveNuiView::ClothingShop
                if !matches!(
                    self.rp_policy.active_shop_zone,
                    Some((_, ShopKind::Clothing))
                ) =>
            {
                self.close_view();
            }
            ActiveNuiView::BarberShop
                if !matches!(self.rp_policy.active_shop_zone, Some((_, ShopKind::Barber))) =>
            {
                self.close_view();
            }
            _ => {}
        }
    }

    /// Navigates the NUI overlay to a verified `https://americasm-nui.local/<resource>/<page>` URL.
    pub fn navigate(&mut self, url: &str) -> Result<(), NuiError> {
        let _ = validate_nui_url(url)?;
        self.active_url = Some(url.to_owned());
        Ok(())
    }

    /// Sets AmericasM-compatible NUI focus & cursor routing (`SetNuiFocus(has_focus, has_cursor)`).
    pub fn set_nui_focus(&mut self, has_focus: bool, has_cursor: bool) {
        self.focus.has_focus = has_focus;
        self.focus.has_cursor = has_cursor;
        if has_focus {
            self.focus.visible = true;
        }
        self.surface
            .apply_focus_state(self.focus.visible, self.focus.has_focus);
    }

    /// Opens an overlay view while strictly enforcing RP-lock rules!
    ///
    /// - `CharacterCreator` is DENIED once `rp_policy.character_locked == true`.
    /// - `ClothingShop` is DENIED unless inside a server-verified `ShopKind::Clothing` zone.
    /// - `BarberShop` is DENIED unless inside a server-verified `ShopKind::Barber` zone.
    pub fn open_view(&mut self, view: ActiveNuiView) -> Result<(), NuiError> {
        match view {
            ActiveNuiView::CharacterCreator if self.rp_policy.character_locked => {
                return Err(NuiError::RpPolicyDenied(
                    "character is permanently locked; Character Creator cannot reopen".to_owned(),
                ));
            }
            ActiveNuiView::ClothingShop
                if !matches!(
                    self.rp_policy.active_shop_zone,
                    Some((_, ShopKind::Clothing))
                ) =>
            {
                return Err(NuiError::RpPolicyDenied(
                    "must be inside a server-verified Clothing Store zone".to_owned(),
                ));
            }
            ActiveNuiView::BarberShop
                if !matches!(self.rp_policy.active_shop_zone, Some((_, ShopKind::Barber))) =>
            {
                return Err(NuiError::RpPolicyDenied(
                    "must be inside a server-verified Barber Shop zone".to_owned(),
                ));
            }
            _ => {}
        }

        self.focus.active_view = view;
        let (visible, has_focus, has_cursor) = match view {
            ActiveNuiView::None => (false, false, false),
            ActiveNuiView::LoadingScreen | ActiveNuiView::Scoreboard => (true, false, false),
            ActiveNuiView::Chat => (true, true, false),
            ActiveNuiView::ServerBrowser
            | ActiveNuiView::CharacterCreator
            | ActiveNuiView::ClothingShop
            | ActiveNuiView::BarberShop => (true, true, true),
        };
        self.focus.visible = visible;
        self.focus.has_focus = has_focus;
        self.focus.has_cursor = has_cursor;
        self.surface.apply_focus_state(visible, has_focus);
        Ok(())
    }

    /// Hides the active view and returns 100% of keyboard/mouse input to the game.
    pub fn close_view(&mut self) {
        self.focus = NuiFocusState::default();
        self.surface.apply_focus_state(false, false);
    }

    /// Enqueues an outbound JSON message (`SendNuiMessage`) delivered to the NUI page.
    pub fn send_nui_message(&mut self, json_payload: &str) -> Result<(), NuiError> {
        validate_nui_json_payload(json_payload)?;
        while self.outbound_messages.len() >= MAX_OUTBOUND_QUEUE {
            self.outbound_messages.pop_front();
        }
        self.outbound_messages.push_back(json_payload.to_owned());
        Ok(())
    }

    /// Drains queued outbound `SendNuiMessage` payloads (flushed to WebView2 `PostWebMessageAsJson` or tests).
    pub fn drain_outbound_messages(&mut self) -> Vec<String> {
        self.outbound_messages.drain(..).collect()
    }

    /// Registers a host callback invoked by NUI JavaScript (`RegisterNuiCallback`).
    pub fn register_nui_callback<F>(&mut self, name: &str, handler: F) -> Result<(), NuiError>
    where
        F: Fn(&str) -> Result<String, NuiError> + Send + Sync + 'static,
    {
        validate_callback_name(name)?;
        self.callbacks.insert(name.to_owned(), Arc::new(handler));
        Ok(())
    }

    /// Validates origin + payload + XSS rules and invokes a registered NUI callback.
    pub fn dispatch_incoming_callback(
        &self,
        origin: &str,
        callback_name: &str,
        payload_json: &str,
    ) -> Result<String, NuiError> {
        validate_nui_origin(origin)?;
        validate_callback_name(callback_name)?;
        validate_nui_json_payload(payload_json)?;
        if contains_xss_or_unsafe_script(payload_json) {
            return Err(NuiError::InvalidPayload(
                "rejected potential XSS/script injection in NUI callback payload".to_owned(),
            ));
        }

        // Reject forbidden appearance/character bypass callbacks at the bridge boundary!
        if callback_name == "character:create" && self.rp_policy.character_locked {
            return Err(NuiError::RpPolicyDenied(
                "character is already permanently locked".to_owned(),
            ));
        }
        if callback_name == "shop:applyClothing"
            && !matches!(
                self.rp_policy.active_shop_zone,
                Some((_, ShopKind::Clothing))
            )
        {
            return Err(NuiError::RpPolicyDenied(
                "clothing edits require a server-verified Clothing Store zone".to_owned(),
            ));
        }
        if callback_name == "shop:applyBarber"
            && !matches!(self.rp_policy.active_shop_zone, Some((_, ShopKind::Barber)))
        {
            return Err(NuiError::RpPolicyDenied(
                "barber edits require a server-verified Barber Shop zone".to_owned(),
            ));
        }

        let handler = self
            .callbacks
            .get(callback_name)
            .ok_or_else(|| NuiError::UnknownCallback(callback_name.to_owned()))?;
        let reply = handler(payload_json)?;
        validate_nui_json_payload(&reply)?;
        Ok(reply)
    }
}
