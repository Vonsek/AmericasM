#![forbid(unsafe_code)]

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use americasm_aob::SignatureProfile;
use americasm_cli::{
    DEFAULT_DEV_POLL_INTERVAL_MS, DevWatchConfig, DirectorySnapshot, TemplateKind, check_assets,
    generate_docs, run_dev_watch, run_resource_tests, scaffold_resource, validate_path,
    verify_profile_against_pe_bytes, wait_for_directory_change,
};

fn unique_tmp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    std::env::temp_dir().join(format!("americasm_cli_test_{tag}_{nanos}"))
}

fn workspace_resources_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("tools/")
        .parent()
        .expect("workspace root")
        .join("resources")
}

/// Builds a minimal valid PE64 image with a single `.text` section at RVA `0x1000`.
fn build_minimal_pe64(text_bytes: &[u8]) -> Vec<u8> {
    let raw_size = text_bytes.len().max(0x200).next_multiple_of(0x200);
    let mut pe = vec![0u8; 0x400 + raw_size];
    // DOS header
    pe[0..2].copy_from_slice(b"MZ");
    let pe_off: u32 = 0x80;
    pe[0x3C..0x40].copy_from_slice(&pe_off.to_le_bytes());

    let o = pe_off as usize;
    pe[o..o + 4].copy_from_slice(b"PE\0\0");
    // COFF header (20 bytes)
    pe[o + 4..o + 6].copy_from_slice(&0x8664u16.to_le_bytes()); // Machine = AMD64
    pe[o + 6..o + 8].copy_from_slice(&1u16.to_le_bytes()); // NumberOfSections = 1
    let opt_size: u16 = 0xF0;
    pe[o + 20..o + 22].copy_from_slice(&opt_size.to_le_bytes());
    pe[o + 22..o + 24].copy_from_slice(&0x0022u16.to_le_bytes());

    // Optional header (PE32+ magic = 0x20B)
    let opt = o + 24;
    pe[opt..opt + 2].copy_from_slice(&0x020Bu16.to_le_bytes());
    let size_of_image = (0x1000 + raw_size) as u32;
    pe[opt + 56..opt + 60].copy_from_slice(&size_of_image.to_le_bytes());

    // Section header #0: ".text"
    let sec = opt + opt_size as usize;
    pe[sec..sec + 5].copy_from_slice(b".text");
    pe[sec + 8..sec + 12].copy_from_slice(&(text_bytes.len() as u32).to_le_bytes()); // VirtualSize
    pe[sec + 12..sec + 16].copy_from_slice(&0x1000u32.to_le_bytes()); // VirtualAddress
    pe[sec + 16..sec + 20].copy_from_slice(&(raw_size as u32).to_le_bytes()); // SizeOfRawData
    pe[sec + 20..sec + 24].copy_from_slice(&0x400u32.to_le_bytes()); // PointerToRawData
    pe[sec + 36..sec + 40].copy_from_slice(&0x6000_0020u32.to_le_bytes()); // CODE|EXEC|READ

    pe[0x400..0x400 + text_bytes.len()].copy_from_slice(text_bytes);
    pe
}

