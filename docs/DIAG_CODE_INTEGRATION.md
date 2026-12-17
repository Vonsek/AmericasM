# Diagnostics recorder: integration note for Codex

Branch `team/diag-client` (latest 409ff31, base `dev` ab49224). Crate `crates/americasm-diagrun`,
API in `src/sync.rs`, detectors in `src/detect.rs`, schema in `docs/DIAG_SCHEMA.md`.

## Rules
- Build with `--features diag` on `americasm-client-asi` / `americasm-server`. Without it every
  call below is an empty `#[inline(always)]` function: no cost, no allocation.
- In a diag build: `AMERICASM_DIAG=0` off, unset = `basic`, `full` = everything (frames, replay).
  `AMERICASM_DIAG_TRACE=player:2,vehicle:*` limits per-tick sync records to those entities.
  `AMERICASM_DIAG_TAG=<scenario>` names the participant folder. `AMERICASM_DIAG_HUD=1|all`.
- Wrap anything that costs to compute (engine reads, Vec, format!) in
  `americasm_diagrun::when_traced!(ent, { ... })` or `when_on!` / `when_full!`.
- Never pass raw pointers as ids: `sync::instance_id(ptr)` gives a run-local id; call
  `sync::instance_retired(ptr)` when the engine instance is destroyed.
- `sync::body` and `sync::vehicle` also feed the online detectors (ped_position_error,
  heading_error, frozen, backstep, correction_storm, vehicle_position_error), so the more fields
  you fill, the better the incidents.

## What I already record (no Codex edits needed)
- Server: sync.server.receive / accept / publish (per observer, with server_tick, snapshot ids),
  correction.server_teleport, kicks, events, tick perf, clock-sync, authority table, resmon.
- Client: sync.local.sample / publish (send_local_state), sync.remote.receive (new seq),
  sync.remote.interpolate + sync.remote.body per tick for every avatar, read back from the engine
  outside your code (runtime/diag_sample.rs via `WorldSync::diag_avatars()` / `diag_vehicles()`),
  vehicle.body per tick, scenario state (in_creator, world_ready, loading, bucket), net stats,
  scripts, NUI, perf, crashes.
- Read-only additions in your files: `WorldSync::feel_stats()`, `diag_avatars()`,
  `diag_vehicles()` (world_sync.rs), `ClientSession::interp_stats()` (proto client.rs).

## Calls only you can place (inside your coordinated functions)
| Where | Call | Fields that matter |
|---|---|---|
| `world_sync.rs` `sync_remote_peds`, after choosing the command | `sync::stage(Stage::RemoteApply, &ent, &src, &pose, \|r\| ...)` | command, native task accepted |
| same, after the engine write/readback | `sync::body(&ent, &Body{..})` | target, body_before/after, body_yaw_rad, body_vel, command, prev_command, command_age_ms, renew_reason, cancel_reason, native_accepted, native_executing, move_blend_desired/actual, gait, forced_write, stall_ms, recovery_attempts, grounded, ground_z |
| `absorb_correction` | `Body.correction = Some(Correction{vector, reason, hard})` (inside the same body call, or a separate `sync::body` with only target+correction) | hard=true for teleport-size snaps (drives correction_storm) |
| `trace_body_frame` / foot code | `sync::feet(&ent, &Feet{..})` | foot pos/vel, contact (native or est + confidence), anim_phase, root_motion_delta, `unavailable: &["left_contact"]` for what the engine can't give |
| proto `client.rs` interpolation (sample accept/reject, render time) | `sync::interp(&ent, &Interp{..})` | source_ms, arrival_ms, clock offset (+uncertainty), sample_age_ms, interp_delay_ms, render_ms, buffer_depth, oldest/newest, alpha, extrapolation_ms/_m, accepted, rejection |
| `local_action.rs` / `remote_actions.rs` | `let id = sync::new_action_id();` then `sync::action(&ent, ActionPhase::Detected/Published/Received/Requested/Accepted/Started/Completed/Cancelled/Rejected/Timeout, id, "vault", Some(pos), \|r\| ...)` | carry the same action_id across sender and receiver (put it in the packet if you can; otherwise the analyser matches by kind+time) |
| `locomotion.rs` gait / turn decisions | `sync::body` fields gait, move_blend_*; `sync::marker("pivot", ...)` for discrete decisions | |
| seat functions (`begin_seat_request`, `seat_partner`, `flush_seat_fence`, `unseat_*`) | `sync::seat(&ent, "request"/"granted"/"native_in"/"lost"/"recovered", player, requested, protocol_seat, native_seat, reason)` | |
| vehicle owner/adopt (`bind_own_vehicle`, `try_adopt_matching_local_vehicle`, `release_retiring_vehicle`) | `sync::ownership(&ent, phase, from, to, epoch, reason)` | |
| spawn/despawn/recreate of avatars and vehicles | `sync::lifecycle(&ent, "spawned"/"destroyed"/"recreated"/"scope_leave", reason, \|r\| ...)` | always recorded, cheap |
| `sync_remote_vehicles` after write | `sync::vehicle(&ent, &VehBody{target, body, ang_vel, steer, throttle, brake, rpm, gear, ..}, \|r\| ...)` | (I already record a basic one from outside; yours can add controls) |
| anything you detect yourself (vault_failed, seat_mismatch, authority_conflict, stale_state, scope_leak, ghost/duplicate entity, recovery_mismatch, pivot_delayed, foot_sliding) | `sync::incident("seat_mismatch", Some(&ent), \|r\| { r.str("phase","start")... })` | the offline analyser adds the ±5 s context |
| replay inputs (full level only) | `sync::replay_input("sample"/"frame_delta"/"engine_obs"/"config", Some(&ent), \|r\| ...)` | |

`Ent` = `Ent::player(id)` / `Ent::vehicle(net_id)` plus generation, owner, bucket, epoch, model,
instance, entity_valid, streamed_in where known. `Src` carries source_tick, sequence,
snapshot_id, server_tick, server_time_ms so the analyser can line stages up across processes.

## Scenario validity
`scenario_state` is recorded every sample (in_creator, world_ready, loading, connected,
routing_bucket, remote_players). The analyser marks a run invalid when a participant is still in
the creator or not world_ready during the scenario window. Put `sync::marker("scenario_start",
...)` / `"scenario_end"` around scripted steps, and testers can type `diagmark <note>` in F8.

## Your qa_* modules
I could not read `qa_body/qa_motion/qa_population/qa_wardrobe/qa_prop` (branch
codex/world-sync-1217 is only on the PC). If they already compute body/feet/turn data, the
simplest bridge is one `sync::body`/`sync::feet` call at the end of each qa sample.
