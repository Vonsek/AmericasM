# am-diag for AI agents

Use this when you debug sync, animation, vehicles, scripts or performance from a recorded run.
Never guess from screenshots first; read the summary.

## Loop

1. `am-diag summary <run> --json > summary.json` (exit 0 ok, 3 warn, 4 fail).
2. If `validity.status == "fail"`, the run is not evidence (a client was in the creator or
   loading). Re-record; do not analyse it.
3. Read `headlines` (ordered, one problem per line), then `incidents` (each has `detector`,
   `participant`, `entity`, `start_s`, `duration_ms`, `value`, `threshold`, `details`).
4. For an entity, read `entities[]`: `position_error_m`, `heading_error_deg` (stats `n mean p50
   p95 p99 max`), `hard_corrections`, `correction_reasons`, `native_not_executing_ticks`,
   `forced_write_ticks`, `foot_slide_max_m` + `foot_contact_source` (`native`, `estimate`,
   `reported`), `actions_by_type`, `pipeline_latency[] {from,to,ms}`, `end_to_end_ms`,
   `missing_stages`.
5. To see raw evidence around an incident, read the client's `.jsonl` lines whose `mono_us` is
   near it (or open `report.html` and click the incident).
6. After a code change, record the same scenario again and run
   `am-diag diff <before> <after> --entity player:2 --json`. Report every row with
   `verdict: "worse"` as well as the improvements. Exit 4 = at least one regression.
7. For interpolation changes you can skip the game: `am-diag replay <run> --out old.jsonl`
   with the old build, `am-diag replay <run> --compare old.jsonl` with the new build.

## Reading the pipeline

Stages, in order: `sync.local.sample → sync.local.publish → sync.server.receive →
sync.server.accept → sync.server.publish → sync.remote.receive → sync.remote.interpolate (interp)
→ sync.remote.apply → sync.remote.body`. They are joined by `entity` + `sequence`. Where the
latency jumps is where to look. A stage in `missing_stages` was never recorded (probe missing or
trace filter), which is different from "slow".

* Correct network target but large position error → the engine body did not follow
  (look at `command`, `native_executing`, `correction_reasons`).
* `native_not_executing_ticks` > 0 → the native task was accepted but nothing played.
* Large `heading_error` while position error is small → pivot/turn problem.
* `vault_failed` → compare `expected_landing` with `actual_landing` in `actions.jsonl`.

## Stable JSON

Schema ids: `am-diag.summary/1`, `am-diag.diff/1`, `am-diag.replay/1`. Within `/1` fields are
only added, never renamed or removed. Units are in field names (`_m`, `_deg`, `_ms`, `_s`).
`am-diag detectors --json` prints the detector thresholds in use.

## Rules

* Do not treat replay results as proof the game looks right; replay never touches the engine.
* Clock alignment has an uncertainty per process (`clock_uncertainty_ms`); do not draw
  conclusions from time differences smaller than that.
* Runs contain no passwords or chat text by design; do not add them when you write probes.
