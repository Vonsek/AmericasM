//! How the F8 console looks: a menu bar, the log on a see-through panel with a scroll bar, and the
//! entry line with the "Open log" button. Menu entries run the same commands a player can type.

use super::{
    COL_ACCENT_BLUE, COL_DANGER, COL_STATUS_WARN, COL_TEXT_MUTED, COL_TEXT_PRIMARY, HitAction,
    HitRect, OverlayCanvas, OverlayCommand, OverlayFont, OverlayScreen, StandaloneOverlayUi,
};
use crate::dev_console::{LogLevel, classify_line};

const BAR_H: i32 = 24;
const PROMPT_H: i32 = 28;
const LINE_H: i32 = 18;
const PAD_X: i32 = 12;
const SCROLL_W: i32 = 12;
const ITEM_H: i32 = 24;
const FONT_PX: u16 = 15;

const COL_BAR: [u8; 4] = [0x1B, 0x1D, 0x21, 0xFA];
/// The log: dark, with the game visible behind it.
const COL_PANEL: [u8; 4] = super::COL_CONSOLE_BG;
const COL_PROMPT: [u8; 4] = [0x1D, 0x1F, 0x24, 0xE6];
const COL_EDGE: [u8; 4] = [0x3D, 0x7E, 0xB8, 0xFF];
const COL_HOVER: [u8; 4] = [0x2F, 0x5F, 0x92, 0xFF];
const COL_BUTTON: [u8; 4] = [0x28, 0x4F, 0x7A, 0xFF];
const COL_TRACK: [u8; 4] = [0x0A, 0x0B, 0x0D, 0x90];
const COL_THUMB: [u8; 4] = [0x5A, 0x60, 0x6A, 0xE0];

