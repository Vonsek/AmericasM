# Modding and scripting with AmericasM

A resource is a folder under `resources/`. Each one has its own manifest and Lua environment. You can change a script and restart that resource while players stay connected.

- Look up function signatures and examples in the [Lua 5.4 reference](./AMERICASM_LUA_API.md).
- For editor suggestions, add `sdk/` to `Lua.workspace.library` in VS Code or Neovim. The [LuaLS definitions](../sdk/americasm_natives.lua) live there.
- See the [freeroam template](../resources/americasm-freeroam-template/) for a working resource.

---

## 1. Create a manifest

Save the following as `resources/my-gamemode/resource.toml`. Change the file names to match your resource. Paths must stay inside the resource folder. The loader rejects `..`, drive letters, absolute paths and symlinks to external files.

```toml
[resource]
name = "my-gamemode"
version = "0.1.0"
author = "You"
dependencies = ["americasm-freeroam-template"]

[scripts]
shared = ["shared/config.lua"]
server = ["server/main.lua"]    # Runs on the server only
client = ["client/main.lua"]

[nui]
page = "ui/index.html"
files = ["ui/index.html", "ui/style.css", "ui/app.js"]

[stream]
assets = ["stream/custom_car.zft", "stream/custom_car.ztd"]
```

Run these commands in the server console. After editing a file, repeat the last command.
```text
refresh
ensure my-gamemode
restart my-gamemode   # Notify connected players of the changes
```

---

## 2. Run a Lua script

Each resource runs in its own Lua 5.4 VM. These are the defaults in `crates/americasm-script-lua`.
- The sandbox accepts Lua source text. It removes `io`, `package`, `debug`, `dofile`, `loadfile`, `load`, `require`, `collectgarbage`, `os.execute`, `os.remove`, `os.getenv` and `os.exit`. You can still call `os.time()` and `os.clock()`.
- The default memory limit is 16 MiB per VM. The CPU watchdog warns at 0.5 ms per tick and interrupts a script when it detects that the script has exceeded 2 ms. Lua uses generational garbage collection with a 16 KiB step per tick.
- Use `RegisterNetEvent` and `AddEventHandler` to listen for events. Send events locally with `TriggerEvent`, to the server with `TriggerServerEvent` or to a client with `TriggerClientEvent`.
- Keep values a client sends to the server small: under about 16 KiB in total. The server accepts at most 12 events a second from each client (24 at once), so the client sends script events at most 8 a second and queues the rest. A larger value split into parts still arrives in order, but slowly (1 MiB takes about 3 minutes), and F8 says so. For large data, keep it on the server and let the client send only small requests or changes.
- To share a function, register it with `exports("fn", fn)`. Another resource can call it with `exports["other_res"]:fn(...)`.
- For commands and controls, see `RegisterCommand` and `RegisterKeyMapping`. To share values, use `GlobalState.key`, `GetStateBag` or `SetStateBag`. The runtime combines changes each tick and skips unchanged values.
- The API reference also covers `GetPlayersCount`, `GetPlayerCoords`, `GetShopZones` and `OnTick`.

---

## 3. Add a WebView2 interface

Put HTML, stylesheets and scripts in the manifest’s `[nui]` file list. The client checks the files against their BLAKE3 hashes and serves them under `https://americasm-nui.local/<resource>/<rel_path>`. The content security policy starts with these directives.

```text
  default-src 'none'; script-src https://americasm-nui.local; style-src https://americasm-nui.local; ...
```

Keep JavaScript in separate files. The policy blocks inline scripts, `onclick=` handlers, `eval()` and external URLs. Display text from other players with `textContent`.

Resource pages run in an `<iframe sandbox="allow-scripts allow-forms">` with an opaque origin. The page has no access to cookies, IndexedDB, `localStorage` or the contents of other frames. Use relative URLs for fonts and other assets.

Send callbacks with `parent.postMessage({ callback, reqId, payload }, "https://americasm-nui.local")`. Check `event.source === window.parent` before handling a reply.

WebView2 renders on a separate DirectComposition surface. Under Proton or Wine, the client can draw some interface elements itself if WebView2 is unavailable. Test custom menus on the platform you plan to use.

---

## 4. Stream custom content

The client downloads resources over HTTP and stores them by BLAKE3 hash in `data-mp\resource-cache\<blake3>`. The cache drops the least recently used files first. The `high` and `standard` profiles have suggested budgets of 512 MiB and 192 MiB respectively.
- Use game-compatible files for vehicles (`.zft`, `.zvr`), clothing (`.zdd`, `.zmt`, `.zld`), maps (`.zmap`, `.ztyp`, `.zbn`, `.znv`, `.zdr`), textures (`.ztd`, `.ttpf`) and audio (`.awc`, `.rel`, `.oac`). The packager recognizes older formats such as `.yft` and `.ytd`, but the client skips them until you convert them.
- Leave custom shaders and binaries out of the bundle. The loader rejects `.fxc`, `.cso`, `.dxil`, `.hlsl`, `.pso`, `.spv`, `.dll` and `.exe`.
