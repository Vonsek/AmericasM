use super::*;
use std::ops::Range;

/// Starts a colour run in a chat line: this mark, then the colour as six hex digits. Lines get
/// marks from `^0`-`^9` codes and from a script message's `color`.
pub(crate) const COLOR_MARK: char = '\u{E000}';
/// Bytes a colour mark takes.
const MARK_LEN: usize = 3 + 6;
/// The colours of the `^0`-`^9` codes.
const CODE_COLORS: [[u8; 3]; 10] = [
    [255, 255, 255],
    [245, 65, 65],
    [97, 201, 89],
    [255, 214, 66],
    [72, 140, 255],
    [90, 200, 250],
    [196, 112, 255],
    [255, 255, 255],
    [190, 40, 40],
    [255, 105, 180],
];
/// The chat window: grey-blue and see-through, text at the top. Below it a solid dark input
/// bar with a thin orange top line and an arrow.
const CHAT_WINDOW: [u8; 4] = [52, 73, 94, 166];
const CHAT_INPUT: [u8; 4] = [44, 62, 80, 245];
const CHAT_INPUT_LINE: [u8; 4] = [230, 126, 34, 255];
/// Text shadow under every chat line.
const CHAT_SHADOW: [u8; 4] = [0, 0, 0, 170];

/// The input bar with its orange top line and the arrow. Returns the text's x.
fn draw_input_bar(canvas: &mut OverlayCanvas, x: i32, iy: i32, width: i32, opacity: f32) -> i32 {
    canvas.fill_rect(x, iy, width, 30, apply_hud_opacity(CHAT_INPUT, opacity));
    canvas.fill_rect(x, iy, width, 1, apply_hud_opacity(CHAT_INPUT_LINE, opacity));
    // A right-pointing arrow, 9 px wide and 13 px tall.
    let arrow = apply_hud_opacity([240, 240, 240, 255], opacity);
    for row in 0..13 {
        let w = 9 - (row - 6i32).abs() * 3 / 2;
        canvas.fill_rect(x + 9, iy + 9 + row, w.max(1), 1, arrow);
    }
    x + 28
}

