//! Track V3.3 — VFS v2 Safe Asset Header & VRAM Budget Validator tests.

use americasm_vfs::{
    AssetBudgetConfig, AssetValidationError, AudioHeaderInfo, DdsFormat, ResourceVramBudgetTracker,
    TextureUsage, validate_asset_path, validate_stream_asset,
};

fn build_dds_fourcc(width: u32, height: u32, mips: u32, fourcc: &[u8; 4]) -> Vec<u8> {
    let mut buf = vec![0u8; 128];
    buf[0..4].copy_from_slice(b"DDS ");
    buf[4..8].copy_from_slice(&124u32.to_le_bytes()); // dwSize
    buf[8..12].copy_from_slice(&0x0002_1007u32.to_le_bytes()); // dwFlags
    buf[12..16].copy_from_slice(&height.to_le_bytes());
    buf[16..20].copy_from_slice(&width.to_le_bytes());
    buf[28..32].copy_from_slice(&mips.to_le_bytes());
    buf[76..80].copy_from_slice(&32u32.to_le_bytes()); // ddspf.dwSize
    buf[80..84].copy_from_slice(&0x4u32.to_le_bytes()); // DDPF_FOURCC
    buf[84..88].copy_from_slice(fourcc);
    buf
}

fn build_dds_dx10(width: u32, height: u32, mips: u32, dxgi_format: u32) -> Vec<u8> {
    let mut buf = build_dds_fourcc(width, height, mips, b"DX10");
    buf.resize(148, 0);
    buf[128..132].copy_from_slice(&dxgi_format.to_le_bytes());
    buf[132..136].copy_from_slice(&3u32.to_le_bytes()); // D3D10_RESOURCE_DIMENSION_TEXTURE2D
    buf[140..144].copy_from_slice(&1u32.to_le_bytes()); // arraySize
    buf
}

fn build_dds_rgba8(width: u32, height: u32, mips: u32) -> Vec<u8> {
    let mut buf = vec![0u8; 128];
    buf[0..4].copy_from_slice(b"DDS ");
    buf[4..8].copy_from_slice(&124u32.to_le_bytes());
    buf[12..16].copy_from_slice(&height.to_le_bytes());
    buf[16..20].copy_from_slice(&width.to_le_bytes());
    buf[28..32].copy_from_slice(&mips.to_le_bytes());
    buf[76..80].copy_from_slice(&32u32.to_le_bytes());
    buf[80..84].copy_from_slice(&0x41u32.to_le_bytes()); // DDPF_RGB | DDPF_ALPHAPIXELS
    buf[88..92].copy_from_slice(&32u32.to_le_bytes()); // 32 bpp
    buf
}

/// Appends `extra` payload bytes so a header-claimed texture is also fully present.
fn with_payload(mut buf: Vec<u8>, extra: usize) -> Vec<u8> {
    buf.resize(buf.len() + extra, 0);
    buf
}

fn build_valid_wav(channels: u16, sample_rate: u32, bits: u16, data_len: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(44 + data_len as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_len).to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    let byte_rate = sample_rate * u32::from(channels) * u32::from(bits) / 8;
    let block_align = channels * (bits / 8);
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&bits.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_len.to_le_bytes());
    buf.resize(44 + data_len as usize, 0);
    buf
}

fn build_valid_ogg() -> Vec<u8> {
    let mut buf = vec![0u8; 32];
    buf[0..4].copy_from_slice(b"OggS");
    buf[4] = 0; // stream_structure_version
    buf[5] = 2; // BOS
    buf[26] = 1; // 1 page segment
    buf[27] = 4; // lacing value
    buf
}

#[test]
fn rejects_forbidden_extensions_ads_trailing_dots_and_traversal() {
    for ext_evil in [
        "stream/a.pso",
        "stream/a.cso",
        "stream/a.dxil",
        "stream/a.spv",
        "stream/a.fxc",
        "stream/a.hlsl",
        "stream/a.exe",
        "stream/a.dll",
        "stream/a.asi",
        "stream/a.sys",
    ] {
        assert!(
            matches!(
                validate_asset_path(ext_evil),
                Err(AssetValidationError::ForbiddenExtension(_))
            ),
            "expected ForbiddenExtension for '{ext_evil}'"
        );
    }

    for path_evil in [
        "stream/tex.dds::$DATA",
        "stream/tex.dds:hidden",
        "stream/evil.dll.",
        "stream/evil.exe ",
        "stream/ leading.dds",
        "../escape.dds",
        "stream/../escape.dds",
        "/abs/path.dds",
        "stream/bad\0null.dds",
    ] {
        assert!(
            matches!(
                validate_asset_path(path_evil),
                Err(AssetValidationError::UnsafePath(_))
            ),
            "expected UnsafePath for '{path_evil}'"
        );
    }
}

