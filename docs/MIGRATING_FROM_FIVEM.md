# Migrating from FiveM to AmericasM

Start with a single resource on a private test server. Put the resource folder in `resources/` and enable it in your server configuration. When the server starts, it reads `fxmanifest.lua` and generates `resource.toml` if needed.

Compare your script with the [FiveM-style example](examples/fivem-style-resource/). Check [FiveM compatibility](FIVEM_READINESS.md) for missing functions or differences in behavior before moving a live server.

Each resource gets its own Lua 5.4 environment. Converted resources import the [`americasm-compat-fivem` adapter](../resources/americasm-compat-fivem/README.md) to provide familiar names such as `Citizen.Wait`.

---

## 1. Convert the manifest

Run `americasm-cli import-fivem <folder> --dry-run` to review the proposed manifest. Use `americasm-cli validate` with the resource path to check the file after conversion.

| FiveM (`fxmanifest.lua`) | AmericasM (`resource.toml`) | Notes |
|---|---|---|
| `fx_version 'cerulean'` | `api_version = 2` under `[resource]` | Enables capability gating, static imports, and Flat Industrial NUI checks. |
| `name`, `version`, `author` | `name`, `version`, `author` under `[resource]` | Directory name must match `resource.name`. |
| `dependency 'ox_lib'` | `dependencies = ["americasm-lib >= 2.0.0"]` | Semver-checked topological start order. |
| `shared_script '@ox_lib/init.lua'` | `[imports]` `shared = ["@americasm-lib/init.lua"]` | Statically inlined into your resource's isolated Lua 5.4 VM. |
| `shared_scripts`, `server_scripts`, `client_scripts` | `[scripts]` `shared`, `server`, `client` | Explicit relative file arrays. |
| `ui_page` + `files` | `[nui]` `page`, `layer`, `cursor_allowed`, `files` | Strict CSP audited; requires `[capabilities] nui = true`. |
| `server_exports` / `exports` | `[exports]` `server = [...]`, `client = [...]` | Typed metadata used by `americasm-api-docgen` and `exports["res"].fn(...)`. |

A shop with a browser interface might use this `resource.toml` file.

```toml
[resource]
api_version = 2
name = "my-rp-shop"
version = "1.0.0"
author = "Your Studio"
description = "Example migrated RP shop resource"
dependencies = ["americasm-lib >= 2.0.0"]

[capabilities]
nui = true
db = true

[imports]
shared = ["@americasm-lib/init.lua"]

[scripts]
shared = ["shared/config.lua"]
server = ["server/main.lua"]
client = ["client/main.lua"]

[nui]
page = "ui/index.html"
layer = "modal"
cursor_allowed = true
files = ["ui/index.html", "ui/style.css", "ui/app.js"]
```

---

## 2. Events and callbacks

Event payloads have a 64 KiB limit. Choose the function for the side where your script runs.

- `RegisterNetEvent(eventName, handler?)` (shared)
- `AddEventHandler(eventName, handler)` (shared)
- `TriggerEvent(eventName, ...)` (shared)
- `TriggerServerEvent(eventName, ...)` (client)
- `TriggerClientEvent(eventName, target, ...)` (server; `-1` broadcasts)

For a request that needs a reply, use `RegisterServerCallback`, `TriggerServerCallback` and `AwaitServerCallback`. The following example uses `lib.callback` from `@americasm-lib/init.lua`.

```lua
-- server/main.lua
lib.callback.register("shop:buy", function(src, itemId, qty)
    local ok, bal = RemovePlayerMoney(src, "cash", 250 * (qty or 1))
    return { ok = ok, balance = bal }
end)

-- client/main.lua (inside CreateThread or SetTimeout)
CreateThread(function()
    local res, ok = lib.callback.await("shop:buy", "water", 2)
    if ok and res and res.ok then
        ShowNotification("Purchased 2x water.")
    end
end)
```

---

## 3. State bags

Use `'global'`, `'player:<id>'` or `'entity:<net_id>'` to choose where to store a value. The runtime groups changes by tick and skips repeated values.

```lua
-- Native API
SetStateBag("global", "weather", "CLEAR", true)
local weather = GetStateBag("global", "weather")

local cookie = AddStateBagChangeHandler("weather", "global", function(bag, key, value)
    print(bag, key, value)
end)
RemoveStateBagChangeHandler(cookie)
```

- `GlobalState.weather` works natively on both server and client.
- If your script uses `Player(src).state`, `Entity(netId).state`, or `LocalPlayer.state`, import `americasm-compat-fivem` (see Section 7).

---

## 4. Database access and resource permissions

The built-in SQLite database uses write-ahead logging. You can try it without installing a MySQL server.

