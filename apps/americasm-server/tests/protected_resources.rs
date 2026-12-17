//! Protected (paid) resources through a real server: the encrypted file is opened in memory with
//! a key from the key service, runs like any resource, and leaves no plain file on disk.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use americasm_platform::protect::{ResourceKey, seal};
use americasm_server::{Server, ServerConfig};

const TOML: &str = r#"[resource]
api_version = 2
name = "paid-shop"
version = "1.0.0"
author = "Someone"
description = "A paid resource."

[scripts]
server = ["server/main.lua"]
"#;

const SCRIPT: &str = "SetConvar('paid_ran', 'yes')\n-- SECRET-MARKER-12345\n";

/// A key service: answers `/v1/protect/key` with `(status, body)`; counts the requests.
fn key_service(status: u16, body: String, hits: Arc<AtomicUsize>, stop: Arc<AtomicBool>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            let Ok((mut s, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            s.set_nonblocking(false).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut buf = vec![0u8; 8192];
            let n = s.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let (st, b) = if req.starts_with("POST /v1/protect/key") {
                hits.fetch_add(1, Ordering::Relaxed);
                (status, body.clone())
            } else {
                (200, "{}".to_owned())
            };
            let _ = s.write_all(
                format!(
                    "HTTP/1.1 {st} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                    b.len()
                )
                .as_bytes(),
            );
        }
    });
    format!("http://{addr}")
}

fn setup(tag: &str, key: &ResourceKey) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("am-protected-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let files = vec![
        ("resource.toml".to_owned(), TOML.as_bytes().to_vec()),
        ("server/main.lua".to_owned(), SCRIPT.as_bytes().to_vec()),
    ];
    fs::write(
        dir.join("paid-shop.amprot"),
        seal("paid-shop", key, &files).unwrap(),
    )
    .unwrap();
    dir
}

fn server(dir: &std::path::Path, url: String) -> Server {
    Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        asset_http_bind: None,
        web_panel_bind: None,
        masterlist_url: Some(url),
        resources_dir: dir.to_path_buf(),
        ..ServerConfig::default()
    })
    .unwrap()
}

#[test]
fn a_licensed_server_runs_the_protected_resource_and_writes_no_plain_file() {
    let key = ResourceKey::generate().unwrap();
    let dir = setup("ok", &key);
    let (stop, hits) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicUsize::new(0)),
    );
    let url = key_service(
        200,
        format!(r#"{{"key":"{}"}}"#, key.to_hex()),
        hits.clone(),
        stop.clone(),
    );
    let mut s = server(&dir, url);
    assert!(
        s.protected_problems().is_empty(),
        "{:?}",
        s.protected_problems()
    );
    assert_eq!(
        hits.load(Ordering::Relaxed),
        1,
        "asked the key service once"
    );

    let (count, errors) = s.resource_manager_mut().refresh();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(count, 1);
    s.start_resource("paid-shop").unwrap();
    assert_eq!(
        s.get_convar("paid_ran").as_deref(),
        Some("yes"),
        "the script ran"
    );

    // Nothing plain on disk: only the encrypted file is there, and it holds no readable script.
    let names: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, vec![std::ffi::OsString::from("paid-shop.amprot")]);
    let raw = fs::read(dir.join("paid-shop.amprot")).unwrap();
    assert!(!raw.windows(13).any(|w| w == b"SECRET-MARKER"));
    stop.store(true, Ordering::Relaxed);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_unlicensed_server_gets_am_410_and_the_resource_does_not_exist() {
    let key = ResourceKey::generate().unwrap();
    let dir = setup("nolicence", &key);
    let (stop, hits) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicUsize::new(0)),
    );
    let url = key_service(
        403,
        r#"{"error":"not_licensed"}"#.to_owned(),
        hits,
        stop.clone(),
    );
    let mut s = server(&dir, url);
    let problems = s.protected_problems().to_vec();
    assert_eq!(problems.len(), 1);
    assert_eq!(
        (problems[0].0.as_str(), problems[0].1),
        ("paid-shop", "AM-410")
    );
    assert!(problems[0].2.contains("no licence"));
    let (count, _) = s.resource_manager_mut().refresh();
    assert_eq!(count, 0);
    assert!(s.start_resource("paid-shop").is_err());
    assert_eq!(s.get_convar("paid_ran"), None);
    stop.store(true, Ordering::Relaxed);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_key_that_does_not_fit_is_am_411_and_a_dead_key_service_is_am_410() {
    let key = ResourceKey::generate().unwrap();
    let other = ResourceKey::generate().unwrap();
    let dir = setup("badkey", &key);
    let (stop, hits) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicUsize::new(0)),
    );
    let url = key_service(
        200,
        format!(r#"{{"key":"{}"}}"#, other.to_hex()),
        hits,
        stop.clone(),
    );
    let s = server(&dir, url);
    assert_eq!(s.protected_problems()[0].1, "AM-411");
    stop.store(true, Ordering::Relaxed);

    let s = server(&dir, "http://127.0.0.1:1".to_owned());
    assert_eq!(s.protected_problems()[0].1, "AM-410");
    assert!(s.protected_problems()[0].2.contains("could not be reached"));
    let _ = fs::remove_dir_all(&dir);
}
