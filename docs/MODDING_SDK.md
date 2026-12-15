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

---

## 5. Run server JavaScript with Node.js (opt-in)

By default, JavaScript resources run in the built-in sandboxed JavaScript runtime. A server owner can instead run a resource's server JavaScript on real Node.js 22 or newer, with npm packages and Node's own modules (`fs`, `http`, `crypto`, `fetch`, and so on).

**Warning:** Node.js is not sandboxed. A Node resource can read and write any file, reach any address and start programs as the server's user. The Lua watchdog cannot stop it. Turn it on only for resources you trust.

Turn it on per resource in `server.toml`:

```toml
[capabilities]
allow_node_resources = ["my-node-mode"]
node_path = ""          # empty = "node" on the PATH
```

List `.js`, `.mjs` or `.cjs` files among the server (or shared) scripts. A resource can mix Lua and JavaScript. Both share one set of events, exports and natives:

```toml
[resource]
name = "my-node-mode"
version = "0.1.0"
runtime = "node"        # optional; "js" resources in allow_node_resources run on Node too

[scripts]
server = ["server/main.lua", "server/main.js"]
client = ["client/main.lua"]   # clients run Lua only
```

The script API follows FiveM's server JavaScript:

```js
const { randomUUID } = require('crypto');   // Node modules and npm packages work

onNet('shop:buy', (item) => {
  const player = source;
  console.log(`${GetPlayerName(player)} bought ${item}`);
  emitNet('shop:bought', player, item, randomUUID());
});

on('playerDropped', (reason) => console.log(`left: ${reason}`));
exports('price', (item) => 100);              // Lua: exports['my-node-mode']:price(item)
const balance = exports.bank.balance(1);      // another resource's export
RegisterCommand('hello', (src, args) => emitNet('chat:addMessage', src, { args: ['hi'] }), false);
setTick(async () => { await Wait(1000); });
```

- `on`/`AddEventHandler`, `onNet`/`RegisterNetEvent`, `emit`/`TriggerEvent`, `emitNet`/`TriggerClientEvent`, `exports`, `setTick`/`clearTick`, `Wait`/`Delay` and the global `source` work as in FiveM. Every other server function from the [Lua API](./AMERICASM_LUA_API.md) is a global with the same name (`GetPlayerName`, `DropPlayer`, `PerformHttpRequest`, ...). A Lua function with several results gives an array.
- npm: put a `package.json` in the resource folder. On first start the server runs `npm ci` (or `npm install`) with `--omit=dev` if `node_modules` is missing. `require` resolves from the resource folder.
- Each Node resource runs in its own `node` process, which stops when the resource stops. Files in one resource share one global scope, as in FiveM. `.mjs` files load as ES modules.
- `console.log` writes to the server console with the resource name. Uncaught errors are logged and do not stop the server.
- Calls into the server from a timer, an HTTP reply or a promise are answered on the resource's next tick, so a burst of calls costs one tick. Calls inside an event handler or export are answered at once.
- To use `exports.oxmysql` from JavaScript, add `server = ["@americasm-mysql/lib/MySQL.lua"]` under `[imports]` and `db = true` under `[capabilities]`, then use the callback forms (`exports.oxmysql.query(sql, params, cb)`).
- Only the resource's script files are checked against the manifest's hashes. Node loads the rest (npm packages, files it `require`s) from disk as they are.
