//! #257: the game's own hang watchdog kills the process when its main loop stops for 30 s.
//!
//! This is not a bad pointer: a title thread (`0x2215A60`) wakes every second and, when the
//! main-loop heartbeat (`g_hang_heartbeat`, set every frame via `0x22159F0`) is 30 s old, runs
//! `mov dword ptr [0], 0; int3` at `0x2215C35`. Skipping it would turn a real deadlock into a
//! game that is frozen for ever, so the client only names it: the crash report gets a
//! `verdict: hang_kill` line and the launcher's crash ID shows kind `HANG_KILL`. The freeze
//! itself is found from the `[americasm-stall]` snapshots written before the kill.

use super::CrashFix;

pub const FIX: CrashFix = CrashFix {
    id: "hang-kill",
    issue: "#257",
    signature: "title-<build>+0x02215c35 (write to 0, kind HANG_KILL)",
    summary: "The game's own watchdog ends the process on purpose when its main loop has not ticked for 30 s.",
    reproduce: "Stall the main thread for more than 30 s (seen at 9-20 fps with long Lua and world-sync ticks).",
    engine_site: "hang watchdog thread 0x2215A60, kill at 0x2215C35, heartbeat g_hang_heartbeat 0x71B6338 set by 0x22159F0",
    fix: "crash::build_report (verdict: hang_kill line via crash_context::is_hang_kill); installer crash_id kind HANG_KILL",
    test: "crash_context::tests::hang_kill_is_recognised_by_its_bytes, crash_id::tests::game_hang_watchdog_kill_is_its_own_kind",
};
