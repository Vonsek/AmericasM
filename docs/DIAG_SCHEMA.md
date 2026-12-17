# Diagnostics run bundle — schema v1

Machine format written by `americasm-diagrun` (client `americasm.asi` and `americasm-server`
built with `--features diag`). Human guide: `docs/DIAGNOSTICS.md`. Analysis tools:
`tools/am-diag` (branch `team/diag-tools`).

## Field registry and versions

Field names are defined once, in `crates/americasm-diagschema` (`FIELDS` for measurements the
analyser reads, `PASSTHROUGH` for known extras, `ENVELOPE`). Each field lists every spelling it
has had, preferred first; recorders write the first, `am-diag` reads all of them. Spellings
are only aliased when they mean the same measurement: `native_seat` is not `physical_seat`, a
proposed ownership `new_epoch` is not `ownership_epoch`, a contact estimate is not a contact.

`tools/am-diag/tests/recorder_compat.rs` drives the real recorder through every emitter and
fails when it writes a field the registry does not know, or when the analyser stops using what
the recorder measured. Fix a failure by registering the spelling, never by renaming in one
place only.

Recorders that know the registry write `record_schema: "americasm.diag.record/2"` into
`manifest.json`; bundles without it are read as version 1. A bundle declaring a newer version
than the analyser knows is reported as `UNSUPPORTED` instead of being half-read. Adding a field
or a spelling does not change the version; changing what a field means does.

## Layout

```text
<AMERICASM_DIAG_DIR>/<run_id>/            one run (all processes share AMERICASM_DIAG_RUN)
  <client_id>/                            one process: AMERICASM_DIAG_TAG (client-A, client-B, server)
    manifest.json                         who/what/how (below)
    summary.json                          counts per stream/event, errors, drops (rewritten every 10 s)
    <stream>.jsonl                        records, one JSON object per line
    files/  files.jsonl                   attached evidence (crash logs, stall reports) and its index
    CAPPED.json                           present only if the disk cap (AMERICASM_DIAG_MAX_MB) was hit
```

A process that starts twice with the same tag in one run gets `<tag>.2`, `<tag>.3`, ...
Run-level files (`incidents.jsonl`, merged timelines, reports) are written by the analysis tools,
not by the game.

## Record envelope (every line)

| field | type | meaning |
|---|---|---|
| `event` | string | event name, dotted (`sync.remote.body`, `script.error`) |
| `mono_us` | u64 | monotonic µs since this process started recording |
| `utc_us` | u64 | wall clock, µs since Unix epoch (same PC → comparable; across PCs use `clock-sync`) |
| `rec` | u64 | record counter of this process (all streams), gaps = dropped records |
| `frame_id` | u64 | game-frame counter (client main-thread ticks; server ticks), 0 before the first |
| `client_id` | string | the participant folder name (`AMERICASM_DIAG_TAG`) |

Units are in field names: `_m` metres, `_mps` m/s, `_rad`, `_deg`, `_ms`, `_us`, `_mb`, `_bytes`.
Positions are `[x,y,z]` world metres; quaternions `[x,y,z,w]`. Hashes are hex strings (`"0x705e61f2"`).
Fields that are unknown are left out (never `0` as a stand-in); NaN/inf become `null`.
`detail` fields hold any Rust `Debug` value converted to JSON (structs → objects, enum variant name in `_t`).

## Entity fields (sync records)

`entity` (`"player:2"`, the grouping key), `entity_type` (`player|vehicle|npc|prop|object|projectile`),
`net_id` (player id for players), optional `generation`, `owner_id`, `routing_bucket`,
`ownership_epoch`, `model_hash`, `instance_id` (run-local id of the physical engine instance —
recycled handles get a new id; never a raw pointer), `entity_valid`, `streamed_in`.

