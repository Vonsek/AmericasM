//! F04 Customizable HUD layout engine (`<data-mp>\hud_layouts.json`).
//!
//! Provides anchor-relative HUD positioning across 720p–4K and ultrawide (21:9 / 32:9) viewports
//! with DPI parity against [`crate::overlay_ui::OverlayCanvas::resize_physical`], snap-to-grid and
//! smart alignment guides, safe-area clamping, per-widget visibility and opacity, multiple saved
//! layouts, per-server layout bindings, resource widget registration with collapse policies,
//! deterministic collision avoidance (including expanded chat), SP-isolated atomic persistence,
//! and a dirty-flag zero-allocation per-frame layout cache.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use americasm_proto::normalize_server_endpoint;
use americasm_resources::manifest::{
    HudAnchorManifest, HudCollapsePolicyManifest, HudWidgetManifest,
};

/// Built-in keybind action name for toggling the F04 HUD Layout Editor.
pub const ACTION_HUD_EDITOR: &str = "hud_editor";
/// Default keybind (`F12`, collision-free with game host `F7` first-person / `F9` / `F10`).
pub const DEFAULT_HUD_EDITOR_KEY: &str = "F12";
/// Default Win32 VK code matching [`DEFAULT_HUD_EDITOR_KEY`] (`F12`).
pub const DEFAULT_HUD_EDITOR_VK: u32 = 0x7B;

/// Persisted HUD layouts filename inside `<data-mp>\`.
pub const HUD_LAYOUTS_FILENAME: &str = "hud_layouts.json";

/// Maximum number of saved HUD layout profiles (DoS cap).
pub const MAX_HUD_PROFILES: usize = 32;

/// Maximum number of registered HUD widgets across core + resources (DoS cap).
pub const MAX_HUD_WIDGETS: usize = 128;

/// Maximum number of per-server layout bindings (DoS cap).
pub const MAX_SERVER_BINDINGS: usize = 256;

/// Maximum persisted `hud_layouts.json` size accepted from disk (512 KiB DoS cap).
pub const MAX_HUD_LAYOUTS_FILE_BYTES: u64 = 512 * 1024;

/// Minimum allowed widget opacity so a visible widget never becomes completely invisible.
pub const MIN_WIDGET_OPACITY: f32 = 0.15;

/// Maximum allowed widget opacity.
pub const MAX_WIDGET_OPACITY: f32 = 1.0;

/// Built-in core HUD widget identifiers.
/// Retired: cash/bank is shown only in the pause menu, never as an in-world HUD widget.
pub const WIDGET_CASH_BANK: &str = "core:cash_bank";
pub const WIDGET_WEAPON_AMMO: &str = "core:weapon_ammo";
pub const WIDGET_VOICE: &str = "core:voice";
pub const WIDGET_HEALTH_ARMOR: &str = "core:health_armor";
pub const WIDGET_CHAT: &str = "core:chat";
pub const WIDGET_TOASTS: &str = "core:toasts";
pub const WIDGET_HELP_TEXT: &str = "core:help_text";
pub const WIDGET_SCOREBOARD: &str = "core:scoreboard";
pub const WIDGET_NETGRAPH: &str = "core:netgraph";
pub const WIDGET_DEVHUD: &str = "core:devhud";
pub const WIDGET_RESMON: &str = "core:resmon";
pub const WIDGET_MINIMAP: &str = "core:minimap";

/// Snap threshold in logical pixels for alignment guides.
pub const ALIGNMENT_SNAP_THRESHOLD: i32 = 6;

/// Minimum gap in logical pixels maintained between colliding widgets when nudging.
const COLLISION_GAP: i32 = 8;

/// 9-point viewport anchor keeping widgets resolution- and aspect-ratio-independent.
#[derive(Copy, Clone, Debug, Default, Eq, Hash, PartialEq)]
pub enum HudAnchor {
    #[default]
    TopLeft,
    TopCenter,
    TopRight,
    MiddleLeft,
    Center,
    MiddleRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
}

impl HudAnchor {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TopLeft => "top-left",
            Self::TopCenter => "top-center",
            Self::TopRight => "top-right",
            Self::MiddleLeft => "middle-left",
            Self::Center => "center",
            Self::MiddleRight => "middle-right",
            Self::BottomLeft => "bottom-left",
            Self::BottomCenter => "bottom-center",
            Self::BottomRight => "bottom-right",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "top-left" | "topleft" | "tl" => Some(Self::TopLeft),
            "top-center" | "topcenter" | "tc" => Some(Self::TopCenter),
            "top-right" | "topright" | "tr" => Some(Self::TopRight),
            "middle-left" | "middleleft" | "ml" => Some(Self::MiddleLeft),
            "center" | "middle-center" | "mc" => Some(Self::Center),
            "middle-right" | "middleright" | "mr" => Some(Self::MiddleRight),
            "bottom-left" | "bottomleft" | "bl" => Some(Self::BottomLeft),
            "bottom-center" | "bottomcenter" | "bc" => Some(Self::BottomCenter),
            "bottom-right" | "bottomright" | "br" => Some(Self::BottomRight),
            _ => None,
        }
    }

    /// Chooses the nearest 9-point anchor for `rect` inside `safe`.
    pub fn nearest_for_rect(rect: HudRect, safe: HudRect) -> Self {
        let rx = if safe.w > 0 {
            (rect.center_x() - safe.x) as f32 / safe.w as f32
        } else {
            0.0
        };
        let ry = if safe.h > 0 {
            (rect.center_y() - safe.y) as f32 / safe.h as f32
        } else {
            0.0
        };
        let col = if rx < 0.33 {
            0
        } else if rx > 0.67 {
            2
        } else {
            1
        };
        let row = if ry < 0.33 {
            0
        } else if ry > 0.67 {
            2
        } else {
            1
        };
        match (row, col) {
            (0, 0) => Self::TopLeft,
            (0, 1) => Self::TopCenter,
            (0, 2) => Self::TopRight,
            (1, 0) => Self::MiddleLeft,
            (1, 1) => Self::Center,
            (1, 2) => Self::MiddleRight,
            (2, 0) => Self::BottomLeft,
            (2, 1) => Self::BottomCenter,
            _ => Self::BottomRight,
        }
    }
}

/// Policy controlling automatic widget collapsing under gameplay or layout pressure.
#[derive(Copy, Clone, Debug, Default, Eq, Hash, PartialEq)]
pub enum CollapsePolicy {
    /// Never automatically collapses.
    #[default]
    Never,
    /// Collapses while the pause menu is open.
    CollapseOnPause,
    /// Collapses while the Character Creator is open.
    CollapseOnCreator,
    /// Collapses when collision avoidance cannot find safe-area room.
    CollapseOnLowSpace,
    /// Collapses when the HUD context marks the player idle.
    AutoHideWhenIdle,
}

impl CollapsePolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::CollapseOnPause => "collapse-on-pause",
            Self::CollapseOnCreator => "collapse-on-creator",
            Self::CollapseOnLowSpace => "collapse-on-low-space",
            Self::AutoHideWhenIdle => "auto-hide-when-idle",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "never" | "none" => Some(Self::Never),
            "collapse-on-pause" | "pause" => Some(Self::CollapseOnPause),
            "collapse-on-creator" | "creator" => Some(Self::CollapseOnCreator),
            "collapse-on-low-space" | "low-space" => Some(Self::CollapseOnLowSpace),
            "auto-hide-when-idle" | "idle" => Some(Self::AutoHideWhenIdle),
            _ => None,
        }
    }
}

/// Display aspect-ratio bucket used for ultrawide-aware safe-area layout.
#[derive(Copy, Clone, Debug, Eq, Hash, PartialEq)]
pub enum AspectClass {
    /// Narrower than 16:10 (e.g., 4:3, 5:4).
    Narrow,
    /// Standard desktop widescreen (16:10 – 16:9, e.g., 720p / 1080p / 1440p / 4K).
    Standard16x9,
    /// Ultrawide 21:9 (e.g., 2560×1080, 3440×1440).
    Ultrawide21x9,
    /// Super-ultrawide 32:9 (e.g., 3840×1080, 5120×1440).
    SuperUltrawide32x9,
}

/// Safe-area configuration preventing HUD clipping on TVs, curved ultrawides, and high-DPI displays.
#[derive(Copy, Clone, Debug, Eq, Hash, PartialEq)]
pub struct SafeAreaConfig {
    /// Horizontal margin in logical pixels (default 20).
    pub margin_x: i32,
    /// Vertical margin in logical pixels (default 20).
    pub margin_y: i32,
    /// Additional symmetric overscan inset as a percentage of viewport width/height (`0..=10`).
    pub overscan_pct: u8,
    /// When `true` on 21:9 or 32:9 monitors, constrains HUD bounds to the central 16:9 band.
    pub ultrawide_center_band: bool,
}

impl Default for SafeAreaConfig {
    fn default() -> Self {
        Self {
            margin_x: 20,
            margin_y: 20,
            overscan_pct: 0,
            ultrawide_center_band: false,
        }
    }
}

/// Physical & logical viewport metrics matching [`crate::overlay_ui::OverlayCanvas::resize_physical`].
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct ViewportMetrics {
    pub phys_width: u32,
    pub phys_height: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub dpi_scale: f32,
    pub aspect_class: AspectClass,
}

impl Eq for ViewportMetrics {}

impl ViewportMetrics {
    /// Computes logical resolution, DPI scale, and aspect class from physical swapchain dimensions.
    pub fn from_physical(phys_w: u32, phys_h: u32) -> Self {
        let pw = phys_w.max(320);
        let ph = phys_h.max(240);
        let dpi_scale = if ph > 1080 {
            (ph as f32 / 1080.0).clamp(1.0, 2.5)
        } else {
            1.0
        };
        let logical_width = ((pw as f32 / dpi_scale).round() as u32).max(320);
        let logical_height = ((ph as f32 / dpi_scale).round() as u32).max(240);
        let aspect = pw as f32 / ph as f32;
        let aspect_class = if aspect >= 3.1 {
            AspectClass::SuperUltrawide32x9
        } else if aspect >= 2.15 {
            AspectClass::Ultrawide21x9
        } else if aspect < 1.5 {
            AspectClass::Narrow
        } else {
            AspectClass::Standard16x9
        };
        Self {
            phys_width: pw,
            phys_height: ph,
            logical_width,
            logical_height,
            dpi_scale,
            aspect_class,
        }
    }

