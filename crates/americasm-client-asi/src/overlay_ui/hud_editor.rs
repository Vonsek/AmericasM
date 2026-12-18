//! F04 In-Game Customizable HUD Layout Editor & Live Preview Renderer (`overlay_ui::hud_editor`).
//!
//! Renders directly onto [`OverlayCanvas`] using Design #2 Flat Industrial tokens (zero gradients,
//! zero glow halos, crisp 1px borders):
//! - Drag-and-drop widget repositioning + 8-point edge/corner resizing
//! - Snap-to-grid visual grid overlay & live smart alignment guides
//! - Safe-area boundary frame (including 21:9 / 32:9 ultrawide center-band visualization)
//! - Top flat inspector bar (profile cycle/create, per-server layout toggle, grid/guides/safe-area
//!   toggles, live preview toggle, widget visibility/opacity/lock/reset, reset all, save/close)
//! - Live in-world HUD widget rendering at custom positions and per-widget opacities without
//!   reconnecting
//! - Dirty-flag fingerprint avoidance so steady frames perform zero redraws and zero GPU uploads

use super::*;
use crate::hud_layout::{
    AlignmentGuide, GuideAxis, HudContext, HudLayoutCache, HudLayoutManager, HudRect,
    MAX_WIDGET_OPACITY, MIN_WIDGET_OPACITY, ResizeEdge, ResolvedWidget, ViewportMetrics,
    WIDGET_CASH_BANK, WIDGET_CHAT, WIDGET_DEVHUD, WIDGET_HEALTH_ARMOR, WIDGET_HELP_TEXT,
    WIDGET_MINIMAP, WIDGET_NETGRAPH, WIDGET_RESMON, WIDGET_SCOREBOARD, WIDGET_TOASTS,
    WIDGET_VOICE, WIDGET_WEAPON_AMMO,
};

// Design #2 Flat Industrial tokens (strictly matching DESIGN.md; zero gradients/glows).
const COL_EDITOR_BACKDROP: [u8; 4] = [0x0E, 0x11, 0x16, 0x96];
const COL_TOOLBAR_BG: [u8; 4] = [0x17, 0x1A, 0x21, 0xFF];
const COL_TOOLBAR_SURFACE: [u8; 4] = [0x1F, 0x24, 0x2D, 0xFF];
const COL_TOOLBAR_HOVER: [u8; 4] = [0x28, 0x2E, 0x39, 0xFF];
const COL_SAFE_BORDER: [u8; 4] = [0x6F, 0xA6, 0x2A, 0xB8];
const COL_GRID_LINE: [u8; 4] = [0x2A, 0x30, 0x3B, 0x55];
const COL_GUIDE_CENTER: [u8; 4] = [0xE0, 0xA3, 0x26, 0xFF];
const COL_GUIDE_EDGE: [u8; 4] = [0x6F, 0xA6, 0x2A, 0xFF];
const COL_WIDGET_HIDDEN_BG: [u8; 4] = [0x17, 0x1A, 0x21, 0xB0];
const COL_WIDGET_COLLIDED: [u8; 4] = [0xE0, 0xA3, 0x26, 0xFF];
const COL_HANDLE_FILL: [u8; 4] = [0xF0, 0xF4, 0xF8, 0xFF];

const TOOLBAR_HEIGHT: i32 = 44;
const INSPECTOR_HEIGHT: i32 = 38;
const HANDLE_HALF: i32 = 4;
const HANDLE_HIT_PAD: i32 = 6;

const VK_LEFT: u32 = 0x25;
const VK_UP: u32 = 0x26;
const VK_RIGHT: u32 = 0x27;
const VK_DOWN: u32 = 0x28;
const VK_ESCAPE: u32 = 0x1B;
const VK_G: u32 = 0x47;
const VK_P: u32 = 0x50;
const VK_R: u32 = 0x52;
const VK_V: u32 = 0x56;

/// Event returned by [`HudEditorOverlay`] input handlers so host/runtime can react cleanly.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EditorEvent {
    None,
    Selected(String),
    LayoutChanged,
    Saved,
    SaveFailed(String),
    Closed,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum DragKind {
    Move { offset_x: i32, offset_y: i32 },
    Resize { edge: ResizeEdge, origin_rect: HudRect },
}

#[derive(Clone, Debug)]
struct DragSession {
    widget_id: String,
    start_x: i32,
    start_y: i32,
    initial_rect: HudRect,
    kind: DragKind,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum ToolbarButton {
    CycleProfile,
    ToggleServerBind,
    ToggleGrid,
    ToggleSnap,
    ToggleUltrawideBand,
    TogglePreview,
    ResetAll,
    SaveAndClose,
    CloseOnly,
    ToggleSelectedVisible,
    OpacityDown,
    OpacityUp,
    ToggleSelectedLock,
    ResetSelected,
}

/// Interactive in-game HUD layout editor and live HUD preview renderer.
pub struct HudEditorOverlay {
    open: bool,
    preview_mode: bool,
    show_grid: bool,
    show_safe_area: bool,
    selected_widget: Option<String>,
    hovered_widget: Option<String>,
    hovered_toolbar_btn: Option<ToolbarButton>,
    cursor_x: i32,
    cursor_y: i32,
    drag: Option<DragSession>,
    active_guides: Vec<AlignmentGuide>,
    toolbar_hits: Vec<(HitRect, ToolbarButton)>,
    layout_cache: HudLayoutCache,
    last_fingerprint: Option<u64>,
    render_count: u64,
    skipped_render_count: u64,
    status_notice: Option<String>,
}

impl Default for HudEditorOverlay {
    fn default() -> Self {
        Self::new()
    }
}

impl HudEditorOverlay {
    pub fn new() -> Self {
        Self {
            open: false,
            preview_mode: true,
            show_grid: true,
            show_safe_area: true,
            selected_widget: None,
            hovered_widget: None,
            hovered_toolbar_btn: None,
            cursor_x: -1,
            cursor_y: -1,
            drag: None,
            active_guides: Vec::with_capacity(16),
            toolbar_hits: Vec::with_capacity(16),
            layout_cache: HudLayoutCache::default(),
            last_fingerprint: None,
            render_count: 0,
            skipped_render_count: 0,
            status_notice: None,
        }
    }

    #[inline]
    pub const fn is_open(&self) -> bool {
        self.open
    }

    pub fn open(&mut self) {
        self.open = true;
        self.drag = None;
        self.active_guides.clear();
        self.last_fingerprint = None;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.drag = None;
        self.active_guides.clear();
        self.last_fingerprint = None;
    }

