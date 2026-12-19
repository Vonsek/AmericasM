use americasm_assetconv::codec::joaat::joaat_lower;
use americasm_assetconv::model::ztyp::ZtypDocument;
use americasm_assetconv::texture::TtpfPool;
use std::{fs, path::Path, process::Command};

fn set(data: &mut [u8], off: usize, value: u32) {
    data[off..off + 4].copy_from_slice(&value.to_le_bytes());
}
fn sys(data: &mut [u8], off: usize, value: usize) {
    set(data, off, 0x50000000 + u32::try_from(value).unwrap());
}

fn resource(version: u32, mut data: Vec<u8>) -> Vec<u8> {
    data.resize(4096, 0);
    data.extend([21u8; 8]);
    data.extend([22u8; 8]);
    data.extend([23u8; 8]);
    data.resize(4608, 0);
    let mut out = b"RSC7".to_vec();
    for field in [version, 1 << 24, 1 << 27] {
        out.extend(field.to_le_bytes())
    }
    let len = u16::try_from(data.len()).unwrap();
    out.push(1);
    out.extend(len.to_le_bytes());
    out.extend((!len).to_le_bytes());
    out.extend(data);
    out
}

fn dictionary(data: &mut [u8], at: usize, name: &str) {
    sys(data, at + 32, at + 64);
    sys(data, at + 48, at + 80);
    for off in [40, 56] {
        set(data, at + off, 0x10001)
    }
    set(data, at + 64, joaat_lower(name));
    let tex = at + 96;
    sys(data, at + 80, tex);
    sys(data, tex + 40, tex + 128);
    data[tex + 128..tex + 128 + name.len()].copy_from_slice(name.as_bytes());
    set(data, tex + 80, 0x40010);
    set(data, tex + 84, 0x80001);
    set(data, tex + 88, 0x31545844);
    set(data, tex + 92, 0x200);
    set(data, tex + 112, 0x60000000);
}

fn triangle() -> Vec<u8> {
    let mut d = vec![0; 4096];
    for (field, target) in [
        (16, 256),
        (80, 320),
        (264, 3008),
        (272, 352),
        (320, 368),
        (368, 400),
        (408, 464),
        (432, 480),
        (464, 512),
        (536, 656),
        (568, 736),
        (632, 800),
        (672, 800),
        (688, 800),
        (704, 768),
        (752, 960),
        (352, 1024),
        (360, 1088),
        (1024, 1152),
        (1088, 1216),
        (1160, 1280),
        (1224, 1360),
        (1320, 1504),
        (1400, 1520),
    ] {
        sys(&mut d, field, target);
    }
    for (at, value) in [
        (280, 0x20002),
        (328, 0x10001),
        (416, 0x10001),
        (480, 1),
        (600, 3),
        (604, 1),
        (608, 0x30003),
        (664, 36),
        (680, 3),
        (744, 3),
        (768, 0x59),
        (772, 0x4000024),
        (776, 0x55996996),
        (780, 0x67555555),
        (960, 0x10000),
        (964, 2),
        (1040, 1),
        (1044, 16),
        (1104, 1),
        (1108, 16),
        (1168, joaat_lower("diffusesampler")),
        (1232, joaat_lower("diffusesampler")),
    ] {
        set(&mut d, at, value);
    }
    d[1504..1508].copy_from_slice(b"roof");
    d[1520..1524].copy_from_slice(b"WALL");
    dictionary(&mut d, 3008, "roof");
    for i in 0..3 {
        let at = 800 + 36 * i;
        set(&mut d, at, if i == 1 { 1f32.to_bits() } else { 0 });
        set(&mut d, at + 4, if i == 2 { 1f32.to_bits() } else { 0 });
        set(&mut d, at + 20, 1f32.to_bits());
        set(&mut d, at + 24, 0xff55aa33);
        set(&mut d, at + 28, (-5.25f32).to_bits());
        set(&mut d, at + 32, 0.75f32.to_bits());
    }
    d
}

fn run(dir: &Path, output: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_americasm-assetconv"))
        .current_dir(dir)
        .args(["building", "test_prop", "shape.ydr", "surface.ytd", output])
        .output()
        .unwrap()
}