    /// Computes the logical safe-area rectangle for `cfg`.
    pub fn safe_area_rect(&self, cfg: SafeAreaConfig) -> HudRect {
        let lw = self.logical_width as i32;
        let lh = self.logical_height as i32;
        let overscan = i32::from(cfg.overscan_pct.min(10));
        let ox = (lw * overscan) / 100;
        let oy = (lh * overscan) / 100;
        let mx = cfg.margin_x.clamp(0, lw / 4) + ox;
        let my = cfg.margin_y.clamp(0, lh / 4) + oy;

        let mut x0 = mx;
        let mut x1 = (lw - mx).max(x0 + 120);
        let y0 = my;
        let y1 = (lh - my).max(y0 + 120);

        if cfg.ultrawide_center_band
            && matches!(
                self.aspect_class,
                AspectClass::Ultrawide21x9 | AspectClass::SuperUltrawide32x9
            )
        {
            let band_w = ((lh as f32) * (16.0 / 9.0)).round() as i32;
            let usable_w = (band_w - mx * 2).max(320).min(x1 - x0);
            let center_x = lw / 2;
            x0 = (center_x - usable_w / 2).max(mx);
            x1 = (x0 + usable_w).min(lw - mx);
        }

        HudRect::new(x0, y0, (x1 - x0).max(1), (y1 - y0).max(1))
    }
}

/// Logical-pixel axis-aligned rectangle.
#[derive(Copy, Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct HudRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl HudRect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    #[inline]
    pub const fn right(self) -> i32 {
        self.x + self.w
    }

    #[inline]
    pub const fn bottom(self) -> i32 {
        self.y + self.h
    }

    #[inline]
    pub const fn center_x(self) -> i32 {
        self.x + self.w / 2
    }

    #[inline]
    pub const fn center_y(self) -> i32 {
        self.y + self.h / 2
    }

    #[inline]
    pub const fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }

    #[inline]
    pub const fn intersects(self, other: Self) -> bool {
        self.w > 0
            && self.h > 0
            && other.w > 0
            && other.h > 0
            && self.x < other.right()
            && self.right() > other.x
            && self.y < other.bottom()
            && self.bottom() > other.y
    }

    /// Clamps size and position so the rectangle stays strictly inside `bounds`.
    pub fn clamp_inside(self, bounds: Self) -> Self {
        let w = self.w.max(1).min(bounds.w.max(1));
        let h = self.h.max(1).min(bounds.h.max(1));
        let max_x = (bounds.right() - w).max(bounds.x);
        let max_y = (bounds.bottom() - h).max(bounds.y);
        Self {
            x: self.x.clamp(bounds.x, max_x),
            y: self.y.clamp(bounds.y, max_y),
            w,
            h,
        }
    }
}

/// Specification registered by core HUD or a client Lua/JS resource.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HudWidgetSpec {
    pub id: String,
    pub resource: String,
    pub label: String,
    pub anchor: HudAnchor,
    /// Offset in logical pixels relative to `anchor` inside the safe-area rectangle.
    /// Positive moves inward from Right/Bottom anchors and right/down from Left/Top/Center anchors.
    pub default_offset_x: i32,
    pub default_offset_y: i32,
    pub default_w: i32,
    pub default_h: i32,
    pub min_w: i32,
    pub min_h: i32,
    pub max_w: i32,
    pub max_h: i32,
    pub resizable: bool,
    pub allow_hide: bool,
    pub collapse_policy: CollapsePolicy,
    /// Higher-priority widgets keep their position when collision avoidance separates overlaps.
    pub priority: u8,
    pub avoid_collisions: bool,
}

impl HudWidgetSpec {
    /// Default placement matching this specification.
    pub fn default_placement(&self) -> HudWidgetPlacement {
        HudWidgetPlacement {
            anchor: self.anchor,
            offset_x: self.default_offset_x,
            offset_y: self.default_offset_y,
            width: self.default_w,
            height: self.default_h,
            visible: true,
            opacity: 1.0,
            locked: false,
        }
    }
}

/// User-customizable placement for a single HUD widget inside a [`HudProfile`].
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct HudWidgetPlacement {
    pub anchor: HudAnchor,
    pub offset_x: i32,
    pub offset_y: i32,
    pub width: i32,
    pub height: i32,
    pub visible: bool,
    pub opacity: f32,
    pub locked: bool,
}

/// Named saved HUD layout profile.
#[derive(Clone, Debug, PartialEq)]
pub struct HudProfile {
    pub name: String,
    pub safe_area: SafeAreaConfig,
    pub grid_size: i32,
    pub snap_to_grid: bool,
    pub snap_to_guides: bool,
    pub placements: BTreeMap<String, HudWidgetPlacement>,
}

impl HudProfile {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            safe_area: SafeAreaConfig::default(),
            grid_size: 8,
            snap_to_grid: true,
            snap_to_guides: true,
            placements: BTreeMap::new(),
        }
    }
}

/// Dynamic runtime flags affecting widget collapsing and collision priorities.
#[derive(Copy, Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct HudContext {
    pub game_paused: bool,
    pub creator_open: bool,
    pub chat_open: bool,
    pub scoreboard_open: bool,
    pub editor_open: bool,
    pub preview_mode: bool,
    pub idle: bool,
}

/// Resolved widget geometry for a single frame (zero heap fields -> zero per-frame allocations).
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct ResolvedWidget {
    pub spec_idx: usize,
    pub rect: HudRect,
    pub opacity: f32,
    pub visible: bool,
    pub collapsed: bool,
    pub collided: bool,
    pub locked: bool,
}

/// Alignment guide orientation.
#[derive(Copy, Clone, Debug, Eq, Hash, PartialEq)]
pub enum GuideAxis {
    Vertical,
    Horizontal,
}

/// Visual alignment guide line emitted while dragging or resizing a widget.
#[derive(Copy, Clone, Debug, Eq, Hash, PartialEq)]
pub struct AlignmentGuide {
    pub axis: GuideAxis,
    /// X coordinate for `Vertical`, Y coordinate for `Horizontal`.
    pub pos: i32,
    pub start: i32,
    pub end: i32,
    pub is_center: bool,
}

/// Resize handle edge or corner.
#[derive(Copy, Clone, Debug, Eq, Hash, PartialEq)]
pub enum ResizeEdge {
    North,
    South,
    East,
    West,
    NorthWest,
    NorthEast,
    SouthWest,
    SouthEast,
}

/// Central HUD layout registry, profile manager, collision solver, and persistence store.
#[derive(Clone, Debug)]
pub struct HudLayoutManager {
    specs: Vec<HudWidgetSpec>,
    spec_index: HashMap<String, usize>,
    profiles: BTreeMap<String, HudProfile>,
    active_profile: String,
    server_bindings: BTreeMap<String, String>,
    active_server: Option<String>,
    storage_path: Option<PathBuf>,
    revision: u64,
}

impl Default for HudLayoutManager {
    fn default() -> Self {
        Self::new()
    }
}

impl HudLayoutManager {
    /// Creates a new layout manager pre-populated with all core AmericasM HUD widgets and
    /// built-in `Default` and `Compact` profiles.
    pub fn new() -> Self {
        let mut mgr = Self {
            specs: Vec::with_capacity(16),
            spec_index: HashMap::with_capacity(16),
            profiles: BTreeMap::new(),
            active_profile: "Default".to_owned(),
            server_bindings: BTreeMap::new(),
            active_server: None,
            storage_path: None,
            revision: 1,
        };
        mgr.profiles
            .insert("Default".to_owned(), HudProfile::new("Default"));
        mgr.register_core_widgets();
        mgr.install_compact_preset();
        mgr.revision = 1;
        mgr
    }