#[test]
fn scaffold_validate_and_test_all_three_templates() {
    let tmp = unique_tmp_dir("templates");
    fs::create_dir_all(&tmp).expect("mkdir");
    let bundled_resources = workspace_resources_dir();

    for (name, tpl) in [
        ("v2-basic-demo", TemplateKind::Basic),
        ("v2-nui-demo", TemplateKind::Nui),
        ("v2-police-job", TemplateKind::RpJob),
    ] {
        let scaffold = scaffold_resource(name, tpl, &tmp).expect("scaffold");
        assert!(scaffold.root_dir.join("resource.toml").is_file());

        let val = validate_path(&scaffold.root_dir, Some(&bundled_resources)).expect("validate");
        assert!(
            val.is_ok(),
            "template '{}' validation errors: {:?}",
            tpl.as_str(),
            val.errors
        );

        let test_rep =
            run_resource_tests(&scaffold.root_dir, Some(&bundled_resources)).expect("headless test");
        assert_eq!(test_rep.target_resource, name);
        assert!(test_rep.loaded_resources.iter().any(|r| r == "americasm-lib"));
        assert_eq!(test_rep.test_files_executed, 1);
        assert_eq!(test_rep.server_leaked_handles, 0);
        assert_eq!(test_rep.client_leaked_handles, 0);
        assert!(test_rep.quarantined_resources.is_empty());
    }

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn validate_flags_gradients_by_owner_and_rejects_csp_violations() {
    let tmp = unique_tmp_dir("lint");
    fs::create_dir_all(&tmp).expect("mkdir");
    let bundled_resources = workspace_resources_dir();
    let gradient_css = ".panel { background: linear-gradient(90deg, #000, #fff); }\n";

    // A server owner's resource: the gradient is fine (no error, no warning), the inline script
    // still fails.
    let scaffold = scaffold_resource("bad-nui-demo", TemplateKind::Nui, &tmp).expect("scaffold");
    fs::write(scaffold.root_dir.join("ui/style.css"), gradient_css).expect("write css");
    fs::write(
        scaffold.root_dir.join("ui/index.html"),
        "<!DOCTYPE html><html><body><script>alert(1)</script></body></html>",
    )
    .expect("write html");

    let val = validate_path(&scaffold.root_dir, Some(&bundled_resources)).expect("validate");
    assert!(!val.is_ok(), "must fail on the inline script");
    assert!(
        val.errors.iter().any(|e| e.contains("NUI CSP violation")),
        "expected NUI CSP violation, got {:?}",
        val.errors
    );
    assert!(
        !val.errors.iter().any(|e| e.contains("Design #2 CSS violation")),
        "third-party gradients must not be errors, got {:?}",
        val.errors
    );
    assert!(
        !val.warnings.iter().any(|w| w.to_ascii_lowercase().contains("gradient")),
        "third-party gradients must not be warned about, got {:?}",
        val.warnings
    );

    // AmericasM's own resources keep the flat style: the gradient is an error.
    let own = scaffold_resource("americasm-bad-nui", TemplateKind::Nui, &tmp).expect("scaffold");
    fs::write(own.root_dir.join("ui/style.css"), gradient_css).expect("write css");
    let val = validate_path(&own.root_dir, Some(&bundled_resources)).expect("validate");
    assert!(
        val.errors.iter().any(|e| e.contains("Design #2 CSS violation")),
        "expected Design #2 CSS violation, got {:?}",
        val.errors
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn validate_all_bundled_americasm_resources() {
    let bundled_resources = workspace_resources_dir();
    let val = validate_path(&bundled_resources, None).expect("validate bundled resources");
    assert!(
        val.is_ok(),
        "bundled resources validation errors: {:?}",
        val.errors
    );
    assert!(
        val.resources_checked >= 19,
        "expected at least 19 bundled resources, checked {}",
        val.resources_checked
    );
}

#[test]
fn docgen_scans_bundled_americasm_lib_exports() {
    let tmp = unique_tmp_dir("docgen");
    let bundled_resources = workspace_resources_dir();
    let report = generate_docs(&tmp, Some(&bundled_resources)).expect("docgen");
    assert!(report.resource_count >= 1);
    assert!(report.export_count >= 1);
    let lua = fs::read_to_string(tmp.join("americasm_natives.lua")).expect("read lua");
    assert!(lua.contains("AmericasmExports_americasm_lib"));
    assert!(lua.contains("function AwaitServerCallback"));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn sig_verify_reports_unique_and_missing_signatures_in_pe() {
    let mut text = vec![0x90u8; 0x100];
    // Unique signature at offset 0x20 (RVA 0x1020)
    text[0x20..0x28].copy_from_slice(&[0x48, 0x89, 0x5C, 0x24, 0x08, 0x57, 0x48, 0x83]);
    // Ambiguous signature at offsets 0x50 and 0x80
    text[0x50..0x54].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    text[0x80..0x84].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    let pe = build_minimal_pe64(&text);

    let ok_profile = SignatureProfile::from_toml_str(
        r#"
[profile]
name = "unit-ok"

[[signatures]]
name = "unique_fn"
pattern = "48 89 5C 24 08 57 48 83"
resolve = "direct"
offset = 0
"#,
    )
    .expect("parse ok profile");
    let ok_rep = verify_profile_against_pe_bytes(&ok_profile, &pe).expect("verify ok");
    assert!(ok_rep.all_passed());
    assert_eq!(ok_rep.outcomes[0].status, Ok(0x1020));

    let mixed_profile = SignatureProfile::from_toml_str(
        r#"
[profile]
name = "unit-mixed"

[[signatures]]
name = "unique_fn"
pattern = "48 89 5C 24 08 57 48 83"
resolve = "direct"

[[signatures]]
name = "missing_fn"
pattern = "11 22 33 44 55 66"
resolve = "direct"

[[signatures]]
name = "ambiguous_fn"
pattern = "DE AD BE EF"
resolve = "direct"
"#,
    )
    .expect("parse mixed profile");
    let mixed_rep = verify_profile_against_pe_bytes(&mixed_profile, &pe).expect("verify mixed");
    assert!(!mixed_rep.all_passed());
    assert_eq!(mixed_rep.passed_count(), 1);
    assert_eq!(mixed_rep.failed_count(), 2);
    assert!(mixed_rep.outcomes[1].status.as_ref().unwrap_err().contains("NOT_FOUND"));
    assert!(mixed_rep.outcomes[2].status.as_ref().unwrap_err().contains("AMBIGUOUS"));
}

/// Builds a minimal valid 128-byte DDS header (either FourCC BC1/DXT1 or 32-bit uncompressed).
fn build_minimal_dds(width: u32, height: u32, mip_count: u32, fourcc: Option<&[u8; 4]>) -> Vec<u8> {
    let mut buf = vec![0u8; 128];
    buf[0..4].copy_from_slice(b"DDS ");
    buf[4..8].copy_from_slice(&124u32.to_le_bytes()); // dwSize
    buf[12..16].copy_from_slice(&height.to_le_bytes());
    buf[16..20].copy_from_slice(&width.to_le_bytes());
    buf[28..32].copy_from_slice(&mip_count.to_le_bytes());
    buf[76..80].copy_from_slice(&32u32.to_le_bytes()); // DDS_PIXELFORMAT.dwSize
    if let Some(fcc) = fourcc {
        buf[80..84].copy_from_slice(&0x4u32.to_le_bytes()); // DDPF_FOURCC
        buf[84..88].copy_from_slice(fcc);
    } else {
        buf[80..84].copy_from_slice(&0x40u32.to_le_bytes()); // DDPF_RGB
        buf[88..92].copy_from_slice(&32u32.to_le_bytes()); // 32 bpp RGBA
    }
    // The validator checks that the pixel payload is really there (audit vfs-dds-vram-01), so
    // append it for every mip level: 8-byte 4x4 blocks for DXT1, 4 bytes per pixel for RGBA.
    let (mut w, mut h, mut payload) = (width as usize, height as usize, 0usize);
    for _ in 0..mip_count.max(1) {
        payload += if fourcc.is_some() { w.div_ceil(4) * h.div_ceil(4) * 8 } else { w * h * 4 };
        (w, h) = ((w / 2).max(1), (h / 2).max(1));
    }
    buf.resize(128 + payload, 0);
    buf
}

/// Builds a minimal valid 44-byte PCM WAV header (`RIFF....WAVE`, `fmt `, `data`).
fn build_minimal_wav() -> Vec<u8> {
    let mut buf = vec![0u8; 44];
    buf[0..4].copy_from_slice(b"RIFF");
    buf[4..8].copy_from_slice(&36u32.to_le_bytes());
    buf[8..12].copy_from_slice(b"WAVE");
    buf[12..16].copy_from_slice(b"fmt ");
    buf[16..20].copy_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    buf[20..22].copy_from_slice(&1u16.to_le_bytes()); // audio_format = PCM
    buf[22..24].copy_from_slice(&2u16.to_le_bytes()); // stereo
    buf[24..28].copy_from_slice(&44_100u32.to_le_bytes()); // 44.1 kHz
    buf[28..32].copy_from_slice(&(44_100u32 * 4).to_le_bytes()); // byte rate
    buf[32..34].copy_from_slice(&4u16.to_le_bytes()); // block align
    buf[34..36].copy_from_slice(&16u16.to_le_bytes()); // 16-bit
    buf[36..40].copy_from_slice(b"data");
    buf[40..44].copy_from_slice(&0u32.to_le_bytes());
    buf
}

#[test]
fn asset_check_validates_dds_wav_rejects_pe_smuggling_and_vram_overflow() {
    let tmp = unique_tmp_dir("asset_check");
    let valid_dir = tmp.join("valid_stream");
    fs::create_dir_all(&valid_dir).expect("mkdir valid");

    // 1. Valid BC1 DDS (512x512, 1 mip = 128 KiB) + valid WAV
    fs::write(
        valid_dir.join("crate_diffuse.dds"),
        build_minimal_dds(512, 512, 1, Some(b"DXT1")),
    )
    .expect("write dds");
    fs::write(valid_dir.join("siren.wav"), build_minimal_wav()).expect("write wav");

    let ok_rep = check_assets(&valid_dir, Some(64)).expect("check valid assets");
    assert!(ok_rep.all_passed(), "expected all valid assets to pass: {:?}", ok_rep.outcomes);
    assert_eq!(ok_rep.passed_count(), 2);
    assert_eq!(ok_rep.failed_count(), 0);
    assert_eq!(ok_rep.total_vram_bytes, 131_072); // 512x512 BC1 = (128*128)*8 bytes
    let js = ok_rep.to_json();
    assert!(js.contains("\"passed\":2,\"failed\":0"), "{js}");
    assert!(js.contains("\"total_vram_bytes\":131072"), "{js}");

    // 2. Smuggled PE-as-DDS must fail!
    let smuggle_dir = tmp.join("smuggle_stream");
    fs::create_dir_all(&smuggle_dir).expect("mkdir smuggle");
    fs::write(smuggle_dir.join("fake_tex.dds"), build_minimal_pe64(&[0x90; 64]))
        .expect("write pe-as-dds");
    let smuggle_rep = check_assets(&smuggle_dir, Some(64)).expect("check smuggle");
    assert!(!smuggle_rep.all_passed(), "PE-as-DDS must be rejected");
    assert_eq!(smuggle_rep.failed_count(), 1);
    assert!(
        smuggle_rep.outcomes[0]
            .status
            .as_ref()
            .unwrap_err()
            .contains("MZ/PE"),
        "expected MZ/PE rejection, got {:?}",
        smuggle_rep.outcomes[0].status
    );

    // 3. VRAM budget overflow: two 2048x2048 32-bit RGBA DDS (16 MiB each = 32 MiB) vs 20 MiB cap
    let vram_dir = tmp.join("vram_stream");
    fs::create_dir_all(&vram_dir).expect("mkdir vram");
    let tex_16mb = build_minimal_dds(2048, 2048, 1, None);
    fs::write(vram_dir.join("a_albedo.dds"), &tex_16mb).expect("write tex A");
    fs::write(vram_dir.join("b_albedo.dds"), &tex_16mb).expect("write tex B");

    let vram_rep = check_assets(&vram_dir, Some(20)).expect("check vram overflow");
    assert!(!vram_rep.all_passed(), "cumulative 32 MiB must exceed 20 MiB budget");
    assert_eq!(vram_rep.passed_count(), 1);
    assert_eq!(vram_rep.failed_count(), 1);
    assert!(
        vram_rep.outcomes[1]
            .status
            .as_ref()
            .unwrap_err()
            .contains("VRAM footprint"),
        "expected VRAM budget error, got {:?}",
        vram_rep.outcomes[1].status
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn dev_once_triggers_hot_reload_http_and_watcher_detects_edit_quickly() {
    let tmp = unique_tmp_dir("dev_watch");
    fs::create_dir_all(&tmp).expect("mkdir");
    let scaffold = scaffold_resource("hot-reload-demo", TemplateKind::Basic, &tmp).expect("scaffold");
    let token_path = tmp.join("admin_token.txt");
    fs::write(&token_path, "super-secret-v3-token\n").expect("write token");

    // 1. Mock loopback Admin REST server verifying POST /v1/resource/restart
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local_addr");
    let server_handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).expect("read req");
        let req = String::from_utf8_lossy(&buf[..n]).into_owned();
        let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
        stream.write_all(resp.as_bytes()).expect("write resp");
        req
    });

    let cfg = DevWatchConfig {
        resource_dir: scaffold.root_dir.clone(),
        server_url: format!("http://{addr}"),
        token_file: token_path,
        poll_interval_ms: DEFAULT_DEV_POLL_INTERVAL_MS,
        once: true,
    };
    let report = run_dev_watch(&cfg).expect("dev --once");
    assert_eq!(report.resource_name, "hot-reload-demo");
    assert_eq!(report.restarts_triggered, 1);
    assert_eq!(report.last_status_code, 200);
    assert_eq!(report.last_response_body, "{\"ok\":true}");

    let received_req = server_handle.join().expect("server thread");
    assert!(received_req.starts_with("POST /v1/resource/restart HTTP/1.1"));
    assert!(received_req.contains("Authorization: Bearer super-secret-v3-token"));
    assert!(received_req.contains("{\"resource\":\"hot-reload-demo\"}"));

    // 2. Verify BLAKE3/mtime watcher detects a local edit quickly
    let mut baseline = DirectorySnapshot::capture(&scaffold.root_dir).expect("baseline");
    let target_file = scaffold.root_dir.join("server/main.lua");
    let writer_file = target_file.clone();
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        let mut content = fs::read_to_string(&writer_file).expect("read lua");
        content.push_str("\n-- hot edit\n");
        fs::write(&writer_file, content).expect("write lua");
    });

    let detected = wait_for_directory_change(
        &scaffold.root_dir,
        &mut baseline,
        Duration::from_millis(25),
        Duration::from_millis(3000),
    )
    .expect("wait change");
    writer.join().expect("writer");

    let (changed, elapsed) = detected.expect("change must be detected");
    assert!(
        changed.iter().any(|p| p == "server/main.lua"),
        "expected server/main.lua in changed list: {changed:?}"
    );
    // The watcher polls every 25ms; the budget leaves room for shared CI runners (macOS has
    // missed 150ms and 400ms by a few ms), while still catching a watcher that stops polling.
    assert!(
        elapsed < Duration::from_millis(2000),
        "expected <2s detection latency, took {:?}",
        elapsed
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn scaffold_ts_template_compiles_and_runs_without_any_install() {
    let tmp = unique_tmp_dir("ts_template");
    fs::create_dir_all(&tmp).expect("mkdir");
    let bundled_resources = workspace_resources_dir();

    let scaffold = scaffold_resource("v3-ts-demo", TemplateKind::Ts, &tmp).expect("scaffold ts");
    assert!(scaffold.root_dir.join("resource.toml").is_file());
    // Nothing to install: no package.json, and the editor files are there already.
    assert!(!scaffold.root_dir.join("package.json").exists());
    assert!(scaffold.root_dir.join("server/main.ts").is_file());
    assert!(scaffold.root_dir.join("client/main.ts").is_file());
    assert!(scaffold.root_dir.join("shared/config.ts").is_file());
    let tsconfig = fs::read_to_string(scaffold.root_dir.join("server/tsconfig.json"))
        .expect("read tsconfig");
    assert!(tsconfig.contains(".americasm/types/server.d.ts"), "{tsconfig}");
    assert!(tsconfig.contains(".americasm/types/lib.d.ts"), "{tsconfig}");

    let val = validate_path(&scaffold.root_dir, Some(&bundled_resources)).expect("validate ts");
    assert!(val.is_ok(), "ts template validation errors: {:?}", val.errors);

    let test_rep =
        run_resource_tests(&scaffold.root_dir, Some(&bundled_resources)).expect("test ts");
    assert_eq!(test_rep.target_resource, "v3-ts-demo");
    assert_eq!(test_rep.server_leaked_handles, 0);
    assert_eq!(test_rep.client_leaked_handles, 0);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn validate_json_reports_errors_and_exit_code() {
    let tmp = unique_tmp_dir("validate_json");
    fs::create_dir_all(&tmp).expect("mkdir");
    let res = scaffold_resource("json-bad-nui", TemplateKind::Nui, &tmp).expect("scaffold");
    fs::write(
        res.root_dir.join("ui/index.html"),
        "<!DOCTYPE html><html><body><script>alert(1)</script></body></html>",
    )
    .expect("write html");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_americasm-cli"))
        .arg("validate")
        .arg(&res.root_dir)
        .arg("--resources-dir")
        .arg(workspace_resources_dir())
        .arg("--json")
        .output()
        .expect("run");
    assert_eq!(out.status.code(), Some(1));
    let s = String::from_utf8(out.stdout).expect("utf8");
    assert!(s.starts_with('{') && s.trim_end().ends_with('}'), "{s}");
    assert!(s.contains("\"ok\":false"), "{s}");
    assert!(s.contains("\"resources_checked\":1"), "{s}");
    assert!(s.contains("NUI CSP violation"), "{s}");
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn qb_client_get_player_data_works_with_compat_fivem_shared_imports() {
    let tmp = unique_tmp_dir("qb_client_compat_fivem");
    let res_dir = tmp.join("qb-client-probe");
    fs::create_dir_all(res_dir.join("tests")).expect("mkdir tests");

    fs::write(
        res_dir.join("resource.toml"),
        r#"[resource]
api_version = 2
name = "qb-client-probe"
version = "1.0.0"
dependencies = ["americasm-compat-fivem", "americasm-compat-framework"]

[imports]
shared = [
    "@americasm-compat-fivem/shared/compat.lua",
    "@americasm-compat-framework/shared/framework.lua",
    "@americasm-compat-fivem/shared/cfxlua.lua",
]
server = [
    "@americasm-compat-fivem/server/compat.lua",
    "@americasm-compat-fivem/server/install.lua",
]
client = [
    "@americasm-compat-fivem/client/compat.lua",
    "@americasm-compat-fivem/client/natives_named.lua",
    "@americasm-compat-fivem/client/install.lua",
]

[scripts]
server = ["server.lua"]
client = ["client.lua"]
"#,
    )
    .expect("write resource.toml");

    fs::write(
        res_dir.join("server.lua"),
        r#"local QBCore = exports['qb-core']:GetCoreObject()
exports('probeServer', function()
    return {
        isServer = AmFramework.IS_SERVER,
        compatIsServer = Compat.IS_SERVER,
        hasGetPlayer = type(QBCore.Functions.GetPlayer) == 'function',
        hasCreateCallback = type(QBCore.Functions.CreateCallback) == 'function',
        hasClientGetPlayerData = QBCore.Functions.GetPlayerData ~= nil,
    }
end)
"#,
    )
    .expect("write server.lua");

    fs::write(
        res_dir.join("client.lua"),
        r#"local QBCore = exports['qb-core']:GetCoreObject()
local initial = QBCore.Functions.GetPlayerData()
local loadedName = nil

RegisterNetEvent('QBCore:Client:OnPlayerLoaded', function()
    local pd = QBCore.Functions.GetPlayerData()
    loadedName = pd and pd.name or nil
end)

exports('probeClient', function()
    local cbName = nil
    local ret = QBCore.Functions.GetPlayerData(function(d)
        cbName = d and d.name or nil
    end)
    return {
        isServer = AmFramework.IS_SERVER,
        compatIsServer = Compat.IS_SERVER,
        hasGetPlayerData = type(QBCore.Functions.GetPlayerData) == 'function',
        hasServerGetPlayer = QBCore.Functions.GetPlayer ~= nil,
        hasEsxGetPlayerData = type(ESX.GetPlayerData) == 'function',
        initialIsTable = type(initial) == 'table',
        initialEmpty = type(initial) == 'table' and next(initial) == nil,
        loadedName = loadedName,
        cbName = cbName,
        currentName = ret and ret.name or nil,
    }
end)
"#,
    )
    .expect("write client.lua");

    fs::write(
        res_dir.join("tests/probe.test.lua"),
        r#"local srv = Test.callServerExport("qb-client-probe", "probeServer")
Test.assertEq(srv.isServer, true, "server AmFramework.IS_SERVER must be true")
Test.assertEq(srv.compatIsServer, true, "server Compat.IS_SERVER must be true")
Test.assertEq(srv.hasGetPlayer, true, "server QBCore.Functions.GetPlayer exists")
Test.assertEq(srv.hasCreateCallback, true, "server QBCore.Functions.CreateCallback exists")
Test.assertEq(srv.hasClientGetPlayerData, false, "server must not define client GetPlayerData")

local before = Test.callClientExport("qb-client-probe", "probeClient")
Test.assertEq(before.isServer, false, "client AmFramework.IS_SERVER must be false")
Test.assertEq(before.compatIsServer, false, "client Compat.IS_SERVER must be false")
Test.assertEq(before.hasGetPlayerData, true, "client QBCore.Functions.GetPlayerData exists")
Test.assertEq(before.hasServerGetPlayer, false, "client must not define server GetPlayer")
Test.assertEq(before.hasEsxGetPlayerData, true, "client ESX.GetPlayerData exists")
Test.assertEq(before.initialIsTable, true, "initial GetPlayerData returns table")
Test.assertEq(before.initialEmpty, true, "initial GetPlayerData is empty before player connects")

Test.connectPlayer(1, "Player 1")
Test.advanceTicks(2)

local after = Test.callClientExport("qb-client-probe", "probeClient")
Test.assertEq(after.currentName, "Player 1", "client GetPlayerData returns connected player")
Test.assertEq(after.cbName, "Player 1", "client GetPlayerData(cb) passes connected player")
Test.assertEq(after.loadedName, "Player 1", "QBCore:Client:OnPlayerLoaded sees populated player data")
"#,
    )
    .expect("write probe.test.lua");

    let bundled_resources = workspace_resources_dir();
    let rep = run_resource_tests(&res_dir, Some(&bundled_resources))
        .expect("qb client compat test should pass");
    assert_eq!(rep.server_leaked_handles, 0);
    assert_eq!(rep.client_leaked_handles, 0);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn import_fivem_and_boot_esx_lib_wrapper_and_ui_menu_resource() {
    let tmp = unique_tmp_dir("esx_p1_e2e");
    let res_dir = tmp.join("esx_p1_demo");
    fs::create_dir_all(res_dir.join("client")).expect("mkdir client");
    fs::create_dir_all(res_dir.join("server")).expect("mkdir server");
    fs::create_dir_all(res_dir.join("locales")).expect("mkdir locales");
    fs::create_dir_all(res_dir.join("tests")).expect("mkdir tests");
    fs::create_dir_all(res_dir.join("html")).expect("mkdir html");

    fs::write(
        res_dir.join("fxmanifest.lua"),
        r#"
fx_version 'cerulean'
game 'gta5'
lua54 'yes'
shared_script '@esx_lib/imports.lua'
server_scripts {
    '@esx_lib/imports/catalog/bootstrap.lua',
    'server/main.lua',
}
client_scripts {
    '@es_extended/imports.lua',
    '@es_extended/client/modules/wrapper.lua',
    'client/main.lua',
}
ui_page 'html/ui.html'
files {
    'locales/en.json',
    'html/ui.html',
}
dependency 'es_extended'
"#,
    )
    .expect("write fxmanifest");
    fs::write(res_dir.join("html/ui.html"), "<!doctype html><html></html>").expect("write html");
    fs::write(res_dir.join("locales/en.json"), "{\"menu_title\":\"Demo\"}").expect("write json");
    fs::write(
        res_dir.join("server/main.lua"),
        r#"
assert(ESXCatalog.awaitReady() == true)
assert(ESXCatalog.isReady() == true)
local limiter = xLib.rateLimiter({ capacity = 2, refill = 1, interval = 1000 })
xLib.callback.registerCompat("esx_p1_demo:echo", function(src, cb, v)
    cb(true, tostring(v))
end)
exports("testServer", function()
    local ok1 = limiter:consume("p1")
    local ok2 = limiter:consume("p1")
    local ok3 = limiter:consume("p1")
    local raw = LoadResourceFile(GetCurrentResourceName(), "locales/en.json")
    return ok1 == true and ok2 == true and ok3 == false and xLib.isEnhanced() == false and type(raw) == "string" and raw:find("Demo") ~= nil
end)
"#,
    )
    .expect("write server");
    fs::write(
        res_dir.join("client/main.lua"),
        r#"
local openedCalls, closedCalls = 0, 0
ESX.UI.Menu.RegisterType("dialog", function() openedCalls = openedCalls + 1 end, function() closedCalls = closedCalls + 1 end)
xLib.nui.register("ready", function() return xLib.nui.ok({ ready = true }) end)
exports("testClient", function()
    local theme = xLib.colors.getESXTheme()
    local m = ESX.UI.Menu.Open("dialog", GetCurrentResourceName(), "amount", { title = "Qty" })
    local got = ESX.UI.Menu.GetOpened("dialog", GetCurrentResourceName(), "amount")
    ESX.UI.Menu.CloseAll()
    local raw = LoadResourceFile(GetCurrentResourceName(), "locales/en.json")
    return m ~= nil
        and got == m
        and openedCalls == 1
        and closedCalls == 1
        and ESX.UI.Menu.GetOpened("dialog", GetCurrentResourceName(), "amount") == nil
        and ESX.Math.Round(1.6) == 2
        and ESX.Math.Trim(" ok ") == "ok"
        and type(theme.primaryColor) == "string"
        and type(raw) == "string" and raw:find("Demo") ~= nil
end)
"#,
    )
    .expect("write client");
    fs::write(
        res_dir.join("tests/esx_p1.test.lua"),
        r#"
Test.assertEq(Test.callServerExport("esx_p1_demo", "testServer"), true, "server xLib/ESXCatalog/LoadResourceFile")
Test.assertEq(Test.callClientExport("esx_p1_demo", "testClient"), true, "client ESX.UI.Menu/xLib/wrapper/LoadResourceFile")
"#,
    )
    .expect("write test");

    let report = americasm_cli::import_fivem(&res_dir, false, false).expect("import-fivem");
    assert_eq!(report.converted(), 1, "{report:?}");
    assert_eq!(report.failed(), 0, "{report:?}");

    let bundled_resources = workspace_resources_dir();
    let val = validate_path(&res_dir, Some(&bundled_resources)).expect("validate");
    assert!(val.is_ok(), "validation errors: {:?}", val.errors);

    let test_rep = run_resource_tests(&res_dir, Some(&bundled_resources)).expect("run_resource_tests");
    assert_eq!(test_rep.test_files_executed, 1);
    assert_eq!(test_rep.server_leaked_handles, 0);
    assert_eq!(test_rep.client_leaked_handles, 0);
    assert!(test_rep.quarantined_resources.is_empty());

    let _ = fs::remove_dir_all(&tmp);
}