    pub fn toggle(&mut self) -> bool {
        if self.open {
            self.close();
        } else {
            self.open();
        }
        self.open
    }

    #[inline]
    pub const fn preview_mode(&self) -> bool {
        self.preview_mode
    }

    pub fn set_preview_mode(&mut self, enabled: bool) {
        if self.preview_mode != enabled {
            self.preview_mode = enabled;
            self.last_fingerprint = None;
        }
    }

    pub fn selected_widget(&self) -> Option<&str> {
        self.selected_widget.as_deref()
    }

    pub fn active_guides(&self) -> &[AlignmentGuide] {
        &self.active_guides
    }

    pub fn status_notice(&self) -> Option<&str> {
        self.status_notice.as_deref()
    }

    #[inline]
    pub const fn render_count(&self) -> u64 {
        self.render_count
    }

    #[inline]
    pub const fn skipped_render_count(&self) -> u64 {
        self.skipped_render_count
    }

    #[inline]
    pub const fn layout_cache(&self) -> &HudLayoutCache {
        &self.layout_cache
    }

    /// Handles left mouse button press at logical `(x, y)`.
    pub fn on_mouse_down(
        &mut self,
        x: i32,
        y: i32,
        mgr: &mut HudLayoutManager,
        viewport: ViewportMetrics,
    ) -> EditorEvent {
        if !self.open {
            return EditorEvent::None;
        }
        self.cursor_x = x;
        self.cursor_y = y;

        // 1. Check toolbar / inspector buttons first.
        if let Some(btn) = self.hit_toolbar(x, y) {
            return self.activate_toolbar_button(btn, mgr);
        }

        // 2. Refresh layout cache for current editor context.
        let ctx = HudContext {
            editor_open: true,
            preview_mode: self.preview_mode,
            ..HudContext::default()
        };
        self.layout_cache.update_if_dirty(mgr, viewport, ctx);

        // 3. Check resize handles on currently selected widget first.
        if let Some(ref sel_id) = self.selected_widget.clone()
            && let Some(rw) = self.layout_cache.get(mgr, sel_id)
            && !rw.locked
            && mgr.spec_by_index(rw.spec_idx).resizable
            && let Some(edge) = hit_resize_handle(rw.rect, x, y)
        {
            self.drag = Some(DragSession {
                widget_id: sel_id.clone(),
                start_x: x,
                start_y: y,
                initial_rect: rw.rect,
                kind: DragKind::Resize {
                    edge,
                    origin_rect: rw.rect,
                },
            });
            self.last_fingerprint = None;
            return EditorEvent::Selected(sel_id.clone());
        }

        // 4. Hit test widgets (reverse order so top-most drawn widget wins).
        for rw in self.layout_cache.resolved().iter().rev() {
            if rw.rect.contains(x, y) {
                let id = mgr.spec_by_index(rw.spec_idx).id.clone();
                self.selected_widget = Some(id.clone());
                if !rw.locked {
                    let edge = if mgr.spec_by_index(rw.spec_idx).resizable {
                        hit_resize_handle(rw.rect, x, y)
                    } else {
                        None
                    };
                    let kind = match edge {
                        Some(e) => DragKind::Resize {
                            edge: e,
                            origin_rect: rw.rect,
                        },
                        None => DragKind::Move {
                            offset_x: x - rw.rect.x,
                            offset_y: y - rw.rect.y,
                        },
                    };
                    self.drag = Some(DragSession {
                        widget_id: id.clone(),
                        start_x: x,
                        start_y: y,
                        initial_rect: rw.rect,
                        kind,
                    });
                }
                self.last_fingerprint = None;
                return EditorEvent::Selected(id);
            }
        }

        self.selected_widget = None;
        self.drag = None;
        self.active_guides.clear();
        self.last_fingerprint = None;
        EditorEvent::None
    }

    /// Handles mouse movement at logical `(x, y)` (hold `alt_held = true` to bypass snap).
    /// Returns `true` when widget geometry or hover state changed.
    pub fn on_mouse_move(
        &mut self,
        x: i32,
        y: i32,
        alt_held: bool,
        mgr: &mut HudLayoutManager,
        viewport: ViewportMetrics,
    ) -> bool {
        if !self.open {
            return false;
        }
        let moved = self.cursor_x != x || self.cursor_y != y;
        self.cursor_x = x;
        self.cursor_y = y;

        if let Some(drag) = self.drag.clone() {
            match drag.kind {
                DragKind::Move { offset_x, offset_y } => {
                    let proposed = HudRect::new(
                        x - offset_x,
                        y - offset_y,
                        drag.initial_rect.w,
                        drag.initial_rect.h,
                    );
                    let snapped = mgr.snap_and_clamp_rect(
                        &drag.widget_id,
                        proposed,
                        viewport,
                        alt_held,
                        &mut self.active_guides,
                    );
                    let _ = mgr.set_widget_rect(&drag.widget_id, snapped, viewport);
                }
                DragKind::Resize { edge, origin_rect } => {
                    let dx = x - drag.start_x;
                    let dy = y - drag.start_y;
                    let _ = mgr.resize_widget(
                        &drag.widget_id,
                        origin_rect,
                        edge,
                        dx,
                        dy,
                        viewport,
                        alt_held,
                        &mut self.active_guides,
                    );
                }
            }
            self.last_fingerprint = None;
            return true;
        }

        let ctx = HudContext {
            editor_open: true,
            preview_mode: self.preview_mode,
            ..HudContext::default()
        };
        self.layout_cache.update_if_dirty(mgr, viewport, ctx);
        let next_btn = self.hit_toolbar(x, y);
        let btn_changed = self.hovered_toolbar_btn != next_btn;
        self.hovered_toolbar_btn = next_btn;

        let next_hover = if next_btn.is_some() {
            None
        } else {
            self.layout_cache
                .resolved()
                .iter()
                .rev()
                .find(|rw| rw.rect.contains(x, y))
                .map(|rw| mgr.spec_by_index(rw.spec_idx).id.clone())
        };
        if self.hovered_widget != next_hover || btn_changed {
            self.hovered_widget = next_hover;
            self.last_fingerprint = None;
            return true;
        }
        let _ = moved;
        false
    }

    /// Finishes an active drag/resize session. Returns `true` if a drag was active.
    pub fn on_mouse_up(&mut self, mgr: &mut HudLayoutManager) -> bool {
        if self.drag.take().is_some() {
            self.active_guides.clear();
            if let Err(err) = mgr.save() {
                self.status_notice = Some(format!("Auto-save failed: {err}"));
            }
            self.last_fingerprint = None;
            return true;
        }
        false
    }

