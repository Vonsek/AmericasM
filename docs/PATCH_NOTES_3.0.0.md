# AmericasM 3.0.0

3.0.0 servers accept 2.0.x and 1.1.x clients. Players on older clients can join, but they don't get the new features below. See [CROSSPLAY.md](CROSSPLAY.md).

## Highlights

- **Cars look the same on every screen.** Dents, torn-off doors, burst tyres, smashed windows, body, engine and fuel-tank damage are synced, and players who join later see them too. Repairs fix the car for everyone. Dirt set by a car wash or mechanic script shows on every copy. Wrecked cars blow up for everyone, and late joiners see the burnt wreck without a blast. Burnouts show on other screens.
- **Parked cars.** Damage to a parked car now shows for everyone, not only when someone drives it. Each car keeps the same paint, body and fitted parts on every screen, so a car no longer looks different to each player.
- **Seats.** The driver keeps the driver's seat when someone gets in from the passenger side.
- **Explosions.** Grenades, exploding cars and gas tanks show, sound and shake for everyone within range, once, without the copy doing damage.
- **Headlights.** Headlights and high beams now sync to other players, whether you switch them with the light key or a script does.
- **Shared pedestrians.** The people walking the streets near you are the same for everyone, and a hit on one counts on every screen. Servers can also spawn pedestrians that every player can fight.
- **Dropped weapons.** A player who goes down drops their gun. Everyone sees it on the ground, and the first player to pick it up gets it.
- **Built-in voice.** Proximity voice with whisper, normal and shout ranges, radio channels (`/radio`) and phone calls (`/call`), routed by the server. Pick your microphone, output device, push-to-talk key and volumes in the new Voice tab in Settings.
- **Radio wheel, highlight and focus mode.** The game's radio wheel, highlight mode and focus mode now work in multiplayer. Each has a server switch, so the server decides whether players get them.
- **Safer servers.** A server's scripts can no longer pass memory addresses to game functions, so they can't read or change your game's memory.
- **Faster joining.** Missing server files download over several connections at once, about four times faster in our tests (200 files: 8.2 s down to 2.1 s). Slow downloads are only dropped when they stop making progress, so joins on a slow line no longer fail.
- **First start.** When the first launch is still building the graphics cache, the loading screen says so and keeps waiting instead of timing out.
- **Story switches.** Server owners set 24 story and singleplayer switches (cutscenes, character switching, highlight mode, focus mode and more) once for every player, from `[story]` in `server.toml` or the admin panel, and changes reach players without a rejoin.
- **Named natives.** Client scripts can call about 2,100 game natives by their FiveM-style names, including natives on synced cars and players, window size and camera setters.
- **Camera fixes.** Relative camera angles are read and set in the right units.
- **Switching servers.** You no longer spawn at the spot where you stood on the previous server.
- **Script sounds.** Sounds that server resources play work again.
- **No more flickering cars.** Other players' cars no longer flicker in and out, and no parked car stands on only one player's screen.
- **Large script messages.** Big inventories, long bank histories and other large server messages arrive in full instead of being dropped.
- **Snap-backs.** When the server corrects your position you land where you last stood, not mid-fall, and movement read late is judged by when it arrived.
- **Wheels.** Tab opens AmericasM's weapon wheel only when the game's own is hidden, and Q in a car is left to the game's radio wheel.
- **Wardrobe.** Adding an accessory to a game character no longer strips its clothes.
- **New server browser and loading screen.** Cleaner in-game browser and loading screen that show long server names and rules in full, a refreshed launcher and Setup on the AmericasM palette, and a pistol icon on the ammo counter.
- **Setup** detects every supported host build on its own.
- **Scripts page.** Find and share scripts on the [Scripts page](https://americasm.tech/scripts.html), with GitHub sign-in.

## Players

- **Smoother movement.** Other players and cars move more evenly at low frame rates and on bad connections. Walking legs animate on remote players.
- **Death and respawn.** A countdown shows when you can respawn (2 minutes on roleplay servers). The dead body no longer keeps making sounds. On freeroam servers you respawn at the nearest hospital after 3 seconds.
- **Spawn points, hospitals, shops, ATMs, garages and job spots** were all checked in-game and moved to places you can stand. Eleven of them were in a river, the sea, under the map or in the air.
- **Walking after you join.** On some PCs the character ignored the keyboard until Space was pressed once. It now responds from the first key press. The character also no longer walks a few steps on its own after joining or teleporting.
- **Chat.** Keys you type in chat no longer move your character or trigger game actions.
- **Emotes (F7) and photo mode (F6).** New emote wheel (also `/e <name>` in chat) with better game animations, seen by everyone nearby. Walking off ends a full-body emote such as sit; waves and other gestures keep playing while you walk. Photo mode is a free camera that hides the HUD.
- **Join screen.** Joining shows download progress, then "Loading the world", and you are in as soon as the world is ready. If a join fails, a panel explains why and offers Retry.
- **Markers** sit flat on the ground and no longer cut through benches or the player.
- **Cars.** Parked cars no longer vanish when someone joins. Passengers no longer fight the driver for the car, and other players' front wheels turn when they steer.
- **Loading screen** rules and tips that contain a comma show in one piece.
- **Welcome card** on first join, with the server's rules and keys. Enter or Esc closes it.
- **Menus on first join.** On a new PC, menus and the welcome card sometimes showed as plain unstyled text the first time you joined. They now load styled every time.
- **Overlay.** Nametags and markers cost far less per frame (about 4 ms down to 0.6 ms with three players in view).
- **Character Creator** has its own private world, and world markers no longer draw over it or over the pause menu.
- **Shops.** Buying works again. It used to fail with "payment inventory permission refused".
- **Stability.** Crash reports are saved locally. A crash loop on start is detected and the mod stays off for the next start. The F8 console works in every menu.
- **Redesigned in-game screens.** The HUD, chat, server browser, connecting card, scoreboard, Character Creator, shops, loading screen, welcome card, and radial wheels now share a dark obsidian look in the AmericasM palette with the bundled Inter font, scaling cleanly from 1080p to 4K and ultrawide screens with `-` and `+` steppers on creator and shop number fields.
- **ASX roleplay characters and inventory.** Roleplay servers running the new ASX framework offer multiple character slots with `/logout`, a slot-and-weight inventory (`I`) with a 5-slot hotbar (`1`–`5`) for usable food and drinks, and unlocked car trunks (`K`) that close automatically if the car is locked or you walk away.
- **ASX shops, banking, vehicles, housing, and jobs.** Buy and lock owned cars (`L`), store or reclaim impounded vehicles at garages, buy apartments with private storage and shared keys, bank at ATMs, send or pay bills (`F7`), manage company staff and funds in the boss menu (`F6`), clock on duty (`/duty`), and run paid delivery routes (`/deliveries`).
- **Custom map markers.** Servers can now show custom icons, area rings, and nearby 3D ground markers on your pause map and minimap, including job-only markers on ASX servers.
- **Weapon wheel.** The weapon wheel closes automatically when you go down and ignores delayed clicks after closing.
- **Car radio and Streamer Mode.** Turning on Streamer Mode now mutes the in-car radio and closes the radio wheel automatically, restoring your previous station when turned off.
- **Emote cancellation.** Active emotes from the emote wheel or `/e` now stop automatically when you move, enter a vehicle, draw a weapon, take damage, ragdoll, or go down, and the emote wheel no longer steals focus from other open menus.
- **Downed respawn countdown.** The on-screen respawn timer stays synced with the server so the countdown remains accurate until you can respawn.
- **Garage reliability.** Rapid clicks can no longer spawn duplicate copies of the same vehicle, denied garage actions explain why in chat, and your garage list syncs cleanly on join.
- **Character Creator recovery.** Canceling the Character Creator cleanly returns you to the main world, duplicate sessions are blocked, and locked characters restore reliably when you rejoin.
- **Cleaner chat and menu focus.** Opening or closing chat and the rules prompt no longer steals focus from other open menus or leaves the cursor stuck if a script restarts.

## Server owners

- **FiveM-style resources.** `fxmanifest.lua` resources, common FiveM natives and events, and `server.cfg` style config load with little or no change. See [FIVEM_READINESS.md](FIVEM_READINESS.md) and [MIGRATING_FROM_FIVEM.md](MIGRATING_FROM_FIVEM.md).
- **`SetPlayerCoords`** server native, used by `/tp`, `/bring`, the spawn manager and hospital respawns.
- **`/setdefaultspawn`** saves the join spawn without editing files.
- **Anticheat.** Server teleports, respawns and the Character Creator never trigger a snap-back.
- **Web panel** pages for players, resources and branding were polished.
- **Admin console** has `bot add|clear` for load tests. Resource commands also work from the web console and RCON.
- **MySQL.** Resources written for `oxmysql`, `mysql-async` or `ghmattimysql` run on the built-in database through `americasm-mysql`. Limits are listed in FIVEM_READINESS.md.
- **Pterodactyl.** A working egg downloads the right Linux server build, checks it against the release checksums, and keeps your config, database and custom resources on reinstall. See [PTERODACTYL.md](PTERODACTYL.md).
- **Server theme.** Give the in-game overlay and every web menu your server's own colours.
- **Item icons.** Every ASX inventory and shop item has its own icon.
- **Full servers.** Reconnects after a crash stay inside `max_players`.
- **Three-step first-run setup.** Starting `americasm-server` without a `server.toml` automatically writes a commented default configuration and private `admin_token.txt`, prints the join address and listening port, and stays running.
- **Starter templates and `doctor` check.** Scaffold a server folder with `americasm-cli init --template freeroam` or `americasm-cli init --template roleplay`, and run `americasm-cli doctor` to verify port availability, bundled resources, database reachability, and Windows Firewall readiness.
- **Plain-English startup errors.** Configuration mistakes such as a busy port, bad TOML syntax, unknown keys, missing resources, or an unreachable database now print a clear explanation and the exact fix on exit.
- **Turnkey ASX roleplay starter.** Enable the bundled ASX starter (`templates/asx-rp-starter/server.toml` or `americasm-cli init --template roleplay`) for automatic first-run database setup, admin chat commands (`/setjob`, `/givemoney`, `/removemoney`), and atomic money and inventory updates. See [ASX_QUICKSTART.md](ASX_QUICKSTART.md).
- **Custom map markers.** Enable `americasm-map-markers` to place pause-map icons, area rings, nearby 3D ground markers, and ASX job-filtered markers from `shared/config.lua`, or add, list, and remove persistent markers in-game with `/marker`.
- **Rolling script watchdog and budget tuning.** A slow Lua script is now quarantined only after 3 watchdog trips within 60 seconds instead of on a single spike, and you can tune the per-call hard CPU limit with `[scripting] watchdog_hard_us` in `server.toml` (`2000`–`20000` microseconds, default `2000`).
- **Clean resource restarts and smooth paydays.** Stopping or restarting bundled resources now cleans up blips, menus, zones, queue entries, and spawned vehicles without leaks, and economy paydays pay players one batch per tick so large servers never miss a payout.

## Script authors

- **`PerformHttpRequest` callback.** The FiveM callback form now returns the status code, the response body and the response headers.
- **Seats for scripts.** Server scripts can see who sits in which seat of a car.
- **Private backends.** List exact `host:port` entries in `private_backend_hosts` to let resources reach your own bot or website on a private address. Everything else private stays blocked.
- **WebSocket client.** `WebSocketConnect` keeps a live connection to your backend, with open, message, error and close events. See [AMERICASM_LUA_API.md](AMERICASM_LUA_API.md).
- **`explosionEvent` and `weaponDamageEvent`.** Server scripts see every validated explosion and hit and can cancel them with `CancelEvent`, as on FiveM.
- **pma-voice runs unchanged.** Radio channels, phone calls, volume overrides and the talking indicator work through the built-in voice. Its `/muteply` command (a JavaScript file) does not run.
- **Named natives.** About 2,100 game natives are callable by name from client scripts. The list is generated for this game build; see THIRD_PARTY_NOTICES.md.
- **ASX roleplay API.** Build roleplay add-ons on `asx-core` with character lifecycle hooks, server callbacks, typed commands, usable items, and atomic money-and-item transactions, and test them headlessly with `americasm-cli test`. See [ASX_API.md](ASX_API.md) and [ASX_ARCHITECTURE.md](ASX_ARCHITECTURE.md).
- **Framework compatibility layer.** Enable `asx-compat-esx` to run existing `xPlayer`-style scripts (money, accounts, jobs, metadata, items, callbacks, and commands) on top of `asx-core` and `asx-inventory`.
- **Idle performance budget gate.** Profile a resource or an entire `resources/` folder with `americasm-cli test <path> --profile --budget-ms <ms>` (with optional `--json` output and per-resource `[profile] idle_budget_ms` overrides in `resource.toml`) to fail builds when idle tick cost exceeds your budget.
- **Lower idle overhead in `americasm-lib`.** `lib.target` now skips per-frame key checks when the player is far from any registered zone, keeping idle client script cost under 0.02 ms.
- **Runtime map marker exports.** Create, update, list, and remove custom map markers from server scripts with `exports["americasm-map-markers"]:addMarker`, `updateMarker`, `removeMarker`, and `getMarkers`, with automatic chunking for large marker lists.
- **Inline SVG namespaces in NUI validation.** `americasm-cli validate` now allows standard W3C XML namespace declarations (`xmlns="http://www.w3.org/2000/svg"`) inside local SVG assets without triggering external-URL rejections.
- **Watchdog strike window.** One-off Lua CPU spikes no longer quarantine a resource immediately; only 3 hard-budget trips within a rolling 60-second window quarantine the script and release its active state.

## Installer and updates

- The installer finds the game more reliably, shows clearer errors, and updates 1.1.x and 2.0.x installs in place.
- `americasm://` join links work from the browser.

## Known issues

- AMD graphics: the game starts and joins, but the first launch builds a shader cache that takes about 3 hours. Later launches are fast.