#[test]
fn converts_real_layout_with_embedded_and_external_mips() {
    let dir = std::env::temp_dir().join(format!("assetconv-building-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let mut tex = vec![0; 4096];
    dictionary(&mut tex, 0, "wall");
    fs::write(dir.join("surface.ytd"), resource(13, tex)).unwrap();
    let mut mesh = triangle();
    fs::write(dir.join("shape.ydr"), resource(165, mesh.clone())).unwrap();
    let result = run(&dir, "out");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    for extension in ["zdr", "ztyp", "ttpf"] {
        assert!(
            dir.join(format!("out/test_prop.{extension}"))
                .metadata()
                .unwrap()
                .len()
                > 16
        );
    }
    let report = String::from_utf8(result.stdout).unwrap();
    assert!(
        report.contains("meshes=1 vertices=3 triangles=1"),
        "{report}"
    );
    assert!(report.contains("textures=2 mips=4"), "{report}");
    assert!(!run(&dir, "out").status.success());
    for (at, bad) in [
        (1232, joaat_lower("BumpSampler")),
        (680, 4),
        (964, 3),
        (768, 0x5b),
        (480, 2),
        (1520, 1),
        (828, f32::NAN.to_bits()),
    ] {
        let original = mesh[at..at + 4].to_vec();
        set(&mut mesh, at, bad);
        fs::write(dir.join("shape.ydr"), resource(165, mesh.clone())).unwrap();
        let result = run(&dir, "bad");
        assert!(!result.status.success(), "accepted bad field {at}");
        assert!(!dir.join("bad").exists());
        mesh[at..at + 4].copy_from_slice(&original);
    }
    for i in (0..3).rev() {
        mesh.copy_within(800 + i * 36..836 + i * 36, 800 + i * 52);
        let start = 836 + i * 52;
        mesh[start..start + 16].fill(0);
        set(&mut mesh, start, 1f32.to_bits());
        set(&mut mesh, start + 12, 1f32.to_bits());
    }
    for (at, v) in [(664, 52), (768, 0x4059), (772, 0x5000034)] {
        set(&mut mesh, at, v);
    }
    fs::write(dir.join("shape.ydr"), resource(165, mesh)).unwrap();
    let result = run(&dir, "tangent");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let output = fs::read(dir.join("tangent/test_prop.zdr")).unwrap();
    fs::remove_dir_all(dir).unwrap();
    let dr = americasm_assetconv::rsc::header::Rsc8Container::from_rsc8_bytes(&output).unwrap();
    for (i, expected) in [0.5, 0.5, 0.0].into_iter().enumerate() {
        let start = 32 + 4 * i;
        assert_eq!(
            f32::from_le_bytes(dr.sys[start..start + 4].try_into().unwrap()),
            expected
        );
    }
}

/// Bound header: type at +0x10, AABB max at +0x20 and min at +0x30.
fn bound(data: &mut [u8], at: usize, kind: u8, min: [f32; 3], max: [f32; 3]) {
    data[at + 16] = kind;
    for i in 0..3 {
        set(data, at + 32 + 4 * i, max[i].to_bits());
        set(data, at + 48 + 4 * i, min[i].to_bits());
    }
}

fn bundle(dir: &Path, name: &str, output: &str, extra: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_americasm-assetconv"))
        .current_dir(dir)
        .args(["bundle", name, "shape.ydr", "surface.ytd", output])
        .args(extra)
        .output()
        .unwrap()
}

#[test]
fn bundles_a_stream_resource_and_checks_collision() {
    let dir = std::env::temp_dir().join(format!("assetconv-bundle-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let mut tex = vec![0; 4096];
    dictionary(&mut tex, 0, "wall");
    fs::write(dir.join("surface.ytd"), resource(13, tex)).unwrap();
    // The drawable carries a box bound at +0xC8 around the triangle.
    let mut mesh = triangle();
    sys(&mut mesh, 200, 3584);
    bound(&mut mesh, 3584, 3, [0., 0., -0.5], [1., 1., 0.5]);
    fs::write(dir.join("shape.ydr"), resource(165, mesh.clone())).unwrap();
    let result = bundle(&dir, "test_prop", "res", &[]);
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(stdout.contains("source_collision=box(3)_ok"), "{stdout}");
    assert!(
        stdout.contains("resource=test_prop stream_assets=3 collision_checked=embedded:box(3) collision_converted=no"),
        "{stdout}"
    );
    let manifest = fs::read_to_string(dir.join("res/resource.toml")).unwrap();
    assert!(manifest.contains("name = \"test_prop\"\nversion = \"1.0.0\""));
    assert!(manifest.contains(
        "assets = [\"stream/test_prop.zdr\", \"stream/test_prop.ztyp\", \"stream/test_prop.ttpf\"]"
    ));
    let mut listed: Vec<_> = fs::read_dir(dir.join("res/stream"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    listed.sort();
    assert_eq!(listed, ["test_prop.ttpf", "test_prop.zdr", "test_prop.ztyp"]);
    let ztyp = ZtypDocument::parse_rsc8(&fs::read(dir.join("res/stream/test_prop.ztyp")).unwrap())
        .unwrap();
    assert_eq!(ztyp.archetypes[0].bb_max, [1., 1., 0.]);
    let pool = TtpfPool::open(dir.join("res/stream/test_prop.ttpf")).unwrap();
    assert_eq!(pool.len(), 2);
    assert!(!bundle(&dir, "test_prop", "res", &[]).status.success());
    assert!(!bundle(&dir, "con", "device", &[]).status.success());
    assert!(!dir.join("device").exists());

    let mut ybn = vec![0; 4096];
    bound(&mut ybn, 0, 10, [-1.; 3], [2.; 3]);
    fs::write(dir.join("near.ybn"), resource(43, ybn.clone())).unwrap();
    let result = bundle(&dir, "test_prop", "near", &["near.ybn"]);
    assert!(
        String::from_utf8_lossy(&result.stdout).contains("collision_checked=embedded:box(3) ybn:composite(10)"),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    bound(&mut ybn, 0, 10, [10.; 3], [11.; 3]);
    fs::write(dir.join("far.ybn"), resource(43, ybn)).unwrap();
    let result = bundle(&dir, "test_prop", "far", &["far.ybn"]);
    assert!(String::from_utf8_lossy(&result.stderr).contains("does not overlap"));
    assert!(!dir.join("far").exists());

    bound(&mut mesh, 3584, 3, [0., 0., 5.], [1., 1., 0.5]);
    fs::write(dir.join("shape.ydr"), resource(165, mesh)).unwrap();
    let result = bundle(&dir, "test_prop", "inverted", &[]);
    assert!(String::from_utf8_lossy(&result.stderr).contains("embedded bound is inverted"));
    assert!(!dir.join("inverted").exists());
    fs::remove_dir_all(dir).unwrap();
}
