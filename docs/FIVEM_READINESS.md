# FiveM readiness

AmericasM runs any kind of server: freeroam, racing, drift, minigames, deathmatch or roleplay. Roleplay is an optional pack, not the default. This page lists which FiveM-style server features work today, how they work here, and what is still missing.

Everything here is a clean-room implementation of the public FiveM resource API: names and behaviour match what scripts expect, the code and text are our own.

Status key: **Works** = drop-in for typical scripts. **Partial** = works with the noted limits. **Missing** = not available yet.

---

## At a glance

| Area | Status | How it works here |
|---|---|---|
| `fxmanifest.lua` / `__resource.lua` | Works | Read statically (never executed) and converted to `resource.toml` on server start. See [Manifests](#manifests). |
| `exports` | Works | `exports["res"]:fn(...)`, `exports.res.fn(...)`, `exports("name", fn)`. Plain values cross resources (no functions or userdata). |
| Events | Works | `RegisterNetEvent`, `AddEventHandler`, `TriggerEvent`, `TriggerServerEvent`, `TriggerClientEvent` (`-1` broadcasts), `CancelEvent`, `WasEventCanceled`. Latent variants send at once. |
| Callbacks | Works | `lib.callback` (ox_lib style) via `americasm-lib`, or native `RegisterServerCallback` / `TriggerServerCallback`. |
| State bags | Works | `GlobalState`, `Player(src).state`, `Entity(netId).state`, `LocalPlayer.state`, `AddStateBagChangeHandler`. |
| Routing buckets | Works | `SetPlayerRoutingBucket`, `GetPlayerRoutingBucket`, `SetEntityRoutingBucket`, `SetRoutingBucketPopulationEnabled`, `SetRoutingBucketEntityLockdownMode`. |
| ACE permissions | Works | `add_ace`, `add_principal`, `remove_ace`, `remove_principal` in `server.cfg`; `IsPlayerAceAllowed`, `IsPrincipalAceAllowed`; `restricted` commands. |
| Convars and `server.cfg` | Works | `set` / `sets` / `setr`, `exec` (nested, relative to the cfg), `ensure` / `start` / `restart` / `stop`, `sv_hostname`, `sv_maxclients`, `sets tags`, `sets locale`, colour codes stripped. |
| Admin panel (txAdmin-like) | Works | Built-in web panel: players, kick, ban / unban, whitelist, announcements, live console, logs, resource start / stop / restart, resource monitor, presets, loading screen editor. |
| NUI | Works | `SendNUIMessage`, `RegisterNUICallback`, `SetNuiFocus`, `SetNuiFocusKeepInput`. FiveM-style pages (`fetch("https://<resource>/cb")`, `GetParentResourceName()`) work through one script include. Any visual style is allowed in your own pages. |
| Key bindings | Works | `RegisterKeyMapping` (`+cmd` / `-cmd`), saved per player, rebindable in F8. |
| Natives used by scripts | Partial | The common player, entity, vehicle, blip, timer, KVP and hash natives exist, plus `SetPlayerModel`, `SetPedComponentVariation`, `SetPedHeadOverlay`, `SetPedHairColor` and `DrawMarker`. See [Player looks](#player-looks) and [Markers](#markers) for what they map to. |
| OneSync-style entities | Works | Server-created vehicles, peds and objects, network IDs, entity state bags, orphan mode, routing per entity, `NetworkGetEntityOwner`. |
| ESX / QBCore | Partial | Opt-in bridge for the core player API (money, job, items, metadata, notify). Add-ons that keep their own data in MySQL run through `americasm-mysql`. |
| Custom content (`stream/`) | Partial | `stream/` folders are sent to players and registered with the game. RAGE9 formats load; GTA V formats (`.yft`, `.ydr`, `.ytd`, ...) need converting first. `vehicles.meta` names are read; other `data_file` types are not loaded yet. |
| MySQL (`oxmysql`, `mysql-async`, `ghmattimysql`) | Partial | `americasm-mysql` runs their APIs and MySQL-dialect SQL on the built-in database, and imports the `.sql` files resources ship. No `ALTER TABLE` beyond adding columns; transactions do not roll back. See [MySQL](#mysql). |

---

## Manifests

Drop a FiveM-style resource folder into `resources/`. On start the server reads `fxmanifest.lua` (or `__resource.lua`) without running it and writes `resource.toml` next to it. Hand-written `resource.toml` files are never touched.

- Script lists, globs (`client/*.lua`, `**`), `shared_script '@ox_lib/init.lua'`, `dependencies`, `exports`, `server_exports`, `ui_page`, `files`, `loadscreen` and `lua54` are understood.
- `ox_lib` maps to `americasm-lib`, `es_extended` and `qb-core` map to the framework bridge.
- Anything the converter cannot carry over is listed as a note with its line number, so you know what to change by hand.

To convert ahead of time (for review or version control):

```powershell
americasm-cli import-fivem .\resources
```

---

## Making a FiveM script run

1. Put the folder in `resources/` and add it to `enabled_resources` in `server.toml` (or `ensure my-script` in `server.cfg`).
2. Converted resources import `americasm-compat-fivem` automatically, which fills in FiveM-style globals (`Citizen`, `json`, `vector3`, `PlayerPedId`, `GetEntityCoords`, `GetHashKey`, `TaskPlayAnim`, ...). Native AmericasM globals are never replaced.
3. Scripts that use `exports['es_extended']:getSharedObject()` or `exports['qb-core']:GetCoreObject()` get the framework bridge imported automatically. Enable `americasm-compat-framework` in `server.toml`.
4. For a NUI page, add this as the first script on the page:

   ```html
   <script src="https://americasm-nui.local/americasm-compat-fivem/nui/fivem-nui.js"></script>
   ```

5. Check it with `americasm-cli validate resources` and `americasm-cli test resources/my-script`. Your pages may use any style, gradients included; only security findings (inline scripts or connections to other sites) fail the check.

A complete small example lives in [`docs/examples/fivem-style-resource`](examples/fivem-style-resource/).

---

## Player looks

RAGE9 dresses player characters from wardrobe slots, not GTA V numbered components, so the clothing natives map onto those slots:

| FiveM call | Changes |
|---|---|
| `SetPlayerModel(player, model)` | The character model. Pass the name (`"mp_m_freemode_01"`) or a `GetHashKey("name")` result. `mp_m_freemode_01` and `mp_f_freemode_01` map to the male and female player bases. A bare GTA V hash number has no RAGE9 model and is ignored with a warning. |
| `SetPedComponentVariation(ped, component, drawable, ...)` | Component 2 hair, 4 pants, 6 shoes, 7 accessories, 11 top. Drawable `d` picks the slot's item `d + 1`. Other components (masks, bags, armour) have no slot and are ignored. |
| `SetPedHeadOverlay(ped, overlay, index, ...)` | Overlay 1 beard, 2 eyebrows; index 255 removes it. |
| `SetPedHairColor(ped, color, ...)` | Hair colour. |

On the server these change the player's saved character, so everyone sees the new look and it is kept after reconnecting. The AmericasM call underneath is `SetPlayerAppearance(src, { model, hair, hairColor, beard, eyebrows, top, pants, shoes, accessories })` if you prefer to use it directly.

From client scripts (clothing menus) the calls change only the local player, are sent to the server as one request, and are applied when the server allows it:

```cfg
set amcompat_client_appearance "auto"   # default: allowed unless the character creator is running
set amcompat_client_appearance "true"   # always allowed
set amcompat_client_appearance "false"  # only server scripts change looks
add_ace group.vip americasm.appearance allow   # these players may always change their own look
```

`auto` keeps roleplay servers (where looks change at clothing and barber shops) as they are, and lets freeroam servers use FiveM clothing menus.

## Markers

`DrawMarker` works the FiveM way: call it every frame while the marker should show. Each distinct marker (type, position, size, colour) becomes a world marker and disappears about a quarter second after scripts stop drawing it. Cylinders, circles and spheres (types 1, 23, 25 to 28) draw as a ring, or a tall zone ring when the height is 3 m or more; arrows, chevrons, cones and numbers draw as a chevron. Direction, rotation, bobbing and textures are not drawn. A resource shows at most 128 markers at once. For markers that stay put, `RegisterWorldMarker` once is cheaper.

## MySQL

Resources written for `oxmysql`, `mysql-async` or `ghmattimysql` run without changes. The converter sees the dependency, the `@oxmysql/lib/MySQL.lua` line or MySQL calls in the scripts, then loads `@americasm-mysql/lib/MySQL.lua` into the resource and turns on its database access.

**Calls that work:**

- oxmysql style: `MySQL.query`, `single`, `scalar`, `insert`, `update`, `prepare`, `rawExecute`, `transaction`, each with `.await`; `MySQL.ready`.
- mysql-async style: `MySQL.Async.fetchAll`, `fetchScalar`, `fetchSingle`, `insert`, `execute`, `transaction`, `store`, and the same names under `MySQL.Sync`.
- Exports: `exports.oxmysql:query(...)` and the rest of its names (including `execute`, `fetchSync`, `scalar_async`), `exports['mysql-async']:mysql_fetch_all(...)`, `exports.ghmattimysql:execute(...)`.
- Parameters: `?` with a list, or `@name` / `:name` with a table (keys with or without the `@`).

**SQL that works:** MySQL syntax as scripts write it. Backtick names, `INSERT IGNORE`, `REPLACE INTO`, `INSERT ... SET`, `ON DUPLICATE KEY UPDATE` with `VALUES(col)`, `NOW()`, `UNIX_TIMESTAMP()`, `CURDATE()`, `LAST_INSERT_ID()`, `IF()`, `TRUNCATE`, `SELECT ... FOR UPDATE`. `CREATE TABLE` accepts `AUTO_INCREMENT`, `UNSIGNED`, `ENUM`, keys, character sets, comments and table options. `ALTER TABLE ... ADD COLUMN` works.

**Tables:** every MySQL-style resource shares one set of tables, the way FiveM resources share one MySQL database. They live in the server's SQLite file (`res_mysql__<table>`), next to the server's own data, which they cannot reach.

**`.sql` files:** the converter embeds the `.sql` files a resource ships. On the resource's first start they are imported before `MySQL.ready` callbacks run, and again when a file changes. Imports never drop tables: `DROP TABLE` is left out, `CREATE TABLE` gets `IF NOT EXISTS`, seed rows use `INSERT IGNORE`. phpMyAdmin exports work: their `ALTER TABLE ... ADD PRIMARY KEY` and `MODIFY ... AUTO_INCREMENT` lines are folded into the table. The server console lists what was imported and anything left out.

**Limits:**

- One statement per call, at most 2048 characters after conversion; long `INSERT`s in `.sql` files are split for you.
- `ALTER TABLE` only adds columns. Stored procedures, triggers, views and `CREATE INDEX` are not available (indexes are left out; they only change speed).
- `MySQL.transaction` runs its statements in order and stops at the first failure, but earlier statements stay applied.
- Values come back as SQLite stores them: `TINYINT(1)` is a number (not `true` / `false`), dates are text.
- At most 8 statements run per server tick per resource; calls from `CreateThread` and callbacks wait for the next tick automatically.

Check it on a server: type `mysqltest` in the server console. It prints `[americasm-mysql] self-test passed (11 checks)`.

---

## Game modes

The server preset decides the starting rules. Set it in `server.toml` (`[world] preset = "..."`) or from the web panel.

| Preset | Use for |
|---|---|
| `freeroam` (default) | Open-world servers: racing, drift, stunts, deathmatch, hangouts. Instant respawn. |
| `rp-starter` | Roleplay: character creator, economy, jobs, downed state before respawn. |
| `blank-sandbox` | Bare world for your own game mode. |
| `custom` | Your own mix from the web panel switches. |

Settings that used to assume roleplay now follow the preset and can be overridden:

- `set amdeath_downed_state "on"` / `"off"` / `"auto"`: the downed (bleed-out) state before respawn. On by default for every preset (rp-starter: /respawn after 120 s, hospital after 300 s; other presets: 10 s and 30 s). `auto` turns it on only for `rp-starter`; `off` respawns at the hospital right after the death.
- `/setdefaultspawn` (admins, needs `command.setdefaultspawn`): stand somewhere and run it to make that the join spawn. `/setdefaultspawn x y z [heading]` sets it by coordinates, `/setdefaultspawn clear` goes back to the default. Or set `amspawn_default "x, y, z, heading"` in `server.cfg`.
- `world_preset` is published as a replicated convar so resources can adapt (`GetConvar("world_preset", "freeroam")`).

---

## Built-in player features

These work on every server and every game mode. Each can be turned off by removing its resource from `enabled_resources`.

| Key | Feature | Resource |
|---|---|---|
| `F7` | Emote wheel (8 emotes, synced to other players) | `americasm-emotes` |
| `F6` | Photo mode: free camera around your character, HUD hidden | built in (`/photo`, F8 `photo`) |
| `T` | Chat | `americasm-chat` |
| `F8` | Console | built in |
| - | First-join welcome card with keys and rules (`/welcome` reopens it) | `americasm-welcome` |

Photo mode keys: `W` `A` `S` `D` move, `Q` / `E` down / up, arrow keys look, `Shift` faster, `Ctrl` slower, `F6` / `Esc` / `Backspace` exit. The camera stays within 30 m of your character. If a server resource maps `F6` (a common job-menu key), that resource keeps the key: use `/photo`, or move photo mode with F8 `bind photo_mode <key>`. Resources get the client event `americasm:photoMode` (`true` / `false`) so they can hide their own HUD.

Welcome card text comes from convars:

```cfg
set amwelcome_title "Night Drift"
set amwelcome_message "Drift events every evening. Ask staff in chat."
set amwelcome_rules "Be respectful|No cheating|English in global chat"
set amwelcome_link "discord.gg/example"
set amwelcome_version "2"   # bump to show the card again to everyone
```

---

## Custom content

Put files in the resource's `stream/` folder, as on FiveM. The server sends them to players (verified by hash), and the client registers them with the game's streamer before they are used.

- **Loads:** RAGE9 formats (`.zft` vehicles and fragments, `.zdr` drawables, `.ztd` texture dictionaries, and the other `.z*` types).
- **Skipped with a warning:** GTA V formats (`.yft`, `.ydr`, `.ytd`, ...). They have to be converted to RAGE9 formats first; the converter is in development.
- A file that replaces one already registered needs a game restart on the player's side.
- `data_file` lines: vehicles named in a `VEHICLE_METADATA_FILE` (`vehicles.meta`) become known to the server. `/veh <model>` spawns them, `exports['americasm-compat-fivem']:GetDataVehicles()` lists them for menus, and `GetDisplayNameFromVehicleModel` returns their `gameName`. The other types (handling, carcols, carvariations, layouts, audio, weapons) are listed in the server log as not loaded yet: this RAGE9 build has no loader for them.
- `AddTextEntry` and `GetLabelText` work for labels your scripts add (as in `vehicle_names.lua` files).

Players can check that custom content loading works on their machine with F8 `streamproof`.

---

## ESX and QBCore

`americasm-compat-framework` is an opt-in bridge for scripts written against those frameworks. It covers the player object and the calls scripts use most:

- ESX: `getSharedObject`, `GetPlayerFromId`, `GetExtendedPlayers`, money and accounts, job, inventory items, metadata, `showNotification`, locales (`_U`, `Translate`).
- QBCore: `GetCoreObject`, `Functions.GetPlayer`, `PlayerData`, `Player.Functions` (money, job, duty, items, metadata), notifications, locales.

Player data is stored in the built-in database. Framework add-ons that keep their own tables in MySQL run through `americasm-mysql` (see [MySQL](#mysql)).

The bridge checks itself on start; run `exports["americasm-compat-framework"]:SelfTest()` from a server script to see the result.

---

## Not yet available

- MySQL features beyond the [limits](#mysql) above: `ALTER TABLE` changes other than adding columns, stored procedures, rollback.
- `data_file` game data other than vehicle names (handling, carcols, carvariations, layouts, audio, weapons, map data).
- GTA V model formats in `stream/` until the converter ships.
- Remote ped animation from client scripts; clothing on other peds from client scripts.
- JavaScript and C# server scripts (Lua 5.4 only).