#[test]
fn rejects_smuggled_pe_and_dxbc_binaries_renamed_to_dds() {
    let cfg = AssetBudgetConfig::default();

    // 1. PE/MZ binary renamed to `.dds`
    let mut fake_pe = vec![0u8; 256];
    fake_pe[0] = 0x4D;
    fake_pe[1] = 0x5A;
    assert!(matches!(
        validate_stream_asset("mod", "stream/livery.dds", &fake_pe, &cfg),
        Err(AssetValidationError::ForbiddenMagicBytes { magic: "MZ/PE", .. })
    ));

    // 2. DXBC shader renamed to `.dds`
    let mut fake_dxbc = vec![0u8; 256];
    fake_dxbc[0..4].copy_from_slice(b"DXBC");
    assert!(matches!(
        validate_stream_asset("mod", "stream/livery.dds", &fake_dxbc, &cfg),
        Err(AssetValidationError::ForbiddenMagicBytes {
            magic: "DXBC/DXIL",
            ..
        })
    ));

    // 3. DXBC shader embedded after a valid-looking DDS header
    let mut embedded_dxbc = build_dds_fourcc(512, 512, 1, b"DXT1");
    embedded_dxbc.extend_from_slice(b"DXBC");
    embedded_dxbc.extend_from_slice(&[0u8; 16]); // checksum
    embedded_dxbc.extend_from_slice(&1u32.to_le_bytes()); // version
    embedded_dxbc.extend_from_slice(&36u32.to_le_bytes()); // total size: header + 1 offset
    embedded_dxbc.extend_from_slice(&1u32.to_le_bytes()); // chunk count
    embedded_dxbc.extend_from_slice(&36u32.to_le_bytes()); // chunk offset table
    assert!(matches!(
        validate_stream_asset("mod", "stream/livery.dds", &embedded_dxbc, &cfg),
        Err(AssetValidationError::ForbiddenMagicBytes {
            magic: "DXBC/DXIL",
            ..
        })
    ));

    // 4. SPIR-V binary renamed to `.dds`
    let mut fake_spv = vec![0u8; 128];
    fake_spv[0..4].copy_from_slice(&[0x03, 0x02, 0x23, 0x07]);
    assert!(matches!(
        validate_stream_asset("mod", "stream/livery.dds", &fake_spv, &cfg),
        Err(AssetValidationError::ForbiddenMagicBytes {
            magic: "SPIR-V",
            ..
        })
    ));
}

#[test]
fn rejects_oversized_8k_dds_zero_dims_and_4k_normal_maps() {
    let cfg = AssetBudgetConfig::default();

    // 8192x8192 diffuse exceeds 4096 cap
    let dds_8k = build_dds_fourcc(8192, 8192, 1, b"DXT5");
    assert!(matches!(
        validate_stream_asset("mod", "stream/car_diffuse.dds", &dds_8k, &cfg),
        Err(AssetValidationError::TextureDimensionsExceeded {
            kind: "diffuse",
            width: 8192,
            height: 8192,
            max_dim: 4096,
            ..
        })
    ));

    // 4096x4096 normal map exceeds 2048 normal cap (by filename `_n` and by BC5 format)
    let dds_4k_nrm = build_dds_fourcc(4096, 4096, 1, b"DXT5");
    assert!(matches!(
        validate_stream_asset("mod", "stream/car_n.dds", &dds_4k_nrm, &cfg),
        Err(AssetValidationError::TextureDimensionsExceeded {
            kind: "normal",
            max_dim: 2048,
            ..
        })
    ));
    let dds_4k_bc5 = build_dds_fourcc(4096, 4096, 1, b"ATI2");
    assert!(matches!(
        validate_stream_asset("mod", "stream/car_detail.dds", &dds_4k_bc5, &cfg),
        Err(AssetValidationError::TextureDimensionsExceeded {
            kind: "normal",
            max_dim: 2048,
            ..
        })
    ));

    // Zero dimensions rejected
    let dds_zero = build_dds_fourcc(0, 512, 1, b"DXT1");
    assert!(matches!(
        validate_stream_asset("mod", "stream/zero.dds", &dds_zero, &cfg),
        Err(AssetValidationError::InvalidDdsHeader { .. })
    ));

    // Impossible mip count rejected
    let dds_bad_mips = build_dds_fourcc(256, 256, 30, b"DXT1");
    assert!(matches!(
        validate_stream_asset("mod", "stream/badmips.dds", &dds_bad_mips, &cfg),
        Err(AssetValidationError::InvalidDdsHeader { .. })
    ));
}

