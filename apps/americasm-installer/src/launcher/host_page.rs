//! The Host page: make a server on this PC (Easy or Advanced) and run it.

use super::super::gfx::{Gfx, R, T, Weight};
use super::super::ui::{self, BtnKind, Icon, Id, icon, left, ts};
use super::super::ui::{
    BG_INSET, BG_SURFACE, BG_SURFACE_HI, BORDER, DANGER, GREEN, GREEN_HI, OK, TEXT, TEXT_2, TEXT_3,
    WARN, WHITE,
};
use super::super::{Cursor, State};
use super::{
    Page, VERSION, button, button_rtl, content_column, focused, group, hit, hit_cursor, hover,
    input_style, row_card, spinner, wrapped,
};

/// A text field for the Host page.
fn host_field(st: &mut State, g: &mut Gfx, id: Id, r: R, placeholder: &str, mono: bool) {
    hit_cursor(st, id.clone(), r, Cursor::Text);
    let hv = hover(st, &id);
    let is_focus = st.focus.as_ref() == Some(&id);
    let fa = st.anim.to(&id, 2, if is_focus { 1.0 } else { 0.0 }, 14.0);
    let caret = st.caret_on;
    let Some(tb) = st.host_box(&id) else { return };
    let mut tb = std::mem::take(tb);
    ui::paint_textbox(
        g,
        r,
        &mut tb,
        input_style(mono),
        placeholder,
        is_focus,
        hv,
        fa,
        caret,
        None,
    );
    if let Some(slot) = st.host_box(&id) {
        *slot = tb;
    }
}

/// A selectable card (kind or mode). Returns nothing; the click goes through `id`.
#[allow(clippy::too_many_arguments)]
fn choice_card(st: &mut State, g: &mut Gfx, id: Id, r: R, title: &str, sub: &str, on: bool) {
    hit(st, id.clone(), r);
    let hv = hover(st, &id);
    g.round(r, 12.0, if on { GREEN.a(0.16) } else { BG_SURFACE });
    g.round(r, 12.0, BG_SURFACE_HI.a(0.5 * hv));
    g.round_stroke(
        r,
        12.0,
        if on { GREEN_HI } else { BORDER },
        if on { 2.0 } else { 1.0 },
    );
    if focused(st, &id) {
        g.round_stroke(r, 12.0, ui::BLUE, 2.0);
    }
    g.text(
        title,
        R::new(r.x + 18.0, r.y + 14.0, r.w - 36.0, 22.0),
        left(ts::LABEL),
        WHITE,
    );
    wrapped(
        g,
        sub,
        r.x + 18.0,
        r.y + 40.0,
        r.w - 36.0,
        ts::SMALL,
        TEXT_2,
    );
}

fn uptime_text(secs: u64) -> String {
    match secs {
        0..60 => "just started".to_owned(),
        60..3600 => format!("up {} min", secs / 60),
        _ => format!("up {} h {} min", secs / 3600, secs % 3600 / 60),
    }
}