static BUILTIN_CHAT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Shows or hides the built-in chat (the server's `defaultchat`). Hidden, its key does not
/// open it and a server's own chat resource takes its place.
pub(crate) fn set_builtin_chat(on: bool) {
    BUILTIN_CHAT.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the built-in chat is shown (on unless the server turned it off).
pub(crate) fn builtin_chat() -> bool {
    BUILTIN_CHAT.load(std::sync::atomic::Ordering::Relaxed)
}

/// The mark that starts a run of colour `rgb`.
pub(crate) fn color_mark(rgb: [u8; 3]) -> String {
    format!("{COLOR_MARK}{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2])
}

/// The colour of a mark at `text[at..]`, if one starts there.
fn mark_at(text: &str, at: usize) -> Option<[u8; 3]> {
    let hex = text.get(at..)?.strip_prefix(COLOR_MARK)?.get(..6)?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let v = u32::from_str_radix(hex, 16).ok()?;
    Some([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}

/// `text` with its `^0`-`^9` colour codes turned into colour marks. `^r` goes back to the
/// line's first colour; the style codes `^*`, `^_`, `^~` and `^=` are dropped.
pub(crate) fn with_color_codes(text: &str) -> String {
    if !text.contains('^') {
        return text.to_owned();
    }
    let base = mark_at(text, 0).unwrap_or(CODE_COLORS[0]);
    let mut out = String::with_capacity(text.len() + 16);
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '^' {
            match chars.peek().copied() {
                Some(d @ '0'..='9') => {
                    out.push_str(&color_mark(CODE_COLORS[d as usize - '0' as usize]));
                    chars.next();
                    continue;
                }
                Some('r') => {
                    out.push_str(&color_mark(base));
                    chars.next();
                    continue;
                }
                Some('*' | '_' | '~' | '=') => {
                    chars.next();
                    continue;
                }
                _ => {}
            }
        }
        out.push(ch);
    }
    out
}

/// What a chat line reads, without its colour marks.
pub(crate) fn plain_text(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut at = 0;
    while let Some(ch) = line[at..].chars().next() {
        if mark_at(line, at).is_some() {
            at += MARK_LEN;
            continue;
        }
        out.push(ch);
        at += ch.len_utf8();
    }
    out
}

/// The colour in force at `line[end..]`: the last mark before it.
fn color_before(line: &str, end: usize) -> Option<[u8; 3]> {
    let mut color = None;
    let mut at = 0;
    while at < end {
        if let Some(c) = mark_at(line, at) {
            color = Some(c);
            at += MARK_LEN;
            continue;
        }
        at += line[at..].chars().next().map_or(1, char::len_utf8);
    }
    color
}

/// Draws the part `range` of a chat `line` with its colours; text before any mark uses `text_col`.
#[allow(clippy::too_many_arguments)]
fn draw_chat_row(
    canvas: &mut OverlayCanvas,
    x: i32,
    y: i32,
    width: i32,
    line: &str,
    range: Range<usize>,
    text_col: [u8; 4],
    opacity: f32,
) {
    let end = range.start + line[range.clone()].trim_end().len();
    let mut color = color_before(line, range.start);
    let mut pen = x;
    let draw = |canvas: &mut OverlayCanvas, pen: &mut i32, seg: &str, color: Option<[u8; 3]>| {
        if seg.is_empty() || *pen >= x + width {
            return;
        }
        let col = color.map_or(text_col, |[r, g, b]| apply_hud_opacity([r, g, b, 255], opacity));
        let shadow = apply_hud_opacity(CHAT_SHADOW, opacity);
        canvas.draw_text_clipped(*pen + 1, y + 1, x + width - *pen, seg, OverlayFont::SegoeUi, 15, 400, shadow);
        canvas.draw_text_clipped(*pen, y, x + width - *pen, seg, OverlayFont::SegoeUi, 15, 400, col);
        *pen += canvas.text_size(seg, OverlayFont::SegoeUi, 15, 400).0;
    };
    let mut seg_start = range.start;
    let mut at = range.start;
    while at < end {
        if let Some(c) = mark_at(line, at) {
            draw(canvas, &mut pen, &line[seg_start..at], color);
            color = Some(c);
            at += MARK_LEN;
            seg_start = at;
            continue;
        }
        at += line[at..].chars().next().map_or(1, char::len_utf8);
    }
    draw(canvas, &mut pen, &line[seg_start..end.max(seg_start)], color);
}

/// The cached ranges refer to the bounded history. A new message or a changed
/// physical text width invalidates them, moving the camera does not.
#[derive(Default)]
pub(super) struct ChatLayout {
    pub(super) revision: u64,
    pub(super) scroll: usize,
    metrics: Option<TextMetrics>,
    cached_count: usize,
    pending: usize,
    rows: Vec<(usize, Range<usize>)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TextMetrics {
    width: i32,
    px: u16,
    weight: u16,
}

impl TextMetrics {
    fn new(canvas: &OverlayCanvas, width: i32, size: u16, weight: u16) -> Self {
        Self {
            // Rounding absolute X coordinates can lose one physical pixel.
            width: (canvas.to_phys(width) - 1).max(1),
            px: canvas.physical_font_size(size),
            weight,
        }
    }

    fn advances(self) -> impl FnMut(char) -> i32 {
        let mut cache = glyph_cache_for_run();
        move |ch| {
            get_or_rasterize_glyph(
                cache.as_deref_mut(),
                OverlayFont::SegoeUi,
                self.px,
                self.weight,
                ch,
            )
            .advance
            .max(1)
        }
    }

    fn rows(self, text: &str, mut emit: impl FnMut(Range<usize>)) {
        let mut advance = self.advances();
        let mut start = 0;
        while start < text.len() {
            let mut width = 0;
            let mut word_break = None;
            let mut end = text.len();
            let mut skip = 0;
            for (offset, ch) in text[start..].char_indices() {
                let at = start + offset;
                // A colour mark takes no room and never splits.
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                if ch == COLOR_MARK && mark_at(text, at).is_some() {
                    skip = 6;
                    continue;
                }
                if ch == '\n' {
                    end = at + 1;
                    break;
                }
                width += advance(ch);
                if width > self.width && offset != 0 {
                    end = word_break.unwrap_or(at);
                    break;
                }
                if ch.is_whitespace() {
                    word_break = Some(at + ch.len_utf8());
                }
            }
            if !plain_text(&text[start..end]).trim_end().is_empty() {
                emit(start..end);
            }
            start = end;
        }
    }

    fn prompt(self, input: &str) -> String {
        let mut advance = self.advances();
        let mut space = self.width - advance('>') - advance(' ') - advance('_');
        let mut start = input.len();
        for (index, ch) in input.char_indices().rev() {
            let width = advance(ch);
            if width > space {
                break;
            }
            space -= width;
            start = index;
        }
        if start > 0 {
            space -= advance('…');
            for ch in input[start..].chars() {
                if space >= 0 {
                    break;
                }
                start += ch.len_utf8();
                space += advance(ch);
            }
            format!("> …{}_", &input[start..])
        } else {
            format!("> {input}_")
        }
    }
}

impl StandaloneOverlayUi {
    pub(super) fn append_chat_text(&mut self, chars: impl Iterator<Item = char>) {
        if self.chat_select_all {
            self.chat_input.clear();
            self.chat_select_all = false;
        }
        let remaining = MAX_CHAT_INPUT_LEN.saturating_sub(self.chat_input.chars().count());
        for ch in chars.take(remaining) {
            if self.chat_input.len() + ch.len_utf8() > americasm_proto::MAX_STRING_LEN {
                break;
            }
            self.chat_input.push(ch);
        }
    }

    fn chat_chrome_height(&self) -> i32 {
        if self.chat_open { 44 } else { 14 }
    }

    pub(super) fn render_chat_at(
        &mut self,
        canvas: &mut OverlayCanvas,
        x: i32,
        y: i32,
        max_width: i32,
        opacity: f32,
    ) -> i32 {
        if self.streamer_mode.is_enabled() {
            return self.render_chat_redacted_at(canvas, x, y, max_width, opacity);
        }
        let max_avail = (canvas.width as i32 - x - 20).max(0);
        let width = max_width.min(max_avail);
        let room = canvas.height as i32 - y - 64;
        if width < 50 || room < 44 {
            return y;
        }
        let extra = self.chat_chrome_height();
        let metrics = TextMetrics::new(canvas, width - 20, 15, 400);
        let layout = &mut self.chat_layout;
        if layout.metrics != Some(metrics) || layout.pending > 0 {
            let first_new = self.chat_history.len().saturating_sub(layout.pending);
            if layout.metrics != Some(metrics) {
                layout.metrics = Some(metrics);
                layout.rows.clear();
                layout.cached_count = 0;
            } else {
                let removed = layout.cached_count.saturating_sub(first_new);
                layout.cached_count = first_new;
                layout.rows.retain_mut(|(index, _)| {
                    if *index < removed {
                        return false;
                    }
                    *index -= removed;
                    true
                });
            }
            let start = layout.cached_count;
            for (index, line) in self.chat_history.iter().enumerate().skip(start) {
                metrics.rows(line, |range| {
                    layout.rows.push((index, range));
                    if layout.scroll != 0 && index >= first_new {
                        layout.scroll = layout.scroll.saturating_add(1);
                    }
                });
            }
            layout.cached_count = self.chat_history.len();
            layout.pending = 0;
        }
        // A wide message can hide its own sender even with the history open.
        // Keep the entire newest line when it fits, without resizing a scrolled view.
        let room_rows = ((room - extra) / 20).max(0) as usize;
        let usual = if self.chat_open { 12 } else { 6 };
        let latest = if layout.scroll == 0 {
            layout.rows.len()
                - layout
                    .rows
                    .partition_point(|(index, _)| *index + 1 < self.chat_history.len())
        } else {
            0
        };
        let count = room_rows.min(usual.max(latest));
        layout.scroll = layout.scroll.min(layout.rows.len().saturating_sub(count));
        let end = layout.rows.len() - layout.scroll;
        let visible = &layout.rows[end.saturating_sub(count)..end];
        let lines_h = visible.len() as i32 * 20;
        // Open, the window keeps its full size with the text at the top.
        let rows_h = if self.chat_open { lines_h.max(usual.min(room_rows) as i32 * 20) } else { lines_h };
        let height = rows_h + extra;
        let text_col = apply_hud_opacity(COL_TEXT_PRIMARY, opacity);
        // A message taller than the viewport gets a sender row and an explicit
        // gap. Keep two rows at the tail so one wheel step reaches the gap.
        // Scrolling always uses the original, contiguous history.
        let show_gap = latest > count && count >= 4;
        canvas.round_rect(x, y, width, rows_h + 10, 4, Some(apply_hud_opacity(CHAT_WINDOW, opacity)), None);
        for (row, entry) in visible.iter().enumerate() {
            let (index, range) = if show_gap && row == 0 {
                &layout.rows[end - latest]
            } else {
                entry
            };
            let ty = y + 6 + row as i32 * 20;
            if show_gap && row == 1 {
                canvas.draw_text_clipped(x + 10, ty, width - 20, "…", OverlayFont::SegoeUi, 15, 400, text_col);
            } else {
                let line = &self.chat_history[*index];
                draw_chat_row(canvas, x + 10, ty, width - 20, line, range.clone(), text_col, opacity);
            }
        }
        if self.chat_open {
            let iy = y + rows_h + 12;
            let text_x = draw_input_bar(canvas, x, iy, width, opacity);
            let prompt = TextMetrics::new(canvas, x + width - text_x - 8, 15, 400).prompt(&self.chat_input);
            canvas.draw_text_clipped(
                text_x,
                iy + 6,
                x + width - text_x - 8,
                &prompt,
                OverlayFont::SegoeUi,
                15,
                400,
                text_col,
            );
            if self.chat_input.starts_with('/') {
                let _ = crate::overlay_ui::palette::render_chat_autocomplete_popup(
                    canvas,
                    x + 8,
                    iy + 32,
                    width - 16,
                    &self.chat_input,
                    &self.command_catalog,
                    &self.command_permissions,
                    &self.palette_state.prefs,
                    &self.completion_context,
                );
            }
        }
        y + height
    }

    fn render_chat_redacted_at(
        &mut self,
        canvas: &mut OverlayCanvas,
        x: i32,
        y: i32,
        max_width: i32,
        opacity: f32,
    ) -> i32 {
        use crate::streamer_mode::{PrivateChatPrivacyPolicy, is_private_chat_line};

        let max_avail = (canvas.width as i32 - x - 20).max(0);
        let width = max_width.min(max_avail);
        let room = canvas.height as i32 - y - 64;
        if width < 50 || room < 44 {
            return y;
        }
        let extra = self.chat_chrome_height();
        let metrics = TextMetrics::new(canvas, width - 20, 15, 400);
        let policy = self.streamer_mode.config().private_chat_policy;

        let mut hidden_private = 0usize;
        let mut lines: Vec<String> = Vec::with_capacity(self.chat_history.len() + 1);
        for raw in &self.chat_history {
            if is_private_chat_line(raw) {
                match policy {
                    PrivateChatPrivacyPolicy::Hide => continue,
                    PrivateChatPrivacyPolicy::Minimize => {
                        hidden_private += 1;
                        continue;
                    }
                    PrivateChatPrivacyPolicy::Show => {}
                }
            }
            lines.push(self.streamer_mode.redact_freeform_text(raw).into_owned());
        }
        if hidden_private > 0 {
            lines.push(format!("Private messages hidden ({hidden_private})"));
        }
        if lines.is_empty() && !self.chat_open {
            return y;
        }

        let mut rows: Vec<(usize, Range<usize>)> = Vec::new();
        for (idx, line) in lines.iter().enumerate() {
            metrics.rows(line, |range| rows.push((idx, range)));
        }
        let room_rows = ((room - extra) / 20).max(0) as usize;
        let usual = if self.chat_open { 12 } else { 6 };
        let latest = if self.chat_layout.scroll == 0 && !lines.is_empty() {
            rows.len() - rows.partition_point(|(index, _)| *index + 1 < lines.len())
        } else {
            0
        };
        let count = room_rows.min(usual.max(latest));
        let scroll = self
            .chat_layout
            .scroll
            .min(rows.len().saturating_sub(count));
        let end = rows.len() - scroll;
        let visible = &rows[end.saturating_sub(count)..end];
        let lines_h = visible.len() as i32 * 20;
        // Open, the window keeps its full size with the text at the top.
        let rows_h = if self.chat_open { lines_h.max(usual.min(room_rows) as i32 * 20) } else { lines_h };
        let height = rows_h + extra;
        let text_col = apply_hud_opacity(COL_TEXT_PRIMARY, opacity);
        let show_gap = latest > count && count >= 4;
        canvas.round_rect(x, y, width, rows_h + 10, 4, Some(apply_hud_opacity(CHAT_WINDOW, opacity)), None);
        for (row, entry) in visible.iter().enumerate() {
            let (index, range) = if show_gap && row == 0 {
                &rows[end - latest]
            } else {
                entry
            };
            let ty = y + 6 + row as i32 * 20;
            if show_gap && row == 1 {
                canvas.draw_text_clipped(x + 10, ty, width - 20, "…", OverlayFont::SegoeUi, 15, 400, text_col);
            } else {
                draw_chat_row(canvas, x + 10, ty, width - 20, &lines[*index], range.clone(), text_col, opacity);
            }
        }
        if self.chat_open {
            let iy = y + rows_h + 12;
            let text_x = draw_input_bar(canvas, x, iy, width, opacity);
            let input_shown = if is_private_chat_line(&self.chat_input)
                && policy != PrivateChatPrivacyPolicy::Show
            {
                "*".repeat(self.chat_input.chars().count().min(32))
            } else {
                self.streamer_mode
                    .redact_freeform_text(&self.chat_input)
                    .into_owned()
            };
            let prompt = TextMetrics::new(canvas, x + width - text_x - 8, 15, 400).prompt(&input_shown);
            canvas.draw_text_clipped(
                text_x,
                iy + 6,
                x + width - text_x - 8,
                &prompt,
                OverlayFont::SegoeUi,
                15,
                400,
                text_col,
            );
            if self.chat_input.starts_with('/') {
                let _ = crate::overlay_ui::palette::render_chat_autocomplete_popup(
                    canvas,
                    x + 8,
                    iy + 32,
                    width - 16,
                    &self.chat_input,
                    &self.command_catalog,
                    &self.command_permissions,
                    &self.palette_state.prefs,
                    &self.completion_context,
                );
            }
        }
        y + height
    }

    pub(super) fn render_help(&mut self, canvas: &mut OverlayCanvas, chat_below: bool) -> i32 {
        let Some((text, created)) = &self.help_text else {
            return 20;
        };
        if created.elapsed() >= HELP_TEXT_LIFETIME {
            self.help_text = None;
            return 20;
        }
        let width = 460.min(canvas.width as i32 - 40);
        if width < 40 {
            return 20;
        }
        let x = (canvas.width as i32 - width) / 2;
        let mut rows = Vec::new();
        TextMetrics::new(canvas, width - 28, 14, 600).rows(text, |range| rows.push(range));
        // The help box ends at 26 + 14 + 18 * rows. When the two
        // panels share a column, keep the prompt and four history lines.
        let reserved = if chat_below {
            64 + self.chat_chrome_height() + 4 * 20
        } else {
            0
        };
        let limit = ((canvas.height as i32 - reserved - 40) / 18).max(0) as usize;
        if limit == 0 {
            return 20;
        }
        let omitted = rows.len().saturating_sub(limit);
        let rows = &rows[omitted..];
        let height = 14 + rows.len() as i32 * 18;
        canvas.fill_rect(x, 20, width, height, COL_BG_SURFACE);
        canvas.stroke_rect(x, 20, width, height, 1, COL_ACCENT_BLUE);
        for (i, range) in rows.iter().enumerate() {
            canvas.draw_text_clipped(
                x + 14,
                28 + i as i32 * 18,
                width - 28,
                if i == 0 && omitted > 0 && limit > 1 {
                    "…"
                } else {
                    text[range.clone()].trim_end()
                },
                OverlayFont::SegoeUi,
                14,
                600,
                COL_TEXT_PRIMARY,
            );
        }
        26 + height
    }

    pub(super) fn render_toasts(&mut self, canvas: &mut OverlayCanvas, paused: bool, top: i32) {
        let now = Instant::now();
        self.toasts
            .retain(|(n, created)| now.saturating_duration_since(*created) < toast_lifetime(n));
        let width = 420.min(canvas.width as i32 - 40);
        if paused || self.toasts.is_empty() || width < 40 {
            return;
        }
        let metrics = TextMetrics::new(canvas, width - 24, 14, 600);
        let mut bottom = notice_stack_bottom(canvas.width as i32, canvas.height as i32);
        let mut rows = Vec::new();
        for (notice, _) in self.toasts.iter().rev().take(4) {
            let titled = !notice.title.is_empty();
            rows.clear();
            metrics.rows(&notice.body, |range| rows.push(range));
            let title_h = if titled { 19 } else { 0 };
            let body_rows = rows.len().max(1) as i32;
            let height = 12 + title_h + body_rows * 18;
            let y = bottom - height;
            if y < top + 6 {
                break;
            }
            let accent = match notice.kind {
                NoticeKind::Info => COL_ACCENT_BLUE,
                NoticeKind::Success => COL_STATUS_ONLINE,
                NoticeKind::Warning => COL_HEALTH_MID,
                NoticeKind::Error => COL_DANGER,
            };
            canvas.fill_rect(20, y, width, height, COL_BG_SURFACE);
            canvas.fill_rect(20, y, 3, height, accent);
            canvas.stroke_rect(20, y, width, height, 1, COL_BORDER);
            if titled {
                canvas.draw_text_clipped(
                    32,
                    y + 6,
                    width - 24,
                    &notice.title,
                    OverlayFont::SegoeUi,
                    14,
                    700,
                    accent,
                );
            }
            let body_weight = if titled { 400 } else { 600 };
            for (i, range) in rows.iter().enumerate() {
                canvas.draw_text_clipped(
                    32,
                    y + 7 + title_h + i as i32 * 18,
                    width - 24,
                    notice.body[range.clone()].trim_end(),
                    OverlayFont::SegoeUi,
                    14,
                    body_weight,
                    COL_TEXT_PRIMARY,
                );
            }
            bottom = y - 6;
        }
    }
}

impl ChatLayout {
    pub(super) fn invalidate(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.pending = self.pending.saturating_add(1);
    }
}

#[test]
fn color_codes_become_marks_that_take_no_room() {
    let line = with_color_codes("^1Red ^*bold^r plain");
    assert_eq!(plain_text(&line), "Red bold plain");
    assert_eq!(mark_at(&line, 0), Some(CODE_COLORS[1]));
    assert_eq!(color_before(&line, line.len()), Some(CODE_COLORS[0]));
    let based = format!("{}Ann: ^2hi", color_mark([1, 2, 3]));
    let based = with_color_codes(&based);
    assert_eq!(color_before(&based, based.find("Ann").unwrap()), Some([1, 2, 3]));
    assert_eq!(plain_text(&based), "Ann: hi");
    // Only a mark with six hex digits counts.
    assert_eq!(plain_text("\u{E000}zz"), "\u{E000}zz");

    let metrics = TextMetrics {
        width: 10_000,
        px: 15,
        weight: 400,
    };
    let mut rows = Vec::new();
    metrics.rows(&line, |r| rows.push(r));
    assert_eq!(rows, vec![0..line.len()]);
}

#[test]
fn prompt_retains_the_longest_suffix_that_fits_with_the_ellipsis() {
    let mut metrics = TextMetrics {
        width: 0,
        px: 15,
        weight: 400,
    };
    let expected = "> …Åx_";
    metrics.width = expected.chars().map(metrics.advances()).sum();
    let input = format!("{}Åx", "W".repeat(90));
    assert_eq!(metrics.prompt(&input), expected);
}

#[test]
fn wrapped_history_and_prompt_use_one_cache_lock_each() {
    let metrics = TextMetrics {
        width: 110,
        px: 15,
        weight: 400,
    };
    let text = "Långa meddelanden med flera ord måste få plats i spelchatten.";
    CACHE_LOCKS.set(0);
    let mut count = 0;
    metrics.rows(text, |_| count += 1);
    assert!(count > 1);
    assert_eq!(CACHE_LOCKS.get(), 1);
    let prompt = metrics.prompt(text);
    assert!(prompt.ends_with("._"));
    assert_eq!(CACHE_LOCKS.get(), 2);
}
