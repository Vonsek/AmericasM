//! In-Game Startup Browser Home screen: cached high-color cinematic hero banner,
//! floating Continue Playing CTA card, and clean 3-column bento row below.

use super::browser_shell::{
    draw_capacity_bar, draw_card_frame, draw_icon, draw_pill_badge, draw_ping_indicator,
    draw_description_or_address, draw_text_box, server_title, draw_text_input_field, text_box_height, wrapped_line_step,
    NavIcon,
};
use super::hero_art::{HeroSurfaceKind, blit_cached_hero};
use super::*;

const FONT: OverlayFont = OverlayFont::Outfit;

/// Draws a crisp anti-aliased favorite star (gold filled when saved, clean outline otherwise).
pub(super) fn favorite_mark(canvas: &mut OverlayCanvas, rect: HitRect, saved: bool) {
    let cx = (rect.x + rect.w / 2) as f32;
    let cy = (rect.y + rect.h / 2) as f32;
    let star = [
        (0.0, -8.5),
        (2.4, -2.6),
        (8.6, -2.6),
        (3.7, 1.4),
        (5.4, 7.6),
        (0.0, 4.0),
        (-5.4, 7.6),
        (-3.7, 1.4),
        (-8.6, -2.6),
        (-2.4, -2.6),
    ];
    if saved {
        canvas.fill_polygon(&star.map(|(x, y)| (cx + x, cy + y)), COL_HEALTH_MID);
    } else {
        for (i, &(x, y)) in star.iter().enumerate() {
            let (u, v) = star[(i + 1) % star.len()];
            canvas.draw_aa_line(cx + x, cy + y, cx + u, cy + v, 1.35, COL_TEXT_SECONDARY);
        }
    }
}

