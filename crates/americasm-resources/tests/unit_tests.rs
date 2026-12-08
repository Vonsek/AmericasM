use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use americasm_resources::{
    FileKind, ResourceBundle, ResourceCatalog, ResourceError, parse_resource_toml,
    resolve_start_order, validate_relative_path,
};

fn unique_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_resources_test_{label}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn parses_full_manifest_and_blocks_path_traversal() {
    let toml = r#"
[resource]
name = "cta-freeroam"
version = "0.2.0"
author = "Community"
dependencies = ["cta-core", "cta-spawn"]

[scripts]
shared = ["shared/config.lua"]
server = [
    "server/main.lua",
    "server/commands.lua",
]
client = ["client/main.lua"]

[nui]
page = "ui/index.html"
files = ["ui/index.html", "ui/app.js"]

[stream]
assets = ["stream/custom_car.yft"]
"#;
    let manifest = parse_resource_toml(toml).expect("parse valid resource.toml");
    assert_eq!(manifest.resource.name, "cta-freeroam");
    assert_eq!(manifest.resource.version, "0.2.0");
    assert_eq!(
        manifest.resource.dependencies,
        vec!["cta-core", "cta-spawn"]
    );
    assert_eq!(
        manifest.scripts.server,
        vec!["server/main.lua", "server/commands.lua"]
    );
    assert_eq!(manifest.nui.page.as_deref(), Some("ui/index.html"));
    assert_eq!(manifest.stream.assets, vec!["stream/custom_car.yft"]);

    // Path traversal / absolute / Windows drive / NUL attacks MUST all be rejected!
    let evil_paths = [
        "../secret.key",
        "server/../../bans.json",
        r"..\..\Windows\System32\cmd.exe",
        "/etc/passwd",
        r"\Windows\win.ini",
        "C:\\Users\\secret.txt",
        "c:relative_drive.lua",
        "server/./main.lua",
        "server//main.lua",
        "server/main.lua\0.txt",
        "",
    ];
    for evil in evil_paths {
        assert!(
            matches!(
                validate_relative_path(evil),
                Err(ResourceError::UnsafePath(_))
            ),
            "expected UnsafePath for '{evil}'"
        );
    }

    let evil_manifest = r#"
[resource]
name = "evil-mod"
[scripts]
client = ["../../server_identity.key"]
"#;
    assert!(matches!(
        parse_resource_toml(evil_manifest),
        Err(ResourceError::UnsafePath(_))
    ));
}

#[test]
fn topological_dependency_order_and_cycle_detection() {
    let mut map = BTreeMap::new();
    for (name, deps) in [
        ("core", vec![]),
        ("spawn", vec!["core"]),
        ("economy", vec!["core"]),
        ("rp", vec!["spawn", "economy"]),
    ] {
        let dep_list = deps
            .iter()
            .map(|d| format!("\"{d}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let m = parse_resource_toml(&format!(
            "[resource]\nname = \"{name}\"\ndependencies = [{dep_list}]\n"
        ))
        .unwrap();
        map.insert(name.to_owned(), m);
    }

    let order = resolve_start_order(&map, &["rp".to_owned()]).unwrap();
    assert_eq!(order, vec!["core", "spawn", "economy", "rp"]);

    // Missing dependency fails cleanly.
    let broken =
        parse_resource_toml("[resource]\nname = \"mod_x\"\ndependencies = [\"does_not_exist\"]\n")
            .unwrap();
    map.insert("mod_x".to_owned(), broken);
    assert!(matches!(
        resolve_start_order(&map, &["mod_x".to_owned()]),
        Err(ResourceError::MissingDependency { .. })
    ));

    // Cycle A -> B -> A fails cleanly with DependencyCycle.
    let mut cyclic = BTreeMap::new();
    cyclic.insert(
        "a".to_owned(),
        parse_resource_toml("[resource]\nname = \"a\"\ndependencies = [\"b\"]\n").unwrap(),
    );
    cyclic.insert(
        "b".to_owned(),
        parse_resource_toml("[resource]\nname = \"b\"\ndependencies = [\"a\"]\n").unwrap(),
    );
    assert!(matches!(
        resolve_start_order(&cyclic, &["a".to_owned()]),
        Err(ResourceError::DependencyCycle(_))
    ));
}

