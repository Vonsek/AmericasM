use std::fs;
use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::ServerProfile;
use americasm_vfs::{
    AssetCategory, AsyncBulkQueue, HIGH_VFS_BUDGET_BYTES, MountTable, ResourceCacheStore,
    STANDARD_VFS_BUDGET_BYTES, VfsError, default_vfs_budget_for_profile, read_bulk,
};

fn temp_cache_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_vfs_test_{label}_{}_{}",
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
fn pso_safe_asset_classification_and_traversal_rejection() {
    assert_eq!(
        AssetCategory::classify_path("stream/custom_car.yft").unwrap(),
        AssetCategory::Vehicle
    );
    assert_eq!(
        AssetCategory::classify_path("stream/hoodie.ydd").unwrap(),
        AssetCategory::Clothing
    );
    assert_eq!(
        AssetCategory::classify_path("stream/vice_plaza.ymap").unwrap(),
        AssetCategory::Map
    );
    assert_eq!(
        AssetCategory::classify_path("stream/car_livery.ytd").unwrap(),
        AssetCategory::Texture
    );
    assert_eq!(
        AssetCategory::classify_path("stream/siren.awc").unwrap(),
        AssetCategory::Audio
    );
    // RAGE9 (`z`) resource formats.
    for (path, want) in [
        ("stream/cars/am_car.zft", AssetCategory::Vehicle),
        ("stream/cars/am_car.ZTD", AssetCategory::Texture),
        ("stream/cars/am_car_skin.ttpf", AssetCategory::Texture),
        ("stream/clothes/hoodie.zdd", AssetCategory::Clothing),
        ("stream/maps/plaza.zmap", AssetCategory::Map),
        ("stream/maps/plaza.ztyp", AssetCategory::Map),
        ("stream/maps/plaza_col.zbn", AssetCategory::Map),
        ("stream/props/bench.zdr", AssetCategory::Map),
    ] {
        assert_eq!(AssetCategory::classify_path(path).unwrap(), want, "{path}");
    }

    // Custom shaders & executables MUST be rejected to keep LARP's PSO cache 100% untouched!
    for evil in [
        "stream/override.fxc",
        "stream/pixel.cso",
        "stream/custom.dxil",
        "stream/custom.pso",
        "stream/shader.hlsl",
        "stream/payload.dll",
    ] {
        assert!(
            matches!(
                AssetCategory::classify_path(evil),
                Err(VfsError::ForbiddenShaderAsset(_))
            ),
            "expected ForbiddenShaderAsset for '{evil}'"
        );
    }

    assert_eq!(
        default_vfs_budget_for_profile(ServerProfile::High),
        HIGH_VFS_BUDGET_BYTES
    );
    assert_eq!(
        default_vfs_budget_for_profile(ServerProfile::Standard),
        STANDARD_VFS_BUDGET_BYTES
    );
}

