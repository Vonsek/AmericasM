use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use americasm_browser::fetch_masterlist_servers_cached;

const BODY: &str = "[]";

/// Serves one request per entry in `responses`; returns url + join handle yielding request texts.
fn serve(responses: Vec<String>) -> (String, thread::JoinHandle<Vec<String>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let h = thread::spawn(move || {
        let mut reqs = vec![];
        for r in responses {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).unwrap();
            reqs.push(String::from_utf8_lossy(&buf[..n]).into_owned());
            s.write_all(r.as_bytes()).unwrap();
        }
        reqs
    });
    (url, h)
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("am_ml_cache_{}_{name}", std::process::id()));
    let _ = std::fs::remove_file(&d);
    d
}

#[test]
fn not_modified_uses_cache_and_network_failure_is_stale() {
    let cache = tmp("a");
    let ok = format!("HTTP/1.0 200 OK\r\nETag: \"v1\"\r\n\r\n{BODY}");
    let nm = "HTTP/1.0 304 Not Modified\r\n\r\n".to_owned();
    let (url, h) = serve(vec![ok, nm]);
    let t = Duration::from_secs(2);
    let r = fetch_masterlist_servers_cached(&url, t, &cache).unwrap();
    assert!(!r.stale);
    let r = fetch_masterlist_servers_cached(&url, t, &cache).unwrap();
    assert!(!r.stale);
    let reqs = h.join().unwrap();
    assert!(reqs[1].contains("If-None-Match: \"v1\""));
    // Server gone: cached list returned as stale.
    let r = fetch_masterlist_servers_cached(&url, Duration::from_millis(200), &cache).unwrap();
    assert!(r.stale);
}

#[test]
fn corrupt_cache_is_ignored() {
    let cache = tmp("b");
    std::fs::write(&cache, "garbage without separator").unwrap();
    assert!(
        fetch_masterlist_servers_cached("http://127.0.0.1:1", Duration::from_millis(200), &cache)
            .is_err()
    );
    std::fs::write(&cache, "etag: x\n\nnot json").unwrap();
    assert!(
        fetch_masterlist_servers_cached("http://127.0.0.1:1", Duration::from_millis(200), &cache)
            .is_err()
    );
}
