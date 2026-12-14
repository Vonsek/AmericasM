# AmericasM 1024-player load test: instructions for the agent running it

Paste this whole file to your coding agent (or point it at this path in the repo). It is written for
an agent with shell access to a Linux VPS and, optionally, a Windows PC with the game.

## Goal

Find out what happens when 1024 real people play on one AmericasM server, where the limit is and
why, and what in the server or client code must change to get there. You run the test and log
everything; you do not need to fix bugs. Every result goes back to the AmericasM repo as a pull
request.

The answers the owner (Lucas, GitHub `Vonsek`) wants, in `ANALYSIS.md` (section 6):

1. What happens at 1024 players: does the server crash, slow down, lag, rubber-band, drop players?
2. Where is the real limit (player count) and why: which number breaks first (tick time over the
   40 ms budget, one CPU thread at 100 %, bandwidth, packet drops, a Lua resource, memory)?
3. How big can a roleplay server realistically be today with good play (no visible lag or stutter)?
4. What must be scaled or fixed in the server code, client code or scripts to reach 1024, with file
   and function names (the CPU profile and the per-resource Lua numbers point at them).
5. What the real player in the game felt: FPS and frame-time drops, stutter, crashes, against the
   player count at that moment.
6. Can a server grow past 1024 (steps `beyond`, `overcap`): at which count does it break and what
   breaks first?
7. Limits for smaller servers: a sizing table from the `tier*` and `bw*` steps, one row per VPS
   size (2, 4, 8, 16, 32 cores with 4, 8, 16, 32, 64 GB RAM and a 1 Gbit/s link; and 16 cores on
   100 Mbit/s vs 1 Gbit/s). For each row: the largest stage that still played well, the stage where
   it broke, and what broke (CPU, tick time, RAM, bandwidth, drops). Server owners will use this
   table to pick a VPS, so give the numbers, not adjectives.

"Played well" means, at that stage: server tick p99 under 40 ms, server-added RTT p95 under 50 ms,
under 1 hitch per minute per peer, near visible above 98 %, no crash, no UDP buffer drops growing,
and the load generator not overloaded (if `swarm.txt` says the generator was overloaded, that stage
measures the bots, not the server: say so and do not count it).

## What you get

All in `tools/loadtest/` on the branch `claude/project-thread-sxuym3` of
`https://github.com/Vonsek/AmericasM` (public, MIT). Plain source and scripts, nothing prebuilt.
Read the scripts before running them; they only touch the paths described here.

| File | What it does |
|---|---|
| `vps/setup.sh` | Installs build tools, Rust, perf, tc; UDP buffer and file-limit tuning (`/etc/sysctl.d/90-americasm-loadtest.conf`, `/etc/security/limits.d/90-americasm-loadtest.conf`); builds server, load generator and benchmark from source; 30 s smoke test. Prints `SETUP OK`. |
| `vps/suite.sh` | The whole test suite in one command (steps below). A failing step is recorded and the suite carries on. |
| `vps/run.sh` | One test run: starts the server, raises simulated players in stages, ends with a chaos stage. Used by `suite.sh`. |
| `vps/monitor.py` | Samples the server every second: CPU, per-thread CPU, per-core CPU, memory, threads, files, UDP drops, network, Admin API (`/v1/status`, `/v1/resmon` with per-Lua-resource cost, `/v1/onesync`, `/v1/anticheat`) and Prometheus `/metrics`. |
| `vps/report.py` | Builds `report.md`, `report.html` (charts) and `stages.csv` from a run folder. |
| `vps/collect.sh` | Packs results into `.tar.gz` without secrets (admin token, server key, databases) and with public IP addresses replaced by `ip-redacted`. |
| `client/play-hidden.ps1` | Windows: starts the installed game hidden and muted, joins the server, records frame times, stutter, game CPU/RAM/GPU, crashes and a screenshot every minute; zips it all. |
| `americasm-cli swarm` | The simulated players (source: `tools/americasm-cli/src/swarm.rs`). |

### The simulated players

Each is a full network client (encrypted handshake, own identity, own source IP `127.x.y.z`) that
plays like a person: believable names, walkers, runners, drivers in real server-assigned cars,
AFK players, fighters who shoot at people nearby, proximity voice in bursts, chat, state bags,
emotes, and players who quit or lose connection and come back. About half gather at real places of
the harbor town (shops, bank, hospital, garages, spawn); the rest are spread over the map. Every
player has its own home connection: fibre, cable, Wi-Fi or mobile, with its own ping, jitter and
packet loss in both directions.

