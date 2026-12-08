use cta_aob::SignatureProfile;
use cta_mp::discovery::{
    DEFAULT_MIN_IMAGE_SIZE, MappedPeInfo, ResolvedSymbols, parse_mapped_pe_info,
};
use cta_mp::isolation::{
    IDENTITY_KEY_FILENAME, MARKER_FILENAME, SIGNATURES_FILENAME, is_mp_enabled_with_env,
    resolve_config_path_with_env, resolve_data_dir_with_env, resolve_identity_key_path_with_env,
    resolve_signatures_path_with_env,
};
use cta_mp::pause_ui::{
    criminal_profile_purge_active, criminal_profile_purge_enabled, deactivate,
    is_protected_header_label, map_filter_rail_enabled, pause_sp_tabs_enabled,
    pause_ui_hooks_enabled, story_hud_purge_active, story_hud_purge_enabled, sync_switches,
};
use cta_mp::runtime::load_signature_profile_from_path;
use cta_mp::{cta_mp_attach, cta_mp_connect, cta_mp_disconnect, cta_mp_status_json};
use larp_mp_proto::{ClientTransport, SpDisableSwitches};

fn build_synthetic_pe64_header(
    size_of_image: u32,
    opt_magic: u16,
    text_va: u32,
    text_vs: u32,
) -> Vec<u8> {
    let mut hdr = vec![0u8; 0x1000];
    hdr[0..2].copy_from_slice(b"MZ");
    let lfanew: usize = 0x80;
    hdr[0x3c..0x40].copy_from_slice(&(lfanew as u32).to_le_bytes());
    hdr[lfanew..lfanew + 4].copy_from_slice(b"PE\0\0");
    hdr[lfanew + 6..lfanew + 8].copy_from_slice(&1u16.to_le_bytes());
    let opt_size: usize = 0xF0;
    hdr[lfanew + 20..lfanew + 22].copy_from_slice(&(opt_size as u16).to_le_bytes());
    let opt_off = lfanew + 24;
    hdr[opt_off..opt_off + 2].copy_from_slice(&opt_magic.to_le_bytes());
    hdr[opt_off + 56..opt_off + 60].copy_from_slice(&size_of_image.to_le_bytes());

    let sec_off = opt_off + opt_size;
    hdr[sec_off..sec_off + 8].copy_from_slice(b".text\0\0\0");
    hdr[sec_off + 8..sec_off + 12].copy_from_slice(&text_vs.to_le_bytes());
    hdr[sec_off + 12..sec_off + 16].copy_from_slice(&text_va.to_le_bytes());
    hdr
}

