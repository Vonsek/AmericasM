//! F03 Notification Center HUD integration: compact unread pill, priority-reserved live toast
//! stack, interactive Notification Inbox drawer, per-resource mute controls, and full keyboard,
//! mouse, and gamepad/controller support.
//!
//! Design #2 Flat Industrial compliance: solid fills (`#171A21`, `#1B222C`, `#232C39`, `#2A3545`),
//! crisp `1px` `#2E3A4B` borders, ZERO gradients, ZERO glow halos, and reusable scratch buffers for
//! zero per-frame steady-state heap allocations.

use std::fmt::Write as _;
use std::ops::Range;

use super::*;
use crate::notification_center::{
    InboxFilter, MAX_ACTIVE_TOASTS, MAX_NOTIFICATION_HISTORY, NotificationCategory,
    NotificationRequest, PushOutcome, ResourceNotificationMode, current_utc_secs,
};
use crate::pad_input::PadState;

// Standard GameInput button bitmasks (matches `crate::pad_input` layout).
pub const PAD_MENU: u32 = 0x0001;
pub const PAD_VIEW: u32 = 0x0002;
pub const PAD_A: u32 = 0x0004;
pub const PAD_B: u32 = 0x0008;
pub const PAD_X: u32 = 0x0010;
pub const PAD_Y: u32 = 0x0020;
pub const PAD_DPAD_UP: u32 = 0x0040;
pub const PAD_DPAD_DOWN: u32 = 0x0080;
pub const PAD_DPAD_LEFT: u32 = 0x0100;
pub const PAD_DPAD_RIGHT: u32 = 0x0200;
pub const PAD_LB: u32 = 0x0400;
pub const PAD_RB: u32 = 0x0800;

const STICK_DEADZONE: f32 = 0.55;
const STICK_REPEAT_MS: u64 = 180;

// Win32 virtual key codes used by keyboard navigation inside the Notification Inbox.
const VK_RETURN: u32 = 0x0D;
const VK_ESCAPE: u32 = 0x1B;
const VK_TAB: u32 = 0x09;
const VK_LEFT: u32 = 0x25;
const VK_UP: u32 = 0x26;
const VK_RIGHT: u32 = 0x27;
const VK_DOWN: u32 = 0x28;
const VK_DELETE: u32 = 0x2E;
const VK_C: u32 = 0x43;
const VK_M: u32 = 0x4D;
const VK_R: u32 = 0x52;

/// Filter tabs inside the Notification Inbox drawer.
#[derive(Copy, Clone, Debug, Default, Eq, Hash, PartialEq)]
pub enum InboxTab {
    #[default]
    All,
    Unread,
    Important,
    Missed,
    Resources,
}

impl InboxTab {
    pub const ALL_TABS: [Self; 5] = [
        Self::All,
        Self::Unread,
        Self::Important,
        Self::Missed,
        Self::Resources,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Unread => "Unread",
            Self::Important => "Important",
            Self::Missed => "Missed",
            Self::Resources => "Resources",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::All => Self::Unread,
            Self::Unread => Self::Important,
            Self::Important => Self::Missed,
            Self::Missed => Self::Resources,
            Self::Resources => Self::All,
        }
    }

    pub const fn prev(self) -> Self {
        match self {
            Self::All => Self::Resources,
            Self::Unread => Self::All,
            Self::Important => Self::Unread,
            Self::Missed => Self::Important,
            Self::Resources => Self::Missed,
        }
    }

    pub const fn as_filter(self) -> InboxFilter {
        match self {
            Self::All | Self::Resources => InboxFilter::All,
            Self::Unread => InboxFilter::Unread,
            Self::Important => InboxFilter::Important,
            Self::Missed => InboxFilter::Missed,
        }
    }
}

/// Interactive hit actions emitted by the Notification Inbox & HUD badge.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum NotificationHitAction {
    ToggleInbox,
    CloseInbox,
    MarkAllRead,
    ClearInbox,
    SelectTab(InboxTab),
    SelectEntry(u64),
    ToggleEntryRead(u64),
    DismissEntry(u64),
    CycleResourceModeByIndex(usize),
    CycleEntryResourceMode(u64),
}

/// Edge-triggered & stick-repeat controller state (zero heap allocations).
#[derive(Copy, Clone, Debug, Default)]
struct InboxControllerNav {
    prev_buttons: u32,
    last_stick_step_ms: u64,
    stick_dir: i8,
}

/// Persistent UI controller state for the F03 Notification Center overlay.
///
/// Holds pre-allocated scratch buffers so steady-state HUD and inbox rendering performs zero
/// per-frame heap allocations.
pub struct NotificationInboxUiState {
    pub open: bool,
    pub tab: InboxTab,
    pub selected_idx: usize,
    pub scroll_offset: usize,
    pub visible_rows: usize,
    controller_nav: InboxControllerNav,
    scratch_visible_indices: Vec<usize>,
    scratch_active_toast_indices: Vec<usize>,
    scratch_title_buf: String,
    scratch_meta_buf: String,
    scratch_time_buf: String,
    scratch_badge_buf: String,
    scratch_wrap_ranges: Vec<Range<usize>>,
}

impl Default for NotificationInboxUiState {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationInboxUiState {
    pub fn new() -> Self {
        Self {
            open: false,
            tab: InboxTab::All,
            selected_idx: 0,
            scroll_offset: 0,
            visible_rows: 6,
            controller_nav: InboxControllerNav::default(),
            scratch_visible_indices: Vec::with_capacity(MAX_NOTIFICATION_HISTORY),
            scratch_active_toast_indices: Vec::with_capacity(MAX_ACTIVE_TOASTS),
            scratch_title_buf: String::with_capacity(128),
            scratch_meta_buf: String::with_capacity(128),
            scratch_time_buf: String::with_capacity(16),
            scratch_badge_buf: String::with_capacity(48),
            scratch_wrap_ranges: Vec::with_capacity(16),
        }
    }