    fn register_core_widgets(&mut self) {
        let core = [
            HudWidgetSpec {
                id: WIDGET_CHAT.to_owned(),
                resource: "core".to_owned(),
                label: "Chat Box".to_owned(),
                anchor: HudAnchor::TopLeft,
                default_offset_x: 0,
                default_offset_y: 0,
                default_w: 440,
                default_h: 184,
                min_w: 240,
                min_h: 88,
                max_w: 760,
                max_h: 480,
                resizable: true,
                allow_hide: true,
                collapse_policy: CollapsePolicy::CollapseOnCreator,
                priority: 95,
                avoid_collisions: true,
            },
            HudWidgetSpec {
                id: WIDGET_HELP_TEXT.to_owned(),
                resource: "core".to_owned(),
                label: "Help Prompt".to_owned(),
                anchor: HudAnchor::TopCenter,
                default_offset_x: 0,
                default_offset_y: 0,
                default_w: 360,
                default_h: 40,
                min_w: 200,
                min_h: 30,
                max_w: 640,
                max_h: 96,
                resizable: true,
                allow_hide: true,
                collapse_policy: CollapsePolicy::CollapseOnPause,
                priority: 70,
                avoid_collisions: true,
            },
            HudWidgetSpec {
                id: WIDGET_WEAPON_AMMO.to_owned(),
                resource: "core".to_owned(),
                label: "Weapon & Ammo".to_owned(),
                anchor: HudAnchor::TopRight,
                default_offset_x: 0,
                default_offset_y: 70,
                default_w: 210,
                default_h: 48,
                min_w: 160,
                min_h: 40,
                max_w: 360,
                max_h: 88,
                resizable: true,
                allow_hide: true,
                collapse_policy: CollapsePolicy::CollapseOnPause,
                priority: 78,
                avoid_collisions: true,
            },
            HudWidgetSpec {
                id: WIDGET_VOICE.to_owned(),
                resource: "core".to_owned(),
                label: "Proximity Voice".to_owned(),
                anchor: HudAnchor::BottomRight,
                default_offset_x: 0,
                default_offset_y: 0,
                default_w: 230,
                default_h: 28,
                min_w: 160,
                min_h: 24,
                max_w: 360,
                max_h: 56,
                resizable: true,
                allow_hide: true,
                collapse_policy: CollapsePolicy::CollapseOnPause,
                priority: 85,
                avoid_collisions: true,
            },
            HudWidgetSpec {
                id: WIDGET_HEALTH_ARMOR.to_owned(),
                resource: "core".to_owned(),
                label: "Health & Armor".to_owned(),
                anchor: HudAnchor::BottomRight,
                default_offset_x: 0,
                default_offset_y: 36,
                default_w: 230,
                default_h: 30,
                min_w: 160,
                min_h: 22,
                max_w: 380,
                max_h: 60,
                resizable: true,
                allow_hide: true,
                collapse_policy: CollapsePolicy::CollapseOnPause,
                priority: 88,
                avoid_collisions: true,
            },
            HudWidgetSpec {
                id: WIDGET_TOASTS.to_owned(),
                resource: "core".to_owned(),
                label: "Notifications".to_owned(),
                anchor: HudAnchor::BottomLeft,
                default_offset_x: 0,
                default_offset_y: 0,
                default_w: 340,
                default_h: 112,
                min_w: 220,
                min_h: 48,
                max_w: 520,
                max_h: 320,
                resizable: true,
                allow_hide: true,
                collapse_policy: CollapsePolicy::CollapseOnPause,
                priority: 60,
                avoid_collisions: true,
            },
            HudWidgetSpec {
                id: WIDGET_SCOREBOARD.to_owned(),
                resource: "core".to_owned(),
                label: "Scoreboard".to_owned(),
                anchor: HudAnchor::Center,
                default_offset_x: 0,
                default_offset_y: 0,
                default_w: 520,
                default_h: 320,
                min_w: 360,
                min_h: 180,
                max_w: 820,
                max_h: 680,
                resizable: true,
                allow_hide: true,
                collapse_policy: CollapsePolicy::Never,
                priority: 90,
                avoid_collisions: false,
            },
            HudWidgetSpec {
                id: WIDGET_NETGRAPH.to_owned(),
                resource: "core".to_owned(),
                label: "Netgraph Telemetry".to_owned(),
                anchor: HudAnchor::TopCenter,
                default_offset_x: 0,
                default_offset_y: 48,
                default_w: 420,
                default_h: 30,
                min_w: 260,
                min_h: 24,
                max_w: 680,
                max_h: 64,
                resizable: true,
                allow_hide: true,
                collapse_policy: CollapsePolicy::CollapseOnLowSpace,
                priority: 45,
                avoid_collisions: true,
            },
            HudWidgetSpec {
                id: WIDGET_DEVHUD.to_owned(),
                resource: "core".to_owned(),
                label: "Developer HUD".to_owned(),
                anchor: HudAnchor::TopRight,
                default_offset_x: 0,
                default_offset_y: 72,
                default_w: 300,
                default_h: 30,
                min_w: 200,
                min_h: 24,
                max_w: 520,
                max_h: 64,
                resizable: true,
                allow_hide: true,
                collapse_policy: CollapsePolicy::CollapseOnLowSpace,
                priority: 40,
                avoid_collisions: true,
            },
            HudWidgetSpec {
                id: WIDGET_RESMON.to_owned(),
                resource: "core".to_owned(),
                label: "Resource Monitor".to_owned(),
                anchor: HudAnchor::TopRight,
                default_offset_x: 0,
                default_offset_y: 110,
                default_w: 300,
                default_h: 72,
                min_w: 220,
                min_h: 48,
                max_w: 520,
                max_h: 240,
                resizable: true,
                allow_hide: true,
                collapse_policy: CollapsePolicy::CollapseOnLowSpace,
                priority: 35,
                avoid_collisions: true,
            },
            HudWidgetSpec {
                id: WIDGET_MINIMAP.to_owned(),
                resource: "core".to_owned(),
                label: "Minimap Frame".to_owned(),
                anchor: HudAnchor::BottomLeft,
                default_offset_x: 0,
                default_offset_y: 124,
                default_w: 240,
                default_h: 150,
                min_w: 160,
                min_h: 110,
                max_w: 380,
                max_h: 280,
                resizable: true,
                allow_hide: true,
                collapse_policy: CollapsePolicy::CollapseOnCreator,
                priority: 75,
                avoid_collisions: true,
            },
        ];
        for spec in core {
            let _ = self.register_widget(spec);
        }
    }

    fn install_compact_preset(&mut self) {
        let mut compact = HudProfile::new("Compact");
        compact.safe_area = SafeAreaConfig {
            margin_x: 16,
            margin_y: 16,
            overscan_pct: 0,
            ultrawide_center_band: true,
        };
        if let Some(chat) = self.spec(WIDGET_CHAT) {
            let mut p = chat.default_placement();
            p.width = 360;
            p.height = 148;
            p.opacity = 0.88;
            compact.placements.insert(WIDGET_CHAT.to_owned(), p);
        }
        if let Some(voice) = self.spec(WIDGET_VOICE) {
            let mut p = voice.default_placement();
            p.width = 190;
            p.opacity = 0.85;
            compact.placements.insert(WIDGET_VOICE.to_owned(), p);
        }
        if let Some(hp) = self.spec(WIDGET_HEALTH_ARMOR) {
            let mut p = hp.default_placement();
            p.width = 190;
            p.opacity = 0.90;
            compact.placements.insert(WIDGET_HEALTH_ARMOR.to_owned(), p);
        }
        self.profiles.insert("Compact".to_owned(), compact);
    }

