//! In-memory (protected) resources: the loader reads them without any file on disk, and the
//! normal folder path is untouched.

use std::fs;
use std::path::PathBuf;

use americasm_resources::overlay::{self, OverlayError};
use americasm_resources::{FileKind, ResourceBundle, ResourceCatalog};

const TOML: &str = r#"[resource]
api_version = 2
name = "paid-shop"
version = "1.0.0"
author = "Someone"
description = "A paid resource."

[scripts]
server = ["server/main.lua"]
client = ["client/main.lua"]
"#;

fn files() -> Vec<(String, Vec<u8>)> {
    vec![
        ("resource.toml".to_owned(), TOML.as_bytes().to_vec()),
        (
            "server/main.lua".to_owned(),
            b"print('server secret')".to_vec(),
        ),
        (
            "client/main.lua".to_owned(),
            b"print('client part')".to_vec(),
        ),
    ]
}

fn temp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("am-overlay-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn a_protected_resource_loads_with_nothing_on_disk() {
    let scope = overlay::Scope::default();
    let dir = temp("load");
    let root = dir.join("paid-shop");
    scope.register(&root, files()).unwrap();
    assert!(!root.exists(), "nothing is written to disk");

    let bundle = ResourceBundle::load_from_dir(&root).unwrap();
    assert_eq!(bundle.name(), "paid-shop");
    assert_eq!(bundle.files["server/main.lua"].kind, FileKind::ServerScript);
    let src = bundle.load_server_script_sources().unwrap();
    assert_eq!(
        src,
        vec![(
            "server/main.lua".to_owned(),
            "print('server secret')".to_owned()
        )]
    );
    assert_eq!(
        bundle.read_verified_file("client/main.lua").unwrap(),
        b"print('client part')".to_vec()
    );
    // The hash index matches the bytes, so clients can verify what they download.
    assert_eq!(
        bundle.files["server/main.lua"].blake3_hex,
        blake3::hash(b"print('server secret')").to_hex().to_string()
    );
    assert!(bundle.read_verified_file("../x").is_err());
    assert!(bundle.read_verified_file("missing.lua").is_err());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_catalog_finds_protected_resources_next_to_real_ones() {
    let dir = temp("catalog");
    let real = dir.join("plain");
    fs::create_dir_all(real.join("server")).unwrap();
    fs::write(
        real.join("resource.toml"),
        TOML.replace("paid-shop", "plain")
            .replace("client = [\"client/main.lua\"]\n", ""),
    )
    .unwrap();
    fs::write(real.join("server/main.lua"), "print('plain')").unwrap();
    let mut catalog = ResourceCatalog::new(&dir);
    catalog
        .overlays()
        .register(&dir.join("paid-shop"), files())
        .unwrap();
    let (count, errors) = catalog.refresh();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(count, 2);
    assert!(catalog.discovered().contains_key("paid-shop"));
    assert!(catalog.discovered().contains_key("plain"));
    // The plain one still reads from its real file.
    let plain = &catalog.discovered()["plain"];
    assert_eq!(
        plain.read_verified_file("server/main.lua").unwrap(),
        b"print('plain')".to_vec()
    );

    // Forgetting the overlay removes it on the next scan.
    catalog.overlays().unregister(&dir.join("paid-shop"));
    let (count, _) = catalog.refresh();
    assert_eq!(count, 1);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn files_the_engine_or_a_runtime_must_open_by_path_are_refused() {
    let scope = overlay::Scope::default();
    let root = temp("refuse").join("r");
    for bad in [
        "stream/car.zft",
        "bin/x.dll",
        "server/main.js",
        "server/main.ts",
    ] {
        let mut f = files();
        f.push((bad.to_owned(), vec![1]));
        assert_eq!(
            scope.register(&root, f),
            Err(OverlayError::Unsupported(bad.to_owned())),
            "{bad}"
        );
    }
    let mut f = files();
    f.push(("../escape.lua".to_owned(), vec![1]));
    assert!(matches!(
        scope.register(&root, f),
        Err(OverlayError::UnsafePath(_))
    ));
    assert_eq!(scope.register(&root, vec![]), Err(OverlayError::NoManifest));
    assert!(
        scope.roots().is_empty(),
        "a refused resource is not registered"
    );
}

#[test]
fn a_manifest_that_lists_stream_assets_is_refused_at_index_time() {
    let scope = overlay::Scope::default();
    let root = temp("stream").join("paid-shop");
    let toml = format!("{TOML}\n[stream]\nassets = [\"server/main.lua\"]\n");
    let mut f = files();
    f[0].1 = toml.into_bytes();
    scope.register(&root, f).unwrap();
    assert!(ResourceBundle::load_from_dir(&root).is_err());
}

#[test]
fn with_nothing_registered_reads_are_exactly_the_old_ones() {
    let scope = overlay::Scope::default();
    let dir = temp("plain");
    let f = dir.join("a.txt");
    fs::write(&f, b"hello").unwrap();
    assert_eq!(
        americasm_resources::private_cache::read(&f).unwrap(),
        b"hello".to_vec()
    );
    assert!(overlay::lookup(&f).is_none());
    assert!(scope.roots().is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn existing_plain_folder_is_never_shadowed() {
    let scope = overlay::Scope::default();
    let dir = temp("collision");
    let root = dir.join("paid-shop");
    fs::create_dir_all(root.join("server")).unwrap();
    fs::write(root.join("server/main.lua"), "ordinary").unwrap();
    assert!(scope.register(&root, files()).is_err());
    assert_eq!(
        americasm_resources::private_cache::read(&root.join("server/main.lua")).unwrap(),
        b"ordinary"
    );
}

#[test]
fn duplicate_paths_do_not_replace_an_indexed_file() {
    let scope = overlay::Scope::default();
    let root = temp("duplicate").join("paid-shop");
    let mut f = files();
    f.push(("SERVER/main.lua".to_owned(), vec![1]));
    assert!(scope.register(&root, f).is_err());
}

#[test]
fn an_unlicensed_catalog_cannot_discover_another_catalogs_resources() {
    let dir = temp("scope");
    let root = dir.join("paid-shop");
    let mut owner = ResourceCatalog::new(&dir);
    owner.overlays().register(&root, files()).unwrap();
    assert_eq!(owner.refresh().0, 1);
    let mut other = ResourceCatalog::new(&dir);
    assert_eq!(other.refresh().0, 0);
    drop(owner);
    assert!(!overlay::is_root(&root));
    assert!(ResourceBundle::load_from_dir(&root).is_err());
}

#[test]
fn a_manifest_cannot_claim_a_different_resource_name() {
    let scope = overlay::Scope::default();
    let root = temp("name").join("different-name");
    scope.register(&root, files()).unwrap();
    assert!(ResourceBundle::load_from_dir(&root).is_err());
}