pub(super) fn host_page(st: &mut State, g: &mut Gfx, y0: f32) -> f32 {
    use super::super::host::{HostMode, PLAYER_CHOICES};
    use americasm_installer::server_host::{ServerKind, Step};

    let (x, w) = content_column(st, 860.0);
    let mut y = y0 + (st.view.h * 0.05).clamp(24.0, 56.0);
    g.text("Host a Server", R::new(x, y, w, 40.0), left(ts::H1), WHITE);
    y += 44.0;
    y += wrapped(
        g,
        "Run your own AmericasM server on this PC. You and your friends join it like any other server.",
        x,
        y,
        w,
        ts::BODY,
        TEXT_2,
    ) + 22.0;

    // Servers made on this PC.
    if !st.host.servers.is_empty() {
        y = group(g, "Your servers", x, y, w);
        for i in 0..st.host.servers.len() {
            let (name, folder, port, live, starting) = {
                let s = &st.host.servers[i];
                (
                    s.name(),
                    s.folder.display().to_string(),
                    s.ends.game_port,
                    s.live,
                    s.starting.is_some(),
                )
            };
            let rr = R::new(x, y, w, 150.0);
            row_card(g, rr);
            let (status, c) = match (live, starting) {
                (Some(l), _) => (
                    format!(
                        "Running · {} of {} players · {}",
                        l.players,
                        l.max_players,
                        uptime_text(l.uptime_secs)
                    ),
                    OK,
                ),
                (None, true) => ("Starting...".to_owned(), WARN),
                (None, false) => ("Stopped".to_owned(), TEXT_3),
            };
            g.text(
                &name,
                R::new(rr.x + 22.0, rr.y + 16.0, rr.w - 44.0, 24.0),
                left(ts::H3),
                WHITE,
            );
            if starting && live.is_none() {
                spinner(st, g, rr.x + 30.0, rr.y + 55.0, 6.0, WARN);
                g.text(
                    &status,
                    R::new(rr.x + 44.0, rr.y + 44.0, rr.w - 66.0, 22.0),
                    left(ts::SMALL_M),
                    c,
                );
            } else {
                g.round(R::new(rr.x + 24.0, rr.y + 52.0, 8.0, 8.0), 4.0, c);
                g.text(
                    &status,
                    R::new(rr.x + 40.0, rr.y + 44.0, rr.w - 62.0, 22.0),
                    left(ts::SMALL_M),
                    c,
                );
            }
            g.text(
                &format!("{folder}  ·  port {port}"),
                R::new(rr.x + 22.0, rr.y + 68.0, rr.w - 44.0, 20.0),
                left(T::new(12.5, Weight::Regular).mono()),
                TEXT_3,
            );
            let bh = 38.0;
            let by = rr.bottom() - bh - 16.0;
            let mut bx = rr.x + 22.0;
            let mut put =
                |st: &mut State, g: &mut Gfx, id: Id, label: &str, ic: Icon, kind: BtnKind| {
                    let bw = ui::button_width(g, label, true);
                    if bx + bw <= rr.right() - 16.0 {
                        button(st, g, id, R::new(bx, by, bw, bh), label, Some(ic), kind);
                    }
                    bx += bw + 8.0;
                };
            if live.is_some() {
                put(
                    st,
                    g,
                    Id::HostJoin(i),
                    "Join my server",
                    Icon::Play,
                    BtnKind::Primary,
                );
                put(
                    st,
                    g,
                    Id::HostPanel(i),
                    "Control panel",
                    Icon::Sliders,
                    BtnKind::Secondary,
                );
                put(
                    st,
                    g,
                    Id::HostInvite(i),
                    "Invite friends",
                    Icon::Users,
                    BtnKind::Secondary,
                );
                put(st, g, Id::HostStop(i), "Stop", Icon::Close, BtnKind::Ghost);
            } else {
                if !starting {
                    put(
                        st,
                        g,
                        Id::HostStart(i),
                        "Start",
                        Icon::Play,
                        BtnKind::Primary,
                    );
                }
                put(
                    st,
                    g,
                    Id::HostOpenFolder(i),
                    "Open folder",
                    Icon::Folder,
                    BtnKind::Secondary,
                );
                put(
                    st,
                    g,
                    Id::HostEditConfig(i),
                    "Edit config",
                    Icon::FileText,
                    BtnKind::Secondary,
                );
                put(
                    st,
                    g,
                    Id::HostFirewall(i),
                    "Allow through firewall",
                    Icon::Shield,
                    BtnKind::Ghost,
                );
            }
            y += rr.h + 10.0;
        }
        y += wrapped(
            g,
            "Friends on your Wi-Fi join with Invite friends. Friends over the internet need UDP port 30120 and TCP port 30122 open on your router, or a VPS. Guide: docs/START_HERE.md on the AmericasM GitHub page.",
            x + 2.0,
            y,
            w - 4.0,
            ts::SMALL,
            TEXT_3,
        ) + 26.0;
    }

    // Make a new server.
    y = group(g, "Make a new server", x, y, w);
    let Some(mode) = st.host.mode else {
        g.text(
            "How do you want to set up your server?",
            R::new(x, y, w, 24.0),
            left(ts::LABEL),
            TEXT,
        );
        y += 36.0;
        let cw = (w - 12.0) / 2.0;
        choice_card(
            st,
            g,
            Id::HostMode(0),
            R::new(x, y, cw, 104.0),
            "Easy",
            "Three short choices in plain words. Best if you haven't run a server before.",
            false,
        );
        choice_card(
            st,
            g,
            Id::HostMode(1),
            R::new(x + cw + 12.0, y, cw, 104.0),
            "Advanced",
            "You pick the folder and every number. Then edit the config file by hand.",
            false,
        );
        return y + 104.0 + 60.0 - y0;
    };

    let advanced = mode == HostMode::Advanced;
    let cr_y = y;
    let pad = 24.0;
    let ix = x + pad;
    let iw = w - pad * 2.0;
    let mut iy = cr_y + pad;
    // The height is known only at the end, so the frame is drawn last (an outline, no fill).

    let label = |g: &mut Gfx, text: &str, y: f32| {
        g.text(text, R::new(ix, y, iw, 22.0), left(ts::BODY_M), TEXT);
    };
    label(
        g,
        if advanced {
            "Server name (sv_hostname)"
        } else {
            "What is your server called?"
        },
        iy,
    );
    iy += 28.0;
    host_field(
        st,
        g,
        Id::HostName,
        R::new(ix, iy, iw, 46.0),
        "Sunny Bay Roleplay",
        false,
    );
    iy += 62.0;

    label(
        g,
        if advanced {
            "Starter (preset and recipe)"
        } else {
            "What kind of server?"
        },
        iy,
    );
    iy += 30.0;
    let kw = (iw - 3.0 * 10.0) / 4.0;
    for (k, kind) in ServerKind::ALL.iter().enumerate() {
        let on = st.host.kind == *kind;
        choice_card(
            st,
            g,
            Id::HostKind(k as u8),
            R::new(ix + k as f32 * (kw + 10.0), iy, kw, 96.0),
            kind.label(),
            kind.sentence(),
            on,
        );
    }
    iy += 112.0;

    if advanced {
        let half = (iw - 12.0) / 2.0;
        label(g, "Max players (sv_maxclients, 1 to 1024)", iy);
        iy += 28.0;
        host_field(
            st,
            g,
            Id::HostMaxInput,
            R::new(ix, iy, half.min(200.0), 46.0),
            "64",
            true,
        );
        iy += 62.0;
        label(g, "Folder (must be new or empty)", iy);
        iy += 28.0;
        host_field(
            st,
            g,
            Id::HostFolderInput,
            R::new(ix, iy, iw, 46.0),
            "C:\\Servers\\My Server",
            true,
        );
        iy += 58.0;
        iy += wrapped(
            g,
            "Ports, the control panel address and every other setting are in the config file: use Edit config after it is made, or the control panel's Advanced setup.",
            ix,
            iy,
            iw,
            ts::SMALL,
            TEXT_3,
        ) + 16.0;
    } else {
        label(g, "How many players at once?", iy);
        iy += 30.0;
        let mut px = ix;
        for (i, n) in PLAYER_CHOICES.iter().enumerate() {
            let id = Id::HostPlayers(i as u8);
            let r = R::new(px, iy, 76.0, 40.0);
            let on = st.host.players == *n;
            hit(st, id.clone(), r);
            let hv = hover(st, &id);
            g.round(r, 10.0, if on { GREEN.a(0.18) } else { BG_INSET });
            g.round(r, 10.0, BG_SURFACE_HI.a(0.5 * hv));
            g.round_stroke(
                r,
                10.0,
                if on { GREEN_HI } else { BORDER },
                if on { 2.0 } else { 1.0 },
            );
            g.text(&n.to_string(), r, ts::BTN, if on { WHITE } else { TEXT_2 });
            px += 86.0;
        }
        g.text(
            "64 is fine for most servers.",
            R::new(px + 8.0, iy + 9.0, (ix + iw - px - 8.0).max(0.0), 22.0),
            left(ts::SMALL),
            TEXT_3,
        );
        iy += 56.0;
        let folder = st
            .host
            .target_folder()
            .map_or_else(String::new, |f| f.display().to_string());
        iy += wrapped(
            g,
            &format!("It goes in {folder}"),
            ix,
            iy,
            iw,
            ts::SMALL,
            TEXT_3,
        ) + 14.0;
    }

    // Progress, error, or the create button.
    if let Some(step) = st.host.step {
        let steps = [Step::Download, Step::Check, Step::Unpack, Step::SetUp];
        let at = steps.iter().position(|s| *s == step).unwrap_or(0);
        for (i, s) in steps.iter().enumerate() {
            let c = if i < at {
                OK
            } else if i == at {
                WHITE
            } else {
                TEXT_3
            };
            if i < at {
                icon(g, Icon::Check, ix, iy + 2.0, 18.0, OK);
            } else if i == at {
                spinner(st, g, ix + 9.0, iy + 11.0, 7.0, GREEN_HI);
            } else {
                g.round(R::new(ix + 5.0, iy + 7.0, 8.0, 8.0), 4.0, TEXT_3.a(0.5));
            }
            g.text(
                s.text(),
                R::new(ix + 28.0, iy, iw - 28.0, 22.0),
                left(ts::BODY),
                c,
            );
            iy += 28.0;
        }
    } else {
        if let Some(err) = st.host.error.clone() {
            icon(g, Icon::Alert, ix, iy + 2.0, 18.0, DANGER);
            iy += wrapped(g, &err, ix + 26.0, iy, iw - 26.0, ts::BODY, DANGER) + 12.0;
        }
        let label = if advanced {
            "Create server"
        } else {
            "Create my server"
        };
        let bw = ui::button_width(g, label, true);
        button(
            st,
            g,
            Id::HostCreate,
            R::new(ix, iy, bw, 46.0),
            label,
            Some(Icon::Download),
            BtnKind::Primary,
        );
        let other = if advanced {
            "Switch to Easy"
        } else {
            "Switch to Advanced"
        };
        let ow = ui::button_width(g, other, false);
        button(
            st,
            g,
            Id::HostMode(if advanced { 0 } else { 1 }),
            R::new(ix + iw - ow, iy, ow, 46.0),
            other,
            None,
            BtnKind::Ghost,
        );
        iy += 62.0;
        iy += wrapped(
            g,
            &format!(
                "Downloads the server for version {VERSION} from the official GitHub release and checks it against the release's checksums before anything is installed."
            ),
            ix,
            iy,
            iw,
            ts::SMALL,
            TEXT_3,
        );
    }
    let frame = R::new(x, cr_y, w, iy + pad - cr_y);
    g.round_stroke(frame, 14.0, BORDER, 1.0);
    g.round(
        R::new(
            frame.x + 16.0,
            frame.y + 1.0,
            (frame.w - 32.0).max(0.0),
            2.0,
        ),
        1.0,
        GREEN,
    );
    existing_servers(st, g, x, w, frame.bottom() + 48.0) + 36.0 - y0
}