Each bot also renders the others on the game client's own render clock and compares that with where
they really are, so the results say what a player would see: how far in the past others are shown,
position error, hitches (stutter), rubber-band snaps, and whether nearby players are visible at all.
`Load generator ... OVERLOADED` in a result means the bots themselves fell behind: give them more
cores before trusting that run.

## Decisions already made (do not ask, just follow these)

Work through the steps without stopping to ask anyone. Every choice below is decided:

- **Branch:** `claude/project-thread-sxuym3`. If it has been merged by the time you read this, use
  `dev/3.0`; the files are at the same paths.
- **VPS operating system:** Linux (Ubuntu 22.04 or 24.04). On another Debian-based distro, the same
  commands work. On a Windows VPS, install WSL2 Ubuntu 24.04, set `networkingMode=mirrored` in
  `%USERPROFILE%\.wslconfig`, restart WSL, and run everything inside it. On a Red Hat family distro,
  install the same packages with `dnf` by hand (build tools, git, curl, python3, iproute-tc,
  perf, gdb) and run `setup.sh` from the line `== rust` on, or just run it: the apt part fails
  softly and the rest continues only if Rust is there.
- **Root:** run `setup.sh` with sudo. Run `suite.sh` as root too (needed for `tc netem` network
  chaos and core dumps). Without root everything still runs; the network chaos is skipped and logged.
- **Durations:** use the defaults (3 min per stage, 2 min per scenario, 90 s per tier stage, 2 h
  soak). Do not shorten them for the real run. `--quick` is only for a first dry run if you want
  one. If you have time left at the end, run `./suite.sh --only soak --soak-hours 4` as a bonus.
- **Server settings:** the test server config is `tools/loadtest/vps/server.loadtest.toml`
  (freeroam preset, 23 bundled resources, 1024 slots, 25 Hz, anticheat on with snapback, PvP on,
  voice on, character creator off so the real player spawns straight into the world). Do not edit
  it for the main runs; the scenarios already cover the variations.
- **CPU split:** default (server gets a quarter of the cores, 12 of 48). Do not change it. The
  `tier*` and `bw*` steps set their own core counts, RAM caps (cgroup via `systemd-run`, needs root
  and systemd) and bandwidth caps (`tc tbf` on loopback, needs root); each run's `run.log` and
  `environment.txt` say whether a cap was applied or skipped. A skipped RAM cap still gives the
  server's peak RAM in `monitor/proc.csv`: compare it with the tier's RAM by hand.
- **Past 1024:** the `beyond` step builds a test-only server with the cap raised to 4096
  (`vps/beyond-build.sh`, a scratch copy of the repo; the real checkout is untouched) and ramps
  1280 to 4096. Never ship or commit that build.
- **Player name in the game:** `RealPlayer` (the default of `play-hidden.ps1`).
- **Game install folder:** `play-hidden.ps1` finds it on its own (Start-menu shortcut, else any
  folder up to 4 levels deep with `game-dir.txt`). Pass `-InstallDir` only if it says it cannot.
- **Game window:** always hidden and muted; never take focus or move the mouse on that PC. If it
  cannot be kept hidden or muted, the script stops the game: run the rest without the game and say
  so in `ANALYSIS.md`.
- **No game PC available, or the game cannot join** (wrong version, blocked port): run everything
  without it. Note it in `ANALYSIS.md`; the bots measure the player experience on their own.
- **The game disconnects** after a server restart and does not come back within 2 minutes: stop
  `play-hidden.ps1` with Ctrl+C (it still writes its archive) and start it again.
- **A step fails:** do not stop. The suite already continues; afterwards re-run only that step once
  with `./suite.sh --only "<step>"`. If it fails again, keep its logs and describe it in the analysis.
- **The whole VPS freezes or the SSH session drops:** start the suite inside `tmux` or `screen`
  (`tmux new -s loadtest`) so it keeps running; after a reboot, rerun only the missing steps.
- **Disk:** a full suite writes about 5 to 15 GB (mostly server logs at INFO) plus about 5 GB for
  the `beyond` build. If less than 40 GB is free, run with `RUST_LOG=warn ./suite.sh` instead.
- **GitHub:** fork if you cannot push to `Vonsek/AmericasM`. If you have no GitHub access at all,
  leave the branch committed locally, push it anywhere the owner can read, and put the tarballs
  somewhere he can download them.