    /// Keyboard navigation & shortcuts while editor is open:
    /// - Arrow keys nudge selected widget (`1px` with Shift, `grid_size` otherwise)
    /// - `Esc` cancels active drag (restoring initial rect) or closes editor
    /// - `G` toggles grid overlay, `P` toggles live preview, `V` toggles selected visibility,
    ///   `R` resets selected widget
    pub fn on_key_down(
        &mut self,
        vk: u32,
        shift_held: bool,
        mgr: &mut HudLayoutManager,
        viewport: ViewportMetrics,
    ) -> EditorEvent {
        if !self.open {
            return EditorEvent::None;
        }
        match vk {
            VK_ESCAPE => {
                if let Some(drag) = self.drag.take() {
                    let _ = mgr.set_widget_rect(&drag.widget_id, drag.initial_rect, viewport);
                    self.active_guides.clear();
                    self.last_fingerprint = None;
                    return EditorEvent::LayoutChanged;
                }
                self.close();
                EditorEvent::Closed
            }
            VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN => {
                let Some(ref sel_id) = self.selected_widget else {
                    return EditorEvent::None;
                };
                let ctx = HudContext {
                    editor_open: true,
                    preview_mode: self.preview_mode,
                    ..HudContext::default()
                };
                self.layout_cache.update_if_dirty(mgr, viewport, ctx);
                let Some(rw) = self.layout_cache.get(mgr, sel_id) else {
                    return EditorEvent::None;
                };
                if rw.locked {
                    return EditorEvent::None;
                }
                let step = if shift_held {
                    1
                } else {
                    mgr.effective_profile().grid_size.max(4)
                };
                let (dx, dy) = match vk {
                    VK_LEFT => (-step, 0),
                    VK_RIGHT => (step, 0),
                    VK_UP => (0, -step),
                    _ => (0, step),
                };
                let next = HudRect::new(rw.rect.x + dx, rw.rect.y + dy, rw.rect.w, rw.rect.h);
                let _ = mgr.set_widget_rect(sel_id, next, viewport);
                self.last_fingerprint = None;
                EditorEvent::LayoutChanged
            }
            VK_G => {
                self.show_grid = !self.show_grid;
                self.last_fingerprint = None;
                EditorEvent::LayoutChanged
            }
            VK_P => {
                self.preview_mode = !self.preview_mode;
                self.last_fingerprint = None;
                EditorEvent::LayoutChanged
            }
            VK_V => {
                if let Some(ref sel_id) = self.selected_widget
                    && let Some(spec) = mgr.spec(sel_id).cloned()
                {
                    let cur = mgr.placement_for(&spec).visible;
                    let _ = mgr.set_widget_visibility(sel_id, !cur);
                    self.last_fingerprint = None;
                    return EditorEvent::LayoutChanged;
                }
                EditorEvent::None
            }
            VK_R => {
                if let Some(ref sel_id) = self.selected_widget {
                    let _ = mgr.reset_widget_to_default(sel_id);
                    self.last_fingerprint = None;
                    return EditorEvent::LayoutChanged;
                }
                EditorEvent::None
            }
            _ => EditorEvent::None,
        }
    }

    fn hit_toolbar(&self, x: i32, y: i32) -> Option<ToolbarButton> {
        self.toolbar_hits
            .iter()
            .find(|(rect, _)| rect.contains(x, y))
            .map(|(_, btn)| *btn)
    }

    fn activate_toolbar_button(
        &mut self,
        btn: ToolbarButton,
        mgr: &mut HudLayoutManager,
    ) -> EditorEvent {
        self.last_fingerprint = None;
        match btn {
            ToolbarButton::CycleProfile => {
                let profiles = mgr.list_profiles();
                if profiles.len() > 1 {
                    let cur = mgr.effective_profile_name().to_owned();
                    let idx = profiles.iter().position(|p| p == &cur).unwrap_or(0);
                    let next = &profiles[(idx + 1) % profiles.len()];
                    let _ = mgr.select_profile(next);
                    if let Some(srv) = mgr.active_server().map(str::to_owned)
                        && mgr.server_binding_for(&srv).is_some()
                    {
                        let _ = mgr.bind_server_profile(&srv, next);
                    }
                }
                EditorEvent::LayoutChanged
            }
            ToolbarButton::ToggleServerBind => {
                if let Some(srv) = mgr.active_server().map(str::to_owned) {
                    if mgr.server_binding_for(&srv).is_some() {
                        mgr.unbind_server_profile(&srv);
                        self.status_notice = Some("Per-server layout unbound".to_owned());
                    } else {
                        let prof = mgr.effective_profile_name().to_owned();
                        let _ = mgr.bind_server_profile(&srv, &prof);
                        self.status_notice = Some(format!("Bound server to '{prof}'"));
                    }
                    EditorEvent::LayoutChanged
                } else {
                    self.status_notice = Some("Connect to a server to bind layout".to_owned());
                    EditorEvent::None
                }
            }
            ToolbarButton::ToggleGrid => {
                self.show_grid = !self.show_grid;
                EditorEvent::LayoutChanged
            }
            ToolbarButton::ToggleSnap => {
                let p = mgr.effective_profile();
                mgr.set_grid_options(p.grid_size, !p.snap_to_grid, p.snap_to_guides);
                EditorEvent::LayoutChanged
            }
            ToolbarButton::ToggleUltrawideBand => {
                let mut sa = mgr.effective_profile().safe_area;
                sa.ultrawide_center_band = !sa.ultrawide_center_band;
                mgr.set_safe_area(sa);
                EditorEvent::LayoutChanged
            }
            ToolbarButton::TogglePreview => {
                self.preview_mode = !self.preview_mode;
                EditorEvent::LayoutChanged
            }
            ToolbarButton::ResetAll => {
                mgr.reset_active_layout_to_defaults();
                self.status_notice = Some("Active layout reset to defaults".to_owned());
                EditorEvent::LayoutChanged
            }
            ToolbarButton::SaveAndClose => match mgr.save() {
                Ok(()) => {
                    self.status_notice = Some("Layout saved".to_owned());
                    self.close();
                    EditorEvent::Saved
                }
                Err(err) => {
                    let msg = format!("Save failed: {err}");
                    self.status_notice = Some(msg.clone());
                    self.last_fingerprint = None;
                    EditorEvent::SaveFailed(msg)
                }
            },
            ToolbarButton::CloseOnly => {
                self.close();
                EditorEvent::Closed
            }
            ToolbarButton::ToggleSelectedVisible => {
                if let Some(ref id) = self.selected_widget
                    && let Some(spec) = mgr.spec(id).cloned()
                {
                    let vis = mgr.placement_for(&spec).visible;
                    let _ = mgr.set_widget_visibility(id, !vis);
                    return EditorEvent::LayoutChanged;
                }
                EditorEvent::None
            }
            ToolbarButton::OpacityDown => {
                if let Some(ref id) = self.selected_widget
                    && let Some(spec) = mgr.spec(id).cloned()
                {
                    let op = (mgr.placement_for(&spec).opacity - 0.10)
                        .clamp(MIN_WIDGET_OPACITY, MAX_WIDGET_OPACITY);
                    let _ = mgr.set_widget_opacity(id, op);
                    return EditorEvent::LayoutChanged;
                }
                EditorEvent::None
            }
            ToolbarButton::OpacityUp => {
                if let Some(ref id) = self.selected_widget
                    && let Some(spec) = mgr.spec(id).cloned()
                {
                    let op = (mgr.placement_for(&spec).opacity + 0.10)
                        .clamp(MIN_WIDGET_OPACITY, MAX_WIDGET_OPACITY);
                    let _ = mgr.set_widget_opacity(id, op);
                    return EditorEvent::LayoutChanged;
                }
                EditorEvent::None
            }
            ToolbarButton::ToggleSelectedLock => {
                if let Some(ref id) = self.selected_widget
                    && let Some(spec) = mgr.spec(id).cloned()
                {
                    let locked = mgr.placement_for(&spec).locked;
                    let _ = mgr.set_widget_locked(id, !locked);
                    return EditorEvent::LayoutChanged;
                }
                EditorEvent::None
            }
            ToolbarButton::ResetSelected => {
                if let Some(ref id) = self.selected_widget {
                    let _ = mgr.reset_widget_to_default(id);
                    return EditorEvent::LayoutChanged;
                }
                EditorEvent::None
            }
        }
    }