#[test]
fn rejects_vram_budget_overflow_and_accepts_valid_dds_wav_ogg() {
    // 32 MiB per-resource budget
    let cfg = AssetBudgetConfig {
        max_stream_vram_mb: 32,
        ..AssetBudgetConfig::default()
    };
    let mut tracker = ResourceVramBudgetTracker::new(cfg);

    // 4096x4096 RGBA8 uncompressed = 64 MiB -> rejected immediately!
    let rgba_4k = with_payload(build_dds_rgba8(4096, 4096, 1), 64 << 20);
    assert!(matches!(
        tracker.validate_and_reserve("heavy-pack", "stream/huge.dds", &rgba_4k),
        Err(AssetValidationError::VramBudgetExceeded { .. })
    ));

    // 4096x4096 DX10 BC7 (1 B/px = 16 MiB base) fits twice (32 MiB), 3rd overflows!
    let bc7_4k = with_payload(build_dds_dx10(4096, 4096, 1, 98), 16 << 20); // DXGI_FORMAT_BC7_UNORM
    let r1 = tracker
        .validate_and_reserve("rp-cars", "stream/car1_albedo.dds", &bc7_4k)
        .unwrap();
    assert_eq!(r1.estimated_vram_bytes, 16 * 1024 * 1024);
    assert_eq!(r1.dds.unwrap().format, DdsFormat::Bc7);
    assert_eq!(r1.dds.unwrap().usage, TextureUsage::Diffuse);

    let r2 = tracker
        .validate_and_reserve("rp-cars", "stream/car2_albedo.dds", &bc7_4k)
        .unwrap();
    assert_eq!(r2.estimated_vram_bytes, 16 * 1024 * 1024);
    assert_eq!(tracker.used_vram_bytes("rp-cars"), 32 * 1024 * 1024);

    // 3rd texture pushes over 32 MiB -> rejected!
    let bc1_1k = with_payload(build_dds_fourcc(1024, 1024, 1, b"DXT1"), 512 << 10);
    assert!(matches!(
        tracker.validate_and_reserve("rp-cars", "stream/car3.dds", &bc1_1k),
        Err(AssetValidationError::VramBudgetExceeded { .. })
    ));

    // Valid 2048x2048 normal map (BC5) accepted in another resource
    let nrm_2k = with_payload(build_dds_fourcc(2048, 2048, 1, b"ATI2"), 4 << 20);
    let rn = tracker
        .validate_and_reserve("rp-props", "stream/prop_nrm.dds", &nrm_2k)
        .unwrap();
    assert_eq!(rn.dds.unwrap().usage, TextureUsage::Normal);
    assert_eq!(rn.estimated_vram_bytes, 4 * 1024 * 1024);

    // Valid WAV accepted
    let wav = build_valid_wav(2, 48_000, 16, 1024);
    let rw = tracker
        .validate_and_reserve("rp-audio", "stream/audio/siren.wav", &wav)
        .unwrap();
    assert_eq!(
        rw.audio,
        Some(AudioHeaderInfo::Wav {
            audio_format: 1,
            channels: 2,
            sample_rate_hz: 48_000,
            bits_per_sample: 16,
            data_bytes: 1024,
        })
    );

    // Valid OGG accepted
    let ogg = build_valid_ogg();
    let ro = tracker
        .validate_and_reserve("rp-audio", "stream/audio/radio_click.ogg", &ogg)
        .unwrap();
    assert!(matches!(ro.audio, Some(AudioHeaderInfo::Ogg { .. })));
}