- **Fixes:** optional. If you make one, it goes in the same PR as its own commit with a before/after
  run. Never change thresholds or tests just to make numbers look better.
- **Secrets:** never commit `admin_token.txt`, `server_identity.key`, databases, your VPS IP or the
  game PC's IP. `collect.sh` removes and redacts them; still grep the final diff for the VPS IP.

## Machines

- **VPS** (Linux, Ubuntu 22.04/24.04 tested; 48 cores, 256 GB, 10 Gbps is plenty): runs the server
  and all 1024 bots. `run.sh` pins the server to its own cores (a quarter of the machine, 12 of 48)
  and the bots to the rest, so the bots cannot steal server time. Change with `--server-cores N`.
- **Game PC** (Windows, optional but wanted): the real player. Needs AmericasM 3.0 installed with
  its official Setup (GitHub releases of Vonsek/AmericasM) and PowerShell 7 (`winget install
  Microsoft.PowerShell`).

## Step by step

### 1. VPS setup (about 10 minutes)

```bash
git clone --branch claude/project-thread-sxuym3 https://github.com/Vonsek/AmericasM.git
cd AmericasM/tools/loadtest/vps
sudo ./setup.sh        # must end with "SETUP OK"
```

Open UDP 30120 and TCP 30122 inbound in the provider's firewall for the game PC only (the server's
admin API stays on 127.0.0.1).

### 2. Server-only tests (no game needed, about 15 minutes)

```bash
./suite.sh --only "tests bench stress"
```

`tests` runs the Rust unit tests of the protocol, server and CLI; `bench` the synthetic fan-out
benchmark at 64 to 1024 clients; `stress` the 60-client rubber-band check (must say PASS).

### 3. Main run with the real player (about 40 minutes)

On the VPS:

```bash
./suite.sh --only main --wait-for-player
```

It starts the server and waits until a real game client has joined (at most 20 minutes, then it goes on with bots only). On the game PC, in a clone of
the same branch:

```powershell
pwsh -File tools\loadtest\client\play-hidden.ps1 -Server <VPS public IP>:30120 -InstallDir "<AmericasM install folder>" -Minutes 45
```

The game starts off screen and muted and never takes focus; if it cannot be kept hidden or muted
the script stops it. The player spawns in the harbor town, where about half of the bots gather, and
stands there while the server fills up: 64, 128, 256, 512, 768 and 1024 players, 3 minutes each,
then a chaos stage at 1024:

- bots: 30 % lose connection at once and come back 8 to 15 s later; everyone talks and chats at
  once; 20 % quit and rejoin within 2 s with the same identity;
- server: 30 s of 120 ms ±40 ms latency, 4 % loss and 1 % duplicates on the bot traffic (`tc netem`
  on loopback, needs root); the server frozen for 3 s (SIGSTOP, a stalled host); 20 s of a CPU hog
  on the server's cores; and `kill -9` of the server, which `run.sh` restarts at once. The bots
  reconnect on their own. Watch whether the real game reconnects too: `play-hidden.ps1` logs it, and
  if the game sits disconnected, restart the script.

### 4. The other scenarios (about 5 to 6 hours, game optional)

```bash
./suite.sh --only "infinity crowd spread badnet lan tick30 joinstorm joinstorm60 drive fight cheaters overcap beyond"
./suite.sh --only "tier2 tier4 tier8 tier16 tier32 bw100 bw1000"
./suite.sh --only soak
```

