use americasm_nui::{
    ActiveNuiView, FallbackRenderCommand, FallbackRenderMode, FallbackServerEntry, HostEnvSnapshot,
    HostRuntimeEnv, MAX_FALLBACK_BANNERS, MAX_FALLBACK_CHAT_MESSAGES, MAX_FALLBACK_TOASTS,
    NotificationSeverity, ProtonFallbackBridge, detect_host_runtime_env,
    probe_ntdll_wine_get_version, select_fallback_render_mode,
};

#[test]
fn host_env_classification_detects_native_wine_and_proton() {
    let native = HostEnvSnapshot::default();
    assert_eq!(native.classify(), HostRuntimeEnv::NativeWindows);

    let wine_prefix = HostEnvSnapshot {
        wine_prefix: Some("/home/user/.wine".to_owned()),
        ..HostEnvSnapshot::default()
    };
    assert_eq!(wine_prefix.classify(), HostRuntimeEnv::Wine);

    let wine_ntdll = HostEnvSnapshot {
        ntdll_has_wine_export: true,
        ..HostEnvSnapshot::default()
    };
    assert_eq!(wine_ntdll.classify(), HostRuntimeEnv::Wine);

    let proton_compat = HostEnvSnapshot {
        wine_prefix: Some("/compat/pfx".to_owned()),
        steam_compat_data_path: Some(
            "/home/deck/.local/share/Steam/steamapps/compatdata/123".to_owned(),
        ),
        ..HostEnvSnapshot::default()
    };
    assert_eq!(proton_compat.classify(), HostRuntimeEnv::ProtonSteamDeck);

    let proton_ver = HostEnvSnapshot {
        proton_version: Some("Proton 9.0".to_owned()),
        ..HostEnvSnapshot::default()
    };
    assert_eq!(proton_ver.classify(), HostRuntimeEnv::ProtonSteamDeck);

    let deck = HostEnvSnapshot {
        steam_deck: true,
        ..HostEnvSnapshot::default()
    };
    assert_eq!(deck.classify(), HostRuntimeEnv::ProtonSteamDeck);
}

#[test]
fn live_env_and_ntdll_probe_never_crash() {
    let _is_wine_dll = probe_ntdll_wine_get_version();
    let _env = detect_host_runtime_env();
}

#[test]
fn render_mode_selection_activates_proton_dx12_fallback_when_webview2_absent() {
    assert_eq!(
        select_fallback_render_mode(HostRuntimeEnv::ProtonSteamDeck, false),
        FallbackRenderMode::ProtonNativeDx12Fallback
    );
    assert_eq!(
        select_fallback_render_mode(HostRuntimeEnv::Wine, false),
        FallbackRenderMode::ProtonNativeDx12Fallback
    );
    assert_eq!(
        select_fallback_render_mode(HostRuntimeEnv::NativeWindows, false),
        FallbackRenderMode::HeadlessFallback
    );
    assert_eq!(
        select_fallback_render_mode(HostRuntimeEnv::ProtonSteamDeck, true),
        FallbackRenderMode::WebView2DirectComposition
    );
    assert_eq!(
        FallbackRenderMode::ProtonNativeDx12Fallback.to_string(),
        "ProtonNativeDx12Fallback"
    );
}

#[test]
fn proton_fallback_bridge_manages_banners_chat_toasts_browser_and_focus() {
    let mut bridge = ProtonFallbackBridge::new(HostRuntimeEnv::ProtonSteamDeck, false);
    assert!(bridge.is_proton_dx12_fallback());
    assert_eq!(bridge.host_env(), HostRuntimeEnv::ProtonSteamDeck);
    assert_eq!(bridge.mode(), FallbackRenderMode::ProtonNativeDx12Fallback);

    // Banners: sanitization + cap
    assert!(!bridge.set_banner("   ", "ignored", "ignored", 0));
    for i in 0..(MAX_FALLBACK_BANNERS + 2) {
        assert!(bridge.set_banner(
            &format!("banner-{i:02}"),
            &format!("Zone\r\n {i}"),
            "Safe Zone",
            0xFF33_88FF
        ));
    }
    assert_eq!(bridge.banners().len(), MAX_FALLBACK_BANNERS);
    assert!(
        bridge
            .banners()
            .iter()
            .all(|b| !b.title.contains('\r') && !b.title.contains('\n'))
    );
    assert!(bridge.clear_banner("banner-09"));

    // Chat: bounded ring buffer + sanitization
    for i in 0..(MAX_FALLBACK_CHAT_MESSAGES + 5) {
        bridge.push_chat("Alice\r\n", "global", &format!("msg-{i}"), 1_000 + i as u64);
    }
    assert_eq!(bridge.chat_messages().len(), MAX_FALLBACK_CHAT_MESSAGES);
    assert_eq!(bridge.chat_messages().front().unwrap().sender, "Alice");
    assert_eq!(bridge.chat_messages().back().unwrap().text, "msg-68");

    // Toasts: bounded queue + expiry
    for i in 0..(MAX_FALLBACK_TOASTS + 2) {
        bridge.push_toast(
            NotificationSeverity::Info,
            &format!("Toast {i}"),
            "body",
            1_000,
            if i % 2 == 0 { 500 } else { 5_000 },
        );
    }
    assert_eq!(bridge.active_toasts().len(), MAX_FALLBACK_TOASTS);
    let expired = bridge.tick_expire_toasts(2_000);
    assert!(expired > 0);
    assert!(
        bridge
            .active_toasts()
            .iter()
            .all(|t| t.expires_at_ms > 2_000)
    );

    // Server browser + focus lease
    bridge.set_server_browser_entries(vec![
        FallbackServerEntry {
            name: "Frontier RP".to_owned(),
            endpoint: "198.51.100.10:30120".to_owned(),
            players: 48,
            max_players: 128,
            ping_ms: Some(32),
        },
        FallbackServerEntry {
            name: "Deck Test".to_owned(),
            endpoint: "198.51.100.11:30120".to_owned(),
            players: 12,
            max_players: 64,
            ping_ms: Some(19),
        },
    ]);
    bridge.select_server(99); // clamped to last entry
    assert_eq!(bridge.selected_server().unwrap().name, "Deck Test");

    bridge.acquire_focus(
        Some("americasm-browser"),
        ActiveNuiView::ServerBrowser,
        true,
        true,
        false,
    );
    assert!(bridge.focus().captures_keyboard());

    let cmds = bridge.build_render_commands(2_000);
    assert!(cmds.iter().any(|c| matches!(
        c,
        FallbackRenderCommand::DrawServerBrowser {
            entries,
            selected_index: 1
        } if entries.len() == 2
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        FallbackRenderCommand::UpdateCursor {
            visible: true,
            capture_keyboard: true
        }
    )));

    // Non-owner cannot steal release; owner can; emergency release always succeeds
    assert!(!bridge.release_focus_for("other-resource"));
    assert!(bridge.focus().has_focus);
    assert!(bridge.release_focus_for("americasm-browser"));
    assert!(!bridge.focus().has_focus);

    bridge.acquire_focus(Some("chat"), ActiveNuiView::Chat, true, false, true);
    assert!(!bridge.focus().captures_keyboard()); // keep_input=true
    bridge.emergency_release_focus();
    assert!(!bridge.focus().has_focus);
    assert_eq!(bridge.focus().active_view, ActiveNuiView::None);
}
