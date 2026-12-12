use super::*;

fn state(dpi: u32) -> HubWindowState {
    let mut state = HubWindowState {
        hwnd: null_mut(),
        search_edit: null_mut(),
        direct_edit: null_mut(),
        edit_bg_brush: null_mut(),
        icon_small: null_mut(),
        dpi,
        fonts: FontSet::create(dpi),
        target_dir: Some(PathBuf::from("Quick Play test profile")),
        known_servers_path: None,
        all_entries: vec![],
        filtered_entries: vec![],
        selected_endpoint: None,
        tab: HubTab::All,
        search_query: String::new(),
        direct_addr: String::new(),
        series_s_mode: false,
        status_line: "Pick a server and press Connect, or double-click it.".into(),
        status_is_error: false,
        hits: vec![],
        hovered: None,
        pressed: None,
        focus: None,
        focus_visible: false,
        tracking_mouse: false,
        suppress_edit_change: false,
        scroll: 0,
        updates: None,
        tab_counts: [0; 5],
        launched: None,
    };
    for (name, mode, n, ping) in [
        ("Harbor City", "Roleplay", 27, 38),
        ("Coastline", "Freeroam", 8, 24),
        ("Open Grid", "Race", 12, 72),
        ("Studio", "Sandbox", 2, 4),
        ("Sunset Circuit", "Drift", 11, 55),
    ] {
        state.all_entries.push(HubServerEntry {
            name: name.into(),
            gamemode: mode.into(),
            endpoint: format!("play{n}.example:30120"),
            listed: n != 2,
            lan: n == 2,
            favorite: n == 27,
            last_connected_unix: if n == 27 { 1 } else { 0 },
            online: Some(true),
            players: Some((n, 64)),
            ping_ms: Some(ping),
            ..Default::default()
        });
    }
    state.refresh_filtered();
    state
}

#[test]
fn hub_tabs_fit_before_search_and_route_clicks_at_each_scale() {
    for dpi in [96, 120, 144, 192] {
        let mut st = state(dpi);
        let (w, h) = (st.s(HUB_CLIENT_W), st.s(HUB_CLIENT_H));
        // SAFETY: offscreen memory DC. No window, install or network access.
        unsafe {
            let dc = CreateCompatibleDC(null_mut());
            assert!(!dc.is_null());
            st.paint(dc, w, h);
            DeleteDC(dc);
        }
        let search = st.layout(w, h).search;
        let mut right = 0;
        for id in [
            HubControlId::TabAll,
            HubControlId::TabInternet,
            HubControlId::TabLan,
            HubControlId::TabFavorites,
            HubControlId::TabRecents,
        ] {
            let rect = st.hits.iter().find(|r| r.id == id).unwrap().rect;
            assert!(
                rect.left >= right && rect.right <= search.left,
                "overlap at {dpi} DPI"
            );
            right = rect.right;
            assert_eq!(
                st.hit_test((rect.left + rect.right) / 2, rect.top + 1),
                Some(id)
            );
        }
        st.handle_click(HubControlId::TabInternet);
        assert_eq!(st.filtered_entries.len(), 4);
        st.handle_click(HubControlId::TabLan);
        assert_eq!(st.filtered_entries.len(), 1);
        st.select_row(0);
        assert_eq!(st.direct_addr, "play2.example:30120");
        st.handle_click(HubControlId::TabFavorites);
        assert_eq!(st.filtered_entries[0].name, "Harbor City");
    }
}

#[test]
fn capture_offscreen_fixture() {
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDIBSection, DIB_RGB_COLORS, GdiFlush,
    };
    let mut st = state(144);
    let (w, h) = (st.s(HUB_CLIENT_W), st.s(HUB_CLIENT_H));
    unsafe {
        let dc = CreateCompatibleDC(null_mut());
        assert!(!dc.is_null());
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        let mut bits = null_mut();
        let dib = CreateDIBSection(
            dc,
            &raw const bmi,
            DIB_RGB_COLORS,
            &raw mut bits,
            null_mut(),
            0,
        );
        assert!(!dib.is_null() && !bits.is_null());
        let old = SelectObject(dc, dib);
        st.paint(dc, w, h);
        GdiFlush();
        let buf =
            std::slice::from_raw_parts(bits.cast::<u8>(), usize::try_from(w * h * 4).unwrap());
        if let Some(dir) = std::env::var_os("AMERICASM_UI_CAPTURE") {
            let frame = PathBuf::from(dir).join(format!("quick-play-{w}x{h}.bgra"));
            std::fs::write(frame, buf).expect("save offscreen Quick Play fixture");
        }
        let painted = buf.chunks_exact(4).any(|pixel| pixel[..3] != buf[..3]);
        // Exercise the same five visible rows near the end of a large directory.
        let sample = st.filtered_entries.clone();
        let count = if std::env::var_os("AMERICASM_UI_BENCH").is_some() {
            120
        } else {
            1
        };
        for size in [5, 5000] {
            st.filtered_entries = sample.iter().cycle().take(size).cloned().collect();
            st.scroll = size - HUB_VISIBLE_ROWS;
            let mut times = Vec::new();
            for frame in 0..count + 4 {
                let start = std::time::Instant::now();
                st.paint(dc, w, h);
                GdiFlush();
                if frame >= 4 {
                    times.push(start.elapsed().as_nanos());
                }
            }
            times.sort_unstable();
            println!(
                "quick_play size={size} p50_ns={} p95_ns={}",
                times[count / 2],
                times[count * 95 / 100]
            );
            let rows: Vec<_> = st
                .hits
                .iter()
                .filter_map(|hit| match hit.id {
                    HubControlId::RowSelect(idx) => Some(idx),
                    _ => None,
                })
                .collect();
            assert_eq!(rows, (size - HUB_VISIBLE_ROWS..size).collect::<Vec<_>>());
        }
        SelectObject(dc, old);
        DeleteObject(dib);
        DeleteDC(dc);
        assert!(painted, "empty offscreen frame");
    }
}

#[test]
fn status_refresh_does_not_cancel_a_click_on_an_unchanged_row() {
    let mut st = state(96);
    let id = HubControlId::RowSelect(1);
    st.pressed = Some(id);
    let (tx, rx) = std::sync::mpsc::channel();
    st.updates = Some(rx);
    tx.send(Update::Status(vec![Err(st.all_entries[0]
        .endpoint
        .clone())]))
        .unwrap();
    st.apply_updates();
    assert_eq!(st.pressed, Some(id));
    tx.send(Update::Discovered {
        listings: vec![],
        local: vec![],
        directory_failed: true,
        lan_failed: false,
    })
    .unwrap();
    st.apply_updates();
    assert_eq!(st.pressed, None);
    assert_eq!(st.filtered_entries.len(), 1);
    assert_eq!(st.filtered_entries[0].name, "Harbor City");
}
