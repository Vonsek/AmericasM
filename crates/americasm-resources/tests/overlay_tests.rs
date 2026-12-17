//! In-memory (protected) resources: the loader reads them without any file on disk, and the
//! normal folder path is untouched.

use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use americasm_resources::overlay::{self, OverlayError};
use americasm_resources::{FileKind, ResourceBundle, ResourceCatalog};

// The overlay registry is process-wide: these tests run one at a time.
static LOCK: Mutex<()> = Mutex::new(());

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
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    overlay::clear();
    let dir = temp("load");
    let root = dir.join("paid-shop");
    overlay::register(&root, files()).unwrap();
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
    overlay::clear();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_catalog_finds_protected_resources_next_to_real_ones() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    overlay::clear();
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
    overlay::register(&dir.join("paid-shop"), files()).unwrap();

    let mut catalog = ResourceCatalog::new(&dir);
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
    overlay::unregister(&dir.join("paid-shop"));
    let (count, _) = catalog.refresh();
    assert_eq!(count, 1);
    overlay::clear();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn files_the_engine_or_a_runtime_must_open_by_path_are_refused() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    overlay::clear();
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
            overlay::register(&root, f),
            Err(OverlayError::Unsupported(bad.to_owned())),
            "{bad}"
        );
    }
    let mut f = files();
    f.push(("../escape.lua".to_owned(), vec![1]));
    assert!(matches!(
        overlay::register(&root, f),
        Err(OverlayError::UnsafePath(_))
    ));
    assert_eq!(
        overlay::register(&root, vec![]),
        Err(OverlayError::NoManifest)
    );
    assert!(
        overlay::roots().is_empty(),
        "a refused resource is not registered"
    );
    overlay::clear();
}

#[test]
fn a_manifest_that_lists_stream_assets_is_refused_at_index_time() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    overlay::clear();
    let root = temp("stream").join("r");
    let toml = format!("{TOML}\n[stream]\nassets = [\"server/main.lua\"]\n");
    let mut f = files();
    f[0].1 = toml.into_bytes();
    overlay::register(&root, f).unwrap();
    assert!(ResourceBundle::load_from_dir(&root).is_err());
    overlay::clear();
}

#[test]
fn with_nothing_registered_reads_are_exactly_the_old_ones() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    overlay::clear();
    let dir = temp("plain");
    let f = dir.join("a.txt");
    fs::write(&f, b"hello").unwrap();
    assert_eq!(
        americasm_resources::private_cache::read(&f).unwrap(),
        b"hello".to_vec()
    );
    assert!(overlay::lookup(&f).is_none());
    assert!(overlay::roots().is_empty());
    let _ = fs::remove_dir_all(&dir);
}
