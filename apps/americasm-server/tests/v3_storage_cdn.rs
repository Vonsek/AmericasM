//! Integration tests for V3.7 optional PostgreSQL storage abstraction and V3.3 Asset HTTP
//! RFC 9110 byte-range resumption (`206`/`416`) + signed-manifest CDN redirect (`asset_cdn_url`).

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use americasm_resources::ResourceCatalog;
use americasm_server::{
    AssetCdnUrlError, AssetHttpServer, KeyValueStore, POSTGRES_REQUIRED_TABLES, ServerConfig,
    SqliteKeyValueStore, StorageBackendKind, StorageDsn, StorageDsnError, http_get_with_headers,
    render_postgres_schema_v7_ddl, render_server_toml_from_config, resolve_storage_backend,
    validate_asset_cdn_url,
};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_test_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_v3_storage_cdn_{tag}_{}_{}",
        std::process::id(),
        TEST_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

fn create_test_stream_catalog(root: &std::path::Path, payload: &[u8]) -> (ResourceCatalog, String) {
    let res_dir = root.join("demo-stream");
    let stream_dir = res_dir.join("stream");
    fs::create_dir_all(&stream_dir).expect("create stream dir");
    fs::write(
        res_dir.join("resource.toml"),
        r#"[resource]
name = "demo-stream"
version = "1.0.0"
api_version = 2

[stream]
assets = ["stream/custom_car.bin"]
"#,
    )
    .expect("write resource.toml");
    fs::write(stream_dir.join("custom_car.bin"), payload).expect("write stream payload");

    let mut catalog = ResourceCatalog::new(root);
    let (count, errs) = catalog.refresh();
    assert_eq!(count, 1, "expected 1 discovered resource, errs={errs:?}");
    catalog
        .start_with_deps("demo-stream")
        .expect("start demo-stream");

    let hash = blake3::hash(payload).to_hex().to_string();
    (catalog, hash)
}

#[test]
fn storage_dsn_parsing_redaction_config_roundtrip_and_pg_ddl_parity() {
    // 1. Default ServerConfig has database_url = None -> zero-config SQLite WAL fallback.
    let default_cfg = ServerConfig::default();
    assert_eq!(default_cfg.database_url, None);
    let (fallback_dsn, fallback_info) = resolve_storage_backend(
        default_cfg.database_url.as_deref(),
        std::path::Path::new("americasm.db"),
    )
    .expect("zero-config sqlite fallback");
    assert_eq!(fallback_dsn.backend_kind(), StorageBackendKind::Sqlite);
    assert!(fallback_info.zero_config_default);
    assert_eq!(fallback_info.redacted_target, "sqlite://americasm.db");

    // 2. Postgres DSN parsing + strict password redaction in Display & Debug.
    let secret = "UltraSecretPgPass#99";
    let pg_url =
        format!("postgres://srv_user:{secret}@pg.internal:5432/americasm?sslmode=verify-full");
    let dsn = StorageDsn::parse(&pg_url).expect("parse postgres url");
    assert_eq!(dsn.backend_kind(), StorageBackendKind::Postgres);
    assert!(!dsn.to_string().contains(secret));
    assert!(!format!("{dsn:?}").contains(secret));
    assert!(
        dsn.to_string()
            .contains("srv_user:***@pg.internal:5432/americasm")
    );

    // 3. Rejects CRLF/control chars and unsupported schemes.
    assert_eq!(
        StorageDsn::parse("postgres://u:p@host/db\r\nEvil: 1"),
        Err(StorageDsnError::ControlCharacters)
    );
    assert!(matches!(
        StorageDsn::parse("mongodb://u:p@host/db"),
        Err(StorageDsnError::UnsupportedScheme(_))
    ));

    // 4. ServerConfig TOML round-trip preserves database_url & asset_cdn_url.
    let toml = format!(
        "[server]\nname = \"Cluster Node\"\ndatabase_url = \"{pg_url}\"\nasset_cdn_url = \"https://cdn.americasm.tech/v3/\"\n"
    );
    let parsed = ServerConfig::parse_toml(&toml);
    assert_eq!(parsed.database_url.as_deref(), Some(pg_url.as_str()));
    assert_eq!(
        parsed.asset_cdn_url.as_deref(),
        Some("https://cdn.americasm.tech/v3")
    );
    let rerendered = render_server_toml_from_config(&parsed);
    let reparsed = ServerConfig::parse_toml(&rerendered);
    assert_eq!(reparsed.database_url, parsed.database_url);
    assert_eq!(reparsed.asset_cdn_url, parsed.asset_cdn_url);

    // 5. Postgres DDL parity includes all SQLite v7 tables + players + resource_kv.
    let ddl = render_postgres_schema_v7_ddl();
    for table in POSTGRES_REQUIRED_TABLES {
        assert!(
            ddl.contains(&format!("CREATE TABLE IF NOT EXISTS {table}")),
            "missing table {table} in Postgres DDL"
        );
    }

    // 6. KeyValueStore trait works cleanly on SQLite backend.
    let kv = SqliteKeyValueStore::open_in_memory().expect("open kv");
    kv.set("garage", "slot:1", "elegy").expect("set");
    assert_eq!(
        kv.get("garage", "slot:1").unwrap().as_deref(),
        Some("elegy")
    );
    assert!(kv.delete("garage", "slot:1").unwrap());
    assert_eq!(kv.get("garage", "slot:1").unwrap(), None);
}

