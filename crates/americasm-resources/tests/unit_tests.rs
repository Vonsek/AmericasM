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

#[test]
fn manifest_v2_semver_and_capabilities() {
    use americasm_resources::{NuiLayer, ResourceCapability, Semver, SemverReq};

    // 1. V1 manifest defaults to api_version = 1 with empty description/capabilities.
    let v1 = parse_resource_toml("[resource]\nname = \"legacy-res\"\n").unwrap();
    assert_eq!(v1.resource.api_version, 1);
    assert_eq!(v1.resource.version, "0.1.0");

    // 2. Full V2 manifest with semver deps, capabilities, imports, nui layer, and typed exports.
    let v2_toml = r#"
[resource]
api_version = 2
name = "acme-coffee"
version = "1.2.0"
author = "ThirdPartyDev"
description = "Interactive coffee shop"
dependencies = [
    "americasm-lib >= 2.0.0, < 3.0.0",
    "americasm-economy ^2.0.0",
]

[capabilities]
db = true
http = false
nui = true
stream = false
entity_spawn = true
routing_buckets = false
ace_mutate = false

[imports]
shared = ["@americasm-lib/init.lua"]

[scripts]
shared = ["shared/config.lua"]
server = ["server/main.lua"]
client = ["client/main.lua"]

[nui]
page = "ui/index.html"
layer = "hud"
cursor_allowed = true
files = ["ui/index.html", "ui/style.css", "ui/app.js"]

[exports]
server = [
    { name = "GetShopRevenue", params = ["shopId: string"], returns = "integer", description = "Returns shop revenue" },
]
client = [
    { name = "IsMenuOpen", params = [], returns = "boolean" },
]
shared = [
    { name = "FormatPrice", params = ["amount: number"], returns = "string" },
]
"#;
    let m = parse_resource_toml(v2_toml).expect("parse v2 manifest");
    assert_eq!(m.resource.api_version, 2);
    assert_eq!(m.resource.description, "Interactive coffee shop");
    assert_eq!(m.resource.dependencies.len(), 2);
    assert_eq!(m.resource.dependencies[0].name, "americasm-lib");
    assert!(
        m.resource.dependencies[0]
            .version_req
            .as_ref()
            .unwrap()
            .matches(Semver::parse("2.4.1").unwrap())
    );
    assert!(
        !m.resource.dependencies[0]
            .version_req
            .as_ref()
            .unwrap()
            .matches(Semver::parse("3.0.0").unwrap())
    );
    assert!(m.capabilities.is_declared(ResourceCapability::Db));
    assert!(!m.capabilities.is_declared(ResourceCapability::Http));
    assert!(m.capabilities.is_declared(ResourceCapability::Nui));
    assert!(!m.capabilities.is_declared(ResourceCapability::AceMutate));
    assert_eq!(m.nui.layer, NuiLayer::Hud);
    assert_eq!(m.nui.layer.z_index(), 100);
    assert!(m.nui.cursor_allowed);
    assert_eq!(m.imports.shared, vec!["@americasm-lib/init.lua"]);
    assert_eq!(m.exports.server.len(), 1);
    assert_eq!(m.exports.server[0].name, "GetShopRevenue");
    assert_eq!(m.exports.server[0].params, vec!["shopId: string"]);
    assert_eq!(m.exports.server[0].returns, "integer");
    assert_eq!(m.exports.client.len(), 1);
    assert_eq!(m.exports.client[0].name, "IsMenuOpen");
    assert_eq!(m.exports.shared[0].name, "FormatPrice");
    let on_server: Vec<&str> = m.exports.on_server().map(|e| e.name.as_str()).collect();
    let on_client: Vec<&str> = m.exports.on_client().map(|e| e.name.as_str()).collect();
    assert_eq!(on_server, vec!["GetShopRevenue", "FormatPrice"]);
    assert_eq!(on_client, vec!["IsMenuOpen", "FormatPrice"]);

    // 3. Semver caret and exact matching edge cases.
    let caret_zero = SemverReq::parse("^0.2.3").unwrap();
    assert!(caret_zero.matches(Semver::parse("0.2.9").unwrap()));
    assert!(!caret_zero.matches(Semver::parse("0.3.0").unwrap()));
    assert!(!caret_zero.matches(Semver::parse("0.2.2").unwrap()));

    let exact = SemverReq::parse("1.5.0").unwrap();
    assert!(exact.matches(Semver::parse("1.5.0").unwrap()));
    assert!(!exact.matches(Semver::parse("1.5.1").unwrap()));

    // 4. Rejects import from undeclared dependency.
    let undeclared = r#"
[resource]
api_version = 2
name = "sneaky"
version = "1.0.0"
dependencies = []

[imports]
shared = ["@americasm-lib/init.lua"]
"#;
    assert!(matches!(
        parse_resource_toml(undeclared),
        Err(ResourceError::InvalidImport { .. })
    ));

    // 5. Graph enforces semver dependency constraints cleanly.
    let mut manifests = BTreeMap::new();
    manifests.insert(
        "americasm-lib".to_owned(),
        parse_resource_toml("[resource]\nname = \"americasm-lib\"\nversion = \"1.9.0\"\n").unwrap(),
    );
    manifests.insert(
        "acme-shop".to_owned(),
        parse_resource_toml(
            "[resource]\napi_version = 2\nname = \"acme-shop\"\nversion = \"1.0.0\"\ndependencies = [\"americasm-lib >= 2.0.0, < 3.0.0\"]\n",
        )
        .unwrap(),
    );
    assert!(matches!(
        resolve_start_order(&manifests, &["acme-shop".to_owned()]),
        Err(ResourceError::IncompatibleDependencyVersion { .. })
    ));

    // Upgrading dependency to 2.1.0 makes topological resolution succeed!
    manifests.insert(
        "americasm-lib".to_owned(),
        parse_resource_toml("[resource]\nname = \"americasm-lib\"\nversion = \"2.1.0\"\n").unwrap(),
    );
    assert_eq!(
        resolve_start_order(&manifests, &["acme-shop".to_owned()]).unwrap(),
        vec!["americasm-lib", "acme-shop"]
    );
}