    /// Monotonic revision incremented on every layout mutation (drives dirty-flag avoidance).
    #[inline]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    fn bump_revision(&mut self) {
        self.revision = self.revision.wrapping_add(1).max(1);
    }

    /// Loads persisted HUD layouts from `<data-mp>\hud_layouts.json`, falling back to defaults.
    pub fn load_or_default(data_mp_dir: &Path) -> Self {
        let mut mgr = Self::new();
        mgr.configure_storage_dir(data_mp_dir);
        mgr
    }

    /// Configures `<data-mp>\hud_layouts.json` storage and merges any existing file (capped at
    /// [`MAX_HUD_LAYOUTS_FILE_BYTES`] to prevent memory exhaustion on corrupted/tampered files).
    pub fn configure_storage_dir(&mut self, data_mp_dir: &Path) {
        let path = data_mp_dir.join(HUD_LAYOUTS_FILENAME);
        self.storage_path = Some(path.clone());
        let Ok(meta) = fs::metadata(&path) else {
            return;
        };
        if meta.len() > MAX_HUD_LAYOUTS_FILE_BYTES {
            return;
        }
        if let Ok(raw) = fs::read_to_string(&path) {
            let _ = self.from_json_merge(&raw);
        }
    }

    pub fn storage_path(&self) -> Option<&Path> {
        self.storage_path.as_deref()
    }

    /// Registers or updates a movable HUD widget specification from core or a Lua/JS resource.
    pub fn register_widget(&mut self, mut spec: HudWidgetSpec) -> Result<(), String> {
        spec.id = normalize_widget_id(&spec.id)?;
        spec.resource = sanitize_ident(&spec.resource, 48);
        if spec.resource.is_empty() {
            spec.resource = "resource".to_owned();
        }
        if spec.resource != "core" {
            // Reserve priorities 201..=255 for core chat and modal menu surfaces.
            spec.priority = spec.priority.min(200);
        }
        spec.label = sanitize_label(&spec.label, 64);
        if spec.label.is_empty() {
            spec.label = spec.id.clone();
        }
        spec.min_w = spec.min_w.clamp(48, 1280);
        spec.min_h = spec.min_h.clamp(20, 720);
        spec.max_w = spec.max_w.max(spec.min_w).min(1920);
        spec.max_h = spec.max_h.max(spec.min_h).min(1080);
        spec.default_w = spec.default_w.clamp(spec.min_w, spec.max_w);
        spec.default_h = spec.default_h.clamp(spec.min_h, spec.max_h);

        if let Some(&idx) = self.spec_index.get(&spec.id) {
            self.specs[idx] = spec;
            self.bump_revision();
            return Ok(());
        }
        if self.specs.len() >= MAX_HUD_WIDGETS {
            return Err(format!(
                "HUD widget registry full (max {MAX_HUD_WIDGETS} widgets)"
            ));
        }
        let idx = self.specs.len();
        self.spec_index.insert(spec.id.clone(), idx);
        self.specs.push(spec);
        self.bump_revision();
        Ok(())
    }

    /// Registers all `[hud].widgets` declarations from a parsed resource manifest.
    pub fn register_manifest_widgets(
        &mut self,
        resource: &str,
        widgets: &[HudWidgetManifest],
    ) -> Result<usize, String> {
        let mut count = 0usize;
        for w in widgets {
            let anchor = match w.anchor {
                HudAnchorManifest::TopLeft => HudAnchor::TopLeft,
                HudAnchorManifest::TopCenter => HudAnchor::TopCenter,
                HudAnchorManifest::TopRight => HudAnchor::TopRight,
                HudAnchorManifest::MiddleLeft => HudAnchor::MiddleLeft,
                HudAnchorManifest::Center => HudAnchor::Center,
                HudAnchorManifest::MiddleRight => HudAnchor::MiddleRight,
                HudAnchorManifest::BottomLeft => HudAnchor::BottomLeft,
                HudAnchorManifest::BottomCenter => HudAnchor::BottomCenter,
                HudAnchorManifest::BottomRight => HudAnchor::BottomRight,
            };
            let collapse_policy = match w.collapse_policy {
                HudCollapsePolicyManifest::Never => CollapsePolicy::Never,
                HudCollapsePolicyManifest::CollapseOnPause => CollapsePolicy::CollapseOnPause,
                HudCollapsePolicyManifest::CollapseOnCreator => CollapsePolicy::CollapseOnCreator,
                HudCollapsePolicyManifest::CollapseOnLowSpace => {
                    CollapsePolicy::CollapseOnLowSpace
                }
                HudCollapsePolicyManifest::AutoHideWhenIdle => CollapsePolicy::AutoHideWhenIdle,
            };
            let qualified_id = if w.id.contains(':') {
                w.id.clone()
            } else {
                format!("{resource}:{}", w.id)
            };
            let spec = HudWidgetSpec {
                id: qualified_id,
                resource: resource.to_owned(),
                label: w.label.clone(),
                anchor,
                default_offset_x: 0,
                default_offset_y: 0,
                default_w: w.default_width as i32,
                default_h: w.default_height as i32,
                min_w: w.min_width as i32,
                min_h: w.min_height as i32,
                max_w: (w.default_width.max(w.min_width) as i32 * 3).clamp(240, 1280),
                max_h: (w.default_height.max(w.min_height) as i32 * 3).clamp(120, 720),
                resizable: true,
                allow_hide: w.allow_hide,
                collapse_policy,
                priority: w.priority.min(200),
                avoid_collisions: true,
            };
            self.register_widget(spec)?;
            count += 1;
        }
        Ok(count)
    }

    /// Removes active widget specs owned by `resource` (e.g., on resource stop) while preserving
    /// saved user placements in profiles so hot-reloading the resource restores player positions.
    pub fn unregister_resource_widgets(&mut self, resource: &str) -> usize {
        let target = sanitize_ident(resource, 48);
        if target.is_empty() || target == "core" {
            return 0;
        }
        let before = self.specs.len();
        self.specs.retain(|s| s.resource != target);
        let removed = before - self.specs.len();
        if removed > 0 {
            self.spec_index.clear();
            for (idx, s) in self.specs.iter().enumerate() {
                self.spec_index.insert(s.id.clone(), idx);
            }
            self.bump_revision();
        }
        removed
    }

    /// Removes a single non-core dynamic widget spec by id while preserving saved placements.
    pub fn unregister_widget(&mut self, id: &str) -> bool {
        let Ok(key) = normalize_widget_id(id) else {
            return false;
        };
        let Some(&idx) = self.spec_index.get(&key) else {
            return false;
        };
        if self.specs.get(idx).is_some_and(|s| s.resource == "core") {
            return false;
        }
        self.specs.remove(idx);
        self.spec_index.clear();
        for (i, s) in self.specs.iter().enumerate() {
            self.spec_index.insert(s.id.clone(), i);
        }
        self.bump_revision();
        true
    }

    pub fn spec(&self, id: &str) -> Option<&HudWidgetSpec> {
        let idx = *self.spec_index.get(&id.trim().to_ascii_lowercase())?;
        self.specs.get(idx)
    }

    #[inline]
    pub fn spec_by_index(&self, idx: usize) -> &HudWidgetSpec {
        &self.specs[idx]
    }

    #[inline]
    pub fn specs(&self) -> &[HudWidgetSpec] {
        &self.specs
    }

    pub fn active_profile_name(&self) -> &str {
        &self.active_profile
    }

    pub fn active_server(&self) -> Option<&str> {
        self.active_server.as_deref()
    }

    /// Returns the profile currently in effect (per-server binding if connected to a bound server,
    /// otherwise the global active profile).
    pub fn effective_profile_name(&self) -> &str {
        if let Some(ref srv) = self.active_server
            && let Some(bound) = self.server_bindings.get(srv)
            && self.profiles.contains_key(bound)
        {
            return bound.as_str();
        }
        if self.profiles.contains_key(&self.active_profile) {
            self.active_profile.as_str()
        } else {
            "Default"
        }
    }

    pub fn effective_profile(&self) -> &HudProfile {
        let name = self.effective_profile_name();
        self.profiles
            .get(name)
            .or_else(|| self.profiles.get("Default"))
            .expect("Default HUD profile always exists")
    }

    fn effective_profile_mut(&mut self) -> &mut HudProfile {
        let name = self.effective_profile_name().to_owned();
        self.profiles
            .entry(name)
            .or_insert_with(|| HudProfile::new("Default"))
    }

    pub fn list_profiles(&self) -> Vec<String> {
        self.profiles.keys().cloned().collect()
    }

    pub fn create_profile(&mut self, name: &str, clone_from: Option<&str>) -> Result<(), String> {
        let clean = sanitize_profile_name(name)?;
        if self.profiles.contains_key(&clean) {
            return Err(format!("HUD profile '{clean}' already exists"));
        }
        if self.profiles.len() >= MAX_HUD_PROFILES {
            return Err(format!(
                "maximum HUD profiles ({MAX_HUD_PROFILES}) reached"
            ));
        }
        let mut profile = if let Some(src) = clone_from {
            self.profiles
                .get(src.trim())
                .cloned()
                .ok_or_else(|| format!("source HUD profile '{src}' not found"))?
        } else {
            HudProfile::new(&clean)
        };
        profile.name = clean.clone();
        self.profiles.insert(clean, profile);
        self.bump_revision();
        Ok(())
    }

    pub fn delete_profile(&mut self, name: &str) -> Result<(), String> {
        let clean = name.trim();
        if clean.eq_ignore_ascii_case("Default") {
            return Err("cannot delete built-in 'Default' profile".to_owned());
        }
        if self.profiles.remove(clean).is_none() {
            return Err(format!("HUD profile '{clean}' not found"));
        }
        if self.active_profile == clean {
            self.active_profile = "Default".to_owned();
        }
        self.server_bindings.retain(|_, v| v != clean);
        self.bump_revision();
        Ok(())
    }

    pub fn rename_profile(&mut self, old: &str, new_name: &str) -> Result<(), String> {
        let old_clean = old.trim();
        if old_clean.eq_ignore_ascii_case("Default") {
            return Err("cannot rename built-in 'Default' profile".to_owned());
        }
        let clean_new = sanitize_profile_name(new_name)?;
        if self.profiles.contains_key(&clean_new) {
            return Err(format!("HUD profile '{clean_new}' already exists"));
        }
        let mut profile = self
            .profiles
            .remove(old_clean)
            .ok_or_else(|| format!("HUD profile '{old_clean}' not found"))?;
        profile.name = clean_new.clone();
        self.profiles.insert(clean_new.clone(), profile);
        if self.active_profile == old_clean {
            self.active_profile = clean_new.clone();
        }
        for bound in self.server_bindings.values_mut() {
            if bound == old_clean {
                *bound = clean_new.clone();
            }
        }
        self.bump_revision();
        Ok(())
    }

    pub fn select_profile(&mut self, name: &str) -> Result<(), String> {
        let clean = name.trim();
        if !self.profiles.contains_key(clean) {
            return Err(format!("HUD profile '{clean}' not found"));
        }
        self.active_profile = clean.to_owned();
        self.bump_revision();
        Ok(())
    }

    /// Associates a server endpoint/ID with a saved HUD profile.
    pub fn bind_server_profile(
        &mut self,
        server_key: &str,
        profile_name: &str,
    ) -> Result<(), String> {
        let norm_srv = normalize_server_key(server_key)?;
        let clean_profile = profile_name.trim();
        if !self.profiles.contains_key(clean_profile) {
            return Err(format!("HUD profile '{clean_profile}' not found"));
        }
        if !self.server_bindings.contains_key(&norm_srv)
            && self.server_bindings.len() >= MAX_SERVER_BINDINGS
        {
            return Err(format!(
                "maximum per-server HUD bindings ({MAX_SERVER_BINDINGS}) reached"
            ));
        }
        self.server_bindings
            .insert(norm_srv, clean_profile.to_owned());
        self.bump_revision();
        Ok(())
    }

    pub fn unbind_server_profile(&mut self, server_key: &str) -> bool {
        let Ok(norm_srv) = normalize_server_key(server_key) else {
            return false;
        };
        let removed = self.server_bindings.remove(&norm_srv).is_some();
        if removed {
            self.bump_revision();
        }
        removed
    }

    pub fn server_binding_for(&self, server_key: &str) -> Option<&str> {
        let norm_srv = normalize_server_key(server_key).ok()?;
        self.server_bindings.get(&norm_srv).map(String::as_str)
    }

    /// Updates the currently connected server; automatically activates its bound layout if present.
    pub fn set_active_server(&mut self, server_key: Option<&str>) {
        let next = server_key.and_then(|s| normalize_server_key(s).ok());
        if self.active_server != next {
            self.active_server = next;
            self.bump_revision();
        }
    }

    /// Updates safe-area boundaries on the effective profile.
    pub fn set_safe_area(&mut self, cfg: SafeAreaConfig) {
        let profile = self.effective_profile_mut();
        profile.safe_area = SafeAreaConfig {
            margin_x: cfg.margin_x.clamp(0, 240),
            margin_y: cfg.margin_y.clamp(0, 160),
            overscan_pct: cfg.overscan_pct.min(10),
            ultrawide_center_band: cfg.ultrawide_center_band,
        };
        self.bump_revision();
    }

    /// Updates grid spacing and snapping toggles on the effective profile.
    pub fn set_grid_options(&mut self, grid_size: i32, snap_to_grid: bool, snap_to_guides: bool) {
        let profile = self.effective_profile_mut();
        profile.grid_size = grid_size.clamp(4, 64);
        profile.snap_to_grid = snap_to_grid;
        profile.snap_to_guides = snap_to_guides;
        self.bump_revision();
    }

    /// Returns the effective placement for `spec` in the active profile.
    pub fn placement_for(&self, spec: &HudWidgetSpec) -> HudWidgetPlacement {
        self.effective_profile()
            .placements
            .get(&spec.id)
            .copied()
            .unwrap_or_else(|| spec.default_placement())
    }

    /// Snaps `proposed` to grid and smart alignment guides (viewport center, safe-area edges, and
    /// sibling widget edges) unless `bypass_snap` is `true`, then clamps strictly inside safe area.
    pub fn snap_and_clamp_rect(
        &self,
        widget_id: &str,
        proposed: HudRect,
        viewport: ViewportMetrics,
        bypass_snap: bool,
        guides_out: &mut Vec<AlignmentGuide>,
    ) -> HudRect {
        guides_out.clear();
        let profile = self.effective_profile();
        let safe = viewport.safe_area_rect(profile.safe_area);
        let mut rect = proposed.clamp_inside(safe);

        if bypass_snap {
            return rect;
        }

        let mut snapped_x = false;
        let mut snapped_y = false;

        if profile.snap_to_guides {
            let vp_cx = viewport.logical_width as i32 / 2;
            let vp_cy = viewport.logical_height as i32 / 2;

            // 1. Viewport center X / Y alignment.
            if (rect.center_x() - vp_cx).abs() <= ALIGNMENT_SNAP_THRESHOLD {
                rect.x = vp_cx - rect.w / 2;
                snapped_x = true;
                guides_out.push(AlignmentGuide {
                    axis: GuideAxis::Vertical,
                    pos: vp_cx,
                    start: safe.y,
                    end: safe.bottom(),
                    is_center: true,
                });
            }
            if (rect.center_y() - vp_cy).abs() <= ALIGNMENT_SNAP_THRESHOLD {
                rect.y = vp_cy - rect.h / 2;
                snapped_y = true;
                guides_out.push(AlignmentGuide {
                    axis: GuideAxis::Horizontal,
                    pos: vp_cy,
                    start: safe.x,
                    end: safe.right(),
                    is_center: true,
                });
            }

            // 2. Safe-area edge alignment.
            if !snapped_x {
                if (rect.x - safe.x).abs() <= ALIGNMENT_SNAP_THRESHOLD {
                    rect.x = safe.x;
                    snapped_x = true;
                    guides_out.push(AlignmentGuide {
                        axis: GuideAxis::Vertical,
                        pos: safe.x,
                        start: safe.y,
                        end: safe.bottom(),
                        is_center: false,
                    });
                } else if (rect.right() - safe.right()).abs() <= ALIGNMENT_SNAP_THRESHOLD {
                    rect.x = safe.right() - rect.w;
                    snapped_x = true;
                    guides_out.push(AlignmentGuide {
                        axis: GuideAxis::Vertical,
                        pos: safe.right(),
                        start: safe.y,
                        end: safe.bottom(),
                        is_center: false,
                    });
                }
            }
            if !snapped_y {
                if (rect.y - safe.y).abs() <= ALIGNMENT_SNAP_THRESHOLD {
                    rect.y = safe.y;
                    snapped_y = true;
                    guides_out.push(AlignmentGuide {
                        axis: GuideAxis::Horizontal,
                        pos: safe.y,
                        start: safe.x,
                        end: safe.right(),
                        is_center: false,
                    });
                } else if (rect.bottom() - safe.bottom()).abs() <= ALIGNMENT_SNAP_THRESHOLD {
                    rect.y = safe.bottom() - rect.h;
                    snapped_y = true;
                    guides_out.push(AlignmentGuide {
                        axis: GuideAxis::Horizontal,
                        pos: safe.bottom(),
                        start: safe.x,
                        end: safe.right(),
                        is_center: false,
                    });
                }
            }

            // 3. Sibling widget edge/center alignment.
            let target_id = widget_id.trim().to_ascii_lowercase();
            for spec in &self.specs {
                if spec.id == target_id {
                    continue;
                }
                let sib_placement = self.placement_for(spec);
                if !sib_placement.visible {
                    continue;
                }
                let sib = placement_to_rect(&sib_placement, safe);
                if !snapped_x {
                    let candidates = [
                        (sib.x, sib.x),
                        (sib.right() - rect.w, sib.right()),
                        (sib.right() + COLLISION_GAP, sib.right()),
                        (sib.x - rect.w - COLLISION_GAP, sib.x),
                        (sib.center_x() - rect.w / 2, sib.center_x()),
                    ];
                    for (new_x, guide_x) in candidates {
                        if (rect.x - new_x).abs() <= ALIGNMENT_SNAP_THRESHOLD {
                            rect.x = new_x;
                            snapped_x = true;
                            guides_out.push(AlignmentGuide {
                                axis: GuideAxis::Vertical,
                                pos: guide_x,
                                start: rect.y.min(sib.y),
                                end: rect.bottom().max(sib.bottom()),
                                is_center: false,
                            });
                            break;
                        }
                    }
                }
                if !snapped_y {
                    let candidates = [
                        (sib.y, sib.y),
                        (sib.bottom() - rect.h, sib.bottom()),
                        (sib.bottom() + COLLISION_GAP, sib.bottom()),
                        (sib.y - rect.h - COLLISION_GAP, sib.y),
                        (sib.center_y() - rect.h / 2, sib.center_y()),
                    ];
                    for (new_y, guide_y) in candidates {
                        if (rect.y - new_y).abs() <= ALIGNMENT_SNAP_THRESHOLD {
                            rect.y = new_y;
                            snapped_y = true;
                            guides_out.push(AlignmentGuide {
                                axis: GuideAxis::Horizontal,
                                pos: guide_y,
                                start: rect.x.min(sib.x),
                                end: rect.right().max(sib.right()),
                                is_center: false,
                            });
                            break;
                        }
                    }
                }
                if snapped_x && snapped_y {
                    break;
                }
            }
        }

        if profile.snap_to_grid && profile.grid_size > 1 {
            let g = profile.grid_size;
            if !snapped_x {
                rect.x = snap_to_multiple(rect.x, g);
            }
            if !snapped_y {
                rect.y = snap_to_multiple(rect.y, g);
            }
        }

        rect.clamp_inside(safe)
    }

    /// Commits a logical rectangle for `widget_id` into the effective profile, storing anchor-relative
    /// offsets so future resolution/aspect changes scale cleanly.
    pub fn set_widget_rect(
        &mut self,
        widget_id: &str,
        rect: HudRect,
        viewport: ViewportMetrics,
    ) -> Result<HudRect, String> {
        let spec = self
            .spec(widget_id)
            .cloned()
            .ok_or_else(|| format!("unknown HUD widget '{widget_id}'"))?;
        let safe = viewport.safe_area_rect(self.effective_profile().safe_area);
        let mut clamped = rect;
        if spec.resizable {
            clamped.w = clamped.w.clamp(spec.min_w, spec.max_w);
            clamped.h = clamped.h.clamp(spec.min_h, spec.max_h);
        } else {
            clamped.w = spec.default_w;
            clamped.h = spec.default_h;
        }
        clamped = clamped.clamp_inside(safe);
        let anchor = HudAnchor::nearest_for_rect(clamped, safe);
        let (ox, oy) = rect_to_anchor_offset(clamped, anchor, safe);

        let profile = self.effective_profile_mut();
        let entry = profile
            .placements
            .entry(spec.id.clone())
            .or_insert_with(|| spec.default_placement());
        entry.anchor = anchor;
        entry.offset_x = ox;
        entry.offset_y = oy;
        entry.width = clamped.w;
        entry.height = clamped.h;
        self.bump_revision();
        Ok(clamped)
    }

    /// Applies an interactive resize delta on `edge` from `origin_rect`, enforcing min/max bounds,
    /// snapping, and safe-area clamping, then commits the resulting rect.
    #[allow(clippy::too_many_arguments)]
    pub fn resize_widget(
        &mut self,
        widget_id: &str,
        origin_rect: HudRect,
        edge: ResizeEdge,
        dx: i32,
        dy: i32,
        viewport: ViewportMetrics,
        bypass_snap: bool,
        guides_out: &mut Vec<AlignmentGuide>,
    ) -> Result<HudRect, String> {
        let spec = self
            .spec(widget_id)
            .cloned()
            .ok_or_else(|| format!("unknown HUD widget '{widget_id}'"))?;
        guides_out.clear();
        if !spec.resizable {
            return Ok(origin_rect);
        }
        let profile = self.effective_profile();
        let safe = viewport.safe_area_rect(profile.safe_area);
        let grid = if !bypass_snap && profile.snap_to_grid && profile.grid_size > 1 {
            profile.grid_size
        } else {
            1
        };

        let mut x0 = origin_rect.x;
        let mut y0 = origin_rect.y;
        let mut x1 = origin_rect.right();
        let mut y1 = origin_rect.bottom();

        match edge {
            ResizeEdge::West | ResizeEdge::NorthWest | ResizeEdge::SouthWest => {
                x0 = snap_to_multiple(x0 + dx, grid).max(safe.x);
                let w = (x1 - x0).clamp(spec.min_w, spec.max_w);
                x0 = x1 - w;
            }
            ResizeEdge::East | ResizeEdge::NorthEast | ResizeEdge::SouthEast => {
                x1 = snap_to_multiple(x1 + dx, grid).min(safe.right());
                let w = (x1 - x0).clamp(spec.min_w, spec.max_w);
                x1 = x0 + w;
            }
            ResizeEdge::North | ResizeEdge::South => {}
        }

        match edge {
            ResizeEdge::North | ResizeEdge::NorthWest | ResizeEdge::NorthEast => {
                y0 = snap_to_multiple(y0 + dy, grid).max(safe.y);
                let h = (y1 - y0).clamp(spec.min_h, spec.max_h);
                y0 = y1 - h;
            }
            ResizeEdge::South | ResizeEdge::SouthWest | ResizeEdge::SouthEast => {
                y1 = snap_to_multiple(y1 + dy, grid).min(safe.bottom());
                let h = (y1 - y0).clamp(spec.min_h, spec.max_h);
                y1 = y0 + h;
            }
            ResizeEdge::East | ResizeEdge::West => {}
        }

        let next = HudRect::new(x0, y0, x1 - x0, y1 - y0).clamp_inside(safe);
        self.set_widget_rect(widget_id, next, viewport)
    }

    pub fn set_widget_visibility(&mut self, widget_id: &str, visible: bool) -> Result<(), String> {
        let spec = self
            .spec(widget_id)
            .cloned()
            .ok_or_else(|| format!("unknown HUD widget '{widget_id}'"))?;
        if !visible && !spec.allow_hide {
            return Err(format!("HUD widget '{}' cannot be hidden", spec.id));
        }
        let profile = self.effective_profile_mut();
        let entry = profile
            .placements
            .entry(spec.id.clone())
            .or_insert_with(|| spec.default_placement());
        entry.visible = visible;
        self.bump_revision();
        Ok(())
    }

    pub fn set_widget_opacity(&mut self, widget_id: &str, opacity: f32) -> Result<f32, String> {
        let spec = self
            .spec(widget_id)
            .cloned()
            .ok_or_else(|| format!("unknown HUD widget '{widget_id}'"))?;
        let clamped = if opacity.is_finite() {
            opacity.clamp(MIN_WIDGET_OPACITY, MAX_WIDGET_OPACITY)
        } else {
            MAX_WIDGET_OPACITY
        };
        let profile = self.effective_profile_mut();
        let entry = profile
            .placements
            .entry(spec.id.clone())
            .or_insert_with(|| spec.default_placement());
        entry.opacity = clamped;
        self.bump_revision();
        Ok(clamped)
    }

    pub fn set_widget_locked(&mut self, widget_id: &str, locked: bool) -> Result<(), String> {
        let spec = self
            .spec(widget_id)
            .cloned()
            .ok_or_else(|| format!("unknown HUD widget '{widget_id}'"))?;
        let profile = self.effective_profile_mut();
        let entry = profile
            .placements
            .entry(spec.id.clone())
            .or_insert_with(|| spec.default_placement());
        entry.locked = locked;
        self.bump_revision();
        Ok(())
    }

    pub fn reset_widget_to_default(&mut self, widget_id: &str) -> Result<(), String> {
        let spec = self
            .spec(widget_id)
            .cloned()
            .ok_or_else(|| format!("unknown HUD widget '{widget_id}'"))?;
        let profile = self.effective_profile_mut();
        profile.placements.remove(&spec.id);
        self.bump_revision();
        Ok(())
    }

    pub fn reset_active_layout_to_defaults(&mut self) {
        let profile = self.effective_profile_mut();
        profile.placements.clear();
        profile.safe_area = SafeAreaConfig::default();
        profile.grid_size = 8;
        profile.snap_to_grid = true;
        profile.snap_to_guides = true;
        self.bump_revision();
    }

    /// Resolves all registered widgets into `out` (reusing `out`'s existing allocation) for
    /// `viewport` and `ctx`, applying safe-area clamping, collapse policies, and collision avoidance.
    pub fn resolve_into(
        &self,
        viewport: ViewportMetrics,
        ctx: HudContext,
        out: &mut Vec<ResolvedWidget>,
    ) {
        out.clear();
        let profile = self.effective_profile();
        let safe = viewport.safe_area_rect(profile.safe_area);

        for (idx, spec) in self.specs.iter().enumerate() {
            let placement = profile
                .placements
                .get(&spec.id)
                .copied()
                .unwrap_or_else(|| spec.default_placement());

            let mut rect = placement_to_rect(&placement, safe);
            // When chat is actively open, reserve extra vertical room for the input prompt bar.
            if spec.id == WIDGET_CHAT && ctx.chat_open {
                rect.h = (rect.h + 36).min(spec.max_h);
            }
            rect = rect.clamp_inside(safe);

            let collapsed = if ctx.editor_open {
                false
            } else {
                match spec.collapse_policy {
                    CollapsePolicy::Never => false,
                    CollapsePolicy::CollapseOnPause => ctx.game_paused,
                    CollapsePolicy::CollapseOnCreator => ctx.creator_open,
                    CollapsePolicy::CollapseOnLowSpace => false,
                    CollapsePolicy::AutoHideWhenIdle => ctx.idle,
                }
            };

            out.push(ResolvedWidget {
                spec_idx: idx,
                rect,
                opacity: placement
                    .opacity
                    .clamp(MIN_WIDGET_OPACITY, MAX_WIDGET_OPACITY),
                visible: placement.visible,
                collapsed,
                collided: false,
                locked: placement.locked,
            });
        }

        // Skip automatic collision pushing while actively editing unless previewing,
        // so the player can freely drag widgets across each other; always solve during gameplay
        // and live preview.
        if !ctx.editor_open || ctx.preview_mode {
            self.resolve_collisions(safe, ctx, out);
        }
    }

    fn resolve_collisions(&self, safe: HudRect, ctx: HudContext, widgets: &mut [ResolvedWidget]) {
        // Fixed stack order array avoids heap allocation (MAX_HUD_WIDGETS = 128).
        let n = widgets.len().min(MAX_HUD_WIDGETS);
        let mut order = [0usize; MAX_HUD_WIDGETS];
        for (slot, item) in order.iter_mut().take(n).enumerate() {
            *item = slot;
        }
        // Sort indices by effective priority descending (stable tie-break by spec_idx).
        order[..n].sort_by(|&a, &b| {
            let pa = self.effective_priority(widgets[a].spec_idx, ctx);
            let pb = self.effective_priority(widgets[b].spec_idx, ctx);
            pb.cmp(&pa).then_with(|| a.cmp(&b))
        });

        for pos_i in 0..n {
            let i = order[pos_i];
            if !widgets[i].visible || widgets[i].collapsed {
                continue;
            }
            let spec_i = &self.specs[widgets[i].spec_idx];
            if !spec_i.avoid_collisions {
                continue;
            }

            // Up to 4 passes to escape chained overlaps cleanly within safe area.
            for _ in 0..4 {
                let mut overlap_idx = None;
                for &j in &order[..pos_i] {
                    if !widgets[j].visible || widgets[j].collapsed {
                        continue;
                    }
                    let spec_j = &self.specs[widgets[j].spec_idx];
                    if !spec_j.avoid_collisions {
                        continue;
                    }
                    if widgets[i].rect.intersects(widgets[j].rect) {
                        overlap_idx = Some(j);
                        break;
                    }
                }
                let Some(j) = overlap_idx else {
                    break;
                };
                widgets[i].collided = true;
                let r = widgets[i].rect;
                let blocker = widgets[j].rect;

                // Evaluate 4 cardinal displacements (down, up, right, left) that stay inside safe
                // area and pick the one with minimum travel distance and zero overlap with placed
                // higher-priority widgets.
                let candidates = [
                    HudRect::new(r.x, blocker.bottom() + COLLISION_GAP, r.w, r.h),
                    HudRect::new(r.x, blocker.y - r.h - COLLISION_GAP, r.w, r.h),
                    HudRect::new(blocker.right() + COLLISION_GAP, r.y, r.w, r.h),
                    HudRect::new(blocker.x - r.w - COLLISION_GAP, r.y, r.w, r.h),
                ];

                let mut best: Option<(i32, HudRect)> = None;
                for cand in candidates {
                    if cand.x < safe.x
                        || cand.y < safe.y
                        || cand.right() > safe.right()
                        || cand.bottom() > safe.bottom()
                    {
                        continue;
                    }
                    let clear = order[..pos_i].iter().all(|&k| {
                        !widgets[k].visible
                            || widgets[k].collapsed
                            || !self.specs[widgets[k].spec_idx].avoid_collisions
                            || !cand.intersects(widgets[k].rect)
                    });
                    if clear {
                        let dist = (cand.x - r.x).abs() + (cand.y - r.y).abs();
                        if best.is_none_or(|(bd, _)| dist < bd) {
                            best = Some((dist, cand));
                        }
                    }
                }

                if let Some((_, moved)) = best {
                    widgets[i].rect = moved;
                } else if spec_i.collapse_policy == CollapsePolicy::CollapseOnLowSpace {
                    widgets[i].collapsed = true;
                    break;
                } else {
                    // Fallback: try all 4 clamped cardinal escapes and take the first clear one.
                    for cand in candidates {
                        let clamped = cand.clamp_inside(safe);
                        if !clamped.intersects(blocker) {
                            widgets[i].rect = clamped;
                            break;
                        }
                    }
                    break;
                }
            }
        }
    }

    fn effective_priority(&self, spec_idx: usize, ctx: HudContext) -> u8 {
        let spec = &self.specs[spec_idx];
        if spec.id == WIDGET_CHAT {
            if ctx.chat_open { 255 } else { 240 }
        } else if spec.id == WIDGET_SCOREBOARD && ctx.scoreboard_open {
            230
        } else {
            spec.priority
        }
    }

    /// Convenience helper resolving a single widget's logical rectangle.
    pub fn resolve_widget_rect(
        &self,
        widget_id: &str,
        viewport: ViewportMetrics,
        ctx: HudContext,
    ) -> Option<HudRect> {
        let idx = *self.spec_index.get(&widget_id.trim().to_ascii_lowercase())?;
        let mut buf = Vec::with_capacity(self.specs.len());
        self.resolve_into(viewport, ctx, &mut buf);
        buf.into_iter().find(|w| w.spec_idx == idx).map(|w| w.rect)
    }

    /// Serializes profiles, active selection, and per-server bindings into deterministic JSON.
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(2048);
        out.push_str("{\n  \"version\": 1,\n");
        out.push_str(&format!(
            "  \"active_profile\": \"{}\",\n",
            escape_json(&self.active_profile)
        ));

        out.push_str("  \"server_bindings\": {\n");
        let b_len = self.server_bindings.len();
        for (i, (srv, prof)) in self.server_bindings.iter().enumerate() {
            let comma = if i + 1 < b_len { "," } else { "" };
            out.push_str(&format!(
                "    \"{}\": \"{}\"{comma}\n",
                escape_json(srv),
                escape_json(prof)
            ));
        }
        out.push_str("  },\n");

        out.push_str("  \"profiles\": [\n");
        let p_len = self.profiles.len();
        for (pi, prof) in self.profiles.values().enumerate() {
            let p_comma = if pi + 1 < p_len { "," } else { "" };
            out.push_str(&format!(
                "    {{\n      \"name\": \"{}\",\n      \"grid_size\": {},\n      \"snap_to_grid\": {},\n      \"snap_to_guides\": {},\n      \"margin_x\": {},\n      \"margin_y\": {},\n      \"overscan_pct\": {},\n      \"ultrawide_center_band\": {},\n      \"placements\": [\n",
                escape_json(&prof.name),
                prof.grid_size,
                prof.snap_to_grid,
                prof.snap_to_guides,
                prof.safe_area.margin_x,
                prof.safe_area.margin_y,
                prof.safe_area.overscan_pct,
                prof.safe_area.ultrawide_center_band,
            ));
            let pl_len = prof.placements.len();
            for (li, (id, pl)) in prof.placements.iter().enumerate() {
                let l_comma = if li + 1 < pl_len { "," } else { "" };
                out.push_str(&format!(
                    "        {{\"id\": \"{}\", \"anchor\": \"{}\", \"offset_x\": {}, \"offset_y\": {}, \"width\": {}, \"height\": {}, \"visible\": {}, \"opacity\": {:.3}, \"locked\": {}}}{l_comma}\n",
                    escape_json(id),
                    pl.anchor.as_str(),
                    pl.offset_x,
                    pl.offset_y,
                    pl.width,
                    pl.height,
                    pl.visible,
                    pl.opacity.clamp(MIN_WIDGET_OPACITY, MAX_WIDGET_OPACITY),
                    pl.locked,
                ));
            }
            out.push_str(&format!("      ]\n    }}{p_comma}\n"));
        }
        out.push_str("  ]\n}\n");
        out
    }

    /// Merges saved layouts from JSON generated by [`Self::to_json`], ignoring malformed entries.
    pub fn from_json_merge(&mut self, raw: &str) -> Result<(), String> {
        if raw.len() as u64 > MAX_HUD_LAYOUTS_FILE_BYTES {
            return Err("HUD layout JSON exceeds maximum allowed size".to_owned());
        }
        let trimmed = raw.trim();
        if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
            return Err("invalid HUD layout JSON object".to_owned());
        }

        if let Some(active) = extract_json_str(trimmed, "active_profile")
            && !active.is_empty()
        {
            self.active_profile = active;
        }

        if let Some(bindings_block) = extract_json_object_body(trimmed, "server_bindings") {
            for line in bindings_block.lines() {
                let t = line.trim().trim_end_matches(',');
                if let Some((srv, prof)) = parse_json_kv_line(t)
                    && let Ok(norm) = normalize_server_key(&srv)
                    && !prof.is_empty()
                    && self.server_bindings.len() < MAX_SERVER_BINDINGS
                {
                    self.server_bindings.insert(norm, prof);
                }
            }
        }

        if let Some(profiles_arr) = extract_json_array_body(trimmed, "profiles") {
            for prof_obj in split_top_level_objects(profiles_arr) {
                let Some(name) = extract_json_str(prof_obj, "name") else {
                    continue;
                };
                let Ok(clean_name) = sanitize_profile_name(&name) else {
                    continue;
                };
                let mut prof = self
                    .profiles
                    .get(&clean_name)
                    .cloned()
                    .unwrap_or_else(|| HudProfile::new(&clean_name));
                if let Some(g) = extract_json_i32(prof_obj, "grid_size") {
                    prof.grid_size = g.clamp(4, 64);
                }
                if let Some(b) = extract_json_bool(prof_obj, "snap_to_grid") {
                    prof.snap_to_grid = b;
                }
                if let Some(b) = extract_json_bool(prof_obj, "snap_to_guides") {
                    prof.snap_to_guides = b;
                }
                if let Some(v) = extract_json_i32(prof_obj, "margin_x") {
                    prof.safe_area.margin_x = v.clamp(0, 240);
                }
                if let Some(v) = extract_json_i32(prof_obj, "margin_y") {
                    prof.safe_area.margin_y = v.clamp(0, 160);
                }
                if let Some(v) = extract_json_i32(prof_obj, "overscan_pct") {
                    prof.safe_area.overscan_pct = v.clamp(0, 10) as u8;
                }
                if let Some(b) = extract_json_bool(prof_obj, "ultrawide_center_band") {
                    prof.safe_area.ultrawide_center_band = b;
                }
                if let Some(pl_arr) = extract_json_array_body(prof_obj, "placements") {
                    for pl_obj in split_top_level_objects(pl_arr) {
                        let Some(id_raw) = extract_json_str(pl_obj, "id") else {
                            continue;
                        };
                        let Ok(id) = normalize_widget_id(&id_raw) else {
                            continue;
                        };
                        let anchor = extract_json_str(pl_obj, "anchor")
                            .and_then(|s| HudAnchor::parse(&s))
                            .unwrap_or(HudAnchor::TopLeft);
                        let offset_x = extract_json_i32(pl_obj, "offset_x").unwrap_or(0);
                        let offset_y = extract_json_i32(pl_obj, "offset_y").unwrap_or(0);
                        let width = extract_json_i32(pl_obj, "width").unwrap_or(200).clamp(48, 1920);
                        let height = extract_json_i32(pl_obj, "height").unwrap_or(48).clamp(20, 1080);
                        let visible = extract_json_bool(pl_obj, "visible").unwrap_or(true);
                        let opacity = extract_json_f32(pl_obj, "opacity")
                            .unwrap_or(1.0)
                            .clamp(MIN_WIDGET_OPACITY, MAX_WIDGET_OPACITY);
                        let locked = extract_json_bool(pl_obj, "locked").unwrap_or(false);
                        if prof.placements.len() < MAX_HUD_WIDGETS
                            || prof.placements.contains_key(&id)
                        {
                            prof.placements.insert(
                                id,
                                HudWidgetPlacement {
                                    anchor,
                                    offset_x,
                                    offset_y,
                                    width,
                                    height,
                                    visible,
                                    opacity,
                                    locked,
                                },
                            );
                        }
                    }
                }
                if self.profiles.contains_key(&clean_name)
                    || self.profiles.len() < MAX_HUD_PROFILES
                {
                    self.profiles.insert(clean_name, prof);
                }
            }
        }

        if !self.profiles.contains_key(&self.active_profile) {
            self.active_profile = "Default".to_owned();
        }
        self.bump_revision();
        Ok(())
    }

    /// Atomically persists `<data-mp>\hud_layouts.json`, guarded by SP isolation checks.
    pub fn save(&self) -> io::Result<()> {
        let Some(raw_path) = self.storage_path.as_deref() else {
            return Ok(());
        };
        let path = crate::sp_isolation::guard_mp_write_path_io(raw_path)?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        let tmp = crate::sp_isolation::guard_mp_write_path_io(&tmp)?;
        fs::write(&tmp, self.to_json())?;
        if path.exists() {
            let _ = fs::remove_file(&path);
        }
        fs::rename(&tmp, &path)
    }

    /// Exports live layout state as JSON for the NUI HUD Editor (`hud_editor.js`).
    pub fn export_nui_state_json(&self, viewport: ViewportMetrics, ctx: HudContext) -> String {
        let profile = self.effective_profile();
        let safe = viewport.safe_area_rect(profile.safe_area);
        let mut resolved = Vec::with_capacity(self.specs.len());
        self.resolve_into(viewport, ctx, &mut resolved);

        let mut out = String::with_capacity(2048);
        out.push_str("{\"type\":\"hud:state\",\"revision\":");
        out.push_str(&self.revision.to_string());
        out.push_str(&format!(
            ",\"activeProfile\":\"{}\",\"effectiveProfile\":\"{}\",\"activeServer\":\"{}\",\"serverBound\":{}",
            escape_json(&self.active_profile),
            escape_json(self.effective_profile_name()),
            escape_json(self.active_server.as_deref().unwrap_or("")),
            self.active_server
                .as_deref()
                .is_some_and(|s| self.server_bindings.contains_key(s)),
        ));
        out.push_str(&format!(
            ",\"viewport\":{{\"width\":{},\"height\":{},\"physWidth\":{},\"physHeight\":{},\"dpiScale\":{:.3}}}",
            viewport.logical_width,
            viewport.logical_height,
            viewport.phys_width,
            viewport.phys_height,
            viewport.dpi_scale
        ));
        out.push_str(&format!(
            ",\"safeArea\":{{\"x\":{},\"y\":{},\"w\":{},\"h\":{},\"overscanPct\":{},\"ultrawideCenterBand\":{}}}",
            safe.x,
            safe.y,
            safe.w,
            safe.h,
            profile.safe_area.overscan_pct,
            profile.safe_area.ultrawide_center_band
        ));
        out.push_str(&format!(
            ",\"grid\":{{\"size\":{},\"snapToGrid\":{},\"snapToGuides\":{}}}",
            profile.grid_size, profile.snap_to_grid, profile.snap_to_guides
        ));
        out.push_str(",\"profiles\":[");
        for (i, name) in self.profiles.keys().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push('"');
            out.push_str(&escape_json(name));
            out.push('"');
        }
        out.push_str("],\"widgets\":[");
        for (i, rw) in resolved.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let spec = &self.specs[rw.spec_idx];
            out.push_str(&format!(
                "{{\"id\":\"{}\",\"resource\":\"{}\",\"label\":\"{}\",\"x\":{},\"y\":{},\"w\":{},\"h\":{},\"minW\":{},\"minH\":{},\"maxW\":{},\"maxH\":{},\"resizable\":{},\"allowHide\":{},\"visible\":{},\"opacity\":{:.3},\"locked\":{},\"collapsed\":{},\"collided\":{},\"collapsePolicy\":\"{}\"}}",
                escape_json(&spec.id),
                escape_json(&spec.resource),
                escape_json(&spec.label),
                rw.rect.x,
                rw.rect.y,
                rw.rect.w,
                rw.rect.h,
                spec.min_w,
                spec.min_h,
                spec.max_w,
                spec.max_h,
                spec.resizable,
                spec.allow_hide,
                rw.visible,
                rw.opacity,
                rw.locked,
                rw.collapsed,
                rw.collided,
                spec.collapse_policy.as_str(),
            ));
        }
        out.push_str("]}");
        out
    }

    /// Processes a callback action payload from `hud_editor.js` / `hud_editor.lua`.
    pub fn apply_nui_action_json(
        &mut self,
        action: &str,
        payload_json: &str,
        viewport: ViewportMetrics,
    ) -> Result<(), String> {
        match action.trim() {
            "hud:updateWidget" => {
                let id = extract_json_str(payload_json, "id")
                    .ok_or_else(|| "missing widget id".to_owned())?;
                if let (Some(x), Some(y), Some(w), Some(h)) = (
                    extract_json_i32(payload_json, "x"),
                    extract_json_i32(payload_json, "y"),
                    extract_json_i32(payload_json, "w"),
                    extract_json_i32(payload_json, "h"),
                ) {
                    let bypass = extract_json_bool(payload_json, "bypassSnap").unwrap_or(false);
                    let mut guides = Vec::new();
                    let snapped = self.snap_and_clamp_rect(
                        &id,
                        HudRect::new(x, y, w, h),
                        viewport,
                        bypass,
                        &mut guides,
                    );
                    let _ = self.set_widget_rect(&id, snapped, viewport)?;
                }
                if let Some(vis) = extract_json_bool(payload_json, "visible") {
                    self.set_widget_visibility(&id, vis)?;
                }
                if let Some(op) = extract_json_f32(payload_json, "opacity") {
                    let _ = self.set_widget_opacity(&id, op)?;
                }
                if let Some(locked) = extract_json_bool(payload_json, "locked") {
                    self.set_widget_locked(&id, locked)?;
                }
                Ok(())
            }
            "hud:resetWidget" => {
                let id = extract_json_str(payload_json, "id")
                    .ok_or_else(|| "missing widget id".to_owned())?;
                self.reset_widget_to_default(&id)
            }
            "hud:resetAll" => {
                self.reset_active_layout_to_defaults();
                Ok(())
            }
            "hud:selectProfile" => {
                let name = extract_json_str(payload_json, "name")
                    .ok_or_else(|| "missing profile name".to_owned())?;
                self.select_profile(&name)?;
                if let Some(srv) = self.active_server.clone()
                    && self.server_bindings.contains_key(&srv)
                {
                    self.bind_server_profile(&srv, &name)?;
                }
                Ok(())
            }
            "hud:createProfile" => {
                let name = extract_json_str(payload_json, "name")
                    .ok_or_else(|| "missing profile name".to_owned())?;
                let from = extract_json_str(payload_json, "cloneFrom");
                self.create_profile(&name, from.as_deref())
            }
            "hud:deleteProfile" => {
                let name = extract_json_str(payload_json, "name")
                    .ok_or_else(|| "missing profile name".to_owned())?;
                self.delete_profile(&name)
            }
            "hud:bindServer" => {
                let bind = extract_json_bool(payload_json, "enabled").unwrap_or(true);
                let srv = extract_json_str(payload_json, "server")
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| self.active_server.clone())
                    .ok_or_else(|| "no active server to bind".to_owned())?;
                if bind {
                    let prof = extract_json_str(payload_json, "profile")
                        .unwrap_or_else(|| self.effective_profile_name().to_owned());
                    self.bind_server_profile(&srv, &prof)
                } else {
                    self.unbind_server_profile(&srv);
                    Ok(())
                }
            }
            "hud:setGrid" => {
                let cur = self.effective_profile();
                let size = extract_json_i32(payload_json, "size").unwrap_or(cur.grid_size);
                let grid = extract_json_bool(payload_json, "snapToGrid").unwrap_or(cur.snap_to_grid);
                let guides =
                    extract_json_bool(payload_json, "snapToGuides").unwrap_or(cur.snap_to_guides);
                self.set_grid_options(size, grid, guides);
                Ok(())
            }
            "hud:setSafeArea" => {
                let mut cfg = self.effective_profile().safe_area;
                if let Some(v) = extract_json_i32(payload_json, "overscanPct") {
                    cfg.overscan_pct = v.clamp(0, 10) as u8;
                }
                if let Some(b) = extract_json_bool(payload_json, "ultrawideCenterBand") {
                    cfg.ultrawide_center_band = b;
                }
                self.set_safe_area(cfg);
                Ok(())
            }
            "hud:save" => self.save().map_err(|e| format!("failed to save HUD layouts: {e}")),
            other => Err(format!("unsupported HUD action '{other}'")),
        }
    }
}