    pub fn reset_for_session(&mut self) {
        self.open = false;
        self.tab = InboxTab::All;
        self.selected_idx = 0;
        self.scroll_offset = 0;
        self.controller_nav = InboxControllerNav::default();
    }
}

impl StandaloneOverlayUi {
    /// Returns monotonic milliseconds since overlay creation (used for deterministic toast timing).
    pub fn monotonic_ms(&self) -> u64 {
        self.caret_epoch.elapsed().as_millis() as u64
    }

    /// Toggles the Notification Inbox drawer open/closed.
    pub fn toggle_notification_inbox(&mut self) {
        self.set_notification_inbox_open(!self.notification_inbox_ui.open);
    }

    /// Explicitly opens or closes the Notification Inbox drawer.
    pub fn set_notification_inbox_open(&mut self, open: bool) {
        self.notification_inbox_ui.open = open;
        if open {
            self.notification_inbox_ui.selected_idx = 0;
            self.notification_inbox_ui.scroll_offset = 0;
        }
    }

    /// Submits a structured notification using the overlay's live monotonic + UTC clocks.
    pub fn push_notification(&mut self, req: NotificationRequest) -> PushOutcome {
        let now_ms = self.monotonic_ms();
        let utc_secs = current_utc_secs();
        self.push_notification_at(req, now_ms, utc_secs)
    }

    /// Submits a structured notification at explicit `(now_ms, utc_secs)` timestamps (deterministic).
    pub fn push_notification_at(
        &mut self,
        mut req: NotificationRequest,
        now_ms: u64,
        utc_secs: u64,
    ) -> PushOutcome {
        if self.creator_open || crate::overlay_d3d12::is_game_paused() {
            req.missed_while_busy = true;
        }
        self.notification_center.push(req, now_ms, utc_secs)
    }

    /// Handles mouse wheel scrolling inside the Notification Inbox drawer.
    pub fn on_notification_inbox_wheel(&mut self, delta: i32) -> bool {
        if !self.notification_inbox_ui.open || self.screen != OverlayScreen::InWorld {
            return false;
        }
        let suppress = self.should_suppress_sensitive_notifications();
        let item_count = self.current_inbox_item_count(suppress);
        let max_scroll = item_count.saturating_sub(self.notification_inbox_ui.visible_rows.max(1));
        if delta < 0 {
            self.notification_inbox_ui.scroll_offset =
                (self.notification_inbox_ui.scroll_offset + 1).min(max_scroll);
        } else if delta > 0 {
            self.notification_inbox_ui.scroll_offset =
                self.notification_inbox_ui.scroll_offset.saturating_sub(1);
        }
        true
    }

    /// Handles keyboard navigation when the Notification Inbox drawer is open.
    pub fn on_notification_inbox_key(&mut self, vk: u32) -> bool {
        if !self.notification_inbox_ui.open || self.screen != OverlayScreen::InWorld {
            return false;
        }
        let suppress = self.should_suppress_sensitive_notifications();
        match vk {
            VK_ESCAPE => {
                self.notification_inbox_ui.open = false;
                true
            }
            VK_UP => {
                self.inbox_move_selection(-1, suppress);
                true
            }
            VK_DOWN => {
                self.inbox_move_selection(1, suppress);
                true
            }
            VK_TAB | VK_RIGHT => {
                self.notification_inbox_ui.tab = self.notification_inbox_ui.tab.next();
                self.notification_inbox_ui.selected_idx = 0;
                self.notification_inbox_ui.scroll_offset = 0;
                true
            }
            VK_LEFT => {
                self.notification_inbox_ui.tab = self.notification_inbox_ui.tab.prev();
                self.notification_inbox_ui.selected_idx = 0;
                self.notification_inbox_ui.scroll_offset = 0;
                true
            }
            VK_RETURN => {
                self.inbox_activate_selected(suppress);
                true
            }
            VK_M => {
                self.inbox_cycle_selected_resource_mode(suppress);
                true
            }
            VK_R => {
                self.notification_center.mark_all_read();
                true
            }
            VK_C => {
                self.notification_center.clear_all();
                self.notification_inbox_ui.selected_idx = 0;
                self.notification_inbox_ui.scroll_offset = 0;
                true
            }
            VK_DELETE => {
                self.inbox_dismiss_selected(suppress);
                true
            }
            _ => false,
        }
    }

