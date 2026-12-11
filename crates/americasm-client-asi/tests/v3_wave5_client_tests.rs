//! Wave 5 V3 Live Client Integration Tests:
//! - V3 client LMP3 -> LMP2 fallback on V2 server + LMP3 upgrade on V3 server
//! - `F8 netdump` (`AMPCAP01` anonymized capture) & `F8 devhud`
//! - `keybinds.json` persistence, remapping, host-key collision guard, and WndProc dispatch
//! - Startup Server Browser live `search_query` filter (name, tags, region)
//! - Voice v2 DSP live wiring (`SpatialVoiceMixer`, occlusion, `RadioDspProcessor`, VAD, test tone)
//! - `ProtonFallbackBridge` native DX12 command rendering on `OverlayCanvas`
//! - `StreamLruCache` + HTTP `Range` resume verification

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

use americasm::client_resources::http_get_with_range_resume;
use americasm::keybinds::{ACTION_VOICE_PTT, KeybindRegistry};
use americasm::netdump::{AMPCAP_HEADER_SIZE, ClientNetdumpRecorder, NetdumpDirection};
use americasm::overlay_input::{
    InputTracker, VK_V, WM_KEYDOWN, WM_KEYUP, process_window_message, sync_bound_vks,
};
use americasm::overlay_ui::{
    InWorldHudSnapshot, OverlayCanvas, OverlayCommand, OverlayScreen, StandaloneOverlayUi,
};
use americasm::runtime::{
    apply_lmp3_ack, camera_listener_pose, compute_scope_tier_counts, encode_lmp3_hello_payload,
};
use americasm_nui::{
    FallbackRenderMode, HostRuntimeEnv, NotificationSeverity, ProtonFallbackBridge,
};
use americasm_proto::{
    Lmp3Capabilities, NetEntityId, PlayerId, PlayerState, ServerListing, ServerProfile,
    VehicleState,
};
use americasm_vfs::StreamLruCache;
use americasm_voice::{CameraListenerPose, LiveAudioEngine};

#[test]
fn lmp3_client_upgrades_on_v3_server_and_falls_back_cleanly_to_lmp2_on_v2_server() {
    let hello = encode_lmp3_hello_payload(Lmp3Capabilities::ALL_KNOWN);
    assert!(
        std::str::from_utf8(&hello)
            .expect("utf8 hello")
            .starts_with("0x")
    );

    // 1. V3 server replies with `__americasm:lmp3:ack` carrying its supported subset.
    let v3_server_caps = Lmp3Capabilities::DELTA_BITPACK | Lmp3Capabilities::VOICE_DSP_META;
    let ack_payload = format!("0x{:x}", v3_server_caps.bits()).into_bytes();
    let neg_v3 = apply_lmp3_ack(Lmp3Capabilities::ALL_KNOWN, &ack_payload).expect("valid lmp3 ack");
    assert!(neg_v3.is_lmp3());
    assert_eq!(neg_v3.active_caps, v3_server_caps);

    let hud_v3 = InWorldHudSnapshot {
        lmp3_caps: neg_v3.active_caps.bits(),
        ..InWorldHudSnapshot::default()
    };
    assert_eq!(hud_v3.protocol_mode_label(), "LMP3");

    // 2. V2 server ignores `__americasm:lmp3:hello` (no ack received) OR sends 0 caps -> LMP2 mode.
    let hud_v2 = InWorldHudSnapshot::default();
    assert_eq!(hud_v2.lmp3_caps, 0);
    assert_eq!(hud_v2.protocol_mode_label(), "LMP2");

    let neg_zero = apply_lmp3_ack(Lmp3Capabilities::ALL_KNOWN, b"0").expect("zero caps ack");
    assert!(!neg_zero.is_lmp3());
    assert!(neg_zero.legacy_lmp2_fallback);
    assert_eq!(neg_zero.active_caps, Lmp3Capabilities::NONE);
}