/// Dirty-flag per-frame layout cache avoiding redundant geometry recomputation and heap allocs.
#[derive(Clone, Debug, Default)]
pub struct HudLayoutCache {
    last_revision: u64,
    last_viewport: Option<ViewportMetrics>,
    last_ctx: Option<HudContext>,
    resolved: Vec<ResolvedWidget>,
    recompute_count: u64,
    cache_hit_count: u64,
}

impl HudLayoutCache {
    /// Recomputes resolved widgets only when `mgr.revision()`, `viewport`, or `ctx` changed.
    /// Returns `true` if recomputed, `false` when cached geometry was reused with zero allocations.
    pub fn update_if_dirty(
        &mut self,
        mgr: &HudLayoutManager,
        viewport: ViewportMetrics,
        ctx: HudContext,
    ) -> bool {
        let rev = mgr.revision();
        if self.last_revision == rev
            && self.last_viewport == Some(viewport)
            && self.last_ctx == Some(ctx)
        {
            self.cache_hit_count = self.cache_hit_count.saturating_add(1);
            return false;
        }
        mgr.resolve_into(viewport, ctx, &mut self.resolved);
        self.last_revision = rev;
        self.last_viewport = Some(viewport);
        self.last_ctx = Some(ctx);
        self.recompute_count = self.recompute_count.saturating_add(1);
        true
    }