    /// Processes gamepad / controller input for the Notification Inbox (D-Pad, Left Stick,
    /// LB/RB filter tabs, A select/read, X cycle resource mute, Y mark all read, View dismiss,
    /// B close). Also supports `LB + D-Pad Up` shortcut to open the inbox from gameplay!
    pub fn on_notification_inbox_pad(&mut self, pad: PadState, now_ms: u64) -> bool {
        if self.screen != OverlayScreen::InWorld {
            self.notification_inbox_ui.controller_nav.prev_buttons = pad.buttons;
            return false;
        }
        let prev = self.notification_inbox_ui.controller_nav.prev_buttons;
        let pressed = pad.buttons & !prev;
        self.notification_inbox_ui.controller_nav.prev_buttons = pad.buttons;

        // Shortcut while closed: LB + D-Pad Up opens the Notification Inbox cleanly.
        if !self.notification_inbox_ui.open {
            if (pad.buttons & PAD_LB) != 0 && (pressed & PAD_DPAD_UP) != 0 {
                self.set_notification_inbox_open(true);
                return true;
            }
            return false;
        }

        let suppress = self.should_suppress_sensitive_notifications();
        let mut handled = false;
        if (pressed & PAD_B) != 0 {
            self.notification_inbox_ui.open = false;
            return true;
        }
        if (pressed & PAD_DPAD_UP) != 0 {
            self.inbox_move_selection(-1, suppress);
            handled = true;
        } else if (pressed & PAD_DPAD_DOWN) != 0 {
            self.inbox_move_selection(1, suppress);
            handled = true;
        }
        if (pressed & PAD_RB) != 0 {
            self.notification_inbox_ui.tab = self.notification_inbox_ui.tab.next();
            self.notification_inbox_ui.selected_idx = 0;
            self.notification_inbox_ui.scroll_offset = 0;
            handled = true;
        } else if (pressed & PAD_LB) != 0 {
            self.notification_inbox_ui.tab = self.notification_inbox_ui.tab.prev();
            self.notification_inbox_ui.selected_idx = 0;
            self.notification_inbox_ui.scroll_offset = 0;
            handled = true;
        }
        if (pressed & PAD_A) != 0 {
            self.inbox_activate_selected(suppress);
            handled = true;
        }
        if (pressed & PAD_X) != 0 {
            self.inbox_cycle_selected_resource_mode(suppress);
            handled = true;
        }
        if (pressed & PAD_Y) != 0 {
            self.notification_center.mark_all_read();
            handled = true;
        }
        if (pressed & PAD_VIEW) != 0 {
            self.inbox_dismiss_selected(suppress);
            handled = true;
        }

        // Left-stick Y vertical navigation with deadzone & repeat rate (LY up positive).
        let ly = pad.axes[3];
        let dir = if ly > STICK_DEADZONE {
            -1i8
        } else if ly < -STICK_DEADZONE {
            1i8
        } else {
            0i8
        };
        if dir == 0 {
            self.notification_inbox_ui.controller_nav.stick_dir = 0;
        } else {
            let changed = dir != self.notification_inbox_ui.controller_nav.stick_dir;
            let elapsed = now_ms
                .saturating_sub(self.notification_inbox_ui.controller_nav.last_stick_step_ms);
            if changed || elapsed >= STICK_REPEAT_MS {
                self.notification_inbox_ui.controller_nav.stick_dir = dir;
                self.notification_inbox_ui.controller_nav.last_stick_step_ms = now_ms;
                self.inbox_move_selection(i32::from(dir), suppress);
                handled = true;
            }
        }
        handled
    }

    /// Executes a [`NotificationHitAction`] clicked with the mouse.
    pub(super) fn handle_notification_hit_action(&mut self, action: NotificationHitAction) {
        match action {
            NotificationHitAction::ToggleInbox => self.toggle_notification_inbox(),
            NotificationHitAction::CloseInbox => self.set_notification_inbox_open(false),
            NotificationHitAction::MarkAllRead => {
                self.notification_center.mark_all_read();
            }
            NotificationHitAction::ClearInbox => {
                self.notification_center.clear_all();
                self.notification_inbox_ui.selected_idx = 0;
                self.notification_inbox_ui.scroll_offset = 0;
            }
            NotificationHitAction::SelectTab(tab) => {
                self.notification_inbox_ui.tab = tab;
                self.notification_inbox_ui.selected_idx = 0;
                self.notification_inbox_ui.scroll_offset = 0;
            }
            NotificationHitAction::SelectEntry(id) => {
                self.notification_center.mark_read(id);
            }
            NotificationHitAction::ToggleEntryRead(id) => {
                if let Some(entry) = self.notification_center.get(id) {
                    if entry.read {
                        self.notification_center.mark_unread(id);
                    } else {
                        self.notification_center.mark_read(id);
                    }
                }
            }
            NotificationHitAction::DismissEntry(id) => {
                self.notification_center.dismiss(id);
            }
            NotificationHitAction::CycleResourceModeByIndex(idx) => {
                if let Some((name, ctrl)) = self.notification_center.resource_control_at(idx) {
                    let owned = name.to_owned();
                    self.notification_center
                        .set_resource_mode(&owned, ctrl.mode.next());
                }
            }
            NotificationHitAction::CycleEntryResourceMode(id) => {
                if let Some(resource) = self
                    .notification_center
                    .get(id)
                    .map(|e| e.resource.clone())
                {
                    let next = self.notification_center.resource_control(&resource).mode.next();
                    self.notification_center.set_resource_mode(&resource, next);
                }
            }
        }
    }

    /// Hashes notification center & inbox state into `StandaloneOverlayUi`'s dirty-flag fingerprint.
    pub(super) fn hash_notification_state(
        &self,
        h: &mut FnvHasher64,
        now_ms: u64,
        suppress_sensitive: bool,
    ) {
        h.u64(self.notification_center.revision());
        h.bool(self.notification_inbox_ui.open);
        h.u8(self.notification_inbox_ui.tab as u8);
        h.usize(self.notification_inbox_ui.selected_idx);
        h.usize(self.notification_inbox_ui.scroll_offset);
        h.bool(suppress_sensitive);
        if self.notification_inbox_ui.open {
            h.opt_hit_action(self.hovered_hit_action());
        }
        // Hash active toast visibility flags so toast expiration triggers re-rasterization
        // without causing spurious per-frame redraws while nothing expires.
        for entry in self.notification_center.entries() {
            if !entry.toast_suppressed && !entry.read {
                h.u64(entry.id);
                h.bool(entry.is_toast_active(now_ms));
            }
        }
    }

