//! Painting for the sidebar, the five pages, alerts and toasts.

use std::time::{Duration, Instant};

use americasm_browser::{ApplicationStatus, FormFieldType};
use americasm_installer::hub::HubServerEntry;
use americasm_installer::hub::alerts::{
    AlertBannerViewModel, AvailabilityAlertKind, JoinConfirmationViewModel,
};
use americasm_installer::hub::media::{
    monogram_for_server, sanitize_server_description, validate_discord_invite_url,
    validate_website_url,
};
use americasm_installer::hub::preflight::{PreflightKind, PreflightTone};
use americasm_installer::hub::sanitize_direct_connect_addr;
use americasm_installer::hub::trust::{
    ServerTrustBadges, TrustBadgeKind, is_internal_trust_or_size_tag,
};

use super::gfx::{C, Gfx, R, T, Weight};
use super::ui::{
    self, BG_CANVAS, BG_INSET, BG_INSET_SOFT, BG_RAIL, BG_SIDEBAR, BG_SURFACE, BG_SURFACE_HI,
    BG_TOPBAR, BORDER, BORDER_SUBTLE, Btn, BtnKind, DANGER, GREEN, GREEN_DEEP, GREEN_HI, Icon, Id,
    OK, SILVER, STAR, TEXT, TEXT_2, TEXT_3, TOP_HIGHLIGHT, WARN, WHITE, ease_out, icon, left, ts,
};
use super::{
    Cursor, FILTERS, HEADER_H, Hit, Page, PrefetchUiState, RAIL_W_COMPACT, RAIL_W_FULL, SORTS,
    State, ToastKind, WhitelistAnswer, WhitelistPhase, server_supports_in_launcher_apply,
};

const PAD: f32 = 32.0;
const MAX_W: f32 = 1440.0;
/// Home spreads wider so big monitors don't get empty side gutters.
const HOME_MAX_W: f32 = 1680.0;
const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn input_style(mono: bool) -> T {
    if mono {
        T::new(15.5, Weight::Regular).mono()
    } else {
        T::new(14.5, Weight::Regular)
    }
}

/// Distance from a field's left edge to its text.
pub fn input_text_left(mono: bool) -> f32 {
    if mono { 16.0 } else { 44.0 }
}

// ------------------------------------------------------------------ small helpers

fn hit(st: &mut State, id: Id, r: R) {
    hit_cursor(st, id, r, Cursor::Hand);
}

fn hit_cursor(st: &mut State, id: Id, r: R, cursor: Cursor) {
    let r = match st.clip {
        Some(c) => {
            let x0 = r.x.max(c.x);
            let y0 = r.y.max(c.y);
            let x1 = r.right().min(c.right());
            let y1 = r.bottom().min(c.bottom());
            if x1 <= x0 || y1 <= y0 {
                return;
            }
            R::new(x0, y0, x1 - x0, y1 - y0)
        }
        None => r,
    };
    st.hits.push(Hit { id, r, cursor });
}

fn hover(st: &mut State, id: &Id) -> f32 {
    let on = st.hover.as_ref() == Some(id);
    st.anim.to(id, 0, if on { 1.0 } else { 0.0 }, 16.0)
}

fn press(st: &mut State, id: &Id) -> f32 {
    let on = st.pressed.as_ref() == Some(id) && st.hover.as_ref() == Some(id);
    st.anim.to(id, 1, if on { 1.0 } else { 0.0 }, 30.0)
}

fn focused(st: &State, id: &Id) -> bool {
    st.focus_visible && st.focus.as_ref() == Some(id)
}

#[allow(clippy::too_many_arguments)]
fn button(st: &mut State, g: &mut Gfx, id: Id, r: R, label: &str, ic: Option<Icon>, kind: BtnKind) {
    hit(st, id.clone(), r);
    let b = Btn {
        label,
        icon: ic,
        kind,
        hover: hover(st, &id),
        press: press(st, &id),
        focus: focused(st, &id),
        enabled: true,
    };
    ui::paint_button(g, r, &b);
}

/// Places a button ending at `right` and returns its left edge.
#[allow(clippy::too_many_arguments)]
fn button_rtl(
    st: &mut State,
    g: &mut Gfx,
    id: Id,
    right: f32,
    y: f32,
    h: f32,
    label: &str,
    ic: Option<Icon>,
    kind: BtnKind,
) -> f32 {
    let w = ui::button_width(g, label, ic.is_some()).max(h);
    button(st, g, id, R::new(right - w, y, w, h), label, ic, kind);
    right - w
}

fn card(g: &mut Gfx, r: R) {
    ui::paint_card(g, r, 14.0);
}

fn wrapped(g: &mut Gfx, text: &str, x: f32, y: f32, w: f32, t: T, c: C) -> f32 {
    let t = t.wrap(1.55);
    let (_, h) = g.measure(text, t, w);
    g.text(text, R::new(x, y, w, h + 4.0), t, c);
    h
}

fn content_column(st: &State, max: f32) -> (f32, f32) {
    content_column_in(st.view.x, st.view.w, max)
}

fn content_column_in(area_x: f32, area_w: f32, max: f32) -> (f32, f32) {
    let pad = if area_w < 640.0 { 20.0 } else { PAD };
    let avail = (area_w - pad * 2.0).max(200.0);
    let w = avail.min(max);
    (area_x + pad + (avail - w) / 2.0, w)
}

fn rail_width(window_w: f32) -> f32 {
    if window_w >= 840.0 {
        RAIL_W_FULL
    } else {
        RAIL_W_COMPACT
    }
}

fn server_tags(e: &HubServerEntry, limit: usize) -> Vec<String> {
    e.tags
        .iter()
        .filter(|t| {
            !matches!(
                t.to_ascii_lowercase().as_str(),
                "lan" | "whitelisted" | "whitelist" | "whitelist-apps" | "apply"
            ) && !is_internal_trust_or_size_tag(t)
        })
        .take(limit)
        .map(|t| title_case(t))
        .collect()
}

fn ping_text(e: &HubServerEntry) -> (String, C) {
    match (e.ping_ms, e.online) {
        (Some(ms), _) => (format!("{ms} ms"), ui::ping_color(ms)),
        (None, Some(false)) => ("Offline".to_owned(), TEXT_3),
        _ => ("–".to_owned(), TEXT_3),
    }
}

fn players_text(e: &HubServerEntry) -> String {
    e.players
        .map_or_else(|| "–".to_owned(), |(p, m)| format!("{p} / {m}"))
}

fn is_whitelisted(e: &HubServerEntry) -> bool {
    e.tags
        .iter()
        .any(|t| t.eq_ignore_ascii_case("whitelisted") || t.eq_ignore_ascii_case("whitelist"))
}

fn title_case(s: &str) -> String {
    let mut out = String::new();
    for (i, w) in s
        .split(['-', '_', ' '])
        .filter(|w| !w.is_empty())
        .enumerate()
    {
        if i > 0 {
            out.push(' ');
        }
        let mut cs = w.chars();
        if let Some(f) = cs.next() {
            out.extend(f.to_uppercase());
            out.push_str(cs.as_str());
        }
    }
    out
}

fn server_subtitle(st: &State, e: &HubServerEntry) -> String {
    if let Some(d) = st
        .showcase_for(&e.endpoint)
        .description
        .as_deref()
        .and_then(sanitize_server_description)
    {
        return d.lines().next().unwrap_or_default().to_owned();
    }
    let tags: Vec<String> = e
        .tags
        .iter()
        .filter(|t| {
            !matches!(
                t.to_ascii_lowercase().as_str(),
                "lan" | "whitelisted" | "whitelist" | "whitelist-apps" | "apply"
            ) && !is_internal_trust_or_size_tag(t)
        })
        .take(4)
        .map(|t| title_case(t))
        .collect();
    if !tags.is_empty() {
        return tags.join(" · ");
    }
    if e.lan {
        "Found on your local network".to_owned()
    } else {
        e.endpoint.clone()
    }
}

fn server_icon(st: &mut State, g: &mut Gfx, e: &HubServerEntry, r: R, radius: f32) {
    let sc = st.showcase_for(&e.endpoint);
    if let Some(url) = sc.icon_url.as_deref()
        && let Some(img) = st.media_image(url)
    {
        g.push_round_clip(r, radius);
        g.image_cover(img, r, 0.5, 0.5, 1.0, 1.0);
        g.pop_layer();
        g.round_stroke(r, radius, C::rgb(255, 255, 255).a(0.08), 1.0);
        return;
    }
    let m = monogram_for_server(&e.name, &e.endpoint);
    let (bg, fg) = (C::from_colorref(m.bg_color), C::from_colorref(m.fg_color));
    g.round(r, radius, bg);
    g.round_stroke(r, radius, fg.a(0.22), 1.0);
    if e.lan && e.name.trim().is_empty() {
        let s = r.w * 0.5;
        icon(g, Icon::Lan, r.cx() - s / 2.0, r.cy() - s / 2.0, s, fg);
    } else {
        g.text(
            &m.initials,
            r,
            T::new(r.h * 0.36, Weight::Semi).center(),
            fg,
        );
    }
}

// ------------------------------------------------------------------ frame

pub fn paint(st: &mut State, g: &mut Gfx) {
    let (w, h) = st.size;
    let rw = rail_width(w);
    let main_x = rw;
    let main_w = (w - rw).max(200.0);
    let is_home = st.page == Page::Home;

    // Smooth ~160ms slide-over animation for the Servers Inspector Drawer.
    let insp_target = if st.page == Page::Servers && st.inspector.is_some() {
        1.0
    } else {
        0.0
    };
    st.inspector_t = ui::approach(st.inspector_t, insp_target, st.anim.dt, 18.0);
    if (st.inspector_t - insp_target).abs() > 0.002 {
        st.anim.busy = true;
    } else {
        st.inspector_t = insp_target;
        if st.inspector.is_none() {
            st.inspector_last = None;
        }
    }

    // Home runs its cinematic hero under the transparent top bar; other pages
    // start cleanly below the solid top bar.
    let mut top = if is_home { 0.0 } else { HEADER_H };
    if !is_home {
        top += alert_banner(st, g, R::new(main_x, HEADER_H, main_w, h - HEADER_H));
    }
    st.view = R::new(main_x, top, main_w, h - top);

    // Page transition: a calm fade and short rise.
    st.page_t = ui::approach(st.page_t, 1.0, st.anim.dt, 11.0);
    if st.page_t < 0.999 {
        st.anim.busy = true;
    }
    let t = ease_out(st.page_t);

    let (cur, target) = st.scroll.get(&st.page).copied().unwrap_or((0.0, 0.0));
    let max = (st.content_h - st.view.h).max(0.0);
    let target = target.clamp(0.0, max);
    let cur = ui::approach(cur, target, st.anim.dt, 18.0);
    if (cur - target).abs() > 0.3 {
        st.anim.busy = true;
    }
    st.scroll.insert(st.page, (cur, target));
    let scroll = cur.round();

    st.clip = Some(st.view);
    g.push_clip(st.view);
    g.alpha = t;
    let rise = (1.0 - t) * 12.0;
    let y0 = st.view.y - scroll + rise;
    let height = match st.page {
        Page::Home => home(st, g, y0),
        Page::Servers => servers(st, g, y0),
        Page::Detail => detail(st, g, y0),
        Page::Direct => direct(st, g, y0),
        Page::Settings => settings(st, g, y0),
    };
    g.alpha = 1.0;
    st.content_h = height;
    scrollbar(st, g, scroll);
    g.pop_clip();
    st.clip = None;

    // Pinned slide-over Server Inspector Drawer on the Servers page.
    if st.page == Page::Servers && st.inspector_t > 0.005 {
        paint_inspector_drawer(st, g, st.view);
    }

    let solid = if is_home {
        (scroll / 140.0).clamp(0.0, 1.0)
    } else {
        1.0
    };
    topbar(st, g, main_x, main_w, solid);
    rail(st, g, h, rw);
    toasts(st, g);
}

fn scrollbar(st: &mut State, g: &mut Gfx, scroll: f32) {
    let view = st.view;
    if st.content_h <= view.h + 1.0 {
        return;
    }
    let drawer_inset = if st.page == Page::Servers && view.w >= 860.0 {
        inspector_drawer_w(view.w) * ease_out(st.inspector_t)
    } else {
        0.0
    };
    let frac = view.h / st.content_h;
    let th = (view.h * frac).max(40.0);
    let ty = view.y + (view.h - th) * (scroll / (st.content_h - view.h)).clamp(0.0, 1.0);
    let near = st.anim.to(
        &Id::Back,
        7,
        if st.mouse_near_right() { 1.0 } else { 0.0 },
        10.0,
    );
    g.round(
        R::new(view.right() - drawer_inset - 9.0, ty + 3.0, 5.0, th - 6.0),
        2.5,
        TEXT_3.a(0.28 + 0.38 * near),
    );
}

impl State {
    fn mouse_near_right(&self) -> bool {
        self.mouse.0 > self.view.right() - 60.0 && self.mouse.0 >= 0.0
    }
}

// ------------------------------------------------------------------ Launcher shell (left rail + topbar)

fn rail(st: &mut State, g: &mut Gfx, h: f32, rw: f32) {
    let compact = rw < 120.0;
    let rr = R::new(0.0, 0.0, rw, h);
    g.fill(rr, BG_RAIL);
    g.fill(R::new(rw - 1.0, 0.0, 1.0, h), BORDER);

    // Brand block at top of rail.
    let brand_h = 68.0;
    if compact {
        ui::logo_mark(g, (rw - 32.0) / 2.0, (brand_h - 32.0) / 2.0, 32.0, 1.0);
    } else {
        ui::logo_mark(g, 18.0, (brand_h - 30.0) / 2.0, 30.0, 1.0);
        let brand_t = T::new(18.5, Weight::Semi).track(-0.3);
        let (bw, _) = g.measure("AmericasM", brand_t, 140.0);
        g.text(
            "AmericasM",
            R::new(56.0, 0.0, bw + 4.0, brand_h),
            left(brand_t),
            WHITE,
        );
        let ver: String = VERSION.split('.').take(2).collect::<Vec<_>>().join(".");
        let chip_x = 56.0 + bw + 8.0;
        if chip_x + 34.0 < rw - 10.0 {
            let vc = R::new(chip_x, brand_h / 2.0 - 10.0, 36.0, 20.0);
            g.round(vc, 6.0, GREEN_DEEP.a(0.55));
            g.round_stroke(vc, 6.0, GREEN.a(0.65), 1.0);
            g.text(&ver, vc, T::new(11.0, Weight::Semi).center(), SILVER);
        }
    }
    g.fill(R::new(14.0, brand_h, rw - 28.0, 1.0), BORDER_SUBTLE);

    // Navigation stack.
    let mut y = brand_h + 18.0;
    if !compact {
        g.text(
            "NAVIGATION",
            R::new(20.0, y, rw - 36.0, 16.0),
            left(T::new(10.5, Weight::Semi).track(1.3)),
            TEXT_3,
        );
        y += 24.0;
    }

    let items: [(Page, &str, Icon); 4] = [
        (Page::Home, "Home", Icon::Home),
        (Page::Servers, "Servers", Icon::Globe),
        (Page::Direct, "Direct Connect", Icon::Link),
        (Page::Settings, "Settings", Icon::Sliders),
    ];
    let active_page = if st.page == Page::Detail {
        Page::Servers
    } else {
        st.page
    };
    let item_h = 44.0;
    let item_gap = 6.0;
    let pad_x = 12.0;
    let mut rects = Vec::with_capacity(items.len());
    for i in 0..items.len() {
        rects.push(R::new(
            pad_x,
            y + i as f32 * (item_h + item_gap),
            rw - pad_x * 2.0,
            item_h,
        ));
    }

    // Smooth animated sliding active indicator pill + #5B8E1C left accent bar.
    let ai = items.iter().position(|it| it.0 == active_page).unwrap_or(0);
    let target_y = rects[ai].y;
    let ay = st.anim.to(&Id::Nav(Page::Home), 9, target_y, 18.0);
    let active_r = R::new(pad_x, ay, rw - pad_x * 2.0, item_h);
    g.round(active_r, 10.0, BG_SURFACE);
    g.gradient(
        active_r,
        10.0,
        (active_r.x, active_r.y),
        (active_r.right(), active_r.y),
        &[(0.0, GREEN.a(0.22)), (0.7, GREEN.a(0.03)), (1.0, GREEN.a(0.0))],
    );
    g.round_stroke(active_r, 10.0, BORDER, 1.0);
    g.fill(
        R::new(active_r.x + 10.0, active_r.y + 1.0, (active_r.w - 20.0).max(0.0), 1.0),
        TOP_HIGHLIGHT,
    );
    // Crisp #5B8E1C -> #73B324 vertical active indicator bar.
    let bar_r = R::new(active_r.x + 2.0, active_r.y + 9.0, 3.5, active_r.h - 18.0);
    g.gradient(
        bar_r,
        1.75,
        (bar_r.x, bar_r.y),
        (bar_r.x, bar_r.bottom()),
        &[(0.0, GREEN_HI), (1.0, GREEN)],
    );

    let (srv_count, _) = st.online_counts();
    for (i, (page, label, ic)) in items.iter().enumerate() {
        let r = rects[i];
        let id = Id::Nav(*page);
        hit(st, id.clone(), r);
        let hv = hover(st, &id);
        let active = *page == active_page;
        if !active && hv > 0.01 {
            g.round(r, 10.0, BG_SURFACE_HI.a(0.55 * hv));
        }
        if focused(st, &id) {
            g.round_stroke(r, 10.0, ui::BLUE, 2.0);
        }
        let icon_c = if active {
            GREEN_HI
        } else {
            TEXT_2.mix(WHITE, hv)
        };
        let label_c = if active {
            WHITE
        } else {
            TEXT_2.mix(TEXT, hv)
        };
        if compact {
            icon(g, *ic, r.cx() - 9.5, r.cy() - 9.5, 19.0, icon_c);
        } else {
            icon(g, *ic, r.x + 14.0, r.cy() - 9.0, 18.0, icon_c);
            let badge_reserve = if *page == Page::Servers && srv_count > 0 {
                42.0
            } else {
                12.0
            };
            g.text(
                label,
                R::new(r.x + 42.0, r.y, r.w - 42.0 - badge_reserve, r.h),
                left(T::new(14.5, if active { Weight::Semi } else { Weight::Medium })),
                label_c,
            );
            if *page == Page::Servers && srv_count > 0 {
                let cnt = srv_count.to_string();
                let (cw, _) = g.measure(&cnt, T::new(11.5, Weight::Semi), 40.0);
                let bw = (cw + 12.0).max(24.0);
                let br = R::new(r.right() - bw - 10.0, r.cy() - 10.0, bw, 20.0);
                g.round(
                    br,
                    10.0,
                    if active {
                        GREEN_DEEP.a(0.65)
                    } else {
                        BG_INSET_SOFT
                    },
                );
                g.text(
                    &cnt,
                    br,
                    T::new(11.5, Weight::Semi).center(),
                    if active { SILVER } else { TEXT_2 },
                );
            }
        }
    }

    // Bottom Readiness / Install card.
    let (head, _sub, tone) = st.preflight.sidebar_summary(VERSION);
    let head = if st.installed() {
        head
    } else {
        "Not installed".to_owned()
    };
    let onboarding_pending =
        st.show_onboarding_card() && st.onboarding_steps() != (true, true, true);
    let dot = if !st.installed() || onboarding_pending {
        WARN
    } else {
        match tone {
            PreflightTone::Ready => OK,
            PreflightTone::Warn => WARN,
            PreflightTone::Info => ui::BLUE,
        }
    };
    if compact {
        let r = R::new((rw - 42.0) / 2.0, h - 58.0, 42.0, 42.0);
        let id = Id::StatusPill;
        hit(st, id.clone(), r);
        let hv = hover(st, &id);
        g.round(r, 12.0, BG_CANVAS.mix(BG_SURFACE_HI, hv));
        g.round_stroke(r, 12.0, dot.a(0.45), 1.0);
        if st.preflight.is_checking {
            spinner(st, g, r.cx(), r.cy(), 6.5, dot);
        } else {
            g.circle(r.cx(), r.cy(), 7.0, dot.a(0.22));
            g.circle(r.cx(), r.cy(), 3.8, dot);
        }
        if focused(st, &id) {
            g.round_stroke(r, 12.0, ui::BLUE, 2.0);
        }
    } else {
        let card_h = 66.0;
        let card_r = R::new(12.0, h - card_h - 34.0, rw - 24.0, card_h);
        let id = Id::StatusPill;
        hit(st, id.clone(), card_r);
        let hv = hover(st, &id);
        g.round(card_r, 12.0, BG_CANVAS.mix(BG_SURFACE, hv));
        g.round_stroke(card_r, 12.0, BORDER.mix(dot.a(0.65), 0.35 + hv * 0.4), 1.0);
        if st.preflight.is_checking {
            spinner(st, g, card_r.x + 20.0, card_r.y + 23.0, 6.0, dot);
        } else {
            g.circle(card_r.x + 20.0, card_r.y + 23.0, 6.5, dot.a(0.22));
            g.circle(card_r.x + 20.0, card_r.y + 23.0, 3.5, dot);
        }
        g.text(
            &head,
            R::new(card_r.x + 34.0, card_r.y + 12.0, card_r.w - 44.0, 22.0),
            left(ts::SMALL_M),
            TEXT,
        );
        let sub_line = if !st.installed() {
            "Open Setup to install".to_owned()
        } else if onboarding_pending {
            format!("Setup needed · v{VERSION}")
        } else if st.preflight.is_checking {
            format!("Checking… · v{VERSION}")
        } else if st.preflight.all_ready() {
            format!("Ready to play · v{VERSION}")
        } else {
            format!("Needs attention · v{VERSION}")
        };
        g.text(
            &sub_line,
            R::new(card_r.x + 14.0, card_r.y + 37.0, card_r.w - 28.0, 18.0),
            left(T::new(11.5, Weight::Regular)),
            TEXT_3,
        );
        if focused(st, &id) {
            g.round_stroke(card_r, 12.0, ui::BLUE, 2.0);
        }
        g.text(
            "Singleplayer saves untouched",
            R::new(14.0, h - 24.0, rw - 28.0, 16.0),
            T::new(11.0, Weight::Regular).center(),
            TEXT_3,
        );
    }
}

