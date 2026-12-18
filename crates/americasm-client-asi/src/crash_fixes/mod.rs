//! The crash-fix catalogue: every engine crash we know and how the client keeps it from
//! happening, one file per crash.
//!
//! Each entry names the crash signature it fixes (as the launcher's crash ID shows it), how to
//! reproduce it, the engine site, where the fix lives and the test that keeps it fixed. Older
//! fixes stay in the module that owns the engine hook and are listed here; new fixes are
//! written in this folder. `docs/CRASH_FIXES.md` is generated from [`CATALOGUE`]
//! (`catalogue_doc_is_up_to_date` fails when it is stale).
//!
//! Adding an entry: copy one of the files, fill in every field, add it to [`CATALOGUE`], then
//! run `cargo test -p americasm-client-asi crash_fixes` with `AMERICASM_BLESS_CRASH_FIXES=1`
//! once to rewrite the doc.

pub mod door;
pub mod gearbox_natives;
pub mod hang_kill;
pub mod listener_list;
pub mod script_restart;
pub mod ped_ptr_array;
pub mod script_tick_thread;
pub mod seat_index;
pub mod story_restart;

/// One known crash and its fix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CrashFix {
    /// Short stable name (`ped-ptr-array`).
    pub id: &'static str,
    /// GitHub issue or bug list number (`#26`), or `-` when there is none.
    pub issue: &'static str,
    /// The crash signature as the launcher computes it (`title-<build>+0x<offset>`), or what the
    /// crash looked like when it predates crash signatures.
    pub signature: &'static str,
    /// What crashed, in one sentence.
    pub summary: &'static str,
    /// How to make it happen without the fix.
    pub reproduce: &'static str,
    /// The engine function or call site involved (see `ENGINE_ATLAS.md`).
    pub engine_site: &'static str,
    /// Where the fix lives (`module::function`).
    pub fix: &'static str,
    /// The test that keeps it fixed: a test name, or `live gate: <step>`.
    pub test: &'static str,
}

/// Every known crash fix, oldest first.
pub const CATALOGUE: &[CrashFix] = &[
    ped_ptr_array::FIX,
    gearbox_natives::FIX,
    script_tick_thread::FIX,
    story_restart::FIX,
    seat_index::FIX,
    hang_kill::FIX,
    listener_list::FIX,
    script_restart::FIX,
];

/// The catalogue as Markdown (`docs/CRASH_FIXES.md`).
pub fn catalogue_markdown() -> String {
    let mut s = String::from(
        "# Crash-fix catalogue\n\n\
         Generated from `crates/americasm-client-asi/src/crash_fixes/` (one file per fix). \
         Do not edit by hand: change the fix's file and run \
         `AMERICASM_BLESS_CRASH_FIXES=1 cargo test -p americasm-client-asi crash_fixes`.\n\n\
         A crash signature is `<module>-<version or build>+0x<offset>` of the first frame that \
         is not Windows itself. The launcher shows it as a three-word crash ID; see \
         `docs/CRASHES.md`.\n\n\
         | Fix | Issue | Signature | What crashed |\n|---|---|---|---|\n",
    );
    for f in CATALOGUE {
        s.push_str(&format!(
            "| [{}](#{}) | {} | `{}` | {} |\n",
            f.id, f.id, f.issue, f.signature, f.summary
        ));
    }
    for f in CATALOGUE {
        s.push_str(&format!(
            "\n## {}\n\n- **Issue:** {}\n- **Signature:** `{}`\n- **What crashed:** {}\n\
             - **Reproduce:** {}\n- **Engine site:** {}\n- **Fix:** `{}`\n- **Test:** `{}`\n",
            f.id, f.issue, f.signature, f.summary, f.reproduce, f.engine_site, f.fix, f.test
        ));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_entry_is_filled_in_and_unique() {
        let mut ids = std::collections::HashSet::new();
        for f in CATALOGUE {
            assert!(ids.insert(f.id), "duplicate crash fix id {}", f.id);
            assert!(
                f.id.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "{}: id must be lowercase-with-dashes",
                f.id
            );
            for (name, v) in [
                ("issue", f.issue),
                ("signature", f.signature),
                ("summary", f.summary),
                ("reproduce", f.reproduce),
                ("engine_site", f.engine_site),
                ("fix", f.fix),
                ("test", f.test),
            ] {
                assert!(!v.trim().is_empty(), "{}: {name} is empty", f.id);
                assert!(!v.contains('|'), "{}: {name} must not contain '|'", f.id);
            }
            assert!(
                f.issue == "-" || f.issue.starts_with('#') || f.issue.starts_with('N'),
                "{}: issue must be #<n>, N<n> or -",
                f.id
            );
        }
    }

    #[test]
    fn catalogue_doc_is_up_to_date() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/CRASH_FIXES.md");
        let want = catalogue_markdown();
        if std::env::var("AMERICASM_BLESS_CRASH_FIXES").is_ok_and(|v| v == "1") {
            std::fs::write(&path, &want).expect("write docs/CRASH_FIXES.md");
        }
        let have = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .replace("\r\n", "\n");
        assert_eq!(
            have, want,
            "docs/CRASH_FIXES.md is stale: run AMERICASM_BLESS_CRASH_FIXES=1 cargo test -p americasm-client-asi crash_fixes"
        );
    }
}