    /// Dirty-flag guarded render: computes a zero-allocation fingerprint and skips redraw + GPU
    /// texture upload whenever nothing changed since the previous frame.
    pub fn render_if_dirty(
        &mut self,
        canvas: &mut OverlayCanvas,
        mgr: &HudLayoutManager,
        hud: &InWorldHudSnapshot,
        ctx: HudContext,
        force: bool,
    ) -> bool {
        let viewport = ViewportMetrics::from_physical(canvas.phys_width, canvas.phys_height);
        let fp = self.compute_fingerprint(viewport, mgr, hud, ctx);
        if !force && self.last_fingerprint == Some(fp) {
            self.skipped_render_count = self.skipped_render_count.saturating_add(1);
            return false;
        }
        self.render(canvas, mgr, hud, ctx);
        self.last_fingerprint = Some(fp);
        self.render_count = self.render_count.saturating_add(1);
        true
    }

    /// Computes the deterministic dirty-flag fingerprint for the HUD Editor overlay.
    pub fn compute_fingerprint(
        &self,
        vp: ViewportMetrics,
        mgr: &HudLayoutManager,
        hud: &InWorldHudSnapshot,
        ctx: HudContext,
    ) -> u64 {
        let mut h = FnvHash::new();
        h.u32(vp.phys_width);
        h.u32(vp.phys_height);
        h.u64(mgr.revision());
        h.bool(self.open);
        h.bool(self.preview_mode);
        h.bool(self.show_grid);
        h.bool(self.show_safe_area);
        h.bool(ctx.game_paused);
        h.bool(ctx.creator_open);
        h.bool(ctx.chat_open);
        h.bool(ctx.scoreboard_open);
        h.bool(ctx.editor_open);
        h.bool(ctx.preview_mode);
        h.bool(ctx.idle);
        if let Some(ref s) = self.selected_widget {
            h.str(s);
        }
        if let Some(ref s) = self.hovered_widget {
            h.str(s);
        }
        h.u8(self.hovered_toolbar_btn.map_or(255, |b| b as u8));
        h.bool(self.drag.is_some());
        h.usize(self.active_guides.len());
        for g in &self.active_guides {
            h.u8(matches!(g.axis, GuideAxis::Vertical) as u8);
            h.i32(g.pos);
            h.i32(g.start);
            h.i32(g.end);
            h.bool(g.is_center);
        }
        if let Some(ref notice) = self.status_notice {
            h.str(notice);
        }
        // Include live HUD values shown in preview/gameplay widgets.
        h.u64(hud.cash.unwrap_or(-1) as u64);
        h.u64(hud.bank.unwrap_or(-1) as u64);
        h.bool(hud.voice_enabled);
        h.bool(hud.voice_ptt);
        h.u8(hud.voice_range as u8);
        h.i32(hud.local_health.map_or(-1, |v| (v * 10.0).round() as i32));
        h.i32(hud.local_armor.map_or(-1, |v| (v * 10.0).round() as i32));
        h.u32(hud.rtt_ms);
        h.u32(hud.fps);
        h.usize(hud.player_count);
        h.str(&hud.server_name);
        h.finish()
    }

