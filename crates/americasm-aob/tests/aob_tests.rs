use americasm_aob::{
    AobError, Pattern, ResolveKind, Signature, SignatureProfile, extract_call_rel32,
    extract_rip_rel32, find_pe_text_section, resolve_all, resolve_signature,
};

fn build_synthetic_pe(text_rva: u32, text_bytes: &[u8]) -> Vec<u8> {
    let header_size = 0x200usize;
    let mut pe = vec![0u8; header_size + text_bytes.len()];
    pe[0..2].copy_from_slice(b"MZ");
    let lfanew: usize = 0x80;
    pe[0x3c..0x40].copy_from_slice(&(lfanew as u32).to_le_bytes());
    pe[lfanew..lfanew + 4].copy_from_slice(b"PE\0\0");
    pe[lfanew + 6..lfanew + 8].copy_from_slice(&1u16.to_le_bytes());
    let opt_size: usize = 0xF0;
    pe[lfanew + 20..lfanew + 22].copy_from_slice(&(opt_size as u16).to_le_bytes());
    let opt_off = lfanew + 24;
    pe[opt_off..opt_off + 2].copy_from_slice(&0x020Bu16.to_le_bytes());

    let sec = opt_off + opt_size;
    pe[sec..sec + 8].copy_from_slice(b".text\0\0\0");
    pe[sec + 8..sec + 12].copy_from_slice(&(text_bytes.len() as u32).to_le_bytes());
    pe[sec + 12..sec + 16].copy_from_slice(&text_rva.to_le_bytes());
    pe[sec + 16..sec + 20].copy_from_slice(&(text_bytes.len() as u32).to_le_bytes());
    pe[sec + 20..sec + 24].copy_from_slice(&(header_size as u32).to_le_bytes());

    pe[header_size..].copy_from_slice(text_bytes);
    pe
}

#[test]
fn pattern_parsing_errors_and_wildcard_matching() {
    assert_eq!(Pattern::parse(""), Err(AobError::EmptyPattern));
    assert_eq!(Pattern::parse("?? ? ??"), Err(AobError::NoAnchorBytes));
    assert!(matches!(
        Pattern::parse("48 ZZ"),
        Err(AobError::InvalidHexToken(_))
    ));

    let pat = Pattern::parse("48 8B 05 ?? ?? ?? ?? 8B 41 0C").unwrap();
    let buf = [
        0x90, 0x90, 0x48, 0x8B, 0x05, 0x11, 0x22, 0x33, 0x44, 0x8B, 0x41, 0x0C, 0xC3,
    ];
    assert_eq!(pat.find_all(&buf), vec![2]);
    assert_eq!(pat.find_unique(&buf, "test"), Ok(2));
}

#[test]
fn parse_tls_safe_wildcards_gs58_rewritten_by_runtimes() {
    let pat =
        Pattern::parse_tls_safe("56 48 83 EC 20 65 48 8B 04 25 58 00 00 00 48 8B 08 C3").unwrap();
    assert!(!pat.mask()[5..14].iter().any(|&m| m));

    let patched_in_memory = [
        0x56, 0x48, 0x83, 0xEC, 0x20, // prologue
        0xE8, 0xAA, 0xBB, 0xCC, 0xDD, 0x90, 0x90, 0x90, 0x90, // rewritten TLS sequence
        0x48, 0x8B, 0x08, 0xC3, // epilogue
    ];
    assert_eq!(pat.find_unique(&patched_in_memory, "tls_fn"), Ok(0));
}

#[test]
fn rip_rel32_and_call_rel32_extraction_positive_and_negative() {
    let mut code = [0x48, 0x8B, 0x05, 0, 0, 0, 0];
    code[3..7].copy_from_slice(&0x1000i32.to_le_bytes());
    assert_eq!(extract_rip_rel32(&code, 0x2000, 3, 7), Some(0x3007));

    let mut call = [0xE8, 0, 0, 0, 0];
    call[1..5].copy_from_slice(&(-0x200i32).to_le_bytes());
    assert_eq!(extract_call_rel32(&call, 0x5000, 0), Some(0x4E05));

    let sig = Signature::new(
        "call_test",
        "E8 ?? ?? ?? ??",
        ResolveKind::CallRel32 { call_offset: 0 },
    );
    assert_eq!(resolve_signature(&call, 0x5000, &sig), Ok(0x4E05));
}