If you use `oxmysql`, `mysql-async` or `ghmattimysql`, the converter imports `@americasm-mysql/lib/MySQL.lua` and enables `db = true`. On first start, it imports the resource’s `.sql` files. Resources using this adapter share their tables. Review the [MySQL compatibility notes](FIVEM_READINESS.md#mysql) for supported queries.

For a new resource with `api_version = 2`, set `db = true` under `[capabilities]`. Use tables in the resource’s `res_<resource_name>__*` namespace and pass parameters with `?` placeholders.

```lua
-- server/main.lua (inside resource "my-rp-shop")
DbExecute([[
    CREATE TABLE IF NOT EXISTS res_my_rp_shop__stock (
        item_id TEXT PRIMARY KEY,
        qty INTEGER NOT NULL
    )
]])

local rows = DbQuery("SELECT item_id, qty FROM res_my_rp_shop__stock WHERE item_id = ?", { "water" })
```

These settings belong in `[capabilities]` in the version 2 manifest.

| Capability | Gates |
|---|---|
| `nui = true` | `SendNUIMessage`, `SetNuiFocus`, `RegisterNUICallback`, `[nui]` mounting |
| `db = true` | `DbQuery`, `DbExecute` (auto-scoped to `res_<name>__*`), and the MySQL-style API of `americasm-mysql` (shared `res_mysql__*` tables) |
| `entity_spawn = true` | `SpawnWorldProp`, `DeleteWorldProp`, `SpawnServerPed`, `DeleteServerPed` |
| `http = true` | `PerformHttpRequest` (also requires server `allow_http_resources` + `webhook_allowed_hosts`) |
| `ace_mutate = true` | `AddAce`, `RemoveAce`, `AddPrincipal`, `RemovePrincipal` (also requires `allow_ace_mutate_resources`) |

---

## 5. Player identity and ACE permissions

The server derives a player’s `cta:` ID from their Ed25519 public key. Use the ID in ACE permission rules.

```lua
local ctaId = GetPlayerIdentifier(source) -- "cta:<32-hex>"
if IsPlayerAceAllowed(source, "admin.menu") then
    -- authorized
end
```

To keep principals and rules after a restart, add them to `[ace]` in `server.toml`.

```toml
[ace]
principals = [
    "identifier.cta:<hex> -> group.admin",
    "group.admin -> group.mod",
]
rules = [
    "group.mod command.kick allow",
    "group.admin admin.* allow",
]
```

An explicit `deny` takes priority over `allow`. Rules that a resource adds with `AddAce` or `AddPrincipal` expire when that resource stops or restarts.

---

## 6. Browser interface rules

Run `americasm-cli validate` on your resource folder to check its interface. WebView2 also applies the content security policy at runtime.

1. Keep scripts in local files. Avoid inline `<script>` blocks, inline handlers such as `onclick=`, `eval()`, `new Function()` and external CDNs.
2. You can style your own resources freely. The flat style check applies to bundled `americasm-*` resources. They use solid surfaces and 1 px borders, without gradients or glow effects.
3. When a resource stops or crashes, the client releases focus acquired with `SetNuiFocus(true, true)`. Players can also press `Shift+Esc`.
4. **FiveM-style callbacks:** ``fetch(`https://${GetParentResourceName()}/cb`)``, `"https://" + GetParentResourceName()` and `https://<your-resource>/cb` are allowed. Add `<script src="https://americasm-nui.local/americasm-compat-fivem/nui/fivem-nui.js"></script>` as the first script on the page so they reach `RegisterNUICallback`. Requests to any other host are refused.

Check the resource before you deploy it.

```powershell
americasm-cli validate ./resources/my-rp-shop
```

---

## 7. Enable `americasm-compat-fivem`

For a hand-written manifest, you can import the adapter in `resources/americasm-compat-fivem` and move one script at a time.

1. Enable the adapter in `server.toml`.

```toml
[resources]
enabled_resources = [
    "americasm-lib",
    "americasm-compat-fivem",
    "my-rp-shop",
]
```

2. Import it in your resource’s `resource.toml`.

```toml
[resource]
dependencies = ["americasm-compat-fivem >= 3.0.0"]

[imports]
shared = ["@americasm-compat-fivem/shared/compat.lua"]
```

3. Use the `Compat` namespace directly, or opt into non-destructive global aliases:

```lua
-- Non-destructive: only fills nil globals, never overwrites native AmericasM bindings
Compat.InstallGlobals()

Citizen.CreateThread(function()
    Citizen.Wait(500)
    local ped = GetPlayerPed(-1)
    local weather = GlobalState.weather
    print("Ped handle:", ped, "Weather:", weather)
end)
```

Available `Compat` helpers include `Compat.RegisterCommand`, `Compat.CreateThread`, `Compat.Wait`, `Compat.SetTimeout`, `Compat.GetPlayers`, `Compat.GetPlayerIdentifier`, `Compat.GetPlayerPed`, `Compat.IsAceAllowed`, `Compat.GlobalState`, `Compat.PlayerState`, `Compat.LocalPlayerState`, `Compat.SafeExport`, `Compat.GetHashKey`, `Compat.TaskPlayAnim`, `Compat.ClearPedTasks`, `Compat.TriggerLatentClientEvent` / `Compat.TriggerLatentServerEvent`, and `Compat.Callback`.

`RequestModel`, `HasModelLoaded`, `RequestAnimDict` and `HasAnimDictLoaded` are installed as ready-at-once: models and animations stream in when they are used, so loops that wait on them carry on immediately.

## 8. ESX and QBCore scripts

Enable `americasm-compat-framework` in `server.toml`. Resources whose manifests depend on `es_extended` or `qb-core`, or whose scripts call `exports['es_extended']:getSharedObject()` / `exports['qb-core']:GetCoreObject()`, import the bridge automatically. See the ESX and QBCore section of [FIVEM_READINESS.md](FIVEM_READINESS.md#esx-and-qbcore) for what it covers.
