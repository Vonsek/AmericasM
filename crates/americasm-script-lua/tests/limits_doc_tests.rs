//! `docs/LIMITS.md` must match the limits table (4.0 E6). Regenerate with
//! `UPDATE_LIMITS_DOC=1 cargo test -p americasm-script-lua --test limits_doc_tests`.

use americasm_script_lua::limits;

fn doc_path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/LIMITS.md")
}

#[test]
fn limits_doc_matches_the_table() {
    let want = limits::render_markdown();
    if std::env::var_os("UPDATE_LIMITS_DOC").is_some() {
        std::fs::write(doc_path(), &want).unwrap();
    }
    let have = std::fs::read_to_string(doc_path()).expect("docs/LIMITS.md is missing");
    assert_eq!(
        have.replace("\r\n", "\n"),
        want,
        "docs/LIMITS.md is out of date"
    );
}

#[test]
fn limits_are_unique_and_readable() {
    let all = limits::all();
    for l in &all {
        assert_eq!(
            all.iter().filter(|o| o.name == l.name).count(),
            1,
            "{}",
            l.name
        );
        assert_eq!(limits::get(l.name), Some(l.value));
    }
    assert_eq!(limits::get("nope"), None);
}