#[test]
fn static_imports_resolve_verified_files_and_prevent_server_leak() {
    let root = unique_temp_dir("static_imports");
    let lib_dir = root.join("americasm-lib");
    let app_dir = root.join("coffee-app");
    fs::create_dir_all(lib_dir.join("server")).unwrap();
    fs::create_dir_all(app_dir.join("server")).unwrap();
    fs::create_dir_all(app_dir.join("client")).unwrap();

    fs::write(
        lib_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "americasm-lib"
version = "2.0.0"

[scripts]
shared = ["init.lua"]
server = ["server/secret.lua"]
"#,
    )
    .unwrap();
    fs::write(lib_dir.join("init.lua"), "lib = { version = '2.0.0' }\n").unwrap();
    fs::write(
        lib_dir.join("server/secret.lua"),
        "SECRET_TOKEN = 'server-only'\n",
    )
    .unwrap();

    fs::write(
        app_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "coffee-app"
version = "1.0.0"
dependencies = ["americasm-lib >= 2.0.0, < 3.0.0"]

[imports]
shared = ["@americasm-lib/init.lua"]

[scripts]
server = ["server/main.lua"]
client = ["client/main.lua"]
"#,
    )
    .unwrap();
    fs::write(app_dir.join("server/main.lua"), "print(lib.version)\n").unwrap();
    fs::write(app_dir.join("client/main.lua"), "print(lib.version)\n").unwrap();

    let mut catalog = ResourceCatalog::new(&root);
    let (count, errs) = catalog.refresh();
    assert_eq!(count, 2);
    assert!(errs.is_empty());

    let started = catalog.start_with_deps("coffee-app").unwrap();
    assert_eq!(started.len(), 2);
    let app = &started[1];
    assert!(app.resolved_imports.contains_key("@americasm-lib/init.lua"));

    // Imported script is prepended BEFORE own scripts on both server and client!
    let srv_srcs = app.load_server_script_sources().unwrap();
    assert_eq!(srv_srcs[0].0, "@americasm-lib/init.lua");
    assert_eq!(srv_srcs[1].0, "server/main.lua");

    let cli_srcs = app.load_client_script_sources().unwrap();
    assert_eq!(cli_srcs[0].0, "@americasm-lib/init.lua");
    assert_eq!(cli_srcs[1].0, "client/main.lua");

    // Client manifest JSON and hash lookup include imported client-downloadable files.
    let manifest_json = catalog.active_client_manifest_json();
    assert!(manifest_json.contains("@americasm-lib/init.lua"));
    assert!(!manifest_json.contains("server/secret.lua"));
    let imp_hash = &app.resolved_imports["@americasm-lib/init.lua"].blake3_hex;
    assert!(catalog.lookup_client_asset_by_hash(imp_hash).is_some());

    // Attempting to import a dependency's server-only script into client or shared scope MUST FAIL!
    let leak_dir = root.join("leak-app");
    fs::create_dir_all(&leak_dir).unwrap();
    fs::write(
        leak_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "leak-app"
version = "1.0.0"
dependencies = ["americasm-lib >= 2.0.0"]

[imports]
client = ["@americasm-lib/server/secret.lua"]
"#,
    )
    .unwrap();
    catalog.refresh();
    let err = catalog
        .start_with_deps("leak-app")
        .expect_err("importing server-only script into client scope must be rejected");
    assert!(matches!(err, ResourceError::InvalidImport { .. }));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn validate_relative_path_does_not_panic_on_non_ascii_four_byte_stems() {
    // 4-byte stems whose byte 3 falls inside a multi-byte char used to panic on `&stem[..3]`.
    for s in [
        "\u{f1}\u{f1}.lua",
        "a\u{20ac}.lua",
        "ab\u{a9}.lua",
        "\u{1F600}.dds",
        "stream/\u{1F600}.dds",
    ] {
        assert!(validate_relative_path(s).is_ok(), "{s}");
    }
    assert!(validate_relative_path("com1.lua").is_err());
    assert!(validate_relative_path("LPT9").is_err());
}

#[test]
fn parse_resource_toml_large_multiline_array_is_linear_time() {
    // ~60k continuation lines inside one array: rescanning the accumulated value per line
    // was O(n^2) (tens of seconds); incremental bracket tracking is milliseconds.
    let mut text = String::from("[resource]\nname = \"big\"\n[scripts]\nclient = [\n");
    for i in 0..60_000 {
        text.push_str(&format!("\"c{i}.lua\",\n"));
    }
    text.push_str("]\n");
    let start = std::time::Instant::now();
    let m = parse_resource_toml(&text).unwrap();
    assert_eq!(m.scripts.client.len(), 60_000);
    assert!(
        start.elapsed() < std::time::Duration::from_secs(5),
        "parse took {:?}",
        start.elapsed()
    );
}

#[test]
fn client_scripts_changed_after_indexing_are_rejected() {
    let dir = unique_temp_dir("toctou_client");
    fs::create_dir_all(dir.join("client")).unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"swap-test\"\nversion = \"1.0.0\"\n\n[scripts]\nclient = [\"client/main.lua\"]\n",
    )
    .unwrap();
    fs::write(dir.join("client/main.lua"), "print('verified')\n").unwrap();
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    let first = bundle.load_client_script_sources().unwrap();
    fs::write(dir.join("client/main.lua"), "print('swapped')\n").unwrap();
    let second = bundle.load_client_script_sources();
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(first[0].1, "print('verified')\n");
    assert!(
        second.is_err(),
        "a client script that no longer matches its BLAKE3 must not load"
    );
}

