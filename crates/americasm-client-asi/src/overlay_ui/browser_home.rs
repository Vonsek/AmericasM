//! Startup layout and the indexed cover shared with the default join screen.
use super::*;

const SEA: [u8; 4] = [18, 35, 53, 255];
const PAPER: [u8; 4] = [255, 248, 233, 255];
const FONT: OverlayFont = OverlayFont::Outfit;

/// Flat, indexed artwork. No decoder or filesystem access in the render loop.
/// The palette is the 256 BGRA entries at the end of the FFmpeg pal8 frame.
pub(super) fn causeway(canvas: &mut OverlayCanvas, rect: HitRect, angled: bool) {
    const WIDTH: usize = 880;
    const HEIGHT: usize = 400;
    const AREA: usize = WIDTH * HEIGHT;
    const ART: &[u8; AREA + 1024] = include_bytes!("../../../../assets/causeway.pal8");
    let left = canvas.to_phys(rect.x);
    let top = canvas.to_phys(rect.y);
    let right = canvas.to_phys(rect.x + rect.w);
    let bottom = canvas.to_phys(rect.y + rect.h);
    if left < 0
        || top < 0
        || right > canvas.phys_width as i32
        || bottom > canvas.phys_height as i32
        || left >= right
        || top >= bottom
    {
        return;
    }
    let w = (right - left) as usize;
    let h = (bottom - top) as usize;
    let sw = WIDTH.min(w * HEIGHT / h).max(1);
    let sh = HEIGHT.min(h * WIDTH / w).max(1);
    let offset = (WIDTH - sw) * 2 / 3;
    let stride = canvas.phys_width as usize;
    canvas.mark_drawn(left as u32, top as u32, right as u32, bottom as u32);
    let columns: Vec<_> = (0..w).map(|x| offset + x * sw / w).collect();
    for y in 0..h {
        let start = (top as usize + y) * stride + left as usize;
        let cut = if angled { (h - y) / 3 } else { 0 }.min(w);
        let src = ((HEIGHT - sh) / 2 + y * sh / h) * WIDTH;
        let row = &mut canvas.pixels[(start + cut) * 4..(start + w) * 4];
        for (dst, &x) in row.chunks_exact_mut(4).zip(&columns[cut..]) {
            let p = AREA + usize::from(ART[src + x]) * 4;
            dst.copy_from_slice(&[ART[p + 2], ART[p + 1], ART[p], 255]);
        }
    }
}

pub(super) fn favorite_mark(canvas: &mut OverlayCanvas, rect: HitRect, saved: bool) {
    let cx = (rect.x + rect.w / 2) as f32;
    let cy = (rect.y + rect.h / 2) as f32;
    let star = [
        (0., -10.),
        (3., -3.),
        (10., -3.),
        (5., 2.),
        (6., 9.),
        (0., 5.),
        (-6., 9.),
        (-5., 2.),
        (-10., -3.),
        (-3., -3.),
    ];
    if saved {
        canvas.fill_polygon(&star.map(|(x, y)| (cx + x, cy + y)), COL_HEALTH_MID);
    } else {
        for (i, (x, y)) in star.iter().enumerate() {
            let (u, v) = star[(i + 1) % star.len()];
            canvas.draw_line(
                (cx + x) as i32,
                (cy + y) as i32,
                (cx + u) as i32,
                (cy + v) as i32,
                1,
                COL_TEXT_MUTED,
            );
        }
    }
}

