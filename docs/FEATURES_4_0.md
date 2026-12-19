# AmericasM 4.0 migration work

This is a review record for the Windows dev-based topic `team/codex-fivem` starting at `0364174c`. The game checks below cover selected resources on isolated local servers. No complete framework, production database or public release is qualified.

## 1. Import a FiveM server

In the Windows archive, extract the package and open `Import FiveM Server.cmd`. Both release and experimental package definitions include the entry point and picker. A packaging test failed against the old workflow and passed under Windows PowerShell and PowerShell 7 with a substitute picker in a directory containing spaces. No release workflow was executed.

For a source installation place the Windows CLI and dedicated server together with the trusted AmericasM `resources` and `tools` folders. Run `tools\import-fivem.ps1` to pick a FiveM directory with `server.cfg` and `resources\`. The picker proposes a new sibling directory and asks before running imported scripts. Only run code you trust. The picker asks for a dump when the root config or an included file declares a MySQL connection. Use `-Sql K:\exports\server.sql` for an explicit offline data export. Run `americasm-cli.exe inspect-fivem-config K:\FiveM\server-data` to check the same include tree without writing files. Its output is `mysql` or `none`. A quoted include with a connection string failed to prompt before `3dbec629`. The Rust regression and the Windows PowerShell and PowerShell 7 picker tests passed afterward. This later picker change still needs an interactive game check. The source server can stay offline.

For an unattended conversion without starting a game server, use the following command from the installation directory.

```powershell
.\americasm-cli.exe import-server K:\FiveM\server-data --output K:\servers\imported --adapters .\resources --sql K:\exports\server.sql
```

Add `--start K:\AmericasM\americasm-server.exe` to start the installed server in the imported directory. The CLI waits for that process to exit. For a framework with its own character selection, pass `--script-characters` or select Yes at the character prompt (`-ScriptCharacters` for scripted PowerShell). Otherwise the built-in creator stays on. This choice alone cannot implement an imported framework's character logic.

Open the local web panel on port 40120 and sign in. The embedded panel automatically reads the authenticated report from the imported server. It validates the fields at startup, with a 5 MiB limit. Both panels also let you select `compat-report.json` manually. Local file selections stay in the browser. The static check classifies mapped Lua calls, partial coverage and missing names. A mapped name cannot establish that the call has the correct in-game behavior.

- The new directory is staged beside its destination. Existing destinations, links, recursive config includes and traversal outside the source are refused. Keep the parent directory private and writable. The source is unchanged.
- Config import flattens relative `exec` directives, preserves resource commands and quoted `set`, `setr`, `sets`, hostname and player cap, and translates known dependency names. Inspect the skipped-line count. Reconfigure privileges, endpoints and secrets locally. The filter recognizes common secret names only. Review all copied files and custom convars before sharing the directory.
- First launch uses private visibility and loopback addresses. The world, original host settings, ACE rules, FiveM license and authentication data are not migrated automatically.
- The converter uses installed adapters for known dependency aliases. Group directives such as `ensure [standalone]` also include replacements that moved outside the group. The adapter starts at that directive, before the remaining group members. Original replaced packages are retained under `replaced`. Review the report before treating a framework as compatible.
- SQL import handles a single UTF-8 database export with supported CREATE TABLE and literal INSERT VALUES statements. For large exports put INSERT batches and schema commands on separate lines, ending each batch with a semicolon. Keep the combined schema and each individual batch within 2 MiB and 4,000 converted statements. Use smaller INSERT batches if necessary. The importer reads the schema first so later keys apply to early rows, checks that both passes read identical bytes, and rolls back on a conflict. The resource SQL runtime limits are unchanged. It publishes a new SQLite database with `res_mysql__` tables for the MySQL bridge. The filesystem must support hard links. Unsupported statements, conflicts, existing destinations and stale SQLite sidecars fail the import. The source MySQL connection is never opened. This does not port arbitrary MySQL schema behavior, stored procedures, or core character records. A detected connection string without an export prevents automatic startup.

### Windows game evidence

Local Windows test on 2026-12-18, import implementation `c485889d`, server built from the same implementation before later panel changes, signed client kit `3.5.1-diag.1` (`17f88be0`), 1280×720, hidden desktop and verified per-process mute. One local fixture used a category folder, oxmysql alias, server and client Lua, a replicated convar and one SQL row. The importer started a private loopback server and the built-in panel returned HTTP 200.

The cold first run was still building the graphics cache 144 seconds after connection. With a private copy of the QA cache, the second run connected at 22:17:21 UTC. The client reported world ready at 22:18:18, loaded all three resources, printed `AM40_IMPORT_CLIENT_READY` from the imported Lua and opened character creation. All three running resources reported zero warnings in the sampled admin response. An independent read of the running server's SQLite file returned ID 7. The SQL callback from the live server script was not captured. No full post-creation play session or user database was tested.

The second run was invalid in am-diag because it stayed in Creator. In the next test a new server on the same endpoint was correctly rejected by the first QA profile's pinned identity. We kept that profile and used a separate empty test profile for the new server.

On the fourth run (`efae6d3e`, same diagnostics client) we started from a new copy of the input with `--script-characters`. At 22:36:13 UTC the server confirmed script ownership. At 22:36:30 the client loaded all three resources and entered the world. The screenshot shows the character, street and HUD without Creator. The imported server Lua read ID 7 through MySQL.scalar and wrote that value to an empty receipt table through MySQL.insert. Read-only SQLite queries confirmed both rows. One startup coroutine took 0.78 ms against a 0.5 ms warning threshold. The test fixture inserts a fixed primary key and is intended for a single cold start. This is a local MySQL dialect bridge test, with no external MySQL connection.

The unmodified connected diagnostic snapshot (`import4-connected.json`, 156.715 s, 26,447 records) returns `INVALID_SESSION` for one sample still marked loading at 40.5 s. Preserve this failure alongside the later in-world evidence. No game check covered a production framework or a complete migration.

Local evidence is under `Z:\Americas\Codex\AmericasM-build\c40-live\proof\`. Compare `import-06.png` and `warm-03.png` with `game-events.log`, `resources-sample.json` and `compat-report.json`. The diagnostics bundles remain under the adjacent `diag` directory. See also `world4-2.png`, `admin-warning.png`, `import4-events.log`, `embedded-report.png`, `positions4.png`, `resources4.json` and `reload4-errors.log`. No raw gameplay files are committed.

### Packaged import on Z

Windows PowerShell launched the picker from a package path containing spaces after the installation root fix in `357443f7`. The local server processed an included database setting, restored user 7 from SQL and recorded the same value through the MySQL bridge. A later resource read the replicated locale `sv` on the server and saw the earlier one in state `started`. The authenticated embedded panel in Edge showed all three expected rows. See `import-check-07\proof\report.png` and `db-result.txt` under the same build root. Three cold client jobs stopped at the audio guard with no verified session. These attempts did not demonstrate gameplay.

The group-order test failed before `e3420c25`, then included the MySQL and spawn adapters at their group commands. The four concurrent report probes reproduced Windows sharing errors before `90579a9f`, then passed with separate directories. Windows PowerShell and PowerShell 7 both passed the picker tests. The larger SQL fixture restored all 4,500 UTF-8 rows, rejected a duplicate final key, and a separate test confirmed rollback after an input change between passes.

### Live check with grouped MySQL and a larger export

On 2026-12-19 UTC a locally assembled Windows package used CLI `01a49420` with the packaged development server and signed `3.5.1-diag.1` client (`17f88be0`). The Windows PowerShell picker ran unattended with the test input, consent and script character management specified. The Lua fixture used `exec "db settings.cfg"` and `ensure [database]`, then an explicit resource and another category. This run did not exercise the native folder selection dialog.

- The 2,438,194-byte UTF-8 dump restored 4,500 of 4,500 exact history values, with IDs 1–4,500. Server Lua counted all 4,500 through MySQL, read user 7 and inserted receipt 7. The first resource saw the MySQL adapter running. The next one saw the first running and read locale `sv`. Four of four panel rows matched the expected static classification in authenticated Edge.
- One 1280×720 client ran on the hidden QA desktop with one of one audio sessions muted. Four resources downloaded. The imported client script ran, the character and HUD appeared in the world and diagnostics showed 41 of 42 samples connected and in the world after loading. The unedited summary returned `INVALID_SESSION` for one sample at 52.3 seconds still loading. The observed post-load interval was 40.776 seconds.
- The client's startup read of `GetConvar("import_locale", "unset")` returned `unset`. This is a failed replicated config check. It cannot be inferred from the server receipt or the static compatibility report.

Local files under `Z:\Americas\Codex\AmericasM-build\import-check-11\proof\` include `report.png`, `db-result.txt`, `server-receipts.log`, `client-events.txt`, `diag.json`, `world.png` and `import-game.mp4`. The clip presents 80 gameplay captures with their recorded spacing. The unmodified diagnostic data remains in the adjacent `diag\package11` directory.

### Startup configuration retest

The previous test exposed a startup ordering defect. A verified bundle could execute Lua before the host received replicated configuration. The new Windows regression on the dev-based checkout reproduced `locale=unset`, then read `locale=sv` with `c1c0fe77`. The client now seeds the host from the available replicated values before loading the batch and keeps the normal tick updates.

The follow-up reused the same CLI, packaged server, export, resources, hidden desktop and 1280×720 settings with a fresh private profile. The client was an unsigned local diagnostic rebuild of the `17f88be0` source archive with the startup change, built with the diag feature. The archive reports version 3.5.0 and Git SHA unknown. The ASI SHA-256 is `379a8bdfcd5de10cf1b81adaa9263349dce59e620971fda0430ef3555a7ab432`. This was a targeted check, not a signed build of the full 3.7.0 topic.

- The client logged `AM40_REPLICATED_sv` on first script execution at 00:08:13.725 UTC before the Enter event. The server and database results matched the previous run. Edge displayed the four expected classifications again. The character and HUD were visible in the world. The job logged one of one audio sessions muted and zero processes remaining at shutdown.
- The unedited summary still returns `INVALID_SESSION` for one loading sample at 45.3 seconds. The following 22 samples were connected, in the world and out of Creator over 21.465 seconds. The 13.84-second MP4 cuts from the end of the loading capture to a separate in-world capture. Evidence is under `Z:\Americas\Codex\AmericasM-build\import-check-12\proof\`. See `client-events.txt`, `server-receipts.log`, `db-result.txt`, `report.png`, `import-game.mp4`, `world.png` and `diag.json`.
- Targeted Windows Rust tests passed for 42 CLI library tests, 2 importer integration tests, 20 MySQL compatibility tests and 44 client resource tests. One pre-existing CLI test was ignored. The three packages passed Clippy with all targets and warnings denied. A separate Windows workspace run on `81728a69` passed `cargo clippy --locked --workspace --all-targets -- -D warnings` and `cargo test --locked --workspace --no-fail-fast`. With C# fixtures required, the latter reported 4,249 passed, 0 failed and 28 ignored across 237 test summaries including 26 documentation targets. These totals include the focused tests. See `workspace-clippy.log` and `workspace-tests.log` in the same proof directory.

### Original SQL exports and upstream scripts, 2026-12-19 UTC

The two Windows runs used a local diagnostic rebuild of `17f88be0` with the replicated-setting fix and an operator marker for the start of the in-world scenario. The marker was requested after checking the rendered character and connected state. Startup records remain in each capture. Each run used one hidden, muted 1280×720 client. The package used the PowerShell picker with explicit paths, consent and script character management.

- Run 13 (`87260b4c`) imported the combined test data including 11 upstream door records and 4,500 history values. ESX's unmodified cron script invoked the registered callback. The client called upstream PolyZone under a distinct resource name to avoid adapter substitution. The inside point returned true and the outside point false. This exercises the geometry path only. The panel identified seven missing functions and three unverified raw bindings for that resource.
- Run 14 (`745ce680`) used the original ESX Legacy SQL from `esx_core` at `03c3fc7c`. Before the changes ESX failed at converted statement 27 and Qbox at statement 1. Three new importer tests failed before the column-order change and passed afterwards. The SQL validator now recognizes foreign key update actions after validating the parent table. The original Qbox schema imported offline with 3 empty tables and both cascade rules. It provides no player rows. Both databases passed SQLite integrity and foreign-key checks.
- ESX restored 24 tables and 417 rows. Server Lua counted 240 vehicles, 31 job grades, 13 jobs, 33 items and 52 fines, and queried the newly added pincode column. It read locale `sv` and saw the earlier resource started. The cron callback ran once. Six resources loaded on the client. At 00:43:19.516 UTC it reported `sv` and both expected geometry results before entering the world. The authenticated panel displayed all six classifications.
- The 66.976-second run 14 summary has 5,096 records, zero script errors and passing session and schema checks. The overall result is **MISSING_DATA** for foot positions, backstep inputs and entity lifecycle. Observer coverage is inconclusive with one participant. This is scoped import evidence only.
- On Windows, 45 CLI and 89 scripting library tests passed, with one existing CLI test ignored. Workspace Clippy passed with warnings denied. Both Windows PowerShell and PowerShell 7 passed packaging tests, plus separate simulated folder selection and cancellation checks. No physical interaction with the native dialogs was tested.

Find the unedited diagnostics under `Z:\Americas\Codex\AmericasM-build\import-check-14\diag\package14`. The adjacent `proof` directory contains `diag.json`, `sql-validation.txt`, `server-receipts.log`, `client-receipts.log`, `report.png`, `world.png` and a 33.12-second `import-game.mp4` from 165 frames. The previous run is in `import-check-13`. Both used test server folders with selected upstream components. Neither tested full ESX or Qbox gameplay, a production database, or a signed integrated release.

### Export dependencies and unpacked Windows preview

The local Windows preview is `Z:\Americas\Codex\AmericasM-build\import-check-15\AmericasM-Import-1a981cf8-win64-preview.zip`. All 497 packaged files matched after extraction. The extra README is specific to this preview. It contains the debug CLI and server, the picker, adapters and .NET runtime components. The diagnostic client remains separate. No release or installer workflow ran.

I tried the same 23 upstream SQL files individually before and after the changes. The original CLI accepted 11. The intermediate version accepted 16, but a separate table-dependency check found two empty schemas with absent parent tables. SQLite's foreign key check returned no row violations on either. The regression test reproduced the false acceptance. At `1a981cf8` both imports stop before publishing the database. Including the correct parent schema lets the same files import.

- **14 standalone** files converted with valid SQLite integrity checks, no missing parents and no foreign key violations. These include the ESX core schema, ESX Legacy and Qbox core.
- **7 dependent** files converted with prerequisites. ESX identity, skin and multicharacter together with the ESX core created 5 tables and 2 seed records. Two separate door data sets restored 31 and 11 rows with their base schema. QB vehicle shop and Qbox vehicle financing loaded with the corresponding players and vehicles schemas.
- **2 migrations** use queries against an existing installation. QB inventory and Qbox vehicle shop `migrate.sql` are outside the literal SQL export format. Export the resulting data with its schema from the source system. The importer will not execute arbitrary migration queries or destructive schema updates.

The unpacked CLI imported a 4,665,989-byte synthetic dump in 2.547 seconds on this PC. All 100,000 ordered rows matched the expected ID, Unicode text and amount. SQLite integrity was OK. See `proof/bulk.json`.

The CLI library ran 48 passing tests with one existing ignore. Scripting ran 89 passing library tests. Workspace all-target Clippy passed with warnings denied. The local `proof` folder contains `final-originals.json`, `final-audit.json`, `sql-final.txt`, `archive-check.txt` and the paired failure and success logs for the missing-parent test.

### Game check of the unpacked preview

Both runs started the imported server through the extracted picker with explicit paths, consent and script character management. The same unsigned diagnostic client build was used as in run 14. The source fixture combined the ESX core, three ESX add-ons, vehicle and financing schemas with synthetic player and balance records. A test resource requested two server-side MySQL reads, then displayed the returned values through a client notification. The notification is part of the test fixture.

| Test | Server and client receipts | In-game observation | Diagnostic session |
| --- | --- | --- | --- |
| 15 | Ada, 24680 | The notification clipped the amount. | PASS, 8,637 records, 0 script errors |
| 16 | Mira, 73519 | Both values were visible in the HUD. | PASS, 8,619 records, 0 script errors |

Run 16 used a new server and profile, different SQL fixture values and shorter notification text. The executable, picker and client hashes matched. The authenticated report had six resources. Overall am-diag still returns **MISSING_DATA** for movement and lifecycle checks with a single participant. The client, server and import processes exited and the game lease was released.

Local evidence is in `Z:\Americas\Codex\AmericasM-build\import-check-16\proof`. See `import-hud.mp4` (17.16 s), `world.png`, `report.png`, both receipt logs, hashes and `diag.json`. The untrimmed clip is `import-game.mp4`. Compare the first attempt under `import-check-15`.

The Windows workspace run launched at `745ce680` had 4,255 passed, zero failed and 28 ignored in 237 summaries. The later schema and missing-parent changes were checked with the targeted tests and Clippy described above. No claim is made that every framework resource works unchanged.

## 2. Admin

The standalone webpanel already exposes moderation, history, console, resource controls and scheduled restarts. Added live XY plotting, tick history and local message search. The server's separate embedded panel now also has a player plot, history lookup, tick trend and log filtering. Both panels use the same local compatibility report reader. The plot is a coordinate view without map tiles or per-instance filtering. Log filtering covers retained messages. The embedded panel now provides a moderation form that confirms the target identity against the current roster, a Start action for stopped resources and a schedule editor for supervised servers. The initial controls submitted only the player number. The guard added later is described below.

All 21 standalone Edge tests passed with simulated responses, including navigation across 19 views at five widths. In the fourth game run, Edge loaded the compatibility result automatically, displayed three running resources and one connected player, and plotted the player. A warning sent from the panel appeared in the game. Stop, Start and Restart returned 200. The script reloaded twice on the client. A kick at 22:38:36 disconnected the test client with the specified reason. No real user account was moderated.

On Start, one 1,158-byte JSON notification exceeded the 900-byte event limit despite the observed reload. A 12-file regression failed before the change. The server now keeps small diffs and uses one compact refresh event for large diffs after the manifest transfer. Three Rust unit tests and three integration tests passed, including 900/901-byte coverage. The fifth game run repeated the same resource actions with server `05f4c810` and the same signed diagnostic client. The oversized event count fell from 1 to 0. Stop, Start and Restart each returned HTTP 200. The imported client script emitted its initial marker and two additional markers at 22:50:19.038 and 22:50:20.164 UTC. The monitor displayed the resource version and both dependency names. The in-world warning is visible around 5 seconds in `qa-admin.mp4`, a 12-second silent H.264 sequence made from 73 capture frames. The proof folder also contains `monitor5.png`, `ticks5.png`, `resources5.json`, `admin-actions5.txt`, `import5-events.log` and `reload5-compare.txt`.

The complete fifth run was **INVALID_SESSION** in `import5-summary.json` (68.885 s, 14,911 records, one loading sample at 29.2 s). The server also logged startup coroutine warnings up to 1.15 ms against the 0.5 ms threshold. These runs demonstrate specific interactions with one local game client. Those first runs did not cover bans or supervised restarts. Multi-user behavior and the later fanout merge remain unqualified.

### Moderation, restart and reconnect on Windows

On `team/codex-webadmin` the local panel and server use `edcf7c5c`, followed by the standalone panel changes in `a0e945dd` and the embedded player map in `35cc1240`. The branch continues the tested `team/codex-fivem` tree at `6ffa7fc1` from dev `0364174c`.

A numeric slot can be reused after a restart or ID counter wrap. In the initial regression a request naming a different account queued a warning with status 200. Embedded moderation now carries the selected identity to the server. The server checks it against the current occupant before applying a warning, kick or ban. All three stale requests returned 409 in the integration test. The expected account survives the approval path. A null identity in a proposal previously returned 202 and now returns 400. An absent field retains the earlier API for other callers. This identifies the account, so the same account reconnecting with the same slot is not distinguished by a session generation.

The embedded panel submitted a one-time 25-second restart on an isolated local server. During run 17 the client displayed the countdown and restart screen. The supervisor stayed alive, the original worker exited with scheduled code 75, the worker PID changed from 15700 to 30188 and the crash count stayed zero. The one-time schedule cleared. The client automatically re-entered the world at 01:11:26.622 UTC on 2026-12-19, 16.57 seconds after the supervisor logged the restart. The test script read Mira and 73519 again. A new warning and a one-minute ban each returned 200 and carried the matching identity. The HUD displayed the warning, the test client disconnected with the ban reason and the isolated server showed one matching ban and zero online players. The parent then exited normally. No public server or player was involved.

This run intentionally included disconnections. Its unmodified diagnostic summary is **INVALID_SESSION** for the loading periods, with 23,592 records and no script errors. Local captures and receipts are in `Z:\Americas\Codex\AmericasM-build\import-check-17\proof`. See `scheduled-restart.mp4`, `warn-ban.mp4`, `before-restart.json`, `after-restart.json`, `restarted.log`, `admin-action.json` and `diag.json`. These observations apply to the embedded panel. The separate webpanel also passed 25 mocked Edge tests and two Rust guard tests. Run 18 below covers its live warning path.

The targeted server checks passed for 30 admin authorization tests, six end-to-end webpanel tests, the supervised restart test and one warning route test. The two additional map tests first failed when the plot centered a lone moving player on every refresh. The updated view projects recent positions in the same frame and drops old samples on absence, account change or polling gaps. All 22 local panel JS tests passed. Windows workspace Clippy passed with warnings denied.

### Live map, console and separate webpanel

Run 18 used the Windows server at `35cc1240`, a private server root, a hidden muted 720p diagnostic client and headless Edge. A local QA script moved the only player 1.5 m, then 3 m, then back. The embedded panel reported a maximum XY displacement of 3.008 m across 15 player samples. The screenshots show the marker leaving a trail and returning. This is a relative XY map without streets or terrain. Player history found the active account, the `players` command returned 200, and filtering for the test nickname matched 2 of 24 displayed entries. The tick graph drew 15 samples. A warning from the separately built loopback webpanel included the selected account, returned 200 and appeared on the game HUD.

Evidence is under `Z:\Americas\Codex\AmericasM-build\import-check-18\proof`. See `admin-hud.mp4`, `map-before.png`, `map-9.png`, `map.png`, `history.png`, `logs.png`, `ticks.png`, `live-ui.json`, `proxy-warn.json` and `diag.json`. The unmodified diagnostic summary counted 13,819 records and zero script errors. Session and schema passed. Overall **MISSING_DATA** covers foot sliding, backstep and lifecycle, with observer checks inconclusive in a single-player run. These checks do not qualify multiplayer behavior or load.

## 3. Resource store

The launcher Resources page and the embedded panel browse the community catalog by category and page. Existing versions, repository stars and comments stay separate from the new user rating. The local monitor now reads installed versions and declared dependency constraints from the server manifest catalog. Five launcher parser tests passed. Page navigation ignores stale search responses.

The Ops topic `team/codex-sitebench4` at `c2292fb` adds authenticated 1–5 voting and both Scripts site views. `POST /scripts-api/scripts/<id>/rating` accepts a JSON integer field named `rating`. Each eligible account has one editable vote per resource. An absent rating and a zero vote count are distinct from an old server without rating fields. Five offline SQLite service tests and six UI tests passed. The endpoint and client changes have not been deployed. The embedded panel already has a GitHub resource install flow. The Host page links to the catalog and to Scripts on eligible local servers listed in the launcher registry. Ops `team/40p-platform` exposes the protected resource key service at `POST /v1/protect/key`. This is a licensing interface. The platform and catalog services are separate. A public catalog listing does not grant a server license.

### Managed community packages on Windows

The resource store topic `team/codex-resource-store` continues the admin checks at `4cd86c2f`. The two entry points are **Host → Manage → Sign in → Resources** in the launcher and **Install from the Scripts page** in the local panel. For a registered local Host the launcher uses the operator-supplied token for the selected loopback port. The panel still supports manual review and folder upload. Single-root community resources can be installed from the catalog. Use the panel to choose a folder in a repository with more than one resource.

The installer resolves one Git commit for the download. The catalog version is a display label. The installed version and dependency constraints come from the manifest. The server binds update and removal to the recorded catalog ID, repository and previous commit. It checks dependency graphs against discovered and running resources before replacing the folder. Missing packages need to be installed first. A failed replacement attempts to restore the previous version. Store updates retain the old folder under a sibling `.resources.upload-<timestamp>/old` for the default resource root. Removal moves a matching folder outside discovery into `.store-<name>-<timestamp>`. Recovery is manual. Operators must remove explicit startup references before archiving. Neither flow rewrites server.cfg. The source receipt identifies a local installation. It is not a publisher signature.

On Windows, run 19 at `11c82d06` reproduced a failure despite six HTTP 200 responses. The server started v1 and v2 of both fixtures. Only the standalone Tuner v1 reached its client callback. The first Radio fixture omitted two shared imports. The update also sent a stop in the same receive batch as the replacement manifest. In the regression test a connected client saw the v2 reload with no authenticated client script. At `a9303123` the server retires the old runtime locally and announces a single reload. The same test then matched the v2 script hash. All seven focused server checks passed. Run 20 was stopped before gameplay when the per-process mute check failed during legacy audio migration.

Run 21 used `feb19a5d` with the same server binary as the interrupted attempt and a previously migrated QA profile. One real muted game client stayed connected and in the world. The embedded panel in Edge installed and updated the corrected Radio fixture with its shared imports. The native Host inventory, package builder and action code installed and updated Tuner. The two v2 notifications appeared without reconnecting. Both removals emitted `resource_stopped_live` and left recovery archives. The prior run showed one of four expected client callbacks. Run 21 showed four of four. The updated Radio fixture and the server fix both contributed. The Tuner comparison used the same Lua behavior without dependencies.

The browser and native tests supplied synthetic catalog, rating and GitHub responses. The Host exercise invoked the selected server, download and mutation modules from a separate local test executable, without operating the launcher window. The actual HTTP admin endpoints, game, client asset downloads, server and Lua runtimes were live. No external servers were modified. The single-client diagnostic session passed with 27,952 records and no script errors. Overall **MISSING_DATA** covers unrelated movement and lifecycle checks. Evidence is under `Z:\Americas\Codex\AmericasM-build\import-check-21\proof` including `store-live.mp4`, `store-Update.png`, `store-Remove.png`, `store.json`, `native-actions.log`, `client-events.log`, `server-receipts.log` and `diag.json`.

Follow-up changes after the recording preserve renamed FXManifest packages and reject three previously accepted changes. Those are a manual upload over a store receipt, an update dropping an alias named in the startup configuration and removal of that alias's provider. Each unsafe request previously returned 200 and lost the local test file from the active directory. Each now returns 409 and preserves it. Eight targeted server tests passed. These checks were local and separate from the recorded game session.

## 4. Framework compatibility

The pinned corpus under [tools/framework-parity](../tools/framework-parity/README.md) contains 50 selected resources. No usage ranking was established. On the Windows baseline 48 converted and 9 passed headless startup. The other 41 remain visible in the baseline. Two ESX menus need the NUI wrapper and actual cross-resource menu behavior. A filename alias alone cannot provide that. ESX, QBCore, Qbox and the ox suite need full server and gameplay runs. The scheduled job still needs a first Linux CI execution.

## 5. Custom assets

An explicit `files` entry used to classify a streamed vehicle model as a NUI file. The regression reproduced this on the old converter. All 18 manifest tests passed after changing classification for recognized game assets under `stream/`. This proves delivery classification only. The local loading screen can be re-enabled by configuration until an explicit shutdown. The Edge test serves the actual bundled theme at its expected NUI origin, with other network traffic blocked. It now covers temporary disable, re-enable, permanent shutdown and theme application. Native map registration, MLO interiors, vehicle metadata, clothing and GTA V format conversion remain unqualified.

## 6. Measurements

Run `python tools/americasm-bench/qualification.py RUN_DIRECTORY --output report.json` against existing load-test evidence. It reports observed crash-free intervals, sampled rolling tick p99, configured cap, qualified simulated population and p95 RTT. Missing measurements remain unknown. Eight offline fixtures passed. The local panel opens a reviewed JSON report. In AmericasM-Ops the local `team/codex-sitebench4` branch with measurement commit `da9d79e` and tip `c2292fb`, based on `origin/dev/3.0` as no `dev` existed, adds the site reader and export tool. Five JavaScript tests and one Python test passed. No site deployment or public capacity or latency claim is supported yet.

## 7. Crash investigation

The report collector now keeps the current log tail when a previous boot notice would have selected only startup lines. Three new regressions failed before the change. The isolated suite passed 32 tests afterward. This improves reporting. All five underlying failures still need reproduction.

| Issue | Evidence | Remaining work |
|---|---|---|
| #295 | Nine previous-session notices include duplicated excerpts from #299 and #311. | Recover the actual terminating sessions. |
| #297 | Key rejection and a skipped first-load fade. A fade fix already exists on dev. | Reproduce on the same host and collect the exit reason. |
| #299 | A retry reached world loading after a key rejection. | Capture the final failure beyond the connection milestone. |
| #302 | A matching private IDA copy confirmed VM case 62, read at RVA 0x03DE5770, and the reported return sites. | Redacted register values prevent attribution of the bad operand. Collect VM context for the failing script. |
| #311 | The session reached the world, but its excerpt covered 9.781 seconds of startup. | Re-test with the corrected log selection. |

## 8. Graphics

The launcher settings prerequisite and new controls expose host default, windowed, borderless fullscreen and an HDR10 request. The game test used windowed mode via the harness. It did not exercise the launcher settings. The matched Windows host parser accepts decimal caps from 1 through 1000, and recognizes explicit HDR off. The launcher now offers 120 and 144 alongside the existing caps, and separates HDR on, off and inherited settings. Twelve settings tests passed. Host aliases for fullscreen and exclusive resolve to borderless. The host rejected both 0 and unlimited. No true exclusive or uncapped option is exposed. Verify HDR output and actual pacing in a suitable live session.

## 9. Handling

The separate `team/codex-handling4` topic at `d79ca20b` adds 13 gated fields. Six extracted resolver tests passed. The existing handling topic guards engine writes behind live validation. Static analysis of the matching image found an indexed suspension array with 0xF0-byte entries and a separate tyre array with 0x34-byte entries. Selection masks matter. The local engine atlas contains build-specific evidence. No write permission or physical equivalence follows from these offsets. Test shared models, axle selection, restoration, and actual suspension and traction response before enabling writes.

## 10. Fanout

Reviewed `d1d8d4d5` from `origin/team/gemini-sweep` and applied its matching patch as `92651f66` on `team/codex-fanout4`. Encrypted loopback UDP exposed a regression when the sorted scope differed from buffer order. The uncapped Scoped path returned actors 501/502/503 and vehicles 20501/20502/20503 instead of 503/501/502 and 20503/20501/20502. Commit `63b2dd55` restores metadata order among indexed candidates for uncapped Scoped and Off modes. The Global path still scans the full list and the budgeted path retains priority ordering.

Five focused tests passed, including decoded IDs in all three modes, cursor rotation, saturation, index reuse and chunk ordering. Merged locally into `team/codex-fivem` at `ee67a7b5`. Antigravity was notified in the local mailbox. The reported roughly 70× result was an upstream synthetic gather comparison. The additional ordering cost, end-to-end tick time, loss behavior, and multiplayer gameplay need fresh measurements. No dev integration or deployment occurred.
