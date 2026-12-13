use americasm_assetconv::texture::{ChunkCodec, TtpfPool, TtpfPoolBuilder, TtpfWriteOptions};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn make(keys: &[u64]) -> Vec<u8> {
    let mut pool = TtpfPoolBuilder::new();
    for &key in keys {
        let rgba = (0..256 * 256 * 4)
            .map(|i| (i * 13 + key) as u8)
            .collect::<Vec<_>>();
        pool.add_rgba8(key, 256, 256, &rgba).unwrap();
    }
    pool.build(TtpfWriteOptions {
        codec: ChunkCodec::Raw,
        ..Default::default()
    })
    .unwrap()
}

fn run(folder: &Path, out: &str, cap: usize) -> Output {
    Command::new(env!("CARGO_BIN_EXE_americasm-assetconv"))
        .current_dir(folder)
        .args([
            "repack-pools",
            "sample",
            "inputs/keys.tsv",
            out,
            "--max-bytes",
            &cap.to_string(),
        ])
        .output()
        .unwrap()
}

#[test]
fn emits_only_requested_keys_at_the_exact_size_limit_and_preserves_every_mip() {
    let root = std::env::temp_dir().join(format!("small-pools-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let input = root.join("inputs");
    fs::create_dir(&input).unwrap();
    let first = make(&[4, 3, 9]);
    let second = make(&[11, 7]);
    fs::write(input.join("day.ttpf"), &first).unwrap();
    fs::write(input.join("evening.ttpf"), &second).unwrap();
    let keys =
        "000000000000000b\tevening.ttpf\n0000000000000004\tday.ttpf\n0000000000000003\tday.ttpf\n";
    fs::write(input.join("keys.tsv"), keys).unwrap();
    let limit = make(&[3, 4]).len();
    let output = run(&root, "out", limit);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = String::from_utf8(output.stdout).unwrap();
    assert!(report.contains("textures=3 pools=2"), "{report}");
    let again = run(&root, "--check", limit);
    assert!(again.status.success());
    assert_eq!(report.as_bytes(), again.stdout);
    assert!(!root.join("--check").exists());
    let out = root.join("out");
    let table = fs::read_to_string(out.join("keys.tsv")).unwrap();
    assert_eq!(
        table,
        "0000000000000003\tsample_0000.ttpf\n0000000000000004\tsample_0000.ttpf\n000000000000000b\tsample_0001.ttpf\n"
    );
    assert_eq!(fs::read_dir(&out).unwrap().count(), 3);
    for (n, keys) in [(0, vec![3, 4]), (1, vec![11])] {
        let raw = fs::read(out.join(format!("sample_{n:04}.ttpf"))).unwrap();
        assert!(raw.len() <= limit);
        assert_eq!(raw, make(&keys));
        let pool = TtpfPool::parse(raw).unwrap();
        assert_eq!(pool.keys, keys);
        for key in keys {
            let from = if key == 11 { &second } else { &first };
            let original = TtpfPool::parse(from.clone()).unwrap();
            let src = original.decode_by_key(key).unwrap();
            let dst = pool.decode_by_key(key).unwrap();
            assert_eq!(src.mips, dst.mips);
            assert_eq!(src.format, dst.format);
        }
    }
    assert!(!run(&root, "out", limit).status.success());
    assert_eq!(fs::read(input.join("day.ttpf")).unwrap(), first);
    assert_eq!(fs::read(input.join("evening.ttpf")).unwrap(), second);
    assert_eq!(fs::read_to_string(out.join("keys.tsv")).unwrap(), table);
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn invalid_selection_or_truncated_pool_leaves_no_partial_outputs() {
    let root = std::env::temp_dir().join(format!("bad-pools-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let input = root.join("inputs");
    fs::create_dir(&input).unwrap();
    let raw = make(&[3, 4]);
    fs::write(input.join("a.ttpf"), &raw).unwrap();
    fs::write(input.join("b.ttpf"), &raw[..raw.len() - 1]).unwrap();
    let limit = make(&[3]).len();
    let good = "0000000000000003\ta.ttpf\n";
    for (suffix, cap, reason) in [
        ("", limit - 1, "size limit"),
        (good, limit, "duplicate"),
        ("123\ta.ttpf", limit, "key"),
        ("00000000000000ff\ta.ttpf", limit, "missing"),
        ("0000000000000004\tb.ttpf", limit, "invalid raw"),
    ] {
        fs::write(input.join("keys.tsv"), format!("{good}{suffix}")).unwrap();
        let reply = run(&root, "out", cap);
        assert!(!reply.status.success());
        let err = String::from_utf8_lossy(&reply.stderr);
        assert!(err.contains(reason), "{err}");
        assert!(!root.join("out").exists());
    }
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn rejects_mutated_streaming_metadata_and_merges_sources_by_key() {
    let root = std::env::temp_dir().join(format!("descriptor-pools-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let input = root.join("inputs");
    fs::create_dir(&input).unwrap();
    fs::write(input.join("day.ttpf"), make(&[9])).unwrap();
    fs::write(
        input.join("keys.tsv"),
        "0000000000000009\tday.ttpf\n0000000000000003\tevening.ttpf\n",
    )
    .unwrap();
    let source = make(&[3]);
    let first = TtpfPool::parse(source.clone()).unwrap().etpf_offset + 16;
    let combined = make(&[3, 9]);
    let cap = combined.len();
    let evening = input.join("evening.ttpf");
    fs::write(&evening, &source).unwrap();
    let good = run(&root, "out", cap);
    assert!(good.status.success());
    assert_eq!(
        fs::read(root.join("out/sample_0000.ttpf")).unwrap(),
        combined
    );
    assert_eq!(
        fs::read_to_string(root.join("out/keys.tsv")).unwrap(),
        "0000000000000003\tsample_0000.ttpf\n0000000000000009\tsample_0000.ttpf\n"
    );
    for (offset, mask) in [(first + 12, 1), (first + 11, 1), (first + 6, 128), (15, 1)] {
        let mut bad = source.clone();
        bad[offset] ^= mask;
        fs::write(&evening, &bad).unwrap();
        for dest in ["--check", "bad"] {
            let reply = run(&root, dest, cap);
            assert!(!reply.status.success(), "accepted mutation at {offset}");
            assert!(String::from_utf8_lossy(&reply.stderr).contains("invalid raw"));
            assert!(!root.join(dest).exists());
        }
    }
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn rolls_back_after_a_written_part_and_rejects_bad_page_offsets() {
    let root = std::env::temp_dir().join(format!("multi-pools-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let input = root.join("inputs");
    fs::create_dir(&input).unwrap();
    let a = make(&[3, 4]);
    fs::write(input.join("a.ttpf"), &a).unwrap();
    let mut b = make(&[5, 6]);
    let offset = TtpfPool::parse(b.clone()).unwrap().etpf_offset + 16 + 8;
    let page = b[offset..offset + 4].to_vec();
    b[offset + 16..offset + 20].copy_from_slice(&page);
    fs::write(input.join("b.ttpf"), &b).unwrap();
    fs::write(
        input.join("keys.tsv"),
        "0000000000000003\ta.ttpf\n0000000000000004\ta.ttpf\n0000000000000006\tb.ttpf\n",
    )
    .unwrap();
    let reply = run(&root, "out", make(&[3]).len());
    assert!(!reply.status.success());
    assert!(String::from_utf8_lossy(&reply.stderr).contains("invalid raw"));
    assert!(!root.join("out").exists());
    assert_eq!(fs::read(input.join("b.ttpf")).unwrap(), b);
    assert_eq!(fs::read(input.join("a.ttpf")).unwrap(), a);
    fs::remove_dir_all(&root).unwrap();
}