fn topbar(st: &mut State, g: &mut Gfx, main_x: f32, main_w: f32, solid: f32) {
    let hh = HEADER_H;
    let is_home = st.page == Page::Home;
    if solid > 0.01 {
        g.fill(R::new(main_x, 0.0, main_w, hh), BG_TOPBAR.a(0.95 * solid));
        g.fill(R::new(main_x, hh - 1.0, main_w, 1.0), BORDER.a(solid));
    }

    let pad = if main_w < 640.0 { 20.0 } else { PAD };
    let (servers, players) = st.online_counts();
    let net_label = format!("{servers} live · {players} players");
    let net_t = T::new(12.5, Weight::Medium);
    let (nw, _) = g.measure(&net_label, net_t, 260.0);
    let pill_w = nw + 34.0;

    if !is_home {
        let title = match st.page {
            Page::Home => "Home",
            Page::Servers => "Server Browser",
            Page::Detail => "Server Details",
            Page::Direct => "Direct Connect",
            Page::Settings => "Settings",
        };
        let title_t = T::new(15.5, Weight::Semi);
        let (tw, _) = g.measure(title, title_t, 240.0);
        g.text(
            title,
            R::new(main_x + pad, 0.0, tw + 8.0, hh),
            left(title_t),
            TEXT,
        );
        let pill_x = main_x + pad + tw + 18.0;
        if pill_x + pill_w < main_x + main_w - 170.0 {
            let pr = R::new(pill_x, (hh - 28.0) / 2.0, pill_w, 28.0);
            g.round(pr, 14.0, BG_INSET_SOFT);
            g.round_stroke(pr, 14.0, BORDER, 1.0);
            g.circle(pr.x + 13.0, pr.cy(), 3.5, OK);
            g.text(
                &net_label,
                R::new(pr.x + 23.0, pr.y, pr.w - 30.0, pr.h),
                left(net_t),
                TEXT_2,
            );
        }
        // Compact quick-launch CTA on the right of non-Home pages.
        let cta_label = if st.installed() { "Play now" } else { "Install" };
        let cw = ui::button_width(g, cta_label, true).clamp(112.0, 152.0);
        button(
            st,
            g,
            Id::Play,
            R::new(main_x + main_w - pad - cw, (hh - 36.0) / 2.0, cw, 36.0),
            cta_label,
            Some(Icon::Play),
            BtnKind::Primary,
        );
    } else if main_w >= 460.0 {
        // Subtle floating live status pill over the top-right of Home's hero.
        let pr = R::new(main_x + main_w - pad - pill_w, (hh - 30.0) / 2.0, pill_w, 30.0);
        g.round(pr, 15.0, BG_TOPBAR.a(0.76));
        g.round_stroke(pr, 15.0, BORDER.a(0.85), 1.0);
        g.circle(pr.x + 13.0, pr.cy(), 5.5, OK.a(0.22));
        g.circle(pr.x + 13.0, pr.cy(), 3.2, OK);
        g.text(
            &net_label,
            R::new(pr.x + 24.0, pr.y, pr.w - 32.0, pr.h),
            left(net_t),
            SILVER,
        );
    }
}

fn spinner(st: &mut State, g: &mut Gfx, cx: f32, cy: f32, r: f32, c: C) {
    st.anim.busy = true;
    let t = st.started.elapsed().as_secs_f32();
    let start = t * 5.5;
    let pts: Vec<(f32, f32)> = (0..=18)
        .map(|i| {
            let a = start + i as f32 / 18.0 * 4.2;
            (cx + r * a.cos(), cy + r * a.sin())
        })
        .collect();
    g.polyline(&pts, c, 2.0, false);
}

// ------------------------------------------------------------------ alerts

