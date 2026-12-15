# AmericasM SDK types

Editor types for AmericasM resources, generated from the engine itself by
`tools/gen-api.sh` (so they match the server and client you run):

| File | What it covers |
|---|---|
| `americasm.d.ts` | TypeScript declarations: every scripting function, every resource export (`exports["name"].Fn`) and typed handlers for the built-in events (`AddEventHandler("playerDropped", (src, reason) => ...)`). |
| `americasm_natives.lua` | LuaLS stubs for the same functions, exports and events. |
| `americasm_named_natives.lua` | LuaLS stubs for the 2,100+ named game natives that converted FiveM resources get on clients (from americasm-compat-fivem). |
| `cta_natives.lua` | Old name of `americasm_natives.lua`, kept for existing setups. |

## TypeScript

Inside this repository, reference the file directly (resources made with
`americasm-cli new <name> --template ts` already do):

```ts
/// <reference path="../../sdk/americasm.d.ts" />
```

As a package (`npm i -D @americasm/types` once it is published, or `npm i -D <path to sdk>`),
add it to `tsconfig.json`:

```json
{ "compilerOptions": { "types": ["@americasm/types"] } }
```

## Lua (LuaLS / sumneko)

Install the AmericasM VS Code extension (`editors/vscode-americasm`): it points LuaLS at its
bundled copy of these stubs in any folder with a `resource.toml` or `fxmanifest.lua`.
Without it, add this folder to `.luarc.json`:

```json
{ "runtime.version": "Lua 5.4", "workspace.library": ["path/to/sdk"] }
```

## Updating

Never edit these files by hand. Run `tools/gen-api.sh`; CI can run `tools/gen-api.sh --check`
to fail when they are out of date.
