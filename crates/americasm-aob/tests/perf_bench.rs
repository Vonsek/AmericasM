#![forbid(unsafe_code)]

use std::time::Instant;

use americasm_aob::{ResolveKind, Signature, resolve_all};

#[test]
#[ignore = "run explicitly in --release mode: cargo test --release -p americasm-aob --test perf_bench -- --ignored --nocapture"]
fn perf_bench_aob_120mb_release() {
    let size = 120 * 1024 * 1024;
    let mut text_owned = vec![0x90u8; size];
    let text_rva = 0x1000usize;

    let mut sigs = Vec::with_capacity(13);
    for i in 0..13u8 {
        let pos = ((i as usize) + 1) * (size / 14);
        let bytes = [
            0x48, 0x89, 0x5C, 0x24, 0x08, 0x48, 0x89, 0x74, 0x24, 0x10, 0x57, 0x48, 0x83, 0xEC,
            0x20, 0xB8, i, 0xAA, 0x55, 0xC3,
        ];
        text_owned[pos..pos + bytes.len()].copy_from_slice(&bytes);
        sigs.push(Signature::new(
            format!("synthetic_sig_{i}"),
            format!("48 89 5C 24 08 48 89 74 24 10 57 48 83 EC 20 B8 {i:02X} AA 55 C3"),
            ResolveKind::Direct { offset: 0 },
        ));
    }

    let warmup = resolve_all(&text_owned, text_rva, &sigs).expect("warmup resolve_all");
    assert_eq!(warmup.len(), sigs.len());

    const RUNS: usize = 7;
    let mut times_ms = Vec::with_capacity(RUNS);
    for _ in 0..RUNS {
        let t0 = Instant::now();
        let resolved = resolve_all(&text_owned, text_rva, &sigs).expect("resolve_all");
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(resolved.len(), sigs.len());
        times_ms.push(ms);
    }

    times_ms.sort_by(|a, b| a.total_cmp(b));
    let min_ms = times_ms[0];
    let median_ms = times_ms[RUNS / 2];
    let mean_ms = times_ms.iter().sum::<f64>() / (RUNS as f64);
    let max_ms = times_ms[RUNS - 1];
    let mb_per_s = (text_owned.len() as f64 / (1024.0 * 1024.0)) / (median_ms / 1000.0);

    println!("\n=== americasm-aob 13-Signature Scan Benchmark (synthetic 120 MiB .text) ===");
    println!(
        "Runs={RUNS} | min={min_ms:.2} ms | median={median_ms:.2} ms | mean={mean_ms:.2} ms | max={max_ms:.2} ms | throughput={mb_per_s:.0} MiB/s"
    );
}
