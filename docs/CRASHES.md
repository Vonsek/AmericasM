# Crashes: crash IDs, session health and the crash-fix catalogue

## For players

When AmericasM closes unexpectedly, the launcher tells you the next time you open it. If the
client wrote a crash report you also get a **crash ID**, three words such as
`otter-maple-comet`. Everyone who hits the same crash gets the same ID, so mention it when you
ask for help on Discord.

- **Copy crash ID** puts the ID and its signature on the clipboard.
- **Send this crash** sends that one crash to the developers, even with automatic bug reports
  off. It contains the crash report and the game's log lines from that session, anonymised the
  same way as bug reports (no name, IP address, player ID, Windows user or PC name, server
  address, passwords or tokens).
- With automatic bug reports on (Settings → Help) the crash is sent on its own and the popup
  says so.

## How it works

| Step | Where | File |
|---|---|---|
| The launcher starts the game and records the session (time, game process, version, host, data folder). | `apps/americasm-installer/src/session_health.rs` | `<app>\session.txt` |
| The client records how far the start got and writes `stage=clean_exit` when the player quits. | `crates/americasm-client-asi/src/boot_guard.rs` | `<data-mp>\boot-state.txt` |
| When the process ends normally without a crash before it (for example the window's close button), the client writes an exit mark from `DllMain`. | `crash_dump::write_exit_mark`, `crash::exit_looks_clean` | `<data-mp>\exit-clean.txt` |
| The client records the title build it runs on. | `crash_context.rs` | `<data-mp>\title-build.txt` |
| On a crash the client writes a report ending in a `context:` line (version, title build, last resource started, last native called). | `crash.rs`, `crash_context.rs` | `<data-mp>\asi-crash.log` |
| A problem the client understands (for now: the signatures file is missing) is left for the launcher to explain. | `crash_context::record_last_error` | `<data-mp>\last-error.txt` |
| On its next start (or the next game start) the launcher settles the session: **clean**, **abnormal** or **unknown** (the mod never loaded). An abnormal session leaves a notice. | `session_health::finish_previous` | `<app>\crash-notice.txt` |
| Settled sessions are counted per AmericasM version, host and title build. | `session_health::record_stats` | `<app>\session-stats.txt` |
| With bug reports on, the counts go out as `americasm.sessions/1`; crashes go out in `americasm.bugreport/1` with a `crash` and `session` object. | `bug_report.rs` | queue `<app>\bug-reports\queue\` |

A session is **abnormal** when the client got past loading and never wrote `clean_exit` or the
exit mark (a
crash, a hang the player killed, a power cut), or when a fatal crash report was written during
it. A first-chance exception the game survived is not a crash on its own.

## Crash dumps

The game registers its own crash handler (Breakpad) after ours and ends the process without
calling ours. The client puts its final filter back on top at world ready and every 30 s
(`crash::reassert_unhandled_filter`, log line `crash_filter_reasserted`); ours then writes the
report and any enabled dump first and still hands the crash on to the game's handler.

Local crash dumps are off by default. To opt in on Windows x64, set
`AMERICASM_CRASH_DUMPS=1` in the environment that starts the launcher. Remove
the variable and restart the launcher to opt out. The client reads this choice
at startup. Text reports and normal exit detection work in either mode.

With consent, the client writes `<data-mp>\last-crash.dmp` on an unhandled crash.
The dump includes module names without folder paths and the faulting thread's
registers and filtered stack. It excludes the heap. Treat the file as private.
The launcher moves it to
`<app>\crash-dumps\` (newest 3 kept) and sends it **only** when the player presses
**Send this crash**, and only when it is 300 KB or smaller. Automatic bug reports never carry a
dump. On the server it is stored with the report and never posted to GitHub. Open it with
WinDbg or Visual Studio next to the matching `americasm.pdb` and the title's symbol database.

## Crash signature and crash ID

The signature is the first stack frame that is not Windows or the C runtime, normalised so it is
the same on every PC with the same build:

- `title-<title build>+0x<offset>`: inside the game. The title build is the game image's PE
  time stamp and size (`675b2000-9a3000`).
- `americasm.asi-<version>+0x<offset>`: inside AmericasM.
- `<module>+0x<offset>`: any other DLL.
- `americasm.asi-<version>!<source file>:<line>`: a Rust panic (the message is left out so the
  same panic always groups together).

The crash ID is three words from a fixed list of 256, picked by the first three bytes of the
signature's BLAKE3 hash (`crash_id.rs`). The list must never change.

## On the server side

The bug-report intake (`AmericasM-Ops`, `apps/americasm-discord/src/intake.rs`) files one GitHub
issue per crash signature and adds a comment for each new report of it. Session counts are
summed per version, host and title build into `crash-stats.json` and served at
`/api/bug-report/stats` as the crash-free rate per build. The release gate checks that a new
build adds no new signature to the top 5.

## Crash-fix catalogue

Every engine crash we know and its fix: [CRASH_FIXES.md](CRASH_FIXES.md), generated from
`crates/americasm-client-asi/src/crash_fixes/`. Script calls the engine would crash on are
refused at the door with a script error (`crash_fixes/door.rs`).

## Testing a crash on purpose

Start the game with `AMERICASM_CRASH_TEST=1`, open the F8 console and run `crashtest null` (an
access violation) or `crashtest panic`. Close the game if it hangs, open the launcher: the crash
notice shows the crash ID.