    /// Renders the HUD notification inbox pill, priority-reserved live toasts, and (when open)
    /// the Notification Inbox drawer.
    pub(super) fn render_notification_hud(
        &mut self,
        canvas: &mut OverlayCanvas,
        paused: bool,
        chat_bottom: i32,
        now_ms: u64,
        suppress_sensitive: bool,
    ) {
        let w = canvas.width as i32;
        let h = canvas.height as i32;
        if w < 320 || h < 240 {
            return;
        }

        // 1. Compact HUD Inbox Badge Pill (top-right, shown only when history is non-empty or
        //    the inbox drawer is open so idle gameplay stays uncluttered and clear of Cash/Bank).
        if !paused
            && !(self.creator_open && self.creator_browse_open)
            && (!self.notification_center.is_empty() || self.notification_inbox_ui.open)
        {
            self.render_inbox_badge_pill(canvas, suppress_sensitive);
        }

        // 2. Priority-reserved live HUD toast stack (suppressed during pause / Creator).
        if !paused && !self.creator_open && !self.notification_inbox_ui.open {
            self.render_priority_toasts(canvas, chat_bottom, now_ms, suppress_sensitive);
        }

        // 3. Full Notification Inbox Drawer (when open).
        if self.notification_inbox_ui.open {
            self.render_inbox_drawer(canvas, suppress_sensitive);
        }
    }

    fn render_inbox_badge_pill(&mut self, canvas: &mut OverlayCanvas, suppress_sensitive: bool) {
        let unread = if suppress_sensitive {
            self.notification_center
                .entries()
                .iter()
                .filter(|e| {
                    !e.read
                        && !self
                            .streamer_mode
                            .should_suppress_notification(e.sensitive, &e.title, &e.body)
                })
                .count()
        } else {
            self.notification_center.unread_count()
        };
        let unread_imp = if suppress_sensitive {
            self.notification_center
                .entries()
                .iter()
                .filter(|e| {
                    !e.read
                        && e.priority.is_important()
                        && !self
                            .streamer_mode
                            .should_suppress_notification(e.sensitive, &e.title, &e.body)
                })
                .count()
        } else {
            self.notification_center.unread_important_count()
        };

        let buf = &mut self.notification_inbox_ui.scratch_badge_buf;
        buf.clear();
        if unread > 0 {
            let _ = write!(buf, "INBOX [F1]  ({unread})");
        } else {
            buf.push_str("INBOX [F1]");
        }

        let (tw, th) = OverlayCanvas::measure_text(buf, OverlayFont::SegoeUi, 13, 600);
        let pill_w = (tw + 32).clamp(112, 220);
        let pill_h = 28;
        let px = (canvas.width as i32 - pill_w - 20).max(20);
        let py = 20;

        let rect = HitRect::new(px, py, pill_w, pill_h);
        let hovered = rect.contains(self.cursor_x, self.cursor_y);
        let bg = if self.notification_inbox_ui.open {
            COL_PILL_ACTIVE_BG
        } else if hovered {
            COL_BG_HOVER
        } else {
            COL_BG_SURFACE
        };
        let border = if self.notification_inbox_ui.open {
            COL_ACCENT_BLUE
        } else {
            COL_BORDER
        };
        canvas.fill_rect(px, py, pill_w, pill_h, bg);
        canvas.stroke_rect(px, py, pill_w, pill_h, 1, border);

        // Flat status indicator dot: crimson/amber if unread important, blue if unread, muted if 0.
        let dot_col = if unread_imp > 0 {
            COL_HEALTH_MID
        } else if unread > 0 {
            COL_ACCENT_BLUE
        } else {
            COL_TEXT_MUTED
        };
        canvas.fill_rect(px + 10, py + 10, 8, 8, dot_col);
        canvas.draw_text_clipped(
            px + 24,
            py + (pill_h - th) / 2,
            pill_w - 30,
            buf,
            OverlayFont::SegoeUi,
            13,
            600,
            COL_TEXT_PRIMARY,
        );
        self.hit_rects
            .push((rect, HitAction::Notification(NotificationHitAction::ToggleInbox)));
    }

    fn render_priority_toasts(
        &mut self,
        canvas: &mut OverlayCanvas,
        top: i32,
        now_ms: u64,
        suppress_sensitive: bool,
    ) {
        // Compute active toast indices into pre-allocated scratch Vec (zero allocations).
        self.collect_active_toast_indices(now_ms, suppress_sensitive);
        if self.notification_inbox_ui.scratch_active_toast_indices.is_empty() {
            return;
        }

        let width = 420.min(canvas.width as i32 - 40);
        if width < 120 {
            return;
        }
        let body_max_w = (width - 56).max(60);
        let mut bottom = canvas.height as i32 - 58;

        let toast_count = self.notification_inbox_ui.scratch_active_toast_indices.len();
        for pos in 0..toast_count {
            let entry_idx = self.notification_inbox_ui.scratch_active_toast_indices[pos];
            let entry = &self.notification_center.entries()[entry_idx];
            let accent = entry.category.accent_rgba();
            let badge = entry.category.icon_badge();
            let count = entry.count;
            let important = entry.priority.is_important();

            // Format header line into reusable scratch buffer.
            let title_buf = &mut self.notification_inbox_ui.scratch_title_buf;
            title_buf.clear();
            title_buf.push_str(&entry.title);
            if count > 1 {
                let _ = write!(title_buf, "  x{count}");
            }
            entry.format_utc_hhmm(&mut self.notification_inbox_ui.scratch_time_buf);

            // Wrap body lines into reusable scratch Vec so long messages never lose trailing words.
            wrap_text_into(
                canvas,
                OverlayFont::SegoeUi,
                &entry.body,
                body_max_w,
                13,
                400,
                &mut self.notification_inbox_ui.scratch_wrap_ranges,
            );
            let body_rows = self.notification_inbox_ui.scratch_wrap_ranges.len().max(1) as i32;
            let height = 30 + body_rows * 17;
            let y = bottom - height;
            if y < top + 6 {
                break;
            }

            let x = 20;
            canvas.fill_rect(x, y, width, height, COL_BG_SURFACE);
            canvas.fill_rect(x, y, 4, height, accent);
            canvas.stroke_rect(
                x,
                y,
                width,
                height,
                1,
                if important { accent } else { COL_BORDER },
            );

            // Flat geometric icon badge well (solid fill + 1px border, zero gradients).
            draw_category_icon_badge(canvas, x + 10, y + 7, entry.category, badge);

            let (time_w, _) = OverlayCanvas::measure_text(
                &self.notification_inbox_ui.scratch_time_buf,
                OverlayFont::Consolas,
                11,
                500,
            );
            canvas.draw_text_clipped(
                x + 48,
                y + 6,
                (width - 62 - time_w).max(40),
                &self.notification_inbox_ui.scratch_title_buf,
                OverlayFont::SegoeUi,
                13,
                700,
                COL_TEXT_PRIMARY,
            );
            canvas.draw_text_clipped(
                x + width - time_w - 10,
                y + 7,
                time_w + 4,
                &self.notification_inbox_ui.scratch_time_buf,
                OverlayFont::Consolas,
                11,
                500,
                COL_TEXT_MUTED,
            );

            for (row_i, range) in self
                .notification_inbox_ui
                .scratch_wrap_ranges
                .iter()
                .enumerate()
            {
                let line = entry.body[range.clone()].trim_end();
                canvas.draw_text_clipped(
                    x + 48,
                    y + 24 + (row_i as i32) * 17,
                    body_max_w,
                    line,
                    OverlayFont::SegoeUi,
                    13,
                    400,
                    COL_TEXT_PRIMARY,
                );
            }

            bottom = y - 6;
        }
    }

