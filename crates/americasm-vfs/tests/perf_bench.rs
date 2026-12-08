#![forbid(unsafe_code)]

use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use americasm_vfs::{MountTable, ResourceCacheStore, fnv1a_path, read_bulk};

#[test]
#[ignore = "run in --release: cargo test --release -p americasm-vfs --test perf_bench -- --ignored --nocapture"]
fn perf_bench_vfs_mount_and_read_bulk_release() {
    let root: PathBuf =
        std::env::temp_dir().join(format!("americasm_vfs_perf_bench_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let mut cache = ResourceCacheStore::open(&root, 64 * 1024 * 1024).expect("open cache");

    // Create 1 real 256 KiB cached file and mount 1,000 virtual stream/ paths pointing to it.
    let payload: Vec<u8> = (0usize..(256 * 1024))
        .map(|i| (i.wrapping_mul(31) & 0xFF) as u8)
        .collect();
    let hex = blake3::hash(&payload).to_hex().to_string();
    let disk_path = cache.put_verified(&hex, &payload).expect("put_verified");

    let table = MountTable::new();
    let mut paths = Vec::with_capacity(1000);
    let mut hashes = Vec::with_capacity(1000);
    for i in 0..1000usize {
        let p = format!("stream/vehicles/custom_car_{i:04}.yft");
        table
            .mount_file(
                "bench-pack",
                &p,
                &hex,
                payload.len() as u64,
                disk_path.clone(),
            )
            .expect("mount");
        hashes.push(fnv1a_path(&p));
        paths.push(p);
    }

    // 1. Resolve by path (hits & misses) — 200,000 lookups.
    const LOOKUPS: usize = 200_000;
    let t0 = Instant::now();
    let mut hit_sum = 0u64;
    for i in 0..LOOKUPS {
        if let Ok(entry) = table.resolve(&paths[i % paths.len()]) {
            hit_sum = hit_sum.wrapping_add(entry.size_bytes);
        }
    }
    let resolve_hit_ns = t0.elapsed().as_secs_f64() * 1e9 / LOOKUPS as f64;

    let miss_path = "stream/vehicles/does_not_exist_9999.yft";
    let t1 = Instant::now();
    let mut miss_cnt = 0usize;
    for _ in 0..LOOKUPS {
        if table.resolve(miss_path).is_err() {
            miss_cnt += 1;
        }
    }
    let resolve_miss_ns = t1.elapsed().as_secs_f64() * 1e9 / LOOKUPS as f64;

    let t2 = Instant::now();
    let mut hash_sum = 0u64;
    for i in 0..LOOKUPS {
        if let Some(entry) = table.resolve_by_hash(hashes[i % hashes.len()]) {
            hash_sum = hash_sum.wrapping_add(entry.size_bytes);
        }
    }
    let resolve_hash_ns = t2.elapsed().as_secs_f64() * 1e9 / LOOKUPS as f64;

    // 1b. Zero-allocation borrowed lookups via MountTableSnapshot (per-frame hot path).
    let snap = table.snapshot();
    let t_sh = Instant::now();
    let mut snap_hit_sum = 0u64;
    for i in 0..LOOKUPS {
        if let Some(entry) = snap.get(&paths[i % paths.len()]) {
            snap_hit_sum = snap_hit_sum.wrapping_add(entry.size_bytes);
        }
    }
    let snap_hit_ns = t_sh.elapsed().as_secs_f64() * 1e9 / LOOKUPS as f64;

    let t_sm = Instant::now();
    let mut snap_miss_cnt = 0usize;
    for _ in 0..LOOKUPS {
        if snap.get(miss_path).is_none() {
            snap_miss_cnt += 1;
        }
    }
    let snap_miss_ns = t_sm.elapsed().as_secs_f64() * 1e9 / LOOKUPS as f64;

    let t_sbh = Instant::now();
    let mut snap_hash_sum = 0u64;
    for i in 0..LOOKUPS {
        if let Some(entry) = snap.get_by_hash(hashes[i % hashes.len()]) {
            snap_hash_sum = snap_hash_sum.wrapping_add(entry.size_bytes);
        }
    }
    let snap_hash_ns = t_sbh.elapsed().as_secs_f64() * 1e9 / LOOKUPS as f64;

    let t_we = Instant::now();
    let mut with_entry_sum = 0u64;
    for i in 0..LOOKUPS {
        if let Some(sz) = table.with_entry(&paths[i % paths.len()], |e| e.size_bytes) {
            with_entry_sum = with_entry_sum.wrapping_add(sz);
        }
    }
    let with_entry_ns = t_we.elapsed().as_secs_f64() * 1e9 / LOOKUPS as f64;

    // 2. Stateless read_bulk 16 KiB × 5,000 reads.
    let handle = table.open_bulk(&paths[0]).expect("open_bulk");
    let mut buf = vec![0u8; 16 * 1024];
    const READS: usize = 5_000;
    let t3 = Instant::now();
    let mut total_bytes = 0usize;
    for i in 0..READS {
        let off = ((i % 16) * 16 * 1024) as u64;
        total_bytes += read_bulk(&handle, off, &mut buf).expect("read_bulk");
    }
    let read_elapsed_s = t3.elapsed().as_secs_f64();
    let read_us = read_elapsed_s * 1_000_000.0 / READS as f64;
    let read_mib_s = (total_bytes as f64 / (1024.0 * 1024.0)) / read_elapsed_s;

    println!("\n=== americasm-vfs MountTable (1,000 entries) & read_bulk Benchmark ===");
    println!("resolve() hit (cloning):       {resolve_hit_ns:.1} ns/lookup (sum={hit_sum})");
    println!("resolve() miss (0-alloc):      {resolve_miss_ns:.1} ns/lookup (misses={miss_cnt})");
    println!("resolve_by_hash() (cloning):   {resolve_hash_ns:.1} ns/lookup (sum={hash_sum})");
    println!("with_entry() hit (0-alloc):    {with_entry_ns:.1} ns/lookup (sum={with_entry_sum})");
    println!("snapshot.get() hit (0-alloc):  {snap_hit_ns:.1} ns/lookup (sum={snap_hit_sum})");
    println!("snapshot.get() miss (0-alloc): {snap_miss_ns:.1} ns/lookup (misses={snap_miss_cnt})");
    println!("snapshot.get_by_hash() hit:    {snap_hash_ns:.1} ns/lookup (sum={snap_hash_sum})");
    println!("read_bulk (16 KiB):            {read_us:.2} us/read ({read_mib_s:.0} MiB/s)");

    let _ = fs::remove_dir_all(&root);
}
