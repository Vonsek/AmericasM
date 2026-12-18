//! N5: the story script restarting during a slow shader build trips a game assert.
//!
//! The fix lives in workstream C's files (the `scrThread::CreateThread` filter in `runtime.rs`,
//! with `story_guard.rs` and `boot_spawn.rs`) and is only listed here.

use super::CrashFix;

pub const FIX: CrashFix = CrashFix {
    id: "story-restart",
    issue: "N5",
    signature: "title-<build>+0x03de5d73 (game assert, 0x80000003)",
    summary: "The main story script restarts while the shaders build at about 2 fps before world_ready, and the game asserts.",
    reproduce: "Cold start with an empty cache (about 1 in 6 starts crashed without the fix).",
    engine_site: "scrThread::CreateThread entry (scr_create_thread), program hash 0xf024c932",
    fix: "runtime::on_create_thread (refuses STORY_RESTARTED_SCRIPT, logs story_scripts refused restart once)",
    test: "live gate: 12 cold starts, runs 1 and 7 with an empty cache; PASS = no crash, world_ready, one story_scripts refused restart line",
};