| Step | What it shows |
|---|---|
| `infinity` | the other sync mode (`onesync_population_mode = "infinity"`) at 256 and 1024 |
| `crowd` | all 1024 in the harbor town at once (a big RP event) |
| `spread` | all 1024 spread over the map |
| `badnet` | 1024 players on poor Wi-Fi and mobile connections |
| `lan` | 1024 with no network trouble: pure server capacity |
| `tick30` | server at 30 Hz instead of 25 Hz |
| `joinstorm` | 200 players joining per second (server restart, everyone back at once) |
| `joinstorm60` | all 1024 joining within one minute (an event start, a big streamer's raid) |
| `drive` | 80 % of players driving: 800 cars at 1024 (vehicle sync, entity counts) |
| `fight` | 60 % fighting in the town: shots, damage, deaths and respawns |
| `cheaters` | 20 cheaters (teleport, speed hack, chat spam) among 1004 normal players: are the cheaters caught and is nobody innocent kicked? (`swarm.txt`: `cheaters_kicked`, disconnect reasons of normal players) |
| `overcap` | 1100 players against 1024 slots: are the extra ones refused cleanly? |
| `beyond` | test build with a 4096 cap: 1280, 1536, 2048, 3072, 4096 players |
| `tier2` ... `tier32` | the main ramp (32 to 1024) on a pretend VPS of 2/4/8/16/32 cores with 4/8/16/32/64 GB and 1 Gbit/s: the small-server sizing table |
| `bw100`, `bw1000` | the ramp on 16 cores with a 100 Mbit/s and a 1 Gbit/s link |
| `soak` | 1024 players for 2 hours with 5 % churn per minute: memory leaks, slow build-up |

`./suite.sh` with no options runs steps 2 to 4 in one go (about 8 hours); `--quick` is a one-hour
version for a first try. The game PC can join any of these with `play-hidden.ps1` again.

The main run's chaos stage also hot-restarts two resources (`americasm-garage`, `americasm-chat`)
through the admin API under full load; `chaos/events.txt` holds the API answers.

What the bots cannot do, so say it plainly in the analysis instead of guessing: they do not open
shops, the barber or the garage UI (database load from those menus is not exercised beyond what
joins and the garage resource do on their own), they do not run real game physics, and they do not
measure clock drift on a real PC (the game client's `netfeel.csv` covers that one player).

### 5. Results

Each suite writes `~/americasm-loadtest/suite-<time>/` with one folder per step and `SUITE.md`, and
packs it to `suite-<time>.tar.gz`. Inside each run folder:

- `report.md`, `report.html`, `stages.csv`: the summary and charts per player count;
- `stages/<stage>/swarm.txt`, `summary.json`, `timeline.csv`: what the players saw, second by second;
- `stages/<biggest>/perf-report.txt`, `perf-top-symbols.txt`: where the server spends CPU at 1024;
- `monitor/`: every server sample listed above;
- `server/server-N.log`: the full server log of each server start; `crash-N-tail.log` and
  `crashes.txt` when it died; `netdumps/` anticheat clips;
- `chaos/events.txt`: when each chaos event happened.

The game PC writes `%USERPROFILE%\americasm-loadtest-client\client-<time>.zip` with `netfeel.csv`
(frame time p50/p95/p99, hitches, render delay, jitter, snaps every 30 s), `client-proc.csv`,
`run.log`, all client logs, crash logs and screenshots.

### 6. The pull request

1. Fork `Vonsek/AmericasM` (or push directly if you have access), branch from
   `claude/project-thread-sxuym3`, name it `loadtest/results-<date>`.
2. Put everything under `loadtest-results/<date>/`:
   - every `suite-*.tar.gz` (split files over 95 MB with `split -b 90m`);
   - the extracted `SUITE.md` and each run's `report.md`, `report.html`, `stages.csv`;
   - from the game PC: `netfeel.csv`, `client-proc.csv`, `run.log` and the zip without its
     `screenshots` folder and `.dmp` files.
3. Write `loadtest-results/<date>/ANALYSIS.md` answering the seven questions under Goal (the
   sizing table as a Markdown table), with the
   numbers that back each answer (stage, metric, value, file). Line up the game's `netfeel.csv`
   times with `stages/marks.txt` to say what the player felt at each player count.
4. Open the PR against `dev/3.0` titled `Load test results: 1024 players (<date>)`.
5. Fixes are welcome but optional: one commit per fix in the same PR, each with a before/after run
   of the same scenario. Never push to `dev/3.0` or `main` directly.

Repo rules that still apply (from `AGENTS.md`): no secrets, server addresses or private chat in Git
(`collect.sh` already strips them; check `git diff --stat` and grep for your VPS IP before pushing);
no game files, screenshots of the game or crash dumps in Git: send those to Lucas separately.

## If something breaks

- `setup.sh` fails on packages: the rest still works without `perf` (no CPU profile) and without
  `tc` (no network chaos). Without Rust: install from https://rustup.rs and rerun.
- The server dies outside the chaos stage: `run.sh` restarts it and carries on; the crash is in
  `crashes.txt` with the log tail. That is a result, not a reason to stop.
- A step hangs: everything is time-bounded, but you can stop it with Ctrl+C; `run.sh` cleans up its
  own server and network changes. Pack whatever exists with `vps/collect.sh <folder>`.
- Port 30120 busy: `run.sh --port 30150` (the game then joins `<ip>:30150`).
- Nothing in this package changes the server's game data outside its own run folder.
