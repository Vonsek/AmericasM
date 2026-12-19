//! FiveM-style `fxmanifest.lua` import: conversion, rendering round trip, catalog discovery.

use std::fs;
use std::path::{Path, PathBuf};

use americasm_resources::{
    ResourceCatalog, convert_fxmanifest_dir, parse_resource_toml, render_resource_toml,
};

fn unique_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_fxmanifest_test_{label}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn sample_resource(root: &Path) {
    write(
        root,
        "fxmanifest.lua",
        r#"
fx_version 'cerulean'
game 'gta5'
lua54 'yes'
author 'Example Studio'
description 'Garage script'
version '1.4'

shared_scripts { '@ox_lib/init.lua', 'config.lua' }
client_scripts { 'client/*.lua' }
server_script 'server/main.lua'

ui_page 'html/index.html'
files { 'html/**/*' }

dependencies { '/server:5848', '/onesync', 'ox_lib' }
server_exports { 'GetGarage' }
provide 'garages'
"#,
    );
    write(root, "config.lua", "Config = {}");
    write(root, "client/main.lua", "print('client')");
    write(root, "client/menu.lua", "print('menu')");
    write(root, "server/main.lua", "print('server')");
    write(root, "html/index.html", "<!doctype html><html></html>");
    write(root, "html/css/style.css", "body { color: #fff; }");
    write(root, "html/js/app.js", "console.log('ui');");
}