    fn render_inbox_drawer(&mut self, canvas: &mut OverlayCanvas, suppress_sensitive: bool) {
        let w = canvas.width as i32;
        let h = canvas.height as i32;
        let panel_w = 440.min((w - 40).max(300));
        let panel_h = (h - 96).clamp(280, 660).min((h - 32).max(200));
        let px = (w - panel_w - 20).max(20);
        let py = 56.min((h - panel_h - 16).max(16));

        // Solid Design #2 drawer surface + 1px structural border (zero gradients/glows).
        canvas.fill_rect(px, py, panel_w, panel_h, COL_BG_APP);
        canvas.fill_rect(px, py, panel_w, 42, COL_BG_SIDEBAR);
        canvas.stroke_rect(px, py, panel_w, panel_h, 1, COL_BORDER);
        canvas.fill_rect(px, py + 42, panel_w, 1, COL_BORDER);

        // Header title + filtered unread count (never leaks suppressed sensitive notices) + buttons.
        let unread = if suppress_sensitive {
            self.notification_center
                .entries()
                .iter()
                .filter(|e| {
                    !e.read
                        && !self
                            .streamer_mode
                            .should_suppress_notification(e.sensitive, &e.title, &e.body)
                })
                .count()
        } else {
            self.notification_center.unread_count()
        };
        self.notification_inbox_ui.scratch_title_buf.clear();
        let _ = write!(
            self.notification_inbox_ui.scratch_title_buf,
            "NOTIFICATIONS ({unread} unread)"
        );
        canvas.draw_text_clipped(
            px + 14,
            py + 12,
            panel_w - 234,
            &self.notification_inbox_ui.scratch_title_buf,
            OverlayFont::SegoeUi,
            15,
            700,
            COL_TEXT_PRIMARY,
        );

        let read_all_rect = HitRect::new(px + panel_w - 216, py + 8, 86, 26);
        self.draw_flat_inbox_button(
            canvas,
            read_all_rect,
            "Mark Read",
            false,
            NotificationHitAction::MarkAllRead,
        );
        let clear_rect = HitRect::new(px + panel_w - 124, py + 8, 54, 26);
        self.draw_flat_inbox_button(
            canvas,
            clear_rect,
            "Clear",
            false,
            NotificationHitAction::ClearInbox,
        );
        let close_rect = HitRect::new(px + panel_w - 64, py + 8, 52, 26);
        self.draw_flat_inbox_button(
            canvas,
            close_rect,
            "Close",
            false,
            NotificationHitAction::CloseInbox,
        );

        // Filter Tab Strip (`All | Unread | Important | Missed | Resources`) with `#4CA3E8` underline.
        let tab_y = py + 43;
        let tab_h = 30;
        canvas.fill_rect(px + 1, tab_y, panel_w - 2, tab_h, COL_BG_SURFACE);
        canvas.fill_rect(px, tab_y + tab_h, panel_w, 1, COL_BORDER);
        let tab_w = (panel_w - 16) / (InboxTab::ALL_TABS.len() as i32);
        for (i, tab) in InboxTab::ALL_TABS.iter().copied().enumerate() {
            let tx = px + 8 + (i as i32) * tab_w;
            let trect = HitRect::new(tx, tab_y, tab_w, tab_h);
            let active = self.notification_inbox_ui.tab == tab;
            let hovered = trect.contains(self.cursor_x, self.cursor_y);
            if hovered && !active {
                canvas.fill_rect(tx, tab_y, tab_w, tab_h, COL_BG_HOVER);
            }
            let (lw, lh) = OverlayCanvas::measure_text(tab.label(), OverlayFont::SegoeUi, 12, 600);
            canvas.draw_text_clipped(
                tx + ((tab_w - lw) / 2).max(2),
                tab_y + (tab_h - lh) / 2,
                tab_w - 4,
                tab.label(),
                OverlayFont::SegoeUi,
                12,
                600,
                if active {
                    COL_TEXT_PRIMARY
                } else {
                    COL_TEXT_MUTED
                },
            );
            if active {
                canvas.fill_rect(tx + 4, tab_y + tab_h - 2, tab_w - 8, 2, COL_ACCENT_BLUE);
            }
            self.hit_rects.push((
                trect,
                HitAction::Notification(NotificationHitAction::SelectTab(tab)),
            ));
        }

        // Body list area.
        let list_y = tab_y + tab_h + 8;
        let footer_h = 30;
        let list_h = (panel_h - (list_y - py) - footer_h - 8).max(60);

        if self.notification_inbox_ui.tab == InboxTab::Resources {
            self.render_resource_controls_list(canvas, px, list_y, panel_w, list_h);
        } else {
            self.render_notification_entries_list(
                canvas,
                px,
                list_y,
                panel_w,
                list_h,
                suppress_sensitive,
            );
        }

        // Footer keyboard + controller legend.
        let fy = py + panel_h - footer_h;
        canvas.fill_rect(px + 1, fy, panel_w - 2, footer_h - 1, COL_BG_SIDEBAR);
        canvas.fill_rect(px, fy, panel_w, 1, COL_BORDER);
        canvas.draw_text_clipped(
            px + 12,
            fy + 8,
            panel_w - 24,
            "Arrows/D-Pad: Nav | Enter/A: Read | M/X: Mute | R/Y: Read All | Esc/B: Close",
            OverlayFont::Consolas,
            11,
            500,
            COL_TEXT_MUTED,
        );
    }

