//! Integration tests for `StreamLruCache` bounded client LRU disk stream cache.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use americasm_vfs::{
    DEFAULT_STREAM_CACHE_MAX_BYTES, StreamLruCache, VfsError, default_stream_cache_dir,
};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_vfs_stream_cache_it_{tag}_{}_{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    dir
}

#[test]
fn stream_lru_cache_eviction_reopen_tamper_and_traversal_defense() {
    assert_eq!(DEFAULT_STREAM_CACHE_MAX_BYTES, 4 * 1024 * 1024 * 1024);

    let data_mp = temp_dir("e2e");
    let cache_dir = default_stream_cache_dir(&data_mp);

    // Small 3 KiB cap for deterministic LRU eviction testing.
    let mut cache = StreamLruCache::open(&cache_dir, 3072).expect("open stream cache");

    let p1 = vec![0x11u8; 1024];
    let p2 = vec![0x22u8; 1024];
    let p3 = vec![0x33u8; 1024];
    let p4 = vec![0x44u8; 1024];
    let h1 = blake3::hash(&p1).to_hex().to_string();
    let h2 = blake3::hash(&p2).to_hex().to_string();
    let h3 = blake3::hash(&p3).to_hex().to_string();
    let h4 = blake3::hash(&p4).to_hex().to_string();

    cache.put(&h1, &p1).expect("put 1");
    cache.put(&h2, &p2).expect("put 2");
    cache.put(&h3, &p3).expect("put 3");
    assert_eq!(cache.total_bytes(), 3072);
    assert!(cache.last_accessed(&h1).is_some());

    // Touch h1 so h2 becomes the oldest entry.
    assert_eq!(cache.get(&h1).expect("get 1"), p1);
    assert_eq!(cache.lru_oldest_key(), Some(h2.as_str()));

    // Insert h4 -> evicts h2 automatically!
    cache.put(&h4, &p4).expect("put 4");
    assert!(!cache.contains(&h2));
    assert!(!cache.cache_root().join(&h2).exists());
    assert!(cache.contains(&h1));
    assert!(cache.contains(&h3));
    assert!(cache.contains(&h4));
    assert_eq!(cache.total_bytes(), 3072);
    assert_eq!(cache.stats().evictions, 1);

    // Oversized item > max_bytes is rejected without evicting existing entries.
    let huge = vec![0x99u8; 4096];
    let h_huge = blake3::hash(&huge).to_hex().to_string();
    assert!(matches!(
        cache.put(&h_huge, &huge),
        Err(VfsError::ExceedsBudget {
            size: 4096,
            budget: 3072
        })
    ));
    assert_eq!(cache.len(), 3);

    // Drop and reopen with a tighter 2 KiB cap -> automatically evicts oldest to fit cap!
    drop(cache);
    let mut reopened = StreamLruCache::open(&cache_dir, 2048).expect("reopen tighter cap");
    assert!(reopened.total_bytes() <= 2048);
    assert_eq!(reopened.len(), 2);

    // Tamper one of the surviving files on disk -> `get` rejects & quarantines it.
    let surviving_key = reopened.lru_oldest_key().expect("has entry").to_owned();
    let surviving_path = reopened.cache_root().join(&surviving_key);
    fs::write(&surviving_path, b"evil-corrupted-bytes").expect("tamper on disk");
    assert!(matches!(
        reopened.get(&surviving_key),
        Err(VfsError::IntegrityMismatch { .. })
    ));
    assert!(!reopened.contains(&surviving_key));
    assert!(!surviving_path.exists());

    // Traversal and non-hex keys rejected.
    assert!(matches!(
        reopened.put("../../windows/system32", b"x"),
        Err(VfsError::InvalidHash(_))
    ));
    assert!(matches!(
        reopened.get("..\\escape"),
        Err(VfsError::InvalidHash(_))
    ));

    let _ = fs::remove_dir_all(&data_mp);
}