/// Server folders added with "Add existing server": their resources and local scripts panel.
fn existing_servers(st: &mut State, g: &mut Gfx, x: f32, w: f32, y0: f32) -> f32 {
    let mut y = group(g, "Server resources", x, y0, w);
    y += wrapped(
        g,
        "Add an existing server folder, then start the server and choose Manage to sign in on the Resources page. You can also use its scripts panel in your browser.",
        x,
        y,
        w,
        ts::BODY,
        TEXT_2,
    ) + 18.0;
    button(
        st,
        g,
        Id::Nav(Page::Store),
        R::new(x, y, 184.0, 38.0),
        "Browse resources",
        Some(Icon::Folder),
        BtnKind::Primary,
    );
    button(
        st,
        g,
        Id::AddExistingHost,
        R::new(x + 196.0, y, 208.0, 38.0),
        "Add existing server",
        Some(Icon::Folder),
        BtnKind::Secondary,
    );
    y = group(g, "Managed servers on this PC", x, y + 70.0, w);
    let servers = match &st.hosted {
        Ok(list) if !list.is_empty() => list.len(),
        result => {
            let note = result.as_ref().err().copied().unwrap_or(
                "No managed servers found. Choose Add existing server to register a server folder.",
            );
            return y + wrapped(g, note, x, y, w, ts::BODY, TEXT_2);
        }
    };
    for index in 0..servers {
        let Ok(list) = &st.hosted else { break };
        let server = list[index].clone();
        let path = server.folder.display().to_string();
        let enabled = server.scripts_link().is_some();
        let label = server.panel_port().map_or_else(
            || "Local panel disabled or unsupported".to_owned(),
            |port| format!("127.0.0.1:{port}"),
        );
        row_card(g, R::new(x, y, w, 84.0));
        g.text(
            &label,
            R::new(
                x + 16.0,
                y + 10.0,
                if enabled { w - 344.0 } else { w - 32.0 },
                24.0,
            ),
            left(ts::H3),
            WHITE,
        );
        g.text(
            &path,
            R::new(x + 16.0, y + 43.0, w - 32.0, 22.0),
            left(ts::SMALL),
            TEXT_2,
        );
        if enabled {
            let right = button_rtl(
                st,
                g,
                Id::HostScripts(server.clone()),
                x + w - 16.0,
                y + 6.0,
                34.0,
                "Open scripts panel",
                Some(Icon::Link),
                BtnKind::Secondary,
            );
            button_rtl(
                st,
                g,
                Id::ManageHost(server),
                right - 8.0,
                y + 6.0,
                34.0,
                "Manage",
                None,
                BtnKind::Primary,
            );
        }
        y += 96.0;
    }
    y
}