    fn render_notification_entries_list(
        &mut self,
        canvas: &mut OverlayCanvas,
        px: i32,
        list_y: i32,
        panel_w: i32,
        list_h: i32,
        suppress_sensitive: bool,
    ) {
        self.populate_visible_inbox_indices(suppress_sensitive);
        let total = self.notification_inbox_ui.scratch_visible_indices.len();
        let row_h = 68;
        let visible_rows = (list_h / (row_h + 6)).max(1) as usize;
        self.notification_inbox_ui.visible_rows = visible_rows;

        if total == 0 {
            canvas.draw_text_clipped(
                px + 18,
                list_y + 16,
                panel_w - 36,
                "No notifications in this view.",
                OverlayFont::SegoeUi,
                13,
                400,
                COL_TEXT_MUTED,
            );
            return;
        }

        if self.notification_inbox_ui.selected_idx >= total {
            self.notification_inbox_ui.selected_idx = total - 1;
        }
        let max_scroll = total.saturating_sub(visible_rows);
        self.notification_inbox_ui.scroll_offset =
            self.notification_inbox_ui.scroll_offset.min(max_scroll);

        let start = self.notification_inbox_ui.scroll_offset;
        let end = (start + visible_rows).min(total);

        for slot in start..end {
            let entry_idx = self.notification_inbox_ui.scratch_visible_indices[slot];
            let ry = list_y + ((slot - start) as i32) * (row_h + 6);
            let rx = px + 10;
            let rw = panel_w - 20;
            let selected = slot == self.notification_inbox_ui.selected_idx;

            let row_rect = HitRect::new(rx, ry, rw, row_h);
            let hovered = row_rect.contains(self.cursor_x, self.cursor_y);

            let entry = &self.notification_center.entries()[entry_idx];
            let entry_id = entry.id;
            let unread = !entry.read;
            let accent = entry.category.accent_rgba();
            let badge = entry.category.icon_badge();
            let res_mode = self.notification_center.resource_control(&entry.resource).mode;

            let bg = if selected {
                COL_PILL_ACTIVE_BG
            } else if hovered {
                COL_BG_HOVER
            } else if unread {
                COL_BG_SURFACE
            } else {
                COL_BG_SIDEBAR
            };
            canvas.fill_rect(rx, ry, rw, row_h, bg);
            canvas.fill_rect(rx, ry, 3, row_h, accent);
            canvas.stroke_rect(
                rx,
                ry,
                rw,
                row_h,
                1,
                if selected { COL_ACCENT_BLUE } else { COL_BORDER },
            );

            // Category icon well + unread dot.
            draw_category_icon_badge(canvas, rx + 9, ry + 8, entry.category, badge);
            if unread {
                canvas.fill_rect(rx + 18, ry + 34, 6, 6, COL_ACCENT_BLUE);
            }

            // Title + group count + timestamp.
            self.notification_inbox_ui.scratch_title_buf.clear();
            self.notification_inbox_ui
                .scratch_title_buf
                .push_str(&entry.title);
            if entry.count > 1 {
                let _ = write!(
                    self.notification_inbox_ui.scratch_title_buf,
                    "  x{}",
                    entry.count
                );
            }
            if entry.missed_while_busy {
                self.notification_inbox_ui
                    .scratch_title_buf
                    .push_str("  [Missed]");
            }
            entry.format_utc_hhmm(&mut self.notification_inbox_ui.scratch_time_buf);

            let (time_w, _) = OverlayCanvas::measure_text(
                &self.notification_inbox_ui.scratch_time_buf,
                OverlayFont::Consolas,
                11,
                500,
            );
            canvas.draw_text_clipped(
                rx + 46,
                ry + 6,
                (rw - 60 - time_w).max(60),
                &self.notification_inbox_ui.scratch_title_buf,
                OverlayFont::SegoeUi,
                13,
                if unread { 700 } else { 600 },
                if unread {
                    COL_TEXT_PRIMARY
                } else {
                    COL_TEXT_MUTED
                },
            );
            canvas.draw_text_clipped(
                rx + rw - time_w - 8,
                ry + 7,
                time_w + 4,
                &self.notification_inbox_ui.scratch_time_buf,
                OverlayFont::Consolas,
                11,
                500,
                COL_TEXT_MUTED,
            );

            // Body line.
            canvas.draw_text_clipped(
                rx + 46,
                ry + 25,
                rw - 56,
                &entry.body,
                OverlayFont::SegoeUi,
                12,
                400,
                COL_TEXT_PRIMARY,
            );

            // Metadata footer: resource tag + priority + inline Mute/Dismiss hit rects.
            self.notification_inbox_ui.scratch_meta_buf.clear();
            let _ = write!(
                self.notification_inbox_ui.scratch_meta_buf,
                "{}  |  {}  |  {}",
                entry.resource,
                entry.priority.label(),
                res_mode.label()
            );
            canvas.draw_text_clipped(
                rx + 46,
                ry + 46,
                (rw - 168).max(60),
                &self.notification_inbox_ui.scratch_meta_buf,
                OverlayFont::Consolas,
                11,
                500,
                COL_TEXT_MUTED,
            );

            // Register row click first so child buttons take priority on hit-testing (reverse scan).
            self.hit_rects.push((
                row_rect,
                HitAction::Notification(NotificationHitAction::SelectEntry(entry_id)),
            ));

            let mute_rect = HitRect::new(rx + rw - 116, ry + 43, 54, 20);
            self.draw_flat_inbox_button(
                canvas,
                mute_rect,
                "Mute",
                res_mode != ResourceNotificationMode::Enabled,
                NotificationHitAction::CycleEntryResourceMode(entry_id),
            );
            let dismiss_rect = HitRect::new(rx + rw - 58, ry + 43, 52, 20);
            self.draw_flat_inbox_button(
                canvas,
                dismiss_rect,
                "Clear",
                false,
                NotificationHitAction::DismissEntry(entry_id),
            );
        }
    }