    /// Renders either the full interactive HUD Layout Editor (when `open`) or live customized HUD
    /// widgets directly onto `canvas`.
    pub fn render(
        &mut self,
        canvas: &mut OverlayCanvas,
        mgr: &HudLayoutManager,
        hud: &InWorldHudSnapshot,
        mut ctx: HudContext,
    ) {
        let viewport = ViewportMetrics::from_physical(canvas.phys_width, canvas.phys_height);
        ctx.editor_open = self.open;
        ctx.preview_mode = self.preview_mode;
        self.layout_cache.update_if_dirty(mgr, viewport, ctx);

        if !self.open {
            self.render_live_hud_widgets(canvas, mgr, hud, ctx);
            return;
        }

        let w = canvas.width as i32;
        let h = canvas.height as i32;
        canvas.clear(COL_TRANSPARENT);
        canvas.fill_rect(0, 0, w, h, COL_EDITOR_BACKDROP);

        let profile = mgr.effective_profile();
        let safe = viewport.safe_area_rect(profile.safe_area);

        // 1. Optional snap grid inside safe area.
        if self.show_grid && profile.grid_size >= 4 {
            let step = (profile.grid_size * 2).max(16);
            let mut gx = safe.x;
            while gx <= safe.right() {
                canvas.fill_rect(gx, safe.y, 1, safe.h, COL_GRID_LINE);
                gx += step;
            }
            let mut gy = safe.y;
            while gy <= safe.bottom() {
                canvas.fill_rect(safe.x, gy, safe.w, 1, COL_GRID_LINE);
                gy += step;
            }
        }

        // 2. Safe-area boundary frame.
        if self.show_safe_area {
            canvas.stroke_rect(safe.x, safe.y, safe.w, safe.h, 1, COL_SAFE_BORDER);
            let label = if profile.safe_area.ultrawide_center_band {
                "SAFE AREA (16:9 CENTER BAND)"
            } else {
                "SAFE AREA"
            };
            canvas.draw_text_styled(
                safe.x + 6,
                safe.bottom() - 18,
                label,
                OverlayFont::SegoeUi,
                11,
                700,
                COL_SAFE_BORDER,
            );
        }

        // 3. Render every widget frame (with real live HUD content when preview_mode is active).
        for rw in self.layout_cache.resolved() {
            let spec = mgr.spec_by_index(rw.spec_idx);
            let is_selected = self.selected_widget.as_deref() == Some(spec.id.as_str());
            let is_hovered = self.hovered_widget.as_deref() == Some(spec.id.as_str());

            if rw.visible && self.preview_mode {
                draw_widget_content(canvas, spec.id.as_str(), &spec.label, rw, hud, ctx, true);
            } else {
                let bg = if rw.visible {
                    apply_opacity(COL_TOOLBAR_SURFACE, rw.opacity)
                } else {
                    COL_WIDGET_HIDDEN_BG
                };
                canvas.fill_rect(rw.rect.x, rw.rect.y, rw.rect.w, rw.rect.h, bg);
            }

            let border_col = if is_selected {
                COL_ACCENT_BLUE
            } else if rw.collided {
                COL_WIDGET_COLLIDED
            } else if is_hovered {
                COL_TEXT_CRISP
            } else {
                COL_BORDER
            };
            canvas.stroke_rect(
                rw.rect.x,
                rw.rect.y,
                rw.rect.w,
                rw.rect.h,
                if is_selected { 2 } else { 1 },
                border_col,
            );

            // Crisp micro-tag showing widget label, opacity%, and hidden/locked badges.
            let mut tag = format!("{} ({}%)", spec.label, (rw.opacity * 100.0).round() as i32);
            if !rw.visible {
                tag.push_str(" [HIDDEN]");
            }
            if rw.locked {
                tag.push_str(" [LOCK]");
            }
            let tag_y = (rw.rect.y - 16).max(TOOLBAR_HEIGHT + 2);
            let (tw, _) = OverlayCanvas::measure_text(&tag, OverlayFont::SegoeUi, 11, 700);
            let tag_w = (tw + 10).min(rw.rect.w.max(120));
            canvas.fill_rect(rw.rect.x, tag_y, tag_w, 15, COL_TOOLBAR_BG);
            canvas.stroke_rect(rw.rect.x, tag_y, tag_w, 15, 1, border_col);
            canvas.draw_text_clipped(
                rw.rect.x + 5,
                tag_y + 2,
                tag_w - 8,
                &tag,
                OverlayFont::SegoeUi,
                11,
                700,
                if is_selected {
                    COL_ACCENT_BLUE
                } else {
                    COL_TEXT_PRIMARY
                },
            );

            // 8 resize handles on selected resizable unlocked widget.
            if is_selected && spec.resizable && !rw.locked {
                draw_resize_handles(canvas, rw.rect);
            }
        }

        // 4. Smart alignment guide lines while dragging/resizing.
        for g in &self.active_guides {
            let col = if g.is_center {
                COL_GUIDE_CENTER
            } else {
                COL_GUIDE_EDGE
            };
            match g.axis {
                GuideAxis::Vertical => {
                    canvas.fill_rect(g.pos, g.start, 1, (g.end - g.start).max(1), col);
                }
                GuideAxis::Horizontal => {
                    canvas.fill_rect(g.start, g.pos, (g.end - g.start).max(1), 1, col);
                }
            }
        }

        // 5. Flat top toolbar & selected-widget inspector strip.
        self.render_toolbar(canvas, mgr);
    }

    /// Renders only non-core (resource-registered) live HUD widgets during normal gameplay,
    /// avoiding double-drawing built-in widgets owned directly by `StandaloneOverlayUi`.
    pub fn render_live_resource_widgets(
        &mut self,
        canvas: &mut OverlayCanvas,
        mgr: &HudLayoutManager,
        hud: &InWorldHudSnapshot,
        ctx: HudContext,
    ) {
        if !mgr.specs().iter().any(|s| s.resource != "core") {
            return;
        }
        let viewport = ViewportMetrics::from_physical(canvas.phys_width, canvas.phys_height);
        self.layout_cache.update_if_dirty(mgr, viewport, ctx);
        for rw in self.layout_cache.resolved() {
            if !rw.visible || rw.collapsed {
                continue;
            }
            let spec = mgr.spec_by_index(rw.spec_idx);
            if spec.resource == "core" {
                continue;
            }
            draw_widget_content(canvas, spec.id.as_str(), &spec.label, rw, hud, ctx, false);
        }
    }

    /// Renders live customized HUD widgets during normal gameplay (outside editor mode).
    pub fn render_live_hud_widgets(
        &mut self,
        canvas: &mut OverlayCanvas,
        mgr: &HudLayoutManager,
        hud: &InWorldHudSnapshot,
        ctx: HudContext,
    ) {
        let viewport = ViewportMetrics::from_physical(canvas.phys_width, canvas.phys_height);
        self.layout_cache.update_if_dirty(mgr, viewport, ctx);
        for rw in self.layout_cache.resolved() {
            if !rw.visible || rw.collapsed {
                continue;
            }
            let spec = mgr.spec_by_index(rw.spec_idx);
            draw_widget_content(canvas, spec.id.as_str(), &spec.label, rw, hud, ctx, false);
        }
    }

