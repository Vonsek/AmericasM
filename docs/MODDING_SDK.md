# CTA Modding & Scripting SDK (`resources/`)

Build resource-based multiplayer scripts in sandboxed **Lua 5.4** with hot-reload, BLAKE3-verified asset delivery, strict-CSP WebView2 NUI, and PSO-safe VFS custom streaming.

- **Auto-generated Lua 5.4 API Reference:** [CTA_LUA_API.md](./CTA_LUA_API.md)
- **LuaLS IDE Autocomplete Stubs:** [`sdk/cta_natives.lua`](../sdk/cta_natives.lua) (add `sdk/` to `Lua.workspace.library` in VS Code / Neovim)
- **Starter Template:** [`resources/americasm-freeroam-template/`](../resources/americasm-freeroam-template/)

---

## 1. Resource Manifest (`resource.toml`)

Place each resource in `resources/<name>/resource.toml`. All paths MUST be relative inside the resource directory (`..`, drive letters, absolute paths, and external symlinks are rejected).

```toml
[resource]
name = "my-gamemode"
version = "0.1.0"
author = "You"
dependencies = ["americasm-freeroam-template"]

[scripts]
shared = ["shared/config.lua"]
server = ["server/main.lua"]    # NEVER exposed to client downloads!
client = ["client/main.lua"]

[nui]
page = "ui/index.html"
files = ["ui/index.html", "ui/style.css", "ui/app.js"]

[stream]
assets = ["stream/custom_car.yft", "stream/custom_car.ytd"]
```

Start or hot-reload without disconnecting players:
```text
refresh
ensure my-gamemode
restart my-gamemode   # computes BLAKE3 ManifestDiff & notifies clients
```

---

## 2. Sandboxed Lua 5.4 Runtime (`crates/americasm-script-lua`)

Each resource runs in its **own isolated Lua 5.4 VM**:
- **Security Sandbox:** `io`, `package`, `debug`, `dofile`, `loadfile`, `load`, `require`, `collectgarbage`, and `os.execute`/`os.remove`/`os.getenv`/`os.exit` are stripped. Chunks load strictly in text mode (`ChunkMode::Text`, zero binary bytecode). Safe `os.time()` & `os.clock()` remain available.
- **Anti-Lag Isolation:** 16 MiB per-VM memory cap, Lua 5.4 generational GC + bounded 16 KiB incremental step per tick, and a `LUA_MASKCOUNT` watchdog (`0.5 ms` warning / `2.0 ms` hard abort) so a runaway loop in one resource can never stall the server or other resources.
- **Core Bindings:** `RegisterNetEvent`, `AddEventHandler`, `TriggerEvent`, `TriggerServerEvent`, `TriggerClientEvent`, `exports("fn", fn)` / `exports["other_res"]:fn(...)`, `RegisterCommand`, `RegisterKeyMapping`, `GlobalState.key` / `GetStateBag` / `SetStateBag` (1×/tick coalesced with equality deduplication), `GetPlayersCount`, `GetPlayerCoords`, `GetShopZones`, `OnTick`.

---

## 3. WebView2 NUI (`crates/americasm-nui` & `resources/americasm-core-ui/`)

- **Virtual Host & Strict CSP:** NUI pages are served ONLY from `https://americasm-nui.local/<resource>/<rel_path>` (`FileKind::NuiFile` ONLY, BLAKE3-verified) with:
  ```text
  default-src 'none'; script-src https://americasm-nui.local; style-src https://americasm-nui.local; ...
  ```
  Inline `<script>` blocks, `onclick=` handlers, `eval()`, and external `http(s)://` URLs are rejected. Always render untrusted strings via `textContent` (never `innerHTML`).
- **Sandboxed Frames:** each resource page runs in `<iframe sandbox="allow-scripts allow-forms">` with an opaque origin: no `localStorage`, IndexedDB or cookies, and no access to the parent or sibling frames. Send callbacks with `parent.postMessage({ callback, reqId, payload }, "https://americasm-nui.local")` and accept messages only when `event.source === window.parent`. Load fonts and other assets by relative URL.
- **Zero Render Overhead:** WebView2 DirectComposition renders on its own GPU compositor surface (`0 ms` render-thread cost) and suspends when hidden; falls back cleanly to headless/F10 if WebView2 is absent.

---

## 4. PSO-Safe Custom Content Streaming (`crates/americasm-vfs`)

- Streamed assets download over the BLAKE3 HTTP endpoint into `data-mp\resource-cache\<blake3>` (LRU-capped at **512 MiB** `high` / **192 MiB** `standard`). Original host application files are never modified.
- Allowed asset extensions: Vehicles (`.yft`, `.yvr`), Clothing (`.ydd`, `.ymt`, `.yld`), Maps (`.ymap`, `.ytyp`, `.ybn`, `.ynv`, `.ydr`), Textures (`.ytd`), Audio (`.awc`, `.rel`, `.oac`).
- **PSO Cache Protection:** Custom shaders/binaries (`.fxc`, `.cso`, `.dxil`, `.hlsl`, `.pso`, `.spv`, `.dll`, `.exe`) are strictly forbidden so host PSO caches remain untouched.