    fn render_resource_controls_list(
        &mut self,
        canvas: &mut OverlayCanvas,
        px: i32,
        list_y: i32,
        panel_w: i32,
        list_h: i32,
    ) {
        let total = self.notification_center.resource_controls_len();
        let row_h = 36;
        let visible_rows = (list_h / (row_h + 6)).max(1) as usize;
        self.notification_inbox_ui.visible_rows = visible_rows;

        if total == 0 {
            canvas.draw_text_clipped(
                px + 18,
                list_y + 16,
                panel_w - 36,
                "No resources have sent notifications yet.",
                OverlayFont::SegoeUi,
                13,
                400,
                COL_TEXT_MUTED,
            );
            return;
        }

        if self.notification_inbox_ui.selected_idx >= total {
            self.notification_inbox_ui.selected_idx = total - 1;
        }
        let max_scroll = total.saturating_sub(visible_rows);
        self.notification_inbox_ui.scroll_offset =
            self.notification_inbox_ui.scroll_offset.min(max_scroll);

        let start = self.notification_inbox_ui.scroll_offset;
        let end = (start + visible_rows).min(total);
        for slot in start..end {
            let Some((name, ctrl)) = self.notification_center.resource_control_at(slot) else {
                break;
            };
            let mode = ctrl.mode;
            let ry = list_y + ((slot - start) as i32) * (row_h + 6);
            let rx = px + 10;
            let rw = panel_w - 20;
            let selected = slot == self.notification_inbox_ui.selected_idx;

            canvas.fill_rect(
                rx,
                ry,
                rw,
                row_h,
                if selected {
                    COL_PILL_ACTIVE_BG
                } else {
                    COL_BG_SURFACE
                },
            );
            canvas.stroke_rect(
                rx,
                ry,
                rw,
                row_h,
                1,
                if selected { COL_ACCENT_BLUE } else { COL_BORDER },
            );

            canvas.draw_text_clipped(
                rx + 12,
                ry + 9,
                (rw - 144).max(60),
                name,
                OverlayFont::SegoeUi,
                13,
                600,
                COL_TEXT_PRIMARY,
            );
            let mode_rect = HitRect::new(rx + rw - 122, ry + 5, 114, 26);
            self.draw_flat_inbox_button(
                canvas,
                mode_rect,
                mode.label(),
                mode == ResourceNotificationMode::Muted,
                NotificationHitAction::CycleResourceModeByIndex(slot),
            );
        }
    }

    fn draw_flat_inbox_button(
        &mut self,
        canvas: &mut OverlayCanvas,
        rect: HitRect,
        label: &str,
        accented: bool,
        action: NotificationHitAction,
    ) {
        let hovered = rect.contains(self.cursor_x, self.cursor_y);
        let bg = if accented {
            COL_TAG_BG
        } else if hovered {
            COL_BG_HOVER
        } else {
            COL_BG_ROW_ALT
        };
        let border = if hovered { COL_ACCENT_BLUE } else { COL_BORDER };
        canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, bg);
        canvas.stroke_rect(rect.x, rect.y, rect.w, rect.h, 1, border);
        let (tw, th) = OverlayCanvas::measure_text(label, OverlayFont::SegoeUi, 11, 600);
        canvas.draw_text_clipped(
            rect.x + ((rect.w - tw) / 2).max(2),
            rect.y + (rect.h - th) / 2,
            (rect.w - 4).max(8),
            label,
            OverlayFont::SegoeUi,
            11,
            600,
            if accented {
                COL_TAG_TEXT
            } else {
                COL_TEXT_PRIMARY
            },
        );
        self.hit_rects.push((rect, HitAction::Notification(action)));
    }

    fn collect_active_toast_indices(&mut self, now_ms: u64, suppress_sensitive: bool) {
        self.notification_center.active_toast_indices_into(
            now_ms,
            suppress_sensitive,
            &mut self.notification_inbox_ui.scratch_active_toast_indices,
        );
        if suppress_sensitive {
            let entries = self.notification_center.entries();
            let streamer = &self.streamer_mode;
            self.notification_inbox_ui
                .scratch_active_toast_indices
                .retain(|&idx| {
                    let e = &entries[idx];
                    !streamer.should_suppress_notification(e.sensitive, &e.title, &e.body)
                });
        }
    }