    #[inline]
    pub fn resolved(&self) -> &[ResolvedWidget] {
        &self.resolved
    }

    #[inline]
    pub const fn recompute_count(&self) -> u64 {
        self.recompute_count
    }

    #[inline]
    pub const fn cache_hit_count(&self) -> u64 {
        self.cache_hit_count
    }

    pub fn get(&self, mgr: &HudLayoutManager, widget_id: &str) -> Option<&ResolvedWidget> {
        let norm = widget_id.trim().to_ascii_lowercase();
        self.resolved
            .iter()
            .find(|w| mgr.spec_by_index(w.spec_idx).id == norm)
    }
}

// ---- Geometry helpers ----

fn placement_to_rect(pl: &HudWidgetPlacement, safe: HudRect) -> HudRect {
    let w = pl.width.max(1);
    let h = pl.height.max(1);
    let x = match pl.anchor {
        HudAnchor::TopLeft | HudAnchor::MiddleLeft | HudAnchor::BottomLeft => safe.x + pl.offset_x,
        HudAnchor::TopCenter | HudAnchor::Center | HudAnchor::BottomCenter => {
            safe.center_x() - w / 2 + pl.offset_x
        }
        HudAnchor::TopRight | HudAnchor::MiddleRight | HudAnchor::BottomRight => {
            safe.right() - w - pl.offset_x
        }
    };
    let y = match pl.anchor {
        HudAnchor::TopLeft | HudAnchor::TopCenter | HudAnchor::TopRight => safe.y + pl.offset_y,
        HudAnchor::MiddleLeft | HudAnchor::Center | HudAnchor::MiddleRight => {
            safe.center_y() - h / 2 + pl.offset_y
        }
        HudAnchor::BottomLeft | HudAnchor::BottomCenter | HudAnchor::BottomRight => {
            safe.bottom() - h - pl.offset_y
        }
    };
    HudRect::new(x, y, w, h)
}

