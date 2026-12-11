# AmericasM 1.0.0

**A fresh start.** The earlier releases (1.1.x, 2.0.0) had too many problems, so they are gone and version numbers start again at 1.0.0. Setup and the auto-update treat any older install as out of date and replace it in place; your character, settings and player ID stay.

1.0.0 servers also accept clients from the old 1.1.x and 2.0.x releases. Those players can join but don't get the new features below. See [CROSSPLAY.md](CROSSPLAY.md).

## Please report lag and connection problems

Before release, multiplayer was tested with several players on one PC, including a run with added lag (about 120 ms, jitter and 2 % packet loss) where players chatted, used emotes and the barber and drove a car, without kicks or rubberbanding. It was not tested between two homes over the real internet. If you see rubberbanding, players jumping around, being kicked, or not being able to join:

1. In AmericasM, open the server list and click **Crash report**. It saves a text file named `americasm-crash-bundle-….txt` to your Desktop, with personal details such as your Windows user name and folders removed.
2. Open an issue at <https://github.com/Vonsek/AmericasM/issues> and attach that file.
3. Say which server you were on, roughly where you live and where the server is, and what you saw (a short video helps a lot).

## Players

- **Play as any game character.** The Character Creator's "All characters" list has every one of the game's characters that works as a player (story characters, police, gangs, locals, workers) next to the four player bodies, with group tabs and a search box. Each character starts in its own clothes; pick a top, pants, shoes, hair, hat or glasses and its own piece comes off. Characters with several outfits get an Outfit picker, the others a Look picker that rolls a new look. Everyone sees the same outfit, and it is saved with the character. Models that did not load as a player or looked broken in testing are left out.
- **Clothing stores and barbers.** Every new server has Harbor Outfitters and the Back Alley Barber near Harbor Plaza. Walk in and press E to buy clothes, haircuts or a beard. Everyone around you sees the change right away.
- **Beards** show on your character and on other players.
- **Character Creator.** The arrows skip the few clothing pieces that never show on a body (5 men's, 2 women's). Every other piece in every category was checked on both bodies and on a second player.
- **Back up and restore your player ID** in Setup. Your player ID is what keeps your characters and money yours on every server; keep the backup somewhere safe and restore it on a new PC.
- **Other game hosts.** AmericasM also runs in Vodka, and Vodka players and normal players see each other.
- **Smoother movement.** Other players and cars move more evenly at low frame rates and on bad connections. Walking legs animate on remote players.
- **Death and respawn.** A countdown shows when you can respawn (2 minutes on roleplay servers). The dead body no longer keeps making sounds. On freeroam servers you respawn at the nearest hospital after 3 seconds.
- **Spawn points, hospitals, shops, ATMs, garages and job spots** were all checked in-game and moved to places you can stand. Eleven of them were in a river, the sea, under the map or in the air.
- **Walking after you join.** On some PCs the character ignored the keyboard until Space was pressed once. It now responds from the first key press. The character also no longer walks a few steps on its own after joining or teleporting.
- **Chat.** Keys you type in chat no longer move your character or trigger game actions.
- **Emotes (F5) and photo mode (F6).** New emote wheel (also `/e <name>` in chat) with better game animations, seen by everyone nearby. Walking off ends a full-body emote such as sit; waves and other gestures keep playing while you walk. Photo mode is a free camera that hides the HUD.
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

- **Game characters in `server.toml`.** A new `[characters]` section: `game_characters = false` keeps the Creator to the four player bodies, and `locked_groups = ["police"]` lets only players with the permission `character.group.police` pick police characters (give it with an `[ace]` rule such as `group.police character.group.police allow`). Groups: player, story, police, gangs, men, women, workers, other. Shipped open: every character for everyone. The server refuses any model that is not on the list.
- **Timed bans.** `tempban <id> <minutes> [reason]` in the console, or `minutes` in `POST /v1/ban`. `ban` stays permanent.
- **Shops in `server.toml`.** A new `[shop_zones]` section lists the clothing stores and barbers, one line each: `id = "clothing | Name | x, y, z | radius"`. New servers get the two Harbor shops. Add the two lines from `server.example.toml` to an existing `server.toml` to get them too.
- **FiveM-style resources.** `fxmanifest.lua` resources, common FiveM natives and events, and `server.cfg` style config load with little or no change. See [FIVEM_READINESS.md](FIVEM_READINESS.md) and [MIGRATING_FROM_FIVEM.md](MIGRATING_FROM_FIVEM.md).
- **`SetPlayerCoords`** server native, used by `/tp`, `/bring`, the spawn manager and hospital respawns.
- **`/setdefaultspawn`** saves the join spawn without editing files.
- **Anticheat.** Server teleports, respawns and the Character Creator never trigger a snap-back.
- **Web panel** pages for players, resources and branding were polished.
- **Admin console** has `bot add|clear` for load tests. Resource commands also work from the web console and RCON.
- **MySQL.** Resources written for `oxmysql`, `mysql-async` or `ghmattimysql` run on the built-in database through `americasm-mysql`. Limits are listed in FIVEM_READINESS.md.

## Installer and updates

- Installs over any older AmericasM (1.1.x, 2.0.x and the 3.0.0 test builds) and updates them in place.
- Setup and the auto-update ignore the old releases, so an old version can never replace 1.0.0.
- Installing or updating removes files older versions left behind: old launch scripts, the old server tools (`start-server.cmd`, `start-webpanel.cmd`, `start-masterlist.cmd` and their programs in `bin\`) and old copies of the mod. Each file goes only when its content shows it came from AmericasM. The game's own launchers (`configure.cmd`, `series-x.cmd`, `series-s.cmd`), `options.ini`, `controls.ini` and your singleplayer saves are never touched.
- Uninstall removes the shortcuts, `americasm://` links and the Installed apps entry, and keeps your player ID and saved servers unless you tick the box to delete them.
- The installer finds the game more reliably and shows clearer errors.
- `americasm://` join links work from the browser.

## Known issues

- **AMD graphics:** AmericasM loads and joins on AMD, but the first start on a new graphics card makes the game build about 89,000 shaders before the world shows. On a built-in AMD Radeon that took far too long to finish in testing (about 130 a minute, so many hours); on a dedicated card it is much faster. This happens in singleplayer too. Later starts are fast.
- After joining, the camera can start out pointing straight down at your character. It goes back to normal once you start walking.
- Some tops make pants and shoes look dusty. That is the game's own dirt effect, not a wrong colour.
