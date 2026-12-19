//! `asset-check` on streamed vehicles, maps/interiors and clothing: categories, data_file pairing,
//! collision and clothing metadata checks, and GTA V -> RAGE9 conversion diagnostics.

use std::fs;
use std::path::{Path, PathBuf};

use americasm_cli::asset_check::{DiagnosticSeverity, check_assets};

fn unique_tmp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_asset_check_{label}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn put(root: &Path, rel: &str, bytes: &[u8]) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

/// Valid uncompressed loose RAGE9 `RSC8` buffer (`[16B hdr][sys][gfx]`).
fn rsc8(version: u8) -> Vec<u8> {
    let (sys_size, gfx_size) = (0x40usize, 0x20usize);
    let d0 = (sys_size as u32 & 0xFFF0) | u32::from((version >> 4) & 0xF);
    let d1 = (gfx_size as u32 & 0xFFF0) | u32::from(version & 0xF);
    let mut out = Vec::new();
    out.extend_from_slice(b"RSC8");
    out.extend_from_slice(&((0x1Fu32 << 8) | u32::from(version)).to_le_bytes());
    out.extend_from_slice(&d0.to_le_bytes());
    out.extend_from_slice(&d1.to_le_bytes());
    out.resize(16 + sys_size + gfx_size, 0x22);
    out
}

const VEHICLES_META: &str = r#"<CVehicleModelInfo__InitDataList><InitDatas>
<Item><modelName>mycar</modelName><gameName>MYCAR</gameName></Item>
<Item><modelName>ghostcar</modelName><gameName>GHOST</gameName></Item>
</InitDatas></CVehicleModelInfo__InitDataList>"#;

#[test]
fn reports_streamed_vehicles_maps_and_clothing_by_category() {
    let res = unique_tmp_dir("addon").join("addon_pack");
    put(
        &res,
        "resource.toml",
        br#"[resource]
name = "addon_pack"
version = "1.0.0"

[stream]
dirs = ["stream"]
assets = []
is_map = true
data_files = [
    { kind = "VEHICLE_METADATA_FILE", path = "data/vehicles.meta" },
    { kind = "SHOP_PED_APPAREL_META_FILE", path = "data/mp_m_freemode_01_mymod.meta" },
    { kind = "DLC_ITYP_REQUEST", path = "stream/interior/room.ztyp" },
]
"#,
    );
    put(&res, "data/vehicles.meta", VEHICLES_META.as_bytes());
    put(
        &res,
        "data/mp_m_freemode_01_mymod.meta",
        b"<ShopPedApparel/>",
    );
    put(&res, "stream/cars/mycar.zft", &rsc8(98));
    put(&res, "stream/cars/mycar_hi.zft", &rsc8(98));
    put(&res, "stream/interior/room.zmap", &rsc8(2));
    put(&res, "stream/interior/room.ztyp", &rsc8(2));
    put(&res, "stream/interior/hi@room.zbn", &rsc8(47));
    put(&res, "stream/clothes/jbib_000_u.zdd", &rsc8(177));
    put(&res, "stream/clothes/jbib_diff_000_a_uni.ztd", &rsc8(3));
    put(&res, "stream/clothes/mp_m_freemode_01_mymod.zmt", &rsc8(2));

    let rep = check_assets(&res, Some(64)).expect("check addon pack");
    assert!(
        rep.all_passed(),
        "{:?}\n{:?}",
        rep.outcomes,
        rep.diagnostics
    );
    assert_eq!(rep.resource_name, "addon_pack");
    assert_eq!(rep.is_map, Some(true));
    assert_eq!(rep.data_files.len(), 3);

    let counts = rep.category_counts();
    assert_eq!(counts.get("vehicle"), Some(&2), "{counts:?}");
    assert_eq!(counts.get("map"), Some(&2), "{counts:?}");
    assert_eq!(counts.get("collision"), Some(&1), "{counts:?}");
    assert_eq!(counts.get("clothing"), Some(&2), "{counts:?}");
    assert_eq!(counts.get("texture"), Some(&1), "{counts:?}");
    assert_eq!(
        counts.get("data"),
        Some(&2),
        "data files are checked too: {counts:?}"
    );
    let meta = rep
        .outcomes
        .iter()
        .find(|o| o.virtual_path == "data/vehicles.meta")
        .expect("vehicles.meta outcome");
    assert_eq!(meta.category, "data");

    // vehicles.meta names a model the resource does not stream.
    let msgs: Vec<String> = rep.diagnostics.iter().map(|d| d.message.clone()).collect();
    assert!(
        rep.diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Warn
                && d.path == "data/vehicles.meta"
                && d.message.contains("ghostcar")),
        "{msgs:?}"
    );
    assert!(
        !msgs.iter().any(|m| m.contains("mycar ")),
        "mycar is streamed: {msgs:?}"
    );
    assert!(!msgs.iter().any(|m| m.contains("collision")), "{msgs:?}");
    assert!(!msgs.iter().any(|m| m.contains("ped metadata")), "{msgs:?}");

    let js = rep.to_json();
    assert!(js.contains("\"is_map\":true"), "{js}");
    assert!(js.contains("\"category\":\"vehicle\""), "{js}");
    assert!(js.contains("\"categories\":{"), "{js}");
    assert!(js.contains("\"collision\":1"), "{js}");
    assert!(
        js.contains("\"diagnostics\":[{\"severity\":\"warn\""),
        "{js}"
    );
    let _ = fs::remove_dir_all(res.parent().unwrap());
}