#[test]
fn asset_cdn_url_validation_rejects_unsafe_urls() {
    assert_eq!(
        validate_asset_cdn_url("https://cdn.americasm.tech/assets/").unwrap(),
        "https://cdn.americasm.tech/assets"
    );
    assert_eq!(
        validate_asset_cdn_url("http://127.0.0.1:9000/").unwrap(),
        "http://127.0.0.1:9000"
    );
    assert_eq!(
        validate_asset_cdn_url("http://cdn.americasm.tech"),
        Err(AssetCdnUrlError::InsecureHttpHost)
    );
    assert_eq!(
        validate_asset_cdn_url("https://user:pass@cdn.americasm.tech"),
        Err(AssetCdnUrlError::UserInfoForbidden)
    );
    assert_eq!(
        validate_asset_cdn_url("https://cdn.americasm.tech\r\nX-Inject: 1"),
        Err(AssetCdnUrlError::ControlOrWhitespace)
    );
    assert_eq!(
        validate_asset_cdn_url("https://cdn.americasm.tech/a/../b"),
        Err(AssetCdnUrlError::PathTraversal)
    );
    assert_eq!(
        validate_asset_cdn_url("https://cdn.americasm.tech/assets?foo=bar"),
        Err(AssetCdnUrlError::QueryOrFragmentForbidden)
    );
}

