//! Repeatable CPU-only render workload. Run the release test with --nocapture.
//! AMERICASM_UI_CAPTURE can point at an existing local directory for raw RGBA frames.
use std::hint::black_box;
use std::time::Instant;

use americasm::overlay_ui::{
    BrowserView, CameraProjectionSnapshot, InWorldHudSnapshot, LoadingStage, NametagRender,
    OverlayCanvas, OverlayScreen, StandaloneOverlayUi,
};
use americasm_proto::ServerListing;

fn city() -> StandaloneOverlayUi {
    let mut ui = StandaloneOverlayUi::new("https://example.invalid");
    for (index, (name, tag, players)) in [
        ("Harbor City", "roleplay", 27),
        ("Coastline", "freeroam", 14),
        ("Open Grid", "race", 12),
        ("Night Shift", "drift", 8),
        ("West Bay", "roleplay", 32),
        ("Studio", "sandbox", 2),
    ]
    .into_iter()
    .enumerate()
    {
        let endpoint = format!("192.0.2.{}:30120", index + 1);
        ui.server_pings
            .insert(endpoint.clone(), 24 + 21 * index as u32);
        ui.servers.push(ServerListing {
            name: name.into(),
            endpoint,
            players,
            server_id: format!("city-{index}"),
            tags: vec![tag.into()],
            max_players: 64,
            profile: Default::default(),
            last_seen_unix: 1_700_000_000,
        });
    }
    ui.record_recent_server("192.0.2.1:30120", "Harbor City", Default::default());
    ui
}

fn scene() -> InWorldHudSnapshot {
    let camera = CameraProjectionSnapshot {
        view_proj: [
            [1., 0., 0., 0.],
            [0., 1., 0., 0.],
            [0., 0., 1., 0.],
            [0., 0., 0., 1.],
        ],
        cam_pos: [0.; 3],
        cam_fwd: [0., 0., 1.],
    };
    let nametags = (0..24u16)
        .map(|id| NametagRender {
            player_id: id + 1,
            name: format!("Riverside {id}"),
            world_pos: [
                -0.75 + f32::from(id % 6) * 0.3,
                -0.5 + f32::from(id / 6) * 0.33,
                0.5,
            ],
            downed: id == 3,
            speaking: id % 4 == 0,
        })
        .collect();
    InWorldHudSnapshot {
        server_name: "Harbor City".into(),
        connection_status: "Connected".into(),
        cash: Some(4120),
        bank: Some(23450),
        local_health: Some(76.),
        local_armor: Some(48.),
        voice_enabled: true,
        player_count: 24,
        max_players: 64,
        rtt_ms: 36,
        fps: 60,
        local_nickname: "Kai".into(),
        camera: Some(camera),
        nametags,
        peers: (1..=24).map(|id| (id, format!("Riverside {id}"))).collect(),
        ..Default::default()
    }
}

fn capture(
    name: &str,
    ui: &mut StandaloneOverlayUi,
    canvas: &mut OverlayCanvas,
    hud: &InWorldHudSnapshot,
) {
    ui.render(canvas, hud);
    assert!(canvas.content_bounds().is_some(), "{name}");
    if ui.screen != OverlayScreen::InWorld {
        assert!(
            canvas.pixels.chunks_exact(4).all(|p| p[3] == 255),
            "{name} must be opaque"
        );
    }
    if let Some(dir) = std::env::var_os("AMERICASM_UI_CAPTURE") {
        let filename = format!("{name}-{}x{}.rgba", canvas.phys_width, canvas.phys_height);
        std::fs::write(std::path::Path::new(&dir).join(filename), &canvas.pixels).unwrap();
    }
    canvas.ack_upload();
}

#[test]
fn overlay_screens() {
    for (w, h) in [(960, 540), (1280, 720), (1920, 1080)] {
        let mut canvas = OverlayCanvas::new(w, h);
        let mut ui = city();
        let mut hud = scene();
        capture("home", &mut ui, &mut canvas, &hud);
        ui.browser_view = BrowserView::ServerList;
        capture("list", &mut ui, &mut canvas, &hud);
        ui.screen = OverlayScreen::Loading;
        ui.loading_server_name = "Harbor City".into();
        ui.loading_endpoint = "192.0.2.1:30120".into();
        ui.loading_resource_synced = 8;
        ui.loading_resource_total = 24;
        ui.loading_stage = LoadingStage::SyncingResources;
        capture("loading", &mut ui, &mut canvas, &hud);
        ui.set_loading_failures(vec![("city_map".into(), "Download timed out".into())]);
        capture("retry", &mut ui, &mut canvas, &hud);
        ui.set_loading_failures(vec![]);
        ui.set_loading_theme(Some(americasm::overlay_ui::LoadingScreenTheme {
            title: "Harbor City".into(),
            subtitle: "Community roleplay".into(),
            rules: vec!["Respect other players.".into(), "Stay in character.".into()],
            tips: vec!["Press T to chat.".into()],
            accent_rgba: [149, 198, 240, 255],
            bg_rgba: [16, 20, 32, 255],
            ..Default::default()
        }));
        capture("theme", &mut ui, &mut canvas, &hud);
        assert_eq!(&canvas.pixels[..4], &[16, 20, 32, 255]);
        ui.screen = OverlayScreen::InWorld;
        hud.nametags.truncate(3);
        ui.chat_history.push("Kai: Meet at the airport?".into());
        ui.chat_open = true;
        capture("hud", &mut ui, &mut canvas, &hud);
        ui.chat_open = false;
        ui.scoreboard_open = true;
        capture("score", &mut ui, &mut canvas, &hud);
        ui.scoreboard_open = false;
        ui.open_character_creator("Kai");
        capture("creator", &mut ui, &mut canvas, &hud);
        ui.creator_browse_open = true;
        ui.set_creator_error("Choose a different name.".into());
        capture("models", &mut ui, &mut canvas, &hud);
    }
}

