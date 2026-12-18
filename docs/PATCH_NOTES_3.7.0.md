# AmericasM 3.7.0

## Players

- **Fewer crashes.** A dead listener in the game's ped event list no longer crashes the game (#258, #284, #286). Crash reports name the game's own 30 second hang kill instead of an unknown crash (#257).
- **Creator.** Every hair and clothing row has a piece browser with search.
- **Emotes.** `/emotes` lists every emote with categories, search and wheel favourites.
- **Player menu.** A vMenu-style player menu, controlled by the server's ACE permissions.
- **Version warning.** You are told when your game and the server run different AmericasM versions.
- **Steam.** Steam shows the game as running.
- **Food.** Food in the inventory goes bad over time.

## Server owners

- **Resources refuse to start when they don't fit.** A resource can ask for a minimum server version or game build (`/server:<min>`, `/titleBuild:<min>`); the server tells you instead of starting it half working.
- **Slow scripts warn, runaways stop.** A slow script now gets a warning in the console; only scripts that keep running stop. All limits are listed in one table (`docs/LIMITS.md`).
- **More FiveM resources run as they are.** CfxLua syntax (`+=`, `?.`, `/* */` and the rest), client JavaScript, every-frame client scripts, FiveM C# server resources, stand-ins for ox_inventory, ox_target/qb-target, PolyZone and qbx_core, the rest of ox_lib, colshapes, convar listeners, script HTTP endpoints (`SetHttpHandler`), and hundreds more FiveM natives.
- **Player identifiers.** `steam:`, `discord:` and `ip:` identifiers in the player identifier natives.
- **Devtools.** `/coords`, `/devhud`, `/devtime`, `/devweather`, `/devbag` and a `/devtools` menu for script writers (ACE `devtools`).
- **Readiness check.** `americasm-cli` measures how ready a set of FiveM resources is to run.

## Resource developers

- **sdk.json describes much more.** The `exports` global (how to register and call, and what happens when a resource or export is missing) (#308), what a caller really receives from an export with several results (#309), the scope of each export and its other side's signature (#310), the globals `source`, `GlobalState` and `Citizen`, the `lib` and `MySQL` imports, the oxmysql/mysql-async/ghmattimysql exports and the compat-fivem functions (#312). `schemaVersion` stays 1.
- **Exports return every value to Lua.** A Lua caller gets all values an export returns; a Node or client JS caller gets an array for two or more. The modding guide said otherwise and is corrected (#309).
- **`lib` types follow `init.lua`.** `lib.callback.await`, `awaitWithTimeout`, `lib.zones` and `zone:remove()` are typed as they really work (#313).
- **Lifecycle events.** `onResourceStarting` (can be vetoed with `CancelEvent`) and `onResourceStopping`.
- **Shared exports.** `[exports] shared = [...]` in `resource.toml` for exports a shared script registers.
- **Script profiler.** `profiler record`, `view` and `save`, and `ProfilerEnterScope`.
- **Bigger script events.** Client-to-server events up to 64 KiB and server-to-client events over 900 bytes travel in pieces.
- **Functions across resources.** Lua functions can be passed through exports and local events, also between Node and Lua.
- **Dependencies.** rusqlite 0.44, symphonia 0.6, png 0.18 and other library updates (#303-#306).

Everything from 3.6.1, 3.6.2, 3.6.3 and 3.6.4 is included.

## Thanks

- @fynnhaupt for the careful sdk.json and type reports (#308-#310, #312, #313).
- @Dom-in for the Steam/Discord/IP identifiers and Steam presence.
- @LeonardoFangueiro for the CI flaky test causes (#277) and the fixes landed since 3.6.0.