fn rect_to_anchor_offset(rect: HudRect, anchor: HudAnchor, safe: HudRect) -> (i32, i32) {
    let ox = match anchor {
        HudAnchor::TopLeft | HudAnchor::MiddleLeft | HudAnchor::BottomLeft => rect.x - safe.x,
        HudAnchor::TopCenter | HudAnchor::Center | HudAnchor::BottomCenter => {
            rect.x - (safe.center_x() - rect.w / 2)
        }
        HudAnchor::TopRight | HudAnchor::MiddleRight | HudAnchor::BottomRight => {
            safe.right() - rect.w - rect.x
        }
    };
    let oy = match anchor {
        HudAnchor::TopLeft | HudAnchor::TopCenter | HudAnchor::TopRight => rect.y - safe.y,
        HudAnchor::MiddleLeft | HudAnchor::Center | HudAnchor::MiddleRight => {
            rect.y - (safe.center_y() - rect.h / 2)
        }
        HudAnchor::BottomLeft | HudAnchor::BottomCenter | HudAnchor::BottomRight => {
            safe.bottom() - rect.h - rect.y
        }
    };
    (ox, oy)
}

fn snap_to_multiple(val: i32, step: i32) -> i32 {
    if step <= 1 {
        return val;
    }
    ((val as f32 / step as f32).round() as i32) * step
}

