# am-diag

Offline analysis for the run folders the AmericasM diagnostics build writes
(`docs/DIAG_SCHEMA.md`). Nothing here needs the game: copy a run folder to any PC and run these.

```text
am-diag summary <run> [--json] [--entity player:2] [--write-incidents]
am-diag report  <run> [-o report.html] [--embed-mb 40]
am-diag diff    <reference-run> <candidate-run> [--entity player:2] [--json] [--force]
am-diag replay  <run> [--entity player:2] [--out decisions.jsonl] [--compare decisions.jsonl] [--json]
am-diag detectors [--json]
am-diag synth   <out-dir> [--quality good|bad] [--seconds 12] [--seed 1] [--fault none|server|decode|interp|jump|jump-ok]
```

Exit codes: `0` ok, `1` bad input, `3` warnings (incidents or script errors, nothing serious),
`4` fail (a P0 detector fired, the run was invalid, a crash file exists, `diff` found a
regression, or `replay` found a divergence).

## What each command gives you

* **summary**: verdict, run validity (were both clients really in the world?), every incident,
  per-entity numbers (position/heading error, corrections, foot slide, failed actions, latency
  of every pipeline stage), performance and script errors. `--json` is the stable agent format. Every incident also gets a
  root-cause record (`incident_records`): the first pipeline stage that went wrong, confirmed
  findings kept apart from hypotheses, where to look in code and a regression test. See AGENTS.md.
* **report**: one HTML file (default `<run>/report.html`) that opens offline. Click an incident
  to zoom to ±5 s; move the mouse over any chart and every chart, plus the screenshots from each
  client nearest that moment, follow the same cursor. Per entity it shows target vs physical
  body, heading, network vs engine speed, height (vaults/ledges), corrections, native task
  accepted-but-not-executing, action lifecycles and the per-sample pipeline
  `sender → server → receiver → command → body`.
* **diff**: the before/after table for two runs of the same scenario. It refuses runs with
  different scenario names unless `--force`, and warns when network impairment, diag level,
  run length or participants differ.
* **replay**: feeds `<client>/replay.jsonl` into the *current* `americasm_proto::interp`
  code and compares every render decision with what the live client did. To compare two code
  versions without launching the game: build A → `replay run --out a.jsonl`; build B →
  `replay run --compare a.jsonl`. This checks interpolation decisions only, never the engine
  body; use a live run (`sync.remote.body`) for that.
* **synth**: makes a realistic two-client run (`bad` = frozen copy, snaps, failed vault, foot
  slide, heading lag, vehicle offset, seat mismatch, duplicate vehicle) to try the tools on.

## Timeline alignment

All times are put on the server's clock: the server's `clock` records (`server_time_ms`) map
its own `mono_us`; a client's `clock` records (`server_time_ms_est`, `uncertainty_ms`) map its
`mono_us`. A process with no clock records is mapped through `utc_us` (exact on one PC, NTP
grade across PCs). The report lists each process's clock uncertainty; differences smaller than
that are not meaningful.

## Inputs it understands beyond DIAG_SCHEMA.md

| Where | Fields am-diag reads |
|---|---|
| `sync.remote.body` / `vehicle.body` | `target_pos`, `body_after` (or `body_pos`), `position_error_m`, `target_yaw_rad`, `body_yaw_rad`, `heading_error_deg`, `network_speed_mps`, `engine_speed_mps`, `target_vel`, `body_vel`, `command`, `native_accepted`, `native_executing`, `forced_write`, `correction{hard,magnitude_m,reason}`, `left/right_foot_position`, `left/right_foot_contact` (native) or `left/right_foot_contact_estimate` (0–1), `foot_slide_m`, `alive`/`health`, `downed`, `teleport`/`loading`/`knockdown`/`ownership_change`/`exclude_reason` (excluded from detectors) |
| `action.*` | `action_id`, `action`, `expected_landing`, `actual_landing` or `vertical_mismatch_m` |
| `anim.requested` / `anim.active` | `clip` (for `animation_missing`) |
| `seat.*` | `protocol_seat`, `physical_seat` |
| `entity.spawned/adopted/recreated/destroyed/ghost` | `generation`, `instance` |
| `entity.owner_changed`, `ownership.completed` | `ownership_epoch`, `owner_id` |
| anything with `revision` | `key` (for `stale_state`) |
| `scenario/state` | `in_creator`, `loading`, `world_ready`, `bucket` (invalid run if not in the world after `scenario_start`) |
| `scenario/marker` | `name`; `teleport*`/`loading*` markers exclude ±1 s |
| `replay` | `cfg{interp_delay_ms,snapshot_interval_ms}`, `arrival{recv_ms,server_time_ms,poll_gap_ms,clock_delay_ms}`, `snap{recv_ms,server_time_ms,server_tick?,sequence,source_tick,pos,vel,yaw_rad,flags,model_hash,weapon_hash,veh_net_id,veh_model,veh_pos,veh_yaw_rad,seat_idx}`, `render{render_server_time_ms,pos (what the live client produced)}` |
| `captures/*.png|jpg|mp4` + `capture{file,marker}` | screenshots and clips, placed on the timeline |
| `.jsonl.gz` | read transparently; a truncated tail after a crash is tolerated |

Unknown events and fields are ignored, so newer recorders work with older am-diag.