#[test]
fn deep_dependency_chain_is_rejected_instead_of_overflowing_the_stack() {
    let mut map = BTreeMap::new();
    let n = 5_000usize;
    for i in 0..n {
        let deps = if i + 1 < n {
            format!("[\"r{}\"]", i + 1)
        } else {
            "[]".to_owned()
        };
        map.insert(
            format!("r{i}"),
            parse_resource_toml(&format!(
                "[resource]\nname = \"r{i}\"\ndependencies = {deps}\n"
            ))
            .unwrap(),
        );
    }
    assert!(matches!(
        resolve_start_order(&map, &["r0".to_owned()]),
        Err(ResourceError::InvalidManifest(_))
    ));
}

#[test]
fn refresh_rejects_second_folder_declaring_an_existing_resource_name() {
    let root = unique_temp_dir("dup_name");
    for dir in ["aaa-first", "zzz-second"] {
        let d = root.join(dir);
        fs::create_dir_all(&d).unwrap();
        fs::write(
            d.join("resource.toml"),
            "[resource]\nname = \"shared-name\"\nversion = \"1.0.0\"\n",
        )
        .unwrap();
    }
    let mut catalog = ResourceCatalog::new(&root);
    let (count, errs) = catalog.refresh();
    assert_eq!(count, 1);
    assert_eq!(errs.len(), 1);
    assert_eq!(errs[0].0, "zzz-second");
    assert_eq!(
        catalog.discovered()["shared-name"].root_dir,
        root.join("aaa-first")
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn streamed_index_hash_matches_whole_file_hash() {
    let dir = unique_temp_dir("stream_hash");
    // Larger than the 64 KiB streaming buffer so several reads are exercised.
    let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    fs::create_dir_all(dir.join("stream")).unwrap();
    fs::write(dir.join("stream/big.dds"), &data).unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"hashy\"\nversion = \"1.0.0\"\n[stream]\nassets = [\"stream/big.dds\"]\n",
    )
    .unwrap();
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    let f = &bundle.files["stream/big.dds"];
    assert_eq!(f.blake3_hex, blake3::hash(&data).to_hex().to_string());
    assert_eq!(f.size_bytes, data.len() as u64);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn resource_names_with_surrounding_whitespace_are_rejected() {
    use americasm_resources::validate_resource_name;
    assert!(validate_resource_name("good-name").is_ok());
    for bad in [" foo", "foo ", "\tfoo", "foo\n", " "] {
        assert!(validate_resource_name(bad).is_err(), "{bad:?}");
    }
    assert!(parse_resource_toml("[resource]\nname = \" padded\"\n").is_err());
}

#[test]
fn oversized_manifests_are_rejected_before_parsing() {
    let dir = unique_temp_dir("big_manifest");
    let big = format!(
        "[resource]\nname = \"big\"\ndescription = \"{}\"\n",
        "a".repeat(1024 * 1024 + 16)
    );
    fs::write(dir.join("resource.toml"), big).unwrap();
    assert!(matches!(
        ResourceBundle::load_from_dir(&dir),
        Err(ResourceError::InvalidManifest(_))
    ));
    fs::write(dir.join("fxmanifest.lua"), " ".repeat(1024 * 1024 + 16)).unwrap();
    assert!(americasm_resources::convert_fxmanifest_dir(&dir, "big").is_err());
    let _ = fs::remove_dir_all(&dir);
}

/// The server's file cache: a restart hashes no unchanged file, an edited one is hashed again.
#[test]
fn file_cache_skips_unchanged_files_across_restarts() {
    use americasm_resources::file_hash_cache::FileHashCache;
    use std::time::{Duration, SystemTime};

    fn age(path: &std::path::Path) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(60))
            .unwrap();
    }

    let root = unique_temp_dir("file_cache");
    let resources = root.join("resources");
    let res_dir = resources.join("cached-res");
    fs::create_dir_all(res_dir.join("client")).unwrap();
    fs::create_dir_all(res_dir.join("stream")).unwrap();
    fs::write(
        res_dir.join("resource.toml"),
        "[resource]\nname = \"cached-res\"\nversion = \"1.0.0\"\n\n[scripts]\nclient = [\"client/a.lua\"]\n\n[stream]\nassets = [\"stream/car.yft\"]\n",
    )
    .unwrap();
    fs::write(res_dir.join("client/a.lua"), "print('v1')\n").unwrap();
    fs::write(res_dir.join("stream/car.yft"), vec![7u8; 256 * 1024]).unwrap();
    for f in ["resource.toml", "client/a.lua", "stream/car.yft"] {
        age(&res_dir.join(f));
    }
    let store = root.join("cache").join("files").join("hashes.tsv");

    let mut first = ResourceCatalog::new(&resources);
    first.set_file_hash_cache(FileHashCache::open(&store));
    let (count, errs) = first.refresh();
    assert_eq!((count, errs.len()), (1, 0), "{errs:?}");
    assert_eq!(first.file_hash_cache().unwrap().counts(), (0, 3));
    assert!(store.is_file(), "the cache is saved after a refresh");

    // A restart: a new catalog reads the saved cache.
    let mut second = ResourceCatalog::new(&resources);
    second.set_file_hash_cache(FileHashCache::open(&store));
    second.refresh();
    assert_eq!(second.file_hash_cache().unwrap().counts(), (3, 0));
    let before = second.discovered()["cached-res"].files["client/a.lua"].blake3_hex.clone();

    // An owner edits one script: only it is hashed again, and the new hash is served.
    fs::write(res_dir.join("client/a.lua"), "print('v22')\n").unwrap();
    age(&res_dir.join("client/a.lua"));
    let mut third = ResourceCatalog::new(&resources);
    third.set_file_hash_cache(FileHashCache::open(&store));
    third.refresh();
    let after = third.discovered()["cached-res"].files["client/a.lua"].blake3_hex.clone();
    let counts = third.file_hash_cache().unwrap().counts();
    let _ = fs::remove_dir_all(&root);
    assert_eq!(counts, (2, 1));
    assert_ne!(before, after);
    assert_eq!(after, blake3::hash(b"print('v22')\n").to_hex().to_string());
}