#[test]
fn toml_profile_parses_and_resolves_against_synthetic_pe() {
    let mut text = vec![0xCCu8; 4096];
    // Offset 0x40: synthetic tick call site (`48 83 EC 28 E8 <+0x100> 48 83 C4 28 C3`)
    let tick_seq: [u8; 14] = [
        0x48, 0x83, 0xEC, 0x28, 0xE8, 0x00, 0x01, 0x00, 0x00, 0x48, 0x83, 0xC4, 0x28, 0xC3,
    ];
    text[0x40..0x40 + tick_seq.len()].copy_from_slice(&tick_seq);

    // Offset 0x200: synthetic RIP-relative load (`48 8B 05 <+0x3000> 48 85 C0 C3`)
    let mut rip_seq = [0x48, 0x8B, 0x05, 0, 0, 0, 0, 0x48, 0x85, 0xC0, 0xC3];
    rip_seq[3..7].copy_from_slice(&0x3000i32.to_le_bytes());
    text[0x200..0x200 + rip_seq.len()].copy_from_slice(&rip_seq);

    let pe = build_synthetic_pe(0x1000, &text);
    let (sec, rva) = find_pe_text_section(&pe).expect(".text section");
    assert_eq!(rva, 0x1000);
    assert_eq!(sec.len(), 4096);

    let toml = r#"
[profile]
name = "synthetic-host"
min_image_size = 67108864
deny_hashes = [0x11112222, 0x33334444]

[[signatures]]
name = "script_tick_call_site"
pattern = "48 83 EC 28 E8 ?? ?? ?? ?? 48 83 C4 28 C3"
resolve = "direct"
offset = 4

[[signatures]]
name = "tick_callee"
pattern = "48 83 EC 28 E8 ?? ?? ?? ?? 48 83 C4 28 C3"
resolve = "call_rel32"
call_offset = 4

[[signatures]]
name = "global_state"
pattern = "48 8B 05 ?? ?? ?? ?? 48 85 C0 C3"
resolve = "rip_rel32"
disp_offset = 3
instr_end_offset = 7
"#;

    let profile = SignatureProfile::from_toml_str(toml).expect("parse TOML profile");
    assert_eq!(profile.name, "synthetic-host");
    assert_eq!(profile.min_image_size, Some(67_108_864));
    assert_eq!(profile.deny_hashes, vec![0x1111_2222, 0x3333_4444]);

    let resolved = profile
        .resolve_in_pe(&pe)
        .expect("resolve all synthetic signatures");
    assert_eq!(resolved.get("script_tick_call_site"), Some(&0x1044));
    assert_eq!(resolved.get("tick_callee"), Some(&0x1149));
    assert_eq!(resolved.get("global_state"), Some(&0x4207));

    // File load path + missing file error check.
    let tmp = std::env::temp_dir().join("americasm-aob-synthetic-profile.toml");
    std::fs::write(&tmp, toml).expect("write temp profile");
    let loaded = SignatureProfile::from_toml_file(&tmp).expect("load TOML profile file");
    assert_eq!(loaded, profile);
    let _ = std::fs::remove_file(&tmp);

    let missing = SignatureProfile::from_toml_file(&tmp);
    assert!(matches!(missing, Err(AobError::Io(_))));
}

#[test]
fn parallel_tiled_scan_resolves_large_synthetic_section() {
    let mut section = vec![0x90u8; 2 * 1024 * 1024];
    let p1 = [0x41, 0x57, 0x41, 0x56, 0x53, 0x48, 0x83, 0xEC, 0x30, 0xC3];
    let p2 = [0x48, 0x89, 0x5C, 0x24, 0x08, 0x57, 0x48, 0x83, 0xEC, 0x40];
    section[0x12_3456..0x12_3456 + p1.len()].copy_from_slice(&p1);
    section[0x1A_BCDE..0x1A_BCDE + p2.len()].copy_from_slice(&p2);

    let sigs = vec![
        Signature::new(
            "fn_alpha",
            "41 57 41 56 53 48 83 EC 30 C3",
            ResolveKind::Direct { offset: 0 },
        ),
        Signature::new(
            "fn_beta",
            "48 89 5C 24 08 57 48 83 EC 40",
            ResolveKind::Direct { offset: 0 },
        ),
    ];

    let resolved = resolve_all(&section, 0x1000, &sigs).expect("parallel tiled scan");
    assert_eq!(
        resolved,
        vec![
            ("fn_alpha".to_owned(), 0x12_4456),
            ("fn_beta".to_owned(), 0x1A_CCDE),
        ]
    );
}

#[test]
fn workspace_cta_signatures_toml_parses_cleanly() {
    let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let toml_path = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .join("americasm-signatures.toml");
    let profile = SignatureProfile::from_toml_file(&toml_path)
        .expect("root americasm-signatures.toml must parse cleanly");
    assert!(
        profile.signatures.len() >= 56,
        "expected at least 56 signatures in root americasm-signatures.toml, got {}",
        profile.signatures.len()
    );
    let mut names = std::collections::BTreeSet::new();
    for sig in &profile.signatures {
        assert!(
            names.insert(sig.name.clone()),
            "duplicate signature name: {}",
            sig.name
        );
        let pat = Pattern::parse_tls_safe(&sig.pattern).expect("pattern must parse");
        assert!(!pat.is_empty());
    }
    assert!(names.contains("script_tick_call_site"));
    assert!(names.contains("create_thread"));
}
