# AmericasM for VS Code

Completion, types and checks for AmericasM resources in Lua and TypeScript.

## Features

- **Lua completion and types** for every scripting function, every resource export
  (`exports["name"].Fn`), the built-in events and the 2,100+ named game natives that converted
  FiveM resources get on clients. Opening a folder with a `resource.toml` or `fxmanifest.lua`
  points the Lua language server ([sumneko.lua](https://marketplace.visualstudio.com/items?itemName=sumneko.lua))
  at the bundled stubs. Turn this off with `americasm.autoSetupLua`, or run
  **AmericasM: Set up Lua completion in this workspace** by hand.
- **Typed events:** `AddEventHandler("playerDropped", function(src, reason) ... end)` knows
  `src` is an integer and `reason` a string. The same goes for TypeScript.
- **TypeScript:** right-click a resource folder and pick **AmericasM: Add TypeScript types to a
  resource** to drop `types/americasm.d.ts` into it. The same file ships as the npm package in
  [`sdk/`](../../sdk/README.md).
- **`resource.toml` validation** (with Even Better TOML) and snippets for events, callbacks,
  zones, threads, exports and ACE checks.

## Build

The types come from `sdk/` at the repository root, which `tools/gen-api.sh` generates from the
engine. To build the `.vsix`:

```sh
cd editors/vscode-americasm
npm install
npm run package        # writes vscode-americasm.vsix
code --install-extension vscode-americasm.vsix
```

## Hot reload

```powershell
americasm-cli dev resources/my-resource --server http://127.0.0.1:40120 --token-file admin_token.txt
```
