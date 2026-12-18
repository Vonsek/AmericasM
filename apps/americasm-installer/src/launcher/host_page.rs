use super::{
    BtnKind, Gfx, Icon, Id, Page, R, State, TEXT_2, WHITE, button, button_rtl, content_column,
    group, left, row_card, ts, wrapped,
};

pub(super) fn host_page(st: &mut State, g: &mut Gfx, y0: f32) -> f32 {
    let (x, w) = content_column(st, 860.0);
    let mut y = y0 + 32.0;
    g.text(
        "Server resources",
        R::new(x, y, w, 40.0),
        left(ts::H1),
        WHITE,
    );
    y += 46.0;
    y += wrapped(
        g,
        "Browse community resources here. To install a script, start your managed server and open its panel in your browser. Sign in there to review the files and confirm installation.",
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
    y = group(g, "Managed servers on this PC", x, y + 70.0, w);
    let servers = match &st.hosted {
        Ok(list) if !list.is_empty() => list.len(),
        result => {
            let note = result
                .as_ref()
                .err()
                .copied()
                .unwrap_or("No managed servers found. Open Host again to refresh this list.");
            return y + wrapped(g, note, x, y, w, ts::BODY, TEXT_2) + 32.0 - y0;
        }
    };
    for index in 0..servers {
        let Ok(list) = &st.hosted else { break };
        let server = &list[index];
        let path = server.folder.display().to_string();
        let enabled = server.scripts_link().is_some();
        let label = if enabled {
            "Local server"
        } else {
            "Local panel disabled or unsupported"
        };
        row_card(g, R::new(x, y, w, 84.0));
        g.text(
            label,
            R::new(x + 16.0, y + 10.0, w - 32.0, 24.0),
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
            button_rtl(
                st,
                g,
                Id::HostScripts(index),
                x + w - 16.0,
                y + 6.0,
                34.0,
                "Open scripts panel",
                Some(Icon::Link),
                BtnKind::Secondary,
            );
        }
        y += 96.0;
    }
    y + 24.0 - y0
}
