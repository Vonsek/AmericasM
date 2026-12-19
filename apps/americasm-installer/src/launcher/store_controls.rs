use super::super::resource_actions::{Change, mask};
use super::{
    BtnKind, Cursor, Gfx, Id, Page, R, State, TEXT_2, WARN, WHITE, button_rtl, hit_cursor, hover,
    input_style, left, ts, ui, wrapped,
};
use americasm_installer::hub::community_store::CatalogItem;

pub(super) fn host_controls(st: &mut State, g: &mut Gfx, x: f32, mut y: f32, w: f32) -> f32 {
    let Some(server) = st.resources.host.as_ref() else {
        let right = button_rtl(
            st,
            g,
            Id::Nav(Page::Host),
            x + w,
            y,
            36.0,
            "Choose Host",
            None,
            BtnKind::Secondary,
        );
        g.text(
            "Manage resources on a local server",
            R::new(x, y + 6.0, right - x - 12.0, 24.0),
            left(ts::BODY),
            WHITE,
        );
        return y + 54.0;
    };
    let Some(port) = server.panel_port() else {
        return y;
    };
    let address = format!("127.0.0.1:{port}  ·  {}", server.folder.display());
    let right = if st.resources.busy() {
        x + w
    } else {
        button_rtl(
            st,
            g,
            Id::StoreSignOut,
            x + w,
            y,
            34.0,
            if st.resources.inventory.is_some() {
                "Sign out"
            } else {
                "Cancel"
            },
            None,
            BtnKind::Ghost,
        )
    };
    g.text(
        &address,
        R::new(x, y + 5.0, right - x - 10.0, 24.0),
        left(ts::BODY),
        WHITE,
    );
    y += 42.0;
    if st.resources.busy() {
        g.text(
            "Waiting for the local Host…",
            R::new(x, y, w, 24.0),
            left(ts::BODY),
            TEXT_2,
        );
        return y + 42.0;
    }
    if st.resources.inventory.is_some() {
        return y
            + wrapped(
                g,
                "Review the source first. Install and Update start the author’s code on this Host. Remove moves it to the recovery archive.",
                x,
                y,
                w,
                ts::SMALL,
                TEXT_2,
            )
            + 18.0;
    }
    y += wrapped(
        g,
        "Enter the running Host’s admin token. The launcher sends it only to the local address above and never saves it.",
        x,
        y,
        w,
        ts::SMALL,
        TEXT_2,
    ) + 10.0;
    let right = button_rtl(
        st,
        g,
        Id::StoreSignIn,
        x + w,
        y,
        40.0,
        "Sign in",
        None,
        BtnKind::Primary,
    );
    let r = R::new(x, y, right - x - 12.0, 40.0);
    hit_cursor(st, Id::StoreToken, r, Cursor::Text);
    let over = hover(st, &Id::StoreToken);
    let focused = st.focus == Some(Id::StoreToken);
    let animation = st
        .anim
        .to(&Id::StoreToken, 2, if focused { 1.0 } else { 0.0 }, 14.0);
    let mut display = mask(&st.resources.token);
    ui::paint_textbox(
        g,
        r,
        &mut display,
        input_style(false),
        "Admin token",
        focused,
        over,
        animation,
        st.caret_on,
        None,
    );
    st.resources.token.scroll = display.scroll;
    y + 60.0
}

pub(super) fn listing_controls(st: &mut State, g: &mut Gfx, item: &CatalogItem, r: R) {
    let Some(inventory) = &st.resources.inventory else {
        return;
    };
    let revision = st.resources.revision;
    let action = |change| Id::StoreAction(revision, item.id, change);
    let lookup = item
        .repo
        .as_deref()
        .ok_or("No linked repository.")
        .and_then(|repo| inventory.lookup(item.id, repo));
    let mut right = r.right();
    let (label, color) = match lookup {
        Err(reason) => (reason.to_owned(), WARN),
        Ok(None) => {
            let repo = item.repo.clone().unwrap_or_default();
            if !st.resources.busy() {
                right = button_rtl(
                    st,
                    g,
                    action(Change::Install),
                    right,
                    r.y,
                    r.h,
                    "Install",
                    None,
                    BtnKind::Primary,
                );
            }
            (repo, TEXT_2)
        }
        Ok(Some(package)) => {
            let mut note = format!("Installed  ·  {} {}", package.name, package.version);
            if !package.dependencies.is_empty() {
                note.push_str(&format!(
                    "  ·  Requires {}",
                    package.dependencies.join(", ")
                ));
            }
            if !st.resources.busy() {
                right = button_rtl(
                    st,
                    g,
                    action(Change::Remove),
                    right,
                    r.y,
                    r.h,
                    "Remove",
                    None,
                    BtnKind::Ghost,
                ) - 8.0;
                right = button_rtl(
                    st,
                    g,
                    action(Change::Update),
                    right,
                    r.y,
                    r.h,
                    "Update",
                    None,
                    BtnKind::Secondary,
                );
            }
            (note, TEXT_2)
        }
    };
    g.text(
        &label,
        R::new(r.x, r.y + 6.0, right - r.x - 10.0, 22.0),
        left(ts::SMALL),
        color,
    );
}