#[test]
fn resource_toml_script_globs_are_expanded_on_every_load() {
    let root = std::env::temp_dir().join(format!("am_toml_glob_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for f in [
        "shared/a.lua",
        "shared/sub/b.lua",
        "server/main.lua",
        "server/jobs/j.lua",
        "server/jobs/j.test.lua",
        "client/[ui]/c.lua",
    ] {
        let p = root.join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "-- x").unwrap();
    }
    std::fs::write(
        root.join("resource.toml"),
        "[resource]\nname = \"globby\"\n\n[scripts]\nshared = [\"shared/**/*.lua\"]\nserver = [\"server/main.lua\", \"server/**/*.lua\"]\nclient = [\"client/**/*.lua\"]\nignore = [\"**/*.test.lua\"]\n",
    )
    .unwrap();
    let b = americasm_resources::ResourceBundle::load_from_dir(&root).unwrap();
    assert_eq!(
        b.manifest.scripts.shared,
        ["shared/a.lua", "shared/sub/b.lua"]
    );
    assert_eq!(
        b.manifest.scripts.server,
        ["server/main.lua", "server/jobs/j.lua"]
    );
    assert_eq!(b.manifest.scripts.client, ["client/[ui]/c.lua"]);
    // A script added later is picked up by the next load.
    std::fs::write(root.join("server/new.lua"), "-- x").unwrap();
    let b = americasm_resources::ResourceBundle::load_from_dir(&root).unwrap();
    assert!(
        b.manifest
            .scripts
            .server
            .contains(&"server/new.lua".to_owned())
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn resource_toml_nui_and_stream_globs_are_expanded() {
    let root = std::env::temp_dir().join(format!("am_toml_glob_nui_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for f in ["ui/index.html", "ui/css/a.css", "ui/js/app.js", "stream/car.yft", "stream/car.ytd"] {
        let p = root.join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "x").unwrap();
    }
    std::fs::write(
        root.join("resource.toml"),
        "[resource]\nname = \"globnui\"\n\n[nui]\npage = \"ui/index.html\"\nfiles = [\"ui/**/*.{html,css,js}\"]\n\n[stream]\nassets = [\"stream/*\"]\n",
    )
    .unwrap();
    let b = americasm_resources::ResourceBundle::load_from_dir(&root).unwrap();
    assert_eq!(b.manifest.nui.files, ["ui/css/a.css", "ui/index.html", "ui/js/app.js"]);
    assert_eq!(b.manifest.stream.assets, ["stream/car.yft", "stream/car.ytd"]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn bundle_over_the_client_file_limit_is_refused_with_a_clear_error() {
    let root = std::env::temp_dir().join(format!("americasm_client_limit_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("web")).unwrap();
    for i in 0..=americasm_resources::CLIENT_MAX_FILES_PER_RESOURCE {
        std::fs::write(root.join(format!("web/{i}.png")), b"x").unwrap();
    }
    std::fs::write(
        root.join("resource.toml"),
        "[resource]\nname = \"bigui\"\nversion = \"1.0.0\"\n[nui]\nfiles = [\"web/*.png\"]\n",
    )
    .unwrap();
    let err = americasm_resources::ResourceBundle::load_from_dir(&root)
        .expect_err("more files than a client accepts");
    assert!(err.to_string().contains("split it"), "{err}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn resource_names_that_are_windows_device_names_are_rejected() {
    use americasm_resources::validate_resource_name;
    for bad in ["CON", "con", "Prn", "aux", "NUL", "com1", "COM9", "lpt1", "Lpt9"] {
        assert!(validate_resource_name(bad).is_err(), "{bad:?}");
    }
    for good in ["console", "con-test", "com0", "com10", "lpt", "nul_mod"] {
        assert!(validate_resource_name(good).is_ok(), "{good:?}");
    }
}

#[test]
fn resource_file_imports_preserve_side_and_blake3_checks() {
    let root = unique_temp_dir("res_file_imports");
    let lib_dir = root.join("my_lib");
    let app_dir = root.join("my_app");
    fs::create_dir_all(lib_dir.join("imports/mod")).unwrap();
    fs::create_dir_all(lib_dir.join("locales")).unwrap();
    fs::create_dir_all(lib_dir.join("html")).unwrap();
    fs::create_dir_all(&app_dir).unwrap();

    fs::write(lib_dir.join("imports.lua"), "XLIB = 1\n").unwrap();
    fs::write(lib_dir.join("imports/mod/client.lua"), "C = 1\n").unwrap();
    fs::write(lib_dir.join("imports/mod/server.lua"), "S = 1\n").unwrap();
    fs::write(lib_dir.join("imports/mod/shared.lua"), "SH = 1\n").unwrap();
    fs::write(lib_dir.join("locales/en.json"), "{\"ok\":true}\n").unwrap();
    fs::write(lib_dir.join("html/app.js"), "console.log(1)\n").unwrap();
    fs::write(
        lib_dir.join("resource.toml"),
        r#"
[resource]
name = "my_lib"
version = "1.0.0"

[files]
paths = [
    "imports.lua",
    "imports/mod/client.lua",
    "imports/mod/server.lua",
    "imports/mod/shared.lua",
    "locales/en.json",
]

[nui]
files = ["html/app.js"]
"#,
    )
    .unwrap();

    let lib_bundle = ResourceBundle::load_from_dir(&lib_dir).unwrap();
    assert_eq!(lib_bundle.files["imports.lua"].kind, FileKind::ResourceFile);
    assert_eq!(
        lib_bundle.files["imports/mod/client.lua"].kind,
        FileKind::ResourceFile
    );
    assert_eq!(
        lib_bundle.files["imports/mod/server.lua"].kind,
        FileKind::ServerResourceFile
    );
    assert!(!lib_bundle.files["imports/mod/server.lua"].kind.is_client_downloadable());
    assert!(lib_bundle.files["imports.lua"].kind.is_client_downloadable());
    assert_eq!(lib_bundle.files["html/app.js"].kind, FileKind::NuiFile);

    let mut available = std::collections::BTreeMap::new();
    available.insert("my_lib".to_owned(), lib_bundle);

    // 1. Valid imports: root/shared .lua -> shared, client.lua -> client, server.lua -> server.
    fs::write(
        app_dir.join("resource.toml"),
        r#"
[resource]
name = "my_app"
version = "1.0.0"
dependencies = ["my_lib"]

[imports]
shared = ["@my_lib/imports.lua", "@my_lib/imports/mod/shared.lua"]
client = ["@my_lib/imports/mod/client.lua"]
server = ["@my_lib/imports/mod/server.lua"]
"#,
    )
    .unwrap();
    let mut app_bundle = ResourceBundle::load_from_dir(&app_dir).unwrap();
    app_bundle.resolve_imports_from(&available).unwrap();

    // 2. Side checks: server.lua CANNOT enter client or shared; client.lua CANNOT enter server or shared.
    for (section, spec) in [
        ("shared", "@my_lib/imports/mod/server.lua"),
        ("client", "@my_lib/imports/mod/server.lua"),
        ("shared", "@my_lib/imports/mod/client.lua"),
        ("server", "@my_lib/imports/mod/client.lua"),
        ("shared", "@my_lib/locales/en.json"),
        ("client", "@my_lib/html/app.js"),
        ("shared", "@my_lib/html/app.js"),
    ] {
        fs::write(
            app_dir.join("resource.toml"),
            format!(
                "[resource]\nname = \"my_app\"\nversion = \"1.0.0\"\ndependencies = [\"my_lib\"]\n[imports]\n{section} = [\"{spec}\"]\n"
            ),
        )
        .unwrap();
        let mut bad = ResourceBundle::load_from_dir(&app_dir).unwrap();
        assert!(
            bad.resolve_imports_from(&available).is_err(),
            "import '{spec}' into {section} must be rejected"
        );
    }

    // 3. Tamper check: changing imports.lua on disk after indexing fails BLAKE3 check.
    fs::write(
        app_dir.join("resource.toml"),
        "[resource]\nname = \"my_app\"\nversion = \"1.0.0\"\ndependencies = [\"my_lib\"]\n[imports]\nshared = [\"@my_lib/imports.lua\"]\n",
    )
    .unwrap();
    fs::write(lib_dir.join("imports.lua"), "TAMPERED = 1\n").unwrap();
    let mut tampered = ResourceBundle::load_from_dir(&app_dir).unwrap();
    let err = tampered.resolve_imports_from(&available).unwrap_err();
    assert!(err.to_string().contains("BLAKE3"), "{err}");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn read_verified_file_resolves_content_addressed_cache_and_rejects_tamper_or_escape() {
    use std::collections::BTreeMap;
    use americasm_resources::{FileKind, IndexedFile};

    let cache_dir = unique_temp_dir("content_cache");
    fs::create_dir_all(&cache_dir).unwrap();

    let mod_bytes = b"return { price = 42 }\n";
    let mod_hex = blake3::hash(mod_bytes).to_hex().to_string();
    let mod_path = cache_dir.join(&mod_hex);
    fs::write(&mod_path, mod_bytes).unwrap();

    let outside_dir = unique_temp_dir("content_cache_outside");
    fs::create_dir_all(&outside_dir).unwrap();
    let outside_bytes = b"escape";
    let outside_hex = blake3::hash(outside_bytes).to_hex().to_string();
    let outside_path = outside_dir.join(&outside_hex);
    fs::write(&outside_path, outside_bytes).unwrap();

    let mut files = BTreeMap::new();
    files.insert(
        "config.lua".to_owned(),
        IndexedFile {
            rel_path: "config.lua".to_owned(),
            blake3_hex: mod_hex.clone(),
            size_bytes: mod_bytes.len() as u64,
            kind: FileKind::ResourceFile,
            disk_path: mod_path.clone(),
        },
    );
    files.insert(
        "escape.txt".to_owned(),
        IndexedFile {
            rel_path: "escape.txt".to_owned(),
            blake3_hex: outside_hex,
            size_bytes: outside_bytes.len() as u64,
            kind: FileKind::ResourceFile,
            disk_path: outside_path,
        },
    );

    let bundle = ResourceBundle {
        root_dir: cache_dir.clone(),
        manifest: parse_resource_toml("[resource]\nname = \"cached_res\"\nversion = \"1.0.0\"\n").unwrap(),
        files,
        resolved_imports: BTreeMap::new(),
        compiled: None,
    };

    // Content-addressed cache file must verify BLAKE3 and return exact bytes even when
    // `cache_dir/config.lua` does not exist on disk.
    assert_eq!(bundle.read_verified_file("config.lua").unwrap(), mod_bytes);

    // Path traversal or undeclared paths stay rejected.
    assert!(bundle.read_verified_file("../config.lua").is_err());
    assert!(bundle.read_verified_file("missing.lua").is_err());

    // Entry pointing outside cache_dir must still be rejected.
    assert!(bundle.read_verified_file("escape.txt").is_err());

    // Tampered cache file must fail BLAKE3 verification.
    fs::write(&mod_path, b"return { price = 99 }\n").unwrap();
    assert!(bundle.read_verified_file("config.lua").is_err());

    let _ = fs::remove_dir_all(&cache_dir);
    let _ = fs::remove_dir_all(&outside_dir);
}

#[test]
fn read_verified_file_resolves_companion_private_cache_and_rejects_other_siblings() {
    use std::collections::BTreeMap;
    use americasm_resources::{FileKind, IndexedFile};

    let base = unique_temp_dir("priv_cache_companion");
    let cache_dir = base.join("resource-cache");
    let priv_dir = base.join("resource-cache-priv");
    let evil_dir = base.join("resource-cache-evil");
    fs::create_dir_all(&cache_dir).unwrap();
    fs::create_dir_all(&priv_dir).unwrap();
    fs::create_dir_all(&evil_dir).unwrap();

    let cfg_bytes = b"return { private_ok = true }\n";
    let cfg_hex = blake3::hash(cfg_bytes).to_hex().to_string();
    let cfg_path = priv_dir.join(&cfg_hex);
    fs::write(&cfg_path, cfg_bytes).unwrap();

    let evil_bytes = b"return { evil = true }\n";
    let evil_hex = blake3::hash(evil_bytes).to_hex().to_string();
    let evil_path = evil_dir.join(&evil_hex);
    fs::write(&evil_path, evil_bytes).unwrap();

    let mut files = BTreeMap::new();
    files.insert(
        "config.lua".to_owned(),
        IndexedFile {
            rel_path: "config.lua".to_owned(),
            blake3_hex: cfg_hex,
            size_bytes: cfg_bytes.len() as u64,
            kind: FileKind::ResourceFile,
            disk_path: cfg_path,
        },
    );
    files.insert(
        "evil.lua".to_owned(),
        IndexedFile {
            rel_path: "evil.lua".to_owned(),
            blake3_hex: evil_hex,
            size_bytes: evil_bytes.len() as u64,
            kind: FileKind::ResourceFile,
            disk_path: evil_path,
        },
    );

    let bundle = ResourceBundle {
        root_dir: cache_dir,
        manifest: parse_resource_toml("[resource]\nname = \"priv_cached\"\nversion = \"1.0.0\"\n").unwrap(),
        files,
        resolved_imports: BTreeMap::new(),
        compiled: None,
    };

    assert_eq!(bundle.read_verified_file("config.lua").unwrap(), cfg_bytes);
    assert!(bundle.read_verified_file("evil.lua").is_err());

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn read_verified_file_handles_canonicalized_cache_path_with_uncanonicalized_root() {
    use std::collections::BTreeMap;
    use americasm_resources::{FileKind, IndexedFile};

    let base = unique_temp_dir("priv_cache_canon");
    let cache_dir = base.join("resource-cache");
    let priv_dir = base.join("resource-cache-priv");
    let evil_dir = base.join("resource-cache-evil");
    fs::create_dir_all(&cache_dir).unwrap();
    fs::create_dir_all(&priv_dir).unwrap();
    fs::create_dir_all(&evil_dir).unwrap();

    let cfg_bytes = b"return { canon_ok = true }\n";
    let cfg_hex = blake3::hash(cfg_bytes).to_hex().to_string();
    let cfg_path = fs::canonicalize(priv_dir.join(&cfg_hex)).unwrap_or_else(|_| {
        fs::write(priv_dir.join(&cfg_hex), cfg_bytes).unwrap();
        fs::canonicalize(priv_dir.join(&cfg_hex)).unwrap()
    });
    // Ensure bytes exist even if cfg_path pre-existed
    fs::write(&cfg_path, cfg_bytes).unwrap();

    let evil_bytes = b"return { evil = true }\n";
    let evil_hex = blake3::hash(evil_bytes).to_hex().to_string();
    let evil_raw = evil_dir.join(&evil_hex);
    fs::write(&evil_raw, evil_bytes).unwrap();
    let evil_path = fs::canonicalize(&evil_raw).unwrap();

    let mut files = BTreeMap::new();
    files.insert(
        "config.lua".to_owned(),
        IndexedFile {
            rel_path: "config.lua".to_owned(),
            blake3_hex: cfg_hex,
            size_bytes: cfg_bytes.len() as u64,
            kind: FileKind::ResourceFile,
            disk_path: cfg_path,
        },
    );
    files.insert(
        "evil.lua".to_owned(),
        IndexedFile {
            rel_path: "evil.lua".to_owned(),
            blake3_hex: evil_hex,
            size_bytes: evil_bytes.len() as u64,
            kind: FileKind::ResourceFile,
            disk_path: evil_path,
        },
    );

    // Strip any `\\?\` prefix on root_dir so root_dir is uncanonicalized while disk_path is canonicalized.
    let uncanon_root = {
        let s = cache_dir.to_string_lossy();
        std::path::PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned())
    };
    let bundle = ResourceBundle {
        root_dir: uncanon_root,
        manifest: parse_resource_toml("[resource]\nname = \"priv_canon\"\nversion = \"1.0.0\"\n").unwrap(),
        files,
        resolved_imports: BTreeMap::new(),
        compiled: None,
    };

    assert_eq!(bundle.read_verified_file("config.lua").unwrap(), cfg_bytes);
    assert!(bundle.read_verified_file("evil.lua").is_err());

    let _ = fs::remove_dir_all(&base);
}
