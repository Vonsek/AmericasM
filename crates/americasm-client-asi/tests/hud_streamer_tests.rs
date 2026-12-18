//! Comprehensive TDD test suite for F04 (Customizable HUD).

use std::fs;
use std::path::Path;

use americasm::hud_layout::{
    AspectClass, CollapsePolicy, HudAnchor, HudContext, HudLayoutCache, HudLayoutManager, HudRect,
    HudWidgetSpec, MAX_WIDGET_OPACITY, MIN_WIDGET_OPACITY, ResizeEdge, SafeAreaConfig,
    ViewportMetrics, WIDGET_CASH_BANK, WIDGET_CHAT, WIDGET_HEALTH_ARMOR, WIDGET_TOASTS,
    WIDGET_VOICE,
};
use americasm::overlay_ui::hud_editor::{EditorEvent, HudEditorOverlay};
use americasm::overlay_ui::{InWorldHudSnapshot, OverlayCanvas};

fn sample_hud() -> InWorldHudSnapshot {
    InWorldHudSnapshot {
        connection_status: "Connected".into(),
        server_name: "Harbor City RP".into(),
        local_player_id: 7,
        identity_id: "ed25519:deadbeef01234567".into(),
        encrypted: true,
        player_count: 18,
        max_players: 64,
        rtt_ms: 28,
        server_tick_hz: 30,
        fps: 90,
        local_nickname: "Morgan_Vance".into(),
        cash: Some(1450),
        bank: Some(18200),
        voice_enabled: true,
        voice_ptt: true,
        local_health: Some(84.0),
        local_armor: Some(50.0),
        peers: vec![(1, "Alex".into()), (2, "Sam".into())],
        ..Default::default()
    }
}

#[test]
fn f04_viewport_metrics_cover_720p_to_4k_ultrawide_and_dpi() {
    let cases = [
        (1280, 720, 1.0, AspectClass::Standard16x9),
        (1920, 1080, 1.0, AspectClass::Standard16x9),
        (2560, 1440, 2560.0 / 1920.0, AspectClass::Standard16x9),
        (3840, 2160, 2.0, AspectClass::Standard16x9),
        (2560, 1080, 1.0, AspectClass::Ultrawide21x9),
        (3440, 1440, 1440.0 / 1080.0, AspectClass::Ultrawide21x9),
        (5120, 1440, 1440.0 / 1080.0, AspectClass::SuperUltrawide32x9),
    ];

    let mgr = HudLayoutManager::new();
    let mut resolved = Vec::new();
    for (pw, ph, expected_dpi, expected_aspect) in cases {
        let vp = ViewportMetrics::from_physical(pw, ph);
        assert!(
            (vp.dpi_scale - expected_dpi).abs() < 0.02,
            "dpi mismatch for {pw}x{ph}: got {}, expected {expected_dpi}",
            vp.dpi_scale
        );
        assert_eq!(vp.aspect_class, expected_aspect, "aspect for {pw}x{ph}");

        // Exact DPI/logical parity with OverlayCanvas::resize_physical.
        let mut canvas = OverlayCanvas::new(1920, 1080);
        canvas.resize_physical(pw, ph);
        assert_eq!(vp.logical_width, canvas.width, "logical_width for {pw}x{ph}");
        assert_eq!(vp.logical_height, canvas.height, "logical_height for {pw}x{ph}");

        let safe = vp.safe_area_rect(SafeAreaConfig::default());
        mgr.resolve_into(vp, HudContext::default(), &mut resolved);
        assert!(!resolved.is_empty());
        for w in &resolved {
            if w.visible && !w.collapsed {
                assert!(
                    w.rect.x >= safe.x
                        && w.rect.y >= safe.y
                        && w.rect.right() <= safe.right()
                        && w.rect.bottom() <= safe.bottom(),
                    "widget {} out of safe area {safe:?} at {pw}x{ph}: {:?}",
                    mgr.spec_by_index(w.spec_idx).id,
                    w.rect
                );
            }
        }
    }

    // Ultrawide center-band safe area constrains 32:9 HUD within central 16:9 zone.
    let vp32 = ViewportMetrics::from_physical(5120, 1440);
    let full_safe = vp32.safe_area_rect(SafeAreaConfig {
        ultrawide_center_band: false,
        ..SafeAreaConfig::default()
    });
    let center_safe = vp32.safe_area_rect(SafeAreaConfig {
        ultrawide_center_band: true,
        ..SafeAreaConfig::default()
    });
    assert!(center_safe.w < full_safe.w);
    assert!(center_safe.x > full_safe.x);

    // Overscan percentage shrinks safe area symmetrically.
    let vp1080 = ViewportMetrics::from_physical(1920, 1080);
    let overscan_safe = vp1080.safe_area_rect(SafeAreaConfig {
        overscan_pct: 5,
        ..SafeAreaConfig::default()
    });
    assert!(overscan_safe.x > 20 && overscan_safe.y > 20);
}

#[test]
fn f04_snap_to_grid_alignment_guides_and_safe_area_clamping() {
    let mut mgr = HudLayoutManager::new();
    let vp = ViewportMetrics::from_physical(1920, 1080);
    let safe = vp.safe_area_rect(SafeAreaConfig::default());
    mgr.set_grid_options(16, true, true);

    // Dragging in open space snaps to 16px grid multiples and clamps inside safe area.
    let mut guides = Vec::new();
    let snapped = mgr.snap_and_clamp_rect(
        WIDGET_VOICE,
        HudRect::new(103, 414, 230, 28),
        vp,
        false,
        &mut guides,
    );
    assert_eq!(snapped.x % 16, 0);
    assert_eq!(snapped.y % 16, 0);

    // Dragging beyond screen edges clamps strictly inside safe area.
    let clamped = mgr.snap_and_clamp_rect(
        WIDGET_VOICE,
        HudRect::new(-500, -200, 230, 28),
        vp,
        false,
        &mut guides,
    );
    assert!(clamped.x >= safe.x && clamped.y >= safe.y);

    // Moving close to viewport center X triggers a vertical center alignment guide.
    let center_x = vp.logical_width as i32 / 2 - 115;
    guides.clear();
    let centered = mgr.snap_and_clamp_rect(
        WIDGET_VOICE,
        HudRect::new(center_x + 3, 300, 230, 28),
        vp,
        false,
        &mut guides,
    );
    assert_eq!(centered.x + centered.w / 2, vp.logical_width as i32 / 2);
    assert!(
        guides.iter().any(|g| g.is_center),
        "expected center alignment guide, got {guides:?}"
    );

    // Sibling alignment guide snaps to Health/Armor left edge.
    let cash_rect = mgr
        .resolve_widget_rect(WIDGET_HEALTH_ARMOR, vp, HudContext::default())
        .unwrap();
    guides.clear();
    let aligned = mgr.snap_and_clamp_rect(
        WIDGET_VOICE,
        HudRect::new(cash_rect.x + 3, 300, 230, 28),
        vp,
        false,
        &mut guides,
    );
    assert_eq!(aligned.x, cash_rect.x);
    assert!(!guides.is_empty());

    // Bypassing snap (Alt held) preserves exact pixel coordinate inside safe area.
    guides.clear();
    let free = mgr.snap_and_clamp_rect(
        WIDGET_VOICE,
        HudRect::new(103, 214, 230, 28),
        vp,
        true,
        &mut guides,
    );
    assert_eq!(free.x, 103);
    assert_eq!(free.y, 214);
    assert!(guides.is_empty());
}

