# Diagnostics build: guide for AI agents

You are helping develop AmericasM (a multiplayer mod) on a Windows PC that has, or can get, the
private diagnostics build. Human guide: DIAGNOSTICS.md. Run format: DIAG_SCHEMA.md.

## Rules

- Every `AmericasM-Setup.exe diag ...` command takes `--json` and then prints exactly one JSON
  object on stdout. Always pass it and parse the JSON; exit code 0 means `"ok": true`.
- `AmericasM-Setup.exe` is a GUI program: in PowerShell pipe it (`& $setup diag status ... --json | Write-Output`)
  so PowerShell waits for it and the JSON arrives in order.
- Never share the kit, its files or download links outside this PC. The repo is private.
- Never edit files in the game's `data\` folder (singleplayer data).
- Close the game before `diag install`, `diag update` or `diag off`.

## Setup (once)

```powershell
gh auth status                                  # must be signed in and invited to Vonsek/AmericasM-Diag
$setup = "$env:LOCALAPPDATA\AmericasM\AmericasM.app\AmericasM.exe"   # the installed launcher
& $setup diag status --target "<game folder>" --json
```

`status` returns `{"ok":true,"action":"status","channel":"diagnostics|stable|experimental",
"installed_version":"3.5.1-diag.2","diag_installed":true,"tools_dir":"...\\diag\\bin","tools":[...]}`.
If `diag_installed` is false: `& $setup diag update --target "<game folder>" --json` (downloads
the newest kit with the gh login and installs it). If the launcher is not installed yet, use the
`AmericasM-Setup.exe` inside an unzipped kit with `diag install --kit <folder>`.

`%LOCALAPPDATA%\AmericasM\diag\kit-build.json` names the installed kit's commit and
`record_schema` (`americasm.diag.record/2`); am-diag reads every schema back to version 1.

## A test run

1. Pick a run id and set it for every process of the test:
   `$env:AMERICASM_DIAG_RUN = "run-$(Get-Date -Format yyyyMMdd-HHmmss)"`,
   optionally `$env:AMERICASM_DIAG = "full"`.
2. Server (optional): `$env:AMERICASM_DIAG_TAG="server"; & "<tools_dir>\americasm-server.exe"`.
3. Client: start the launcher's Play, or the game the way the launcher does. Tag defaults to
   `client`; use `client-A`, `client-B` for several clients.
4. After the test, the run is in `%LOCALAPPDATA%\AmericasM\diag\runs\<run id>\` with one folder
   per process (`manifest.json`, `summary.json`, `<stream>.jsonl`, `files\`).

Code changes that add records: DIAG_CODE_INTEGRATION.md. am-diag's own agent notes:
`tools/am-diag/AGENTS.md` (in the kit: `docs\AM_DIAG_AGENTS.md`).

## Reading a run

- Start with `summary.json` of each process: record counts per stream and event, errors and
  drops. It is rewritten every 10 s, so it is valid while the game runs.
- `am-diag.exe` in `<tools_dir>` (prefer it over reading raw jsonl):

  | Command | Output / exit code |
  |---|---|
  | `summary <run> [--json] [--entity player:2] [--write-incidents]` | schema `am-diag.summary/1`; exit 0 ok, 3 warn, 4 fail |
  | `report <run> [-o file]` | HTML, default `<run>\report.html` |
  | `diff <ref> <cand> [--entity ...] [--json] [--force]` | schema `am-diag.diff/1`; exit 4 on regression |
  | `replay <run> [--entity ...] [--out ...] [--compare] [--json]` | schema `am-diag.replay/1` |
  | `synth <out-dir> [--quality good\|bad] [--seconds 12] [--seed 1]` | a synthetic run, to test your tooling |
  | `detectors [--json]` | the problems `summary` looks for |

  Typical loop: run the test, `am-diag summary <run> --json`, act on exit 3/4, and
  `am-diag diff <last good run> <run> --json` after a change.
- `& $setup diag report --json` gives the newest run's report path.
- Raw records: one JSON object per line, envelope `event`, `mono_us`, `utc_us`, `rec`
  (gaps in `rec` = dropped records), see DIAG_SCHEMA.md.
- Attach the run folder (zipped) or `summary.json` + `report.html` when reporting a bug.

## Leave

`& $setup diag off --target "<game folder>" --json` installs the normal player build again.