Source fields: `source_tick` (sender's `tick_ms`), `sequence` (sender `seq`), `snapshot_id`,
`server_tick`, `server_time_ms`. **Join key across processes: `entity` + `sequence`.**

## Streams

| stream | events | rate |
|---|---|---|
| `timeline` | `sync.local.sample`, `sync.local.publish`, `sync.server.receive`, `sync.server.accept`, `sync.server.reject`, `sync.server.publish` (+`observer`), `sync.remote.receive`, `sync.remote.interpolate`, `sync.remote.apply` | publish/receive always; per-tick stages for traced entities |
| `locomotion` | `sync.remote.body` (target vs physical body, errors, command, correction, grounded…), `sync.remote.feet` | per tick, traced entities |
| `interpolation` | `interp` (source/arrival/render ms, delay, buffer depth, alpha, extrapolation, accepted/rejection) | per decision, traced |
| `actions` | `action.detected|published|received|requested|accepted|started|completed|cancelled|rejected|timeout` (+`action_id`, `action`) | every step |
| `vehicles` | `vehicle.body` (target_/body_ pose, inputs, health) | per tick, traced |
| `entities` | `entity.<lifecycle>`, `ownership.<phase>`, `seat.<phase>`, `life.<Teleport|Respawn|Death|Damage|ScriptSpawn>`, `world.<WorldSyncEvent variant>` | every event |
| `sync` | `sync.snapshot.local|remote_players|vehicles|world` | once per sample (default 1 s) |
| `scenario` | `state` (`in_creator`, `world_ready`, `routing_bucket`, `loading`…), `marker` (`name`) | on change / per sample |
| `clock-sync` | `clock`: client `server_time_ms_est`, `rtt_ms`, `uncertainty_ms`; server `server_time_ms` | per sample |
| `transport` | `net.stats` (`rx_bytes_per_s`, `tx_bytes_per_s`, `channel`, rtt, loss, interp, render clock, per-name counts), `net.Connected|Disconnected|PlayerJoined|…`, full level: `net.event_in`, `net.snapshot`, `net.local_tx`, `net.local_veh_tx` | per sample / every event |
| `scripts` | `script.error` (`resource`, `message`, `kind`, `quarantined`), `script.print`, `script.resources` (per-resource tick µs, memory), full: `script.event_in|event_out|event_local` (`name`, `bytes`) | every / per sample |
| `nui` | `nui.state` (backend, focus, frames), `nui.js_error` (`resource`, `detail`: kind, msg, src, line, col, stack, url), full: `nui.callback`, `nui.focus_grant` | per sample / every |
| `perf` | `frame.stats` (`fps`, `frame_ms`, `ram_mb`, `vram_mb`, p50/p95/p99/max per thread, RAM/system/VRAM detail), `frame.hitch` (`thread`, `frame_ms`) | per sample / every hitch ≥ 50 ms |
| `frames` | `frame.present`, `frame.tick` | every frame, full level |
| `crashes` | `crash.log_grew` (+ copy in `files/`) | every |
| `incidents` | `<detector>` online incidents (entity, values) | every |
| `replay` | deterministic replay inputs (`cfg`, `arrival`, `snap`, `render`) | full level |
| `log` | every `americasm.log` line: `event` = category, `msg` = full detail | every |
| `run` | `start`, `finish` | once |

## manifest.json

`run_id, tag, role (client|server), pid, level (basic|full), started_unix_ms, started_utc,
sample_ms, max_mb, hud, skip_streams, os, arch, diagrun_version, env` (every `AMERICASM_*`/`LARP_*`
setting, secrets redacted) plus role fields — client: `client_version, git_sha, build_profile,
protocol, exe, log_dir, data_mp_dir, crash_logs`; server: version, git sha, config path, tick rate,
effective convars, resources with hashes.

## summary.json

`run_id, tag, role, level, started_unix_ms, updated_unix_ms, duration_s, finished, lines, dropped,
bytes, errors_total, stream_bytes{}, events[{stream,event,n,first_t,last_t}], last_errors[]`
(`first_t`/`last_t` in unix ms). A process killed by a crash leaves `finished:false` and a summary up
to 10 s old; the `.jsonl` files are flushed every 200 ms.

## Sample

`crates/americasm-diagrun/testdata/sample-run/` is generated by
`cargo run -p americasm-diagrun --features enabled --example sample_run -- <dir> <tag>`
(server, client-A, client-B): player 2 walks, pivots at 3 s, and client B's copy freezes
4.0–4.6 s then hard-snaps (`ped_frozen`, `correction_storm` material).
