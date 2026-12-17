# am-diag for AI agents

Use this when you debug sync, animation, vehicles, scripts or performance from a recorded run.
Never guess from screenshots first; read the summary.

## Loop

1. `am-diag summary <run> --json > summary.json`. Read `result` first; the exit code follows it:

   | result | exit | meaning |
   | --- | --- | --- |
   | `PASS` | 0 | every applicable check had enough measured evidence and stayed within limits |
   | `FAIL` | 4 | at least one confirmed problem (measured, exactly joined or recorder-reported) |
   | `INCONCLUSIVE` | 5 | some evidence, not enough to decide (e.g. foot positions without contact, estimated-only findings, one client) |
   | `MISSING_DATA` | 6 | a check's inputs were never recorded |
   | `UNSUPPORTED` | 7 | the bundle declares a newer `record_schema` than this am-diag reads |
   | `INVALID_SESSION` | 8 | not evidence at all (creator, loading, empty, recorder marked invalid) |

   `checks[]` says which check produced the result and why. Missing data is never a pass. The
   old `verdict` (`ok`/`warn`/`fail`) is kept for `/1` readers: `ok` only when `result` is PASS.
2. If `result == "INVALID_SESSION"`, the run is not evidence (a client was in the creator or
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

Stage numbers and names come from `americasm_diagschema::STAGES` (24 stages). The chain for one
body sample is joined the way the recorder numbers things: receiver rows (stage 12 onward) by
`frame_id` and `server_tick` (receiver `sequence` is the server tick), the server publish row
bridges `server_tick` to the sender `seq`, and stages 4 to 9 join by `seq`. Every hop carries a
join quality, `exact`, `derived`, `estimated` or `none`. `pipeline_latency[]` and
`end_to_end_ms` use these joins. A stage in `missing_stages` was never recorded (probe missing or
trace filter), which is different from "slow". Stage 17 (correction) only logs when it fires and
is never listed as missing.

## Incident records (root cause)

`incident_records[]` (schema `am-diag.incident/1`, one per incident; `summary --write-incidents`
also writes them to `<run>/am-diag-incidents.jsonl`) walk the chain for the worst sample and
compare every stage with what the sender actually sent:

* `first_divergent_stage {index,name,category,corr}`: the first stage that is off and does not
  heal before render. `absorbed` lists stages that were off but healed. `last_verified_stage`
  is the last good one. `per_stage[]` holds `status` (`ok`, `divergent`, `missing`,
  `not_compared`), `error_m`, `tolerance_m`, `latency_ms`, `corr` per stage.
* `attribution` uses the crate's verdicts: `FAIL` only when nothing before the divergent stage
  is missing and every join up to it is `exact` or `derived`. A gap before it gives
  `INCONCLUSIVE` and the stage moves to hypotheses.
* `suspected_root_cause.confirmed[]` vs `.hypotheses[]`: never present a hypothesis as a fact.
  Each entry has `stage`, `category`, `claim`, `rule`, `confidence`.
* `source_file` / `source_function` say where that stage lives in code;
  `recommended_regression_test` gives a replay command (stages up to 16) or a live scenario.
* `incident_id` is stable for the same run, detector, entity and start time.

`detector_coverage[]` says per detector whether the run had its input fields (`PASS`,
`MISSING_DATA`, `NOT_APPLICABLE`) and lists what was missing. A detector with `MISSING_DATA`
found nothing because it could not look, not because the run was fine.

To test the walk without the game: `am-diag synth <dir> --quality bad --fault server|decode|interp`
injects a 0.8 m error at stage 9, 12 or 15; `ped_frozen` must point at that stage.
`--fault jump` makes player 2 jump at 1.0 s with the legs tucked on the actor but level on the
observer (`leg_pose_mismatch` must fire); `--fault jump-ok` is the same jump animated (must stay
clean with `--quality good`).

* Correct network target but large position error → the engine body did not follow
  (look at `command`, `native_executing`, `correction_reasons`).
* `native_not_executing_ticks` > 0 → the native task was accepted but nothing played.
* Large `heading_error` while position error is small → pivot/turn problem.
* `vault_failed` → compare `expected_landing` with `actual_landing` in `actions.jsonl`.

## Field names

All measurement names come from `crates/americasm-diagschema` (one registry for the recorder
and the analyser, with every older spelling still read). `schema_compat` in the summary shows
which spellings were translated, which fields were not understood and how many body rows got
`target_vel` joined from an exactly matching interpolation row. Incidents carry `evidence`
(`measured`, `joined`, `estimated`, `recorder`); `estimated` never fails a run on its own.
A foot slide needs contact information: positions alone are counted in
`foot_samples_without_contact` and make the foot check INCONCLUSIVE.

## Stable JSON

Schema ids: `am-diag.summary/1`, `am-diag.incident/1`, `am-diag.diff/1`, `am-diag.replay/1`. Within `/1` fields are
only added, never renamed or removed. Units are in field names (`_m`, `_deg`, `_ms`, `_s`).
`am-diag detectors --json` prints the detector thresholds in use.

## Rules

* Do not treat replay results as proof the game looks right; replay never touches the engine.
* Clock alignment has an uncertainty per process (`clock_uncertainty_ms`); do not draw
  conclusions from time differences smaller than that.
* Runs contain no passwords or chat text by design; do not add them when you write probes.