#[test]
fn sp_isolation_gate_blocks_by_default_and_honors_env_and_marker() {
    assert!(!is_mp_enabled_with_env(None, None, None));
    assert!(is_mp_enabled_with_env(Some("1"), None, None));
    assert!(is_mp_enabled_with_env(None, Some("1"), None));
    assert!(is_mp_enabled_with_env(Some("true"), None, None));
    assert!(!is_mp_enabled_with_env(Some("0"), None, None));

    let temp_dir = std::env::temp_dir().join("cta-client-asi-test-marker");
    let _ = std::fs::remove_dir_all(&temp_dir);
    std::fs::create_dir_all(&temp_dir).unwrap();

    assert!(!is_mp_enabled_with_env(None, None, Some(&temp_dir)));

    std::fs::write(temp_dir.join(MARKER_FILENAME), "enabled\n").unwrap();
    assert!(is_mp_enabled_with_env(None, None, Some(&temp_dir)));
    assert!(!is_mp_enabled_with_env(Some("0"), None, Some(&temp_dir)));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn parse_mapped_pe_info_validates_64bit_large_images_and_rejects_small_dlls() {
    let valid = build_synthetic_pe64_header(128 * 1024 * 1024, 0x020B, 0x1000, 0x0500_0000);
    assert_eq!(
        parse_mapped_pe_info(&valid, DEFAULT_MIN_IMAGE_SIZE),
        Some(MappedPeInfo {
            size_of_image: 128 * 1024 * 1024,
            text_rva: 0x1000,
            text_virtual_size: 0x0500_0000,
        })
    );

    let small = build_synthetic_pe64_header(
        (DEFAULT_MIN_IMAGE_SIZE as u32) - 0x1000,
        0x020B,
        0x1000,
        0x10_0000,
    );
    assert_eq!(parse_mapped_pe_info(&small, DEFAULT_MIN_IMAGE_SIZE), None);

    let pe32 = build_synthetic_pe64_header(128 * 1024 * 1024, 0x010B, 0x1000, 0x10_0000);
    assert_eq!(parse_mapped_pe_info(&pe32, DEFAULT_MIN_IMAGE_SIZE), None);

    let mut bad = valid;
    bad[0] = b'X';
    assert_eq!(parse_mapped_pe_info(&bad, DEFAULT_MIN_IMAGE_SIZE), None);
}

#[test]
fn runtime_signature_profile_resolves_synthetic_symbols_and_handles_missing_file() {
    let temp_dir = std::env::temp_dir().join("cta-client-asi-test-sigs");
    let _ = std::fs::remove_dir_all(&temp_dir);
    std::fs::create_dir_all(&temp_dir).unwrap();

    let default_path = resolve_signatures_path_with_env(None, Some(&temp_dir));
    assert_eq!(default_path, temp_dir.join(SIGNATURES_FILENAME));

    // Missing profile returns None cleanly without panicking.
    assert!(load_signature_profile_from_path(&default_path).is_none());

    let custom_env = temp_dir.join("custom-profile.toml");
    assert_eq!(
        resolve_signatures_path_with_env(custom_env.to_str(), Some(&temp_dir)),
        custom_env
    );

    let toml = r#"
[profile]
name = "mock-host"
min_image_size = 4096

[[signatures]]
name = "script_tick_call_site"
pattern = "48 83 EC 28 E8 ?? ?? ?? ?? 48 83 C4 28 C3"
resolve = "direct"
offset = 4
"#;
    std::fs::write(&default_path, toml).unwrap();

    let loaded: SignatureProfile =
        load_signature_profile_from_path(&default_path).expect("load valid profile");
    let mut text = vec![0x90u8; 512];
    let seq = [
        0x48, 0x83, 0xEC, 0x28, 0xE8, 0x10, 0x00, 0x00, 0x00, 0x48, 0x83, 0xC4, 0x28, 0xC3,
    ];
    text[0x80..0x80 + seq.len()].copy_from_slice(&seq);

    let resolved =
        ResolvedSymbols::resolve_from_text(&text, 0x1000, &loaded).expect("resolve symbols");
    assert_eq!(resolved.get("script_tick_call_site"), Some(0x1084));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn c_abi_status_json_and_dormant_singleplayer_safety() {
    let needed = unsafe { cta_mp_status_json(std::ptr::null_mut(), 0) };
    assert!(needed > 20);

    let mut buf = vec![0u8; needed + 1];
    let written = unsafe { cta_mp_status_json(buf.as_mut_ptr(), buf.len()) };
    assert_eq!(written, needed);
    assert_eq!(buf[needed], 0);

    let json = std::str::from_utf8(&buf[..needed]).expect("valid UTF-8 JSON");
    assert!(json.contains("\"enabled\":false"));
    assert!(json.contains("\"attached\":false"));
    assert!(json.contains("\"status\":\"Disconnected\""));

    assert!(!cta_mp_attach(0, 0));
    let addr = b"127.0.0.1:30120";
    let nick = b"Player";
    assert!(!unsafe { cta_mp_connect(addr.as_ptr(), addr.len(), nick.as_ptr(), nick.len(), 0) });
    assert!(cta_mp_disconnect());
}

#[test]
fn persistent_identity_key_resolves_beside_ini_and_reuses_same_cta_id_across_restarts() {
    let temp_root = std::env::temp_dir().join("cta-client-asi-test-identity");
    let _ = std::fs::remove_dir_all(&temp_root);
    let data_mp = temp_root.join("data-mp");
    std::fs::create_dir_all(&data_mp).unwrap();

    let resolved_dir = resolve_data_dir_with_env(None, data_mp.to_str(), None);
    assert_eq!(resolved_dir, data_mp);

    let ini_path = resolve_config_path_with_env(None, None, None, data_mp.to_str(), None);
    assert_eq!(ini_path, data_mp.join("multiplayer.ini"));

    let key_path = resolve_identity_key_path_with_env(None, None, &ini_path);
    assert_eq!(key_path, data_mp.join(IDENTITY_KEY_FILENAME));

    let override_key = temp_root.join("custom.key");
    assert_eq!(
        resolve_identity_key_path_with_env(override_key.to_str(), None, &ini_path),
        override_key
    );
    assert_eq!(
        resolve_identity_key_path_with_env(None, override_key.to_str(), &ini_path),
        override_key
    );

    let dll_data_dir = resolve_data_dir_with_env(None, None, Some(&temp_root));
    assert_eq!(dll_data_dir, data_mp);

    let mut t1 = ClientTransport::new();
    t1.load_or_create_identity(&key_path).expect("create identity.key");
    let id1 = t1.identity_id().expect("id1 present").clone();
    assert!(key_path.is_file(), "identity.key must be written beside multiplayer.ini");

    let mut t2 = ClientTransport::new();
    t2.load_or_create_identity(&key_path).expect("reload identity.key");
    let id2 = t2.identity_id().expect("id2 present").clone();
    assert_eq!(id1, id2, "reloaded Ed25519 cta: ID must match across restarts");

    let _ = std::fs::remove_dir_all(&temp_root);
}

#[test]
fn pause_ui_switches_opt_in_and_protected_labels() {
    let def = SpDisableSwitches::default();
    assert!(pause_sp_tabs_enabled(&def));
    assert!(map_filter_rail_enabled(&def));
    assert!(pause_ui_hooks_enabled(&def));
    assert!(criminal_profile_purge_enabled(&def));
    assert!(story_hud_purge_enabled(&def));

    sync_switches(true, &def);
    assert!(criminal_profile_purge_active());
    assert!(story_hud_purge_active());
    deactivate();
    assert!(!criminal_profile_purge_active());
    assert!(!story_hud_purge_active());

    let mut off = def;
    off.disable_story_missions = false;
    off.disable_character_switch = false;
    off.disable_mission_markers_blips = false;
    off.disable_sp_criminal_profile = false;
    off.disable_sp_story_hud = false;
    assert!(!pause_sp_tabs_enabled(&off));
    assert!(!map_filter_rail_enabled(&off));
    assert!(!pause_ui_hooks_enabled(&off));
    assert!(!criminal_profile_purge_enabled(&off));
    assert!(!story_hud_purge_enabled(&off));

    assert!(is_protected_header_label("MAP"));
    assert!(is_protected_header_label("SETTINGS"));
    assert!(!is_protected_header_label("BRIEF"));
}