// ---- Input validation & zero-dependency JSON helpers ----

fn normalize_widget_id(raw: &str) -> Result<String, String> {
    let norm = raw.trim().to_ascii_lowercase();
    if norm.is_empty() || norm.len() > 64 {
        return Err("widget id must be 1..=64 characters".to_owned());
    }
    if !norm
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b':'))
    {
        return Err("widget id may only contain a-z, 0-9, '_', '-', ':'".to_owned());
    }
    Ok(norm)
}

fn sanitize_profile_name(raw: &str) -> Result<String, String> {
    let clean: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(36)
        .collect::<String>()
        .trim()
        .to_owned();
    if clean.is_empty() {
        return Err("profile name cannot be empty".to_owned());
    }
    Ok(clean)
}

fn normalize_server_key(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("server key cannot be empty".to_owned());
    }
    let norm = normalize_server_endpoint(trimmed);
    let key = if norm.is_empty() {
        trimmed.to_ascii_lowercase()
    } else {
        norm.to_ascii_lowercase()
    };
    if key.len() > 128 {
        return Err("server key exceeds 128 bytes".to_owned());
    }
    Ok(key)
}

fn sanitize_ident(raw: &str, max_len: usize) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(max_len)
        .collect()
}

fn sanitize_label(raw: &str, max_len: usize) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .take(max_len)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn unescape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => break,
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn parse_json_string_prefix(s: &str) -> Option<(String, &str)> {
    let rest = s.trim_start().strip_prefix('"')?;
    let mut escaped = false;
    for (idx, ch) in rest.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return Some((unescape_json(&rest[..idx]), &rest[idx + 1..]));
        }
    }
    None
}

fn parse_json_kv_line(line: &str) -> Option<(String, String)> {
    let (key, after_key) = parse_json_string_prefix(line)?;
    let after_colon = after_key.trim_start().strip_prefix(':')?;
    let (val, _) = parse_json_string_prefix(after_colon)?;
    Some((key, val))
}

fn find_json_val<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\"");
    let mut from = 0usize;
    while let Some(rel) = json[from..].find(&needle) {
        let abs = from + rel;
        let after = json[abs + needle.len()..].trim_start();
        if let Some(rest) = after.strip_prefix(':') {
            return Some(rest.trim_start());
        }
        from = abs + needle.len();
    }
    None
}

fn extract_json_str(json: &str, key: &str) -> Option<String> {
    let rest = find_json_val(json, key)?.strip_prefix('"')?;
    let mut escaped = false;
    for (idx, ch) in rest.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return Some(unescape_json(&rest[..idx]));
        }
    }
    None
}

fn extract_json_bool(json: &str, key: &str) -> Option<bool> {
    let rest = find_json_val(json, key)?;
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

fn extract_json_i32(json: &str, key: &str) -> Option<i32> {
    let rest = find_json_val(json, key)?;
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '-'))
        .unwrap_or(rest.len());
    rest[..end].parse::<i32>().ok()
}

fn extract_json_f32(json: &str, key: &str) -> Option<f32> {
    let rest = find_json_val(json, key)?;
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || matches!(c, '-' | '.' | 'e' | 'E' | '+')))
        .unwrap_or(rest.len());
    rest[..end].parse::<f32>().ok()
}

fn extract_balanced(src: &str, open: char, close: char) -> Option<&str> {
    let start = src.find(open)?;
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    for (rel, ch) in src[start..].char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        if ch == '"' {
            in_str = true;
        } else if ch == open {
            depth += 1;
        } else if ch == close {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(&src[start + 1..start + rel]);
            }
        }
    }
    None
}

fn extract_json_object_body<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let rest = find_json_val(json, key)?;
    extract_balanced(rest, '{', '}')
}

fn extract_json_array_body<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let rest = find_json_val(json, key)?;
    extract_balanced(rest, '[', ']')
}

fn split_top_level_objects(src: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut obj_start = None;
    let mut in_str = false;
    let mut escaped = false;
    for (idx, ch) in src.char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        if ch == '"' {
            in_str = true;
        } else if ch == '{' {
            if depth == 0 {
                obj_start = Some(idx);
            }
            depth += 1;
        } else if ch == '}' {
            depth = depth.saturating_sub(1);
            if depth == 0
                && let Some(s) = obj_start.take()
            {
                out.push(&src[s..=idx]);
            }
        }
    }
    out
}