    fn render_toolbar(&mut self, canvas: &mut OverlayCanvas, mgr: &HudLayoutManager) {
        self.toolbar_hits.clear();
        let w = canvas.width as i32;
        let profile = mgr.effective_profile();

        canvas.fill_rect(0, 0, w, TOOLBAR_HEIGHT, COL_TOOLBAR_BG);
        canvas.fill_rect(0, TOOLBAR_HEIGHT - 1, w, 1, COL_BORDER);
        canvas.draw_text_styled(
            14,
            13,
            "HUD LAYOUT EDITOR",
            OverlayFont::SegoeUi,
            14,
            700,
            COL_TEXT_CRISP,
        );

        // Right-aligned Save & Close controls (computed first so left strip never overlaps at 720p).
        let close_w = 64;
        let save_w = 100;
        let close_rect = HitRect::new(w - close_w - 12, 8, close_w, 28);
        let save_rect = HitRect::new(close_rect.x - save_w - 8, 8, save_w, 28);
        let max_left_x = save_rect.x - 8;

        let mut x = 180;
        let prof_label = format!("Profile: {}", mgr.effective_profile_name());
        x = self.push_button_clamped(
            canvas,
            x,
            8,
            max_left_x,
            &prof_label,
            false,
            ToolbarButton::CycleProfile,
        );

        let srv_bound = mgr
            .active_server()
            .and_then(|s| mgr.server_binding_for(s))
            .is_some();
        let srv_label = if srv_bound {
            "Server: ON"
        } else {
            "Server: OFF"
        };
        x = self.push_button_clamped(
            canvas,
            x,
            8,
            max_left_x,
            srv_label,
            srv_bound,
            ToolbarButton::ToggleServerBind,
        );

        x = self.push_button_clamped(
            canvas,
            x,
            8,
            max_left_x,
            if self.show_grid { "Grid: ON" } else { "Grid: OFF" },
            self.show_grid,
            ToolbarButton::ToggleGrid,
        );
        x = self.push_button_clamped(
            canvas,
            x,
            8,
            max_left_x,
            if profile.snap_to_grid {
                "Snap: ON"
            } else {
                "Snap: OFF"
            },
            profile.snap_to_grid,
            ToolbarButton::ToggleSnap,
        );
        x = self.push_button_clamped(
            canvas,
            x,
            8,
            max_left_x,
            if profile.safe_area.ultrawide_center_band {
                "16:9: ON"
            } else {
                "16:9: OFF"
            },
            profile.safe_area.ultrawide_center_band,
            ToolbarButton::ToggleUltrawideBand,
        );
        x = self.push_button_clamped(
            canvas,
            x,
            8,
            max_left_x,
            if self.preview_mode {
                "Preview: ON"
            } else {
                "Wireframe"
            },
            self.preview_mode,
            ToolbarButton::TogglePreview,
        );
        let _ = self.push_button_clamped(
            canvas,
            x,
            8,
            max_left_x,
            "Reset All",
            false,
            ToolbarButton::ResetAll,
        );

        self.draw_cta_button(
            canvas,
            save_rect,
            "Save & Close",
            COL_ACCENT_GREEN,
            ToolbarButton::SaveAndClose,
        );
        self.draw_cta_button(
            canvas,
            close_rect,
            "Close",
            COL_TOOLBAR_SURFACE,
            ToolbarButton::CloseOnly,
        );

        // Second strip: selected widget inspector controls + live status notice.
        let iy = TOOLBAR_HEIGHT;
        let has_selection = self.selected_widget.as_deref().and_then(|id| mgr.spec(id)).is_some();
        if has_selection || self.status_notice.is_some() {
            canvas.fill_rect(0, iy, w, INSPECTOR_HEIGHT, COL_BG_SIDEBAR);
            canvas.fill_rect(0, iy + INSPECTOR_HEIGHT - 1, w, 1, COL_BORDER);
        }
        if let Some(ref sel_id) = self.selected_widget.clone()
            && let Some(spec) = mgr.spec(sel_id)
        {
            let pl = mgr.placement_for(spec);
            let title = format!("Selected: {} ({})", spec.label, spec.id);
            canvas.draw_text_clipped(
                14,
                iy + 11,
                320,
                &title,
                OverlayFont::SegoeUi,
                13,
                600,
                COL_ACCENT_BLUE,
            );
            let mut ix = 344;
            ix = self.push_button(
                canvas,
                ix,
                iy + 5,
                if pl.visible { "Visible" } else { "Hidden" },
                pl.visible,
                ToolbarButton::ToggleSelectedVisible,
            );
            ix = self.push_button(canvas, ix, iy + 5, "Opacity -", false, ToolbarButton::OpacityDown);
            let op_text = format!("{}%", (pl.opacity * 100.0).round() as i32);
            canvas.draw_text_styled(
                ix + 2,
                iy + 11,
                &op_text,
                OverlayFont::Consolas,
                13,
                700,
                COL_TEXT_PRIMARY,
            );
            ix += 46;
            ix = self.push_button(canvas, ix, iy + 5, "Opacity +", false, ToolbarButton::OpacityUp);
            ix = self.push_button(
                canvas,
                ix,
                iy + 5,
                if pl.locked { "Locked" } else { "Unlocked" },
                pl.locked,
                ToolbarButton::ToggleSelectedLock,
            );
            let _ = self.push_button(
                canvas,
                ix,
                iy + 5,
                "Reset Widget",
                false,
                ToolbarButton::ResetSelected,
            );
        }
        if let Some(ref notice) = self.status_notice {
            let (nw, nh) = OverlayCanvas::measure_text(notice, OverlayFont::SegoeUi, 12, 600);
            let pill_w = (nw + 20).clamp(120, (w / 2).max(160));
            let pill_x = (w - pill_w - 12).max(12);
            let pill_y = iy + 6;
            canvas.fill_rect(pill_x, pill_y, pill_w, 26, COL_TOOLBAR_BG);
            canvas.stroke_rect(pill_x, pill_y, pill_w, 26, 1, COL_ACCENT_BLUE);
            canvas.draw_text_clipped(
                pill_x + 10,
                pill_y + (26 - nh) / 2,
                pill_w - 20,
                notice,
                OverlayFont::SegoeUi,
                12,
                600,
                COL_TEXT_PRIMARY,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_button_clamped(
        &mut self,
        canvas: &mut OverlayCanvas,
        x: i32,
        y: i32,
        max_x: i32,
        label: &str,
        active: bool,
        action: ToolbarButton,
    ) -> i32 {
        let (tw, _) = OverlayCanvas::measure_text(label, OverlayFont::SegoeUi, 12, 600);
        let bw = (tw + 16).max(58);
        if x + bw > max_x {
            return x;
        }
        self.push_button(canvas, x, y, label, active, action)
    }

    fn push_button(
        &mut self,
        canvas: &mut OverlayCanvas,
        x: i32,
        y: i32,
        label: &str,
        active: bool,
        action: ToolbarButton,
    ) -> i32 {
        let (tw, th) = OverlayCanvas::measure_text(label, OverlayFont::SegoeUi, 12, 600);
        let bw = (tw + 18).max(64);
        let bh = 28;
        let rect = HitRect::new(x, y, bw, bh);
        let hovered = rect.contains(self.cursor_x, self.cursor_y);
        let bg = if hovered {
            COL_TOOLBAR_HOVER
        } else if active {
            COL_PILL_ACTIVE_BG
        } else {
            COL_TOOLBAR_SURFACE
        };
        let border = if active { COL_ACCENT_BLUE } else { COL_BORDER };
        canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, bg);
        canvas.stroke_rect(rect.x, rect.y, rect.w, rect.h, 1, border);
        canvas.draw_text_styled(
            rect.x + 9,
            rect.y + (bh - th) / 2,
            label,
            OverlayFont::SegoeUi,
            12,
            600,
            COL_TEXT_PRIMARY,
        );
        self.toolbar_hits.push((rect, action));
        x + bw + 8
    }

    fn draw_cta_button(
        &mut self,
        canvas: &mut OverlayCanvas,
        rect: HitRect,
        label: &str,
        bg: [u8; 4],
        action: ToolbarButton,
    ) {
        let hovered = rect.contains(self.cursor_x, self.cursor_y);
        let fill = if hovered && bg == COL_ACCENT_GREEN {
            COL_ACCENT_GREEN_HOVER
        } else if hovered {
            COL_TOOLBAR_HOVER
        } else {
            bg
        };
        canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, fill);
        canvas.stroke_rect(rect.x, rect.y, rect.w, rect.h, 1, COL_BORDER);
        let (tw, th) = OverlayCanvas::measure_text(label, OverlayFont::SegoeUi, 12, 700);
        canvas.draw_text_styled(
            rect.x + (rect.w - tw) / 2,
            rect.y + (rect.h - th) / 2,
            label,
            OverlayFont::SegoeUi,
            12,
            700,
            COL_TEXT_CRISP,
        );
        self.toolbar_hits.push((rect, action));
    }
}

// ---- Widget drawing & resize handle helpers ----

fn apply_opacity(mut col: [u8; 4], opacity: f32) -> [u8; 4] {
    let a = ((f32::from(col[3]) * opacity.clamp(MIN_WIDGET_OPACITY, MAX_WIDGET_OPACITY)).round())
        .clamp(0.0, 255.0) as u8;
    col[3] = a;
    col
}

fn draw_widget_content(
    canvas: &mut OverlayCanvas,
    id: &str,
    label: &str,
    rw: &ResolvedWidget,
    hud: &InWorldHudSnapshot,
    ctx: HudContext,
    is_editor_preview: bool,
) {
    // Live gameplay mode: NEVER draw fake chrome or inactive overlays (PRODUCT.md zero-fake-chrome).
    if !is_editor_preview {
        match id {
            // Cash/bank lives only in the pause menu; never draw it in the live HUD.
            WIDGET_CASH_BANK => return,
            WIDGET_WEAPON_AMMO if hud.held_weapon_name.is_none() => return,
            WIDGET_VOICE if !hud.voice_enabled => return,
            WIDGET_HEALTH_ARMOR if !hud.local_health.is_some_and(f32::is_finite) => return,
            WIDGET_SCOREBOARD if !ctx.scoreboard_open => return,
            // Chat, Help, Toasts, and dev/minimap panels are owned by their live runtime renderers
            // using the resolved HudRect — never paint static placeholder chrome in live gameplay.
            WIDGET_CHAT
            | WIDGET_TOASTS
            | WIDGET_HELP_TEXT
            | WIDGET_NETGRAPH
            | WIDGET_DEVHUD
            | WIDGET_RESMON
            | WIDGET_MINIMAP => return,
            _ => {}
        }
    }

    let r = rw.rect;
    let op = rw.opacity;
    let surface = apply_opacity(COL_BG_SURFACE, op);
    let row_alt = apply_opacity(COL_BG_ROW_ALT, op);
    let border = apply_opacity(COL_BORDER, op);
    let txt_primary = apply_opacity(COL_TEXT_PRIMARY, op);
    let txt_muted = apply_opacity(COL_TEXT_MUTED, op);
    let ok_col = apply_opacity(COL_STATUS_ONLINE, op);
    let blue_col = apply_opacity(COL_ACCENT_BLUE, op);

    canvas.fill_rect(r.x, r.y, r.w, r.h, surface);
    canvas.stroke_rect(r.x, r.y, r.w, r.h, 1, border);

    match id {
        WIDGET_WEAPON_AMMO => {
            let name = hud
                .held_weapon_name
                .as_deref()
                .unwrap_or(if is_editor_preview { "KALINGA .50" } else { "" });
            let clip = hud
                .held_weapon_clip
                .or(if is_editor_preview { Some(12) } else { None });
            let reserve = hud
                .held_weapon_reserve
                .or(if is_editor_preview { Some(48) } else { None });
            super::draw_weapon_ammo_content(canvas, r, name, clip, reserve, op);
        }
        WIDGET_VOICE => {
            let dot = if hud.voice_ptt { ok_col } else { txt_muted };
            canvas.fill_rect(r.x + 10, r.y + (r.h - 8) / 2, 8, 8, dot);
            let state = if hud.voice_ptt {
                "Talking"
            } else if hud.voice_enabled {
                "Ready"
            } else {
                "Off"
            };
            canvas.draw_text_clipped(
                r.x + 26,
                r.y + (r.h - 14) / 2,
                r.w - 34,
                &format!("Voice [N]: {state}"),
                OverlayFont::SegoeUi,
                13,
                600,
                txt_primary,
            );
        }
        WIDGET_HEALTH_ARMOR => {
            let hp = hud
                .local_health
                .filter(|v| v.is_finite())
                .unwrap_or(0.0)
                .clamp(0.0, 100.0);
            let ap = hud.local_armor.filter(|v| v.is_finite() && *v > 0.0);
            let track_w = (r.w - 64).max(20);
            canvas.draw_text_styled(
                r.x + 10,
                r.y + 5,
                "HP",
                OverlayFont::SegoeUi,
                11,
                700,
                txt_muted,
            );
            canvas.fill_rect(r.x + 36, r.y + 8, track_w, 6, row_alt);
            let hp_w = ((track_w as f32) * (hp / 100.0)).round() as i32;
            if hp_w > 0 {
                canvas.fill_rect(r.x + 36, r.y + 8, hp_w.min(track_w), 6, ok_col);
            }
            if r.h >= 28
                && let Some(armor_val) = ap
            {
                canvas.fill_rect(r.x + 36, r.y + 18, track_w, 4, row_alt);
                let ap_w = ((track_w as f32) * (armor_val.clamp(0.0, 100.0) / 100.0)).round() as i32;
                if ap_w > 0 {
                    canvas.fill_rect(r.x + 36, r.y + 18, ap_w.min(track_w), 4, blue_col);
                }
            }
        }
        WIDGET_CHAT => {
            canvas.draw_text_clipped(
                r.x + 10,
                r.y + 8,
                r.w - 20,
                "Chat Feed (Preview)",
                OverlayFont::SegoeUi,
                13,
                400,
                txt_primary,
            );
            canvas.fill_rect(r.x + 8, r.bottom() - 32, r.w - 16, 24, row_alt);
            canvas.stroke_rect(r.x + 8, r.bottom() - 32, r.w - 16, 24, 1, blue_col);
            canvas.draw_text_clipped(
                r.x + 14,
                r.bottom() - 27,
                r.w - 28,
                "> Press T to chat...",
                OverlayFont::SegoeUi,
                12,
                400,
                txt_muted,
            );
        }
        WIDGET_TOASTS => {
            canvas.fill_rect(r.x, r.y, 3, r.h, blue_col);
            canvas.draw_text_clipped(
                r.x + 12,
                r.y + 10,
                r.w - 20,
                "Notifications",
                OverlayFont::SegoeUi,
                13,
                700,
                txt_primary,
            );
            canvas.draw_text_clipped(
                r.x + 12,
                r.y + 30,
                r.w - 20,
                "Live alerts appear here.",
                OverlayFont::SegoeUi,
                12,
                400,
                txt_muted,
            );
        }
        WIDGET_HELP_TEXT => {
            canvas.draw_text_clipped(
                r.x + 12,
                r.y + (r.h - 14) / 2,
                r.w - 24,
                "Interaction Prompt (Preview)",
                OverlayFont::SegoeUi,
                13,
                600,
                txt_primary,
            );
        }
        WIDGET_SCOREBOARD => {
            let header = format!(
                "{} ({}/{}) {} ms",
                if hud.server_name.is_empty() {
                    "AmericasM Server"
                } else {
                    &hud.server_name
                },
                hud.player_count,
                hud.max_players,
                hud.rtt_ms
            );
            canvas.draw_text_clipped(
                r.x + 12,
                r.y + 10,
                r.w - 24,
                &header,
                OverlayFont::SegoeUi,
                14,
                700,
                txt_primary,
            );
            canvas.fill_rect(r.x, r.y + 34, r.w, 1, border);
            for (i, (pid, nick)) in hud.peers.iter().take(8).enumerate() {
                let ry = r.y + 42 + (i as i32) * 22;
                if ry + 20 > r.bottom() {
                    break;
                }
                canvas.draw_text_clipped(
                    r.x + 14,
                    ry,
                    r.w - 28,
                    &format!("#{pid}  {nick}"),
                    OverlayFont::SegoeUi,
                    13,
                    400,
                    txt_primary,
                );
            }
        }
        WIDGET_NETGRAPH => {
            let line = format!(
                "FPS {}  RTT {} ms  TICK {} Hz",
                hud.fps, hud.rtt_ms, hud.server_tick_hz
            );
            canvas.draw_text_clipped(
                r.x + 10,
                r.y + (r.h - 13) / 2,
                r.w - 20,
                &line,
                OverlayFont::Consolas,
                12,
                600,
                ok_col,
            );
        }
        WIDGET_DEVHUD | WIDGET_RESMON | WIDGET_MINIMAP => {
            canvas.draw_text_clipped(
                r.x + 10,
                r.y + 8,
                r.w - 20,
                label,
                OverlayFont::SegoeUi,
                13,
                700,
                txt_primary,
            );
        }
        _ => {
            canvas.fill_rect(r.x, r.y, 3, r.h, blue_col);
            canvas.draw_text_clipped(
                r.x + 10,
                r.y + 8,
                r.w - 20,
                label,
                OverlayFont::SegoeUi,
                13,
                700,
                txt_primary,
            );
            canvas.draw_text_clipped(
                r.x + 10,
                r.y + 26,
                r.w - 20,
                id,
                OverlayFont::Consolas,
                11,
                400,
                txt_muted,
            );
        }
    }
}

fn handle_points(rect: HudRect) -> [(ResizeEdge, i32, i32); 8] {
    [
        (ResizeEdge::NorthWest, rect.x, rect.y),
        (ResizeEdge::North, rect.center_x(), rect.y),
        (ResizeEdge::NorthEast, rect.right(), rect.y),
        (ResizeEdge::East, rect.right(), rect.center_y()),
        (ResizeEdge::SouthEast, rect.right(), rect.bottom()),
        (ResizeEdge::South, rect.center_x(), rect.bottom()),
        (ResizeEdge::SouthWest, rect.x, rect.bottom()),
        (ResizeEdge::West, rect.x, rect.center_y()),
    ]
}

fn hit_resize_handle(rect: HudRect, x: i32, y: i32) -> Option<ResizeEdge> {
    for (edge, hx, hy) in handle_points(rect) {
        if (x - hx).abs() <= HANDLE_HIT_PAD && (y - hy).abs() <= HANDLE_HIT_PAD {
            return Some(edge);
        }
    }
    None
}

fn draw_resize_handles(canvas: &mut OverlayCanvas, rect: HudRect) {
    for (_, hx, hy) in handle_points(rect) {
        let size = HANDLE_HALF * 2 + 1;
        canvas.fill_rect(hx - HANDLE_HALF, hy - HANDLE_HALF, size, size, COL_HANDLE_FILL);
        canvas.stroke_rect(hx - HANDLE_HALF, hy - HANDLE_HALF, size, size, 1, COL_ACCENT_BLUE);
    }
}

/// Zero-allocation FNV-1a 64-bit hasher for dirty-flag frame fingerprints.
struct FnvHash(u64);

impl FnvHash {
    const fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    #[inline]
    fn u8(&mut self, b: u8) {
        self.0 ^= u64::from(b);
        self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
    }

    #[inline]
    fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }

    #[inline]
    fn i32(&mut self, v: i32) {
        for b in v.to_le_bytes() {
            self.u8(b);
        }
    }

    #[inline]
    fn u32(&mut self, v: u32) {
        for b in v.to_le_bytes() {
            self.u8(b);
        }
    }

    #[inline]
    fn u64(&mut self, v: u64) {
        for b in v.to_le_bytes() {
            self.u8(b);
        }
    }

    #[inline]
    fn usize(&mut self, v: usize) {
        self.u64(v as u64);
    }

    #[inline]
    fn str(&mut self, s: &str) {
        self.usize(s.len());
        for &b in s.as_bytes() {
            self.u8(b);
        }
    }

    #[inline]
    const fn finish(self) -> u64 {
        self.0
    }
}