#[test]
fn f04_resize_all_edges_visibility_opacity_and_reset_defaults() {
    let mut mgr = HudLayoutManager::new();
    let vp = ViewportMetrics::from_physical(1920, 1080);
    let default_chat = mgr
        .resolve_widget_rect(WIDGET_CHAT, vp, HudContext::default())
        .expect("chat default rect");

    // Resize respects min/max bounds across edges/corners.
    let mut guides = Vec::new();
    let shrunk = mgr
        .resize_widget(
            WIDGET_CHAT,
            default_chat,
            ResizeEdge::SouthEast,
            -900,
            -900,
            vp,
            true,
            &mut guides,
        )
        .expect("resize chat SE");
    let spec = mgr.spec(WIDGET_CHAT).expect("chat spec").clone();
    assert!(shrunk.w >= spec.min_w && shrunk.h >= spec.min_h);

    let grown = mgr
        .resize_widget(
            WIDGET_CHAT,
            HudRect::new(400, 300, 320, 160),
            ResizeEdge::NorthWest,
            -50,
            -40,
            vp,
            true,
            &mut guides,
        )
        .expect("resize chat NW");
    assert_eq!(grown.w, 370);
    assert_eq!(grown.h, 200);

    // Opacity clamps cleanly into [MIN_WIDGET_OPACITY, MAX_WIDGET_OPACITY].
    assert!(
        (mgr.set_widget_opacity(WIDGET_VOICE, 0.01).unwrap() - MIN_WIDGET_OPACITY).abs() < 1e-5
    );
    assert!(
        (mgr.set_widget_opacity(WIDGET_VOICE, 4.0).unwrap() - MAX_WIDGET_OPACITY).abs() < 1e-5
    );
    assert!((mgr.set_widget_opacity(WIDGET_VOICE, 0.65).unwrap() - 0.65).abs() < 1e-5);

    // Visibility toggle.
    mgr.set_widget_visibility(WIDGET_VOICE, false).unwrap();
    let mut out = Vec::new();
    mgr.resolve_into(vp, HudContext::default(), &mut out);
    let voice = out
        .iter()
        .find(|w| mgr.spec_by_index(w.spec_idx).id == WIDGET_VOICE)
        .unwrap();
    assert!(!voice.visible);

    // Reset single widget restores visibility, opacity, and default rect.
    mgr.reset_widget_to_default(WIDGET_VOICE).unwrap();
    mgr.resolve_into(vp, HudContext::default(), &mut out);
    let voice_after = out
        .iter()
        .find(|w| mgr.spec_by_index(w.spec_idx).id == WIDGET_VOICE)
        .unwrap();
    assert!(voice_after.visible);
    assert!((voice_after.opacity - 1.0).abs() < 1e-5);

    // Reset entire layout restores chat too.
    mgr.reset_active_layout_to_defaults();
    let restored_chat = mgr
        .resolve_widget_rect(WIDGET_CHAT, vp, HudContext::default())
        .unwrap();
    assert_eq!(restored_chat, default_chat);
}