#[test]
fn dds_estimate_counts_array_cubemap_volume_and_requires_full_payload() {
    let cfg = AssetBudgetConfig::default();
    let est = |name: &str, buf: &[u8]| validate_stream_asset("res", name, buf, &cfg);
    let bc7_1k = 1024usize * 1024; // BC7 = 1 byte/px, single mip

    // Audit PoC: 148-byte file claiming a 4096x4096 BC7 array of 65535 layers is rejected.
    let mut poc = build_dds_dx10(4096, 4096, 1, 98);
    poc[132..136].copy_from_slice(&3u32.to_le_bytes());
    poc[140..144].copy_from_slice(&65535u32.to_le_bytes());
    assert!(matches!(
        est("stream/a.dds", &poc),
        Err(AssetValidationError::InvalidDdsHeader { .. })
    ));

    // DX10 array of 4 with full payload: estimate is 4x one slice.
    let mut arr = build_dds_dx10(1024, 1024, 1, 98);
    arr[132..136].copy_from_slice(&3u32.to_le_bytes());
    arr[140..144].copy_from_slice(&4u32.to_le_bytes());
    let ok = est("stream/arr.dds", &with_payload(arr.clone(), 4 * bc7_1k)).unwrap();
    assert_eq!(ok.estimated_vram_bytes, 4 * bc7_1k as u64);
    // ...and rejected when the payload covers only one slice.
    assert!(est("stream/arr.dds", &with_payload(arr, bc7_1k)).is_err());

    // Legacy cubemap (caps2 bit 0x200) = 6 faces.
    let mut cube = build_dds_fourcc(1024, 1024, 1, b"DXT5");
    cube[112..116].copy_from_slice(&0x200u32.to_le_bytes());
    let ok = est("stream/cube.dds", &with_payload(cube.clone(), 6 * bc7_1k)).unwrap();
    assert_eq!(ok.estimated_vram_bytes, 6 * bc7_1k as u64);
    assert!(est("stream/cube.dds", &with_payload(cube, bc7_1k)).is_err());

    // Volume texture (caps2 0x200000, depth 16): depth multiplies the footprint.
    let mut vol = build_dds_fourcc(256, 256, 1, b"DXT5");
    vol[112..116].copy_from_slice(&0x20_0000u32.to_le_bytes());
    vol[24..28].copy_from_slice(&16u32.to_le_bytes());
    let ok = est("stream/vol.dds", &with_payload(vol.clone(), 16 * 256 * 256)).unwrap();
    assert_eq!(ok.estimated_vram_bytes, 16 * 256 * 256);
    assert!(est("stream/vol.dds", &with_payload(vol, 256 * 256)).is_err());

    // Plain 4096x4096 header with no payload at all is truncated.
    assert!(est("stream/t.dds", &build_dds_fourcc(4096, 4096, 1, b"DXT1")).is_err());
}

#[test]
fn magic_scan_covers_whole_file_and_ignores_bare_dxbc_bytes() {
    let cfg = AssetBudgetConfig::default();

    // A bare "DXBC" byte run inside model data is not a shader container.
    let mut model = vec![0x11u8; 4096];
    model[1000..1004].copy_from_slice(b"DXBC");
    assert!(validate_stream_asset("mod", "stream/car.yft", &model, &cfg).is_ok());

    // A real container header placed after the old 256 KiB window is still found.
    let mut smuggled = vec![0x11u8; 300 * 1024];
    smuggled.extend_from_slice(b"DXBC");
    smuggled.extend_from_slice(&[0u8; 16]);
    smuggled.extend_from_slice(&1u32.to_le_bytes());
    smuggled.extend_from_slice(&36u32.to_le_bytes());
    smuggled.extend_from_slice(&1u32.to_le_bytes());
    smuggled.extend_from_slice(&36u32.to_le_bytes());
    assert!(matches!(
        validate_stream_asset("mod", "stream/car.yft", &smuggled, &cfg),
        Err(AssetValidationError::ForbiddenMagicBytes {
            magic: "DXBC/DXIL",
            ..
        })
    ));
}

#[test]
fn estimate_dds_vram_bytes_does_not_loop_on_absurd_mip_counts() {
    use americasm_vfs::{DdsFormat, estimate_dds_vram_bytes};
    let fmt = DdsFormat::Uncompressed { bytes_per_pixel: 4 };
    let t = std::time::Instant::now();
    let huge = estimate_dds_vram_bytes(256, 256, u32::MAX, fmt);
    assert!(t.elapsed() < std::time::Duration::from_secs(1));
    assert_eq!(huge, estimate_dds_vram_bytes(256, 256, 32, fmt));
}