#[test]
fn f8_netdump_and_devhud_commands_and_rendering_work_cleanly() {
    let mut ui = StandaloneOverlayUi::new("http://127.0.0.1:30120/servers");
    ui.enter_world();

    assert_eq!(
        ui.execute_console_command("netdump start"),
        Some(OverlayCommand::NetdumpControl(Some(true)))
    );
    assert_eq!(
        ui.execute_console_command("netdump stop"),
        Some(OverlayCommand::NetdumpControl(Some(false)))
    );

    assert!(!ui.devhud_open);
    assert_eq!(ui.execute_console_command("devhud on"), None);
    assert!(ui.devhud_open);

    // Verify OneSync scope tier bucketing (Near <= 40m, Mid <= 120m, Far <= 300m).
    let peds = vec![
        (
            PlayerId(2),
            PlayerState {
                pos: [25.0, 0.0, 0.0],
                ..PlayerState::default()
            },
        ),
        (
            PlayerId(3),
            PlayerState {
                pos: [95.0, 0.0, 0.0],
                ..PlayerState::default()
            },
        ),
        (
            PlayerId(4),
            PlayerState {
                pos: [220.0, 0.0, 0.0],
                ..PlayerState::default()
            },
        ),
        (
            PlayerId(5),
            PlayerState {
                pos: [450.0, 0.0, 0.0],
                ..PlayerState::default()
            },
        ),
    ];
    let vehs = vec![(
        NetEntityId(10),
        VehicleState {
            pos: [10.0, 0.0, 0.0],
            ..VehicleState::default()
        },
    )];
    let (near, mid, far) = compute_scope_tier_counts([0.0, 0.0, 0.0], &peds, &vehs);
    assert_eq!((near, mid, far), (2, 1, 1));

    let hud = InWorldHudSnapshot {
        connection_status: "connected".to_owned(),
        lmp3_caps: Lmp3Capabilities::ALL_KNOWN.bits(),
        local_pos: [120.5, -44.2, 18.0],
        local_heading_deg: 270.0,
        active_remote_peds: 4,
        active_remote_vehicles: 1,
        active_remote_props: 2,
        scope_near_count: near,
        scope_mid_count: mid,
        scope_far_count: far,
        netdump_active: true,
        ..InWorldHudSnapshot::default()
    };
    let mut canvas = OverlayCanvas::new(1280, 720);
    ui.render(&mut canvas, &hud);
    assert!(
        canvas.pixels.chunks_exact(4).any(|px| px[3] > 0),
        "devhud strip must render visible non-transparent pixels"
    );

    // Verify AMPCAP01 anonymized ring recorder writes valid capture into `<data-mp>\netdumps\`.
    let dir =
        std::env::temp_dir().join(format!("americasm_w5_netdump_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    let mut rec = ClientNetdumpRecorder::new(16, 30);
    rec.start(30);
    rec.record(1, 2, NetdumpDirection::ClientToServer, 0, &[1, 2, 3, 4]);
    let (path, count) = rec.stop_and_write(&dir).expect("write ampcap");
    assert_eq!(count, 1);
    let raw = fs::read(&path).expect("read ampcap");
    assert!(raw.len() > AMPCAP_HEADER_SIZE);
    assert_eq!(&raw[..8], b"AMPCAP01");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn keybinds_persist_remap_and_drive_wndproc_hotkeys() {
    let dir =
        std::env::temp_dir().join(format!("americasm_w5_keybinds_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");

    let mut reg = KeybindRegistry::load_or_default(&dir);
    reg.rebind(ACTION_VOICE_PTT, "V").expect("rebind PTT to V");
    sync_bound_vks(&reg);

    let mut ui = StandaloneOverlayUi::new("http://127.0.0.1:30120/servers");
    ui.enter_world();
    let mut tracker = InputTracker::default();
    let now = Instant::now();

    let down = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYDOWN,
        VK_V as usize,
        0,
        now,
        || None,
    );
    assert_eq!(down.command, Some(OverlayCommand::SetPtt(true)));

    let up = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYUP,
        VK_V as usize,
        0,
        now,
        || None,
    );
    assert_eq!(up.command, Some(OverlayCommand::SetPtt(false)));

    // Restore default bindings for subsequent tests.
    let defaults = KeybindRegistry::new();
    sync_bound_vks(&defaults);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn browser_live_search_filters_by_name_tags_and_region() {
    let mut ui = StandaloneOverlayUi::new("http://127.0.0.1:30120/servers");
    ui.screen = OverlayScreen::StartupBrowser;
    ui.servers = vec![
        ServerListing {
            server_id: "s1".to_owned(),
            name: "Leonida Hardcore RP".to_owned(),
            endpoint: "10.0.0.1:30120".to_owned(),
            profile: ServerProfile::default(),
            players: 42,
            max_players: 128,
            tags: vec!["rp".to_owned(), "us-east".to_owned(), "economy".to_owned()],
            last_seen_unix: 100,
        },
        ServerListing {
            server_id: "s2".to_owned(),
            name: "Vice Drift Arena".to_owned(),
            endpoint: "10.0.0.2:30120".to_owned(),
            profile: ServerProfile::default(),
            players: 18,
            max_players: 64,
            tags: vec!["drift".to_owned(), "eu-west".to_owned()],
            last_seen_unix: 100,
        },
    ];

    // Filter by name
    ui.search_query = "leonida".to_owned();
    let by_name = ui.visible_servers();
    assert_eq!(by_name.len(), 1);
    assert_eq!(by_name[0].server_id, "s1");

    // Filter by tag
    ui.search_query = "drift".to_owned();
    let by_tag = ui.visible_servers();
    assert_eq!(by_tag.len(), 1);
    assert_eq!(by_tag[0].server_id, "s2");

    // Filter by region tag
    ui.search_query = "eu-west".to_owned();
    let by_region = ui.visible_servers();
    assert_eq!(by_region.len(), 1);
    assert_eq!(by_region[0].server_id, "s2");
}

#[test]
fn voice_v2_dsp_wiring_supports_spatial_occlusion_radio_volume_mute_vad_and_test_tone() {
    let mut engine = LiveAudioEngine::headless();
    let speaker = PlayerId(7);

    // 1. Test F8 voice_vol / voice_mute / voice_vad / voice_test controls.
    engine.set_player_volume(speaker, 1.5);
    assert!((engine.player_effective_gain(speaker) - 1.5).abs() < 1e-4);
    assert!(engine.toggle_player_mute(speaker));
    assert_eq!(engine.player_effective_gain(speaker), 0.0);
    assert!(!engine.toggle_player_mute(speaker));
    assert!((engine.player_effective_gain(speaker) - 1.5).abs() < 1e-4);

    engine.set_vad_enabled(true);
    assert!(engine.vad_enabled());

    engine.trigger_voice_test_tone();
    let mut test_pcm = vec![0i16; 960 * 2];
    let popped = engine.pop_playback_pcm(&mut test_pcm);
    assert!(popped > 0);
    assert!(
        test_pcm.iter().any(|&s| s.abs() > 100),
        "voice_test must emit audible non-zero stereo PCM"
    );

    // 2. Test spatial + occlusion + radio DSP pipeline via real Opus TX -> RX `step_rx_mix_v2`.
    let mut tx = LiveAudioEngine::headless();
    tx.set_push_to_talk(true);
    tx.set_radio_freq(146_520);
    engine.set_radio_freq(146_520);
    let now = Instant::now();
    let mono_frame: Vec<i16> = (0..960)
        .map(|i| {
            ((2.0 * std::f32::consts::PI * 1000.0 * (i as f32) / 48_000.0).sin() * 12_000.0) as i16
        })
        .collect();
    for seq in 1u32..=4 {
        tx.push_capture_pcm(&mono_frame);
        let frame = tx.poll_tx_frame(speaker).expect("encode opus frame");
        engine.ingest_rx_frames(
            vec![frame],
            now + Duration::from_millis(u64::from(seq) * 20),
        );
    }
    let mut positions = HashMap::new();
    positions.insert(speaker, [5.0, 2.0, 0.0]);
    let pose: CameraListenerPose = camera_listener_pose(None, [0.0, 0.0, 0.0], 0.0);
    let mixed = engine.step_rx_mix_v2(pose, &positions, 0.65, now + Duration::from_millis(100));
    assert!(mixed, "Voice v2 radio DSP mix must produce stereo playback");
}

#[test]
fn proton_fallback_bridge_renders_commands_through_dx12_overlay_canvas() {
    let mut bridge = ProtonFallbackBridge::new(HostRuntimeEnv::ProtonSteamDeck, false);
    assert_eq!(bridge.mode(), FallbackRenderMode::ProtonNativeDx12Fallback);
    assert!(bridge.is_proton_dx12_fallback());

    bridge.set_banner(
        "proton_nui",
        "Proton DX12 Fallback Active",
        "WebView2 absent under Steam Proton",
        0x2F80_EDFF,
    );
    bridge.push_chat("Admin", "global", "Welcome to Leonida!", 1_000);
    bridge.push_toast(
        NotificationSeverity::Success,
        "Connected",
        "Playing on Steam Deck",
        1_000,
        5_000,
    );

    let cmds = bridge.build_render_commands(1_500);
    assert!(cmds.len() >= 3);

    let mut ui = StandaloneOverlayUi::new("http://127.0.0.1:30120/servers");
    ui.enter_world();
    let hud = InWorldHudSnapshot {
        proton_fallback_commands: cmds,
        ..InWorldHudSnapshot::default()
    };
    let mut canvas = OverlayCanvas::new(1280, 720);
    ui.render(&mut canvas, &hud);
    let lit_pixels = canvas.pixels.chunks_exact(4).filter(|px| px[3] > 0).count();
    assert!(
        lit_pixels > 500,
        "ProtonFallbackBridge commands must render visible UI onto OverlayCanvas (lit={lit_pixels})"
    );
}

#[test]
fn stream_lru_cache_and_http_range_resume_verify_blake3() {
    let full_payload: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    let expected_hex = blake3::hash(&full_payload).to_hex().to_string();

    // Spin up a tiny local TCP mock server that truncates the first response at 1500 bytes
    // and fulfills the second `Range: bytes=1500-` request with `206 Partial Content`.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock asset server");
    let addr = listener.local_addr().expect("local addr");
    let server_payload = full_payload.clone();
    let handle = thread::spawn(move || {
        for req_idx in 0..2 {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut req_buf = [0u8; 1024];
            let n = stream.read(&mut req_buf).unwrap_or(0);
            let req_text = String::from_utf8_lossy(&req_buf[..n]);
            if req_idx == 0 {
                let first = &server_payload[..1500];
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    first.len()
                );
                let _ = stream.write_all(hdr.as_bytes());
                let _ = stream.write_all(first);
            } else {
                assert!(
                    req_text.contains("Range: bytes=1500-"),
                    "expected Range resume header, got: {req_text}"
                );
                let rest = &server_payload[1500..];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    rest.len()
                );
                let _ = stream.write_all(hdr.as_bytes());
                let _ = stream.write_all(rest);
            }
        }
    });

    let (status, fetched) = http_get_with_range_resume(
        addr,
        &format!("/asset/{expected_hex}"),
        full_payload.len(),
        1024 * 1024,
    )
    .expect("range resume fetch");
    handle.join().expect("mock server thread");
    assert_eq!(status, 200);
    assert_eq!(fetched, full_payload);

    let cache_dir = std::env::temp_dir().join(format!(
        "americasm_w5_stream_cache_test_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&cache_dir);
    let mut cache = StreamLruCache::open(&cache_dir, 1024 * 1024).expect("open stream cache");
    cache
        .put(&expected_hex, &fetched)
        .expect("put verified stream asset");
    let got = cache.get(&expected_hex).expect("get verified stream asset");
    assert_eq!(got, full_payload);
    let _ = fs::remove_dir_all(&cache_dir);
}