#[test]
fn flags_gta5_formats_missing_collision_clothing_metadata_and_data_files() {
    let res = unique_tmp_dir("legacy").join("legacy_pack");
    put(
        &res,
        "resource.toml",
        br#"[resource]
name = "legacy_pack"
version = "1.0.0"

[stream]
dirs = ["stream"]
assets = []
data_files = [
    { kind = "CARCOLS_FILE", path = "data/carcols.meta" },
]
"#,
    );
    put(&res, "stream/oldcar.yft", b"legacy model");
    put(&res, "stream/props/bench.ydr", b"legacy drawable");
    put(&res, "stream/dual.yft", b"legacy model");
    put(&res, "stream/dual.zft", &rsc8(98));
    put(&res, "stream/maps/plaza.zmap", &rsc8(2));
    put(&res, "stream/clothes/shirt.zdd", &rsc8(177));

    let rep = check_assets(&res, Some(64)).expect("check legacy pack");
    assert_eq!(
        rep.failed_count(),
        0,
        "every file is well formed: {:?}",
        rep.outcomes
    );
    assert!(
        !rep.all_passed(),
        "files the client skips fail the check: {:?}",
        rep.diagnostics
    );
    assert_eq!(rep.is_map, Some(false));

    let find = |path: &str| {
        rep.diagnostics
            .iter()
            .filter(|d| d.path == path)
            .collect::<Vec<_>>()
    };
    let old = find("oldcar.yft");
    assert!(
        old.iter().any(|d| d.severity == DiagnosticSeverity::Error
            && d.message.contains("GTA V format")
            && d.message.contains("no RAGE9 converter")),
        "{old:?}"
    );
    let bench = find("props/bench.ydr");
    assert!(
        bench.iter().any(|d| d.severity == DiagnosticSeverity::Error
            && d.message.contains("americasm-assetconv building")),
        "{bench:?}"
    );
    let dual = find("dual.yft");
    assert!(
        dual.iter()
            .all(|d| d.severity == DiagnosticSeverity::Warn && d.message.contains("dual.zft")),
        "a RAGE9 copy exists, so the GTA V file is only dead weight: {dual:?}"
    );
    assert!(!dual.is_empty());
    assert!(
        rep.diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Warn
                && d.message.contains("collision")
                && d.message.contains(".zbn")),
        "{:?}",
        rep.diagnostics
    );
    assert!(
        rep.diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Warn && d.message.contains("ped metadata")),
        "{:?}",
        rep.diagnostics
    );
    assert!(
        find("data/carcols.meta")
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error && d.message.contains("missing")),
        "{:?}",
        rep.diagnostics
    );
    assert!(rep.to_json().contains("\"severity\":\"error\""));
    let _ = fs::remove_dir_all(res.parent().unwrap());
}

#[test]
fn fxmanifest_only_resources_are_read_without_writing_a_resource_toml() {
    let res = unique_tmp_dir("fx").join("fx_map");
    put(
        &res,
        "fxmanifest.lua",
        b"fx_version 'cerulean'\ngame 'gta5'\nthis_is_a_map 'yes'\n",
    );
    put(&res, "stream/plaza.zmap", &rsc8(2));
    put(&res, "stream/plaza.zbn", &rsc8(47));
    let rep = check_assets(&res, None).expect("check fx map");
    assert!(rep.all_passed(), "{:?}", rep.diagnostics);
    assert_eq!(rep.is_map, Some(true));
    assert_eq!(rep.category_counts().get("map"), Some(&1));
    assert!(
        !res.join("resource.toml").exists(),
        "asset-check never writes"
    );

    // The map flag without any placements is worth a warning.
    put(
        &res,
        "fxmanifest.lua",
        b"fx_version 'cerulean'\nthis_is_a_map 'yes'\n",
    );
    fs::remove_file(res.join("stream/plaza.zmap")).unwrap();
    let rep = check_assets(&res, None).expect("check flag only");
    assert!(
        rep.diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Warn && d.message.contains("this_is_a_map")),
        "{:?}",
        rep.diagnostics
    );
    let _ = fs::remove_dir_all(res.parent().unwrap());
}