#[test]
fn live_loopback_asset_http_byte_range_resumption_206_and_416() {
    let dir = temp_test_dir("range");
    // 100-byte deterministic payload so chunked resumption is easy to verify byte-for-byte.
    let payload: Vec<u8> = (0u8..100).collect();
    let (catalog, hash) = create_test_stream_catalog(&dir, &payload);

    let mut srv = AssetHttpServer::bind("127.0.0.1:0").expect("bind asset http");
    let addr = srv.local_addr();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);

    let handle = thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            srv.poll(&catalog, Instant::now());
            thread::sleep(Duration::from_millis(2));
        }
    });

    // 1. Full GET returns 200 OK with Accept-Ranges: bytes.
    let asset_path = format!("/asset/{hash}");
    let (status, headers, body) = http_get_with_headers(addr, &asset_path, &[]).expect("full GET");
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("accept-ranges").map(String::as_str),
        Some("bytes")
    );
    assert_eq!(body, payload);

    // 2. Resumable two-part Range download: bytes=0-39 then bytes=40-
    let (s1, h1, part1) =
        http_get_with_headers(addr, &asset_path, &[("Range", "bytes=0-39")]).expect("range part1");
    assert_eq!(s1, 206);
    assert_eq!(
        h1.get("content-range").map(String::as_str),
        Some("bytes 0-39/100")
    );
    assert_eq!(h1.get("accept-ranges").map(String::as_str), Some("bytes"));
    assert_eq!(part1.len(), 40);

    let (s2, h2, part2) =
        http_get_with_headers(addr, &asset_path, &[("Range", "bytes=40-")]).expect("range part2");
    assert_eq!(s2, 206);
    assert_eq!(
        h2.get("content-range").map(String::as_str),
        Some("bytes 40-99/100")
    );
    assert_eq!(part2.len(), 60);

    let mut reassembled = Vec::with_capacity(100);
    reassembled.extend_from_slice(&part1);
    reassembled.extend_from_slice(&part2);
    assert_eq!(reassembled, payload);
    assert_eq!(blake3::hash(&reassembled).to_hex().to_string(), hash);

    // 3. Suffix range: bytes=-10 returns last 10 bytes.
    let (s3, h3, tail) =
        http_get_with_headers(addr, &asset_path, &[("Range", "bytes=-10")]).expect("suffix range");
    assert_eq!(s3, 206);
    assert_eq!(
        h3.get("content-range").map(String::as_str),
        Some("bytes 90-99/100")
    );
    assert_eq!(tail, &payload[90..100]);

    // 4. Invalid / out-of-bounds ranges return 416 Range Not Satisfiable.
    for bad_range in [
        "bytes=100-120",
        "bytes=50-10",
        "bytes=0-5, 10-15",
        "bytes=invalid",
    ] {
        let (st, hdrs, _body) =
            http_get_with_headers(addr, &asset_path, &[("Range", bad_range)]).expect("bad range");
        assert_eq!(st, 416, "expected 416 for Range: {bad_range}");
        assert_eq!(
            hdrs.get("content-range").map(String::as_str),
            Some("bytes */100")
        );
    }

    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn live_loopback_cdn_redirect_preserves_authoritative_manifest_blake3() {
    let dir = temp_test_dir("cdn");
    let payload = b"custom-vehicle-mesh-data-v3";
    let (catalog, hash) = create_test_stream_catalog(&dir, payload);

    let cdn_base = "http://127.0.0.1:19090/edge";
    let mut srv =
        AssetHttpServer::bind_with_cdn("127.0.0.1:0", Some(cdn_base)).expect("bind with cdn");
    let addr = srv.local_addr();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);

    let handle = thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            srv.poll(&catalog, Instant::now());
            thread::sleep(Duration::from_millis(2));
        }
    });

    // 1. `/manifest` MUST be served directly (200 OK), expose `cdn_base_url`, and preserve BLAKE3!
    let (m_status, _m_headers, m_body) =
        http_get_with_headers(addr, "/manifest", &[]).expect("GET /manifest");
    assert_eq!(m_status, 200);
    let manifest_str = String::from_utf8(m_body).expect("utf8 manifest");
    assert!(
        manifest_str.contains(r#""cdn_base_url":"http://127.0.0.1:19090/edge""#),
        "manifest missing cdn_base_url: {manifest_str}"
    );
    assert!(
        manifest_str.contains(&format!(r#""blake3":"{hash}""#)),
        "manifest must preserve authoritative BLAKE3 hash: {manifest_str}"
    );

    // 2. `/resources/<res>/stream/<file>` returns 302 Found redirecting to the CDN with BLAKE3 header.
    let (r_status, r_headers, _r_body) =
        http_get_with_headers(addr, "/resources/demo-stream/stream/custom_car.bin", &[])
            .expect("GET stream asset");
    assert_eq!(r_status, 302);
    assert_eq!(
        r_headers.get("location").map(String::as_str),
        Some("http://127.0.0.1:19090/edge/resources/demo-stream/stream/custom_car.bin")
    );
    assert_eq!(
        r_headers.get("x-content-blake3").map(String::as_str),
        Some(hash.as_str())
    );

    // 3. Path traversal on `/resources/.../stream/...` is rejected with 404.
    let (t_status, _, _) =
        http_get_with_headers(addr, "/resources/demo-stream/stream/../resource.toml", &[])
            .expect("traversal attempt");
    assert_eq!(t_status, 404);

    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();
    let _ = fs::remove_dir_all(&dir);
}