#[test]
fn blake3_index_server_script_privacy_and_hot_reload_diff() {
    let root = unique_temp_dir("catalog");
    let res_dir = root.join("demo-res");
    fs::create_dir_all(res_dir.join("server")).unwrap();
    fs::create_dir_all(res_dir.join("client")).unwrap();
    fs::create_dir_all(res_dir.join("shared")).unwrap();

    fs::write(
        res_dir.join("resource.toml"),
        r#"
[resource]
name = "demo-res"
version = "1.0.0"

[scripts]
shared = ["shared/cfg.lua"]
server = ["server/secret.lua"]
client = ["client/hud.lua"]
"#,
    )
    .unwrap();
    fs::write(res_dir.join("shared/cfg.lua"), "CFG = { rate = 1 }\n").unwrap();
    fs::write(
        res_dir.join("server/secret.lua"),
        "SECRET = 'server-only'\n",
    )
    .unwrap();
    fs::write(res_dir.join("client/hud.lua"), "print('hud v1')\n").unwrap();

    let mut catalog = ResourceCatalog::new(&root);
    let (count, errs) = catalog.refresh();
    assert_eq!(count, 1);
    assert!(errs.is_empty());

    let started = catalog.start_with_deps("demo-res").unwrap();
    assert_eq!(started.len(), 1);
    let bundle_v1 = &started[0];

    let server_hash = &bundle_v1.files["server/secret.lua"].blake3_hex;
    let client_hash = &bundle_v1.files["client/hud.lua"].blake3_hex;
    let shared_hash = &bundle_v1.files["shared/cfg.lua"].blake3_hex;

    assert_eq!(
        bundle_v1.files["server/secret.lua"].kind,
        FileKind::ServerScript
    );
    // CRITICAL SECURITY: server-only scripts MUST NOT be lookup-able by clients!
    assert!(catalog.lookup_client_asset_by_hash(server_hash).is_none());
    assert!(catalog.lookup_client_asset_by_hash(client_hash).is_some());
    assert!(catalog.lookup_client_asset_by_hash(shared_hash).is_some());

    // Modify client/hud.lua -> reload computes exact diff (only client/hud.lua modified!).
    fs::write(res_dir.join("client/hud.lua"), "print('hud v2')\n").unwrap();
    let (bundle_v2, diff) = catalog.reload_resource("demo-res").unwrap();
    assert!(!diff.is_empty());
    assert!(diff.added.is_empty());
    assert!(diff.removed.is_empty());
    assert_eq!(diff.modified.len(), 1);
    assert_eq!(diff.modified[0].rel_path, "client/hud.lua");
    assert_ne!(diff.modified[0].blake3_hex, *client_hash);

    // Old client hash evicted, new hash indexed!
    assert!(catalog.lookup_client_asset_by_hash(client_hash).is_none());
    assert!(
        catalog
            .lookup_client_asset_by_hash(&bundle_v2.files["client/hud.lua"].blake3_hex)
            .is_some()
    );
    let json = diff.to_client_json();
    assert!(json.contains("client/hud.lua"));
    assert!(!json.contains("server/secret.lua"));

    // Sanity: direct load_from_dir matches.
    let direct = ResourceBundle::load_from_dir(&res_dir).unwrap();
    assert_eq!(direct.name(), "demo-res");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn p1_15_rejects_duplicate_server_and_client_path_and_hot_reload_rename() {
    // 1. Declaring the same script in both `server` and `client` lists MUST fail validate()!
    let dup_toml = r#"
[resource]
name = "dup-leak"
version = "1.0.0"

[scripts]
server = ["shared_or_secret.lua"]
client = ["shared_or_secret.lua"]
"#;
    let err = parse_resource_toml(dup_toml).expect_err("duplicate server + client path must fail");
    assert!(
        matches!(err, ResourceError::InvalidManifest(_)),
        "expected InvalidManifest, got {err:?}"
    );

    // 2. `reload_resource` rejects renamed `resource.toml` cleanly without leaking old name in `running`.
    let root = unique_temp_dir("reload_rename");
    let res_dir = root.join("my-res");
    fs::create_dir_all(&res_dir).unwrap();
    fs::write(
        res_dir.join("resource.toml"),
        r#"
[resource]
name = "my-res"
version = "1.0.0"

[scripts]
client = ["main.lua"]
"#,
    )
    .unwrap();
    fs::write(res_dir.join("main.lua"), "print('v1')\n").unwrap();

    let mut catalog = ResourceCatalog::new(&root);
    let (count, errs) = catalog.refresh();
    assert_eq!(count, 1);
    assert!(errs.is_empty());
    catalog.start_with_deps("my-res").unwrap();

    // Rename the resource in `resource.toml` on disk and attempt hot-reload.
    fs::write(
        res_dir.join("resource.toml"),
        r#"
[resource]
name = "renamed-res"
version = "2.0.0"

[scripts]
client = ["main.lua"]
"#,
    )
    .unwrap();
    let reload_err = catalog
        .reload_resource("my-res")
        .expect_err("hot-reload must reject resource rename");
    assert!(matches!(reload_err, ResourceError::InvalidManifest(_)));
    // Catalog running set stays clean (only "my-res", no leaked "renamed-res" duplicate).
    assert!(catalog.is_running("my-res"));
    assert!(!catalog.is_running("renamed-res"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn rejects_ntfs_ads_and_windows_reserved_names() {
    for bad in [
        "main.lua:hidden",
        "server/data:stream",
        "CON",
        "con.lua",
        "PRN.txt",
        "aux",
        "NUL.lua",
        "sub/COM1.lua",
        "sub/com9.cfg",
        "sub/LPT1.lua",
        "sub/lpt9",
        "trailing_dot.",
        "trailing_space ",
    ] {
        assert!(
            matches!(
                americasm_resources::validate_relative_path(bad),
                Err(ResourceError::UnsafePath(_))
            ),
            "SEC-31 path must be rejected: {bad}"
        );
    }
    // Normal lookalike names remain allowed!
    assert!(americasm_resources::validate_relative_path("server/console.lua").is_ok());
    assert!(americasm_resources::validate_relative_path("client/com10.lua").is_ok());
}