#[test]
fn lru_cache_integrity_mount_table_and_non_blocking_async_read_bulk() {
    let dir = temp_cache_dir("lru_bulk");
    let mut cache = ResourceCacheStore::open(&dir, 1024).unwrap();

    let payload_a = vec![0xAAu8; 600];
    let hash_a = blake3::hash(&payload_a).to_hex().to_string();
    let payload_b = vec![0xBBu8; 600];
    let hash_b = blake3::hash(&payload_b).to_hex().to_string();

    // Tampered hash rejected!
    assert!(matches!(
        cache.put_verified(&hash_a, &payload_b),
        Err(VfsError::IntegrityMismatch { .. })
    ));

    let path_a = cache.put_verified(&hash_a, &payload_a).unwrap();
    assert_eq!(cache.total_bytes(), 600);

    // Inserting 600 B into a 1024 B budget evicts LRU unpinned A!
    let path_b = cache.put_verified(&hash_b, &payload_b).unwrap();
    assert!(!cache.contains(&hash_a));
    assert!(cache.contains(&hash_b));
    assert_eq!(cache.total_bytes(), 600);
    assert!(!path_a.exists());

    // Mount B in MountTable and verify path traversal / non-stream rejection!
    let mount = MountTable::new();
    assert!(matches!(
        mount.mount_file("mod", "../escape.yft", &hash_b, 600, path_b.clone()),
        Err(VfsError::UnsafePath(_))
    ));
    assert!(matches!(
        mount.mount_file("mod", "not_stream/car.yft", &hash_b, 600, path_b.clone()),
        Err(VfsError::UnsafePath(_))
    ));

    let entry = mount
        .mount_file("mod", "stream/banshee.yft", &hash_b, 600, path_b)
        .unwrap();
    assert_eq!(entry.category, AssetCategory::Vehicle);
    assert_eq!(mount.streaming_manifest().entries.len(), 1);

    // Stateless synchronous ReadBulk + non-blocking AsyncBulkQueue!
    let handle = mount.open_bulk("stream/banshee.yft").unwrap();
    let mut slice = [0u8; 64];
    let n = read_bulk(&handle, 100, &mut slice).unwrap();
    assert_eq!(n, 64);
    assert!(slice.iter().all(|&b| b == 0xBB));

    let queue = AsyncBulkQueue::new();
    let token = queue.submit_read(handle, 200, 128);
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut got = None;
    while Instant::now() < deadline {
        if let Some(res) = token.try_take() {
            got = Some(res.unwrap());
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    let async_bytes = got.expect("async bulk read completed");
    assert_eq!(async_bytes.len(), 128);
    assert!(async_bytes.iter().all(|&b| b == 0xBB));

    assert_eq!(mount.unmount_resource("mod"), 1);
    assert!(mount.is_empty());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn snapshot_zero_alloc_lookup_normalization_and_positional_read_bulk() {
    let dir = temp_cache_dir("snap_pos");
    let mut cache = ResourceCacheStore::open(&dir, 1024 * 1024).unwrap();
    let payload: Vec<u8> = (0u32..4096).map(|i| (i & 0xFF) as u8).collect();
    let hex = blake3::hash(&payload).to_hex().to_string();
    let disk_path = cache.put_verified(&hex, &payload).unwrap();

    let mount = MountTable::new();
    mount
        .mount_file(
            "rp-pack",
            "stream/Vehicles/Banshee.YFT",
            &hex,
            4096,
            disk_path,
        )
        .unwrap();

    // Case-insensitive + backslash normalization on zero-alloc snapshot, while `.` and `..` segments are rejected!
    let snap = mount.snapshot();
    let e1 = snap.get("stream/vehicles/banshee.yft").expect("lower hit");
    let e2 = snap
        .get(r"STREAM\Vehicles\BANSHEE.yft")
        .expect("mixed slash hit");
    assert_eq!(e1.path_hash, e2.path_hash);
    assert_eq!(
        snap.get_by_hash(e1.path_hash).map(|e| e.size_bytes),
        Some(4096)
    );
    assert!(snap.get("stream/vehicles/missing.yft").is_none());
    assert!(snap.get(r".\stream\vehicles\banshee.yft").is_none());
    assert!(snap.get("../escape.yft").is_none());
    assert!(mount.contains("STREAM\\vehicles\\banshee.yft"));
    assert!(mount.contains_hash(e1.path_hash));
    assert_eq!(
        mount.with_entry("stream/vehicles/banshee.yft", |e| e.size_bytes),
        Some(4096)
    );

    // Verify cached positional read_bulk returns exact bytes at arbitrary offsets without mutating cursor.
    let handle = mount.open_bulk("stream/vehicles/banshee.yft").unwrap();
    let mut b1 = [0u8; 32];
    let mut b2 = [0u8; 32];
    assert_eq!(read_bulk(&handle, 512, &mut b1).unwrap(), 32);
    assert_eq!(read_bulk(&handle, 64, &mut b2).unwrap(), 32);
    assert_eq!(&b1[..], &payload[512..544]);
    assert_eq!(&b2[..], &payload[64..96]);
    // Past EOF returns 0 cleanly.
    assert_eq!(read_bulk(&handle, 4096, &mut b1).unwrap(), 0);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p0_19_corrupted_cache_overwrite_and_p1_15_mounted_pin_eviction_and_shared_bulk_handle() {
    let dir = temp_cache_dir("p0_19_p1_15");
    let payload_a = b"valid-vehicle-asset-payload-alpha-0123456789";
    let hash_a = blake3::hash(payload_a).to_hex().to_string();
    let payload_b = b"second-asset-payload-bravo-abcdefghijklmnopqrstuvwxyz";
    let hash_b = blake3::hash(payload_b).to_hex().to_string();
    let payload_c = b"third-asset-payload-charlie-9876543210";
    let hash_c = blake3::hash(payload_c).to_hex().to_string();

    // Budget fits at most 2 assets, forcing LRU eviction when inserting the 3rd.
    let budget = (payload_a.len() + payload_b.len()) as u64;
    let mut cache = ResourceCacheStore::open(&dir, budget).unwrap();

    // 1. P0-19: Corrupt existing cached file on disk, then reopen & re-put verified bytes on Windows.
    let path_a = cache.put_verified(&hash_a, payload_a).unwrap();
    fs::write(&path_a, b"CORRUPTED_BYTES_ON_DISK").unwrap();
    drop(cache);

    let mut cache = ResourceCacheStore::open(&dir, budget).unwrap();
    // Re-putting verified bytes MUST detect disk corruption and cleanly overwrite existing target on Windows!
    let repaired_path = cache.put_verified(&hash_a, payload_a).unwrap();
    assert_eq!(fs::read(&repaired_path).unwrap(), payload_a);

    // 2. P1-15: Pin mounted asset via `mount_file_pinned` -> LRU eviction skips pinned `hash_a`
    //    and evicts unpinned `hash_b` instead; also open `BulkHandle` does not block replacement.
    let mount = MountTable::new();
    mount
        .mount_file_pinned(
            "res-alpha",
            "stream/alpha.yft",
            &hash_a,
            payload_a.len() as u64,
            repaired_path,
            &mut cache,
        )
        .unwrap();
    assert!(cache.is_pinned(&hash_a));

    let bulk = mount.open_bulk("stream/alpha.yft").unwrap();
    let mut buf = vec![0u8; payload_a.len()];
    assert_eq!(read_bulk(&bulk, 0, &mut buf).unwrap(), payload_a.len());
    assert_eq!(&buf, payload_a);

    let _ = cache.put_verified(&hash_b, payload_b).unwrap();
    // Inserting `payload_c` forces eviction: pinned `hash_a` MUST survive, unpinned `hash_b` is evicted!
    let _ = cache.put_verified(&hash_c, payload_c).unwrap();
    assert!(
        cache.contains(&hash_a),
        "pinned mounted hash must not be evicted"
    );
    assert!(
        !cache.contains(&hash_b),
        "unpinned hash should be evicted first"
    );
    assert!(cache.contains(&hash_c));

    // Unmounting with cache unpins `hash_a`, allowing it to be evicted cleanly.
    drop(bulk);
    assert_eq!(
        mount.unmount_resource_with_cache("res-alpha", &mut cache),
        1
    );
    assert!(!cache.is_pinned(&hash_a));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sec27_cache_verifies_integrity_on_read_quarantines_tamper_and_mount_enforces_root_confinement() {
    let dir = temp_cache_dir("sec27_tamper");
    let outside_dir = temp_cache_dir("sec27_outside");
    let mut cache = ResourceCacheStore::open(&dir, 1024 * 1024).unwrap();

    let payload = b"legit-stream-asset-bytes-for-sec27";
    let hex = blake3::hash(payload).to_hex().to_string();
    let disk_path = cache.put_verified(&hex, payload).unwrap();

    // Clean get_verified & get_path succeed.
    assert_eq!(cache.get_verified(&hex).unwrap(), payload);
    assert_eq!(cache.get_path(&hex).unwrap(), disk_path);

    // Mount confinement MUST reject files residing outside cache_root!
    let outside_file = outside_dir.join("evil.yft");
    fs::write(&outside_file, payload).unwrap();
    let mount = MountTable::new();
    assert!(matches!(
        mount.mount_file_in_root(
            "mod",
            "stream/evil.yft",
            &hex,
            payload.len() as u64,
            outside_file.clone(),
            &dir
        ),
        Err(VfsError::UnsafePath(_))
    ));
    assert!(matches!(
        mount.mount_file_pinned(
            "mod",
            "stream/evil.yft",
            &hex,
            payload.len() as u64,
            outside_file,
            &mut cache
        ),
        Err(VfsError::UnsafePath(_))
    ));

    // Tamper cached file on disk -> get_path / get_verified MUST detect mismatch and quarantine!
    fs::write(&disk_path, b"TAMPERED_AFTER_WRITE").unwrap();
    assert!(matches!(
        cache.get_path(&hex),
        Err(VfsError::IntegrityMismatch { .. })
    ));
    assert!(
        !cache.contains(&hex),
        "tampered entry must be evicted from cache index"
    );
    assert!(
        !disk_path.exists(),
        "tampered file must be removed/quarantined"
    );

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&outside_dir);
}

#[test]
fn sec27_async_bulk_queue_enforces_bounded_backpressure() {
    let dir = temp_cache_dir("sec27_queue");
    let mut cache = ResourceCacheStore::open(&dir, 4 * 1024 * 1024).unwrap();
    let payload = vec![0x5Au8; 2 * 1024 * 1024];
    let hex = blake3::hash(&payload).to_hex().to_string();
    let disk_path = cache.put_verified(&hex, &payload).unwrap();

    let mount = MountTable::new();
    mount
        .mount_file_in_root(
            "mod",
            "stream/big.yft",
            &hex,
            payload.len() as u64,
            disk_path,
            &dir,
        )
        .unwrap();
    let handle = mount.open_bulk("stream/big.yft").unwrap();

    // Tiny bounded queue (capacity 1): bursting many large reads must trigger QueueFull cleanly
    // rather than blocking or growing unbounded.
    let queue = AsyncBulkQueue::with_capacity(1);
    let mut saw_queue_full = false;
    let mut tokens = Vec::new();
    for _ in 0..64 {
        let tok = queue.submit_read(handle.clone(), 0, 1024 * 1024);
        if tok.is_ready()
            && let Some(Err(VfsError::QueueFull { .. })) = tok.try_take()
        {
            saw_queue_full = true;
            break;
        }
        tokens.push(tok);
    }
    assert!(
        saw_queue_full,
        "expected bounded AsyncBulkQueue to return VfsError::QueueFull"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn v2_4_safe_stream_audio_meta_allowlist_and_hard_pso_blocklist() {
    assert_eq!(
        AssetCategory::classify_path("stream/audio/siren.ogg").unwrap(),
        AssetCategory::Audio
    );
    assert_eq!(
        AssetCategory::classify_path("stream/audio/radio.wav").unwrap(),
        AssetCategory::Audio
    );
    assert_eq!(
        AssetCategory::classify_path("stream/meta/handling.json").unwrap(),
        AssetCategory::Meta
    );
    assert!(matches!(
        AssetCategory::classify_path("stream/config.json"),
        Err(VfsError::UnsupportedExtension(_))
    ));
    for blocked in [
        "stream/a.pso",
        "stream/b.cso",
        "stream/c.dxil",
        "stream/d.spv",
        "stream/e.exe",
        "stream/f.dll",
        "stream/g.asi",
        "stream/audio/evil.dll",
        "stream/meta/evil.pso",
    ] {
        assert!(
            matches!(
                AssetCategory::classify_path(blocked),
                Err(VfsError::ForbiddenShaderAsset(_))
            ),
            "expected ForbiddenShaderAsset for {blocked}"
        );
    }
}

#[test]
fn mounting_many_stream_entries_one_by_one_is_not_quadratic() {
    // 6000 single mounts used to clone + rebuild the whole table each time (O(n^2), tens of seconds).
    let dir = temp_cache_dir("mount_many");
    let mut cache = ResourceCacheStore::open(&dir, 1024 * 1024).unwrap();
    let payload = b"tiny".to_vec();
    let hex = blake3::hash(&payload).to_hex().to_string();
    let disk_path = cache.put_verified(&hex, &payload).unwrap();

    let mount = MountTable::new();
    let held = mount.snapshot();
    let start = Instant::now();
    for i in 0..6000 {
        mount
            .mount_file_pinned(
                "rp",
                &format!("stream/a/{i:05}.ytd"),
                &hex,
                4,
                disk_path.clone(),
                &mut cache,
            )
            .unwrap();
        if i == 0 {
            // A snapshot taken earlier must stay immutable while the table keeps growing.
            assert!(held.is_empty());
        }
    }
    assert_eq!(mount.len(), 6000);
    assert!(mount.contains("stream/a/05999.ytd"));
    assert!(mount.contains("STREAM\\A\\00000.YTD"));
    assert!(held.is_empty());
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "mounting took {:?}",
        start.elapsed()
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn resource_cache_caps_entry_count_not_only_bytes() {
    let dir = temp_cache_dir("entry_cap");
    let mut cache = ResourceCacheStore::open(&dir, 1024 * 1024).unwrap();
    cache.set_max_entries(2);
    let payloads: [&[u8]; 3] = [b"a1", b"b2", b"c3"];
    let hashes: Vec<String> = payloads
        .iter()
        .map(|p| blake3::hash(p).to_hex().to_string())
        .collect();
    for (p, h) in payloads.iter().zip(&hashes) {
        cache.put_verified(h, p).unwrap();
    }
    let len = cache.len();
    let oldest_kept = cache.contains(&hashes[0]);
    let newest_kept = cache.contains(&hashes[2]);
    drop(cache);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(
        len, 2,
        "a third tiny file must evict the least recently used one"
    );
    assert!(!oldest_kept);
    assert!(newest_kept);
}

#[test]
fn reopening_a_cache_reclaims_temp_files_orphaned_by_a_crash() {
    let hash = blake3::hash(b"payload").to_hex().to_string();
    for stream in [false, true] {
        let dir = temp_cache_dir(if stream {
            "orphan_stream"
        } else {
            "orphan_res"
        });
        let tmp = dir.join(format!(
            "{hash}.{}.123.1",
            if stream { "streamtmp" } else { "tmp" }
        ));
        let old = dir.join(format!("{hash}.old.123.2"));
        let unrelated = dir.join("notes.txt");
        for p in [&tmp, &old, &unrelated] {
            fs::write(p, b"x").unwrap();
        }
        if stream {
            americasm_vfs::StreamLruCache::open(&dir, 1 << 20).unwrap();
        } else {
            ResourceCacheStore::open(&dir, 1 << 20).unwrap();
        }
        assert!(
            !tmp.exists() && !old.exists(),
            "orphaned temp files must be removed"
        );
        assert!(unrelated.exists(), "unrelated files are left alone");
        let _ = fs::remove_dir_all(&dir);
    }
}