    fn populate_visible_inbox_indices(&mut self, suppress_sensitive: bool) {
        let filter = self.notification_inbox_ui.tab.as_filter();
        self.notification_center.filtered_entries_into(
            &filter,
            suppress_sensitive,
            &mut self.notification_inbox_ui.scratch_visible_indices,
        );
        if suppress_sensitive {
            let entries = self.notification_center.entries();
            let streamer = &self.streamer_mode;
            self.notification_inbox_ui
                .scratch_visible_indices
                .retain(|&idx| {
                    let e = &entries[idx];
                    !streamer.should_suppress_notification(e.sensitive, &e.title, &e.body)
                });
        }
    }

    fn current_inbox_item_count(&mut self, suppress_sensitive: bool) -> usize {
        if self.notification_inbox_ui.tab == InboxTab::Resources {
            self.notification_center.resource_controls_len()
        } else {
            self.populate_visible_inbox_indices(suppress_sensitive);
            self.notification_inbox_ui.scratch_visible_indices.len()
        }
    }

    fn inbox_move_selection(&mut self, delta: i32, suppress_sensitive: bool) {
        let total = self.current_inbox_item_count(suppress_sensitive);
        if total == 0 {
            self.notification_inbox_ui.selected_idx = 0;
            self.notification_inbox_ui.scroll_offset = 0;
            return;
        }
        let cur = self.notification_inbox_ui.selected_idx.min(total - 1);
        let next = if delta < 0 {
            cur.saturating_sub(delta.unsigned_abs() as usize)
        } else {
            (cur + delta as usize).min(total - 1)
        };
        self.notification_inbox_ui.selected_idx = next;
        let vis = self.notification_inbox_ui.visible_rows.max(1);
        if next < self.notification_inbox_ui.scroll_offset {
            self.notification_inbox_ui.scroll_offset = next;
        } else if next >= self.notification_inbox_ui.scroll_offset + vis {
            self.notification_inbox_ui.scroll_offset = next + 1 - vis;
        }
    }

    fn selected_entry_snapshot(&mut self, suppress_sensitive: bool) -> Option<(u64, String)> {
        if self.notification_inbox_ui.tab == InboxTab::Resources {
            return None;
        }
        self.populate_visible_inbox_indices(suppress_sensitive);
        let idx = *self
            .notification_inbox_ui
            .scratch_visible_indices
            .get(self.notification_inbox_ui.selected_idx)?;
        let entry = self.notification_center.entries().get(idx)?;
        Some((entry.id, entry.resource.clone()))
    }

    fn inbox_activate_selected(&mut self, suppress_sensitive: bool) {
        if self.notification_inbox_ui.tab == InboxTab::Resources {
            self.inbox_cycle_selected_resource_mode(suppress_sensitive);
            return;
        }
        if let Some((id, _)) = self.selected_entry_snapshot(suppress_sensitive) {
            self.notification_center.mark_read(id);
        }
    }

    fn inbox_cycle_selected_resource_mode(&mut self, suppress_sensitive: bool) {
        if self.notification_inbox_ui.tab == InboxTab::Resources {
            let resources = self.notification_center.known_resources();
            if let Some((name, ctrl)) = resources.get(self.notification_inbox_ui.selected_idx) {
                self.notification_center
                    .set_resource_mode(name, ctrl.mode.next());
            }
            return;
        }
        if let Some((_, res)) = self.selected_entry_snapshot(suppress_sensitive) {
            let next = self.notification_center.resource_control(&res).mode.next();
            self.notification_center.set_resource_mode(&res, next);
        }
    }

    fn inbox_dismiss_selected(&mut self, suppress_sensitive: bool) {
        if let Some((id, _)) = self.selected_entry_snapshot(suppress_sensitive) {
            self.notification_center.dismiss(id);
        }
    }
}

fn draw_category_icon_badge(
    canvas: &mut OverlayCanvas,
    x: i32,
    y: i32,
    category: NotificationCategory,
    badge: &str,
) {
    let w = 32;
    let h = 20;
    let accent = category.accent_rgba();
    canvas.fill_rect(x, y, w, h, COL_BG_APP);
    canvas.stroke_rect(x, y, w, h, 1, accent);
    let (tw, th) = OverlayCanvas::measure_text(badge, OverlayFont::Consolas, 10, 700);
    canvas.draw_text_clipped(
        x + ((w - tw) / 2).max(1),
        y + (h - th) / 2,
        w - 2,
        badge,
        OverlayFont::Consolas,
        10,
        700,
        accent,
    );
}

pub(super) fn wrap_text_into(
    canvas: &OverlayCanvas,
    font: OverlayFont,
    text: &str,
    max_logical_w: i32,
    size: u16,
    weight: u16,
    out: &mut Vec<Range<usize>>,
) {
    out.clear();
    let phys_w = (canvas.to_phys(max_logical_w) - 1).max(1);
    let px = canvas.physical_font_size(size);
    let mut cache = glyph_cache_for_run();
    let mut start = 0usize;
    while start < text.len() {
        let mut width = 0i32;
        let mut word_break = None;
        let mut end = text.len();
        for (offset, ch) in text[start..].char_indices() {
            let at = start + offset;
            if ch == '\n' {
                end = at + 1;
                break;
            }
            let adv = get_or_rasterize_glyph(
                cache.as_deref_mut(),
                font,
                px,
                weight,
                ch,
            )
            .advance
            .max(1);
            width += adv;
            if width > phys_w && offset != 0 {
                end = word_break.unwrap_or(at);
                break;
            }
            if ch.is_whitespace() {
                word_break = Some(at + ch.len_utf8());
            }
        }
        if !text[start..end].trim_end().is_empty() {
            out.push(start..end);
        }
        start = end;
    }
    if out.is_empty() && !text.is_empty() {
        out.push(0..text.len());
    }
}
