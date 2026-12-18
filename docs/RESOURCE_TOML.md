# resource.toml reference

Every resource folder has a `resource.toml`. This page lists every section and key. For a first
walkthrough see [MODDING_SDK.md](./MODDING_SDK.md); coming from FiveM, see
[MIGRATING_FROM_FIVEM.md](./MIGRATING_FROM_FIVEM.md). Run `americasm-cli validate <folder>` to
check a manifest. A key the reader doesn't know is ignored, so check the spelling.

A complete example:

```toml
[resource]
api_version = 2
name = "my-shop"                      # must match the folder name
version = "1.0.0"
author = "You"
description = "A shop with a NUI menu."
dependencies = ["americasm-lib >= 2.0.0"]

[capabilities]
nui = true
db = true

[imports]
shared = ["@americasm-lib/init.lua"]

[scripts]
shared = ["shared/**/*.lua"]
server = ["server/main.lua", "server/**/*.lua"]
client = ["client/**/*.lua"]
ignore = ["**/*.test.lua"]

[nui]
page = "ui/index.html"
files = ["ui/**/*.{html,css,js}"]

[stream]
dirs = ["stream"]
```

## `[resource]`

| Key | Type | Meaning |
|---|---|---|
| `api_version` | number | `1` (default) or `2`. Version 2 turns on `[capabilities]` checks, semver versions and static imports. New resources should say `2`. |
| `name` | string | Resource name. Must match the folder name. |
| `version` | string | Semver such as `1.2.0`. Required for `api_version = 2`. |
| `author`, `description` | string | Shown in tools and the panel. |
| `provides` | string array | Other names this resource answers to (an alias, so `dependencies` on the old name still resolve). |
| `dependencies` | string array | Resources that must start first, optionally with a version: `"americasm-lib >= 2.0.0"`. Entries that start with `/` are platform requirements: `"/server:4.0.0"` (minimum server version) or `"/titleBuild:3258"`. |

`loadscreen`, `loadscreen_manual_shutdown` and `callback_strict_mode` also work here, as aliases
of the `[nui]` keys.

## `[capabilities]`

Only checked for `api_version = 2`. A capability is **off unless you set it to `true`**; a
resource calling a function it didn't declare gets an error. Version 1 resources have all of
them on.

| Key | Allows |
|---|---|
| `db` | Database functions (the SQL layer, `MySQL`). |
| `http` | Outgoing HTTP requests. |
| `nui` | NUI pages and messages. |
| `stream` | Streaming custom assets (`[stream]`). |
| `entity_spawn` | Creating server-side entities. |
| `routing_buckets` | Routing buckets (instances). |
| `ace_mutate` | Changing permissions at runtime. |
| `audio` | Game volume, mute and resource sound playback. |
| `ped_damage` | Health, damage and death of the resource's own server peds. |
| `kvp_shared` | Other resources may read this resource's key-value data, read-only. Off by default (even for `api_version = 1`). |

## `[imports]`

```toml
[resource]
dependencies = ["americasm-lib"]      # the import must be declared here first

[imports]
shared = ["@americasm-lib/init.lua"]  # also: server = [...], client = [...]
```

