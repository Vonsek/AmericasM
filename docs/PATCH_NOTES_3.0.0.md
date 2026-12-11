# AmericasM 3.0.0

3.0.0 servers accept 2.0.x and 1.1.x clients. Players on older clients can join, but they don't get the new features below. See [CROSSPLAY.md](CROSSPLAY.md).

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

## Server owners

- **FiveM-style resources.** `fxmanifest.lua` resources, common FiveM natives and events, and `server.cfg` style config load with little or no change. See [FIVEM_READINESS.md](FIVEM_READINESS.md) and [MIGRATING_FROM_FIVEM.md](MIGRATING_FROM_FIVEM.md).
- **`SetPlayerCoords`** server native, used by `/tp`, `/bring`, the spawn manager and hospital respawns.
- **`/setdefaultspawn`** saves the join spawn without editing files.
- **Anticheat.** Server teleports, respawns and the Character Creator never trigger a snap-back.
- **Web panel** pages for players, resources and branding were polished.
- **Admin console** has `bot add|clear` for load tests. Resource commands also work from the web console and RCON.
- **MySQL.** Resources written for `oxmysql`, `mysql-async` or `ghmattimysql` run on the built-in database through `americasm-mysql`. Limits are listed in FIVEM_READINESS.md.

## Installer and updates

- The installer finds the game more reliably, shows clearer errors, and updates 1.1.x and 2.0.x installs in place.
- `americasm://` join links work from the browser.

## Known issues

- AMD graphics: the game starts and joins, but the first launch builds a shader cache that takes about 3 hours. Later launches are fast.