fn alert_banner(st: &mut State, g: &mut Gfx, content: R) -> f32 {
    let (text, accent, buttons): (String, C, Vec<(Id, &'static str, BtnKind)>) =
        if let Some(p) = st.pending_alert_join.clone() {
            let vm = JoinConfirmationViewModel::from_pending(&p);
            (
                format!("{} {}", vm.heading, vm.prompt),
                ui::BLUE,
                vec![
                    (
                        Id::AlertCancel(p.alert_id),
                        vm.cancel_label,
                        BtnKind::Secondary,
                    ),
                    (
                        Id::AlertConfirm(p.alert_id),
                        vm.confirm_label,
                        BtnKind::Primary,
                    ),
                ],
            )
        } else if let Some(a) = st.alert_tracker.active_alerts().into_iter().next() {
            let vm = AlertBannerViewModel::from_alert(&a);
            let accent = match a.kind {
                AvailabilityAlertKind::ServerCameOnline => OK,
                AvailabilityAlertKind::SlotAvailable { .. } => ui::BLUE,
            };
            (
                vm.title.clone(),
                accent,
                vec![
                    (
                        Id::AlertDismiss(a.alert_id),
                        vm.secondary_action_label,
                        BtnKind::Secondary,
                    ),
                    (
                        Id::AlertJoin(a.alert_id),
                        vm.primary_action_label,
                        BtnKind::Primary,
                    ),
                ],
            )
        } else {
            return 0.0;
        };
    let h = 64.0;
    let r = R::new(
        content.x + 24.0,
        content.y + 14.0,
        content.w - 48.0,
        h - 14.0,
    );
    g.round(r, 12.0, BG_SURFACE_HI);
    g.round(R::new(r.x, r.y, 4.0, r.h), 2.0, accent);
    icon(g, Icon::Bell, r.x + 18.0, r.cy() - 10.0, 20.0, accent);
    let mut right = r.right() - 10.0;
    for (id, label, kind) in buttons.into_iter().rev() {
        right = button_rtl(st, g, id, right, r.y + 8.0, r.h - 16.0, label, None, kind) - 8.0;
    }
    g.text(
        &text,
        R::new(r.x + 50.0, r.y, right - r.x - 60.0, r.h),
        left(ts::BODY_M),
        TEXT,
    );
    h + 4.0
}

// ------------------------------------------------------------------ home

fn home(st: &mut State, g: &mut Gfx, y0: f32) -> f32 {
    let view = st.view;
    let hero_h = (view.w * 0.37)
        .clamp(360.0, 470.0)
        .min((view.h * 0.58).max(350.0));
    hero(st, g, R::new(view.x, y0, view.w, hero_h));
    let (x, cw) = content_column(st, HOME_MAX_W);
    let mut y = y0 + hero_h + 20.0;
    y += alert_banner(st, g, R::new(x - 24.0, y - 14.0, cw + 48.0, 0.0));
    y += onboarding_card(st, g, R::new(x, y, cw, 0.0));
    y += featured_servers(st, g, x, y, cw);
    y += if cw >= 880.0 {
        news_split(st, g, R::new(x, y + 6.0, cw, 0.0))
    } else {
        news(st, g, R::new(x, y + 6.0, cw, 0.0), true)
    } + 8.0;
    y + 40.0 - y0
}

fn onboarding_card(st: &mut State, g: &mut Gfx, r: R) -> f32 {
    if !st.show_onboarding_card() {
        return 0.0;
    }
    let (s1, s2, s3) = st.onboarding_steps();
    let done_count = usize::from(s1) + usize::from(s2) + usize::from(s3);
    let next_step = if !s1 {
        Some(0)
    } else if !s2 {
        Some(1)
    } else if !s3 {
        Some(2)
    } else {
        None
    };

    let pad_x = 22.0;
    let pad_y = 18.0;
    let inner_w = (r.w - pad_x * 2.0).max(200.0);
    let three_col = r.w >= 760.0;
    let header_h = 58.0;
    let gap = 12.0;
    let step_h = if three_col { 142.0 } else { 126.0 };
    let grid_h = if three_col {
        step_h
    } else {
        step_h * 3.0 + gap * 2.0
    };
    let card_h = pad_y + header_h + 12.0 + grid_h + pad_y;
    let card = R::new(r.x, r.y, r.w, card_h);

    ui::paint_card(g, card, 14.0);

    let hx = card.x + pad_x;
    let hy = card.y + pad_y;
    let all_done = done_count == 3;
    let _dismiss_left = if all_done {
        button_rtl(
            st,
            g,
            Id::DismissOnboarding,
            card.right() - pad_x,
            hy - 2.0,
            34.0,
            "Continue",
            Some(Icon::Check),
            BtnKind::Primary,
        )
    } else {
        button_rtl(
            st,
            g,
            Id::DismissOnboarding,
            card.right() - pad_x,
            hy - 2.0,
            32.0,
            "Dismiss",
            Some(Icon::Close),
            BtnKind::Ghost,
        )
    };
    let title = "Get ready to play";
    let title_t = T::new(18.0, Weight::Semi);
    let (tw, _) = g.measure(title, title_t, 400.0);
    g.text(title, R::new(hx, hy, tw + 8.0, 24.0), left(title_t), TEXT);

    let progress = if all_done {
        "All set · 3 of 3".to_owned()
    } else {
        format!("{done_count} of 3 done")
    };
    let (pfg, pbg) = if all_done {
        (OK, OK.a(0.16))
    } else {
        (GREEN_HI, GREEN_DEEP.a(0.35))
    };
    ui::chip(g, &progress, hx + tw + 12.0, hy + 1.0, pfg, pbg);

    let subtitle = if all_done {
        "Everything is in place. Click Continue whenever you're ready to jump in."
    } else {
        "Complete these three quick steps once. Singleplayer saves are never touched."
    };
    g.text(
        subtitle,
        R::new(hx, hy + 34.0, inner_w, 22.0),
        left(ts::SMALL),
        TEXT_2,
    );

    let step1_sub = if s1 {
        let dir = st
            .target_dir()
            .map(|d| d.display().to_string())
            .unwrap_or_default();
        match &st.preflight.host_name {
            Some(name) if !dir.is_empty() => format!("{name} · {dir}"),
            Some(name) => format!("{name} detected"),
            None => dir,
        }
    } else {
        "Pick your larp, VODKA, or fork folder.".to_owned()
    };
    let step2_sub = if s2 {
        st.game_dir()
            .map(|d| d.display().to_string())
            .unwrap_or_else(|| "Game files linked".to_owned())
    } else {
        "Pick the folder with game_scarlett_master.exe.".to_owned()
    };
    let step3_sub = if s3 {
        st.preflight
            .installed_version
            .as_deref()
            .map_or_else(|| "AmericasM ready".to_owned(), |v| format!("v{v} ready"))
    } else {
        "Verify isolated MP files & jump straight in.".to_owned()
    };

    let steps: [(bool, &str, &str, bool, Id, &str, Icon); 3] = [
        (
            s1,
            "Choose host build",
            &step1_sub,
            s1,
            Id::ChangeFolder,
            if s1 { "Change" } else { "Choose folder" },
            Icon::Folder,
        ),
        (
            s2,
            "Choose game files",
            &step2_sub,
            s2,
            Id::ChangeGameFiles,
            if s2 { "Change" } else { "Choose folder" },
            Icon::Folder,
        ),
        (
            s3,
            "Install AmericasM",
            &step3_sub,
            false,
            Id::Repair,
            if s3 { "Verify & repair" } else { "Install now" },
            Icon::Shield,
        ),
    ];

    let grid_y = hy + header_h + 12.0;
    let col_w = if three_col {
        (inner_w - gap * 2.0) / 3.0
    } else {
        inner_w
    };

    for (idx, (done, heading, sub, mono_sub, id, btn_label, ic)) in steps.into_iter().enumerate() {
        let sr = if three_col {
            R::new(hx + (col_w + gap) * idx as f32, grid_y, col_w, step_h)
        } else {
            R::new(hx, grid_y + (step_h + gap) * idx as f32, col_w, step_h)
        };
        let is_next = next_step == Some(idx);
        g.round(sr, 12.0, BG_INSET);
        let stroke = if done {
            OK.a(0.32)
        } else if is_next {
            GREEN.a(0.42)
        } else {
            C::rgb(255, 255, 255).a(0.06)
        };
        g.round_stroke(sr, 12.0, stroke, 1.0);

        let sx = sr.x + 16.0;
        let sy = sr.y + 14.0;
        let badge_r = 12.0;
        let badge_cx = sx + badge_r;
        let badge_cy = sy + badge_r;
        if done {
            g.circle(badge_cx, badge_cy, badge_r, OK.a(0.18));
            icon(g, Icon::Check, sx + 5.0, sy + 5.0, 14.0, OK);
        } else {
            let (bg, fg) = if is_next {
                (GREEN_DEEP.a(0.45), GREEN_HI)
            } else {
                (C::rgb(255, 255, 255).a(0.08), TEXT_2)
            };
            g.circle(badge_cx, badge_cy, badge_r, bg);
            let num = (idx + 1).to_string();
            g.text(
                &num,
                R::new(sx, sy + 2.0, badge_r * 2.0, 20.0),
                T::new(12.5, Weight::Semi).center(),
                fg,
            );
        }

        g.text(
            heading,
            R::new(sx + 34.0, sy + 1.0, sr.w - 50.0, 22.0),
            left(ts::BODY_M),
            TEXT,
        );

        let sub_r = R::new(
            sx,
            sy + 32.0,
            sr.w - 32.0,
            if three_col { 42.0 } else { 32.0 },
        );
        let sub_t = if mono_sub {
            left(T::new(12.5, Weight::Regular).mono())
        } else {
            T::new(13.0, Weight::Regular).wrap(1.45)
        };
        g.text(sub, sub_r, sub_t, if done { TEXT_2 } else { TEXT_3 });

        let bh = 34.0;
        let bw = ui::button_width(g, btn_label, true)
            .clamp(112.0, sr.w - 32.0);
        let kind = if is_next {
            BtnKind::Primary
        } else {
            BtnKind::Secondary
        };
        button(
            st,
            g,
            id,
            R::new(sx, sr.bottom() - bh - 14.0, bw, bh),
            btn_label,
            Some(ic),
            kind,
        );
    }

    card_h + 18.0
}

fn hero(st: &mut State, g: &mut Gfx, r: R) {
    let intro = st.anim.start_to(&Id::Play, 9, 0.0, 1.0, 1.6);
    let e = ease_out(intro);
    g.push_clip(r);
    g.fill(r, BG_RAIL);
    if let Some(img) = st.hero {
        let zoom = 1.05 - 0.05 * e;
        g.image_cover(img, r, 0.58, 0.56, zoom, 1.0);
    }
    let eased = |n: usize, f: &dyn Fn(f32) -> C| -> Vec<(f32, C)> {
        (0..=n)
            .map(|i| {
                let t = i as f32 / n as f32;
                (t, f(t))
            })
            .collect()
    };
    // Balanced cinematic scrim: dark left editorial zone + clean bottom blend into #1B222C.
    g.fill(r, BG_RAIL.a(0.28));
    let top_h = 130.0f32.min(r.h * 0.36);
    let stops = eased(10, &|t| BG_RAIL.a(0.75 * (1.0 - t) * (1.0 - t)));
    g.gradient(
        R::new(r.x, r.y, r.w, top_h),
        0.0,
        (0.0, r.y),
        (0.0, r.y + top_h),
        &stops,
    );
    let left_w = r.w * 0.72;
    let stops = eased(14, &|t| {
        let k = 1.0 - t;
        BG_RAIL.a(0.84 * k * k * (3.0 - 2.0 * k))
    });
    g.gradient(
        R::new(r.x, r.y, left_w, r.h),
        0.0,
        (r.x, 0.0),
        (r.x + left_w, 0.0),
        &stops,
    );
    let bot_h = r.h * 0.44;
    let stops = eased(14, &|t| BG_CANVAS.a(t * t * (3.0 - 2.0 * t)));
    g.gradient(
        R::new(r.x, r.bottom() - bot_h, r.w, bot_h + 1.0),
        0.0,
        (0.0, r.bottom() - bot_h),
        (0.0, r.bottom()),
        &stops,
    );
    g.dither(r, 1.0);
    // Subtle logo-green bottom edge accent bar across the hero seam.
    g.gradient(
        R::new(r.x, r.bottom() - 2.0, r.w, 2.0),
        0.0,
        (r.x, 0.0),
        (r.right(), 0.0),
        &[
            (0.0, GREEN_DEEP.a(0.9)),
            (0.28, GREEN.a(0.95)),
            (0.52, GREEN_HI.a(0.75)),
            (1.0, BORDER.a(0.35)),
        ],
    );
    g.pop_clip();

    let (col_x, col_w) = content_column(st, HOME_MAX_W);
    let installed = st.installed();
    let last_srv = st.last_played().cloned();
    let show_resume_card = col_w >= 820.0 && last_srv.is_some();
    let resume_w = 344.0;
    let left_max_w = if show_resume_card {
        (col_w - resume_w - 28.0).max(360.0)
    } else {
        col_w
    };

    // Left editorial hero lockup.
    let old = g.alpha;
    g.alpha *= e;
    let lift = (1.0 - e) * 10.0;
    let base_y = r.y + HEADER_H + ((r.h - HEADER_H - 224.0).max(16.0)) * 0.45 + lift;

    // Status pills above wordmark.
    let ver_tag = if installed {
        format!("AMERICASM v{VERSION}")
    } else {
        "FIRST-TIME SETUP".to_owned()
    };
    let cw1 = ui::chip(g, &ver_tag, col_x, base_y, SILVER, GREEN_DEEP.a(0.58));
    let (ready_label, ready_c) = if !installed {
        ("Not installed", WARN)
    } else if st.show_onboarding_card() && st.onboarding_steps() != (true, true, true) {
        ("Setup required", WARN)
    } else if st.preflight.is_checking {
        ("Checking…", ui::BLUE)
    } else if st.preflight.all_ready() {
        ("Ready to play", OK)
    } else {
        ("Needs attention", WARN)
    };
    ui::chip(
        g,
        ready_label,
        col_x + cw1 + 8.0,
        base_y,
        ready_c,
        ready_c.a(0.16),
    );

    // Folded-ribbon A + greeting headline.
    let mark_sz = if col_w < 680.0 { 42.0 } else { 52.0 };
    let title_y = base_y + 34.0;
    ui::logo_mark(g, col_x, title_y + 2.0, mark_sz, 1.0);
    let word_sz = if col_w < 680.0 { 36.0 } else { 44.0 };
    let word_t = T::new(word_sz, Weight::Semi).track(-0.9);
    let title_r = R::new(
        col_x + mark_sz + 14.0,
        title_y - 4.0,
        (left_max_w - mark_sz - 14.0).max(120.0),
        mark_sz + 6.0,
    );
    let greeting = greeting();
    g.text(
        greeting,
        title_r.offset(0.0, 2.0),
        left(word_t),
        C::rgb(0, 0, 0).a(0.45),
    );
    g.text(greeting, title_r, left(word_t), WHITE);

    let desc_y = title_y + mark_sz + 24.0;
    g.text(
        "Encrypted community worlds, proximity voice, and isolated multiplayer profiles.",
        R::new(col_x, desc_y, left_max_w.min(540.0), 40.0),
        T::new(14.5, Weight::Regular).wrap(1.45),
        TEXT_2,
    );

    // Action buttons row.
    let btn_y = desc_y + 52.0;
    let bh = 46.0;
    let play_label = if installed {
        "Play now"
    } else {
        "Install AmericasM"
    };
    let pw = ui::button_width(g, play_label, true).max(152.0);
    button(
        st,
        g,
        Id::Play,
        R::new(col_x, btn_y, pw, bh),
        play_label,
        Some(Icon::Play),
        BtnKind::Primary,
    );
    let mut ax = col_x + pw + 10.0;
    if !show_resume_card && installed && let Some(ref last) = last_srv {
        let lbl = format!("Continue: {}", last.display_name());
        let lw = ui::button_width(g, &lbl, false).clamp(140.0, (left_max_w - pw - 14.0).max(140.0));
        if ax + lw <= col_x + left_max_w {
            button(
                st,
                g,
                Id::Resume,
                R::new(ax, btn_y, lw, bh),
                &lbl,
                None,
                BtnKind::Secondary,
            );
            ax += lw + 10.0;
        }
    } else {
        let bw = ui::button_width(g, "Browse servers", true).max(156.0);
        if ax + bw <= col_x + left_max_w {
            button(
                st,
                g,
                Id::Nav(Page::Servers),
                R::new(ax, btn_y, bw, bh),
                "Browse servers",
                Some(Icon::Globe),
                BtnKind::Secondary,
            );
            ax += bw + 10.0;
        }
    }
    let dw = ui::button_width(g, "Direct Connect", true);
    if ax + dw <= col_x + left_max_w {
        button(
            st,
            g,
            Id::Nav(Page::Direct),
            R::new(ax, btn_y, dw, bh),
            "Direct Connect",
            Some(Icon::Link),
            BtnKind::Secondary,
        );
    }

    // Right Quick-Resume "Continue Playing" card.
    if show_resume_card && let Some(last) = last_srv {
        let card_h = 204.0;
        let cr = R::new(
            col_x + col_w - resume_w,
            r.bottom() - card_h - 32.0 + lift,
            resume_w,
            card_h,
        );
        g.shadow(cr, 14.0, 0.65, 14.0);
        g.round(cr, 14.0, BG_TOPBAR.a(0.90));
        g.round_stroke(cr, 14.0, BORDER, 1.0);
        // Subtle 2px logo-green top bar inside the Continue Playing card.
        g.gradient(
            R::new(cr.x + 14.0, cr.y + 1.0, cr.w - 28.0, 2.0),
            1.0,
            (cr.x, cr.y),
            (cr.right(), cr.y),
            &[(0.0, GREEN), (0.65, GREEN_HI), (1.0, GREEN_DEEP)],
        );

        let pad = 18.0;
        icon(g, Icon::Clock, cr.x + pad, cr.y + 16.0, 14.0, GREEN_HI);
        g.text(
            "CONTINUE PLAYING",
            R::new(cr.x + pad + 20.0, cr.y + 14.0, 160.0, 18.0),
            left(T::new(11.0, Weight::Semi).track(1.2)),
            GREEN_HI,
        );
        let (pt, pc) = ping_text(&last);
        let (pw_txt, _) = g.measure(&pt, ts::SMALL_M, 100.0);
        ui::paint_ping_dot(
            g,
            cr.right() - pad - pw_txt - 10.0,
            cr.y + 23.0,
            last.ping_ms,
            last.online,
        );
        g.text(
            &pt,
            R::new(cr.right() - pad - pw_txt - 2.0, cr.y + 14.0, pw_txt + 4.0, 18.0),
            ts::SMALL_M.right(),
            pc,
        );

        let ic = R::new(cr.x + pad, cr.y + 44.0, 44.0, 44.0);
        server_icon(st, g, &last, ic, 11.0);
        let tx = ic.right() + 12.0;
        let tw = cr.right() - pad - tx;
        g.text(
            last.display_name(),
            R::new(tx, ic.y + 1.0, tw, 22.0),
            left(T::new(15.5, Weight::Semi)),
            WHITE,
        );
        let sub = if last.gamemode.is_empty() {
            last.endpoint.clone()
        } else {
            format!("{} · {}", title_case(&last.gamemode), last.endpoint)
        };
        g.text(
            &sub,
            R::new(tx, ic.y + 24.0, tw, 18.0),
            left(T::new(12.0, Weight::Regular)),
            TEXT_2,
        );

        // Players + visual capacity bar.
        let py = ic.bottom() + 14.0;
        g.text(
            "Players online",
            R::new(cr.x + pad, py, 130.0, 18.0),
            left(T::new(12.0, Weight::Regular)),
            TEXT_3,
        );
        g.text(
            &players_text(&last),
            R::new(cr.right() - pad - 90.0, py, 90.0, 18.0),
            ts::SMALL_M.right(),
            TEXT,
        );
        if let Some((p, m)) = last.players {
            ui::paint_capacity_bar(g, R::new(cr.x + pad, py + 22.0, cr.w - pad * 2.0, 5.0), p, m);
        } else {
            g.round(R::new(cr.x + pad, py + 22.0, cr.w - pad * 2.0, 5.0), 2.5, BG_INSET);
        }

        button(
            st,
            g,
            Id::Resume,
            R::new(cr.x + pad, cr.bottom() - 56.0, cr.w - pad * 2.0, 40.0),
            "Continue Playing",
            Some(Icon::Play),
            BtnKind::Primary,
        );
    }
    g.alpha = old;
}

fn featured_servers(st: &mut State, g: &mut Gfx, x: f32, y: f32, w: f32) -> f32 {
    let popular = st.popular_servers(3);
    if popular.is_empty() {
        return 0.0;
    }

    g.text(
        "POPULAR SERVERS",
        R::new(x, y + 4.0, 220.0, 20.0),
        left(ts::EYEBROW),
        TEXT_2,
    );
    let view_w = ui::button_width(g, "View all servers", false);
    button(
        st,
        g,
        Id::Nav(Page::Servers),
        R::new(x + w - view_w, y - 4.0, view_w, 32.0),
        "View all servers",
        None,
        BtnKind::Ghost,
    );

    let grid_y = y + 36.0;
    let gap = 16.0;
    let cols = if w >= 880.0 {
        popular.len().min(3)
    } else if w >= 560.0 {
        popular.len().min(2)
    } else {
        1
    };
    let card_w = (w - gap * (cols as f32 - 1.0)) / cols as f32;
    let card_h = 192.0;
    let shown = popular.iter().take(if cols == 1 { 2 } else { cols });
    let mut rows_drawn = 0usize;

    for (i, e) in shown.enumerate() {
        let col = i % cols;
        let row = i / cols;
        rows_drawn = rows_drawn.max(row + 1);
        let id = Id::HomeServer(i);
        let base_r = R::new(
            x + col as f32 * (card_w + gap),
            grid_y + row as f32 * (card_h + gap),
            card_w,
            card_h,
        );
        hit(st, id.clone(), base_r);
        let hv = hover(st, &id);
        let cr = base_r.offset(0.0, -3.0 * hv);

        g.shadow(cr, 14.0, 0.48 + 0.16 * hv, 10.0 + 4.0 * hv);
        g.round(cr, 14.0, BG_SURFACE.mix(BG_SURFACE_HI, hv * 0.45));

        // Mini banner header clipped to top of card.
        let banner_h = 72.0;
        let br = R::new(cr.x, cr.y, cr.w, banner_h);
        let sc = st.showcase_for(&e.endpoint);
        let m = monogram_for_server(&e.name, &e.endpoint);
        let tint = C::from_colorref(m.fg_color);
        if g.push_round_clip(cr, 14.0) {
            let banner = sc.banner_url.as_deref().and_then(|u| st.media_image(u));
            if let Some(img) = banner.or(st.hero) {
                g.image_cover(img, br, 0.5, 0.45, 1.0 + 0.04 * hv, 1.0);
                if banner.is_none() {
                    g.fill(br, BG_RAIL.a(0.55));
                    g.gradient(
                        br,
                        0.0,
                        (br.x, br.y),
                        (br.right(), br.bottom()),
                        &[(0.0, tint.a(0.32)), (1.0, GREEN_DEEP.a(0.18))],
                    );
                }
            } else {
                g.fill(br, BG_SIDEBAR);
            }
            g.gradient(
                br,
                0.0,
                (0.0, br.y + 18.0),
                (0.0, br.bottom()),
                &[
                    (0.0, BG_SURFACE.a(0.0)),
                    (1.0, BG_SURFACE.mix(BG_SURFACE_HI, hv * 0.45)),
                ],
            );
            g.pop_layer();
        }
        g.round_stroke(cr, 14.0, BORDER.mix(GREEN_HI.a(0.7), hv), 1.0);
        g.fill(
            R::new(cr.x + 14.0, cr.y + 1.0, (cr.w - 28.0).max(0.0), 1.0),
            TOP_HIGHLIGHT,
        );

        // Top-right status pill on mini banner.
        let badge = if is_whitelisted(e) {
            Some(("Whitelist", ui::BLUE))
        } else if e.lan {
            Some(("LAN", SILVER))
        } else {
            None
        };
        if let Some((lbl, col)) = badge {
            let (bw, _) = g.measure(lbl, T::new(11.0, Weight::Semi), 120.0);
            let pw = bw + 16.0;
            let pr = R::new(cr.right() - pw - 12.0, cr.y + 10.0, pw, 22.0);
            g.round(pr, 11.0, BG_TOPBAR.a(0.82));
            g.round_stroke(pr, 11.0, col.a(0.45), 1.0);
            g.text(lbl, pr, T::new(11.0, Weight::Semi).center(), col);
        }

        // Overlapping icon + name.
        let ic = R::new(cr.x + 16.0, br.bottom() - 24.0, 42.0, 42.0);
        g.round(ic.inset(-2.5, -2.5), 12.0, BG_SURFACE);
        server_icon(st, g, e, ic, 10.0);

        let name_y = br.bottom() + 26.0;
        g.text(
            e.display_name(),
            R::new(cr.x + 16.0, name_y, cr.w - 32.0, 22.0),
            left(ts::LABEL),
            WHITE,
        );
        let sub = server_subtitle(st, e);
        g.text(
            &sub,
            R::new(cr.x + 16.0, name_y + 23.0, cr.w - 32.0, 18.0),
            left(T::new(12.5, Weight::Regular)),
            TEXT_2,
        );

        // Bottom players + capacity bar + ping dot.
        let foot_y = cr.bottom() - 34.0;
        let (pt, pc) = ping_text(e);
        let (pw_txt, _) = g.measure(&pt, ts::SMALL_M, 80.0);
        ui::paint_ping_dot(
            g,
            cr.right() - 16.0 - pw_txt - 9.0,
            foot_y + 9.0,
            e.ping_ms,
            e.online,
        );
        g.text(
            &pt,
            R::new(cr.right() - 16.0 - pw_txt - 2.0, foot_y, pw_txt + 4.0, 18.0),
            ts::SMALL_M.right(),
            pc,
        );
        g.text(
            &format!("{} players", players_text(e)),
            R::new(cr.x + 16.0, foot_y, cr.w - 40.0 - pw_txt - 16.0, 18.0),
            left(ts::SMALL_M),
            TEXT,
        );
        if let Some((p, m)) = e.players {
            ui::paint_capacity_bar(
                g,
                R::new(cr.x + 16.0, cr.bottom() - 12.0, cr.w - 32.0, 4.5),
                p,
                m,
            );
        }
        if focused(st, &id) {
            g.round_stroke(cr, 14.0, ui::BLUE, 2.0);
        }
    }

    36.0 + rows_drawn as f32 * (card_h + gap) + 12.0
}

fn news(st: &mut State, g: &mut Gfx, r: R, tabs: bool) -> f32 {
    let pad = 28.0;
    let items: Vec<_> = st.news.items.iter().take(4).cloned().collect();
    let x = r.x + pad;
    let w = r.w - pad * 2.0;
    // Measure first so the card can be drawn under the text.
    let tab = st.news_tab.min(items.len().saturating_sub(1));
    let item = items.get(tab).cloned();
    let title_t = ts::H2.wrap(1.25);
    let title_w = |g: &mut Gfx, it: &americasm_installer::hub::news::NewsItem| {
        w - g.measure(&it.date, ts::SMALL, 200.0).0 - 16.0
    };
    let mut body_h = 0.0;
    if let Some(it) = &item {
        let tw = title_w(g, it);
        body_h += g.measure(&it.title, title_t, tw).1.max(34.0) + 12.0;
        if !it.summary.is_empty() {
            body_h += g.measure(&it.summary, ts::BODY.wrap(1.55), w).1 + 14.0;
        }
        for s in &it.sections {
            body_h += 30.0;
            for b in &s.bullets {
                body_h += g.measure(b, ts::BODY.wrap(1.55), w - 20.0).1 + 8.0;
            }
            body_h += 6.0;
        }
    } else {
        body_h = 40.0;
    }
    let card_h = 70.0 + body_h + pad;
    card(g, R::new(r.x, r.y, r.w, card_h));

    let mut y = r.y + 22.0;
    if !tabs {
        if let Some(it) = &item {
            let mut cx = x;
            if !it.version.is_empty() {
                cx += ui::chip(g, &it.version, cx, y + 3.0, SILVER, GREEN_DEEP.a(0.55)) + 8.0;
            }
            if !it.tag.is_empty() && it.tag != it.version {
                ui::chip(g, &title_case(&it.tag), cx, y + 3.0, STAR, STAR.a(0.16));
            }
        }
    } else {
        g.text("Patch notes", R::new(x, y, 200.0, 28.0), left(ts::H3), TEXT);
    }
    // Version tabs.
    let mut tx = r.right() - pad;
    let tab_h = 32.0;
    let labels: Vec<String> = items
        .iter()
        .map(|i| {
            if !i.version.is_empty() {
                i.version.clone()
            } else {
                i.tag.clone()
            }
        })
        .collect();
    let mut rects = Vec::new();
    for (i, label) in labels.iter().enumerate().rev().filter(|_| tabs) {
        let (tw, _) = g.measure(label, ts::SMALL_M, 200.0);
        let bw = tw + 26.0;
        tx -= bw;
        rects.push((i, R::new(tx, y - 2.0, bw, tab_h)));
        tx -= 4.0;
    }
    if !rects.is_empty() {
        let first = rects.last().map(|r| r.1.x).unwrap_or(tx);
        g.round(
            R::new(
                first - 4.0,
                y - 6.0,
                r.right() - pad - first + 8.0,
                tab_h + 8.0,
            ),
            11.0,
            BG_INSET,
        );
        let sel = rects
            .iter()
            .find(|(i, _)| *i == tab)
            .map(|(_, r)| *r)
            .unwrap_or(rects[0].1);
        let ax = st.anim.to(&Id::NewsTab(0), 9, sel.x, 16.0);
        let aw = st.anim.to(&Id::NewsTab(0), 8, sel.w, 16.0);
        g.round(R::new(ax, sel.y, aw, sel.h), 8.0, BG_SURFACE_HI);
        for (i, rr) in rects {
            let id = Id::NewsTab(i);
            hit(st, id.clone(), rr);
            let hv = hover(st, &id);
            let c = if i == tab {
                TEXT
            } else {
                TEXT_3.mix(TEXT_2, hv)
            };
            g.text(&labels[i], rr, ts::SMALL_M.center(), c);
            if focused(st, &id) {
                g.round_stroke(rr, 8.0, ui::BLUE, 2.0);
            }
        }
    }
    y += 48.0;
    g.fill(
        R::new(r.x, y - 8.0, r.w, 1.0),
        C::rgb(255, 255, 255).a(0.05),
    );
    y += 6.0;

    let Some(it) = item else {
        g.text(
            "No news right now.",
            R::new(x, y, w, 30.0),
            left(ts::BODY),
            TEXT_2,
        );
        return card_h;
    };
    let fade = st.anim.start_to(&Id::NewsTab(tab + 100), 3, 0.0, 1.0, 10.0);
    let old = g.alpha;
    g.alpha *= fade;
    let (dw, _) = g.measure(&it.date, ts::SMALL, 200.0);
    let tw = title_w(g, &it);
    let th = g.measure(&it.title, title_t, tw).1.max(34.0);
    g.text(&it.title, R::new(x, y, tw, th + 4.0), title_t, TEXT);
    g.text(
        &it.date,
        R::new(x + w - dw, y, dw, 34.0),
        left(ts::SMALL),
        TEXT_3,
    );
    y += th + 12.0;
    if !it.summary.is_empty() {
        y += wrapped(g, &it.summary, x, y, w, ts::BODY, TEXT_2) + 14.0;
    }
    for s in &it.sections {
        g.text(
            &s.heading.to_uppercase(),
            R::new(x, y + 6.0, w, 18.0),
            left(ts::EYEBROW),
            TEXT_3,
        );
        y += 30.0;
        for b in &s.bullets {
            g.circle(x + 4.0, y + 11.5, 3.0, GREEN_HI);
            y += wrapped(g, b, x + 20.0, y, w - 20.0, ts::BODY, TEXT) + 8.0;
        }
        y += 6.0;
    }
    g.alpha = old;
    card_h
}

/// Wide Home: a list of recent updates on the left, the selected one in full
/// on the right.
fn news_split(st: &mut State, g: &mut Gfx, r: R) -> f32 {
    let items: Vec<_> = st.news.items.iter().take(4).cloned().collect();
    g.text(
        "PATCH NOTES & NEWS",
        R::new(r.x, r.y, 300.0, 24.0),
        left(ts::EYEBROW),
        TEXT_2,
    );
    let top = r.y + 40.0;
    if items.is_empty() {
        return 40.0 + news(st, g, R::new(r.x, top, r.w, 0.0), false);
    }
    let list_w = (r.w * 0.3).clamp(340.0, 440.0);
    let sel = st.news_tab.min(items.len() - 1);
    let mut y = top;
    for (i, it) in items.iter().enumerate() {
        // Each card grows to show its whole title and summary.
        let pw = list_w - 40.0;
        let title_t = ts::LABEL.wrap(1.3);
        let title_h = g.measure(&it.title, title_t, pw).1.max(22.0);
        let summary_h = if it.summary.is_empty() {
            0.0
        } else {
            g.measure(&it.summary, ts::SMALL.wrap(1.55), pw).1 + 6.0
        };
        let card_h = 46.0 + title_h + summary_h + 18.0;
        let cr = R::new(r.x, y, list_w, card_h);
        let id = Id::NewsTab(i);
        hit(st, id.clone(), cr);
        let hv = hover(st, &id);
        let active = i == sel;
        let a = st.anim.to(&id, 4, if active { 1.0 } else { 0.0 }, 12.0);
        g.round(
            cr,
            14.0,
            BG_SURFACE.mix(BG_SURFACE_HI, (a + hv * 0.5).min(1.0)),
        );
        g.round_stroke(
            cr,
            14.0,
            BORDER.mix(GREEN_HI.a(0.65), a),
            1.0,
        );
        if a > 0.01 {
            g.round(
                R::new(cr.x + 1.0, cr.y + 16.0, 3.0, cr.h - 32.0),
                1.5,
                GREEN_HI.a(a),
            );
        }
        if focused(st, &id) {
            g.round_stroke(cr, 14.0, ui::BLUE, 2.0);
        }
        let px = cr.x + 20.0;
        let label = if it.version.is_empty() {
            title_case(&it.tag)
        } else {
            it.version.clone()
        };
        ui::chip(g, &label, px, cr.y + 16.0, SILVER, GREEN_DEEP.a(0.55));
        g.text(
            &it.date,
            R::new(px, cr.y + 16.0, pw, 22.0),
            ts::SMALL.right(),
            TEXT_3,
        );
        g.text(
            &it.title,
            R::new(px, cr.y + 46.0, pw, title_h + 4.0),
            title_t,
            TEXT,
        );
        if !it.summary.is_empty() {
            wrapped(g, &it.summary, px, cr.y + 52.0 + title_h, pw, ts::SMALL, TEXT_2);
        }
        y += card_h + 12.0;
    }
    let list_h = y - 12.0 - top;
    let dh = news(
        st,
        g,
        R::new(r.x + list_w + 20.0, top, r.w - list_w - 20.0, 0.0),
        false,
    );
    40.0 + list_h.max(dh)
}

const WHITELIST_NOTE: &str =
    "This server only lets in approved players. Apply on their website or Discord first.";

fn inspector_drawer_w(view_w: f32) -> f32 {
    384.0f32.min((view_w - 48.0).max(300.0))
}

fn servers(st: &mut State, g: &mut Gfx, y0: f32) -> f32 {
    let docked = st.view.w >= 860.0;
    let drawer_inset = if docked {
        inspector_drawer_w(st.view.w) * ease_out(st.inspector_t)
    } else {
        0.0
    };
    let list_w = (st.view.w - drawer_inset).max(320.0);
    let (x, w) = content_column_in(st.view.x, list_w, MAX_W);
    let mut y = y0 + 28.0;

    let rows = st.filtered();
    let (online_servers, online_players) = st.online_counts();
    let sub = if st.refreshing && !st.refreshed_once && st.entries.is_empty() {
        "Looking for servers…".to_owned()
    } else if rows.len() != st.entries.len() {
        format!(
            "{} of {} servers · {} players online",
            rows.len(),
            st.entries.len(),
            online_players
        )
    } else {
        format!("{online_servers} online · {online_players} players")
    };

    // Header: title + live summary on left, Refresh + instant Search on right.
    let compact_hdr = w < 680.0;
    g.text("Servers", R::new(x, y, 200.0, 38.0), left(ts::H1), WHITE);
    let (tw, _) = g.measure("Servers", ts::H1, 400.0);
    let sw = if compact_hdr {
        (w - 52.0).max(180.0)
    } else {
        (w * 0.34).clamp(210.0, 320.0)
    };
    let sub_max_w = if compact_hdr {
        (w - tw - 16.0).max(120.0)
    } else {
        (w - tw - sw - 84.0).max(100.0)
    };
    g.text(
        &sub,
        R::new(x + tw + 14.0, y + 6.0, sub_max_w, 32.0),
        left(ts::SMALL_M),
        TEXT_3,
    );

    let (refresh_r, search_r) = if compact_hdr {
        y += 48.0;
        (
            R::new(x + w - 42.0, y, 42.0, 42.0),
            R::new(x, y, w - 52.0, 42.0),
        )
    } else {
        let sr = R::new(x + w - sw, y - 1.0, sw, 42.0);
        (R::new(sr.x - 52.0, y - 1.0, 42.0, 42.0), sr)
    };

    hit(st, Id::Refresh, refresh_r);
    let hv = hover(st, &Id::Refresh);
    g.round(refresh_r, 10.0, BG_SURFACE.mix(BG_SURFACE_HI, hv));
    g.round_stroke(refresh_r, 10.0, BORDER.mix(GREEN_HI.a(0.6), hv), 1.0);
    if st.refreshing {
        spinner(st, g, refresh_r.cx(), refresh_r.cy(), 8.0, GREEN_HI);
    } else {
        icon(
            g,
            Icon::Refresh,
            refresh_r.cx() - 9.5,
            refresh_r.cy() - 9.5,
            19.0,
            TEXT_2.mix(WHITE, hv),
        );
    }
    if focused(st, &Id::Refresh) {
        g.round_stroke(refresh_r.inset(-3.0, -3.0), 13.0, ui::BLUE, 2.0);
    }
    search_box(st, g, search_r);
    y += if compact_hdr { 56.0 } else { 58.0 };

    // Toolbar row 1: category filter pills (All, Roleplay, Freeroam, Drift, Favorites, LAN).
    let tight_pills = w < 820.0;
    let pill_pad = if tight_pills { 20.0 } else { 26.0 };
    let fh = 34.0;
    let mut fx = x + 4.0;
    let mut filter_rects = Vec::with_capacity(FILTERS.len());
    for (i, (label, kind)) in FILTERS.iter().enumerate() {
        let count = st.filter_count(*kind);
        let text = if tight_pills && count == 0 && i > 0 {
            (*label).to_owned()
        } else {
            format!("{label}  {count}")
        };
        let (pw, _) = g.measure(&text, ts::SMALL_M, 240.0);
        let bw = pw + pill_pad;
        let rr = R::new(fx, y, bw, fh);
        filter_rects.push((i, rr, text));
        fx += bw + 3.0;
    }
    let track_w = (fx - x + 1.0).min(w);
    let track_r = R::new(x, y - 4.0, track_w, fh + 8.0);
    g.round(track_r, 11.0, BG_INSET);
    g.round_stroke(track_r, 11.0, BORDER, 1.0);
    if g.push_round_clip(track_r, 11.0) {
        let sel_idx = st.filter.min(filter_rects.len().saturating_sub(1));
        let sel = filter_rects[sel_idx].1;
        let ax = st.anim.to(&Id::Filter(0), 9, sel.x, 18.0);
        let aw = st.anim.to(&Id::Filter(0), 8, sel.w, 18.0);
        let active_pill = R::new(ax, sel.y, aw, sel.h);
        g.gradient(
            active_pill,
            8.0,
            (active_pill.x, active_pill.y),
            (active_pill.x, active_pill.bottom()),
            &[(0.0, GREEN), (1.0, GREEN_DEEP)],
        );
        g.round_stroke(active_pill, 8.0, GREEN_HI.a(0.45), 1.0);
        for (i, rr, text) in &filter_rects {
            let id = Id::Filter(*i as u8);
            hit(st, id.clone(), *rr);
            let hv = hover(st, &id);
            let active = *i == sel_idx;
            let c = if active {
                WHITE
            } else {
                TEXT_3.mix(TEXT, hv)
            };
            g.text(text, *rr, ts::SMALL_M.center(), c);
            if focused(st, &id) {
                g.round_stroke(*rr, 8.0, ui::BLUE, 2.0);
            }
        }
        g.pop_layer();
    }

    // Toolbar row 2 (or inline right on wide viewports): Hide Empty / Hide Full + Sort pills.
    let hide_empty_w = g.measure("Hide Empty", ts::SMALL_M, 140.0).0 + 44.0;
    let hide_full_w = g.measure("Hide Full", ts::SMALL_M, 140.0).0 + 44.0;
    let toggles_w = hide_empty_w + 8.0 + hide_full_w;
    let mut sort_widths = Vec::with_capacity(SORTS.len());
    let mut sort_total_w = 8.0f32;
    for (label, _) in SORTS {
        let (sw_lbl, _) = g.measure(label, ts::SMALL_M, 120.0);
        let bw = sw_lbl + 36.0;
        sort_widths.push(bw);
        sort_total_w += bw + 2.0;
    }
    let controls_w = toggles_w + 14.0 + sort_total_w;
    let inline_controls = track_w + 16.0 + controls_w <= w;
    let cy = if inline_controls {
        y
    } else {
        y += fh + 14.0;
        y
    };
    let toggle_x = if inline_controls {
        x + w - controls_w
    } else {
        x
    };
    let he_r = R::new(toggle_x, cy, hide_empty_w, fh);
    hit(st, Id::ToggleHideEmpty, he_r);
    ui::paint_toggle_pill(
        g,
        he_r,
        "Hide Empty",
        st.hide_empty,
        hover(st, &Id::ToggleHideEmpty),
        focused(st, &Id::ToggleHideEmpty),
    );
    let hf_r = R::new(he_r.right() + 8.0, cy, hide_full_w, fh);
    hit(st, Id::ToggleHideFull, hf_r);
    ui::paint_toggle_pill(
        g,
        hf_r,
        "Hide Full",
        st.hide_full,
        hover(st, &Id::ToggleHideFull),
        focused(st, &Id::ToggleHideFull),
    );

    // Sort pill group on the right edge (wraps neatly if super narrow).
    let sort_wrap = !inline_controls && toggles_w + 12.0 + sort_total_w > w;
    let (mut sx, sy) = if sort_wrap {
        y += fh + 10.0;
        (x, y)
    } else {
        (x + w - sort_total_w, cy)
    };
    let sort_track = R::new(sx, sy - 2.0, sort_total_w, fh + 4.0);
    g.round(sort_track, 10.0, BG_INSET);
    g.round_stroke(sort_track, 10.0, BORDER, 1.0);
    sx += 4.0;
    for (i, ((label, kind), bw)) in SORTS.iter().zip(sort_widths.iter()).enumerate() {
        let id = Id::Sort(i as u8);
        let sr = R::new(sx, sy, *bw, fh);
        hit(st, id.clone(), sr);
        let hv = hover(st, &id);
        let active = st.sort == *kind;
        if active {
            g.round(sr, 7.5, BG_SURFACE_HI);
            g.round_stroke(sr, 7.5, GREEN_HI.a(0.45), 1.0);
        } else if hv > 0.01 {
            g.round(sr, 7.5, BG_SURFACE.a(hv * 0.7));
        }
        let c = if active { WHITE } else { TEXT_3.mix(TEXT, hv) };
        if active {
            let (lw, _) = g.measure(label, ts::SMALL_M, 100.0);
            let total = lw + 16.0;
            let start = sr.cx() - total / 2.0;
            g.text(label, R::new(start, sr.y, lw + 2.0, sr.h), left(ts::SMALL_M), c);
            let dir_ic = if st.sort_asc {
                Icon::SortUp
            } else {
                Icon::SortDown
            };
            icon(g, dir_ic, start + lw + 3.0, sr.cy() - 6.5, 13.0, GREEN_HI);
        } else {
            g.text(label, sr, ts::SMALL_M.center(), c);
        }
        if focused(st, &id) {
            g.round_stroke(sr, 7.5, ui::BLUE, 2.0);
        }
        sx += *bw + 2.0;
    }
    y += fh + 18.0;

    if let Some(issue) = st.discovery_issue {
        let ir = R::new(x, y, w, 36.0);
        g.round(ir, 10.0, WARN.a(0.10));
        g.round_stroke(ir, 10.0, WARN.a(0.35), 1.0);
        icon(g, Icon::Alert, ir.x + 12.0, ir.cy() - 8.5, 17.0, WARN);
        g.text(
            issue,
            R::new(ir.x + 36.0, ir.y, ir.w - 48.0, ir.h),
            left(ts::SMALL),
            WARN,
        );
        y += 46.0;
    }

    if rows.is_empty() {
        if st.refreshing && !st.refreshed_once {
            for i in 0..5 {
                skeleton_row(st, g, R::new(x, y + i as f32 * 86.0, w, 78.0));
            }
            return y + 5.0 * 86.0 + 40.0 - y0;
        }
        return empty_servers(st, g, x, y, w) - y0;
    }

    let row_h = 84.0;
    for (i, e) in rows.iter().enumerate() {
        let rr = R::new(x, y, w, row_h - 8.0);
        if rr.bottom() < st.view.y - 100.0 || rr.y > st.view.bottom() + 100.0 {
            y += row_h;
            continue;
        }
        server_row(st, g, i, e, rr);
        y += row_h;
    }
    y + 40.0 - y0
}

fn search_box(st: &mut State, g: &mut Gfx, r: R) {
    hit_cursor(st, Id::Search, r, Cursor::Text);
    let hv = hover(st, &Id::Search);
    let is_focus = st.focus == Some(Id::Search);
    let fa = st
        .anim
        .to(&Id::Search, 2, if is_focus { 1.0 } else { 0.0 }, 14.0);
    let caret = st.caret_on;
    let mut tb = std::mem::take(&mut st.search);
    ui::paint_textbox(
        g,
        r,
        &mut tb,
        input_style(false),
        "Search servers",
        is_focus,
        hv,
        fa,
        caret,
        Some(Icon::Search),
    );
    st.search = tb;
}

fn skeleton_row(st: &mut State, g: &mut Gfx, r: R) {
    st.anim.busy = true;
    let t = (st.started.elapsed().as_secs_f32() * 0.9).fract();
    g.round(r, 14.0, BG_SURFACE.a(0.6));
    let shim_x = r.x - 300.0 + (r.w + 600.0) * t;
    if g.push_round_clip(r, 14.0) {
        g.gradient(
            R::new(shim_x - 200.0, r.y, 400.0, r.h),
            0.0,
            (shim_x - 200.0, 0.0),
            (shim_x + 200.0, 0.0),
            &[
                (0.0, C::rgb(255, 255, 255).a(0.0)),
                (0.5, C::rgb(255, 255, 255).a(0.05)),
                (1.0, C::rgb(255, 255, 255).a(0.0)),
            ],
        );
        g.pop_layer();
    }
    g.round(
        R::new(r.x + 16.0, r.cy() - 23.0, 46.0, 46.0),
        12.0,
        BG_SURFACE_HI,
    );
    g.round(
        R::new(r.x + 78.0, r.y + 20.0, 220.0, 14.0),
        7.0,
        BG_SURFACE_HI,
    );
    g.round(
        R::new(r.x + 78.0, r.y + 44.0, 340.0, 11.0),
        5.5,
        BG_SURFACE_HI.a(0.7),
    );
}

fn empty_servers(st: &mut State, g: &mut Gfx, x: f32, y: f32, w: f32) -> f32 {
    let r = R::new(x, y, w, 240.0);
    g.round(r, 16.0, BG_SURFACE.a(0.5));
    g.round_stroke(r, 16.0, BORDER.a(0.6), 1.0);
    let (title, hint) = if !st.search.text.is_empty() {
        (
            "No servers match your search",
            "Try another name, tag, or clear the search box.",
        )
    } else if st.hide_empty || st.hide_full {
        (
            "No servers match your active toggles",
            "Turn off Hide Empty or Hide Full to see more servers.",
        )
    } else {
        match FILTERS[st.filter.min(FILTERS.len() - 1)].1 {
            super::ServerFilterKind::Roleplay => (
                "No Roleplay servers found",
                "Try switching to All or refreshing the server list.",
            ),
            super::ServerFilterKind::Freeroam => (
                "No Freeroam servers found",
                "Try switching to All or refreshing the server list.",
            ),
            super::ServerFilterKind::Drift => (
                "No Drift servers found",
                "Try switching to All or refreshing the server list.",
            ),
            super::ServerFilterKind::Favorites => (
                "No favorites yet",
                "Press the star on any server to keep it here.",
            ),
            super::ServerFilterKind::Lan => (
                "No LAN servers found",
                "Start a server on your network, then refresh.",
            ),
            super::ServerFilterKind::All => (
                "No servers found",
                "Refresh in a moment, or join a server by its address.",
            ),
        }
    };
    icon(g, Icon::Globe, r.cx() - 18.0, r.y + 40.0, 36.0, TEXT_3);
    g.text(
        title,
        R::new(r.x, r.y + 92.0, r.w, 28.0),
        ts::H3.center(),
        TEXT,
    );
    g.text(
        hint,
        R::new(r.x, r.y + 122.0, r.w, 24.0),
        ts::BODY.center(),
        TEXT_2,
    );
    let bw = 170.0;
    button(
        st,
        g,
        Id::Nav(Page::Direct),
        R::new(r.cx() - bw / 2.0, r.y + 164.0, bw, 42.0),
        "Direct Connect",
        Some(Icon::Link),
        BtnKind::Secondary,
    );
    y + 280.0
}

fn server_row(st: &mut State, g: &mut Gfx, i: usize, e: &HubServerEntry, rr: R) {
    let id = Id::Row(i);
    let appear = st
        .anim
        .start_to(&id, 3, -0.06 * i.min(12) as f32, 1.0, 8.0)
        .max(0.0);
    let old = g.alpha;
    g.alpha *= ease_out(appear);
    let rr = rr.offset(0.0, (1.0 - ease_out(appear)) * 8.0);
    hit(st, id.clone(), rr);
    let hv = hover(st, &id);
    let pr = press(st, &id);
    let selected = st
        .inspector
        .as_deref()
        .is_some_and(|ep| ep.eq_ignore_ascii_case(&e.endpoint));
    let sel_a = st.anim.to(&id, 5, if selected { 1.0 } else { 0.0 }, 16.0);

    let bg = BG_SURFACE.mix(BG_SURFACE_HI, (hv * 0.55 + sel_a * 0.65).min(1.0));
    let border = BORDER
        .mix(ui::hex(0x465872), hv * 0.8)
        .mix(GREEN_HI.a(0.70), sel_a);
    g.round(rr, 12.0, bg);
    g.round_stroke(rr, 12.0, border, 1.0);
    g.fill(
        R::new(rr.x + 12.0, rr.y + 1.0, (rr.w - 24.0).max(0.0), 1.0),
        TOP_HIGHLIGHT,
    );
    if sel_a > 0.01 {
        g.round(
            R::new(rr.x + 1.0, rr.y + 12.0, 3.0, rr.h - 24.0),
            1.5,
            GREEN_HI.a(sel_a),
        );
    }
    if pr > 0.01 {
        g.round(rr, 12.0, C::rgb(255, 255, 255).a(0.03 * pr));
    }
    if focused(st, &id) {
        g.round_stroke(rr, 12.0, ui::BLUE, 2.0);
    }

    let ic = R::new(rr.x + 15.0, rr.cy() - 22.0, 44.0, 44.0);
    server_icon(st, g, e, ic, 11.0);

    // Right cluster: players + capacity bar, ping dot + ms, favorite star, chevron.
    let compact_row = rr.w < 680.0;
    let chevron_x = rr.right() - 28.0;
    icon(
        g,
        Icon::Chevron,
        chevron_x,
        rr.cy() - 8.0,
        16.0,
        TEXT_3.mix(WHITE, (hv + sel_a).min(1.0)),
    );
    let star_r = R::new(chevron_x - 42.0, rr.cy() - 18.0, 36.0, 36.0);
    let ping_w = if compact_row { 68.0 } else { 78.0 };
    let ping_r = R::new(star_r.x - ping_w - 4.0, rr.y, ping_w, rr.h);
    let players_w = if compact_row { 84.0 } else { 96.0 };
    let players_r = R::new(ping_r.x - players_w - 10.0, rr.y, players_w, rr.h);

    let (pt, pc) = ping_text(e);
    let (pt_w, _) = g.measure(&pt, ts::SMALL_M, ping_r.w);
    ui::paint_ping_dot(
        g,
        (ping_r.right() - pt_w - 10.0).max(ping_r.x + 4.0),
        rr.cy(),
        e.ping_ms,
        e.online,
    );
    g.text(
        &pt,
        R::new(ping_r.x, rr.y, ping_r.w - 2.0, rr.h),
        ts::SMALL_M.right(),
        pc,
    );

    let ptxt = players_text(e);
    g.text(
        &ptxt,
        R::new(players_r.x, rr.y + 15.0, players_r.w, 20.0),
        ts::BODY_M.right(),
        WHITE,
    );
    if let Some((p, m)) = e.players {
        let bar_w = if compact_row { 64.0 } else { 74.0 };
        ui::paint_capacity_bar(
            g,
            R::new(players_r.right() - bar_w, rr.y + 44.0, bar_w, 4.5),
            p,
            m,
        );
    } else {
        g.text(
            "players",
            R::new(players_r.x, rr.y + 39.0, players_r.w, 18.0),
            ts::SMALL.right(),
            TEXT_3,
        );
    }

    // Middle block: server name + status badges, tag chips + description snippet.
    let tx = ic.right() + 14.0;
    let tw = (players_r.x - tx - 14.0).max(80.0);
    let name = e.display_name().to_owned();
    let (nw, _) = g.measure(&name, ts::LABEL, tw);
    let nw = nw.min(tw * 0.72);
    g.text(
        &name,
        R::new(tx, rr.y + 13.0, nw + 2.0, 22.0),
        left(ts::LABEL),
        WHITE,
    );

    let mut bx = tx + nw + 8.0;
    let trust = ServerTrustBadges::from_entry(e);
    let mut badges: Vec<(&str, C)> = Vec::new();
    if is_whitelisted(e) {
        badges.push(("Whitelist", ui::BLUE));
    }
    if trust.verified_identity {
        badges.push(("Verified", OK));
    }
    if e.lan {
        badges.push(("LAN", SILVER));
    }
    if e.online == Some(false) {
        badges.push(("Offline", TEXT_3));
    }
    for (label, c) in badges {
        let est = g.measure(label, T::new(11.5, Weight::Semi), 100.0).0 + 18.0;
        if bx + est > tx + tw {
            break;
        }
        bx += ui::chip(g, label, bx, rr.y + 13.0, c, c.a(0.14)) + 6.0;
    }

    // Row 2: compact tag chips + subtitle description.
    let mut sx = tx;
    let tag_limit = if tw >= 360.0 {
        3
    } else if tw >= 220.0 {
        1
    } else {
        0
    };
    let tags = server_tags(e, tag_limit);
    for t in &tags {
        let est = g.measure(t, T::new(11.5, Weight::Medium), 120.0).0 + 16.0;
        if sx + est > tx + tw * 0.55 {
            break;
        }
        let tr = R::new(sx, rr.y + 40.0, est, 20.0);
        g.round(tr, 5.0, BG_INSET_SOFT);
        g.round_stroke(tr, 5.0, BORDER_SUBTLE, 1.0);
        g.text(t, tr, T::new(11.5, Weight::Medium).center(), TEXT_2);
        sx += est + 6.0;
    }
    let rem_w = (tx + tw - sx).max(0.0);
    if rem_w >= 48.0 {
        let custom_desc = st
            .showcase_for(&e.endpoint)
            .description
            .as_deref()
            .and_then(sanitize_server_description)
            .map(|d| d.lines().next().unwrap_or_default().to_owned());
        let (sub_txt, sub_style, sub_col) = if let Some(desc) = custom_desc {
            (desc, left(T::new(12.5, Weight::Regular)), TEXT_2)
        } else if tags.is_empty() {
            (
                server_subtitle(st, e),
                left(T::new(12.5, Weight::Regular)),
                TEXT_2,
            )
        } else if e.lan {
            (
                "Local network".to_owned(),
                left(T::new(12.5, Weight::Regular)),
                TEXT_3,
            )
        } else {
            (
                e.endpoint.clone(),
                left(T::new(12.0, Weight::Regular).mono()),
                TEXT_3,
            )
        };
        g.text(
            &sub_txt,
            R::new(sx, rr.y + 40.0, rem_w, 20.0),
            sub_style,
            sub_col,
        );
    }

    // Favorite star (registered last so it wins over the row).
    let sid = Id::RowStar(i);
    hit(st, sid.clone(), star_r);
    let shv = hover(st, &sid);
    let pop = st
        .anim
        .to(&sid, 4, if e.favorite { 1.0 } else { 0.0 }, 12.0);
    if shv > 0.01 {
        g.round(star_r, 9.0, BG_SURFACE_HI.a(shv));
    }
    let size = 18.0 + 3.0 * (pop * (1.0 - pop) * 4.0);
    let sx = star_r.cx() - size / 2.0;
    let sy = star_r.cy() - size / 2.0;
    if e.favorite {
        icon(g, Icon::StarFilled, sx, sy, size, STAR);
    } else {
        icon(g, Icon::Star, sx, sy, size, TEXT_3.mix(STAR, shv * 0.8));
    }
    if focused(st, &sid) {
        g.round_stroke(star_r, 9.0, ui::BLUE, 2.0);
    }
    g.alpha = old;
}

// ------------------------------------------------------------------ slide-over server inspector

fn paint_inspector_drawer(st: &mut State, g: &mut Gfx, view: R) {
    let Some(endpoint) = st.inspected_endpoint().map(str::to_owned) else {
        return;
    };
    let e = st
        .entry(&endpoint)
        .cloned()
        .unwrap_or_else(|| HubServerEntry {
            endpoint: endpoint.clone(),
            ..Default::default()
        });
    let sc = st.showcase_for(&endpoint);
    let slide = ease_out(st.inspector_t);
    let dw = inspector_drawer_w(view.w);
    let dx = view.right() - dw * slide;
    let dr = R::new(dx, view.y, dw, view.h);

    // Narrow viewports dim the list behind the drawer and allow backdrop click-to-close.
    if view.w < 860.0 {
        g.fill(view, BG_INSET.a(0.48 * slide));
        if slide > 0.2 {
            hit(st, Id::InspectorBackdrop, view);
        }
    }

    // Soft left drop shadow cast onto the server list.
    let sh_w = 24.0;
    g.gradient(
        R::new(dr.x - sh_w, dr.y, sh_w, dr.h),
        0.0,
        (dr.x - sh_w, dr.y),
        (dr.x, dr.y),
        &[(0.0, C::rgb(0, 0, 0).a(0.0)), (1.0, C::rgb(0, 0, 0).a(0.36 * slide))],
    );

    g.fill(dr, BG_SIDEBAR);
    g.fill(R::new(dr.x, dr.y, 1.0, dr.h), BORDER);

    let prev_clip = st.clip;
    st.clip = Some(dr);
    g.push_clip(dr);

    let pad = 20.0;
    let inner_w = dw - pad * 2.0;

    // Top mini banner with bottom fade into drawer surface.
    let banner_h = 128.0;
    let br = R::new(dr.x + 1.0, dr.y, dw - 1.0, banner_h);
    let m = monogram_for_server(&e.name, &e.endpoint);
    let tint = C::from_colorref(m.fg_color);
    let banner = sc.banner_url.as_deref().and_then(|u| st.media_image(u));
    g.push_clip(br);
    if let Some(img) = banner.or(st.hero) {
        g.image_cover(img, br, 0.5, 0.45, 1.02, 1.0);
        if banner.is_none() {
            g.fill(br, BG_RAIL.a(0.56));
            g.gradient(
                br,
                0.0,
                (br.x, br.y),
                (br.right(), br.bottom()),
                &[(0.0, tint.a(0.34)), (1.0, GREEN_DEEP.a(0.22))],
            );
        }
    } else {
        g.fill(br, BG_SURFACE);
    }
    g.gradient(
        br,
        0.0,
        (0.0, br.y + 24.0),
        (0.0, br.bottom()),
        &[(0.0, BG_SIDEBAR.a(0.10)), (1.0, BG_SIDEBAR)],
    );
    g.pop_clip();

    // Overlay top-right Expand (Full Detail) & Close buttons.
    let btn_sz = 32.0;
    let close_r = R::new(dr.right() - pad - btn_sz, dr.y + 14.0, btn_sz, btn_sz);
    let exp_r = R::new(close_r.x - btn_sz - 8.0, dr.y + 14.0, btn_sz, btn_sz);
    for (id, rr, ic) in [
        (Id::InspectorFullDetail, exp_r, Icon::Expand),
        (Id::InspectorClose, close_r, Icon::Close),
    ] {
        hit(st, id.clone(), rr);
        let hv = hover(st, &id);
        g.round(rr, 8.0, BG_TOPBAR.a(0.84).mix(BG_SURFACE_HI, hv));
        g.round_stroke(rr, 8.0, BORDER.mix(GREEN_HI.a(0.65), hv), 1.0);
        icon(
            g,
            ic,
            rr.cx() - 8.0,
            rr.cy() - 8.0,
            16.0,
            SILVER.mix(WHITE, hv),
        );
        if focused(st, &id) {
            g.round_stroke(rr, 8.0, ui::BLUE, 2.0);
        }
    }

    // Overlapping server icon + title + mode line.
    let ic_r = R::new(dr.x + pad, br.bottom() - 32.0, 56.0, 56.0);
    g.round(ic_r.inset(-3.0, -3.0), 15.0, BG_SIDEBAR);
    server_icon(st, g, &e, ic_r, 12.0);

    let mode = if e.gamemode.is_empty() {
        "Freeroam".to_owned()
    } else {
        title_case(&e.gamemode)
    };
    let kind = if e.lan { "LAN" } else { "Internet" };
    let title_x = ic_r.right() + 14.0;
    let title_w = (dr.right() - pad - title_x).max(80.0);
    g.text(
        e.display_name(),
        R::new(title_x, br.bottom() - 18.0, title_w, 24.0),
        left(T::new(18.0, Weight::Semi).track(-0.2)),
        WHITE,
    );
    g.text(
        &format!("{mode} · {kind}"),
        R::new(title_x, br.bottom() + 6.0, title_w, 18.0),
        left(T::new(12.5, Weight::Regular)),
        TEXT_2,
    );

    let mut y = ic_r.bottom() + 14.0;

    // Trust & whitelist badges.
    let trust = ServerTrustBadges::from_entry(&e);
    let trust_badges = trust.badges();
    let has_badge_row = !trust_badges.is_empty() || is_whitelisted(&e);
    if has_badge_row {
        let mut bx = dr.x + pad;
        for badge in &trust_badges {
            let (ic, fg, bg) = match badge.kind {
                TrustBadgeKind::VerifiedIdentity => (Icon::Shield, OK, OK.a(0.14)),
                TrustBadgeKind::SignedResources => (Icon::Check, ui::BLUE, ui::BLUE.a(0.14)),
            };
            let est = g.measure(badge.label, T::new(12.0, Weight::Semi), 160.0).0 + 36.0;
            if bx + est <= dr.right() - pad {
                bx += ui::icon_chip(g, ic, badge.label, bx, y, fg, bg) + 6.0;
            }
        }
        if is_whitelisted(&e) {
            let est = g.measure("Whitelist", T::new(12.0, Weight::Semi), 120.0).0 + 20.0;
            if bx + est <= dr.right() - pad {
                ui::chip(g, "Whitelist", bx, y, ui::BLUE, ui::BLUE.a(0.14));
            }
        }
        y += 30.0;
    }

    // Primary Play/Connect CTA.
    button(
        st,
        g,
        Id::InspectorJoin,
        R::new(dr.x + pad, y, inner_w, 44.0),
        "Join server",
        Some(Icon::Play),
        BtnKind::Primary,
    );
    y += 54.0;

    // Secondary actions row: Favorite, Copy IP, and optional Pre-download.
    let fav_lbl = if e.favorite { "Favorited" } else { "Favorite" };
    let fav_ic = if e.favorite {
        Icon::StarFilled
    } else {
        Icon::Star
    };
    let delta_preview = st.delta_preview_for(&e);
    let prefetch_state = st.prefetch_state_for(&e.endpoint);
    let has_prefetch = st.has_prefetch_specs(&e.endpoint);
    let sec_h = 36.0;
    if has_prefetch {
        let half = (inner_w - 8.0) / 2.0;
        button(
            st,
            g,
            Id::InspectorFavorite,
            R::new(dr.x + pad, y, half, sec_h),
            fav_lbl,
            Some(fav_ic),
            BtnKind::Secondary,
        );
        button(
            st,
            g,
            Id::InspectorCopyAddr,
            R::new(dr.x + pad + half + 8.0, y, half, sec_h),
            "Copy IP",
            Some(Icon::Copy),
            BtnKind::Secondary,
        );
        y += sec_h + 8.0;
        let (pre_lbl, pre_ic) = match &prefetch_state {
            PrefetchUiState::Downloading { .. } => (
                format!("Downloading {}%", prefetch_state.percent()),
                Icon::Download,
            ),
            PrefetchUiState::Cached { .. } => ("Assets cached".to_owned(), Icon::Check),
            _ if delta_preview.as_ref().is_some_and(|p| p.is_instant()) => {
                ("Assets cached".to_owned(), Icon::Check)
            }
            _ => ("Pre-download assets".to_owned(), Icon::Download),
        };
        button(
            st,
            g,
            Id::InspectorPreDownload,
            R::new(dr.x + pad, y, inner_w, sec_h),
            &pre_lbl,
            Some(pre_ic),
            BtnKind::Secondary,
        );
        y += sec_h + 14.0;
    } else {
        let half = (inner_w - 8.0) / 2.0;
        button(
            st,
            g,
            Id::InspectorFavorite,
            R::new(dr.x + pad, y, half, sec_h),
            fav_lbl,
            Some(fav_ic),
            BtnKind::Secondary,
        );
        button(
            st,
            g,
            Id::InspectorCopyAddr,
            R::new(dr.x + pad + half + 8.0, y, half, sec_h),
            "Copy IP",
            Some(Icon::Copy),
            BtnKind::Secondary,
        );
        y += sec_h + 14.0;
    }

    // Live Metrics Card (Capacity bar, Ping dot, Download delta, Access, Endpoint).
    let dl_text = match &prefetch_state {
        PrefetchUiState::Downloading {
            bytes_done,
            bytes_total,
            ..
        } => {
            let done_mb = *bytes_done as f64 / (1024.0 * 1024.0);
            let total_mb = (*bytes_total as f64 / (1024.0 * 1024.0)).max(0.1);
            (format!("{done_mb:.1} / {total_mb:.1} MB"), ui::BLUE)
        }
        PrefetchUiState::Cached { .. } => ("Instant join (cached)".to_owned(), OK),
        _ => match &delta_preview {
            Some(p) if p.is_instant() => (p.label(), OK),
            Some(p) => (p.label(), SILVER),
            None => ("Streams on join".to_owned(), TEXT_2),
        },
    };
    let (pt, pc) = ping_text(&e);
    let mcard_h = 152.0;
    let mcard = R::new(dr.x + pad, y, inner_w, mcard_h);
    g.round(mcard, 12.0, BG_SURFACE);
    g.round_stroke(mcard, 12.0, BORDER, 1.0);
    g.fill(
        R::new(mcard.x + 12.0, mcard.y + 1.0, (mcard.w - 24.0).max(0.0), 1.0),
        TOP_HIGHLIGHT,
    );

    let mx = mcard.x + 14.0;
    let mw = mcard.w - 28.0;
    let mut my = mcard.y + 12.0;
    g.text("Players", R::new(mx, my, 90.0, 18.0), left(ts::SMALL), TEXT_3);
    g.text(
        &players_text(&e),
        R::new(mx + 90.0, my, mw - 90.0, 18.0),
        ts::SMALL_M.right(),
        WHITE,
    );
    my += 22.0;
    if let Some((p, m)) = e.players {
        ui::paint_capacity_bar(g, R::new(mx, my, mw, 5.0), p, m);
    } else {
        g.round(R::new(mx, my, mw, 5.0), 2.5, BG_INSET);
    }
    my += 16.0;

    g.text("Ping", R::new(mx, my, 80.0, 20.0), left(ts::SMALL), TEXT_3);
    let (pt_w, _) = g.measure(&pt, ts::SMALL_M, 100.0);
    ui::paint_ping_dot(g, mx + mw - pt_w - 10.0, my + 10.0, e.ping_ms, e.online);
    g.text(
        &pt,
        R::new(mx + 80.0, my, mw - 80.0, 20.0),
        ts::SMALL_M.right(),
        pc,
    );
    my += 26.0;

    g.text("Download", R::new(mx, my, 84.0, 20.0), left(ts::SMALL), TEXT_3);
    g.text(
        &dl_text.0,
        R::new(mx + 84.0, my, mw - 84.0, 20.0),
        ts::SMALL_M.right(),
        dl_text.1,
    );
    my += 26.0;

    g.text("Access", R::new(mx, my, 80.0, 20.0), left(ts::SMALL), TEXT_3);
    let (acc_txt, acc_col) = if is_whitelisted(&e) {
        ("Whitelist", ui::BLUE)
    } else {
        ("Public", TEXT)
    };
    g.text(
        acc_txt,
        R::new(mx + 80.0, my, mw - 80.0, 20.0),
        ts::SMALL_M.right(),
        acc_col,
    );
    my += 26.0;

    g.text("Address", R::new(mx, my, 74.0, 20.0), left(ts::SMALL), TEXT_3);
    g.text(
        &e.endpoint,
        R::new(mx + 74.0, my, mw - 74.0, 20.0),
        T::new(12.5, Weight::Regular).mono().right(),
        TEXT_2,
    );
    y = mcard.bottom() + 16.0;

    // External actions reserved height at bottom if present.
    let website = sc.website.as_deref().and_then(validate_website_url);
    let discord = sc.discord.as_deref().and_then(validate_discord_invite_url);
    let footer_links = usize::from(website.is_some()) + usize::from(discord.is_some());
    let footer_h = if footer_links > 0 { 44.0 + 42.0 } else { 42.0 };
    let body_bottom = dr.bottom() - pad - footer_h;

    // About description + tag chips.
    if y + 40.0 < body_bottom {
        g.text(
            "ABOUT",
            R::new(dr.x + pad, y, inner_w, 16.0),
            left(ts::EYEBROW),
            TEXT_3,
        );
        y += 22.0;
        let desc = sc
            .description
            .as_deref()
            .and_then(sanitize_server_description)
            .unwrap_or_else(|| {
                "No server description provided yet. Join or open full details to learn more."
                    .to_owned()
            });
        let tags = server_tags(&e, 5);
        let tags_h = if tags.is_empty() { 0.0 } else { 32.0 };
        let avail_desc = (body_bottom - y - tags_h - 8.0).max(20.0);
        let desc_style = T::new(13.0, Weight::Regular).wrap(1.5);
        let (_, dh) = g.measure(&desc, desc_style, inner_w);
        let box_h = dh.min(avail_desc);
        let desc_r = R::new(dr.x + pad, y, inner_w, box_h + 2.0);
        g.push_clip(desc_r);
        g.text(&desc, R::new(desc_r.x, desc_r.y, inner_w, dh + 4.0), desc_style, TEXT_2);
        g.pop_clip();
        y += box_h + 12.0;

        if !tags.is_empty() && y + 24.0 <= body_bottom {
            let mut tx = dr.x + pad;
            for t in &tags {
                let tw = g.measure(t, T::new(11.5, Weight::Medium), 140.0).0 + 18.0;
                if tx + tw > dr.right() - pad {
                    break;
                }
                let tr = R::new(tx, y, tw, 22.0);
                g.round(tr, 6.0, BG_SURFACE);
                g.round_stroke(tr, 6.0, BORDER, 1.0);
                g.text(t, tr, T::new(11.5, Weight::Medium).center(), SILVER);
                tx += tw + 6.0;
            }
        }
    }

    // Bottom pinned links + "Full details" button.
    let mut fy = dr.bottom() - pad - 36.0;
    button(
        st,
        g,
        Id::InspectorFullDetail,
        R::new(dr.x + pad, fy, inner_w, 36.0),
        "Open full server page",
        Some(Icon::Expand),
        BtnKind::Ghost,
    );
    if footer_links > 0 {
        fy -= 42.0;
        let items: Vec<(Id, &str)> = [
            website.map(|_| (Id::InspectorWebsite, "Website")),
            discord.map(|_| (Id::InspectorDiscord, "Discord")),
        ]
        .into_iter()
        .flatten()
        .collect();
        let bw = (inner_w - 8.0 * (items.len().saturating_sub(1) as f32)) / items.len() as f32;
        for (idx, (id, lbl)) in items.into_iter().enumerate() {
            button(
                st,
                g,
                id,
                R::new(dr.x + pad + idx as f32 * (bw + 8.0), fy, bw, 36.0),
                lbl,
                Some(Icon::External),
                BtnKind::Secondary,
            );
        }
    }

    g.pop_clip();
    st.clip = prev_clip;
}

// ------------------------------------------------------------------ detail

fn detail(st: &mut State, g: &mut Gfx, y0: f32) -> f32 {
    let (x, w) = content_column(st, MAX_W);
    let mut y = y0 + 26.0;
    let Some(endpoint) = st.detail.clone() else {
        return 0.0;
    };
    let e = st
        .entry(&endpoint)
        .cloned()
        .unwrap_or_else(|| HubServerEntry {
            endpoint: endpoint.clone(),
            ..Default::default()
        });
    let sc = st.showcase_for(&endpoint);

    // Top bar.
    let back_w = ui::button_width(g, "Servers", true);
    button(
        st,
        g,
        Id::Back,
        R::new(x - 8.0, y, back_w, 40.0),
        "Servers",
        Some(Icon::Back),
        BtnKind::Ghost,
    );
    button_rtl(
        st,
        g,
        Id::CopyAddr,
        x + w,
        y,
        40.0,
        "Copy address",
        Some(Icon::Copy),
        BtnKind::Secondary,
    );
    y += 56.0;

    // Banner.
    let banner_h = (st.view.h * 0.3).clamp(190.0, 270.0);
    let br = R::new(x, y, w, banner_h);
    g.shadow(br, 18.0, 0.6, 12.0);
    let m = monogram_for_server(&e.name, &e.endpoint);
    let tint = C::from_colorref(m.fg_color);
    if g.push_round_clip(br, 18.0) {
        let banner = sc.banner_url.as_deref().and_then(|u| st.media_image(u));
        match banner.or(st.hero) {
            Some(img) => {
                g.image_cover(img, br, 0.5, 0.5, 1.0, 1.0);
                if banner.is_none() {
                    g.fill(br, BG_SIDEBAR.a(0.55));
                    g.gradient(
                        br,
                        0.0,
                        (br.x, br.y),
                        (br.right(), br.bottom()),
                        &[(0.0, tint.a(0.30)), (1.0, tint.a(0.0))],
                    );
                }
            }
            None => g.fill(br, BG_SURFACE),
        }
        g.gradient(
            br,
            0.0,
            (0.0, br.y + br.h * 0.45),
            (0.0, br.bottom()),
            &[(0.0, BG_CANVAS.a(0.0)), (1.0, BG_CANVAS.a(0.85))],
        );
        g.pop_layer();
    }
    g.round_stroke(br, 18.0, BORDER, 1.0);

    // Icon overlapping the banner.
    let ic = R::new(x + 32.0, br.bottom() - 56.0, 104.0, 104.0);
    g.round(ic.inset(-5.0, -5.0), 26.0, BG_CANVAS);
    server_icon(st, g, &e, ic, 22.0);
    y = br.bottom() + 14.0;

    // Name, meta and actions.
    let join_w = 170.0;
    let actions_right = x + w;
    let join_r = R::new(actions_right - join_w, y + 4.0, join_w, 50.0);
    button(
        st,
        g,
        Id::Join,
        join_r,
        "Join server",
        Some(Icon::Play),
        BtnKind::Primary,
    );
    let fav_label = if e.favorite { "Favorited" } else { "Favorite" };
    let fav_icon = if e.favorite {
        Icon::StarFilled
    } else {
        Icon::Star
    };
    let fav_left = button_rtl(
        st,
        g,
        Id::Favorite,
        join_r.x - 10.0,
        y + 4.0,
        50.0,
        fav_label,
        Some(fav_icon),
        BtnKind::Secondary,
    );
    let delta_preview = st.delta_preview_for(&e);
    let prefetch_state = st.prefetch_state_for(&e.endpoint);
    let pre_left = if st.has_prefetch_specs(&e.endpoint) {
        let (pre_label, pre_icon) = match &prefetch_state {
            PrefetchUiState::Downloading { .. } => (
                format!("Downloading {}%", prefetch_state.percent()),
                Icon::Download,
            ),
            PrefetchUiState::Cached { .. } => ("Cached".to_owned(), Icon::Check),
            _ if delta_preview.as_ref().is_some_and(|p| p.is_instant()) => {
                ("Cached".to_owned(), Icon::Check)
            }
            _ => ("Pre-download".to_owned(), Icon::Download),
        };
        button_rtl(
            st,
            g,
            Id::PreDownload,
            fav_left - 10.0,
            y + 4.0,
            50.0,
            &pre_label,
            Some(pre_icon),
            BtnKind::Secondary,
        )
    } else {
        fav_left
    };
    let tx = ic.right() + 26.0;
    let tw = (pre_left - tx - 20.0).max(0.0);
    g.text(
        e.display_name(),
        R::new(tx, y, tw, 38.0),
        left(T::new(27.0, Weight::Semi).track(-0.4)),
        TEXT,
    );
    let mut mx = tx;
    let my = y + 40.0;
    icon(g, Icon::Users, mx, my + 1.0, 17.0, TEXT_2);
    mx += 24.0;
    let ptxt = format!("{} players", players_text(&e));
    let (pw, _) = g.measure(&ptxt, ts::BODY_M, 300.0);
    g.text(
        &ptxt,
        R::new(mx, my, pw + 4.0, 20.0),
        left(ts::BODY_M),
        TEXT,
    );
    mx += pw + 18.0;
    let (pt, pc) = ping_text(&e);
    ui::paint_ping_dot(g, mx + 5.0, my + 10.0, e.ping_ms, e.online);
    mx += 16.0;
    let (pw, _) = g.measure(&pt, ts::BODY_M, 300.0);
    g.text(&pt, R::new(mx, my, pw + 4.0, 20.0), left(ts::BODY_M), pc);
    mx += pw + 18.0;
    let mode = if e.gamemode.is_empty() {
        "Freeroam".to_owned()
    } else {
        title_case(&e.gamemode)
    };
    let kind = if e.lan { "LAN" } else { "Internet" };
    g.text(
        &format!("{mode} · {kind}"),
        R::new(mx, my, (pre_left - mx - 10.0).max(0.0), 20.0),
        left(ts::BODY),
        TEXT_2,
    );
    y += 92.0;

    // About and info.
    let info_w = if w >= 860.0 { 340.0 } else { w };
    let about_w = if w >= 860.0 { w - info_w - 24.0 } else { w };
    let pad = 26.0;
    let desc = sc
        .description
        .as_deref()
        .and_then(sanitize_server_description)
        .unwrap_or_else(|| {
            "The owner hasn't written a description for this server yet.".to_owned()
        });
    let tags: Vec<String> = e
        .tags
        .iter()
        .filter(|t| {
            !matches!(
                t.to_ascii_lowercase().as_str(),
                "lan" | "whitelisted" | "whitelist" | "whitelist-apps" | "apply"
            ) && !is_internal_trust_or_size_tag(t)
        })
        .map(|t| title_case(t))
        .collect();
    let dh = g.measure(&desc, ts::BODY.wrap(1.6), about_w - pad * 2.0).1;
    let about_h = pad + 30.0 + dh + if tags.is_empty() { 0.0 } else { 46.0 } + pad;
    let ar = R::new(x, y, about_w, about_h);
    card(g, ar);
    g.text(
        "About",
        R::new(ar.x + pad, ar.y + pad - 4.0, 200.0, 24.0),
        left(ts::H3),
        TEXT,
    );
    let mut ay = ar.y + pad + 30.0;
    let desc_c = if sc.description.is_some() {
        TEXT_2
    } else {
        TEXT_3
    };
    ay += g.measure(&desc, ts::BODY.wrap(1.6), about_w - pad * 2.0).1;
    g.text(
        &desc,
        R::new(ar.x + pad, ar.y + pad + 30.0, about_w - pad * 2.0, dh + 6.0),
        ts::BODY.wrap(1.6),
        desc_c,
    );
    if !tags.is_empty() {
        let mut cx = ar.x + pad;
        ay += 16.0;
        for t in &tags {
            if cx + 80.0 > ar.right() - pad {
                break;
            }
            cx += ui::chip(g, t, cx, ay, TEXT_2, BG_SURFACE_HI) + 8.0;
        }
    }

    let (ix, iy) = if w >= 860.0 {
        (x + about_w + 24.0, y)
    } else {
        (x, y + about_h + 24.0)
    };
    let website = sc.website.as_deref().and_then(validate_website_url);
    let discord = sc.discord.as_deref().and_then(validate_discord_invite_url);
    let trust = ServerTrustBadges::from_entry(&e);
    let trust_badges = trust.badges();
    let mut info_rows: Vec<(&str, String, bool)> = vec![
        ("Address", endpoint.clone(), true),
        ("Mode", mode.clone(), false),
        ("Players", players_text(&e), false),
        ("Ping", pt.clone(), false),
    ];
    match &prefetch_state {
        PrefetchUiState::Downloading {
            bytes_done,
            bytes_total,
            files_done,
            files_total,
        } => {
            let done_mb = *bytes_done as f64 / (1024.0 * 1024.0);
            let total_mb = (*bytes_total as f64 / (1024.0 * 1024.0)).max(0.1);
            info_rows.push((
                "Download",
                format!("{done_mb:.1} / {total_mb:.1} MB ({files_done}/{files_total})"),
                false,
            ));
        }
        PrefetchUiState::Cached { .. } => {
            info_rows.push(("Download", "Instant join (cached)".to_owned(), false));
        }
        _ => {
            if let Some(ref preview) = delta_preview {
                info_rows.push(("Download", preview.label(), false));
            }
        }
    }
    if is_whitelisted(&e) {
        info_rows.push(("Access", "Whitelist".to_owned(), false));
    }
    let trust_section_h = if trust_badges.is_empty() { 0.0 } else { 34.0 };
    let supports_f02 = server_supports_in_launcher_apply(&e);
    // The approved-players note wraps to as many lines as the panel width needs.
    let wl_note_h = g.measure(WHITELIST_NOTE, ts::SMALL.wrap(1.45), info_w - pad * 2.0).1;
    let wl_section_h = if supports_f02 {
        98.0
    } else if is_whitelisted(&e) {
        wl_note_h + 16.0
    } else {
        0.0
    };
    let links = usize::from(website.is_some()) + usize::from(discord.is_some());
    let info_h = pad
        + 30.0
        + trust_section_h
        + info_rows.len() as f32 * 34.0
        + if links > 0 {
            16.0 + links as f32 * 52.0
        } else {
            0.0
        }
        + pad
        - 6.0
        + wl_section_h;
    let ir = R::new(ix, iy, info_w, info_h);
    card(g, ir);
    g.text(
        "Server info",
        R::new(ir.x + pad, ir.y + pad - 4.0, 200.0, 24.0),
        left(ts::H3),
        TEXT,
    );
    let mut ry = ir.y + pad + 34.0;
    if !trust_badges.is_empty() {
        let mut bx = ir.x + pad;
        for badge in &trust_badges {
            let (ic, fg, bg) = match badge.kind {
                TrustBadgeKind::VerifiedIdentity => (Icon::Shield, OK, OK.a(0.14)),
                TrustBadgeKind::SignedResources => (Icon::Check, ui::BLUE, ui::BLUE.a(0.14)),
            };
            bx += ui::icon_chip(g, ic, badge.label, bx, ry - 4.0, fg, bg) + 8.0;
        }
        ry += trust_section_h;
    }
    for (label, value, mono) in &info_rows {
        g.text(
            label,
            R::new(ir.x + pad, ry, 90.0, 24.0),
            left(ts::SMALL),
            TEXT_3,
        );
        let t = if *mono {
            T::new(13.5, Weight::Regular).mono().right()
        } else {
            ts::SMALL_M.right()
        };
        let c = if *label == "Ping" {
            pc
        } else if *label == "Download" && delta_preview.as_ref().is_some_and(|d| d.is_instant()) {
            OK
        } else {
            TEXT
        };
        g.text(
            value,
            R::new(ir.x + pad + 80.0, ry, info_w - pad * 2.0 - 80.0, 24.0),
            t,
            c,
        );
        ry += 34.0;
    }
    if supports_f02 {
        ry += 4.0;
        let iw = info_w - pad * 2.0;
        let phase_summary = st
            .whitelist
            .as_ref()
            .filter(|w| w.endpoint.eq_ignore_ascii_case(&endpoint))
            .map(|w| match &w.phase {
                WhitelistPhase::Loading => (
                    "Checking application status...",
                    TEXT_2,
                    None::<(&'static str, C, C)>,
                    None::<(Id, &'static str, BtnKind)>,
                    None::<(Id, &'static str)>,
                ),
                WhitelistPhase::Unavailable => (
                    "Apply on this server's website or Discord.",
                    TEXT_2,
                    Some(("External apply", ui::BLUE, BG_SURFACE_HI)),
                    None,
                    Some((Id::WhitelistRefresh, "Retry")),
                ),
                WhitelistPhase::Ready {
                    status,
                    form_open,
                    submitting,
                    ..
                } => {
                    let active = status.as_ref().and_then(|s| s.active_application.as_ref());
                    match active.map(|a| a.status) {
                        Some(ApplicationStatus::Accepted) => (
                            "Your player ID is whitelisted on this server.",
                            OK,
                            Some(("Approved", OK, OK.a(0.14))),
                            None,
                            Some((Id::WhitelistRefresh, "Refresh")),
                        ),
                        Some(ApplicationStatus::Pending) => (
                            "Application submitted and awaiting staff review.",
                            WARN,
                            Some(("Pending review", WARN, WARN.a(0.14))),
                            Some((
                                Id::WhitelistWithdraw,
                                if *submitting { "Withdrawing..." } else { "Withdraw" },
                                BtnKind::Secondary,
                            )),
                            Some((Id::WhitelistRefresh, "Check status")),
                        ),
                        Some(ApplicationStatus::Rejected) => {
                            let can_reapply = status.as_ref().is_none_or(|s| s.can_submit);
                            (
                                if can_reapply {
                                    "Previous application was declined."
                                } else {
                                    "Previous application declined (cooldown active)."
                                },
                                DANGER,
                                Some(("Declined", DANGER, DANGER.a(0.14))),
                                can_reapply.then_some((
                                    Id::WhitelistToggleForm,
                                    if *form_open { "Close form" } else { "Apply again" },
                                    BtnKind::Secondary,
                                )),
                                Some((Id::WhitelistRefresh, "Refresh")),
                            )
                        }
                        _ => (
                            "Apply right here using your AmericasM player ID.",
                            TEXT_2,
                            Some(("Applications open", ui::BLUE, ui::BLUE.a(0.14))),
                            Some((
                                Id::WhitelistToggleForm,
                                if *form_open { "Close form" } else { "Apply to server" },
                                BtnKind::Primary,
                            )),
                            None,
                        ),
                    }
                }
            })
            .unwrap_or((
                "Apply right here using your AmericasM player ID.",
                TEXT_2,
                Some(("Applications open", ui::BLUE, ui::BLUE.a(0.14))),
                Some((Id::WhitelistRefresh, "Load form", BtnKind::Secondary)),
                None,
            ));

        if let Some((chip_txt, fg, bg)) = phase_summary.2 {
            ui::chip(g, chip_txt, ir.x + pad, ry, fg, bg);
        }
        g.text(
            phase_summary.0,
            R::new(ir.x + pad, ry + 28.0, iw, 22.0),
            left(ts::SMALL),
            phase_summary.1,
        );
        let mut bx = ir.x + pad;
        let by = ry + 54.0;
        if let Some((bid, blbl, bkind)) = phase_summary.3 {
            let bw = (g.measure(blbl, ts::BODY_M, 260.0).0 + 32.0).clamp(96.0, iw);
            button(st, g, bid, R::new(bx, by, bw, 36.0), blbl, None, bkind);
            bx += bw + 8.0;
        }
        if let Some((gid, glbl)) = phase_summary.4 {
            let gw = (g.measure(glbl, ts::BODY_M, 200.0).0 + 24.0).max(68.0);
            if bx + gw <= ir.right() - pad + 4.0 {
                button(
                    st,
                    g,
                    gid,
                    R::new(bx, by, gw, 36.0),
                    glbl,
                    None,
                    BtnKind::Ghost,
                );
            }
        }
        ry += 94.0;
    } else if is_whitelisted(&e) {
        g.text(
            WHITELIST_NOTE,
            R::new(ir.x + pad, ry + 2.0, info_w - pad * 2.0, wl_note_h + 4.0),
            ts::SMALL.wrap(1.45),
            ui::BLUE,
        );
        ry += wl_note_h + 16.0;
    }
    if links > 0 {
        ry += 8.0;
        g.fill(
            R::new(ir.x + pad, ry, info_w - pad * 2.0, 1.0),
            C::rgb(255, 255, 255).a(0.06),
        );
        ry += 12.0;
        for (id, label, url) in [
            (Id::Website, "Website", website),
            (Id::Discord, "Discord", discord),
        ] {
            let Some(url) = url else { continue };
            let lr = R::new(ir.x + pad, ry, info_w - pad * 2.0, 44.0);
            hit(st, id.clone(), lr);
            let hv = hover(st, &id);
            g.round(lr, 10.0, BG_INSET.mix(BG_SURFACE_HI, hv));
            g.text(
                label,
                R::new(lr.x + 14.0, lr.y, 90.0, lr.h),
                left(ts::SMALL_M),
                TEXT,
            );
            let host = url
                .trim_start_matches("https://")
                .split('/')
                .next()
                .unwrap_or_default()
                .to_owned();
            g.text(
                &host,
                R::new(lr.x + 90.0, lr.y, lr.w - 130.0, lr.h),
                ts::SMALL.right(),
                TEXT_3.mix(TEXT_2, hv),
            );
            icon(
                g,
                Icon::External,
                lr.right() - 30.0,
                lr.cy() - 8.0,
                16.0,
                TEXT_3.mix(TEXT, hv),
            );
            if focused(st, &id) {
                g.round_stroke(lr, 10.0, ui::BLUE, 2.0);
            }
            ry += 52.0;
        }
    }
    let mut bottom = (ar.bottom()).max(ir.bottom());
    if supports_f02 {
        bottom = paint_whitelist_form_card(st, g, &endpoint, x, bottom + 24.0, w).unwrap_or(bottom);
    }
    bottom + 40.0 - y0
}

fn paint_whitelist_form_card(
    st: &mut State,
    g: &mut Gfx,
    endpoint: &str,
    x: f32,
    y: f32,
    w: f32,
) -> Option<f32> {
    let p = st
        .whitelist
        .as_ref()
        .filter(|p| p.endpoint.eq_ignore_ascii_case(endpoint))?;
    let (form, submitting, error) = match &p.phase {
        WhitelistPhase::Ready {
            form,
            form_open: true,
            submitting,
            error,
            ..
        } => ((**form).clone(), *submitting, error.clone()),
        _ => return None,
    };

    let pad = 26.0;
    let inner_w = w - pad * 2.0;
    let intro_h = if form.intro_text.trim().is_empty() {
        0.0
    } else {
        g.measure(form.intro_text.trim(), ts::BODY.wrap(1.5), inner_w).1 + 14.0
    };
    let field_block_h: f32 = form
        .fields
        .iter()
        .map(|f| match f.field_type {
            FormFieldType::Checkbox => 46.0,
            FormFieldType::Select => 78.0,
            FormFieldType::ShortText | FormFieldType::LongText => 84.0,
        })
        .sum();
    let err_h = if error.is_some() { 32.0 } else { 0.0 };
    let total_h = pad + 32.0 + intro_h + 84.0 + field_block_h + err_h + 52.0 + pad;
    let cr = R::new(x, y, w, total_h);
    card(g, cr);

    let mut fy = cr.y + pad;
    g.text(
        "Whitelist application",
        R::new(cr.x + pad, fy - 4.0, inner_w, 26.0),
        left(ts::H3),
        TEXT,
    );
    fy += 32.0;
    if !form.intro_text.trim().is_empty() {
        let ih = g.measure(form.intro_text.trim(), ts::BODY.wrap(1.5), inner_w).1;
        g.text(
            form.intro_text.trim(),
            R::new(cr.x + pad, fy, inner_w, ih + 4.0),
            ts::BODY.wrap(1.5),
            TEXT_2,
        );
        fy += ih + 14.0;
    }

    // Display name TextBox
    g.text(
        "Display name *",
        R::new(cr.x + pad, fy, inner_w, 20.0),
        left(ts::SMALL_M),
        TEXT_2,
    );
    fy += 24.0;
    let dn_rect = R::new(cr.x + pad, fy, inner_w.min(420.0), 46.0);
    hit_cursor(st, Id::WhitelistDisplayName, dn_rect, Cursor::Text);
    let dn_hv = hover(st, &Id::WhitelistDisplayName);
    let dn_foc = st.focus == Some(Id::WhitelistDisplayName);
    let dn_fa = st
        .anim
        .to(&Id::WhitelistDisplayName, 2, if dn_foc { 1.0 } else { 0.0 }, 14.0);
    let caret = st.caret_on;
    if let Some(panel) = st.whitelist.as_mut() {
        let mut tb = std::mem::take(&mut panel.display_name);
        ui::paint_textbox(
            g,
            dn_rect,
            &mut tb,
            input_style(false),
            "Your in-game name",
            dn_foc,
            dn_hv,
            dn_fa,
            caret,
            None,
        );
        panel.display_name = tb;
    }
    fy += 60.0;

    // Configurable server form fields
    for (idx, field) in form.fields.iter().enumerate() {
        let label = if field.required {
            format!("{} *", field.label)
        } else {
            field.label.clone()
        };
        match field.field_type {
            FormFieldType::ShortText | FormFieldType::LongText => {
                g.text(
                    &label,
                    R::new(cr.x + pad, fy, inner_w, 20.0),
                    left(ts::SMALL_M),
                    TEXT_2,
                );
                fy += 24.0;
                let id = Id::WhitelistTextField(idx);
                let fr = R::new(cr.x + pad, fy, inner_w, 46.0);
                hit_cursor(st, id.clone(), fr, Cursor::Text);
                let hv = hover(st, &id);
                let is_foc = st.focus.as_ref() == Some(&id);
                let fa = st.anim.to(&id, 2, if is_foc { 1.0 } else { 0.0 }, 14.0);
                let ph = if field.placeholder.is_empty() {
                    "Type your answer..."
                } else {
                    field.placeholder.as_str()
                };
                if let Some(panel) = st.whitelist.as_mut()
                    && let Some(WhitelistAnswer::Text(slot)) = panel.answers.get_mut(idx)
                {
                    let mut tb = std::mem::take(slot);
                    ui::paint_textbox(g, fr, &mut tb, input_style(false), ph, is_foc, hv, fa, caret, None);
                    *slot = tb;
                }
                fy += 60.0;
            }
            FormFieldType::Select => {
                g.text(
                    &label,
                    R::new(cr.x + pad, fy, inner_w, 20.0),
                    left(ts::SMALL_M),
                    TEXT_2,
                );
                fy += 24.0;
                let id = Id::WhitelistOptionField(idx);
                let sel_idx = st
                    .whitelist
                    .as_ref()
                    .and_then(|p| match p.answers.get(idx) {
                        Some(WhitelistAnswer::Select(i)) => Some(*i),
                        _ => None,
                    })
                    .unwrap_or(0);
                let cur_opt = field
                    .options
                    .get(sel_idx)
                    .map(String::as_str)
                    .unwrap_or("Select an option");
                let sr = R::new(cr.x + pad, fy, inner_w.min(420.0), 42.0);
                hit(st, id.clone(), sr);
                let hv = hover(st, &id);
                g.round(sr, 10.0, BG_INSET.mix(BG_SURFACE_HI, hv * 0.5));
                g.round_stroke(sr, 10.0, BORDER.mix(ui::BLUE, hv * 0.5), 1.0);
                g.text(
                    cur_opt,
                    R::new(sr.x + 14.0, sr.y, sr.w - 110.0, sr.h),
                    left(ts::BODY),
                    TEXT,
                );
                g.text(
                    "Click to cycle",
                    R::new(sr.right() - 104.0, sr.y, 90.0, sr.h),
                    ts::SMALL.right(),
                    TEXT_3,
                );
                if focused(st, &id) {
                    g.round_stroke(sr, 10.0, ui::BLUE, 2.0);
                }
                fy += 54.0;
            }
            FormFieldType::Checkbox => {
                let id = Id::WhitelistOptionField(idx);
                let checked = st
                    .whitelist
                    .as_ref()
                    .and_then(|p| match p.answers.get(idx) {
                        Some(WhitelistAnswer::Checkbox(on)) => Some(*on),
                        _ => None,
                    })
                    .unwrap_or(false);
                let rr = R::new(cr.x + pad, fy, inner_w, 36.0);
                hit(st, id.clone(), rr);
                let hv = hover(st, &id);
                let box_r = R::new(rr.x, rr.cy() - 10.0, 20.0, 20.0);
                g.round(
                    box_r,
                    5.0,
                    if checked {
                        GREEN
                    } else {
                        BG_INSET.mix(BG_SURFACE_HI, hv * 0.6)
                    },
                );
                g.round_stroke(
                    box_r,
                    5.0,
                    if checked { GREEN_HI } else { BORDER },
                    1.0,
                );
                if checked {
                    icon(g, Icon::Check, box_r.x + 3.0, box_r.y + 3.0, 14.0, TEXT);
                }
                g.text(
                    &label,
                    R::new(box_r.right() + 12.0, rr.y, inner_w - 36.0, rr.h),
                    left(ts::BODY),
                    TEXT,
                );
                if focused(st, &id) {
                    g.round_stroke(rr, 8.0, ui::BLUE, 2.0);
                }
                fy += 46.0;
            }
        }
    }

    if let Some(ref err) = error {
        g.text(
            err,
            R::new(cr.x + pad, fy, inner_w, 24.0),
            left(ts::SMALL_M),
            DANGER,
        );
        fy += 32.0;
    }

    let sub_lbl = if submitting {
        "Submitting..."
    } else {
        "Submit application"
    };
    let sub_w = (g.measure(sub_lbl, ts::BODY_M, 260.0).0 + 36.0).max(164.0);
    button(
        st,
        g,
        Id::WhitelistSubmit,
        R::new(cr.x + pad, fy + 4.0, sub_w, 42.0),
        sub_lbl,
        None,
        BtnKind::Primary,
    );
    let can_w = (g.measure("Cancel", ts::BODY_M, 140.0).0 + 28.0).max(84.0);
    button(
        st,
        g,
        Id::WhitelistToggleForm,
        R::new(cr.x + pad + sub_w + 10.0, fy + 4.0, can_w, 42.0),
        "Cancel",
        None,
        BtnKind::Ghost,
    );
    Some(cr.bottom())
}

// ------------------------------------------------------------------ direct connect

fn direct(st: &mut State, g: &mut Gfx, y0: f32) -> f32 {
    let (x, w) = content_column(st, 740.0);
    let mut y = y0 + (st.view.h * 0.06).clamp(26.0, 64.0);
    g.text("Direct Connect", R::new(x, y, w, 40.0), left(ts::H1), WHITE);
    y += 42.0;
    g.text(
        "Join any server by its address, or paste an americasm:// invite link.",
        R::new(x, y, w, 24.0),
        left(ts::BODY),
        TEXT_2,
    );
    y += 38.0;

    let cr = R::new(x, y, w, 198.0);
    card(g, cr);
    // Subtle 2px logo-green accent seam along the top of the primary connect card.
    g.gradient(
        R::new(cr.x + 16.0, cr.y + 1.0, (cr.w - 32.0).max(0.0), 2.0),
        1.0,
        (cr.x, cr.y),
        (cr.right(), cr.y),
        &[(0.0, GREEN), (0.65, GREEN_HI), (1.0, GREEN_DEEP)],
    );
    let pad = 24.0;
    let btn_w = 152.0;
    let field = R::new(
        cr.x + pad,
        cr.y + pad,
        cr.w - pad * 3.0 + 12.0 - btn_w,
        52.0,
    );
    hit_cursor(st, Id::DirectInput, field, Cursor::Text);
    let hv = hover(st, &Id::DirectInput);
    let is_focus = st.focus == Some(Id::DirectInput);
    let fa = st
        .anim
        .to(&Id::DirectInput, 2, if is_focus { 1.0 } else { 0.0 }, 14.0);
    let caret = st.caret_on;
    let mut tb = std::mem::take(&mut st.direct);
    ui::paint_textbox(
        g,
        field,
        &mut tb,
        input_style(true),
        "play.example.com:30120",
        is_focus,
        hv,
        fa,
        caret,
        None,
    );
    st.direct = tb;
    button(
        st,
        g,
        Id::Connect,
        R::new(field.right() + 12.0, field.y, btn_w, field.h),
        "Connect",
        Some(Icon::Play),
        BtnKind::Primary,
    );

    // Live validation + matching known-server lookup.
    let raw = st.direct.text.trim().to_owned();
    let vy = field.bottom() + 12.0;
    let mut matched_entry: Option<HubServerEntry> = None;
    let (msg, c, ic) = if raw.is_empty() {
        ("Example: play.example.com:30120".to_owned(), TEXT_3, None)
    } else {
        match sanitize_direct_connect_addr(&raw) {
            Ok(t) => {
                let addr = t.to_server_addr();
                matched_entry = st.entry(&addr).cloned();
                (
                    format!("Ready to connect to {addr}"),
                    OK,
                    Some(Icon::Check),
                )
            }
            Err(_) => (
                "That address doesn't look right. Use host:port.".to_owned(),
                DANGER,
                Some(Icon::Alert),
            ),
        }
    };
    let mut mx = field.x + 2.0;
    if let Some(ic) = ic {
        icon(g, ic, mx, vy + 3.0, 16.0, c);
        mx += 22.0;
    }
    g.text(&msg, R::new(mx, vy, cr.w - pad * 2.0 - 24.0, 22.0), left(ts::SMALL), c);

    // Performance mode toggle inside the connect card.
    let sep = cr.y + 128.0;
    g.fill(R::new(cr.x + pad, sep, cr.w - pad * 2.0, 1.0), BORDER_SUBTLE);
    let tr = R::new(cr.x + pad, sep + 10.0, cr.w - pad * 2.0, 48.0);
    g.text(
        "Performance mode",
        R::new(tr.x, tr.y + 4.0, tr.w - 80.0, 22.0),
        left(ts::BODY_M),
        TEXT,
    );
    g.text(
        "Uses less memory for smoother frame rates on modest PCs.",
        R::new(tr.x, tr.y + 25.0, tr.w - 80.0, 20.0),
        left(ts::SMALL),
        TEXT_3,
    );
    toggle(st, g, R::new(tr.right() - 44.0, tr.y, 44.0, tr.h));
    y += cr.h + 20.0;

    // Live server status preview when the typed address matches a discovered/known server.
    if let Some(ref e) = matched_entry {
        let pr = R::new(x, y, w, 92.0);
        card(g, pr);
        g.round(
            R::new(pr.x + 1.0, pr.y + 14.0, 3.0, pr.h - 28.0),
            1.5,
            GREEN_HI,
        );
        let ic_r = R::new(pr.x + 18.0, pr.cy() - 24.0, 48.0, 48.0);
        server_icon(st, g, e, ic_r, 11.0);

        let right_w = 148.0;
        let tx = ic_r.right() + 14.0;
        let tw = (pr.right() - right_w - 22.0 - tx).max(100.0);
        g.text(
            "LIVE SERVER PREVIEW",
            R::new(tx, pr.y + 13.0, tw, 15.0),
            left(T::new(10.5, Weight::Semi).track(1.1)),
            GREEN_HI,
        );
        g.text(
            e.display_name(),
            R::new(tx, pr.y + 30.0, tw, 24.0),
            left(ts::LABEL),
            WHITE,
        );
        let sub = server_subtitle(st, e);
        g.text(
            &sub,
            R::new(tx, pr.y + 56.0, tw, 18.0),
            left(T::new(12.5, Weight::Regular)),
            TEXT_2,
        );

        let rx = pr.right() - right_w - 18.0;
        let (pt, pc) = ping_text(e);
        let (pt_w, _) = g.measure(&pt, ts::SMALL_M, 90.0);
        ui::paint_ping_dot(g, rx + right_w - pt_w - 10.0, pr.y + 27.0, e.ping_ms, e.online);
        g.text(
            &pt,
            R::new(rx, pr.y + 18.0, right_w, 18.0),
            ts::SMALL_M.right(),
            pc,
        );
        g.text(
            &format!("{} players", players_text(e)),
            R::new(rx, pr.y + 42.0, right_w, 18.0),
            ts::SMALL_M.right(),
            WHITE,
        );
        if let Some((p, m)) = e.players {
            ui::paint_capacity_bar(g, R::new(rx + 28.0, pr.y + 66.0, right_w - 28.0, 4.5), p, m);
        }
        y += pr.h + 24.0;
    } else {
        y += 12.0;
    }

    g.text(
        "RECENT SERVERS",
        R::new(x, y, w, 20.0),
        left(ts::EYEBROW),
        TEXT_2,
    );
    y += 30.0;
    let recents = st.recents();
    if recents.is_empty() {
        g.text(
            "Servers you join show up here.",
            R::new(x, y, w, 24.0),
            left(ts::BODY),
            TEXT_3,
        );
        return y + 60.0 - y0;
    }
    for (i, e) in recents.iter().enumerate() {
        let rr = R::new(x, y, w, 72.0);
        let rid = Id::Recent(i);
        let hv = st.anim.to(
            &rid,
            0,
            if st.hover.as_ref() == Some(&rid) {
                1.0
            } else {
                0.0
            },
            16.0,
        );
        g.round(rr, 12.0, BG_SURFACE.mix(BG_SURFACE_HI, hv * 0.55));
        g.round_stroke(rr, 12.0, BORDER.mix(GREEN_HI.a(0.55), hv), 1.0);
        g.fill(
            R::new(rr.x + 12.0, rr.y + 1.0, (rr.w - 24.0).max(0.0), 1.0),
            TOP_HIGHLIGHT,
        );
        server_icon(
            st,
            g,
            e,
            R::new(rr.x + 15.0, rr.cy() - 21.0, 42.0, 42.0),
            10.0,
        );
        let tx = rr.x + 70.0;
        let tw = (rr.w - 70.0 - 296.0).max(120.0);
        g.text(
            e.display_name(),
            R::new(tx, rr.y + 14.0, tw, 22.0),
            left(ts::BODY_M),
            WHITE,
        );
        g.text(
            &e.endpoint,
            R::new(tx, rr.y + 38.0, tw, 18.0),
            left(T::new(12.5, Weight::Regular).mono()),
            TEXT_3,
        );

        let players_x = rr.right() - 284.0;
        g.text(
            &players_text(e),
            R::new(players_x, rr.y + 16.0, 74.0, 18.0),
            ts::SMALL_M.right(),
            TEXT,
        );
        if let Some((p, m)) = e.players {
            ui::paint_capacity_bar(g, R::new(players_x + 12.0, rr.y + 42.0, 62.0, 4.0), p, m);
        }

        let (pt, pc) = ping_text(e);
        let (pt_w, _) = g.measure(&pt, ts::SMALL_M, 74.0);
        let ping_right = rr.right() - 122.0;
        ui::paint_ping_dot(g, ping_right - pt_w - 10.0, rr.cy(), e.ping_ms, e.online);
        g.text(
            &pt,
            R::new(ping_right - 74.0, rr.y, 74.0, rr.h),
            ts::SMALL_M.right(),
            pc,
        );

        button(
            st,
            g,
            rid,
            R::new(rr.right() - 104.0, rr.cy() - 18.0, 90.0, 36.0),
            "Rejoin",
            None,
            BtnKind::Secondary,
        );
        y += 80.0;
    }
    y + 30.0 - y0
}

fn toggle(st: &mut State, g: &mut Gfx, r: R) {
    let id = Id::SeriesToggle;
    hit(st, id.clone(), r);
    let hv = hover(st, &id);
    let on = st
        .anim
        .to(&id, 2, if st.series_s { 1.0 } else { 0.0 }, 14.0);
    ui::paint_toggle(g, r, on, hv, focused(st, &id));
}

// ------------------------------------------------------------------ settings

fn settings(st: &mut State, g: &mut Gfx, y0: f32) -> f32 {
    let (x, w) = content_column(st, 860.0);
    let mut y = y0 + 34.0;
    g.text("Settings", R::new(x, y, 300.0, 40.0), left(ts::H1), TEXT);
    let (tw, _) = g.measure("Settings", ts::H1, 400.0);
    let badge = st.preflight.summary_badge();
    let (fg, bg) = if st.preflight.is_checking {
        (ui::BLUE, ui::BLUE.a(0.14))
    } else if st.preflight.all_ready() {
        (OK, OK.a(0.14))
    } else {
        (WARN, WARN.a(0.14))
    };
    let cw = ui::chip(g, &badge, x + tw + 16.0, y + 10.0, fg, bg);
    g.text(
        &format!("Version {VERSION}"),
        R::new(x + tw + cw + 30.0, y + 4.0, 200.0, 34.0),
        left(ts::SMALL),
        TEXT_3,
    );
    y += 64.0;

    let check = |kind: PreflightKind| st.preflight.checks.iter().find(|c| c.kind == kind).cloned();
    let host = check(PreflightKind::HostRuntime);
    let install = check(PreflightKind::InstallFiles);
    let cache = check(PreflightKind::PipelineCache);
    let updates = check(PreflightKind::Updates);

    // Game.
    y = group(g, "Game", x, y, w);
    let folder = st
        .target_dir()
        .map_or_else(|| "Not set up yet".to_owned(), |d| d.display().to_string());
    let rr = R::new(x, y, w, 84.0);
    row_card(g, rr);
    g.text(
        "Host build folder",
        R::new(rr.x + 22.0, rr.y + 16.0, 220.0, 22.0),
        left(ts::BODY_M),
        TEXT,
    );
    if let Some(h) = &host {
        let (lw, _) = g.measure("Host build folder", ts::BODY_M, 300.0);
        let (c, b) = if h.tone == PreflightTone::Ready {
            (OK, OK.a(0.14))
        } else {
            (WARN, WARN.a(0.14))
        };
        let label = st
            .preflight
            .host_name
            .clone()
            .map_or_else(|| h.value.clone(), |n| format!("{n} detected"));
        ui::chip(g, &label, rr.x + 22.0 + lw + 12.0, rr.y + 16.0, c, b);
    }
    let bl = button_rtl(
        st,
        g,
        Id::ChangeFolder,
        rr.right() - 20.0,
        rr.cy() - 20.0,
        40.0,
        "Change",
        Some(Icon::Folder),
        BtnKind::Secondary,
    );
    g.text(
        &folder,
        R::new(rr.x + 22.0, rr.y + 44.0, bl - rr.x - 40.0, 22.0),
        left(T::new(13.5, Weight::Regular).mono()),
        TEXT_2,
    );
    y += rr.h + 10.0;

    let rr = R::new(x, y, w, 84.0);
    row_card(g, rr);
    g.text(
        "Game files folder",
        R::new(rr.x + 22.0, rr.y + 16.0, 220.0, 22.0),
        left(ts::BODY_M),
        TEXT,
    );
    let (lw, _) = g.measure("Game files folder", ts::BODY_M, 300.0);
    let (game_chip, game_fg, game_bg, game_sub, game_mono) = match st.game_dir() {
        Some(dir) => ("Found", OK, OK.a(0.14), dir.display().to_string(), true),
        None => (
            "Not set",
            WARN,
            WARN.a(0.14),
            "Select the folder holding game_scarlett_master.exe".to_owned(),
            false,
        ),
    };
    ui::chip(
        g,
        game_chip,
        rr.x + 22.0 + lw + 12.0,
        rr.y + 16.0,
        game_fg,
        game_bg,
    );
    let bl = button_rtl(
        st,
        g,
        Id::ChangeGameFiles,
        rr.right() - 20.0,
        rr.cy() - 20.0,
        40.0,
        "Change",
        Some(Icon::Folder),
        BtnKind::Secondary,
    );
    let game_sub_style = if game_mono {
        left(T::new(13.5, Weight::Regular).mono())
    } else {
        left(ts::SMALL)
    };
    g.text(
        &game_sub,
        R::new(rr.x + 22.0, rr.y + 44.0, bl - rr.x - 40.0, 22.0),
        game_sub_style,
        TEXT_2,
    );
    y += rr.h + 10.0;

    let rr = R::new(x, y, w, 84.0);
    row_card(g, rr);
    row_text(
        g,
        rr,
        "Performance mode",
        "Uses less memory for smoother frame rates on modest PCs.",
        100.0,
    );
    toggle(st, g, R::new(rr.right() - 66.0, rr.y, 44.0, rr.h));
    y += rr.h + 30.0;

    // Install.
    y = group(g, "Install & updates", x, y, w);
    let rr = R::new(x, y, w, 84.0);
    row_card(g, rr);
    let bl = button_rtl(
        st,
        g,
        Id::Repair,
        rr.right() - 20.0,
        rr.cy() - 20.0,
        40.0,
        "Verify & repair",
        Some(Icon::Shield),
        BtnKind::Primary,
    );
    let bl = button_rtl(
        st,
        g,
        Id::Recheck,
        bl - 10.0,
        rr.cy() - 20.0,
        40.0,
        "Re-check",
        None,
        BtnKind::Secondary,
    );
    let sub = install
        .as_ref()
        .map_or_else(|| "Checking…".to_owned(), |c| c.detail.clone());
    row_text(
        g,
        rr,
        "AmericasM client files",
        &sub,
        rr.right() - bl + 10.0,
    );
    y += rr.h + 10.0;
    for (title, c) in [("Automatic updates", updates), ("Streaming cache", cache)] {
        let rr = R::new(x, y, w, 76.0);
        row_card(g, rr);
        let (value, detail, tone) = c.map_or(
            ("Checking…".to_owned(), String::new(), PreflightTone::Info),
            |c| (c.value, c.detail, c.tone),
        );
        let (fc, bc) = match tone {
            PreflightTone::Ready => (OK, OK.a(0.14)),
            PreflightTone::Warn => (WARN, WARN.a(0.14)),
            PreflightTone::Info => (ui::BLUE, ui::BLUE.a(0.14)),
        };
        let (vw, _) = g.measure(&value, T::new(12.0, Weight::Semi), 400.0);
        ui::chip(
            g,
            &value,
            rr.right() - 22.0 - vw - 18.0,
            rr.cy() - 11.0,
            fc,
            bc,
        );
        row_text(g, rr, title, &detail, vw + 60.0);
        y += rr.h + 10.0;
    }
    y += 20.0;

    // Player.
    y = group(g, "Player ID", x, y, w);
    let rr = R::new(x, y, w, 84.0);
    row_card(g, rr);
    let bl = button_rtl(
        st,
        g,
        Id::RestoreIdentity,
        rr.right() - 20.0,
        rr.cy() - 20.0,
        40.0,
        "Restore",
        None,
        BtnKind::Secondary,
    );
    let bl = button_rtl(
        st,
        g,
        Id::BackupIdentity,
        bl - 10.0,
        rr.cy() - 20.0,
        40.0,
        "Back up",
        Some(Icon::Download),
        BtnKind::Secondary,
    );
    row_text(
        g,
        rr,
        "Player identity",
        "Back up your private player ID so your characters follow you to a new PC.",
        rr.right() - bl + 10.0,
    );
    y += rr.h + 30.0;

    // Help.
    y = group(g, "Help", x, y, w);
    let rr = R::new(x, y, w, 84.0);
    row_card(g, rr);
    let bl = button_rtl(
        st,
        g,
        Id::ExportCrash,
        rr.right() - 20.0,
        rr.cy() - 20.0,
        40.0,
        "Export report",
        Some(Icon::FileText),
        BtnKind::Secondary,
    );
    let bl = button_rtl(
        st,
        g,
        Id::OpenLogs,
        bl - 10.0,
        rr.cy() - 20.0,
        40.0,
        "Open logs",
        Some(Icon::Folder),
        BtnKind::Secondary,
    );
    row_text(
        g,
        rr,
        "Logs & crash reports",
        "Open the log folder, or save a report without personal details for support.",
        rr.right() - bl + 10.0,
    );
    y += rr.h + 10.0;
    let rr = R::new(x, y, w, 84.0);
    row_card(g, rr);
    let bl = button_rtl(
        st,
        g,
        Id::ShowSetupGuide,
        rr.right() - 20.0,
        rr.cy() - 20.0,
        40.0,
        "Setup guide",
        Some(Icon::Check),
        BtnKind::Secondary,
    );
    row_text(
        g,
        rr,
        "Setup guide",
        "Re-open the 3-step setup checklist on the Home screen.",
        rr.right() - bl + 10.0,
    );
    y += rr.h + 28.0;
    g.text(
        "Singleplayer saves are never touched by AmericasM. Multiplayer data lives in its own folder.",
        R::new(x, y, w, 22.0),
        left(ts::SMALL),
        TEXT_3,
    );
    y + 60.0 - y0
}

fn group(g: &mut Gfx, title: &str, x: f32, y: f32, w: f32) -> f32 {
    g.text(
        &title.to_uppercase(),
        R::new(x + 2.0, y, w, 20.0),
        left(ts::EYEBROW),
        TEXT_3,
    );
    y + 30.0
}

fn row_card(g: &mut Gfx, r: R) {
    g.round(r, 12.0, BG_SURFACE);
    g.round_stroke(r, 12.0, BORDER, 1.0);
    g.fill(
        R::new(r.x + 12.0, r.y + 1.0, (r.w - 24.0).max(0.0), 1.0),
        TOP_HIGHLIGHT,
    );
}

fn row_text(g: &mut Gfx, r: R, title: &str, sub: &str, right_reserved: f32) {
    let w = (r.w - 44.0 - right_reserved).max(120.0);
    let has_sub = !sub.is_empty();
    let ty = if has_sub {
        r.y + r.h / 2.0 - 22.0
    } else {
        r.cy() - 11.0
    };
    g.text(
        title,
        R::new(r.x + 22.0, ty, w, 22.0),
        left(ts::BODY_M),
        TEXT,
    );
    if has_sub {
        g.text(
            sub,
            R::new(r.x + 22.0, ty + 24.0, w, 20.0),
            left(ts::SMALL),
            TEXT_3,
        );
    }
}

// ------------------------------------------------------------------ toasts

fn toasts(st: &mut State, g: &mut Gfx) {
    if st.toasts.is_empty() {
        return;
    }
    let now = Instant::now();
    let (w, h) = st.size;
    let tw = 420.0f32.min(w - 48.0);
    let mut y = h - 24.0;
    let list: Vec<_> = st
        .toasts
        .iter()
        .map(|t| (t.text.clone(), t.kind, t.born, t.closing))
        .collect();
    for (text, kind, born, closing) in list.into_iter().rev() {
        let open = ease_out(now.duration_since(born).as_secs_f32() / 0.28);
        let close = closing.map_or(0.0, |c| {
            (now.duration_since(c).as_secs_f32() / 0.25).min(1.0)
        });
        let vis = open * (1.0 - close);
        if open < 1.0 || closing.is_some() {
            st.anim.busy = true;
        }
        let th = g.measure(&text, ts::BODY.wrap(1.45), tw - 92.0).1 + 32.0;
        let th = th.max(58.0);
        let r = R::new(w - tw - 24.0, y - th + (1.0 - vis) * 18.0, tw, th);
        let old = g.alpha;
        g.alpha = vis;
        g.shadow(r, 12.0, 0.9, 14.0);
        g.round(r, 12.0, BG_SURFACE_HI);
        g.round_stroke(r, 12.0, BORDER, 1.0);
        g.fill(
            R::new(r.x + 12.0, r.y + 1.0, (r.w - 24.0).max(0.0), 1.0),
            TOP_HIGHLIGHT,
        );
        let (c, ic) = match kind {
            ToastKind::Success => (OK, Icon::Check),
            ToastKind::Error => (DANGER, Icon::Alert),
            ToastKind::Info => (ui::BLUE, Icon::Bell),
        };
        g.round(R::new(r.x, r.y + 12.0, 3.0, r.h - 24.0), 1.5, c);
        icon(g, ic, r.x + 18.0, r.y + 18.0, 20.0, c);
        g.text(
            &text,
            R::new(r.x + 50.0, r.y + 16.0, r.w - 92.0, r.h - 24.0),
            ts::BODY.wrap(1.45),
            TEXT,
        );
        let cr = R::new(r.right() - 38.0, r.y + 12.0, 28.0, 28.0);
        if vis > 0.5 {
            hit(st, Id::ToastClose, cr);
        }
        let hv = hover(st, &Id::ToastClose);
        icon(
            g,
            Icon::Close,
            cr.x + 6.0,
            cr.y + 6.0,
            16.0,
            TEXT_3.mix(TEXT, hv),
        );
        g.alpha = old;
        y = r.y - 10.0;
    }
    let _ = Duration::ZERO;
}

/// Greetings shown as the home headline, the same as in game.
const GREETINGS: &[&str] = &[
    "Welcome.",
    "Hi.",
    "Hey there.",
    "Welcome back.",
    "Good to see you.",
    "Hello.",
];

/// Greeting for the time of day: morning 05-12, afternoon 12-18, evening otherwise.
const fn time_greeting(hour: u8) -> &'static str {
    match hour {
        5..=11 => "Good morning.",
        12..=17 => "Good afternoon.",
        _ => "Good evening.",
    }
}

fn local_hour() -> u8 {
    let mut st = windows_sys::Win32::Foundation::SYSTEMTIME {
        wYear: 0,
        wMonth: 0,
        wDayOfWeek: 0,
        wDay: 0,
        wHour: 0,
        wMinute: 0,
        wSecond: 0,
        wMilliseconds: 0,
    };
    // SAFETY: GetLocalTime only writes the SYSTEMTIME it is given.
    unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&raw mut st) };
    st.wHour as u8
}

/// Home headline: picked at random once per launcher start, then fixed until it closes.
fn greeting() -> &'static str {
    static PICK: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    PICK.get_or_init(|| {
        if cfg!(test) {
            return GREETINGS[0];
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        // Mix the clock so neighbouring starts don't land on neighbouring greetings.
        let mut x = nanos ^ u64::from(std::process::id()).rotate_left(32);
        x ^= x >> 33;
        x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
        x ^= x >> 33;
        let index = (x % (GREETINGS.len() as u64 + 1)) as usize;
        GREETINGS
            .get(index)
            .copied()
            .unwrap_or_else(|| time_greeting(local_hour()))
    })
}
