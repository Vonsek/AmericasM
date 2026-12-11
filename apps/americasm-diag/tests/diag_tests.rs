use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use americasm_diag::{
    FlightEvent, FlightRecorder, REDACTED_MARKER, analyze_runtime, collect_support_bundle,
    compute_fps_percentiles, is_secret_file, list_session_files, redact_text, sha256_hex,
    write_bundle,
};

static DIR_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_runtime_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "americasm_diag_{label}_{}_{}_{}",
        std::process::id(),
        nanos,
        seq
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn secret_redaction_strips_all_tokens_passwords_bearers_and_key_files() {
    let root = temp_runtime_dir("redaction");
    let data_mp = root.join("data-mp");
    let sp_data = root.join("data");
    let mods = root.join("mods");
    fs::create_dir_all(&data_mp).unwrap();
    fs::create_dir_all(&sp_data).unwrap();
    fs::create_dir_all(&mods).unwrap();

    // Synthetic binaries & SP save file (read-only BLAKE3 check).
    let bin_bytes = b"MZ\x90\x00SYNTHETIC_BINARY_PAYLOAD";
    fs::write(root.join("larp.exe"), bin_bytes).unwrap();
    fs::write(mods.join("americasm.asi"), b"SYNTHETIC_ASI_PAYLOAD").unwrap();
    let sp_save_bytes = b"SINGLEPLAYER_SAVE_UNTOUCHED_BYTES";
    fs::write(sp_data.join("save01.dat"), sp_save_bytes).unwrap();

    // Private key files MUST be skipped completely (never read).
    let canary_id_key = "ED25519_PRIVKEY_5555_NEVER_LEAK";
    let canary_srv_key = "SERVER_ED25519_4444_NEVER_LEAK";
    fs::write(data_mp.join("identity.key"), canary_id_key).unwrap();
    fs::write(root.join("server_identity.key"), canary_srv_key).unwrap();
    assert!(is_secret_file(&data_mp.join("identity.key")));
    assert!(is_secret_file(&root.join("server_identity.key")));

    // Configs and audit logs containing every secret format.
    let canary_admin = "SUPER_SECRET_ADMIN_9911";
    let canary_rcon = "RCON_PASS_8822";
    let canary_owner = "OWNER_TOK_7733";
    let canary_bearer = "BEARER_JWT_6644";
    let canary_query = "QUERY_SECRET_3333";
    let canary_pem = "MIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQC";

    fs::write(
        root.join("server.cfg"),
        format!(
            "sv_hostname AmericasM Freeroam\n\
             set admin_api_token {canary_admin}\n\
             rcon_password {canary_rcon}\n\
             owner_token = {canary_owner}\n\
             max_players = 64\n"
        ),
    )
    .unwrap();
    fs::write(
        data_mp.join("multiplayer.ini"),
        format!(
            "[multiplayer]\n\
             server = 127.0.0.1:30120\n\
             nickname = SafeDriver\n\
             admin_api_token = {canary_admin}\n\
             -----BEGIN PRIVATE KEY-----\n\
             {canary_pem}\n\
             -----END PRIVATE KEY-----\n"
        ),
    )
    .unwrap();
    fs::write(
        data_mp.join("admin_audit.jsonl"),
        format!(
            "{{\"ts\":100,\"auth\":\"Bearer {canary_bearer}\",\"owner_token\":\"{canary_owner}\",\"url\":\"http://127.0.0.1:8080/api?token={canary_query}&view=1\"}}\n"
        ),
    )
    .unwrap();

    // Direct redact_text smoke check.
    let red = redact_text(&format!("Authorization: Bearer {canary_bearer}"));
    assert!(!red.contains(canary_bearer));
    assert!(red.contains(REDACTED_MARKER));

    let bundle = collect_support_bundle(&root).expect("collect support bundle");
    let json_path = root.join("out").join("support.json");
    let txt_path = root.join("out").join("support.txt");
    write_bundle(&bundle, &json_path).expect("write json bundle");
    write_bundle(&bundle, &txt_path).expect("write txt bundle");

    let json_text = fs::read_to_string(&json_path).unwrap();
    let txt_text = fs::read_to_string(&txt_path).unwrap();

    for canary in [
        canary_id_key,
        canary_srv_key,
        canary_admin,
        canary_rcon,
        canary_owner,
        canary_bearer,
        canary_query,
        canary_pem,
    ] {
        assert!(
            !json_text.contains(canary),
            "JSON bundle leaked canary secret '{canary}'!"
        );
        assert!(
            !txt_text.contains(canary),
            "TXT bundle leaked canary secret '{canary}'!"
        );
    }

    // Non-secret diagnostics, binary SHA-256, SP data/ BLAKE3, and skipped secret names MUST be present.
    assert!(json_text.contains(REDACTED_MARKER));
    assert!(json_text.contains("SafeDriver"));
    assert!(json_text.contains(&sha256_hex(bin_bytes)));
    assert!(json_text.contains(&blake3::hash(sp_save_bytes).to_hex().to_string()));
    assert!(
        bundle
            .skipped_secret_files
            .iter()
            .any(|p| p.ends_with("identity.key"))
    );
    assert!(
        bundle
            .skipped_secret_files
            .iter()
            .any(|p| p.ends_with("server_identity.key"))
    );
    // SP save file must remain byte-for-byte untouched!
    assert_eq!(fs::read(sp_data.join("save01.dat")).unwrap(), sp_save_bytes);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn flight_recorder_rotates_and_enforces_strict_byte_budget() {
    let root = temp_runtime_dir("recorder");
    let diag_dir = root.join("data-mp").join("diag");

    // 4 KiB total cap, 1 KiB per-segment rotation.
    let mut rec = FlightRecorder::open_with_limits(&diag_dir, 1024, 4096).unwrap();

    let fps =
        compute_fps_percentiles(&[16.6, 16.6, 16.7, 16.5, 16.6, 16.8, 16.6, 16.6, 16.7, 33.3]);
    assert!((fps.p50 - 60.2).abs() < 2.0);
    assert!(fps.one_percent_low < fps.p50);

    for i in 0..200u64 {
        rec.record(&FlightEvent::FrameStats {
            ts_ms: 1000 + i * 16,
            fps_p50: fps.p50,
            fps_p95: fps.p95,
            fps_p99: fps.p99,
            fps_1pct_low: fps.one_percent_low,
            total_ms: 16.6,
            vq_calls: 0,
            entity_count: 64,
            remote_peds: 32,
            remote_vehicles: 8,
        })
        .unwrap();
        if i % 10 == 0 {
            rec.record(&FlightEvent::MetaPedSwap {
                ts_ms: 1000 + i * 16,
                model_hash: 0x0000_0000_0000_1002,
                duration_ms: 1.25,
                ok: true,
            })
            .unwrap();
        }
    }
    rec.flush().unwrap();

    let total_bytes = rec.total_dir_bytes().unwrap();
    assert!(
        total_bytes <= 4096,
        "rotated flight recorder must stay <= 4096 B cap, got {total_bytes}"
    );
    let segments = list_session_files(&diag_dir).unwrap();
    assert!(
        segments.len() >= 2,
        "expected rotation into multiple segments, got {}",
        segments.len()
    );
    assert!(rec.events_written() == 220);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn analyzer_detects_all_red_flags_and_passes_clean_runtime() {
    // 1. Clean healthy runtime directory.
    let healthy_dir = temp_runtime_dir("healthy");
    {
        let mut rec = FlightRecorder::open_for_runtime(&healthy_dir).unwrap();
        rec.record(&FlightEvent::FrameStats {
            ts_ms: 1000,
            fps_p50: 60.0,
            fps_p95: 58.0,
            fps_p99: 55.0,
            fps_1pct_low: 54.0,
            total_ms: 16.5,
            vq_calls: 0,
            entity_count: 32,
            remote_peds: 12,
            remote_vehicles: 4,
        })
        .unwrap();
        rec.record(&FlightEvent::NetworkStats {
            ts_ms: 1040,
            rtt_ms: 35,
            jitter_ms: 4.5,
            loss_pct: 0.0,
            nat_rebinds: 0,
            interp_snaps: 0,
            rx_pps: 25,
        })
        .unwrap();
        rec.record(&FlightEvent::LuaTick {
            ts_ms: 1080,
            resource: "freeroam".to_owned(),
            ms_per_tick: 0.25,
            watchdog_aborts: 0,
            active_threads: 4,
        })
        .unwrap();
        rec.flush().unwrap();
    }
    let clean = analyze_runtime(&healthy_dir).unwrap();
    assert!(
        clean.is_healthy(),
        "expected clean report, got {:?}",
        clean.red_flags
    );
    assert_eq!(clean.diag_events_parsed, 3);

    // 2. Unhealthy runtime directory triggering every major red-flag category.
    let sick_dir = temp_runtime_dir("unhealthy");
    fs::create_dir_all(sick_dir.join("data-mp")).unwrap();
    fs::write(
        sick_dir.join("data-mp").join("asi-crash.log"),
        "[cta-mp-veh] FATAL exception=0xc0000005 rip=0x0000000140001234 (title+0x00001234)\n",
    )
    .unwrap();
    fs::write(
        sick_dir.join("data-mp").join("admin_audit.jsonl"),
        "{\"event\":\"connect_failed\",\"reason\":\"TOFU server public key mismatch\"}\n",
    )
    .unwrap();
    {
        let mut rec = FlightRecorder::open_for_runtime(&sick_dir).unwrap();
        rec.record(&FlightEvent::FrameStats {
            ts_ms: 2000,
            fps_p50: 45.0,
            fps_p95: 25.0,
            fps_p99: 15.0,
            fps_1pct_low: 12.0,
            total_ms: 68.5,
            vq_calls: 9,
            entity_count: 80,
            remote_peds: 60,
            remote_vehicles: 10,
        })
        .unwrap();
        rec.record(&FlightEvent::NetworkStats {
            ts_ms: 2040,
            rtt_ms: 290,
            jitter_ms: 65.0,
            loss_pct: 8.5,
            nat_rebinds: 1,
            interp_snaps: 14,
            rx_pps: 20,
        })
        .unwrap();
        rec.record(&FlightEvent::LuaTick {
            ts_ms: 2080,
            resource: "bad-script".to_owned(),
            ms_per_tick: 4.75,
            watchdog_aborts: 2,
            active_threads: 12,
        })
        .unwrap();
        rec.record(&FlightEvent::SqliteWal {
            ts_ms: 2120,
            wal_bytes: 80 * 1024 * 1024,
            queue_depth: 500,
            busy_retries: 4,
        })
        .unwrap();
        rec.flush().unwrap();
    }

    let sick = analyze_runtime(&sick_dir).unwrap();
    assert!(!sick.is_healthy());
    let cats: Vec<&str> = sick.red_flags.iter().map(|f| f.category.as_str()).collect();
    for expected in [
        "crash",
        "vq_calls",
        "lua_watchdog",
        "tofu_mismatch",
        "desync_snaps",
        "network_degraded",
        "lua_tick_spike",
        "frame_stutter",
        "sqlite_wal_growth",
    ] {
        assert!(
            cats.contains(&expected),
            "missing red flag '{expected}' in {cats:?}"
        );
    }

    let _ = fs::remove_dir_all(&healthy_dir);
    let _ = fs::remove_dir_all(&sick_dir);
}

#[test]
fn cli_e2e_collect_and_analyze_exit_codes_and_redaction() {
    let exe = env!("CARGO_BIN_EXE_americasm-diag");

    // 1. Healthy directory -> collect exits 0, analyze exits 0.
    let healthy = temp_runtime_dir("cli_healthy");
    fs::create_dir_all(healthy.join("data-mp")).unwrap();
    fs::write(healthy.join("americasm-server.exe"), b"FAKE_SERVER_BIN").unwrap();
    fs::write(
        healthy.join("data-mp").join("multiplayer.ini"),
        "[multiplayer]\nnickname = CliTester\nrcon_password = CLI_CANARY_PASS_777\n",
    )
    .unwrap();
    fs::write(
        healthy.join("data-mp").join("server_db.sqlite"),
        b"SQLITE_HDR",
    )
    .unwrap();
    fs::write(
        healthy.join("data-mp").join("server_db.sqlite-wal"),
        b"WAL_BYTES",
    )
    .unwrap();

    let out_json = healthy.join("bundle.json");
    let collect_out = Command::new(exe)
        .args([
            "collect",
            "--runtime-dir",
            healthy.to_str().unwrap(),
            "--out",
            out_json.to_str().unwrap(),
        ])
        .output()
        .expect("run americasm-diag collect");
    assert!(
        collect_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&collect_out.stderr)
    );
    let bundle_str = fs::read_to_string(&out_json).unwrap();
    assert!(!bundle_str.contains("CLI_CANARY_PASS_777"));
    assert!(bundle_str.contains(REDACTED_MARKER));
    assert!(bundle_str.contains("server_db.sqlite"));
    assert!(bundle_str.contains("\"wal_present\": true"));

    let analyze_ok = Command::new(exe)
        .args(["analyze", "--runtime-dir", healthy.to_str().unwrap()])
        .output()
        .expect("run americasm-diag analyze healthy");
    assert_eq!(analyze_ok.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&analyze_ok.stdout).contains("HEALTHY"));

    // 2. Inject crash + VQ regression -> analyze MUST exit with code 2!
    fs::write(
        healthy.join("crashes.log"),
        "thread 'main' panicked at crates/larp-hle/src/mp.rs:123: boom\n",
    )
    .unwrap();
    let analyze_bad = Command::new(exe)
        .args([
            "analyze",
            "--runtime-dir",
            healthy.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("run americasm-diag analyze unhealthy");
    assert_eq!(
        analyze_bad.status.code(),
        Some(2),
        "expected exit code 2 on red flags, got {:?}",
        analyze_bad.status.code()
    );
    let bad_stdout = String::from_utf8_lossy(&analyze_bad.stdout);
    assert!(bad_stdout.contains("\"healthy\": false"));
    assert!(bad_stdout.contains("\"category\": \"crash\""));

    let _ = fs::remove_dir_all(&healthy);
}

#[test]
fn sec19_redacts_webhooks_url_auth_cli_flags_inline_colons_multiline_pem_logs_and_home_paths() {
    let root = temp_runtime_dir("sec19_redaction");
    let data_mp = root.join("data-mp");
    fs::create_dir_all(&data_mp).unwrap();

    let c_discord = "123456789012345678/AbCdEfGhIjKlMnOpQrStUvWxYz";
    let c_slack = "T00000000/B00000000/XXXXXXXXXXXXXXXXXXXXXXXX";
    let c_urlpass = "dbuser:Sup3rS3cretPass";
    let c_clitok = "CLI_FLAG_TOKEN_9999";
    let c_cookie = "CTA_SESS_COOKIE_8888";
    let c_inline = "INLINE_HDR_TOK_7777";
    let c_pem_body = "MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQD";
    let c_escaped = r#"ESCAPED_\"SECRET\"_6666"#;

    fs::write(
        data_mp.join("crashes.log"),
        format!(
            "2026-12-08 INFO webhook=https://discord.com/api/webhooks/{c_discord}\n\
             2026-12-08 INFO slack https://hooks.slack.com/services/{c_slack}\n\
             2026-12-08 INFO upstream http://{c_urlpass}@10.0.0.5:8080/db\n\
             2026-12-08 INFO args --api-token {c_clitok} --rcon-password=RCON_CLI_5555\n\
             2026-12-08 WARN Set-Cookie: cta_session={c_cookie}; HttpOnly\n\
             2026-12-08 WARN x-admin-token: {c_inline} path=C:\\Users\\AliceSecret\\AppData\\Local\\Temp\n\
             2026-12-08 INFO panel_token=\"{c_escaped}\" linux=/home/BobSecret/app\n\
             -----BEGIN PRIVATE KEY-----\n\
             {c_pem_body}\n\
             -----END PRIVATE KEY-----\n"
        ),
    )
    .unwrap();

    let bundle = collect_support_bundle(&root).expect("collect bundle");
    let json = bundle.to_json();
    let txt = bundle.to_text();

    for canary in [
        c_discord,
        c_slack,
        "Sup3rS3cretPass",
        c_clitok,
        "RCON_CLI_5555",
        c_cookie,
        c_inline,
        c_pem_body,
        "ESCAPED_",
        "AliceSecret",
        "BobSecret",
    ] {
        assert!(
            !json.contains(canary),
            "JSON bundle leaked '{canary}'!\n{json}"
        );
        assert!(
            !txt.contains(canary),
            "TXT bundle leaked '{canary}'!\n{txt}"
        );
    }
    assert!(txt.contains("C:\\Users\\[REDACTED]\\AppData"));
    assert!(txt.contains("/home/[REDACTED]/app"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn redaction_never_panics_on_multibyte_input() {
    use americasm_diag::redact_line;
    let samples = [
        "abcdefå",
        "ååååååååå",
        "日本語のログ Bearer 日本語",
        "C:\\Users\\Zoë\\AppData é",
        "/home/josé/x \u{1F600}\u{1F600}",
        "token=ñandú; basic ü",
    ];
    for s in samples {
        // Every prefix that lands on a char boundary, plus a trailing multi-byte char.
        for (i, _) in s.char_indices().chain(std::iter::once((s.len(), ' '))) {
            let p = &s[..i];
            let _ = redact_line(p);
            let _ = redact_line(&format!("{p}å"));
            let _ = redact_text(&format!("{p}å\n{p}"));
        }
    }
    assert!(redact_line("C:\\Users\\Zoë\\x").contains(REDACTED_MARKER));
}