#[test]
fn converts_globs_imports_and_dependencies() {
    let root = unique_temp_dir("convert");
    sample_resource(&root);

    let conv = convert_fxmanifest_dir(&root, "my_garage").unwrap();
    let m = &conv.manifest;
    assert_eq!(m.resource.api_version, 2);
    assert_eq!(m.resource.name, "my_garage");
    assert_eq!(m.resource.version, "1.4.0");
    assert_eq!(m.resource.author, "Example Studio");
    assert_eq!(m.scripts.shared, ["config.lua"]);
    assert_eq!(m.scripts.client, ["client/main.lua", "client/menu.lua"]);
    assert_eq!(m.scripts.server, ["server/main.lua"]);
    assert_eq!(m.nui.page.as_deref(), Some("html/index.html"));
    assert!(m.capabilities.nui);
    for f in ["html/index.html", "html/css/style.css", "html/js/app.js"] {
        assert!(m.nui.files.iter().any(|x| x == f), "missing {f}");
    }

    // ox_lib maps onto americasm-lib; the compat layer is always imported first.
    let deps: Vec<String> = m
        .resource
        .dependencies
        .iter()
        .map(|d| d.name.clone())
        .collect();
    assert!(deps.contains(&"americasm-lib".to_owned()), "{deps:?}");
    assert!(
        deps.contains(&"americasm-compat-fivem".to_owned()),
        "{deps:?}"
    );
    assert!(!deps.iter().any(|d| d.starts_with('/')));
    assert_eq!(
        m.imports.shared[0],
        "@americasm-compat-fivem/shared/compat.lua"
    );
    assert!(
        m.imports
            .shared
            .contains(&"@americasm-lib/init.lua".to_owned())
    );
    assert!(
        m.imports
            .server
            .contains(&"@americasm-compat-fivem/server/install.lua".to_owned())
    );
    // The named natives load between the compat shims and the installer that publishes them.
    let client_imports: Vec<&str> = m.imports.client.iter().map(String::as_str).collect();
    let at = |p: &str| client_imports.iter().position(|i| *i == p);
    let shims = at("@americasm-compat-fivem/client/compat.lua").expect("client compat import");
    let named =
        at("@americasm-compat-fivem/client/natives_named.lua").expect("named natives import");
    let install = at("@americasm-compat-fivem/client/install.lua").expect("client install import");
    assert!(shims < named && named < install, "{client_imports:?}");
    assert_eq!(m.exports.server[0].name, "GetGarage");

    assert!(
        conv.notes.iter().any(|n| n.contains("provide")),
        "{:?}",
        conv.notes
    );
    assert!(
        conv.notes.iter().any(|n| n.contains("/onesync")),
        "{:?}",
        conv.notes
    );

    // The rendered resource.toml reads back to the same manifest.
    let text = render_resource_toml(m, conv.runtime, &["header".to_owned()]);
    let reparsed = parse_resource_toml(&text).unwrap();
    assert_eq!(&reparsed, m);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn stream_folder_is_streamed_without_listing_files() {
    let root = unique_temp_dir("stream");
    sample_resource(&root);
    write(&root, "stream/cars/sultan.yft", "model");
    write(&root, "stream/cars/sultan.ytd", "textures");
    write(&root, "stream/notes.txt", "skip me");
    write(&root, "stream/evil.dll", "skip me");
    write(&root, "stream/.hidden", "skip me");

    let conv = convert_fxmanifest_dir(&root, "my_cars").unwrap();
    assert_eq!(conv.manifest.stream.dirs, ["stream"]);
    assert!(conv.manifest.capabilities.stream);
    let text = render_resource_toml(&conv.manifest, conv.runtime, &[]);
    fs::write(root.join("resource.toml"), &text).unwrap();
    assert_eq!(parse_resource_toml(&text).unwrap(), conv.manifest);

    let bundle = americasm_resources::ResourceBundle::load_from_dir(&root).unwrap();
    assert_eq!(
        bundle.manifest.stream.assets,
        ["stream/cars/sultan.yft", "stream/cars/sultan.ytd"]
    );
    assert_eq!(
        bundle.files["stream/cars/sultan.yft"].kind,
        americasm_resources::FileKind::StreamAsset
    );

    // Dropping in a new file only needs a reload, not a manifest edit.
    write(&root, "stream/peds/custom_ped.ydd", "ped");
    let reloaded = americasm_resources::ResourceBundle::load_from_dir(&root).unwrap();
    assert!(reloaded.files.contains_key("stream/peds/custom_ped.ydd"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn explicitly_listed_game_assets_in_stream_are_still_streamed() {
    let root = unique_temp_dir("listed_stream");
    write(
        &root,
        "fxmanifest.lua",
        r#"
fx_version 'cerulean'
game 'gta5'
files { 'stream/cars/car.ZFT', 'stream/maps/**/*', 'stream/clothes/*', 'ui/index.html' }
ui_page 'ui/index.html'
"#,
    );
    let game_assets = [
        "stream/cars/car.ZFT",
        "stream/maps/interior/room.ztyp",
        "stream/maps/interior/room.zmap",
        "stream/maps/interior/room.zbn",
        "stream/maps/legacy.ymap",
        "stream/clothes/jacket.zdd",
        "stream/clothes/jacket.ztd",
        "stream/clothes/jacket.zmt",
    ];
    for path in game_assets {
        write(&root, path, "asset fixture");
    }
    write(&root, "stream/maps/preview.png", "preview fixture");
    write(&root, "ui/index.html", "<!doctype html>");
    write(&root, "stream/cars/car.ztd", "unlisted texture fixture");

    let conv = convert_fxmanifest_dir(&root, "listed_stream").unwrap();
    let text = render_resource_toml(&conv.manifest, conv.runtime, &[]);
    fs::write(root.join("resource.toml"), &text).unwrap();
    let bundle = americasm_resources::ResourceBundle::load_from_dir(&root).unwrap();

    for path in game_assets.into_iter().chain(["stream/cars/car.ztd"]) {
        assert_eq!(
            bundle.files[path].kind,
            americasm_resources::FileKind::StreamAsset,
            "{path} must reach the engine streaming plan"
        );
    }
    for path in ["stream/maps/preview.png", "ui/index.html"] {
        assert_eq!(bundle.files[path].kind, americasm_resources::FileKind::NuiFile);
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn listed_game_data_files_are_never_nui_files() {
    let root = unique_temp_dir("game_data_not_nui");
    write(
        &root,
        "fxmanifest.lua",
        r#"
fx_version 'cerulean'
game 'gta5'
ui_page 'html/index.html'
files {
    'html/index.html',
    'data/vehicles.meta',
    'data/carcols.meta',
    'data/shop_ped_apparel.meta',
    'data/interiorproxies.meta',
    'data/audio/car_game.dat151.rel',
    'data/mymap.ytyp',
    'data/legacy.ymap',
    'html/handling.meta',
    'stream/props/pool.ttpf',
}
"#,
    );
    let data = [
        "data/vehicles.meta",
        "data/carcols.meta",
        "data/shop_ped_apparel.meta",
        "data/interiorproxies.meta",
        "data/audio/car_game.dat151.rel",
        "data/mymap.ytyp",
        "data/legacy.ymap",
        "html/handling.meta",
    ];
    for path in data {
        write(&root, path, "<CDataFileMgr__ContentsOfDataFileXml/>");
    }
    write(&root, "stream/props/pool.ttpf", "pool fixture");
    write(&root, "html/index.html", "<!doctype html>");

    let conv = convert_fxmanifest_dir(&root, "game_data").unwrap();
    let m = &conv.manifest;
    for path in data {
        assert!(
            !m.nui.files.iter().any(|f| f == path),
            "{path} is game data, not a NUI file: {:?}",
            m.nui.files
        );
        assert!(m.files.paths.iter().any(|f| f == path), "{path}: {:?}", m.files.paths);
    }
    assert!(
        m.stream.assets.iter().any(|f| f == "stream/props/pool.ttpf"),
        "a listed RAGE9 texture pool belongs to the stream loader: {:?}",
        m.stream.assets
    );

    let text = render_resource_toml(m, conv.runtime, &[]);
    fs::write(root.join("resource.toml"), &text).unwrap();
    let bundle = americasm_resources::ResourceBundle::load_from_dir(&root).unwrap();
    for path in data {
        assert_eq!(bundle.files[path].kind, americasm_resources::FileKind::ResourceFile, "{path}");
    }
    assert_eq!(
        bundle.files["stream/props/pool.ttpf"].kind,
        americasm_resources::FileKind::StreamAsset
    );
    assert_eq!(bundle.files["html/index.html"].kind, americasm_resources::FileKind::NuiFile);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn data_file_lines_and_map_flag_are_kept_in_resource_toml_and_indexed() {
    let root = unique_temp_dir("data_file_toml");
    write(
        &root,
        "fxmanifest.lua",
        r#"
fx_version 'cerulean'
game 'gta5'
this_is_a_map 'yes'
data_file 'VEHICLE_METADATA_FILE' 'data/vehicles.meta'
data_file 'CARCOLS_FILE' 'data/carcols.meta'
data_file 'VEHICLE_VARIATION_FILE' 'data/carvariations.meta'
data_file 'HANDLING_FILE' 'data/handling.meta'
data_file 'DLC_ITYP_REQUEST' 'stream/interior/room.ytyp'
data_file 'SHOP_PED_APPAREL_META_FILE' 'stream/clothes/mp_m_freemode_01_mymod.meta'
data_file 'PED_METADATA_FILE' 'data/peds.meta'
data_file 'INTERIOR_PROXY_ORDER_FILE' 'data/interiorproxies.meta'
data_file 'AUDIO_GAMEDATA' 'audio/mycar_game.dat'
"#,
    );
    let plain = [
        "data/vehicles.meta",
        "data/carcols.meta",
        "data/carvariations.meta",
        "data/handling.meta",
        "stream/clothes/mp_m_freemode_01_mymod.meta",
        "data/peds.meta",
        "data/interiorproxies.meta",
        "audio/mycar_game.dat",
    ];
    for path in plain {
        write(&root, path, "<CDataFileMgr__ContentsOfDataFileXml/>");
    }
    write(&root, "stream/interior/room.ytyp", "archetypes");
    write(&root, "stream/interior/room.zbn", "collision");

    let conv = convert_fxmanifest_dir(&root, "data_map").unwrap();
    let m = &conv.manifest;
    assert!(m.stream.is_map, "this_is_a_map 'yes' must be kept");
    let kinds: Vec<(&str, &str)> = m
        .stream
        .data_files
        .iter()
        .map(|d| (d.kind.as_str(), d.path.as_str()))
        .collect();
    assert_eq!(kinds.len(), 9, "{kinds:?}");
    assert_eq!(kinds[0], ("VEHICLE_METADATA_FILE", "data/vehicles.meta"));
    assert_eq!(kinds[4], ("DLC_ITYP_REQUEST", "stream/interior/room.ytyp"));
    assert_eq!(kinds[8], ("AUDIO_GAMEDATA", "audio/mycar_game.dat"));
    let notes = conv.notes.join("\n");
    assert!(!notes.contains("'this_is_a_map' (game data/map streaming)"), "{notes}");

    let text = render_resource_toml(m, conv.runtime, &[]);
    assert!(text.contains("is_map = true"), "{text}");
    assert!(
        text.contains(r#"{ kind = "DLC_ITYP_REQUEST", path = "stream/interior/room.ytyp" }"#),
        "{text}"
    );
    assert_eq!(&parse_resource_toml(&text).unwrap(), m);

    // Every data_file reaches players even without a files {} line; a streamed archetype
    // stays on the stream plan and a data .meta under stream/ is plain data.
    fs::write(root.join("resource.toml"), &text).unwrap();
    for (rel, body) in &conv.generated_files {
        write(&root, rel, body);
    }
    let bundle = americasm_resources::ResourceBundle::load_from_dir(&root).unwrap();
    for path in plain {
        let f = &bundle.files[path];
        assert_eq!(f.kind, americasm_resources::FileKind::ResourceFile, "{path}");
        let bytes = fs::read(root.join(path)).unwrap();
        assert_eq!(f.blake3_hex, blake3::hash(&bytes).to_hex().as_str(), "{path}");
    }
    for path in ["stream/interior/room.ytyp", "stream/interior/room.zbn"] {
        assert_eq!(bundle.files[path].kind, americasm_resources::FileKind::StreamAsset, "{path}");
    }
    assert_eq!(bundle.manifest.stream.data_files, m.stream.data_files);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn hand_written_data_files_are_confined_indexed_and_never_leak_server_files() {
    let root = unique_temp_dir("data_file_hand");
    write(&root, "data/handling.meta", "<CHandlingDataMgr/>");
    write(&root, "server/peds.meta", "<private/>");
    let toml = r#"[resource]
name = "dfh"
version = "1.0.0"

[stream]
this_is_a_map = true
data_files = [
    { kind = "handling_file", path = "data/handling.meta" },
    { kind = "PED_METADATA_FILE", path = "server/peds.meta" },
]
"#;
    write(&root, "resource.toml", toml);
    let bundle = americasm_resources::ResourceBundle::load_from_dir(&root).unwrap();
    assert!(bundle.manifest.stream.is_map);
    assert_eq!(bundle.manifest.stream.data_files[0].kind, "HANDLING_FILE");
    assert_eq!(
        bundle.files["data/handling.meta"].kind,
        americasm_resources::FileKind::ResourceFile
    );
    let server = &bundle.files["server/peds.meta"];
    assert_eq!(server.kind, americasm_resources::FileKind::ServerResourceFile);
    assert!(!bundle.client_files().any(|f| f.rel_path == "server/peds.meta"));

    for bad in [
        r#"{ kind = "HANDLING_FILE", path = "../outside.meta" }"#,
        r#"{ kind = "HANDLING_FILE", path = "C:\\Windows\\win.ini" }"#,
        r#"{ kind = "handling file", path = "data/handling.meta" }"#,
        r#"{ kind = "", path = "data/handling.meta" }"#,
        r#"{ path = "data/handling.meta" }"#,
    ] {
        let text = format!(
            "[resource]\nname = \"dfh\"\nversion = \"1.0.0\"\n[stream]\ndata_files = [{bad}]\n"
        );
        assert!(parse_resource_toml(&text).is_err(), "{bad} must be refused");
    }

    // A data_file that is not on disk refuses the resource instead of shipping a hole.
    write(
        &root,
        "resource.toml",
        "[resource]\nname = \"dfh\"\nversion = \"1.0.0\"\n[stream]\ndata_files = [{ kind = \"CARCOLS_FILE\", path = \"data/missing.meta\" }]\n",
    );
    assert!(americasm_resources::ResourceBundle::load_from_dir(&root).is_err());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn js_only_resources_select_the_js_runtime() {
    let root = unique_temp_dir("js");
    write(
        &root,
        "fxmanifest.lua",
        "fx_version 'cerulean'\ngame 'gta5'\nclient_script 'client.js'\nserver_script 'server.js'\n",
    );
    write(&root, "client.js", "");
    write(&root, "server.js", "");
    let conv = convert_fxmanifest_dir(&root, "jsres").unwrap();
    assert_eq!(conv.runtime, Some("js"));
    assert!(
        conv.manifest.imports.is_empty(),
        "JS resources skip the Lua compat imports"
    );
    let text = render_resource_toml(&conv.manifest, conv.runtime, &[]);
    assert!(text.contains("runtime = \"js\""));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn legacy_resource_lua_and_path_traversal() {
    let root = unique_temp_dir("legacy");
    write(
        &root,
        "__resource.lua",
        "resource_manifest_version '44febabe-d386-4d18-afbe-5e627f4af937'\nclient_script 'cl.lua'\n",
    );
    write(&root, "cl.lua", "");
    let conv = convert_fxmanifest_dir(&root, "legacy").unwrap();
    assert_eq!(conv.source_file, "__resource.lua");
    assert_eq!(conv.manifest.scripts.client, ["cl.lua"]);

    write(
        &root,
        "fxmanifest.lua",
        "fx_version 'cerulean'\nclient_script '../../outside.lua'\n",
    );
    assert!(convert_fxmanifest_dir(&root, "legacy").is_err());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn provide_resolves_only_unambiguous_missing_names() {
    let mut manifests = std::collections::BTreeMap::new();
    for name in ["first", "second"] {
        let provider = parse_resource_toml(&format!(
            "[resource]\nname = '{name}'\nversion = '1.0.0'\nprovides = ['legacy']\n"
        )).unwrap();
        manifests.insert(name.to_owned(), provider);
    }
    let target = ["legacy".to_owned()];
    let error = americasm_resources::resolve_start_order(&manifests, &target).unwrap_err();
    assert!(error.to_string().contains("multiple providers"), "{error}");
    let real = parse_resource_toml("[resource]\nname = 'legacy'\nversion = '1.0.0'\n").unwrap();
    manifests.insert("legacy".into(), real);
    assert_eq!(americasm_resources::resolve_start_order(&manifests, &target).unwrap(), target);
}

#[test]
fn provide_resolves_dependencies_after_manifest_round_trip() {
    let root = unique_temp_dir("provide");
    let provider = root.join("replacement");
    write(&provider, "fxmanifest.lua", "fx_version 'cerulean'\ngame 'gta5'\nversion '1.0.0'\nprovide 'legacy'\nserver_script 'main.js'");
    write(&provider, "main.js", "");
    write(&root, "consumer/resource.toml", "[resource]\nname = \"consumer\"\nversion = \"1.0.0\"\ndependencies = [\"legacy\"]\n[scripts]\nserver = [\"main.lua\"]\n");
    write(&root, "consumer/main.lua", "");
    let mut catalog = ResourceCatalog::new(&root);
    for _ in 0..2 {
        let (_, errors) = catalog.refresh();
        assert!(errors.is_empty(), "{errors:?}");
        let manifests = catalog.discovered().iter()
            .map(|(name, bundle)| (name.clone(), bundle.manifest.clone()))
            .collect();
        let order = americasm_resources::resolve_start_order(&manifests, &["consumer".into()]).unwrap();
        assert_eq!(order, ["replacement", "consumer"]);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn catalog_imports_fxmanifest_and_scans_category_folders() {
    let resources = unique_temp_dir("catalog");
    // Native resource at the top level.
    write(
        &resources,
        "native-res/resource.toml",
        "[resource]\nname = \"native-res\"\nversion = \"1.0.0\"\n\n[scripts]\nserver = [\"s.lua\"]\n",
    );
    write(&resources, "native-res/s.lua", "");
    // FiveM resource inside a [category] folder; its dependency is satisfied by a stub.
    sample_resource(&resources.join("[garages]").join("my_garage"));
    // Category folders are not resources themselves.
    write(&resources, "[garages]/README.txt", "category");

    let mut catalog = ResourceCatalog::new(&resources);
    let (count, errors) = catalog.refresh();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(count, 2);
    assert!(catalog.discovered().contains_key("my_garage"));
    let generated = resources.join("[garages]/my_garage/resource.toml");
    let text = fs::read_to_string(&generated).unwrap();
    assert!(text.starts_with("# Generated by AmericasM from fxmanifest.lua"));

    // A second refresh reads the generated file instead of regenerating it.
    fs::write(&generated, text.replace("Garage script", "Edited by owner")).unwrap();
    let (count2, errors2) = catalog.refresh();
    assert_eq!(count2, 2);
    assert!(errors2.is_empty(), "{errors2:?}");
    assert_eq!(
        catalog.discovered()["my_garage"]
            .manifest
            .resource
            .description,
        "Edited by owner"
    );

    // Disabled import leaves FiveM-only folders alone.
    let fresh = unique_temp_dir("catalog_off");
    sample_resource(&fresh.join("other_res"));
    let mut off = ResourceCatalog::new(&fresh);
    off.set_import_fxmanifest(false);
    assert_eq!(off.refresh().0, 0);
    assert!(!fresh.join("other_res/resource.toml").exists());

    let _ = fs::remove_dir_all(&resources);
    let _ = fs::remove_dir_all(&fresh);
}

#[test]
fn framework_resources_import_the_bridge_once() {
    let esx = unique_temp_dir("esx");
    write(
        &esx,
        "fxmanifest.lua",
        r#"
fx_version 'cerulean'
game 'gta5'
shared_scripts { '@es_extended/imports.lua', '@es_extended/locale.lua', 'locales/*.lua' }
server_script 'server.lua'
dependency 'es_extended'
"#,
    );
    write(&esx, "locales/en.lua", "Locales['en'] = {}");
    write(
        &esx,
        "server.lua",
        "ESX.RegisterServerCallback('a', function(s, cb) cb(1) end)",
    );
    let conv = convert_fxmanifest_dir(&esx, "esx-shop").unwrap();
    let shared = &conv.manifest.imports.shared;
    assert_eq!(
        shared,
        &vec![
            "@americasm-compat-fivem/shared/compat.lua".to_owned(),
            "@americasm-compat-fivem/shared/cfxlua.lua".to_owned(),
            "@americasm-compat-framework/shared/framework.lua".to_owned(),
            "@americasm-compat-framework/shared/locale.lua".to_owned(),
        ]
    );
    let deps: Vec<String> = conv
        .manifest
        .resource
        .dependencies
        .iter()
        .map(|d| d.name.clone())
        .collect();
    assert_eq!(
        deps.iter()
            .filter(|d| *d == "americasm-compat-framework")
            .count(),
        1
    );
    assert!(!deps.iter().any(|d| d == "es_extended"));

    // QBCore resources usually declare nothing; the script call is enough.
    let qb = unique_temp_dir("qb");
    write(
        &qb,
        "fxmanifest.lua",
        "fx_version 'cerulean'\ngame 'gta5'\nclient_script 'client.lua'\n",
    );
    write(
        &qb,
        "client.lua",
        "local QBCore = exports['qb-core']:GetCoreObject()",
    );
    let conv = convert_fxmanifest_dir(&qb, "qb-hud").unwrap();
    assert!(
        conv.manifest
            .imports
            .shared
            .contains(&"@americasm-compat-framework/shared/framework.lua".to_owned())
    );

    // A plain resource gets no bridge.
    let plain = unique_temp_dir("plain");
    write(
        &plain,
        "fxmanifest.lua",
        "fx_version 'cerulean'\ngame 'gta5'\nclient_script 'client.lua'\n",
    );
    write(&plain, "client.lua", "print('hi')");
    let conv = convert_fxmanifest_dir(&plain, "plain").unwrap();
    assert!(
        !conv
            .manifest
            .imports
            .shared
            .iter()
            .any(|i| i.contains("compat-framework"))
    );
    for dir in [esx, qb, plain] {
        let _ = fs::remove_dir_all(dir);
    }
}

#[test]
fn mysql_resources_get_the_mysql_api_and_database_access() {
    // oxmysql style: the lib is listed as a server script and the dependency is declared.
    let ox = unique_temp_dir("ox");
    write(
        &ox,
        "fxmanifest.lua",
        r#"
fx_version 'cerulean'
game 'gta5'
server_scripts { '@oxmysql/lib/MySQL.lua', 'server.lua' }
client_script 'client.lua'
dependency 'oxmysql'
"#,
    );
    write(
        &ox,
        "server.lua",
        "MySQL.query('SELECT 1 FROM users', {}, function() end)",
    );
    write(&ox, "client.lua", "print('client')");
    let conv = convert_fxmanifest_dir(&ox, "ox-shop").unwrap();
    assert_eq!(
        conv.manifest.imports.server,
        vec![
            "@americasm-compat-fivem/server/compat.lua".to_owned(),
            "@americasm-compat-fivem/server/install.lua".to_owned(),
            "@americasm-mysql/lib/MySQL.lua".to_owned(),
        ]
    );
    assert!(
        !conv
            .manifest
            .imports
            .client
            .iter()
            .any(|i| i.contains("mysql"))
    );
    assert!(conv.manifest.capabilities.db);
    let deps: Vec<String> = conv
        .manifest
        .resource
        .dependencies
        .iter()
        .map(|d| d.name.clone())
        .collect();
    assert_eq!(deps.iter().filter(|d| *d == "americasm-mysql").count(), 1);
    assert!(!deps.iter().any(|d| d == "oxmysql"));
    assert!(
        !conv.notes.iter().any(|n| n.contains("no MySQL driver")),
        "{:?}",
        conv.notes
    );

    // ghmattimysql style: nothing declared, only an export call in a script.
    let gh = unique_temp_dir("gh");
    write(
        &gh,
        "fxmanifest.lua",
        "fx_version 'cerulean'\ngame 'gta5'\nserver_script 'server.lua'\n",
    );
    write(
        &gh,
        "server.lua",
        "exports.ghmattimysql:execute('SELECT * FROM bans', {}, function(r) end)",
    );
    let conv = convert_fxmanifest_dir(&gh, "gh-bans").unwrap();
    assert!(
        conv.manifest
            .imports
            .server
            .contains(&"@americasm-mysql/lib/MySQL.lua".to_owned())
    );
    assert!(conv.manifest.capabilities.db);

    // A resource without MySQL gets neither.
    let plain = unique_temp_dir("nosql");
    write(
        &plain,
        "fxmanifest.lua",
        "fx_version 'cerulean'\ngame 'gta5'\nserver_script 'server.lua'\n",
    );
    write(&plain, "server.lua", "print('hi')");
    let conv = convert_fxmanifest_dir(&plain, "plain").unwrap();
    assert!(
        !conv
            .manifest
            .imports
            .server
            .iter()
            .any(|i| i.contains("mysql"))
    );
    assert!(!conv.manifest.capabilities.db);
    for dir in [ox, gh, plain] {
        let _ = fs::remove_dir_all(dir);
    }
}

#[test]
fn data_files_list_vehicles_meta_names_and_report_other_types() {
    let pack = unique_temp_dir("cars");
    write(
        &pack,
        "fxmanifest.lua",
        r#"
fx_version 'cerulean'
game 'gta5'
files { 'data/**/*.meta' }
data_file 'HANDLING_FILE' 'data/handling.meta'
data_file 'VEHICLE_METADATA_FILE' 'data/**/vehicles.meta'
data_file 'CARCOLS_FILE' 'data/missing.meta'
client_script 'vehicle_names.lua'
"#,
    );
    write(
        &pack,
        "vehicle_names.lua",
        "AddTextEntry('MYCAR', 'My Car')",
    );
    write(&pack, "data/handling.meta", "<CHandlingDataMgr/>");
    write(
        &pack,
        "data/mycar/vehicles.meta",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<CVehicleModelInfo__InitDataList>
  <InitDatas>
    <Item>
      <modelName>MyCar</modelName>
      <txdName>mycar</txdName>
      <handlingId>MYCAR</handlingId>
      <gameName>MYCAR</gameName>
      <vehicleMakeName>TRUFFADE</vehicleMakeName>
      <type>VEHICLE_TYPE_CAR</type>
      <vehicleClass>VC_SUPER</vehicleClass>
      <drivers><Item><driverName>S_M_Y_Cop_01</driverName></Item></drivers>
    </Item>
    <Item>
      <modelName>mybike</modelName>
      <gameName>MYBIKE</gameName>
      <type>VEHICLE_TYPE_BIKE</type>
    </Item>
  </InitDatas>
</CVehicleModelInfo__InitDataList>"#,
    );
    let conv = convert_fxmanifest_dir(&pack, "my-cars").unwrap();
    assert_eq!(
        conv.manifest.scripts.shared,
        vec!["americasm_data_files.lua".to_owned()]
    );
    let (rel, script) = conv
        .generated_files
        .iter()
        .find(|(rel, _)| rel == "americasm_data_files.lua")
        .expect("generated data file script");
    assert_eq!(rel, "americasm_data_files.lua");
    assert!(script.contains(r#"{ model = "mycar", name = "MYCAR", make = "TRUFFADE", handling = "MYCAR", type = "VEHICLE_TYPE_CAR", class = "VC_SUPER" }"#), "{script}");
    assert!(script.contains(r#"model = "mybike""#), "{script}");
    assert!(
        script.contains(r#"kind = "HANDLING_FILE", path = "data/handling.meta""#),
        "{script}"
    );
    let notes = conv.notes.join("\n");
    assert!(notes.contains("2 vehicle name(s) known"), "{notes}");
    assert!(notes.contains("handling data is not loaded yet"), "{notes}");
    assert!(!notes.contains("has no AmericasM equivalent"), "{notes}");
    let _ = fs::remove_dir_all(pack);
}

#[test]
fn data_file_types_parse_entries_and_are_reported_not_applied() {
    use americasm_resources::parse_data_file_summary as sum;
    let names = |kind: &str, xml: &str| sum(kind, xml).unwrap().names;
    assert_eq!(
        names(
            "HANDLING_FILE",
            "<CHandlingDataMgr><HandlingData><Item type=\"CHandlingData\"><handlingName>MYCAR</handlingName><fMass value=\"1500.0\"/></Item><Item type=\"CHandlingData\"><handlingName>MYBIKE</handlingName></Item></HandlingData></CHandlingDataMgr>"
        ),
        ["MYCAR", "MYBIKE"]
    );
    assert_eq!(
        names("CARCOLS_FILE", "<CVehicleModelInfoVarGlobal><Kits><Item><kitName>1000_mycar_modkit</kitName></Item></Kits></CVehicleModelInfoVarGlobal>"),
        ["1000_mycar_modkit"]
    );
    assert_eq!(
        names("VEHICLE_VARIATION_FILE", "<CVehicleModelInfoVariation><variationData><Item><modelName>mycar</modelName><colors/></Item></variationData></CVehicleModelInfoVariation>"),
        ["mycar"]
    );
    // Ammo names are skipped; duplicates collapse.
    assert_eq!(
        names("WEAPONINFO_FILE", "<CWeaponInfoBlob><Infos><Item><Infos><Item type=\"CAmmoInfo\"><Name>AMMO_X</Name></Item></Infos><Infos><Item type=\"CWeaponInfo\"><Name>WEAPON_MYGUN</Name></Item><Item><Name>WEAPON_MYGUN</Name></Item></Infos></Item></Infos></CWeaponInfoBlob>"),
        ["WEAPON_MYGUN"]
    );
    assert!(sum("HANDLING_FILE", "not xml").unwrap().names.is_empty());
    assert!(sum("AUDIO_GAMEDATA", "<a/>").is_none());

    let pack = unique_temp_dir("datatypes");
    write(
        &pack,
        "fxmanifest.lua",
        "fx_version 'cerulean'\nfiles { 'data/*.meta' }\ndata_file 'HANDLING_FILE' 'data/handling.meta'\ndata_file 'WEAPONINFO_FILE' 'data/weapons.meta'\ndata_file 'CARCOLS_FILE' 'data/carcols.meta'\ndata_file 'VEHICLE_VARIATION_FILE' 'data/carvariations.meta'\n",
    );
    write(&pack, "data/handling.meta", "<CHandlingDataMgr><handlingName>MYCAR</handlingName></CHandlingDataMgr>");
    write(&pack, "data/weapons.meta", "<Item><Name>WEAPON_MYGUN</Name></Item>");
    write(&pack, "data/carcols.meta", "<Kits><Item><kitName>k1</kitName></Item></Kits>");
    write(&pack, "data/carvariations.meta", "<Item><modelName>mycar</modelName></Item>");
    let conv = convert_fxmanifest_dir(&pack, "my-data").unwrap();
    let notes = conv.notes.join("\n");
    for needle in [
        "1 handling entries parsed (MYCAR); applied: no",
        "1 weapon entries parsed (WEAPON_MYGUN); applied: no",
        "1 kit entries parsed (k1); applied: no",
        "1 variation entries parsed (mycar); applied: no",
    ] {
        assert!(notes.contains(needle), "missing {needle} in {notes}");
    }
    let _ = fs::remove_dir_all(pack);
}

#[test]
fn polyzone_imports_load_the_stand_in() {
    let root = unique_temp_dir("polyzone");
    write(
        &root,
        "fxmanifest.lua",
        r#"
fx_version 'cerulean'
game 'gta5'
client_scripts { '@PolyZone/client.lua', '@PolyZone/BoxZone.lua', 'client.lua' }
dependency 'PolyZone'
"#,
    );
    write(&root, "client.lua", "print('zones')");
    let conv = convert_fxmanifest_dir(&root, "zones").unwrap();
    let m = &conv.manifest;
    assert!(
        m.imports
            .client
            .contains(&"@americasm-polyzone/client.lua".to_owned()),
        "{:?}",
        m.imports.client
    );
    assert!(
        m.imports
            .client
            .contains(&"@americasm-polyzone/BoxZone.lua".to_owned())
    );
    assert!(
        m.resource
            .dependencies
            .iter()
            .any(|d| d.name == "americasm-polyzone")
    );
}

#[test]
fn qbx_core_imports_load_the_framework_bridge() {
    let root = unique_temp_dir("qbx");
    write(
        &root,
        "fxmanifest.lua",
        r#"
fx_version 'cerulean'
game 'gta5'
shared_scripts { '@ox_lib/init.lua', '@qbx_core/modules/lib.lua' }
client_scripts { '@qbx_core/modules/playerdata.lua', 'client.lua' }
server_scripts { 'server.lua' }
dependencies { 'ox_lib', 'qbx_core' }
"#,
    );
    write(&root, "client.lua", "print(QBX.PlayerData.job)");
    write(&root, "server.lua", "local p = exports.qbx_core:GetPlayer(source)");
    let conv = convert_fxmanifest_dir(&root, "qbxjob").unwrap();
    let m = &conv.manifest;
    let framework = "@americasm-compat-framework/shared/framework.lua".to_owned();
    assert_eq!(
        m.imports.shared.iter().filter(|i| **i == framework).count(),
        1,
        "{:?}",
        m.imports.shared
    );
    assert!(m.imports.client.contains(&framework), "{:?}", m.imports.client);
    assert!(
        m.resource
            .dependencies
            .iter()
            .any(|d| d.name == "americasm-compat-framework")
    );
    assert!(!m.resource.dependencies.iter().any(|d| d.name == "qbx_core"));
}

#[test]
fn csharp_client_assemblies_are_left_out_and_server_ones_kept() {
    let root = unique_temp_dir("cfxdll");
    write(
        &root,
        "fxmanifest.lua",
        r#"
fx_version 'cerulean'
game 'gta5'
client_script 'Shop.Client.net.dll'
server_script 'Shop.Server.net.dll'
"#,
    );
    write(&root, "Shop.Client.net.dll", "");
    write(&root, "Shop.Server.net.dll", "");
    let conv = convert_fxmanifest_dir(&root, "cfxshop").unwrap();
    let m = &conv.manifest;
    assert!(m.scripts.client.is_empty(), "{:?}", m.scripts.client);
    assert_eq!(m.scripts.server, vec!["Shop.Server.net.dll".to_owned()]);
    assert!(conv.notes.iter().any(|n| n.contains("C# client script")), "{:?}", conv.notes);
}

#[test]
fn dot_slash_ui_page_and_loadscreen_convert_and_validate() {
    let root = unique_temp_dir("dotslash");
    write(
        &root,
        "fxmanifest.lua",
        "fx_version 'cerulean'\ngame 'gta5'\nui_page './html/index.html'\nloadscreen './html/load.html'\nfiles { './html/*' }\n",
    );
    write(&root, "html/index.html", "<!doctype html><html></html>");
    write(&root, "html/load.html", "<!doctype html><html></html>");
    let conv = convert_fxmanifest_dir(&root, "dotslash").unwrap();
    assert_eq!(conv.manifest.nui.page.as_deref(), Some("html/index.html"));
    assert_eq!(conv.manifest.nui.loadscreen.as_deref(), Some("html/load.html"));
    let mut m = conv.manifest.clone();
    m.validate().unwrap();
}

#[test]
fn unedited_generated_toml_follows_fxmanifest_and_new_build_files() {
    let res = unique_temp_dir("regen");
    write(
        &res,
        "fxmanifest.lua",
        "fx_version 'cerulean'\ngame 'gta5'\nui_page 'web/index.html'\nfiles { 'web/**' }\nclient_script 'client.lua'\n",
    );
    write(&res, "client.lua", "print('c')");
    write(&res, "web/index.html", "<!doctype html><html></html>");
    write(&res, "web/assets/index-AAA.js", "console.log(1)");
    let root = res.parent().unwrap().to_path_buf();
    let name = res.file_name().unwrap().to_string_lossy().to_string();
    let mut catalog = americasm_resources::ResourceCatalog::new(&root);
    catalog.refresh();
    assert!(catalog.discovered().contains_key(&name), "first import");

    // A web rebuild renames the hashed bundle: the generated toml follows.
    std::fs::remove_file(res.join("web/assets/index-AAA.js")).unwrap();
    write(&res, "web/assets/index-BBB.js", "console.log(2)");
    let mut catalog = americasm_resources::ResourceCatalog::new(&root);
    catalog.refresh();
    let files = &catalog.discovered()[&name].files;
    assert!(files.contains_key("web/assets/index-BBB.js"));
    assert!(!files.contains_key("web/assets/index-AAA.js"));

    // An owner edit is never overwritten.
    let edited = std::fs::read_to_string(res.join("resource.toml")).unwrap() + "\n# mine\n";
    std::fs::write(res.join("resource.toml"), &edited).unwrap();
    write(&res, "web/assets/index-CCC.js", "console.log(3)");
    let mut catalog = americasm_resources::ResourceCatalog::new(&root);
    catalog.refresh();
    assert_eq!(std::fs::read_to_string(res.join("resource.toml")).unwrap(), edited);
}

#[test]
fn spawnmanager_dependency_maps_to_americasm_spawnmanager() {
    assert_eq!(
        americasm_resources::fxmanifest::alias_for_dependency("spawnmanager"),
        Some("americasm-spawnmanager")
    );
}

#[test]
fn script_spawnmanager_export_adds_americasm_spawnmanager_dependency() {
    let root = unique_temp_dir("spawnmanager_export");
    write(
        &root,
        "fxmanifest.lua",
        "fx_version 'cerulean'\ngame 'gta5'\nclient_script 'client.lua'\n",
    );
    write(
        &root,
        "client.lua",
        "AddEventHandler('onPlayerReady', function() exports.spawnmanager:setAutoSpawn(false) end)",
    );
    let conv = convert_fxmanifest_dir(&root, "ems-job").unwrap();
    let deps: Vec<&str> = conv
        .manifest
        .resource
        .dependencies
        .iter()
        .map(|d| d.name.as_str())
        .collect();
    assert_eq!(
        deps.iter().filter(|d| **d == "americasm-spawnmanager").count(),
        1,
        "expected americasm-spawnmanager dependency in {deps:?}"
    );
}

#[test]
fn files_lua_and_data_entries_do_not_become_nui_files() {
    let root = unique_temp_dir("files_non_nui");
    write(
        &root,
        "fxmanifest.lua",
        r#"
fx_version 'cerulean'
game 'gta5'
ui_page 'html/medal.html'
files {
    'imports.lua',
    'imports/**/client.lua',
    'imports/**/shared.lua',
    'locales/en.json',
    'html/medal.html',
    'html/medal.js',
    'html/locales/en.json',
}
"#,
    );
    write(&root, "imports.lua", "return {}");
    write(&root, "imports/nui/client.lua", "return {}");
    write(&root, "imports/colors/shared.lua", "return {}");
    write(&root, "locales/en.json", "{\"hello\":\"world\"}");
    write(&root, "html/medal.html", "<!doctype html><html></html>");
    write(&root, "html/medal.js", "console.log('ok');");
    write(&root, "html/locales/en.json", "{\"ui\":\"ok\"}");

    let conv = convert_fxmanifest_dir(&root, "lib_demo").unwrap();
    let m = &conv.manifest;
    for path in [
        "imports.lua",
        "imports/nui/client.lua",
        "imports/colors/shared.lua",
        "locales/en.json",
    ] {
        assert!(
            !m.nui.files.iter().any(|f| f == path),
            "{path} must not be classified as nui.files: {:?}",
            m.nui.files
        );
        assert!(
            m.files.paths.iter().any(|f| f == path),
            "{path} must be classified under [files].paths: {:?}",
            m.files.paths
        );
    }
    for path in ["html/medal.html", "html/medal.js", "html/locales/en.json"] {
        assert!(
            m.nui.files.iter().any(|f| f == path),
            "{path} must remain in nui.files: {:?}",
            m.nui.files
        );
    }

    let text = render_resource_toml(m, conv.runtime, &[]);
    fs::write(root.join("resource.toml"), &text).unwrap();
    let reparsed = parse_resource_toml(&text).unwrap();
    assert_eq!(&reparsed, m);

    let bundle = americasm_resources::ResourceBundle::load_from_dir(&root).unwrap();
    assert_eq!(
        bundle.files["imports.lua"].kind,
        americasm_resources::FileKind::ResourceFile
    );
    assert_eq!(
        bundle.files["locales/en.json"].kind,
        americasm_resources::FileKind::ResourceFile
    );
    assert_eq!(
        bundle.files["html/medal.html"].kind,
        americasm_resources::FileKind::NuiFile
    );
    assert_eq!(
        bundle.files["html/locales/en.json"].kind,
        americasm_resources::FileKind::NuiFile
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn esx_lib_and_es_extended_wrapper_imports_rewrite_and_validate() {
    let root = unique_temp_dir("esx_wrapper_alias");
    write(
        &root,
        "fxmanifest.lua",
        r#"
fx_version 'cerulean'
game 'gta5'
shared_script '@esx_lib/imports.lua'
server_script '@esx_lib/imports/catalog/bootstrap.lua'
client_scripts {
    '@es_extended/imports.lua',
    '@es_extended/client/modules/wrapper.lua',
    'client/main.lua',
}
dependency 'es_extended'
"#,
    );
    write(&root, "client/main.lua", "print('menu')");

    let conv = convert_fxmanifest_dir(&root, "esx_menu_dialog").unwrap();
    let m = &conv.manifest;
    let deps: Vec<&str> = m.resource.dependencies.iter().map(|d| d.name.as_str()).collect();
    assert!(deps.contains(&"americasm-lib"), "{deps:?}");
    assert!(deps.contains(&"americasm-compat-framework"), "{deps:?}");
    assert!(!deps.contains(&"esx_lib"), "{deps:?}");
    assert!(!deps.contains(&"es_extended"), "{deps:?}");
    assert!(
        m.imports.shared.iter().any(|i| i == "@americasm-lib/init.lua"),
        "{:?}",
        m.imports.shared
    );
    assert!(
        m.imports
            .server
            .iter()
            .any(|i| i == "@americasm-lib/shared/esx_catalog.lua"),
        "{:?}",
        m.imports.server
    );
    assert!(
        m.imports
            .client
            .iter()
            .any(|i| i == "@americasm-compat-framework/client/wrapper.lua"),
        "{:?}",
        m.imports.client
    );
    let mut validated = m.clone();
    validated.validate().unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn server_lua_modules_not_in_files_are_indexed_as_server_resource_files() {
    let root = unique_temp_dir("server_modules");
    write(
        &root,
        "fxmanifest.lua",
        r#"
fx_version 'cerulean'
game 'gta5'
server_scripts { 'server/main.lua' }
client_scripts { 'client/main.lua' }
files { 'client/module/**/*.lua' }
"#,
    );
    write(&root, "server/main.lua", "print('server')");
    write(&root, "server/service/util.lua", "return { ok = true }");
    write(&root, "server/module/runtimeConfig/main.lua", "return function() return {} end");
    write(&root, "client/main.lua", "print('client')");
    write(&root, "client/module/nui/util.lua", "return {}");
    write(&root, "web/src/helper.lua", "return {}");

    let conv = convert_fxmanifest_dir(&root, "esx_wl_demo").unwrap();
    let m = &conv.manifest;
    for path in ["server/service/util.lua", "server/module/runtimeConfig/main.lua"] {
        assert!(
            m.files.paths.iter().any(|p| p == path),
            "{path} must be indexed under [files].paths: {:?}",
            m.files.paths
        );
        assert!(
            !m.scripts.server.iter().any(|p| p == path),
            "{path} must not be auto-executed as [scripts].server"
        );
        assert!(
            !m.nui.files.iter().any(|p| p == path),
            "{path} must not be placed in [nui].files"
        );
    }
    assert!(
        !m.files.paths.iter().any(|p| p == "web/src/helper.lua"),
        "non-server unlisted .lua outside files{{}} must not be added: {:?}",
        m.files.paths
    );

    let text = render_resource_toml(m, conv.runtime, &[]);
    fs::write(root.join("resource.toml"), &text).unwrap();
    let bundle = americasm_resources::ResourceBundle::load_from_dir(&root).unwrap();
    assert_eq!(
        bundle.files["server/service/util.lua"].kind,
        americasm_resources::FileKind::ServerResourceFile
    );
    assert!(
        !bundle.files["server/service/util.lua"]
            .kind
            .is_client_downloadable()
    );
    assert_eq!(
        bundle.files["client/module/nui/util.lua"].kind,
        americasm_resources::FileKind::ResourceFile
    );

    let _ = fs::remove_dir_all(&root);
}