#[test]
fn moving_nametags() {
    let mut ui = city();
    ui.screen = OverlayScreen::InWorld;
    let mut hud = scene();
    let mut canvas = OverlayCanvas::new(1, 1);
    let count = if cfg!(debug_assertions) { 8 } else { 360 };
    for (w, h) in [(1920, 1080), (3840, 2160)] {
        canvas.resize_physical(w, h);
        let mut times = Vec::new();
        for index in 0..count + 8 {
            let camera = hud.camera.as_mut().unwrap();
            camera.view_proj[3][0] = (index % 10) as f32 * 0.002;
            let start = Instant::now();
            ui.render(&mut canvas, black_box(&hud));
            let elapsed = start.elapsed().as_nanos();
            if index >= 8 {
                times.push(elapsed);
            }
            assert!(canvas.content_rects().area() > u64::from(w * h) / 100);
            canvas.ack_upload();
        }
        times.sort_unstable();
        println!(
            "tags height={h} p50_ns={} p95_ns={} hash={}",
            times[count / 2],
            times[count * 95 / 100],
            blake3::hash(&canvas.pixels)
        );
    }
}

#[test]
fn narrow_browser_keeps_search_and_actions_on_screen() {
    use americasm::overlay_ui::HitAction;
    for (w, h) in [(960, 540), (1024, 576), (1280, 720), (1920, 1080)] {
        let mut canvas = OverlayCanvas::new(w, h);
        let mut ui = city();
        ui.direct_connect_open = true;
        for view in [BrowserView::ServerList, BrowserView::Home] {
            ui.browser_view = view;
            ui.render(&mut canvas, &InWorldHudSnapshot::default());
            if view == BrowserView::ServerList {
                assert!(
                    ui.hit_rects
                        .iter()
                        .any(|(_, action)| *action == HitAction::FocusSearch),
                    "no search at {w}x{h}"
                );
            }
            for (r, action) in &ui.hit_rects {
                assert!(
                    r.x >= 0 && r.y >= 0 && r.x + r.w <= w as i32 && r.y + r.h <= h as i32 - 28,
                    "{action:?} outside {w}x{h} content area: {r:?}"
                );
            }
        }
    }
}

#[test]
fn creator_keeps_controls_clear_of_error_and_submit() {
    use americasm::overlay_ui::HitAction;
    for (w, h) in [(1280, 720), (960, 540), (1024, 576), (1920, 1080)] {
        let mut canvas = OverlayCanvas::new(w, h);
        let mut ui = city();
        ui.screen = OverlayScreen::InWorld;
        ui.open_character_creator("Kai");
        ui.set_creator_error("Choose a different name.".into());
        ui.render(&mut canvas, &InWorldHudSnapshot::default());
        let (submit, _) = ui
            .hit_rects
            .iter()
            .find(|(_, action)| *action == HitAction::CreatorSubmit)
            .unwrap();
        assert!(submit.y + submit.h <= h as i32);
        let mut arrows = 0;
        for (r, action) in &ui.hit_rects {
            if matches!(action, HitAction::CreatorAdjust(_, _)) {
                arrows += 1;
                assert!(
                    r.y >= 0 && r.y + r.h <= submit.y - 22,
                    "{action:?} at {r:?} crosses footer at {} on {w}x{h}",
                    submit.y - 22
                );
            }
        }
        assert_eq!(arrows, 30);
    }
}

#[test]
fn narrow_character_list_has_no_partial_hud_behind_it() {
    let mut ui = city();
    ui.screen = OverlayScreen::InWorld;
    ui.open_character_creator("Kai");
    ui.creator_browse_open = true;
    let mut canvas = OverlayCanvas::new(960, 540);
    let mut hud = scene();
    ui.render(&mut canvas, &hud);
    let with_status = blake3::hash(&canvas.pixels);
    hud.local_health = None;
    hud.voice_enabled = false;
    ui.render(&mut canvas, &hud);
    assert_eq!(with_status, blake3::hash(&canvas.pixels));
}