impl StandaloneOverlayUi {
    /// Renders the Home view inside the main content area `(x0, y0, area_w, area_h)`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_browser_home_content(
        &mut self,
        canvas: &mut OverlayCanvas,
        x0: i32,
        y0: i32,
        area_w: i32,
        area_h: i32,
    ) {
        let pad_x = if area_w >= 1100 { 32 } else { 20 };
        let pad_y = if area_h >= 720 { 22 } else { 10 };
        let bottom_pad = 32;
        let content_w = (area_w - pad_x * 2).clamp(520, 1520);
        let cx = x0 + (area_w - content_w) / 2;
        let avail_h = (area_h - pad_y - bottom_pad).max(260);
        let gap = if avail_h >= 760 {
            20
        } else if avail_h >= 500 {
            14
        } else {
            10
        };
        let show_two_rows = avail_h >= 760 && content_w >= 900;
        let (hero_h, pop_h, util_h) = if show_two_rows {
            let pop_h = 248;
            let util_h = 166;
            let hero_h = (avail_h - pop_h - util_h - gap * 2).clamp(320, 480);
            (hero_h, pop_h, util_h)
        } else {
            let max_cards = (avail_h - 140 - gap).max(140);
            let cards_h = (avail_h * 45 / 100).clamp(140, 248).min(max_cards);
            let hero_h = (avail_h - cards_h - gap).clamp(140, 460);
            (hero_h, cards_h, 0)
        };
        let hero_y = y0 + pad_y;
        let compact = hero_h < 270;
        let ultra_compact = hero_h < 216;

        // 1. Full-width cinematic high-color Hero Banner (cached once per resize).
        let hero_rect = HitRect::new(cx, hero_y, content_w, hero_h);
        let radius_phys = canvas.to_phys(3).max(1) as u32;
        blit_cached_hero(
            canvas,
            hero_rect.x,
            hero_rect.y,
            hero_rect.w,
            hero_rect.h,
            |sw, sh| HeroSurfaceKind::HomeBanner {
                w: sw,
                h: sh,
                radius: radius_phys,
                outer_bg: COL_BG_APP,
            },
        );

        let inset = if content_w >= 1040 { 36 } else { 24 };
        let show_floating_card = content_w >= 860 && hero_h >= 240;
        let float_w = if content_w >= 1220 { 376 } else { 324 };
        let left_max_w = if show_floating_card {
            (content_w - inset * 2 - float_w - 28).max(260)
        } else {
            content_w - inset * 2
        };

        // Left hero text stack: bold title -> subtitle -> Browse Servers. The online count lives
        // in the top bar and Direct Connect in the sidebar, so neither repeats here.
        let mut hy = hero_y
            + if ultra_compact {
                14
            } else if compact {
                20
            } else {
                (hero_h - 160).max(26) / 2
            };

        let title_px: u16 = if ultra_compact {
            24
        } else if compact {
            30
        } else if content_w >= 1200 {
            44
        } else {
            36
        };
        canvas.draw_text_clipped(
            cx + inset,
            hy,
            left_max_w,
            super::splash::splash_line(),
            OverlayFont::Display,
            title_px,
            700,
            COL_TEXT_CRISP,
        );
        hy += i32::from(title_px) + if compact { 8 } else { 12 };

        if !compact {
            canvas.draw_text_clipped(
                cx + inset,
                hy,
                left_max_w,
                "Encrypted community servers. Jump straight into live multiplayer worlds.",
                FONT,
                15,
                400,
                COL_LOGO_SILVER,
            );
            hy += 38;
        }

        // Hero CTA: primary Browse Servers.
        let btn_h = if ultra_compact {
            34
        } else if compact {
            38
        } else {
            44
        };
        let browse_w = if compact { 164 } else { 188 };
        let browse_rect = HitRect::new(cx + inset, hy, browse_w, btn_h);
        self.hero_primary_button(
            canvas,
            browse_rect,
            "Browse Servers",
            NavIcon::Play,
            HitAction::SelectTab(BrowserTab::All),
        );

        // Floating Continue Playing CTA card inside right half of Hero Banner.
        if show_floating_card {
            let float_h = (hero_h - 48).clamp(184, 232);
            let float_x = cx + content_w - float_w - inset;
            let float_y = hero_y + hero_h - float_h - 24;
            let float_rect = HitRect::new(float_x, float_y, float_w, float_h);
            self.render_continue_playing_card(canvas, float_rect);
        }

        if show_two_rows {
            // 2. Popular Servers Showcase Strip (top 3 live servers — matches Desktop Launcher).
            let pop_y = hero_y + hero_h + gap;
            self.render_popular_servers_strip(canvas, HitRect::new(cx, pop_y, content_w, pop_h));

            // 3. Lower 2-Column Utility Row: Discover Categories | Host & Client Status.
            let util_y = pop_y + pop_h + gap;
            let discover_w = (content_w - gap) * 56 / 100;
            let host_w = content_w - gap - discover_w;
            self.render_discover_compact_card(canvas, HitRect::new(cx, util_y, discover_w, util_h));
            self.render_host_compact_card(
                canvas,
                HitRect::new(cx + discover_w + gap, util_y, host_w, util_h),
            );
        } else {
            // Compact viewport fallback: 3-Column Bento Row.
            let row_y = hero_y + hero_h + gap;
            let col1_w = (content_w - gap * 2) * 42 / 100;
            let col2_w = (content_w - gap * 2) * 30 / 100;
            let col3_w = content_w - gap * 2 - col1_w - col2_w;

            let popular_rect = HitRect::new(cx, row_y, col1_w, pop_h);
            let discover_rect = HitRect::new(cx + col1_w + gap, row_y, col2_w, pop_h);
            let host_rect = HitRect::new(cx + col1_w + col2_w + gap * 2, row_y, col3_w, pop_h);

            self.render_popular_server_card(canvas, popular_rect);
            self.render_discover_card(canvas, discover_rect);
            self.render_host_card(canvas, host_rect);
        }
    }

    fn hero_primary_button(
        &mut self,
        canvas: &mut OverlayCanvas,
        rect: HitRect,
        label: &str,
        icon: NavIcon,
        action: HitAction,
    ) {
        let hov = self.hover_mix(action);
        let top = mix_rgba(COL_ACTION_TOP, COL_ACTION_HOV_TOP, hov);
        let bot = mix_rgba(COL_ACTION_BOT, COL_ACTION_HOV_BOT, hov);
        canvas.round_rect_sheen(
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            3,
            top,
            bot,
            Some(COL_PAUSE_BRAND_GREEN_DARK),
            None,
        );
        let (tw, th) = canvas.text_size(label, FONT, 15, 600);
        let content_w = 18 + 8 + tw;
        let sx = rect.x + (rect.w - content_w) / 2;
        draw_icon(
            canvas,
            icon,
            sx,
            rect.y + (rect.h - 16) / 2,
            16,
            COL_TEXT_CRISP,
        );
        canvas.draw_text_styled(
            sx + 22,
            rect.y + (rect.h - th) / 2,
            label,
            FONT,
            15,
            600,
            COL_TEXT_CRISP,
        );
        self.hit_rects.push((rect, action));
    }

    fn render_continue_playing_card(&mut self, canvas: &mut OverlayCanvas, rect: HitRect) {
        canvas.round_rect_sheen(
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            3,
            [0x18, 0x1F, 0x29, 0xEE],
            [0x13, 0x18, 0x21, 0xF2],
            Some(COL_BORDER),
            Some(COL_TOP_HIGHLIGHT),
        );
        // Crisp 3px logo-green top accent strip inside card header.
        canvas.fill_rect(rect.x + 16, rect.y + 1, 56, 3, COL_ACCENT_BRAND);

        let x = rect.x + 18;
        let w = rect.w - 36;

        if let Some(saved) = self.browser_store.recent_history(1).into_iter().next() {
            let norm = normalize_server_endpoint(&saved.endpoint);
            let key = norm.to_ascii_lowercase();
            let live = self
                .servers
                .iter()
                .find(|s| normalize_server_endpoint(&s.endpoint).eq_ignore_ascii_case(&norm))
                .cloned();
            let raw_name = live
                .as_ref()
                .map(|s| s.name.as_str())
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| {
                    if saved.name.trim().is_empty() {
                        saved.endpoint.as_str()
                    } else {
                        saved.name.as_str()
                    }
                });
            let full_name = self.display_server_name(raw_name, &saved.endpoint).into_owned();
            let shown_name = server_title(&full_name);
            let is_fav = self.favorites.contains(&key)
                || self.favorites.contains(&saved.endpoint.to_ascii_lowercase());

            canvas.draw_text_styled(
                x,
                rect.y + 16,
                "CONTINUE PLAYING",
                FONT,
                11,
                700,
                COL_BRAND_BRIGHT,
            );
            if let Some(ping) = self.server_pings.get(&key).copied() {
                draw_ping_indicator(canvas, x + w - 68, rect.y + 14, Some(ping));
            }

            let mid_y = rect.y + 40;
            draw_server_monogram(canvas, x, mid_y, 42, shown_name);
            // A long name wraps onto two lines, shrinks to 12 px at most, then takes more
            // lines; the player bar moves down to make room.
            let name_room = text_box_height(
                canvas,
                FONT,
                shown_name,
                w - 54,
                2 * wrapped_line_step(17),
                17,
                600,
            );
            let name_h = draw_text_box(
                canvas,
                x + 54,
                mid_y + 1,
                w - 54,
                name_room,
                shown_name,
                FONT,
                17,
                600,
                COL_TEXT_CRISP,
            );
            // Live capacity bar.
            let cap_y = (mid_y + 54).max(mid_y + 1 + name_h + 12);
            let (players, max_players) = live.as_ref().map_or((0, 0), |s| (s.players, s.max_players));
            let pop_text = if max_players > 0 {
                format!("{players} / {max_players} players")
            } else {
                "Recent session".to_owned()
            };
            canvas.draw_text_clipped(
                x,
                cap_y,
                w - 86,
                &pop_text,
                FONT,
                13,
                500,
                COL_TEXT_PRIMARY,
            );
            if max_players > 0 {
                draw_capacity_bar(canvas, x, cap_y + 20, w, 5, players, max_players);
            }

            let btn_y = rect.y + rect.h - 52;
            let fav_rect = HitRect::new(x, btn_y, 38, 36);
            let fav_hov = self.hover_mix(HitAction::ToggleFavoriteLastRecent);
            canvas.round_rect(
                fav_rect.x,
                fav_rect.y,
                fav_rect.w,
                fav_rect.h,
                3,
                Some(mix_rgba(COL_BG_SURFACE, COL_BG_HOVER, fav_hov)),
                Some(if is_fav { COL_HEALTH_MID } else { COL_BORDER }),
            );
            favorite_mark(canvas, fav_rect, is_fav);
            self.hit_rects
                .push((fav_rect, HitAction::ToggleFavoriteLastRecent));

            self.action_button(
                canvas,
                HitRect::new(x + 48, btn_y, w - 48, 36),
                "Rejoin Server",
                true,
                HitAction::ConnectLastRecent,
            );
        } else {
            // No recent history: sleek Quick Direct Connect card.
            canvas.draw_text_styled(
                x,
                rect.y + 16,
                "QUICK JOIN",
                FONT,
                11,
                700,
                COL_ACCENT_BLUE,
            );
            canvas.draw_text_clipped(
                x,
                rect.y + 38,
                w,
                "Join by server address",
                FONT,
                18,
                600,
                COL_TEXT_CRISP,
            );
            canvas.draw_text_clipped(
                x,
                rect.y + 64,
                w,
                "Enter a hostname or IPv4:port to connect.",
                FONT,
                13,
                400,
                COL_TEXT_SECONDARY,
            );

            let input_rect = HitRect::new(x, rect.y + 94, w, 38);
            let focused = self.direct_connect_focused && !self.direct_connect_open;
            let shown_dc = self.display_direct_connect(&self.direct_connect);
            draw_text_input_field(
                canvas,
                input_rect,
                &shown_dc,
                "play.example.org:30120",
                focused,
                self.hover_mix(HitAction::FocusDirectConnect),
                self.caret_epoch,
                self.accessibility.reduced_motion,
                FONT,
                None,
            );
            self.hit_rects
                .push((input_rect, HitAction::FocusDirectConnect));

            self.action_button(
                canvas,
                HitRect::new(x, rect.y + rect.h - 52, w, 36),
                "Connect",
                true,
                HitAction::ClickConnectButton,
            );
        }
    }

    /// Renders the 3-card Popular Servers strip on 1080p+ Home view.
    fn render_popular_servers_strip(&mut self, canvas: &mut OverlayCanvas, rect: HitRect) {
        let header_h = 28;
        canvas.draw_text_styled(
            rect.x + 2,
            rect.y + 4,
            "POPULAR SERVERS",
            FONT,
            12,
            700,
            COL_TEXT_SECONDARY,
        );
        let view_lbl = "View all servers";
        let (vw, vh) = canvas.text_size(view_lbl, FONT, 12, 600);
        let view_r = HitRect::new(rect.x + rect.w - (vw + 20), rect.y, vw + 20, 26);
        let vhov = self.hover_mix(HitAction::SelectTab(BrowserTab::All));
        if vhov > 0.01 {
            canvas.round_rect(
                view_r.x,
                view_r.y,
                view_r.w,
                view_r.h,
                3,
                Some(mix_rgba(COL_BG_APP, COL_BG_HOVER, vhov)),
                None,
            );
        }
        canvas.draw_text_styled(
            view_r.x + 10,
            view_r.y + (view_r.h - vh) / 2,
            view_lbl,
            FONT,
            12,
            600,
            mix_rgba(COL_ACCENT_BLUE, COL_TEXT_CRISP, vhov),
        );
        self.hit_rects
            .push((view_r, HitAction::SelectTab(BrowserTab::All)));

        let grid_y = rect.y + header_h + 6;
        let card_h = (rect.h - header_h - 6).max(176);
        let visible = self.visible_servers();
        if visible.is_empty() {
            self.render_popular_server_card(canvas, HitRect::new(rect.x, grid_y, rect.w, card_h));
            return;
        }

        // Rank visible servers by player count descending (stable index tiebreak).
        let mut ranked: Vec<(usize, ServerListing)> = visible.into_iter().enumerate().collect();
        ranked.sort_by(|(i, a), (j, b)| b.players.cmp(&a.players).then_with(|| i.cmp(j)));
        let card_count = ranked.len().min(3);
        let gap = 16;
        let card_w = (rect.w - gap * (card_count as i32 - 1)) / card_count as i32;

        for (slot_i, (orig_idx, srv)) in ranked.into_iter().take(card_count).enumerate() {
            let cr = HitRect::new(
                rect.x + slot_i as i32 * (card_w + gap),
                grid_y,
                card_w,
                card_h,
            );
            let card_hov = self.hover_mix(HitAction::ConnectServerRow(orig_idx));
            draw_card_frame(canvas, cr, card_hov * 0.45);
            if slot_i == 0 {
                canvas.fill_rect(cr.x + 18, cr.y + 1, 52, 2, COL_ACCENT_BRAND);
            }

            let x = cr.x + 18;
            let w = cr.w - 36;
            let full_name = self.display_server_name(&srv.name, &srv.endpoint).into_owned();
            let shown_name = server_title(&full_name);
            let norm_key = normalize_server_endpoint(&srv.endpoint).to_ascii_lowercase();
            let is_fav = self.favorites.contains(&norm_key)
                || self.favorites.contains(&srv.endpoint.to_ascii_lowercase());

            // Top header: monogram + name + description (or address).
            let hy = cr.y + 16;
            draw_server_monogram(canvas, x, hy, 40, shown_name);
            let name_h = draw_text_box(
                canvas,
                x + 52,
                hy,
                w - 52,
                text_box_height(canvas, FONT, shown_name, w - 52, 2 * wrapped_line_step(16), 16, 600),
                shown_name,
                FONT,
                16,
                600,
                COL_TEXT_CRISP,
            );
            let name_extra = (name_h - wrapped_line_step(16)).max(0);
            // The description gets the room down to the tags above the player line.
            let sub_y = hy + 22 + name_extra;
            let stat_y = cr.y + cr.h - 86;
            let sub_h = draw_description_or_address(
                canvas,
                x + 52,
                sub_y,
                w - 52,
                stat_y - 8 - 30 - sub_y,
                srv.description.as_deref(),
                None,
                COL_TEXT_SECONDARY,
            );

            // Tag pills row (up to 3 compact tags).
            let tag_y = (hy + 52 + name_extra).max(sub_y + sub_h + 8);
            let mut tx = x;
            for tag in srv.tags.iter().filter(|t| !t.trim().is_empty()).take(3) {
                let (tw, _) = canvas.text_size(tag, FONT, 11, 600);
                let pw = tw + 14;
                if tx + pw > x + w {
                    break;
                }
                let (tbg, tbd, tfg) = if tag.eq_ignore_ascii_case("whitelisted") {
                    ([0x17, 0x26, 0x38, 0xFF], COL_ACCENT_BLUE, COL_ACCENT_BLUE)
                } else {
                    (COL_TAG_BG, COL_BORDER, COL_TAG_TEXT)
                };
                draw_pill_badge(canvas, tx, tag_y, tag, tbg, tbd, tfg);
                tx += pw + 6;
            }

            // Players + ping + capacity bar.
            let pop = format!("{} / {} players", srv.players, srv.max_players);
            canvas.draw_text_clipped(x, stat_y, w - 82, &pop, FONT, 12, 600, COL_TEXT_PRIMARY);
            draw_ping_indicator(
                canvas,
                x + w - 68,
                stat_y - 1,
                self.server_pings.get(&norm_key).copied(),
            );
            draw_capacity_bar(canvas, x, stat_y + 20, w, 5, srv.players, srv.max_players);

            // Footer: favorite star + 1-click Connect.
            let btn_y = cr.y + cr.h - 48;
            let fav_rect = HitRect::new(x, btn_y, 36, 34);
            let fav_hov = self.hover_mix(HitAction::ToggleFavoriteRow(orig_idx));
            canvas.round_rect(
                fav_rect.x,
                fav_rect.y,
                fav_rect.w,
                fav_rect.h,
                3,
                Some(mix_rgba(COL_BG_ROW_ALT, COL_BG_HOVER, fav_hov)),
                Some(if is_fav { COL_HEALTH_MID } else { COL_BORDER }),
            );
            favorite_mark(canvas, fav_rect, is_fav);
            self.hit_rects
                .push((fav_rect, HitAction::ToggleFavoriteRow(orig_idx)));

            self.action_button(
                canvas,
                HitRect::new(x + 44, btn_y, w - 44, 34),
                "Connect",
                slot_i == 0,
                HitAction::ConnectServerRow(orig_idx),
            );
        }
    }

    /// Compact 2x2 Discover Categories card for the lower utility row on 1080p+.
    fn render_discover_compact_card(&mut self, canvas: &mut OverlayCanvas, rect: HitRect) {
        draw_card_frame(canvas, rect, 0.0);
        let x = rect.x + 20;
        let w = rect.w - 40;
        canvas.draw_text_styled(
            x,
            rect.y + 16,
            "DISCOVER BY MODE",
            FONT,
            11,
            700,
            COL_TEXT_SECONDARY,
        );

        let rp_count = self
            .servers
            .iter()
            .filter(|s| BrowserTagFilter::Roleplay.matches(s))
            .count();
        let fr_count = self
            .servers
            .iter()
            .filter(|s| BrowserTagFilter::Freeroam.matches(s))
            .count();
        let wl_count = self.servers.iter().filter(|s| s.is_whitelisted()).count();
        let fav_count = self
            .browser_store
            .favorites()
            .len()
            .max(self.favorites.len());

        let items: [(&str, usize, NavIcon, HitAction); 4] = [
            (
                "Roleplay",
                rp_count,
                NavIcon::Servers,
                HitAction::SetBrowserTag(BrowserTagFilter::Roleplay),
            ),
            (
                "Freeroam",
                fr_count,
                NavIcon::Play,
                HitAction::SetBrowserTag(BrowserTagFilter::Freeroam),
            ),
            (
                "Whitelisted",
                wl_count,
                NavIcon::Shield,
                HitAction::SelectTab(BrowserTab::Whitelisted),
            ),
            (
                "Favorites",
                fav_count,
                NavIcon::Star,
                HitAction::SelectTab(BrowserTab::Favorites),
            ),
        ];

        let cell_gap = 12;
        let cell_w = (w - cell_gap) / 2;
        let cell_h = ((rect.h - 56 - cell_gap) / 2).clamp(38, 48);
        let grid_y = rect.y + 42;

        for (i, (label, count, icon, action)) in items.into_iter().enumerate() {
            let col = (i % 2) as i32;
            let row = (i / 2) as i32;
            let r = HitRect::new(
                x + col * (cell_w + cell_gap),
                grid_y + row * (cell_h + cell_gap),
                cell_w,
                cell_h,
            );
            let hov = self.hover_mix(action);
            canvas.round_rect(
                r.x,
                r.y,
                r.w,
                r.h,
                3,
                Some(mix_rgba(COL_BG_INSET, COL_BG_HOVER, hov)),
                Some(mix_rgba(COL_BORDER, COL_ACCENT_BRAND, hov * 0.7)),
            );
            let icon_col = mix_rgba(COL_TEXT_SECONDARY, COL_BRAND_BRIGHT, hov);
            draw_icon(canvas, icon, r.x + 12, r.y + (r.h - 16) / 2, 16, icon_col);
            let (_, th) = canvas.text_size(label, FONT, 14, 600);
            canvas.draw_text_clipped(
                r.x + 36,
                r.y + (r.h - th) / 2,
                r.w - 84,
                label,
                FONT,
                14,
                600,
                mix_rgba(COL_TEXT_PRIMARY, COL_TEXT_CRISP, hov),
            );
            let count_s = count.to_string();
            let (cw, ch) = canvas.text_size(&count_s, FONT, 12, 600);
            let pill_w = (cw + 14).max(26);
            canvas.round_rect(
                r.x + r.w - pill_w - 10,
                r.y + (r.h - 22) / 2,
                pill_w,
                22,
                11,
                Some(COL_BG_SURFACE),
                Some(COL_BORDER),
            );
            canvas.draw_text_styled(
                r.x + r.w - pill_w - 10 + (pill_w - cw) / 2,
                r.y + (r.h - ch) / 2,
                &count_s,
                FONT,
                12,
                600,
                COL_LOGO_SILVER,
            );
            self.hit_rects.push((r, action));
        }
    }

    /// Compact Host & Diagnostics card for the lower utility row on 1080p+.
    fn render_host_compact_card(&mut self, canvas: &mut OverlayCanvas, rect: HitRect) {
        draw_card_frame(canvas, rect, 0.0);
        let x = rect.x + 20;
        let w = rect.w - 40;
        let y = rect.y + 16;

        canvas.draw_text_styled(x, y, "HOSTING", FONT, 11, 700, COL_TEXT_SECONDARY);
        canvas.draw_text_clipped(
            x,
            y + 26,
            w,
            "Host Your Own Server",
            FONT,
            17,
            600,
            COL_TEXT_CRISP,
        );
        draw_text_box(
            canvas,
            x,
            y + 52,
            w,
            2 * wrapped_line_step(13),
            "Download the free AmericasM server from americasm.tech and run your own.",
            FONT,
            13,
            400,
            COL_TEXT_SECONDARY,
        );

        self.action_button(
            canvas,
            HitRect::new(x, rect.y + rect.h - 50, w, 34),
            "Export Diagnostics (F8)",
            false,
            HitAction::ClickExportDiagnostics,
        );
    }

    fn render_popular_server_card(&mut self, canvas: &mut OverlayCanvas, rect: HitRect) {
        let visible = self.visible_servers();
        let top_server = visible
            .iter()
            .enumerate()
            .max_by(|(i, a), (j, b)| a.players.cmp(&b.players).then_with(|| j.cmp(i)));

        let card_hov = top_server.map_or(0.0, |(idx, _)| {
            self.hover_mix(HitAction::ConnectServerRow(idx))
        });
        draw_card_frame(canvas, rect, card_hov * 0.4);

        let tight = rect.h < 200;
        let x = rect.x + if tight { 14 } else { 20 };
        let w = rect.w - if tight { 28 } else { 40 };
        let y = rect.y + if tight { 12 } else { 18 };

        canvas.draw_text_styled(x, y, "POPULAR NOW", FONT, 11, 700, COL_BRAND_BRIGHT);
        if !tight {
            draw_pill_badge(
                canvas,
                x + w - 76,
                y - 3,
                "FEATURED",
                COL_PILL_ACTIVE_BG,
                COL_ACCENT_BRAND,
                COL_BRAND_BRIGHT,
            );
        }

        let Some((idx, srv)) = top_server else {
            canvas.draw_text_styled(x, y + 26, "Server directory", FONT, 17, 600, COL_TEXT_CRISP);
            draw_wrapped_two_lines(
                canvas,
                x,
                y + 52,
                w,
                self.status_banner
                    .as_deref()
                    .unwrap_or("No live servers discovered yet. Refresh or join directly by address."),
                13,
                COL_TEXT_SECONDARY,
            );
            let btn_h = if tight { 32 } else { 36 };
            self.action_button(
                canvas,
                HitRect::new(x, rect.y + rect.h - btn_h - 12, w, btn_h),
                "Refresh Directory",
                false,
                HitAction::ClickRefresh,
            );
            return;
        };

        let srv = srv.clone();
        let full_name = self.display_server_name(&srv.name, &srv.endpoint).into_owned();
        let shown_name = server_title(&full_name);
        let norm_key = normalize_server_endpoint(&srv.endpoint).to_ascii_lowercase();
        let is_fav = self.favorites.contains(&norm_key)
            || self.favorites.contains(&srv.endpoint.to_ascii_lowercase());

        let header_y = y + if tight { 20 } else { 26 };
        let mono_sz = if tight { 36 } else { 44 };
        draw_server_monogram(canvas, x, header_y, mono_sz, shown_name);
        let name_px = if tight { 16 } else { 19 };
        let btn_h = if tight { 32 } else { 36 };
        let btn_y = rect.y + rect.h - btn_h - 12;
        // A long name wraps onto two lines (then shrinks), as far as the player line allows.
        let name_room = text_box_height(
            canvas,
            FONT,
            shown_name,
            w - mono_sz - 12,
            2 * wrapped_line_step(name_px),
            name_px,
            600,
        );
        let name_h = draw_text_box(
            canvas,
            x + mono_sz + 12,
            header_y,
            w - mono_sz - 12,
            name_room,
            shown_name,
            FONT,
            name_px,
            600,
            COL_TEXT_CRISP,
        );
        let name_extra = (name_h - wrapped_line_step(name_px)).max(0);
        let sub_y = header_y + if tight { 20 } else { 25 } + name_extra;
        let stat_y = (header_y + mono_sz + 10).max(sub_y + 24).min(btn_y - 30);
        // The description preview only shows when it has a line of its own above the players.
        if sub_y + 16 <= stat_y - 4 {
            draw_description_or_address(
                canvas,
                x + mono_sz + 12,
                sub_y,
                w - mono_sz - 12,
                stat_y - 4 - sub_y,
                srv.description.as_deref(),
                None,
                COL_TEXT_SECONDARY,
            );
        }

        // Live capacity bar + ping indicator.
        let pop = format!("{} / {} players", srv.players, srv.max_players);
        canvas.draw_text_clipped(x, stat_y, w - 88, &pop, FONT, 12, 600, COL_TEXT_PRIMARY);
        draw_ping_indicator(
            canvas,
            x + w - 70,
            stat_y - 1,
            self.server_pings.get(&norm_key).copied(),
        );
        draw_capacity_bar(canvas, x, stat_y + 18, w, 5, srv.players, srv.max_players);

        let fav_rect = HitRect::new(x, btn_y, 36, btn_h);
        let fav_hov = self.hover_mix(HitAction::ToggleFavoriteRow(idx));
        canvas.round_rect(
            fav_rect.x,
            fav_rect.y,
            fav_rect.w,
            fav_rect.h,
            3,
            Some(mix_rgba(COL_BG_ROW_ALT, COL_BG_HOVER, fav_hov)),
            Some(if is_fav { COL_HEALTH_MID } else { COL_BORDER }),
        );
        favorite_mark(canvas, fav_rect, is_fav);
        self.hit_rects
            .push((fav_rect, HitAction::ToggleFavoriteRow(idx)));

        self.action_button(
            canvas,
            HitRect::new(x + 44, btn_y, w - 44, btn_h),
            "Connect",
            true,
            HitAction::ConnectServerRow(idx),
        );
    }

    fn render_discover_card(&mut self, canvas: &mut OverlayCanvas, rect: HitRect) {
        draw_card_frame(canvas, rect, 0.0);
        let x = rect.x + 18;
        let w = rect.w - 36;
        canvas.draw_text_styled(x, rect.y + 18, "DISCOVER", FONT, 11, 700, COL_TEXT_SECONDARY);

        let rp_count = self
            .servers
            .iter()
            .filter(|s| BrowserTagFilter::Roleplay.matches(s))
            .count();
        let fr_count = self
            .servers
            .iter()
            .filter(|s| BrowserTagFilter::Freeroam.matches(s))
            .count();
        let wl_count = self.servers.iter().filter(|s| s.is_whitelisted()).count();
        let fav_count = self
            .browser_store
            .favorites()
            .len()
            .max(self.favorites.len());

        let rows: [(&str, usize, NavIcon, HitAction); 4] = [
            (
                "Roleplay",
                rp_count,
                NavIcon::Servers,
                HitAction::SetBrowserTag(BrowserTagFilter::Roleplay),
            ),
            (
                "Freeroam",
                fr_count,
                NavIcon::Play,
                HitAction::SetBrowserTag(BrowserTagFilter::Freeroam),
            ),
            (
                "Whitelisted",
                wl_count,
                NavIcon::Shield,
                HitAction::SelectTab(BrowserTab::Whitelisted),
            ),
            (
                "Favorites",
                fav_count,
                NavIcon::Star,
                HitAction::SelectTab(BrowserTab::Favorites),
            ),
        ];

        let list_top = rect.y + if rect.h < 200 { 32 } else { 40 };
        let row_h = ((rect.h - (list_top - rect.y) - 8) / 4).clamp(26, 46);
        for (i, (label, count, icon, action)) in rows.into_iter().enumerate() {
            let r = HitRect::new(x - 4, list_top + i as i32 * row_h, w + 8, row_h - 4);
            let hov = self.hover_mix(action);
            if hov > 0.01 {
                canvas.round_rect(
                    r.x,
                    r.y,
                    r.w,
                    r.h,
                    3,
                    Some(mix_rgba(COL_BG_CARD, COL_BG_HOVER, hov)),
                    None,
                );
            }
            if i > 0 {
                canvas.fill_rect(r.x + 8, r.y - 2, r.w - 16, 1, [0x24, 0x2F, 0x3E, 0xFF]);
            }
            let icon_col = mix_rgba(COL_TEXT_SECONDARY, COL_BRAND_BRIGHT, hov);
            draw_icon(canvas, icon, r.x + 10, r.y + (r.h - 16) / 2, 16, icon_col);
            let (_, th) = canvas.text_size(label, FONT, 14, 500);
            canvas.draw_text_clipped(
                r.x + 34,
                r.y + (r.h - th) / 2,
                r.w - 80,
                label,
                FONT,
                14,
                500,
                mix_rgba(COL_TEXT_PRIMARY, COL_TEXT_CRISP, hov),
            );
            let count_s = count.to_string();
            let (cw, ch) = canvas.text_size(&count_s, FONT, 12, 600);
            let pill_w = (cw + 14).max(26);
            canvas.round_rect(
                r.x + r.w - pill_w - 8,
                r.y + (r.h - 22) / 2,
                pill_w,
                22,
                11,
                Some(COL_BG_INSET),
                Some(COL_BORDER),
            );
            canvas.draw_text_styled(
                r.x + r.w - pill_w - 8 + (pill_w - cw) / 2,
                r.y + (r.h - ch) / 2,
                &count_s,
                FONT,
                12,
                600,
                COL_LOGO_SILVER,
            );
            self.hit_rects.push((r, action));
        }
    }

    fn render_host_card(&mut self, canvas: &mut OverlayCanvas, rect: HitRect) {
        draw_card_frame(canvas, rect, 0.0);
        let tight = rect.h < 200;
        let x = rect.x + if tight { 14 } else { 20 };
        let w = rect.w - if tight { 28 } else { 40 };
        let y = rect.y + if tight { 12 } else { 18 };
        let btn_h = if tight { 32 } else { 36 };
        let btn_y = rect.y + rect.h - btn_h - 12;

        canvas.draw_text_styled(x, y, "HOSTING", FONT, 11, 700, COL_TEXT_SECONDARY);
        canvas.draw_text_clipped(
            x,
            y + if tight { 20 } else { 24 },
            w,
            "Host Your Own Server",
            FONT,
            if tight { 15 } else { 17 },
            600,
            COL_TEXT_CRISP,
        );
        draw_wrapped_two_lines(
            canvas,
            x,
            y + if tight { 44 } else { 50 },
            w,
            "Download the free AmericasM server from americasm.tech and run your own.",
            12,
            COL_TEXT_SECONDARY,
        );

        self.action_button(
            canvas,
            HitRect::new(x, btn_y, w, btn_h),
            "Export Diagnostics (F8)",
            false,
            HitAction::ClickExportDiagnostics,
        );
    }
}
