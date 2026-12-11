# Migrating from FiveM to AmericasM

AmericasM runs an isolated **Lua 5.4** sandbox per resource with declarative TOML manifests (`resource.toml`), Ed25519 cryptographic player identities (`cta:<hex>`), built-in coroutine RPC, SQLite WAL persistence, and strict Flat Industrial NUI security.

This guide maps common FiveM patterns (for any game mode: freeroam, racing, minigames or roleplay) to AmericasM primitives and shows how to enable the opt-in [`americasm-compat-fivem`](../resources/americasm-compat-fivem/README.md) adapter.

Most resources need no manual conversion: drop the folder into `resources/` and the server reads its `fxmanifest.lua` on start. [FIVEM_READINESS.md](FIVEM_READINESS.md) lists what works, what is partial and what is missing, and [examples/fivem-style-resource](examples/fivem-style-resource/) is a small resource written the FiveM way that runs unchanged.

---

## 1. Manifest Mapping (`fxmanifest.lua` -> `resource.toml`)

AmericasM replaces executable Lua manifests with a static, validated `resource.toml` file checked at load time and by `americasm-cli validate`.

| FiveM (`fxmanifest.lua`) | AmericasM (`resource.toml`) | Notes |
|---|---|---|
| `fx_version 'cerulean'` | `api_version = 2` under `[resource]` | Enables capability gating, static imports, and Flat Industrial NUI checks. |
| `name`, `version`, `author` | `name`, `version`, `author` under `[resource]` | Directory name must match `resource.name`. |
| `dependency 'ox_lib'` | `dependencies = ["americasm-lib >= 2.0.0"]` | Semver-checked topological start order. |
| `shared_script '@ox_lib/init.lua'` | `[imports]` `shared = ["@americasm-lib/init.lua"]` | Statically inlined into your resource's isolated Lua 5.4 VM. |
| `shared_scripts`, `server_scripts`, `client_scripts` | `[scripts]` `shared`, `server`, `client` | Explicit relative file arrays. |
| `ui_page` + `files` | `[nui]` `page`, `layer`, `cursor_allowed`, `files` | Strict CSP audited; requires `[capabilities] nui = true`. |
| `server_exports` / `exports` | `[exports]` `server = [...]`, `client = [...]` | Typed metadata used by `americasm-api-docgen` and `exports["res"].fn(...)`. |

Example `resource.toml`:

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

## 2. Networking & RPC Callbacks

Core event primitives share familiar signatures with bounded 64 KiB payload limits:

- `RegisterNetEvent(eventName, handler?)` (shared)
- `AddEventHandler(eventName, handler)` (shared)
- `TriggerEvent(eventName, ...)` (shared)
- `TriggerServerEvent(eventName, ...)` (client)
- `TriggerClientEvent(eventName, target, ...)` (server; `-1` broadcasts)

For request/response RPC, use native coroutine callbacks (`RegisterServerCallback`, `TriggerServerCallback`, `AwaitServerCallback`) or `lib.callback` from `@americasm-lib/init.lua`:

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

## 3. State Bags

AmericasM provides coalesced, deduplicated State Bags across `'global'`, `'player:<id>'`, and `'entity:<net_id>'`:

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

## 4. SQLite WAL Persistence & Capabilities

AmericasM bundles a zero-config, off-tick **SQLite WAL** engine. There is no MySQL server to set up.

**Existing MySQL code:** resources written for `oxmysql`, `mysql-async` or `ghmattimysql` keep working. The converter loads `@americasm-mysql/lib/MySQL.lua` into them, turns on `db = true` and imports the `.sql` files they ship on the first start. Their tables are shared between all such resources, as on FiveM. See [MySQL in FIVEM_READINESS.md](FIVEM_READINESS.md#mysql) for what is covered.

**New code:** `api_version = 2` resources can also declare `[capabilities] db = true` and query their own isolated `res_<resource_name>__*` table namespace using positional `?` parameters:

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

Key `api_version = 2` capabilities in `resource.toml`:

| Capability | Gates |
|---|---|
| `nui = true` | `SendNUIMessage`, `SetNuiFocus`, `RegisterNUICallback`, `[nui]` mounting |
| `db = true` | `DbQuery`, `DbExecute` (auto-scoped to `res_<name>__*`), and the MySQL-style API of `americasm-mysql` (shared `res_mysql__*` tables) |
| `entity_spawn = true` | `SpawnWorldProp`, `DeleteWorldProp`, `SpawnServerPed`, `DeleteServerPed` |
| `http = true` | `PerformHttpRequest` (also requires server `allow_http_resources` + `webhook_allowed_hosts`) |
| `ace_mutate = true` | `AddAce`, `RemoveAce`, `AddPrincipal`, `RemovePrincipal` (also requires `allow_ace_mutate_resources`) |

---

## 5. ACE Permissions & Cryptographic Identities

AmericasM replaces spoofable license/Steam strings with verified **Ed25519** identities (`cta:<hex>`):

```lua
local ctaId = GetPlayerIdentifier(source) -- "cta:<64-hex>"
if IsPlayerAceAllowed(source, "admin.menu") then
    -- authorized
end
```

Persistent principals and rules live in `server.toml` under `[ace]`:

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

Explicit `deny` rules always take precedence over `allow`, and ephemeral rules added by a resource via `AddAce` / `AddPrincipal` are automatically revoked when that resource stops or restarts.

---

## 6. NUI Security Rules and Styling

Every `api_version = 2` NUI bundle is statically audited by `americasm-cli validate` and enforced at runtime inside WebView2. The security rules apply to every resource; the styling rule applies only to AmericasM's own `americasm-*` resources:

1. **Strict Content Security Policy:** No inline `<script>` blocks, no inline event handlers (`onclick=...`), no `eval()` / `new Function()`, and no external CDN loads (`script-src 'self'`).
2. **Styling:** your resources may use any style, gradients and glows included, and the validator says nothing about it. AmericasM's own resources (`americasm-*`) keep the flat house style (solid surfaces, `1px` borders, no gradients or glow halos), and the validator fails them otherwise.
3. **Focus Safety:** `SetNuiFocus(true, true)` is automatically released if the resource stops or crashes, and `Shift+Esc` always releases focus unconditionally.
4. **FiveM-style callbacks:** ``fetch(`https://${GetParentResourceName()}/cb`)``, `"https://" + GetParentResourceName()` and `https://<your-resource>/cb` are allowed. Add `<script src="https://americasm-nui.local/americasm-compat-fivem/nui/fivem-nui.js"></script>` as the first script on the page so they reach `RegisterNUICallback`. Requests to any other host are refused.

Run the validator before deploying:

```powershell
americasm-cli validate ./resources/my-rp-shop
```

---

## 7. Enabling `americasm-compat-fivem`

For teams porting existing Lua scripts incrementally, AmericasM ships an **opt-in**, 100% clean-room compatibility adapter in `resources/americasm-compat-fivem`.

1. Enable it in `server.toml`:

```toml
[resources]
enabled_resources = [
    "americasm-lib",
    "americasm-compat-fivem",
    "my-rp-shop",
]
```

2. Import it into your resource's `resource.toml`:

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