#[test]
fn f04_multiple_profiles_per_server_binding_and_sp_isolated_persistence() {
    let dir = std::env::temp_dir().join(format!(
        "americasm_f04_layouts_test_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    let data_mp = dir.join("data-mp");
    fs::create_dir_all(&data_mp).unwrap();

    let vp = ViewportMetrics::from_physical(1920, 1080);
    let mut mgr = HudLayoutManager::load_or_default(&data_mp);
    mgr.create_profile("RP Minimal", Some("Default")).unwrap();
    mgr.select_profile("RP Minimal").unwrap();
    mgr.set_widget_opacity(WIDGET_HEALTH_ARMOR, 0.55).unwrap();
    mgr.set_widget_rect(WIDGET_TOASTS, HudRect::new(400, 120, 230, 62), vp)
        .unwrap();

    // Bind specific server to "RP Minimal", switch active global back to "Default".
    mgr.bind_server_profile("192.0.2.10:30120", "RP Minimal")
        .unwrap();
    mgr.select_profile("Default").unwrap();
    assert_eq!(mgr.effective_profile_name(), "Default");

    // Renaming a bound profile preserves the server binding automatically.
    mgr.rename_profile("RP Minimal", "Harbor Clean").unwrap();
    mgr.set_active_server(Some("192.0.2.10:30120"));
    assert_eq!(mgr.effective_profile_name(), "Harbor Clean");
    mgr.set_active_server(None);
    assert_eq!(mgr.effective_profile_name(), "Default");

    // Built-in Default cannot be deleted.
    assert!(mgr.delete_profile("Default").is_err());

    mgr.save().expect("save hud_layouts.json");

    // Reload from disk and verify profiles + server binding + widget opacity survived.
    let mut reloaded = HudLayoutManager::load_or_default(&data_mp);
    assert!(reloaded.list_profiles().iter().any(|p| p == "Harbor Clean"));
    reloaded.set_active_server(Some("192.0.2.10:30120"));
    assert_eq!(reloaded.effective_profile_name(), "Harbor Clean");
    let mut out = Vec::new();
    reloaded.resolve_into(vp, HudContext::default(), &mut out);
    let hp = out
        .iter()
        .find(|w| reloaded.spec_by_index(w.spec_idx).id == WIDGET_HEALTH_ARMOR)
        .unwrap();
    assert!((hp.opacity - 0.55).abs() < 0.02);

    // SP isolation guard: refuse saving into Singleplayer `data\`.
    let sp_dir = dir.join("data");
    let mut sp_mgr = HudLayoutManager::new();
    sp_mgr.configure_storage_dir(&sp_dir);
    assert!(
        sp_mgr.save().is_err(),
        "HUD layouts must refuse writing into SP data\\"
    );
    assert!(!sp_dir.exists());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn f04_resource_widget_api_collapse_policy_and_collision_avoidance() {
    let mut mgr = HudLayoutManager::new();
    let vp = ViewportMetrics::from_physical(1920, 1080);

    // Register a custom resource widget that overlaps chat by default.
    let chat_rect = mgr
        .resolve_widget_rect(WIDGET_CHAT, vp, HudContext::default())
        .unwrap();
    let dispatch_spec = HudWidgetSpec {
        id: "police-mdt:dispatch".into(),
        resource: "police-mdt".into(),
        label: "Dispatch Alert".into(),
        anchor: HudAnchor::TopLeft,
        default_offset_x: chat_rect.x,
        default_offset_y: chat_rect.y,
        default_w: 280,
        default_h: 72,
        min_w: 180,
        min_h: 48,
        max_w: 500,
        max_h: 240,
        resizable: true,
        allow_hide: true,
        collapse_policy: CollapsePolicy::CollapseOnPause,
        priority: 40,
        avoid_collisions: true,
    };
    mgr.register_widget(dispatch_spec.clone())
        .expect("register resource widget");

    // Register a non-hideable critical widget to verify allow_hide enforcement.
    mgr.register_widget(HudWidgetSpec {
        id: "core-rp:wanted".into(),
        resource: "core-rp".into(),
        label: "Wanted Status".into(),
        anchor: HudAnchor::TopRight,
        default_offset_x: 0,
        default_offset_y: 200,
        default_w: 180,
        default_h: 32,
        min_w: 120,
        min_h: 24,
        max_w: 300,
        max_h: 64,
        resizable: false,
        allow_hide: false,
        collapse_policy: CollapsePolicy::AutoHideWhenIdle,
        priority: 65,
        avoid_collisions: true,
    })
    .expect("register non-hideable widget");
    assert!(mgr.set_widget_visibility("core-rp:wanted", false).is_err());

    // When chat is open, collision avoidance pushes lower-priority dispatch widget clear of chat.
    let mut resolved = Vec::new();
    let ctx_chat = HudContext {
        chat_open: true,
        ..HudContext::default()
    };
    mgr.resolve_into(vp, ctx_chat, &mut resolved);
    let r_chat = *resolved
        .iter()
        .find(|w| mgr.spec_by_index(w.spec_idx).id == WIDGET_CHAT)
        .unwrap();
    let r_disp = *resolved
        .iter()
        .find(|w| mgr.spec_by_index(w.spec_idx).id == "police-mdt:dispatch")
        .unwrap();
    let r_toasts = *resolved
        .iter()
        .find(|w| mgr.spec_by_index(w.spec_idx).id == WIDGET_TOASTS)
        .unwrap();
    assert!(
        !r_chat.rect.intersects(r_disp.rect),
        "dispatch {:?} must not overlap open chat {:?}",
        r_disp.rect,
        r_chat.rect
    );
    assert!(r_disp.collided);
    assert!(!r_toasts.rect.intersects(r_chat.rect));

    // Collapse policy hides dispatch when paused, and hides wanted when idle.
    let ctx_pause = HudContext {
        game_paused: true,
        idle: true,
        ..HudContext::default()
    };
    mgr.resolve_into(vp, ctx_pause, &mut resolved);
    let r_paused = resolved
        .iter()
        .find(|w| mgr.spec_by_index(w.spec_idx).id == "police-mdt:dispatch")
        .unwrap();
    assert!(r_paused.collapsed);
    let r_idle = resolved
        .iter()
        .find(|w| mgr.spec_by_index(w.spec_idx).id == "core-rp:wanted")
        .unwrap();
    assert!(r_idle.collapsed);

    // Unregister on resource stop removes widget cleanly, preserving saved placement for restart.
    mgr.set_widget_opacity("police-mdt:dispatch", 0.72).unwrap();
    assert_eq!(mgr.unregister_resource_widgets("police-mdt"), 1);
    assert!(mgr.spec("police-mdt:dispatch").is_none());

    // Hot-reload re-registers widget and restores player's 0.72 opacity automatically!
    mgr.register_widget(dispatch_spec).unwrap();
    let pl = mgr.placement_for(mgr.spec("police-mdt:dispatch").unwrap());
    assert!((pl.opacity - 0.72).abs() < 1e-4);
}

#[test]
fn f04_dirty_flag_cache_editor_interactions_and_zero_redundant_redraws() {
    let mut mgr = HudLayoutManager::new();
    let vp = ViewportMetrics::from_physical(1920, 1080);
    let ctx = HudContext {
        editor_open: true,
        preview_mode: true,
        ..HudContext::default()
    };

    // Layout cache recomputes only when revision/viewport/context changes and keeps capacity steady.
    let mut cache = HudLayoutCache::default();
    assert!(cache.update_if_dirty(&mgr, vp, ctx));
    assert!(!cache.update_if_dirty(&mgr, vp, ctx));
    assert_eq!(cache.recompute_count(), 1);
    assert_eq!(cache.cache_hit_count(), 1);

    // Mutating opacity bumps revision -> triggers exactly one recompute.
    mgr.set_widget_opacity(WIDGET_VOICE, 0.8).unwrap();
    assert!(cache.update_if_dirty(&mgr, vp, ctx));
    assert_eq!(cache.recompute_count(), 2);

    // Editor overlay drag/drop + live preview + keyboard nudge + Escape cancel + dirty-flag avoidance.
    let mut canvas = OverlayCanvas::new(1920, 1080);
    let hud = sample_hud();
    let mut editor = HudEditorOverlay::new();
    editor.open();
    editor.set_preview_mode(true);

    assert!(editor.render_if_dirty(&mut canvas, &mgr, &hud, ctx, false));
    assert!(canvas.pending_upload().is_some());
    canvas.ack_upload();

    // Steady frame: ZERO redraw, ZERO pending GPU upload!
    assert!(!editor.render_if_dirty(&mut canvas, &mgr, &hud, ctx, false));
    assert!(canvas.pending_upload().is_none());
    assert_eq!(editor.skipped_render_count(), 1);

    // Interactive drag moves widget live without reconnecting.
    let voice_before = mgr.resolve_widget_rect(WIDGET_VOICE, vp, ctx).unwrap();
    let ev = editor.on_mouse_down(
        voice_before.center_x(),
        voice_before.center_y(),
        &mut mgr,
        vp,
    );
    assert!(matches!(ev, EditorEvent::Selected(_)));
    assert!(editor.on_mouse_move(
        voice_before.center_x() - 64,
        voice_before.center_y() - 48,
        false,
        &mut mgr,
        vp
    ));
    assert!(editor.on_mouse_up(&mut mgr));
    let voice_after = mgr.resolve_widget_rect(WIDGET_VOICE, vp, ctx).unwrap();
    assert_ne!(voice_after, voice_before);

    // Shift+Left nudges selected widget by exactly 1px.
    assert_eq!(
        editor.on_key_down(0x25, true, &mut mgr, vp),
        EditorEvent::LayoutChanged
    );
    let voice_nudged = mgr.resolve_widget_rect(WIDGET_VOICE, vp, ctx).unwrap();
    assert_eq!(voice_nudged.x, voice_after.x - 1);

    // Escape while dragging cancels and restores pre-drag rect.
    let pre_cancel = mgr.resolve_widget_rect(WIDGET_VOICE, vp, ctx).unwrap();
    let _ = editor.on_mouse_down(pre_cancel.center_x(), pre_cancel.center_y(), &mut mgr, vp);
    let _ = editor.on_mouse_move(pre_cancel.center_x() - 100, pre_cancel.center_y(), true, &mut mgr, vp);
    assert_eq!(
        editor.on_key_down(0x1B, false, &mut mgr, vp),
        EditorEvent::LayoutChanged
    );
    assert!(editor.is_open());
    assert_eq!(
        mgr.resolve_widget_rect(WIDGET_VOICE, vp, ctx).unwrap(),
        pre_cancel
    );

    // Post-edit frame re-renders once, then goes idle again.
    assert!(editor.render_if_dirty(&mut canvas, &mgr, &hud, ctx, false));
    canvas.ack_upload();
    assert!(!editor.render_if_dirty(&mut canvas, &mgr, &hud, ctx, false));

    // Close editor and verify live gameplay widgets render with custom opacity alpha < 255.
    editor.close();
    mgr.set_widget_opacity(WIDGET_VOICE, 0.5).unwrap();
    canvas.clear([0, 0, 0, 0]);
    editor.render_live_hud_widgets(&mut canvas, &mgr, &hud, HudContext::default());
    let has_translucent = canvas
        .pixels
        .chunks_exact(4)
        .any(|px| px[3] > 0 && px[3] < 200);
    assert!(has_translucent, "expected translucent pixels for 50% opacity widget");
}

#[test]
fn f04_nui_json_bridge_round_trip_actions() {
    let mut mgr = HudLayoutManager::new();
    let vp = ViewportMetrics::from_physical(1920, 1080);
    mgr.set_active_server(Some("203.0.113.5:30120"));

    mgr.apply_nui_action_json(
        "hud:createProfile",
        r#"{"name":"Streamer Clean","cloneFrom":"Default"}"#,
        vp,
    )
    .unwrap();
    mgr.apply_nui_action_json("hud:selectProfile", r#"{"name":"Streamer Clean"}"#, vp)
        .unwrap();
    mgr.apply_nui_action_json(
        "hud:bindServer",
        r#"{"enabled":true,"profile":"Streamer Clean"}"#,
        vp,
    )
    .unwrap();
    mgr.apply_nui_action_json(
        "hud:updateWidget",
        r#"{"id":"core:voice","x":120,"y":900,"w":240,"h":32,"visible":true,"opacity":0.75,"locked":false,"bypassSnap":true}"#,
        vp,
    )
    .unwrap();
    mgr.apply_nui_action_json(
        "hud:setSafeArea",
        r#"{"overscanPct":3,"ultrawideCenterBand":true}"#,
        vp,
    )
    .unwrap();

    let state_json = mgr.export_nui_state_json(vp, HudContext::default());
    assert!(state_json.contains("\"effectiveProfile\":\"Streamer Clean\""));
    assert!(state_json.contains("\"serverBound\":true"));
    assert!(state_json.contains("\"overscanPct\":3"));
    assert!(state_json.contains("\"ultrawideCenterBand\":true"));
    assert!(state_json.contains("\"id\":\"core:voice\""));
}

#[test]
fn f04_nui_hud_editor_assets_pass_strict_csp_and_zero_gradient_audit() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let ui_dir = manifest_dir
        .join("..")
        .join("..")
        .join("resources")
        .join("americasm-core-ui")
        .join("ui");

    for file in ["hud_editor.html", "hud_editor.css", "hud_editor.js"] {
        let path = ui_dir.join(file);
        let content = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("expected {} to exist: {e}", path.display()));
        americasm_nui::audit_nui_asset_csp_for(Some("americasm-core-ui"), file, &content)
            .unwrap_or_else(|e| panic!("CSP/Design audit failed for {file}: {e}"));
        assert!(
            !americasm_nui::contains_css_gradient(&content),
            "{file} must contain ZERO CSS gradients"
        );
        assert!(
            !content.to_ascii_lowercase().contains("innerhtml"),
            "{file} must never use innerHTML"
        );
    }

    let lua_path = manifest_dir
        .join("..")
        .join("..")
        .join("resources")
        .join("americasm-core-ui")
        .join("client")
        .join("hud_editor.lua");
    let lua_src = fs::read_to_string(&lua_path).expect("hud_editor.lua exists");
    assert!(lua_src.contains("RegisterHudWidget"));
    assert!(
        !lua_src.contains("RegisterKeyMapping("),
        "hud_editor.lua must not duplicate core F12 RegisterKeyMapping"
    );
    assert!(
        !lua_src.contains("SetNuiFocus(true"),
        "hud_editor.lua must never trap NUI focus on index.html"
    );
    assert!(lua_src.contains("RegisterNUICallback"));
}

#[test]
fn f04_collapse_on_low_space_and_oversized_file_guard() {
    let mut mgr = HudLayoutManager::new();
    // Tiny safe area where a large high-priority widget leaves zero room for a low-space widget.
    let vp = ViewportMetrics::from_physical(640, 360);
    mgr.set_safe_area(SafeAreaConfig {
        margin_x: 20,
        margin_y: 20,
        overscan_pct: 0,
        ultrawide_center_band: false,
    });
    mgr.register_widget(HudWidgetSpec {
        id: "test:giant_blocker".into(),
        resource: "test".into(),
        label: "Blocker".into(),
        anchor: HudAnchor::TopLeft,
        default_offset_x: 0,
        default_offset_y: 0,
        default_w: 580,
        default_h: 300,
        min_w: 580,
        min_h: 300,
        max_w: 600,
        max_h: 320,
        resizable: false,
        allow_hide: true,
        collapse_policy: CollapsePolicy::Never,
        priority: 250,
        avoid_collisions: true,
    })
    .unwrap();
    mgr.register_widget(HudWidgetSpec {
        id: "test:low_space".into(),
        resource: "test".into(),
        label: "Low Space Widget".into(),
        anchor: HudAnchor::TopLeft,
        default_offset_x: 10,
        default_offset_y: 10,
        default_w: 240,
        default_h: 120,
        min_w: 120,
        min_h: 60,
        max_w: 300,
        max_h: 200,
        resizable: false,
        allow_hide: true,
        collapse_policy: CollapsePolicy::CollapseOnLowSpace,
        priority: 10,
        avoid_collisions: true,
    })
    .unwrap();

    let mut out = Vec::new();
    mgr.resolve_into(vp, HudContext::default(), &mut out);
    let low = out
        .iter()
        .find(|w| mgr.spec_by_index(w.spec_idx).id == "test:low_space")
        .unwrap();
    assert!(low.collapsed, "CollapseOnLowSpace widget must collapse when no safe room remains");

    // Oversized JSON payload (> 512 KiB) is rejected cleanly without panic.
    let huge = format!("{{\"active_profile\":\"{}\"}}", "A".repeat(600 * 1024));
    assert!(mgr.from_json_merge(&huge).is_err());
}

#[test]
fn f04_bound_server_profile_switch_and_mouse_corner_resize() {
    let mut mgr = HudLayoutManager::new();
    let vp = ViewportMetrics::from_physical(1920, 1080);
    mgr.set_active_server(Some("198.51.100.42:30120"));
    mgr.bind_server_profile("198.51.100.42:30120", "Default")
        .unwrap();
    assert_eq!(mgr.effective_profile_name(), "Default");

    // Switching profile via NUI action while bound updates the active server's effective layout.
    mgr.apply_nui_action_json("hud:selectProfile", r#"{"name":"Compact"}"#, vp)
        .unwrap();
    assert_eq!(mgr.effective_profile_name(), "Compact");

    // Interactive mouse drag on SE corner resize handle resizes chat widget directly.
    let ctx = HudContext {
        editor_open: true,
        preview_mode: true,
        ..HudContext::default()
    };
    let mut editor = HudEditorOverlay::new();
    editor.open();
    let chat_before = mgr.resolve_widget_rect(WIDGET_CHAT, vp, ctx).unwrap();

    // First click selects chat; then click SE corner and drag +48,+32.
    assert_eq!(
        editor.on_mouse_down(chat_before.center_x(), chat_before.center_y(), &mut mgr, vp),
        EditorEvent::Selected(WIDGET_CHAT.to_owned())
    );
    editor.on_mouse_up(&mut mgr);

    assert_eq!(
        editor.on_mouse_down(chat_before.right(), chat_before.bottom(), &mut mgr, vp),
        EditorEvent::Selected(WIDGET_CHAT.to_owned())
    );
    assert!(editor.on_mouse_move(
        chat_before.right() + 48,
        chat_before.bottom() + 32,
        true,
        &mut mgr,
        vp
    ));
    assert!(editor.on_mouse_up(&mut mgr));

    let chat_after = mgr.resolve_widget_rect(WIDGET_CHAT, vp, ctx).unwrap();
    assert_eq!(chat_after.w, chat_before.w + 48);
    assert_eq!(chat_after.h, chat_before.h + 32);
}

#[test]
fn f04_live_gameplay_renders_zero_fake_chrome_and_gates_on_real_state() {
    let mgr = HudLayoutManager::new();
    let mut canvas = OverlayCanvas::new(1920, 1080);
    let mut editor = HudEditorOverlay::new();
    assert!(!editor.is_open());

    // When economy, voice, health, and scoreboard are all inactive, live mode draws ZERO pixels.
    let empty_hud = InWorldHudSnapshot {
        cash: None,
        bank: None,
        voice_enabled: false,
        local_health: None,
        local_armor: None,
        ..Default::default()
    };
    let live_ctx = HudContext {
        editor_open: false,
        scoreboard_open: false,
        ..HudContext::default()
    };
    canvas.clear([0, 0, 0, 0]);
    editor.render_live_hud_widgets(&mut canvas, &mgr, &empty_hud, live_ctx);
    assert!(
        canvas.content_bounds().is_none(),
        "live mode must render ZERO pixels (zero fake chrome) when economy/voice/health/scoreboard are off"
    );

    // Enabling voice draws ONLY the voice widget region (not center scoreboard).
    let voice_hud = InWorldHudSnapshot {
        voice_enabled: true,
        ..empty_hud.clone()
    };
    canvas.clear([0, 0, 0, 0]);
    editor.render_live_hud_widgets(&mut canvas, &mgr, &voice_hud, live_ctx);
    let bounds = canvas
        .content_bounds()
        .expect("voice widget should draw when voice_enabled=true");
    // Voice is bottom-right; center scoreboard must remain completely transparent.
    let center_off = ((540 * 1920) + 960) * 4;
    assert_eq!(
        canvas.pixels[center_off + 3],
        0,
        "center scoreboard must stay transparent when scoreboard_open=false"
    );
    assert!(bounds.x0 > 1500 && bounds.y0 > 900);

    // Opening scoreboard renders scoreboard at center.
    let sb_ctx = HudContext {
        scoreboard_open: true,
        ..live_ctx
    };
    canvas.clear([0, 0, 0, 0]);
    editor.render_live_hud_widgets(&mut canvas, &mgr, &empty_hud, sb_ctx);
    assert!(
        canvas.pixels[center_off + 3] > 0,
        "scoreboard must draw at center when scoreboard_open=true"
    );
}

#[test]
fn live_hud_never_draws_cash_bank_even_if_saved_layout_lists_it() {
    let mut mgr = HudLayoutManager::new();
    mgr.from_json_merge(
        r#"{"version":1,"active_profile":"Default","server_bindings":{},"profiles":[{"name":"Default","placements":[{"id":"core:cash_bank","anchor":"TopRight","offset_x":0,"offset_y":0,"width":230,"height":62,"visible":true,"opacity":1.0,"locked":false}]}]}"#,
    )
    .unwrap();
    assert!(
        mgr.specs().iter().all(|s| s.id != WIDGET_CASH_BANK),
        "cash/bank must not be an editable HUD widget"
    );
    let hud = InWorldHudSnapshot {
        cash: Some(1250),
        bank: Some(14800),
        voice_enabled: false,
        local_health: None,
        local_armor: None,
        ..Default::default()
    };
    let mut canvas = OverlayCanvas::new(1920, 1080);
    let mut editor = HudEditorOverlay::new();
    canvas.clear([0, 0, 0, 0]);
    editor.render_live_hud_widgets(&mut canvas, &mgr, &hud, HudContext::default());
    assert!(
        canvas.content_bounds().is_none(),
        "live HUD must not draw cash/bank (pause menu only)"
    );
}

#[test]
fn f04_status_notice_renders_and_updates_dirty_fingerprint() {
    let mut mgr = HudLayoutManager::new();
    let vp = ViewportMetrics::from_physical(1920, 1080);
    let hud = sample_hud();
    let ctx = HudContext {
        editor_open: true,
        preview_mode: true,
        ..HudContext::default()
    };
    let mut canvas = OverlayCanvas::new(1920, 1080);
    let mut editor = HudEditorOverlay::new();
    editor.open();

    // First render populates toolbar hit rects.
    assert!(editor.render_if_dirty(&mut canvas, &mgr, &hud, ctx, false));
    canvas.ack_upload();
    assert!(!editor.render_if_dirty(&mut canvas, &mgr, &hud, ctx, false));

    // Clicking "Per-Server: OFF" while disconnected sets status_notice and forces dirty redraw.
    // Button 0 is Profile at x=186; button 1 is Per-Server right after it (~x=330, y=20).
    let _ = editor.on_mouse_down(330, 20, &mut mgr, vp);
    assert_eq!(
        editor.status_notice(),
        Some("Connect to a server to bind layout")
    );
    assert!(
        editor.render_if_dirty(&mut canvas, &mgr, &hud, ctx, false),
        "status_notice update must invalidate dirty fingerprint"
    );
    // Notice pill is rendered on the right side of the subbar (y in 44..82).
    let pill_y = 58usize;
    let pill_x = 1860usize;
    let off = (pill_y * 1920 + pill_x) * 4;
    assert_eq!(
        canvas.pixels[off + 3],
        255,
        "status_notice pill must be rendered visibly in the editor bar"
    );
}

#[test]
fn f04_bind_server_empty_string_falls_back_to_active_server_and_js_single_pointer_listener() {
    let mut mgr = HudLayoutManager::new();
    let vp = ViewportMetrics::from_physical(1920, 1080);
    mgr.set_active_server(Some("198.51.100.77:30120"));

    // Empty `"server": ""` from JS must fall back cleanly to `active_server`.
    mgr.apply_nui_action_json(
        "hud:bindServer",
        r#"{"enabled":true,"server":"","profile":"Compact"}"#,
        vp,
    )
    .expect("empty server string should fall back to active_server");
    assert_eq!(mgr.effective_profile_name(), "Compact");

    // Verify hud_editor.js attaches pointerdown only once (on #hud-stage, never #hud-widgets-layer).
    let js_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("resources")
        .join("americasm-core-ui")
        .join("ui")
        .join("hud_editor.js");
    let js_src = fs::read_to_string(&js_path).expect("hud_editor.js exists");
    assert!(
        !js_src.contains(r#"byId("hud-widgets-layer").addEventListener("pointerdown""#),
        "hud_editor.js must not attach duplicate pointerdown handler on #hud-widgets-layer"
    );
    assert!(js_src.contains(r#"byId("hud-stage").addEventListener("pointerdown""#));
}

#[test]
fn f04_hud_editor_lua_runs_cleanly_in_real_lua_54_sandbox_vm() {
    use std::collections::BTreeMap;
    use americasm_resources::ResourceBundle;
    use americasm_script_lua::LuaScriptRuntime;
    use americasm_script_lua::sandbox::LuaSandboxConfig;
    use americasm_scripting::{InMemoryHostApi, ScriptRuntime, ScriptSide, ScriptValue};

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let lua_src = fs::read_to_string(
        manifest_dir
            .join("..")
            .join("..")
            .join("resources")
            .join("americasm-core-ui")
            .join("client")
            .join("hud_editor.lua"),
    )
    .expect("read hud_editor.lua");

    let tmp_dir = std::env::temp_dir().join(format!(
        "americasm_f04_lua_vm_test_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(tmp_dir.join("client")).unwrap();
    fs::write(
        tmp_dir.join("resource.toml"),
        r#"[resource]
api_version = 2
name = "test-hud-editor"
version = "2.0.0"
author = "AmericasM"
description = "HUD editor Lua VM test"
dependencies = []

[capabilities]
nui = true

[scripts]
client = ["client/hud_editor.lua"]
"#,
    )
    .unwrap();
    fs::write(tmp_dir.join("client").join("hud_editor.lua"), &lua_src).unwrap();

    let bundle = ResourceBundle::load_from_dir(&tmp_dir).expect("load test bundle");
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Client, LuaSandboxConfig::default());
    rt.load_resource(&bundle, &host)
        .expect("hud_editor.lua must load cleanly in sandboxed Lua 5.4 VM");

    let mut spec = BTreeMap::new();
    spec.insert("id".to_owned(), ScriptValue::Str("police-mdt:dispatch".into()));
    spec.insert("label".to_owned(), ScriptValue::Str("Dispatch Alert".into()));
    spec.insert("anchor".to_owned(), ScriptValue::Str("top-right".into()));
    spec.insert("width".to_owned(), ScriptValue::Int(280));
    spec.insert("height".to_owned(), ScriptValue::Int(72));
    spec.insert(
        "collapsePolicy".to_owned(),
        ScriptValue::Str("collapse-on-pause".into()),
    );

    let reg_res = rt
        .call_export(
            "test-hud-editor",
            "RegisterHudWidget",
            vec![ScriptValue::Map(spec)],
            &host,
        )
        .expect("call RegisterHudWidget export");
    assert_eq!(reg_res, ScriptValue::Bool(true));

    let list_res = rt
        .call_export("test-hud-editor", "GetRegisteredHudWidgets", Vec::new(), &host)
        .expect("call GetRegisteredHudWidgets export");
    match list_res {
        ScriptValue::Map(map) => {
            assert!(
                map.contains_key("police-mdt:dispatch"),
                "registered widget missing from GetRegisteredHudWidgets: {map:?}"
            );
        }
        other => panic!("expected Map from GetRegisteredHudWidgets, got {other:?}"),
    }

    let unreg1 = rt
        .call_export(
            "test-hud-editor",
            "UnregisterHudWidget",
            vec![ScriptValue::Str("police-mdt:dispatch".into())],
            &host,
        )
        .expect("call UnregisterHudWidget export");
    assert_eq!(unreg1, ScriptValue::Bool(true));

    let unreg2 = rt
        .call_export(
            "test-hud-editor",
            "UnregisterHudWidget",
            vec![ScriptValue::Str("police-mdt:dispatch".into())],
            &host,
        )
        .expect("second UnregisterHudWidget returns false");
    assert_eq!(unreg2, ScriptValue::Bool(false));

    let _ = fs::remove_dir_all(&tmp_dir);
}

#[test]
fn f04_live_overlay_wires_f12_without_f7_collision_and_enforces_pause_creator_suppression() {
    use americasm::overlay_input::{
        InputTracker, NuiInputGate, VK_F12, WM_KEYDOWN, process_window_message_with_nui,
    };
    use americasm::overlay_ui::{InWorldHudSnapshot, OverlayCanvas, StandaloneOverlayUi};
    use std::time::Instant;

    let mut ui = StandaloneOverlayUi::new("");
    ui.enter_world();
    let mut tracker = InputTracker::default();
    let gate = NuiInputGate::default();
    let now = Instant::now();

    // F7 (0x76) belongs to the host first-person view / resources -> must NOT open HUD editor.
    let res_f7 = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        gate,
        WM_KEYDOWN,
        0x76,
        0,
        None,
        (1280, 720),
        now,
        || None,
    );
    assert!(!res_f7.consumed, "F7 must not collide with HUD editor");
    assert!(!ui.hud_editor.is_open());

    // Pause menu suppresses opening HUD editor via F12.
    let paused_gate = NuiInputGate {
        game_paused: true,
        ..NuiInputGate::default()
    };
    let res_paused = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        paused_gate,
        WM_KEYDOWN,
        VK_F12 as usize,
        0,
        None,
        (1280, 720),
        now,
        || None,
    );
    assert!(!res_paused.consumed);
    assert!(!ui.hud_editor.is_open());

    // F12 in-world opens HUD editor and renders into the live StandaloneOverlayUi canvas.
    let res_open = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        gate,
        WM_KEYDOWN,
        VK_F12 as usize,
        0,
        None,
        (1280, 720),
        now,
        || None,
    );
    assert!(res_open.consumed);
    assert!(ui.hud_editor.is_open());
    assert!(ui.captures_input());

    let mut canvas = OverlayCanvas::new(1280, 720);
    let hud = InWorldHudSnapshot::default();
    assert!(ui.render_if_dirty(&mut canvas, &hud, false));
    assert!(canvas.pixels.chunks_exact(4).any(|px| px[3] > 0));

    // Opening Character Creator immediately closes and suppresses the HUD editor.
    ui.open_character_creator("Alex Carter");
    assert!(!ui.hud_editor.is_open());
    let res_creator = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        gate,
        WM_KEYDOWN,
        VK_F12 as usize,
        0,
        None,
        (1280, 720),
        now,
        || None,
    );
    assert!(res_creator.consumed);
    assert!(
        !ui.hud_editor.is_open(),
        "HUD editor must remain suppressed while Creator is open"
    );
}

#[test]
fn f04_save_error_keeps_editor_open_and_surfaces_visible_error_notice() {
    use americasm::overlay_ui::hud_editor::EditorEvent;

    let mut mgr = HudLayoutManager::new();
    // Point persistence at a path whose parent is an existing regular file so saving fails reliably.
    let tmp = std::env::temp_dir().join(format!(
        "americasm_f04_save_err_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp);
    let mp_dir = tmp.join("data-mp");
    fs::create_dir_all(&mp_dir).unwrap();
    let blocker_file = mp_dir.join("not_a_dir");
    fs::write(&blocker_file, b"file").unwrap();
    mgr.configure_storage_dir(&blocker_file);

    let mut editor = HudEditorOverlay::new();
    editor.open();
    let mut canvas = OverlayCanvas::new(1280, 720);
    let hud = InWorldHudSnapshot::default();
    let vp = ViewportMetrics::from_physical(1280, 720);
    assert!(editor.render_if_dirty(&mut canvas, &mgr, &hud, HudContext::default(), true));

    // Click right-aligned "Save & Close" button (`w - 64 - 12 - 100 - 8 = 1096..1196`, `y = 8..36`).
    let ev = editor.on_mouse_down(1140, 20, &mut mgr, vp);
    assert!(
        matches!(ev, EditorEvent::SaveFailed(_)),
        "failing save must return EditorEvent::SaveFailed, got {ev:?}"
    );
    assert!(
        editor.is_open(),
        "HUD editor must remain open when Save & Close fails"
    );
    assert!(
        editor
            .status_notice()
            .is_some_and(|n| n.starts_with("Save failed:")),
        "expected visible Save failed notice, got {:?}",
        editor.status_notice()
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn f04_720p_two_manifest_widgets_request_chat_corner_without_covering_chat_and_release_space() {
    let manifest_toml = r#"
[resource]
api_version = 2
name = "corner-pack"
version = "1.0.0"

[hud]
widgets = [
  { id = "alpha", label = "Alpha Box", anchor = "top-left", min_width = 200, min_height = 60, priority = 250 },
  { id = "beta", label = "Beta Box", anchor = "top-left", min_width = 200, min_height = 60, priority = 180 },
]
"#;
    let parsed = americasm_resources::parse_resource_toml(manifest_toml)
        .expect("parse [hud].widgets manifest");

    let mut mgr = HudLayoutManager::new();
    let registered = mgr
        .register_manifest_widgets(&parsed.resource.name, &parsed.hud.widgets)
        .expect("register manifest widgets");
    assert_eq!(registered, 2);

    // Split alpha into its own resource so removing it tests releasing space for beta.
    mgr.unregister_resource_widgets("corner-pack");
    mgr.register_manifest_widgets("res-alpha", &parsed.hud.widgets[0..1])
        .unwrap();
    mgr.register_manifest_widgets("res-beta", &parsed.hud.widgets[1..2])
        .unwrap();

    let vp720 = ViewportMetrics::from_physical(1280, 720);
    let safe = vp720.safe_area_rect(SafeAreaConfig::default());
    let ctx = HudContext {
        chat_open: true,
        ..HudContext::default()
    };

    let chat_rect = mgr
        .resolve_widget_rect(WIDGET_CHAT, vp720, ctx)
        .expect("chat rect");
    let alpha_rect = mgr
        .resolve_widget_rect("res-alpha:alpha", vp720, ctx)
        .expect("alpha rect");
    let beta_rect_with_alpha = mgr
        .resolve_widget_rect("res-beta:beta", vp720, ctx)
        .expect("beta rect");

    // Neither widget may cover chat or clip outside 720p safe area, and neither may overlap each other!
    assert!(!alpha_rect.intersects(chat_rect), "alpha must not cover chat");
    assert!(!beta_rect_with_alpha.intersects(chat_rect), "beta must not cover chat");
    assert!(
        !alpha_rect.intersects(beta_rect_with_alpha),
        "alpha and beta must not overlap each other"
    );
    for rect in [chat_rect, alpha_rect, beta_rect_with_alpha] {
        assert!(rect.x >= safe.x && rect.y >= safe.y);
        assert!(rect.right() <= safe.right() && rect.bottom() <= safe.bottom());
    }

    // Removing res-alpha releases its space so res-beta moves cleanly into alpha's former slot!
    assert_eq!(mgr.unregister_resource_widgets("res-alpha"), 1);
    let beta_rect_after = mgr
        .resolve_widget_rect("res-beta:beta", vp720, ctx)
        .expect("beta rect after removal");
    assert!(!beta_rect_after.intersects(chat_rect));
    assert_eq!(
        beta_rect_after, alpha_rect,
        "removing alpha must release its exact slot to beta"
    );
}

#[test]
fn f04_real_core_ui_manifest_declares_hud_editor_script_and_nui_assets() {
    let manifest_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../resources/americasm-core-ui/resource.toml");
    let manifest = americasm_resources::ResourceManifest::load(&manifest_path)
        .expect("real americasm-core-ui resource.toml must parse and validate");
    assert!(
        manifest
            .scripts
            .client
            .iter()
            .any(|s| s == "client/hud_editor.lua")
    );
    for asset in ["ui/hud_editor.html", "ui/hud_editor.css", "ui/hud_editor.js"] {
        assert!(
            manifest.nui.files.iter().any(|f| f == asset),
            "missing {asset} in americasm-core-ui resource.toml"
        );
    }
}

#[test]
fn qa_p0_2_core_ui_zero_keybind_collisions_and_hudedit_opens_native_editor_without_focus_trap() {
    use americasm::client_resources::ClientResourceManager;
    use americasm::keybinds::KeybindRegistry;
    use americasm::overlay_d3d12;
    use americasm::script_keybinds::ScriptKeyDispatcher;
    use americasm_proto::PlayerId;
    use americasm_resources::ResourceBundle;

    let res_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../resources/americasm-core-ui");
    let bundle = ResourceBundle::load_from_dir(&res_dir)
        .expect("load real americasm-core-ui bundle from disk");

    let mut mgr = ClientResourceManager::new();
    mgr.load_verified_bundle(bundle)
        .expect("real americasm-core-ui must load cleanly");

    // 1. Zero keybind collisions between core `KeybindRegistry` and `americasm-core-ui`!
    let mut kb = KeybindRegistry::new();
    let mut dispatcher = ScriptKeyDispatcher::new();
    dispatcher.sync(&mgr.script_key_mappings(), &mut kb);
    for core_key in ["F1", "F3", "F12", "PGDN"] {
        let matches: Vec<_> = kb
            .list()
            .into_iter()
            .filter(|m| m.bound_key.eq_ignore_ascii_case(core_key))
            .collect();
        assert_eq!(
            matches.len(),
            1,
            "expected exactly 1 binding on {core_key}, found collisions: {matches:?}"
        );
    }

    // 2. Executing `/hudedit` opens the real native overlay HUD editor and NEVER traps NUI focus!
    overlay_d3d12::notify_entered_world();
    overlay_d3d12::set_hud_editor_open(Some(false));
    let (handled, _flush) = mgr.dispatch_chat_command(PlayerId(1), "hudedit", &[], "/hudedit");
    assert!(handled, "/hudedit command must be handled by hud_editor.lua");
    assert!(
        !mgr.nui().focus().has_focus && !mgr.nui().focus().has_cursor,
        "/hudedit must NEVER call SetNuiFocus(true, true) on index.html"
    );
    assert!(
        overlay_d3d12::is_hud_editor_open(),
        "/hudedit must open the native F04 HUD Layout Editor"
    );
    // Close cleanly so global state isn't left open for other tests.
    overlay_d3d12::set_hud_editor_open(Some(false));
}

#[test]
fn qa_p0_4_hud_persistence_server_binding_and_live_core_widget_positions() {
    use americasm::hud_layout::{HudLayoutManager, HudRect, ViewportMetrics, WIDGET_SCOREBOARD};
    use americasm::overlay_ui::{OverlayCanvas, StandaloneOverlayUi};

    // 1. Storage dir + server binding persist `<data-mp>\hud_layouts.json` cleanly across restarts.
    let tmp = std::env::temp_dir().join(format!("americasm_qa_p0_4_hud_{}", std::process::id()));
    let mp_dir = tmp.join("data-mp");
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&mp_dir).unwrap();

    let vp = ViewportMetrics::from_physical(1280, 720);
    let mut ui = StandaloneOverlayUi::new("");
    ui.configure_ui_storage_dir(&mp_dir);
    ui.begin_loading("203.0.113.42:30120", "QA RP Server");
    ui.enter_world();
    assert_eq!(
        ui.hud_layout.active_server(),
        Some("203.0.113.42:30120"),
        "begin_loading must bind active server key for F04 Bind-to-Server"
    );
    ui.hud_layout
        .create_profile("qa-custom", None)
        .unwrap();
    ui.hud_layout.select_profile("qa-custom").unwrap();
    ui.hud_layout
        .set_widget_rect(WIDGET_VOICE, HudRect::new(140, 440, 230, 28), vp)
        .unwrap();
    ui.hud_layout
        .bind_server_profile("203.0.113.42:30120", "qa-custom")
        .unwrap();
    ui.hud_layout
        .save()
        .expect("configured storage dir must write hud_layouts.json");
    assert!(mp_dir.join("hud_layouts.json").is_file());

    let mut reloaded = HudLayoutManager::new();
    reloaded.configure_storage_dir(&mp_dir);
    reloaded.set_active_server(Some("203.0.113.42:30120"));
    assert_eq!(reloaded.active_profile_name(), "qa-custom");

    // 2. Moving core:voice, core:health_armor, core:chat, and core:scoreboard visibly moves their
    //    live rendered pixels on OverlayCanvas!
    let mut hud = sample_hud();
    hud.voice_enabled = true;
    hud.local_health = Some(85.0);
    hud.peers = vec![(1, "Alice".to_owned()), (2, "Bob".to_owned())];
    ui.push_chat_line("Alice: hello moved chat");
    ui.scoreboard_open = true;

    ui.hud_layout
        .set_widget_rect(WIDGET_VOICE, HudRect::new(140, 440, 230, 28), vp)
        .unwrap();
    ui.hud_layout
        .set_widget_rect(WIDGET_HEALTH_ARMOR, HudRect::new(420, 440, 230, 30), vp)
        .unwrap();
    ui.hud_layout
        .set_widget_rect(WIDGET_CHAT, HudRect::new(520, 100, 360, 184), vp)
        .unwrap();
    ui.hud_layout
        .set_widget_rect(WIDGET_SCOREBOARD, HudRect::new(80, 140, 400, 260), vp)
        .unwrap();

    let mut canvas = OverlayCanvas::new(1280, 720);
    ui.render_if_dirty(&mut canvas, &hud, true);

    let alpha_at = |c: &OverlayCanvas, x: u32, y: u32| -> u8 {
        let idx = ((y * c.width + x) * 4 + 3) as usize;
        c.pixels[idx]
    };
    // Moved core:voice at (140, 440)
    assert!(alpha_at(&canvas, 150, 450) > 0, "moved core:voice must paint at new coordinates");
    // Moved core:health_armor at (420, 440)
    assert!(alpha_at(&canvas, 430, 450) > 0, "moved core:health_armor must paint at new coordinates");
    // Moved core:chat at (520, 100)
    assert!(alpha_at(&canvas, 540, 115) > 0, "moved core:chat must paint at new coordinates");
    // Moved core:scoreboard at (80, 140)
    assert!(alpha_at(&canvas, 100, 160) > 0, "moved core:scoreboard must paint at new coordinates");

    // Old hardcoded bottom-right voice corner (1280 - 230 - 20 = 1030, 720 - 28 - 20 = 672) must be empty!
    assert_eq!(
        alpha_at(&canvas, 1060, 685),
        0,
        "old hardcoded bottom-right voice corner must stay empty after moving core:voice"
    );

    let _ = fs::remove_dir_all(&tmp);
}