An import is `"@<resource>/<path>"`. The file is inlined into your own resource's Lua when it
loads (FiveM's `shared_script '@ox_lib/init.lua'`). Rules: the resource must be listed in
`dependencies`, you can't import from yourself, and a client list can't import a server file.

**Do all resources import `americasm-lib/init.lua`? No, it's optional.** Only import it when
your scripts use the `lib.*` helpers (callbacks, zones, menus, notify, progress bars, input
dialogs, markers and so on). A resource that doesn't call `lib` needs neither the import nor the
dependency. Our bundled resources import it because they use those helpers.

## `[scripts]`

```toml
[scripts]
shared = ["shared/config.lua"]
server = ["server/main.lua"]
client = ["client/main.lua"]
ignore = []                           # optional, see below
```

`shared` runs on server and client, `server` on the server only (never sent to players),
`client` on the client. Files run in the order of the list. `.ts` and `.tsx` files work too.

### Globs

Any entry in `shared`, `server`, `client`, `[nui].files` and `[stream].assets` may be a glob.
Globs are expanded **every time resources are loaded**, so a new file is picked up on the next
`refresh`; you don't edit the manifest.

| Pattern | Matches |
|---|---|
| `*` | any characters inside one folder level (`server/*.lua`) |
| `?` | one character |
| `**` | any number of folders, also none (`server/**/*.lua` matches `server/main.lua`) |
| `{a,b}` | either alternative (`shared/**/*.{lua,json}`, `server/{core,jobs}/**/*.lua`) |
| `[` `]` | plain characters, so `[core]/main.lua` works without escaping |

- Matching ignores upper/lower case.
- Order: entries keep the order of your list. Files matched by one glob are sorted by path. A
  file matched twice loads once. To run a file first, list it by name before the glob.
- `.git`, `node_modules`, `resource.toml`, `fxmanifest.lua` and `*.sig.json` are never matched.
- A glob that matches nothing prints a warning when the resource loads.
- Patterns can't leave the resource folder (`..`, absolute paths and symlinks are refused).
- `ignore` lists globs that remove files from the `shared`, `server` and `client` globs
  (`ignore = ["**/*.test.lua", "server/dev/**"]`). It doesn't remove a file you listed by name
  and doesn't apply to NUI or stream lists.
- A file can't be in two lists of different kinds (for example server and client).

## `[nui]`

Needs `[capabilities] nui = true`.

| Key | Meaning |
|---|---|
| `page` | The HTML page, for example `"ui/index.html"`. It is added to `files` for you. |
| `files` | Every file the page uses (HTML, CSS, JS, images, fonts). Globs allowed: `["ui/**/*"]`. Files are hash-checked and served under `https://americasm-nui.local/<resource>/<path>`. |
| `layer` | `"hud"`, `"chat"`, `"modal"` or `"loading"`. Decides what sits on top of what. |
| `cursor_allowed` | `true` lets the page take the mouse cursor. |
| `privacy` | `"safe"`, `"sensitive"` or `"unclassified"` (default). Streamer Mode hides unclassified and sensitive pages unless the player opts in. |
| `lazy` | `true` loads the page on first use instead of at start. |
| `loadscreen` | A page used as the loading screen. |
| `loadscreen_manual_shutdown` | `true` keeps the loading screen until the script shuts it down. |
| `callback_strict_mode` | Default on: only this resource's own pages may call its NUI callbacks. Set `false` to allow other resources' pages. Also accepts `nui_callback_strict_mode` (and top-level or `[resource]`). |

The page rules (strict content security policy) are in [MODDING_SDK.md](./MODDING_SDK.md).

## `[hud]`

Movable HUD widgets that players can arrange. At most 32 per resource.

```toml
[hud]
widgets = [
  { id = "speedo", label = "Speedometer", anchor = "bottom-right", width = 220, height = 90, min_width = 120, min_height = 60, collapse_policy = "collapse-on-pause", priority = 5, allow_hide = true },
]
```

`anchor` is one of `top-left`, `top-center`, `top-right`, `middle-left`, `center`,
`middle-right`, `bottom-left`, `bottom-center`, `bottom-right`. `collapse_policy` is one of
`never` (default), `collapse-on-pause`, `collapse-on-creator`, `collapse-on-low-space`, or
`auto-hide-when-idle`. `width`/`height` are aliases for `default_width`/`default_height`. Widget
ids must be unique.

## `[stream]`

Needs `[capabilities] stream = true`. Custom game assets sent to players.

```toml
[stream]
assets = ["stream/custom_car.yft", "stream/custom_car.ytd"]   # globs allowed: "stream/*"
dirs = ["stream"]                                             # every file under these folders
```

`dirs` is FiveM's `stream/` folder convention: all files under the folder are streamed
(skipping source files and anything starting with `.`), and new files need only a `refresh`.

## `[exports]`

Typed documentation for the functions you export, used by editors, TypeScript and
`americasm-api-docgen`.

```toml
[exports]
server = [
  { name = "balance", params = ["account: number"], returns = "number", description = "Current balance." },
]
client = []
shared = [
  { name = "formatMoney", params = ["amount: number"], returns = "string", description = "Money as text." },
]
```

`name` is required; `returns` defaults to `any`. `shared` is for exports a shared script
registers: each side runs its own copy of a shared script, so the export can be called on the
server and on the client alike (each side calls its own copy). Editors and TypeScript list it on
both sides; `americasm-api.json` keeps it under `shared`.

Only an export that one shared script registers is `shared`: it has one signature, which holds on
both sides. If the server and the client register an export with the same name in their own
scripts, list it under `server` and under `client`, each with its own signature (for example
`Notify` takes `text` on the client and `target, message` on the server). In `americasm-api.json`
(`sdk.json`) each export has a `scope` (`server`, `client` or `shared`); a server or client export
whose name the other side also has carries that side's signature as `otherSide`, with
`sameSignature` telling whether the two are equal.

## `[typescript]`

All keys optional.

| Key | Meaning |
|---|---|
| `check` | `"warn"` (default), `"error"` (refuse to start) or `"off"`: what happens on type errors. |
| `strict` | TypeScript's strict option, default `true`. |
| `jsx_factory` | Function a `.tsx` element calls, default `"h"`. |

## `[events]`

Optional typed network events with payload checks before any handler runs. Syntax and field
types are in [TYPED_EVENTS_AND_SCHEDULER.md](./TYPED_EVENTS_AND_SCHEDULER.md).