/// What a menu entry does.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum MenuRun {
    /// Runs this console command.
    Command(&'static str),
    /// Switches this on/off variable; the entry shows a mark while it is on.
    Toggle(&'static str),
}

#[derive(Copy, Clone, Debug)]
pub(super) struct MenuItem {
    pub label: &'static str,
    pub run: MenuRun,
    /// Needs developer mode: hidden without it.
    pub dev: bool,
}

const fn cmd(label: &'static str, command: &'static str, dev: bool) -> MenuItem {
    MenuItem {
        label,
        run: MenuRun::Command(command),
        dev,
    }
}

const fn toggle(label: &'static str, var: &'static str, dev: bool) -> MenuItem {
    MenuItem {
        label,
        run: MenuRun::Toggle(var),
        dev,
    }
}

pub(super) const MENUS: &[(&str, &[MenuItem])] = &[
    (
        "Overlays",
        &[
            toggle("FPS counter", "cl_drawfps", false),
            toggle("Performance", "cl_drawperf", false),
            toggle("Network graph", "netgraph", false),
            cmd("Position and heading", "devhud", false),
            toggle("Resource monitor", "resmon", true),
            toggle("Network objects", "netobjviewer", true),
            toggle("Streaming", "strdbg", true),
        ],
    ),
    (
        "Launch",
        &[
            cmd("Back to the server list", "disconnect", false),
            cmd("Story mode", "storymode", false),
        ],
    ),
    ("Quit", &[cmd("Quit the game", "quit", false)]),
    (
        "Tools",
        &[
            cmd("Open log", "openlog", false),
            cmd("Export diagnostics", "diag", false),
            cmd("Clear console", "clear", false),
            toggle("Log network events", "netEventLog", true),
            cmd("Streamed assets", "strlist", true),
            cmd("Streamed asset sizes", "strmem", true),
            cmd("Page dev tools", "nui_devtools", true),
        ],
    ),
    (
        "Game",
        &[
            cmd("Connection status", "status", false),
            cmd("All commands", "cmdlist", false),
            cmd("Key binds", "binds", false),
            cmd("Photo mode", "photo", false),
        ],
    ),
];

/// The end of `text` that fits in `max_w`, so the caret stays in view on a long line.
fn visible_tail(text: &str, max_w: i32) -> &str {
    let mut tail = text;
    while OverlayCanvas::measure_text(tail, OverlayFont::Consolas, FONT_PX, 400).0 > max_w {
        let mut chars = tail.chars();
        if chars.next().is_none() {
            break;
        }
        tail = chars.as_str();
    }
    tail
}

impl StandaloneOverlayUi {
    /// A click on the menu bar: opens that menu, or closes it when it is open.
    pub(super) fn click_console_menu(&mut self, menu: u8) {
        self.console_menu = (self.console_menu != Some(menu)).then_some(menu);
    }

    /// Whether a menu shows `item`: developer entries only in developer mode.
    fn console_menu_shows(&self, item: &MenuItem) -> bool {
        !item.dev || self.dev.dev_mode()
    }

    /// A click on a menu entry: closes the menu and runs the entry as a typed command.
    pub(super) fn click_console_menu_item(&mut self, menu: u8, item: u8) -> Option<OverlayCommand> {
        self.console_menu = None;
        let entry = MENUS
            .get(usize::from(menu))
            .and_then(|(_, items)| items.get(usize::from(item)))
            .filter(|it| self.console_menu_shows(it))?;
        match entry.run {
            MenuRun::Command(command) => self.execute_console_command(command),
            MenuRun::Toggle(var) => {
                let on = !self.dev.vars.get_bool(var);
                self.execute_console_command(&format!("{var} {on}"))
            }
        }
    }

    /// Scrolls the log by a page (clicks above and below the scroll bar's handle).
    pub(super) fn page_console(&mut self, older: bool) {
        let page = self.console_visible_lines.max(2) - 1;
        let max = self
            .console_logs
            .len()
            .saturating_sub(self.console_visible_lines);
        self.console_scroll = if older {
            (self.console_scroll + page).min(max)
        } else {
            self.console_scroll.saturating_sub(page)
        };
    }

    fn console_hover(&self, r: HitRect) -> bool {
        r.contains(self.cursor_x, self.cursor_y)
    }

    pub(super) fn render_console_overlay(&mut self, canvas: &mut OverlayCanvas) {
        let w = canvas.width as i32;
        let h = canvas.height as i32;
        let panel_h = (h / 2).clamp(220, 480).min(h);
        let in_world = self.screen == OverlayScreen::InWorld;
        // Nothing under the console takes its clicks.
        self.hit_rects
            .push((HitRect::new(0, 0, w, panel_h), HitAction::ConsoleBackdrop));

        // In the world the panel replaces the overlays under it, so only the game shows through.
        // Other screens are opaque: there it blends over the page.
        let log_h = (panel_h - BAR_H - PROMPT_H).max(0);
        let prompt_y = BAR_H + log_h;
        if in_world {
            canvas.fill_rect(0, BAR_H, w, log_h, COL_PANEL);
            canvas.fill_rect(0, prompt_y, w, PROMPT_H, COL_PROMPT);
        } else {
            canvas.blend_rect(0, BAR_H, w, log_h, COL_PANEL);
            canvas.blend_rect(0, prompt_y, w, PROMPT_H, COL_PROMPT);
        }

        self.render_console_log(canvas, w, BAR_H, log_h);
        self.render_console_prompt(canvas, w, prompt_y);
        // Last: an open menu covers the log.
        self.render_console_menus(canvas, w);
    }

    fn render_console_log(&mut self, canvas: &mut OverlayCanvas, w: i32, top: i32, height: i32) {
        let max_lines = ((height - 10) / LINE_H).max(1) as usize;
        self.console_visible_lines = max_lines;
        let total = self.console_logs.len();
        // The oldest lines fill the panel; scrolling stops there.
        self.console_scroll = self.console_scroll.min(total.saturating_sub(max_lines));
        let end = total - self.console_scroll;
        let start = end.saturating_sub(max_lines);
        let right = w - SCROLL_W - 8;
        // The newest line sits just above the entry line.
        let mut y = top + height - 5 - (end - start) as i32 * LINE_H;
        for line in &self.console_logs[start..end] {
            let style = classify_line(line);
            let mut x = PAD_X;
            if style.is_input {
                canvas.draw_text_clipped(
                    x,
                    y,
                    right - x,
                    ">",
                    OverlayFont::Consolas,
                    FONT_PX,
                    400,
                    COL_TEXT_PRIMARY,
                );
                x += OverlayCanvas::measure_text("> ", OverlayFont::Consolas, FONT_PX, 400).0;
            }
            let color = match style.level {
                _ if style.is_input => COL_TEXT_PRIMARY,
                LogLevel::Info => COL_TEXT_PRIMARY,
                LogLevel::Warning => COL_STATUS_WARN,
                LogLevel::Error => COL_DANGER,
            };
            if !style.source.is_empty() {
                let source = format!("[{}] ", style.source);
                canvas.draw_text_clipped(
                    x,
                    y,
                    (right - x).max(0),
                    &source,
                    OverlayFont::Consolas,
                    FONT_PX,
                    400,
                    COL_ACCENT_BLUE,
                );
                x += OverlayCanvas::measure_text(&source, OverlayFont::Consolas, FONT_PX, 400).0;
            }
            let shown = self.display_redacted_text(style.body);
            canvas.draw_text_clipped(
                x,
                y,
                (right - x).max(0),
                &shown,
                OverlayFont::Consolas,
                FONT_PX,
                400,
                color,
            );
            y += LINE_H;
        }

        if total > max_lines {
            let track = HitRect::new(w - SCROLL_W - 2, top + 4, SCROLL_W, (height - 8).max(1));
            let thumb_h = (track.h * max_lines as i32 / total as i32).clamp(16, track.h.max(16));
            let room = (track.h - thumb_h).max(0);
            let steps = (total - max_lines) as i32;
            let thumb_y = track.y + room - room * self.console_scroll as i32 / steps;
            canvas.blend_rect(track.x, track.y, track.w, track.h, COL_TRACK);
            canvas.blend_rect(track.x + 2, thumb_y, track.w - 4, thumb_h, COL_THUMB);
            self.hit_rects.push((
                HitRect::new(track.x, track.y, track.w, thumb_y - track.y),
                HitAction::ConsolePage { older: true },
            ));
            let below = thumb_y + thumb_h;
            self.hit_rects.push((
                HitRect::new(track.x, below, track.w, track.y + track.h - below),
                HitAction::ConsolePage { older: false },
            ));
        }
    }

    fn render_console_prompt(&mut self, canvas: &mut OverlayCanvas, w: i32, y: i32) {
        canvas.blend_rect(0, y, w, 1, COL_THUMB);
        canvas.fill_rect(0, y + PROMPT_H - 1, w, 1, COL_EDGE);

        let label = "Open log";
        let (tw, th) = OverlayCanvas::measure_text(label, OverlayFont::Consolas, FONT_PX, 400);
        let btn = HitRect::new(w - tw - 18, y + 3, tw + 12, PROMPT_H - 6);
        let bg = if self.console_hover(btn) {
            COL_HOVER
        } else {
            COL_BUTTON
        };
        canvas.fill_rect(btn.x, btn.y, btn.w, btn.h, bg);
        canvas.draw_text_styled(
            btn.x + 6,
            btn.y + (btn.h - th) / 2,
            label,
            OverlayFont::Consolas,
            FONT_PX,
            400,
            COL_TEXT_PRIMARY,
        );
        self.hit_rects.push((btn, HitAction::ClickOpenLog));

        let max_w = (btn.x - PAD_X - 12).max(40);
        let shown = visible_tail(&self.console_input, max_w).to_owned();
        let (sw, sh) = OverlayCanvas::measure_text(&shown, OverlayFont::Consolas, FONT_PX, 400);
        let text_y = y + (PROMPT_H - sh) / 2;
        if self.console_select_all && !shown.is_empty() {
            canvas.fill_rect(PAD_X, y + 5, sw, PROMPT_H - 10, COL_BUTTON);
        }
        canvas.draw_text_clipped(
            PAD_X,
            text_y,
            max_w,
            &shown,
            OverlayFont::Consolas,
            FONT_PX,
            400,
            COL_TEXT_PRIMARY,
        );
        let caret_on = self.accessibility.reduced_motion
            || (self.caret_epoch.elapsed().as_millis() / 500).is_multiple_of(2);
        if caret_on {
            canvas.fill_rect(PAD_X + sw + 1, y + 6, 1, PROMPT_H - 12, COL_TEXT_PRIMARY);
        }
    }

    fn render_console_menus(&mut self, canvas: &mut OverlayCanvas, w: i32) {
        canvas.fill_rect(0, 0, w, BAR_H, COL_BAR);
        canvas.fill_rect(0, 0, w, 1, COL_EDGE);
        canvas.fill_rect(0, BAR_H - 1, w, 1, COL_EDGE);
        let mut x = 4;
        let mut open_at = None;
        for (i, (title, _)) in MENUS.iter().enumerate() {
            let (tw, th) = OverlayCanvas::measure_text(title, OverlayFont::Consolas, FONT_PX, 400);
            let r = HitRect::new(x, 1, tw + 18, BAR_H - 2);
            let open = self.console_menu == Some(i as u8);
            if open || self.console_hover(r) {
                canvas.fill_rect(
                    r.x,
                    r.y,
                    r.w,
                    r.h,
                    if open { COL_HOVER } else { COL_BUTTON },
                );
            }
            if open {
                open_at = Some((i, x));
            }
            canvas.draw_text_styled(
                r.x + 9,
                r.y + (r.h - th) / 2,
                title,
                OverlayFont::Consolas,
                FONT_PX,
                400,
                COL_TEXT_PRIMARY,
            );
            self.hit_rects.push((r, HitAction::ConsoleMenu(i as u8)));
            x += r.w;
        }

        let Some((menu, x)) = open_at else {
            return;
        };
        // Entries keep their index in `MENUS` for the click; hidden ones take no row.
        let items: Vec<(usize, &MenuItem)> = MENUS[menu]
            .1
            .iter()
            .enumerate()
            .filter(|(_, it)| self.console_menu_shows(it))
            .collect();
        let text_w = items
            .iter()
            .map(|(_, it)| it)
            .map(|it| OverlayCanvas::measure_text(it.label, OverlayFont::Consolas, FONT_PX, 400).0)
            .max()
            .unwrap_or(0);
        let dev_w = OverlayCanvas::measure_text("dev", OverlayFont::Consolas, 12, 400).0;
        let box_w = 28 + text_w + 24 + dev_w + 10;
        let box_h = items.len() as i32 * ITEM_H + 8;
        canvas.fill_rect(x, BAR_H, box_w, box_h, COL_BAR);
        canvas.stroke_rect(x, BAR_H, box_w, box_h, 1, COL_EDGE);
        // The gaps between entries are part of the menu too.
        self.hit_rects.push((
            HitRect::new(x, BAR_H, box_w, box_h),
            HitAction::ConsoleMenuGap,
        ));
        for (row, &(i, it)) in items.iter().enumerate() {
            let r = HitRect::new(x + 1, BAR_H + 4 + row as i32 * ITEM_H, box_w - 2, ITEM_H);
            if self.console_hover(r) {
                canvas.fill_rect(r.x, r.y, r.w, r.h, COL_HOVER);
            }
            let th = OverlayCanvas::measure_text(it.label, OverlayFont::Consolas, FONT_PX, 400).1;
            let on = match it.run {
                MenuRun::Toggle(var) => self.dev.vars.get_bool(var),
                MenuRun::Command("devhud") => self.devhud_open,
                MenuRun::Command(_) => false,
            };
            if on {
                canvas.fill_rect(r.x + 10, r.y + ITEM_H / 2 - 4, 8, 8, COL_ACCENT_BLUE);
            }
            canvas.draw_text_styled(
                r.x + 27,
                r.y + (ITEM_H - th) / 2,
                it.label,
                OverlayFont::Consolas,
                FONT_PX,
                400,
                COL_TEXT_PRIMARY,
            );
            if it.dev {
                canvas.draw_text_styled(
                    r.x + r.w - dev_w - 9,
                    r.y + (ITEM_H - 12) / 2,
                    "dev",
                    OverlayFont::Consolas,
                    12,
                    400,
                    COL_TEXT_MUTED,
                );
            }
            self.hit_rects
                .push((r, HitAction::ConsoleMenuItem(menu as u8, i as u8)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay_ui::InWorldHudSnapshot;
    use std::time::Instant;

    fn open_console() -> (StandaloneOverlayUi, OverlayCanvas) {
        let mut ui = StandaloneOverlayUi::new("https://example.invalid");
        ui.dev.set_local_dev_flag(false);
        ui.enter_world();
        ui.console_open = true;
        ui.accessibility.reduced_motion = true;
        (ui, OverlayCanvas::new(1280, 720))
    }

    fn draw(ui: &mut StandaloneOverlayUi, canvas: &mut OverlayCanvas) {
        ui.render(canvas, &InWorldHudSnapshot::default());
    }

    /// Clicks the middle of what `action` covers, as a player would.
    fn click(
        ui: &mut StandaloneOverlayUi,
        canvas: &mut OverlayCanvas,
        action: HitAction,
    ) -> Option<OverlayCommand> {
        draw(ui, canvas);
        let r = ui
            .hit_rects
            .iter()
            .rev()
            .find_map(|&(r, a)| (a == action).then_some(r))
            .unwrap_or_else(|| panic!("{action:?} is not on screen"));
        ui.on_left_click(r.x + r.w / 2, r.y + r.h / 2, Instant::now())
    }

    fn menu_item(label: &str) -> (u8, u8) {
        for (m, (_, items)) in MENUS.iter().enumerate() {
            if let Some(i) = items.iter().position(|it| it.label == label) {
                return (m as u8, i as u8);
            }
        }
        panic!("no menu entry {label}");
    }

    fn pick(
        ui: &mut StandaloneOverlayUi,
        canvas: &mut OverlayCanvas,
        label: &str,
    ) -> Option<OverlayCommand> {
        let (m, i) = menu_item(label);
        assert_eq!(click(ui, canvas, HitAction::ConsoleMenu(m)), None);
        assert_eq!(ui.console_menu, Some(m));
        let out = click(ui, canvas, HitAction::ConsoleMenuItem(m, i));
        assert_eq!(ui.console_menu, None, "a pick closes the menu");
        out
    }

    #[test]
    fn menu_entries_run_their_command_and_toggle_overlays() {
        let (mut ui, mut canvas) = open_console();
        pick(&mut ui, &mut canvas, "FPS counter");
        assert!(ui.dev.vars.get_bool("cl_drawfps"));
        pick(&mut ui, &mut canvas, "FPS counter");
        assert!(!ui.dev.vars.get_bool("cl_drawfps"));
        assert_eq!(
            pick(&mut ui, &mut canvas, "Export diagnostics"),
            Some(OverlayCommand::ExportDiagnostics)
        );
        assert_eq!(
            pick(&mut ui, &mut canvas, "Open log"),
            Some(OverlayCommand::OpenLog)
        );
        assert_eq!(
            click(&mut ui, &mut canvas, HitAction::ClickOpenLog),
            Some(OverlayCommand::OpenLog)
        );
    }

    #[test]
    fn developer_entries_are_hidden_and_refused_without_developer_mode() {
        let (mut ui, mut canvas) = open_console();
        let dev_items: Vec<(u8, u8)> = MENUS
            .iter()
            .enumerate()
            .flat_map(|(m, (_, items))| {
                items
                    .iter()
                    .enumerate()
                    .filter(|(_, it)| it.dev)
                    .map(move |(i, _)| (m as u8, i as u8))
            })
            .collect();
        assert!(!dev_items.is_empty());
        for (m, _) in MENUS.iter().enumerate() {
            click(&mut ui, &mut canvas, HitAction::ConsoleMenu(m as u8));
            draw(&mut ui, &mut canvas);
            for &(dm, di) in &dev_items {
                assert!(
                    !ui.hit_rects
                        .iter()
                        .any(|&(_, a)| a == HitAction::ConsoleMenuItem(dm, di)),
                    "developer entry {dm}/{di} is shown without developer mode"
                );
            }
            // The entries that are shown still sit one below the other with no gaps.
            let rows: Vec<i32> = ui
                .hit_rects
                .iter()
                .filter(|(_, a)| matches!(a, HitAction::ConsoleMenuItem(..)))
                .map(|(r, _)| r.y)
                .collect();
            for pair in rows.windows(2) {
                assert_eq!(pair[1] - pair[0], ITEM_H);
            }
            click(&mut ui, &mut canvas, HitAction::ConsoleMenu(m as u8));
        }
        // A hidden entry does nothing even if its click arrives; typing it is still refused.
        let (m, i) = menu_item("Resource monitor");
        assert_eq!(ui.click_console_menu_item(m, i), None);
        assert!(!ui.resmon_hud_open);
        ui.execute_console_command("resmon true");
        assert!(!ui.resmon_hud_open);
        assert!(ui.console_logs.last().unwrap().contains("Access denied"));
        ui.dev.set_local_dev_flag(true);
        pick(&mut ui, &mut canvas, "Resource monitor");
        assert!(ui.resmon_hud_open);
    }

    #[test]
    fn every_menu_entry_is_a_command_or_variable_the_console_knows() {
        for item in MENUS.iter().flat_map(|(_, items)| items.iter()) {
            match item.run {
                MenuRun::Command(c) => {
                    let spec = crate::dev_console::find_command(c)
                        .unwrap_or_else(|| panic!("unknown command {c}"));
                    assert_eq!(spec.dev_only, item.dev, "{c}");
                }
                MenuRun::Toggle(v) => {
                    let spec = crate::dev_console::vars::builtin_var(v)
                        .unwrap_or_else(|| panic!("unknown variable {v}"));
                    assert_eq!(spec.dev_only, item.dev, "{v}");
                }
            }
        }
    }

    #[test]
    fn a_click_beside_an_open_menu_closes_it_and_reaches_nothing_below() {
        let (mut ui, mut canvas) = open_console();
        click(&mut ui, &mut canvas, HitAction::ConsoleMenu(0));
        draw(&mut ui, &mut canvas);
        assert_eq!(ui.on_left_click(900, 200, Instant::now()), None);
        assert_eq!(ui.console_menu, None);
        assert!(ui.console_open);
        // Escape closes the menu first, then the console.
        click(&mut ui, &mut canvas, HitAction::ConsoleMenu(0));
        ui.on_escape();
        assert!(ui.console_open && ui.console_menu.is_none());
        ui.on_escape();
        assert!(!ui.console_open);
    }

    #[test]
    fn the_scroll_bar_pages_through_the_log_and_stops_at_both_ends() {
        let (mut ui, mut canvas) = open_console();
        draw(&mut ui, &mut canvas);
        let has_bar = |ui: &StandaloneOverlayUi| {
            ui.hit_rects
                .iter()
                .any(|(_, a)| matches!(a, HitAction::ConsolePage { .. }))
        };
        ui.console_logs.clear();
        draw(&mut ui, &mut canvas);
        assert!(!has_bar(&ui), "no scroll bar for a short log");
        for i in 0..100 {
            ui.push_console_log(format!("line {i}"));
        }
        draw(&mut ui, &mut canvas);
        assert!(has_bar(&ui));
        for _ in 0..50 {
            ui.page_console(true);
        }
        draw(&mut ui, &mut canvas);
        assert_eq!(ui.console_scroll, 100 - ui.console_visible_lines);
        for _ in 0..50 {
            ui.page_console(false);
        }
        assert_eq!(ui.console_scroll, 0);
    }

    #[test]
    fn the_game_shows_through_the_log_but_not_through_the_menu_bar() {
        let (mut ui, mut canvas) = open_console();
        ui.console_logs.clear();
        draw(&mut ui, &mut canvas);
        let alpha = |x: usize, y: usize| canvas.pixels[(y * 1280 + x) * 4 + 3];
        assert_eq!(alpha(640, 150), COL_PANEL[3]);
        assert!(alpha(900, 10) > 0xF0);
    }

    #[test]
    fn a_long_entry_line_keeps_its_end_in_view() {
        let long = "x".repeat(400) + "END";
        let tail = visible_tail(&long, 300);
        assert!(tail.ends_with("END") && tail.len() < 60, "{tail}");
        assert_eq!(visible_tail("short", 300), "short");
    }

    /// Writes pictures of the console for a look by eye (`CONSOLE_SHOTS` names the folder).
    fn monitor_hud() -> InWorldHudSnapshot {
        let names = [
            "asx-radio",
            "chat",
            "garage",
            "inventory",
            "jobs",
            "lib",
            "loading",
            "maps",
            "police",
            "resmon",
            "shops",
            "spawn",
            "taxi",
            "voice",
        ];
        InWorldHudSnapshot {
            fps: 60,
            resmon_entries: names
                .iter()
                .enumerate()
                .map(|(i, name)| crate::overlay_ui::ResmonEntryRender {
                    name: (*name).to_owned(),
                    avg_us: [0, 12, 4, 90, 310, 0, 0, 2, 520, 8, 0, 0, 31, 3][i],
                    peak_us: [0, 40, 9, 160, 420, 0, 0, 6, 700, 11, 0, 0, 55, 7][i],
                    memory_kb: 120 + i as u32 * 97,
                    stream_bytes: if i == 7 { 3_400_000 } else { 0 },
                    ..Default::default()
                })
                .collect(),
            ..InWorldHudSnapshot::default()
        }
    }

    #[test]
    fn the_resource_monitor_is_moved_sorted_scrolled_folded_and_closed_by_mouse() {
        use crate::resmon_hud::ResmonSort;
        let hud = monitor_hud();
        let (mut ui, _) = open_console();
        ui.dev.set_local_dev_flag(true);
        ui.execute_console_command("resmon true");
        let mut canvas = OverlayCanvas::new(1920, 1080);
        ui.render(&mut canvas, &hud);
        let find = |ui: &StandaloneOverlayUi, want: HitAction| {
            let r = ui
                .hit_rects
                .iter()
                .rev()
                .find(|(_, a)| *a == want)
                .expect("hit")
                .0;
            (r.x + r.w / 2, r.y + r.h / 2)
        };
        let now = Instant::now();

        let (x, y) = find(&ui, HitAction::ResmonSort(ResmonSort::Mem));
        ui.on_left_click(x, y, now);
        assert_eq!(ui.resmon_state.sort, ResmonSort::Mem);

        ui.on_mouse_move(x, y + 40);
        ui.on_mouse_wheel(-120);
        assert_eq!(ui.resmon_window.scroll, 2);
        assert_eq!(
            ui.console_scroll, 0,
            "the wheel moves the window under the cursor"
        );

        // Dragged over the console it stays in front and keeps its clicks.
        let (x, y) = find(&ui, HitAction::ResmonTitle);
        ui.on_left_click(x, y, now);
        ui.on_mouse_move(x + 300, y - 400);
        ui.on_left_release();
        ui.on_mouse_move(5, 5);
        ui.render(&mut canvas, &hud);
        let (nx, ny) = find(&ui, HitAction::ResmonTitle);
        assert_eq!((nx, ny), (x + 300, y - 400));
        ui.on_mouse_move(nx, ny);
        assert_eq!(ui.hovered_hit_action(), Some(HitAction::ResmonTitle));

        let (x, y) = find(&ui, HitAction::ResmonFold);
        ui.on_left_click(x, y, now);
        assert!(ui.resmon_window.collapsed);
        ui.render(&mut canvas, &hud);
        let (x, y) = find(&ui, HitAction::ResmonClose);
        ui.on_left_click(x, y, now);
        assert!(!ui.resmon_hud_open);
        ui.render(&mut canvas, &hud);
        assert!(
            !ui.hit_rects
                .iter()
                .any(|(_, a)| *a == HitAction::ResmonBackdrop)
        );
    }

    #[test]
    #[ignore = "writes PNG pictures"]
    fn write_console_pictures() {
        let dir = std::env::var("CONSOLE_SHOTS")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir().join("americasm-console-shots"));
        std::fs::create_dir_all(&dir).unwrap();
        for (w, h) in [(1280u32, 720u32), (1920, 1080), (3840, 2160)] {
            let (mut ui, _) = open_console();
            ui.console_logs.clear();
            ui.execute_console_command("bind keyboard F5 \"me checks pulse\"");
            ui.push_console_log("[shop] WARNING: no stock file");
            ui.push_console_log("[shop] ERROR: attempt to index a nil value");
            for i in 0..40 {
                ui.execute_console_command(&format!("set test_{i} \"value {i}\""));
            }
            ui.console_input = "bind keyboard F6 \"do test\"".to_owned();
            ui.console_menu = Some(0);
            let mut canvas = OverlayCanvas::new(1, 1);
            canvas.resize_physical(w, h);
            draw(&mut ui, &mut canvas);
            crate::overlay_ui::hero_art::write_rgba_png(
                &dir.join(format!("console_{h}.png")),
                w,
                h,
                &canvas.pixels,
            )
            .unwrap();
        }
        let (mut ui, _) = open_console();
        ui.dev.set_local_dev_flag(true);
        ui.execute_console_command("resmon true");
        let mut canvas = OverlayCanvas::new(1920, 1080);
        for step in 0..60u64 {
            let mut hud = monitor_hud();
            for e in &mut hud.resmon_entries {
                e.avg_us += e.avg_us * (step % 7) / 12;
            }
            ui.record_resmon_sample(&hud.resmon_entries, Instant::now());
        }
        ui.render(&mut canvas, &monitor_hud());
        crate::overlay_ui::hero_art::write_rgba_png(
            &dir.join("resmon.png"),
            1920,
            1080,
            &canvas.pixels,
        )
        .unwrap();
    }
}
