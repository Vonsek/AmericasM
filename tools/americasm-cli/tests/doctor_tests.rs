use std::fs;
use std::path::PathBuf;

use americasm_cli::{has_errors, run_doctor};

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("am_doctor_{tag}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn res(root: &std::path::Path, dir: &str, name: &str, deps: &[&str]) {
    let d = root.join(dir);
    fs::create_dir_all(&d).unwrap();
    let deps: Vec<String> = deps.iter().map(|x| format!("\"{x}\"")).collect();
    fs::write(
        d.join("resource.toml"),
        format!(
            "[resource]\nname = \"{name}\"\nversion = \"1.0.0\"\ndependencies = [{}]\n",
            deps.join(",")
        ),
    )
    .unwrap();
}

#[test]
fn clean_dir_has_no_errors() {
    let r = tmp("clean");
    res(&r, "a", "a", &[]);
    res(&r, "b", "b", &["a"]);
    assert!(!has_errors(&run_doctor(&r)), "{:?}", run_doctor(&r));
}

#[test]
fn reports_duplicates_cycles_globs_and_oversize() {
    let r = tmp("bad");
    res(&r, "a", "a", &["b"]);
    res(&r, "b", "b", &["a"]);
    res(&r, "dup1", "same", &[]);
    res(&r, "dup2", "same", &[]);
    fs::create_dir_all(r.join("fx")).unwrap();
    fs::write(
        r.join("fx/fxmanifest.lua"),
        "fx_version 'cerulean'\nfiles { 'a/**/b/**/c/**/d/**/e/**/f/**' }\n",
    )
    .unwrap();
    fs::create_dir_all(r.join("big")).unwrap();
    fs::write(r.join("big/resource.toml"), vec![b'#'; 1024 * 1024 + 1]).unwrap();
    fs::create_dir_all(r.join(" sp ")).unwrap();
    let out: Vec<String> = run_doctor(&r).iter().map(|f| f.to_string()).collect();
    let all = out.join("\n");
    for needle in [
        "duplicate resource name",
        "dependency problem",
        "pathological glob",
        "manifest larger",
        "invalid resource folder name",
    ] {
        assert!(all.contains(needle), "missing {needle} in:\n{all}");
    }
}

#[cfg(unix)]
#[test]
fn reports_symlinks() {
    let r = tmp("sym");
    res(&r, "a", "a", &[]);
    std::os::unix::fs::symlink("/etc", r.join("a/link")).unwrap();
    assert!(run_doctor(&r).iter().any(|f| f.message.contains("symlink")));
}
