#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use americasm_aob::SignatureProfile;
use americasm_cli::{
    TemplateKind, generate_docs, run_resource_tests, scaffold_resource, validate_path,
    verify_profile_against_pe_bytes,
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
fn validate_rejects_css_gradient_and_csp_violations() {
    let tmp = unique_tmp_dir("lint");
    fs::create_dir_all(&tmp).expect("mkdir");
    let bundled_resources = workspace_resources_dir();

    let scaffold = scaffold_resource("bad-nui-demo", TemplateKind::Nui, &tmp).expect("scaffold");
    // Inject forbidden CSS gradient + inline script CSP violation.
    fs::write(
        scaffold.root_dir.join("ui/style.css"),
        ".panel { background: linear-gradient(90deg, #000, #fff); }\n",
    )
    .expect("write css");
    fs::write(
        scaffold.root_dir.join("ui/index.html"),
        "<!DOCTYPE html><html><body><script>alert(1)</script></body></html>",
    )
    .expect("write html");

    let val = validate_path(&scaffold.root_dir, Some(&bundled_resources)).expect("validate");
    assert!(!val.is_ok(), "must fail on CSS gradient and inline script");
    assert!(
        val.errors.iter().any(|e| e.contains("Design #2 CSS violation")),
        "expected Design #2 CSS violation, got {:?}",
        val.errors
    );
    assert!(
        val.errors.iter().any(|e| e.contains("NUI CSP violation")),
        "expected NUI CSP violation, got {:?}",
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
