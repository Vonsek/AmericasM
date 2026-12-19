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
            return y + wrapped(g, note, x, y, w, ts::BODY, TEXT_2) + 32.0 - y0;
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
    y + 24.0 - y0
}