impl StandaloneOverlayUi {
    pub(super) fn render_browser_home(
        &mut self,
        canvas: &mut OverlayCanvas,
        w: i32,
        h: i32,
        content_y: i32,
        total_servers: usize,
        total_players: usize,
    ) {
        let width = (w - 48).clamp(600, 1440);
        let x = (w - width) / 2;
        let available = h - content_y - 28;
        let gap = (available / 32).clamp(10, 24);
        let panel_h = (available / 3).clamp(180, 232);
        let footer_h = 50;
        let cover_h = (available - panel_h - footer_h - 4 * gap).clamp(100, 420);
        let y = content_y + ((available - panel_h - footer_h - cover_h - gap * 2) / 2).max(4);
        let compact = cover_h < 220;
        let inset = (width / 32).clamp(18, 44);
        canvas.fill_rect(x, y, width, cover_h, SEA);
        let art_x = x + width * 44 / 100;
        causeway(
            canvas,
            HitRect::new(art_x, y, x + width - art_x, cover_h),
            true,
        );
        let label_size = if compact {
            28
        } else {
            (width / 23).clamp(32, 60) as u16
        };
        let row = i32::from(label_size) + 3;
        let first = y + if compact {
            (cover_h - 86) / 2
        } else {
            (cover_h - row * 2 - 76) / 2
        };
        canvas.draw_text_styled(
            x + inset,
            first,
            if compact {
                "Choose a server"
            } else {
                "Where do you"
            },
            FONT,
            label_size,
            700,
            PAPER,
        );
        if !compact {
            canvas.draw_text_styled(
                x + inset,
                first + row,
                "want to play?",
                FONT,
                label_size,
                700,
                PAPER,
            );
        }
        let btn_y = first + if compact { 48 } else { row * 2 + 24 };
        let browse = HitRect::new(
            x + inset,
            btn_y,
            if width < 1000 { 142 } else { 172 },
            if compact { 34 } else { 44 },
        );
        self.action_button(
            canvas,
            browse,
            "Browse servers",
            true,
            HitAction::SelectTab(BrowserTab::All),
        );
        let info_x = browse.x + browse.w + 16;
        let online = format!("{total_players} online");
        let count = if total_servers == 1 {
            "1 server".to_owned()
        } else {
            format!("{total_servers} servers")
        };
        let info_y = btn_y + browse.h / 2;
        canvas.draw_text_clipped(
            info_x,
            info_y - 18,
            art_x - info_x,
            &online,
            FONT,
            14,
            600,
            COL_TEXT_CRISP,
        );
        canvas.draw_text_clipped(
            info_x,
            info_y,
            art_x - info_x,
            &count,
            FONT,
            13,
            500,
            COL_TEXT_MUTED,
        );

        let panel_y = y + cover_h + gap;
        let short_w = width / 4;
        let last_w = (width - short_w - 2 * gap) / 2;
        let last = HitRect::new(x, panel_y, last_w, panel_h);
        let featured = HitRect::new(
            x + last_w + gap,
            panel_y,
            width - last_w - short_w - 2 * gap,
            panel_h,
        );
        let quick = HitRect::new(x + width - short_w, panel_y, short_w, panel_h);
        for r in [last, featured, quick] {
            canvas.fill_rect(r.x, r.y, r.w, r.h, COL_BG_SURFACE);
            canvas.stroke_rect(r.x, r.y, r.w, r.h, 1, COL_CONSOLE_BORDER);
        }
        if let Some(saved) = self.browser_store.recent_history(1).first() {
            self.server_panel(canvas, last, None, &saved.name, &saved.endpoint, None);
        } else {
            self.address_panel(canvas, last);
        }
        let visible = self.visible_servers();
        if let Some((idx, srv)) = visible
            .iter()
            .enumerate()
            .max_by(|(i, a), (j, b)| a.players.cmp(&b.players).then_with(|| j.cmp(i)))
        {
            self.server_panel(
                canvas,
                featured,
                Some(srv),
                &srv.name,
                &srv.endpoint,
                Some(idx),
            );
        } else {
            canvas.draw_text_styled(
                featured.x + 18,
                panel_y + 16,
                "Server directory",
                FONT,
                20,
                600,
                PAPER,
            );
            draw_wrapped_two_lines(
                canvas,
                featured.x + 18,
                panel_y + 54,
                featured.w - 36,
                self.status_banner
                    .as_deref()
                    .unwrap_or("No servers to show. Check your filters or connect by address."),
                15,
                COL_TEXT_MUTED,
            );
            self.action_button(
                canvas,
                HitRect::new(featured.x + 18, panel_y + panel_h - 52, featured.w - 36, 36),
                "Refresh directory",
                false,
                HitAction::ClickRefresh,
            );
        }

        let favorites = self
            .browser_store
            .favorites()
            .len()
            .max(self.favorites.len());
        let history = self.browser_store.recent_history(32).len();
        let private = self.servers.iter().filter(|s| s.is_whitelisted()).count();
        let rows = [
            ("Direct connect", None, HitAction::FocusDirectConnect),
            (
                "Favorites",
                Some(favorites),
                HitAction::SelectTab(BrowserTab::Favorites),
            ),
            (
                "History",
                Some(history),
                HitAction::SelectTab(BrowserTab::Recent),
            ),
            (
                "Whitelisted",
                Some(private),
                HitAction::SelectTab(BrowserTab::Whitelisted),
            ),
        ];
        let step = (quick.h - 12) / 4;
        for (idx, (label, count, action)) in rows.into_iter().enumerate() {
            let r = HitRect::new(
                quick.x + 6,
                panel_y + 6 + idx as i32 * step,
                quick.w - 12,
                step,
            );
            if r.contains(self.cursor_x, self.cursor_y) {
                canvas.fill_rect(r.x, r.y, r.w, r.h, COL_BG_HOVER);
            }
            if idx > 0 {
                canvas.fill_rect(r.x + 12, r.y, r.w - 24, 1, COL_CONSOLE_BORDER);
            }
            let top = r.y + (step - 18) / 2;
            canvas.draw_text_clipped(
                r.x + 12,
                top,
                r.w - 65,
                label,
                FONT,
                15,
                500,
                COL_TEXT_PRIMARY,
            );
            if let Some(n) = count {
                let text = n.to_string();
                let (tw, _) = OverlayCanvas::measure_text(&text, FONT, 15, 600);
                canvas.draw_text_styled(
                    r.x + r.w - 14 - tw,
                    top,
                    &text,
                    FONT,
                    15,
                    600,
                    COL_TAG_TEXT,
                );
            }
            self.hit_rects.push((r, action));
        }
        let foot = panel_y + panel_h + gap;
        canvas.draw_text_styled(
            x,
            foot + 3,
            "Host your own server",
            FONT,
            16,
            600,
            COL_TEXT_PRIMARY,
        );
        canvas.draw_text_clipped(
            x,
            foot + 26,
            width - 230,
            "Run americasm-server --init to create a server configuration.",
            FONT,
            14,
            400,
            COL_TEXT_MUTED,
        );
        self.action_button(
            canvas,
            HitRect::new(x + width - 206, foot + 5, 206, 38),
            "Export diagnostics (F8)",
            false,
            HitAction::ClickExportDiagnostics,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn server_panel(
        &mut self,
        canvas: &mut OverlayCanvas,
        rect: HitRect,
        live: Option<&ServerListing>,
        saved_name: &str,
        endpoint: &str,
        row: Option<usize>,
    ) {
        let x = rect.x + 18;
        let width = rect.w - 36;
        let top = rect.y + 14;
        let live = live.or_else(|| {
            let ep = normalize_server_endpoint(endpoint);
            self.servers
                .iter()
                .find(|s| normalize_server_endpoint(&s.endpoint).eq_ignore_ascii_case(&ep))
        });
        let name = live
            .map(|s| s.name.as_str())
            .filter(|n| !n.trim().is_empty())
            .unwrap_or(saved_name);
        let name = if name.trim().is_empty() {
            endpoint
        } else {
            name
        };
        let key = normalize_server_endpoint(endpoint).to_ascii_lowercase();
        let favorite = self.favorites.contains(&key)
            || self.favorites.contains(&endpoint.to_ascii_lowercase());
        let (heading, connect, save) = match row {
            Some(i) => (
                "Popular now",
                HitAction::ConnectServerRow(i),
                HitAction::ToggleFavoriteRow(i),
            ),
            None => (
                "Last played",
                HitAction::ConnectLastRecent,
                HitAction::ToggleFavoriteLastRecent,
            ),
        };
        canvas.draw_text_styled(x, top, heading, FONT, 15, 500, COL_TEXT_MUTED);
        let offset = if rect.h >= 208 { 12 } else { 0 };
        let title = top + 26 + offset;
        let (name_x, name_w) = if width >= 340 {
            draw_server_monogram(canvas, x, title, 44, name);
            (x + 56, width - 56)
        } else {
            (x, width)
        };
        canvas.draw_text_clipped(name_x, title, name_w, name, FONT, 21, 600, COL_TEXT_CRISP);
        canvas.draw_text_clipped(
            name_x,
            title + 27,
            name_w,
            endpoint,
            OverlayFont::Consolas,
            13,
            400,
            COL_TEXT_MUTED,
        );
        let status_y = title + 52 + offset;
        let population = live.map_or_else(
            || "Not listed".to_owned(),
            |s| format!("{} / {} players", s.players, s.max_players),
        );
        canvas.draw_text_clipped(
            x,
            status_y,
            width - 74,
            &population,
            FONT,
            14,
            500,
            COL_TEXT_PRIMARY,
        );
        if let Some(ms) = self.server_pings.get(&key) {
            let (ping, color) = format_ping_badge(Some(*ms));
            let (tw, _) = OverlayCanvas::measure_text(&ping, FONT, 14, 600);
            canvas.draw_text_styled(x + width - tw, status_y, &ping, FONT, 14, 600, color);
        }
        let button_y = rect.y + rect.h - 52;
        let fav = HitRect::new(x, button_y, 42, 36);
        let bg = if fav.contains(self.cursor_x, self.cursor_y) {
            COL_BG_HOVER
        } else {
            COL_BG_ROW_ALT
        };
        canvas.fill_rect(x, button_y, 42, 36, bg);
        favorite_mark(canvas, fav, favorite);
        self.hit_rects.push((fav, save));
        self.action_button(
            canvas,
            HitRect::new(x + 52, button_y, width - 52, 36),
            if row.is_some() { "Connect" } else { "Rejoin" },
            false,
            connect,
        );
    }

    fn address_panel(&mut self, canvas: &mut OverlayCanvas, rect: HitRect) {
        let x = rect.x + 18;
        let width = rect.w - 36;
        canvas.draw_text_styled(
            x,
            rect.y + 14,
            "Join by address",
            FONT,
            20,
            600,
            COL_TEXT_CRISP,
        );
        canvas.draw_text_clipped(
            x,
            rect.y + 44,
            width,
            "Enter a hostname or IP and port.",
            FONT,
            14,
            400,
            COL_TEXT_MUTED,
        );
        let field = HitRect::new(x, rect.y + (rect.h - 36) / 2, width, 36);
        let focused = self.direct_connect_focused && !self.direct_connect_open;
        let border = if focused { COL_ACCENT_BLUE } else { COL_BORDER };
        canvas.fill_rect(x, field.y, width, field.h, COL_BG_APP);
        canvas.stroke_rect(x, field.y, width, field.h, 1, border);
        let placeholder = self.direct_connect.is_empty() && !focused;
        let display = if placeholder {
            "play.example.org:30120".to_owned()
        } else if focused && ((self.caret_epoch.elapsed().as_millis() / 500) & 1) == 0 {
            format!("{}|", self.direct_connect)
        } else {
            self.direct_connect.clone()
        };
        canvas.draw_text_clipped(
            x + 10,
            field.y + 9,
            width - 20,
            &display,
            FONT,
            14,
            500,
            if placeholder {
                COL_TEXT_MUTED
            } else {
                COL_TEXT_PRIMARY
            },
        );
        self.hit_rects.push((field, HitAction::FocusDirectConnect));
        self.action_button(
            canvas,
            HitRect::new(x, rect.y + rect.h - 52, width, 36),
            "Direct connect",
            false,
            HitAction::ClickConnectButton,
        );
    }
}
