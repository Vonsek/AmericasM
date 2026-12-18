# AmericasM SDK types

Editor types for AmericasM resources, generated from the engine itself by
`tools/gen-api.sh` (so they match the server and client you run):

| File | What it covers |
|---|---|
| `americasm.d.ts` | TypeScript declarations: every scripting function, every resource export (`exports["name"].Fn`) and typed handlers for the built-in events (`AddEventHandler("playerDropped", (src, reason) => ...)`). |
| `americasm_natives.lua` | LuaLS stubs for the same functions, exports and events. |
| `americasm_named_natives.lua` | LuaLS stubs for the 2,100+ named game natives that converted FiveM resources get on clients (from americasm-compat-fivem). |
| `AGENTS.md` | Rules for AI coding assistants that work with these files (look names up, check the side and the maturity, ask for the least permission). See [docs/AI_AGENTS.md](../docs/AI_AGENTS.md). |
| `cta_natives.lua` | Old name of `americasm_natives.lua`, kept for existing setups. |
| `typescript/` | Types for TypeScript scripts that the server compiles to Lua, one file per side. |

## TypeScript

`typescript/` holds the types for resource scripts written in TypeScript, which the server
compiles to Lua (see [docs/MODDING_SDK.md](../docs/MODDING_SDK.md#6-typescript)): one file per
side (`shared.d.ts`, `server.d.ts`, `client.d.ts`), the compatibility functions and named game
natives (`*-compat.d.ts`), `lib.d.ts`, `mysql.d.ts`, and `lua.d.ts` for `LuaMultiReturn` and the
other Lua language types. You do not reference them yourself: the server and
`americasm-cli new <name> --template ts` copy them into the resource with a `tsconfig.json`.

`americasm.d.ts` describes the same functions for JavaScript (the built-in JavaScript runtime and
Node). Inside this repository, reference it directly:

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
