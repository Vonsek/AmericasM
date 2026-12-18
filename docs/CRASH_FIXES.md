# Crash-fix catalogue

Generated from `crates/americasm-client-asi/src/crash_fixes/` (one file per fix). Do not edit by hand: change the fix's file and run `AMERICASM_BLESS_CRASH_FIXES=1 cargo test -p americasm-client-asi crash_fixes`.

A crash signature is `<module>-<version or build>+0x<offset>` of the first frame that is not Windows itself. The launcher shows it as a three-word crash ID; see `docs/CRASHES.md`.

| Fix | Issue | Signature | What crashed |
|---|---|---|---|
| [ped-ptr-array](#ped-ptr-array) | #26 | `title-<Series X 1.0.2.1>+0x00613b56 (ACCESS_VIOLATION reading 0x8 or a non-canonical address)` | The engine type-checks a destroyed ped still listed in a container's CPed* array. |
| [gearbox-natives](#gearbox-natives) | #214 | `title-<build>+<gear native handler> (ACCESS_VIOLATION reading the gearbox of a new car)` | A script asks a new car (no active gearbox yet) for its gear count. |
| [script-tick-thread](#script-tick-thread) | #229 | `no crash signature: SyncInvokeError::WrongThread on ~80% of native calls, stall watcher on a wrong thread` | The script tick runs on several worker threads, but only the first one was allowed to call natives. |
| [story-restart](#story-restart) | N5 | `title-<build>+0x03de5d73 (game assert, 0x80000003)` | The main story script restarts while the shaders build at about 2 fps before world_ready, and the game asserts. |
| [seat-index](#seat-index) | - | `title-<build>+<SET_PED_INTO_VEHICLE handler> (ACCESS_VIOLATION reading past the seat array)` | A script seats a ped in a seat number the car doesn't have. |
| [hang-kill](#hang-kill) | #257 | `title-<build>+0x02215c35 (write to 0, kind HANG_KILL)` | The game's own watchdog ends the process on purpose when its main loop has not ticked for 30 s. |
| [listener-list](#listener-list) | #258 (#284, #286) | `title-<build>+0x04e98e1a (read, ACCESS_VIOLATION)` | A ped event relay calls a listener that was freed without being unregistered, and the game reads its broken vtable. |
| [script-restart](#script-restart) | #278-#285, #287 | `title-<build>+0x03de5877 / +0x03de5d73 (BREAKPOINT_ASSERT), then +0x022106e0` | A game script restarts a program JustNoScript stops, over and over, until the script VM's call stack is full and the game asserts. |

## ped-ptr-array

- **Issue:** #26
- **Signature:** `title-<Series X 1.0.2.1>+0x00613b56 (ACCESS_VIOLATION reading 0x8 or a non-canonical address)`
- **What crashed:** The engine type-checks a destroyed ped still listed in a container's CPed* array.
- **Reproduce:** Join any server with the fix off: the game closes 0.3-1 s after world_ready, right after the local model swap.
- **Engine site:** title+0x6f9a40 loops the array (data +0x78, u16 count +0x80) and calls title+0x6fa320 -> title+0x613b40 (vtbl[1] type check); site ped_ptr_array_scan_site
- **Fix:** `stability_hooks::compact_ped_ptr_array`
- **Test:** `asi_tests::stale_ped_ptr_array_compaction_drops_dead_and_null_entries_only`

## gearbox-natives

- **Issue:** #214
- **Signature:** `title-<build>+<gear native handler> (ACCESS_VIOLATION reading the gearbox of a new car)`
- **What crashed:** A script asks a new car (no active gearbox yet) for its gear count.
- **Reproduce:** Spawn a car with a client script and call GetVehicleNumberOfGears (0x5480F51BCA4DD119) before anyone drives it.
- **Engine site:** native handlers 0x5480F51BCA4DD119 and 0xAD1695F626AD9EE8; gearbox lookup vehicle_gearbox::with_gearbox
- **Fix:** `vehicle_gearbox::check_gear_native (called from native_table::invoke_checked)`
- **Test:** `vehicle_gearbox::tests::gearbox_natives_wait_for_a_gearbox`

## script-tick-thread

- **Issue:** #229
- **Signature:** `no crash signature: SyncInvokeError::WrongThread on ~80% of native calls, stall watcher on a wrong thread`
- **What crashed:** The script tick runs on several worker threads, but only the first one was allowed to call natives.
- **Reproduce:** Play for a few minutes: synchronous native calls start failing as soon as the tick moves to another worker.
- **Engine site:** script tick call site (script_tick_call_site, after hook on_script_tick_after)
- **Fix:** `runtime::record_script_tick_heartbeat and native_invoker::drain_on_script_thread`
- **Test:** `runtime::tests::record_script_tick_heartbeat_updates_registered_tid_across_worker_threads`

## story-restart

- **Issue:** N5
- **Signature:** `title-<build>+0x03de5d73 (game assert, 0x80000003)`
- **What crashed:** The main story script restarts while the shaders build at about 2 fps before world_ready, and the game asserts.
- **Reproduce:** Cold start with an empty cache (about 1 in 6 starts crashed without the fix).
- **Engine site:** scrThread::CreateThread entry (scr_create_thread), program hash 0xf024c932
- **Fix:** `runtime::on_create_thread (refuses STORY_RESTARTED_SCRIPT, logs story_scripts refused restart once)`
- **Test:** `live gate: 12 cold starts, runs 1 and 7 with an empty cache; PASS = no crash, world_ready, one story_scripts refused restart line`

## seat-index

- **Issue:** -
- **Signature:** `title-<build>+<SET_PED_INTO_VEHICLE handler> (ACCESS_VIOLATION reading past the seat array)`
- **What crashed:** A script seats a ped in a seat number the car doesn't have.
- **Reproduce:** From a client script: SetPedIntoVehicle(PlayerPedId(), car, 40).
- **Engine site:** native handler SET_PED_INTO_VEHICLE 0x61E3F9C208A4F29D
- **Fix:** `crash_fixes::seat_index::seat_verdict (called from crash_fixes::door::check)`
- **Test:** `crash_fixes::seat_index::tests::seat_numbers_outside_the_car_are_refused`

## hang-kill

- **Issue:** #257
- **Signature:** `title-<build>+0x02215c35 (write to 0, kind HANG_KILL)`
- **What crashed:** The game's own watchdog ends the process on purpose when its main loop has not ticked for 30 s.
- **Reproduce:** Stall the main thread for more than 30 s (seen at 9-20 fps with long Lua and world-sync ticks).
- **Engine site:** hang watchdog thread 0x2215A60, kill at 0x2215C35, heartbeat g_hang_heartbeat 0x71B6338 set by 0x22159F0
- **Fix:** `crash::build_report (verdict: hang_kill line via crash_context::is_hang_kill); installer crash_id kind HANG_KILL`
- **Test:** `crash_context::tests::hang_kill_is_recognised_by_its_bytes, crash_id::tests::game_hang_watchdog_kill_is_its_own_kind`

## listener-list

- **Issue:** #258 (#284, #286)
- **Signature:** `title-<build>+0x04e98e1a (read, ACCESS_VIOLATION)`
- **What crashed:** A ped event relay calls a listener that was freed without being unregistered, and the game reads its broken vtable.
- **Reproduce:** Not reproduced on demand: seen once on a busy RP server (remote cars spawning and despawning) on 3.6.0.
- **Engine site:** event_list_broadcast 0x4E98DD0 from relay vfunc 0x20A4500, call sites 0x20A45AD and 0x20A4628 (ENGINE_ATLAS CRASH40)
- **Fix:** `stability_hooks::on_before_listener_broadcast (crash_fixes::listener_list::compact)`
- **Test:** `crash_fixes::listener_list::tests`

## script-restart

- **Issue:** #278-#285, #287
- **Signature:** `title-<build>+0x03de5877 / +0x03de5d73 (BREAKPOINT_ASSERT), then +0x022106e0`
- **What crashed:** A game script restarts a program JustNoScript stops, over and over, until the script VM's call stack is full and the game asserts.
- **Reproduce:** Seen 8 times on one asx-framework server (#278-#285, #287): just_no_script suppressed prog_hash=0xd565c1bf / 0x2f44071a total=128+ before the assert.
- **Engine site:** script VM interpreter 0x3de2550 (stack check at 0x3de5877 and 0x3de5d73), scr_vm_run_function 0x3de1f10 (ENGINE_ATLAS CRASH40)
- **Fix:** `runtime::on_create_thread (crash_fixes::script_restart::refuse_repeated_start)`
- **Test:** `crash_fixes::script_restart::tests`
