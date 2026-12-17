# AmericasM diagnostics build (developers only)

The diagnostics build ("diag build") is AmericasM with a deep recorder switched on: every game
start writes sync, script, network, performance and error records to a run folder, and the
`am-diag` tool turns a run into a summary and an HTML report. It is **private**: it is released
only in the private repository `Vonsek/AmericasM-Diag`, for developers Lucas invited. Players
never see it; the launcher shows its settings row only on a PC where it is installed.

Machine format of a run: [DIAG_SCHEMA.md](DIAG_SCHEMA.md). Guide for AI agents:
[DIAGNOSTICS_AGENTS.md](DIAGNOSTICS_AGENTS.md). Adding records to your own code (sync, actions,
interpolation): [DIAG_CODE_INTEGRATION.md](DIAG_CODE_INTEGRATION.md).

In game: `AMERICASM_DIAG_HUD=1` (or `all`) shows a diag strip, `AMERICASM_DIAG_TRACE=player:2,vehicle:*`
limits per-tick sync records to those entities, and the `diagmark` console command drops a marker
into the recording ("it broke here").

## Get it

1. Accept the GitHub invitation to `Vonsek/AmericasM-Diag`.
2. Install the GitHub CLI and sign in once: `winget install GitHub.cli`, then `gh auth login`.
3. Download and unzip the newest kit:

   ```powershell
   gh release download --repo Vonsek/AmericasM-Diag --pattern "americasm-diag-kit-*.zip" --dir $env:TEMP\amdiag
   Expand-Archive $env:TEMP\amdiag\americasm-diag-kit-*.zip $env:TEMP\amdiag\kit
   ```

4. Close the game and the launcher, then install it over your normal AmericasM install:

   ```powershell
   & $env:TEMP\amdiag\kit\AmericasM-Setup.exe diag install --target "D:\Games\LARP" --kit $env:TEMP\amdiag\kit
   ```

   `--target` is the game folder AmericasM is installed in (the one with `mods\`). Every file
   is verified against the AmericasM release signature before anything is written, exactly as
   for a normal install. It works the same with LARP and VODKA (and the other hosts the
   launcher supports): the diag build is the same `americasm.asi` in the same place.

## Use it

- Start AmericasM and press **Play** as usual. The launcher points the recorder at
  `%LOCALAPPDATA%\AmericasM\diag\runs\` and tags the game `client`.
- Recording level: basic by default. `AMERICASM_DIAG=full` records everything, `AMERICASM_DIAG=0`
  turns it off. `AMERICASM_DIAG_DIR`, `AMERICASM_DIAG_TAG`, `AMERICASM_DIAG_RUN` and
  `AMERICASM_DIAG_MAX_MB` work as described in DIAG_SCHEMA.md; values you set win.
- Settings > Install & updates > **Developer diagnostics build**: *Update* (newest kit from the
  private repo, through your `gh` login), *Last report* (opens the newest run's report), and the
  switch, which goes back to the player build.
- Diag server: `%LOCALAPPDATA%\AmericasM\diag\bin\americasm-server.exe` records the server side
  of a run. Give every process of one test the same `AMERICASM_DIAG_RUN` and its own
  `AMERICASM_DIAG_TAG` (`server`, `client-A`, `client-B`).

## Commands

All are `AmericasM-Setup.exe diag <command>`; add `--json` to get exactly one JSON object on
stdout (exit code 0 = ok).

| Command | What it does |
|---|---|
| `install --target <game> --kit <folder>` | verify and install an unzipped kit; tools go to `%LOCALAPPDATA%\AmericasM\diag\bin\` |
| `update --target <game> [--force]` | install the newest kit from the private repo when it is newer |
| `status --target <game>` | channel, installed version, whether it is a diag build, tools |
| `report [--open]` | path of the newest run's report (made with `am-diag report` if needed) |
| `off --target <game>` | back to the normal player build (stable channel); diag tools removed |

Analysis: `%LOCALAPPDATA%\AmericasM\diag\bin\am-diag.exe` (`summary`, `report`, `diff`,
`replay`, `synth`, `detectors`; run it with `--help`). Full manual:
[tools/am-diag/README.md](../tools/am-diag/README.md) (in the kit: `docs\AM_DIAG.md`).

## While it is installed

- The normal updater never replaces a diag build. New diag builds come only from `diag update`.
- Joining public servers works as with the player build. Version strings read `X.Y.Z-diag.N`.
- Runs can grow large at `full`; delete old folders in `diag\runs\` when you need the space.
- Do not share the kit or its download outside the invited developers.

## Building a kit (Lucas's PC only)

The release key lives only on the release PC and there is no CI for the diag build:

```powershell
powershell -ExecutionPolicy Bypass -File tools\diag-dist\build-diag-kit.ps1 -Publish
```

It builds `--profile diag` (release + full debug info) with the `diag` feature on the client and
server, signs and verifies every file, zips `dist\diag-kit\americasm-diag-kit-<version>.zip`, and
with `-Publish` releases it in `Vonsek/AmericasM-Diag`.
