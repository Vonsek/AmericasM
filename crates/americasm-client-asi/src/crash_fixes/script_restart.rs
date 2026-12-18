//! #278-#287: a game script restarted again and again until the script VM asserts.
//!
//! `JustNoScript` stops every game program that is not on the multiplayer allow list on its
//! first run. Some scripts start such a program again each time it stops (seen: `0xd565c1bf`,
//! `0x2f44071a`, at least 128 times each), and every restart takes the starting script's call
//! stack one frame deeper. The script VM checks `frame + 0x38 >= frame_end` on each call
//! (`0x3de5877` call opcode 133, `0x3de5d73` indexed call, in the interpreter `0x3de2550`) and
//! asserts when the stack is full. The N5 fix (`story-restart`) refused one program by hash;
//! this refuses any program `JustNoScript` stops once it was asked for more than
//! [`REPEATED_START_LIMIT`] times. The `title+0x22106e0` assert in the same logs is the game's
//! out-of-memory fatal on its Breakpad thread while it handles the first one, a consequence.

use super::CrashFix;

pub const FIX: CrashFix = CrashFix {
    id: "script-restart",
    issue: "#278-#285, #287",
    signature: "title-<build>+0x03de5877 / +0x03de5d73 (BREAKPOINT_ASSERT), then +0x022106e0",
    summary: "A game script restarts a program JustNoScript stops, over and over, until the script VM's call stack is full and the game asserts.",
    reproduce: "Seen 8 times on one asx-framework server (#278-#285, #287): just_no_script suppressed prog_hash=0xd565c1bf / 0x2f44071a total=128+ before the assert.",
    engine_site: "script VM interpreter 0x3de2550 (stack check at 0x3de5877 and 0x3de5d73), scr_vm_run_function 0x3de1f10 (ENGINE_ATLAS CRASH40)",
    fix: "runtime::on_create_thread (crash_fixes::script_restart::refuse_repeated_start)",
    test: "crash_fixes::script_restart::tests",
};

/// Starts of one game program let through before the thread filter refuses it.
pub const REPEATED_START_LIMIT: u32 = 3;

/// Whether `scrThread::CreateThread` refuses a start: `JustNoScript` is stopping scripts, the
/// program is not on its allow list, and this is start number `starts_so_far` (counting this
/// one), past [`REPEATED_START_LIMIT`].
pub fn refuse_repeated_start(
    starts_so_far: u32,
    allowlisted: bool,
    stopping_scripts: bool,
) -> bool {
    stopping_scripts && !allowlisted && starts_so_far > REPEATED_START_LIMIT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_stopped_programs_started_again_and_again_are_refused() {
        // The first starts go through (JustNoScript stops them as before).
        for n in 1..=REPEATED_START_LIMIT {
            assert!(!refuse_repeated_start(n, false, true));
        }
        assert!(refuse_repeated_start(REPEATED_START_LIMIT + 1, false, true));
        assert!(refuse_repeated_start(128, false, true));
        // Allowed multiplayer scripts, or no JustNoScript (singleplayer): never.
        assert!(!refuse_repeated_start(1000, true, true));
        assert!(!refuse_repeated_start(1000, false, false));
        // Not counted (table full): never.
        assert!(!refuse_repeated_start(0, false, true));
    }
}
