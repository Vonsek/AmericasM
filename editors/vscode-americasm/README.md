# AmericasM VS Code Extension (`vscode-americasm`)

Lightweight developer tooling extension for AmericasM Lua 5.4 and TypeScript resources.

## Features

- **`resource.toml` Schema Validation** (`schemas/resource.toml.schema.json`): Validates `[resource]`, `[capabilities]`, `[imports]`, `[scripts]`, `[nui]`, `[stream]`, and `[exports]` sections for `api_version = 1` and `api_version = 2` manifests.
- **Lua 5.4 & TypeScript Snippets** (`snippets/americasm-lua.json`, `snippets/americasm-ts.json`): Ready-to-use snippets for `RegisterNetEvent`, `lib.callback.register`, `lib.callback.await`, `lib.zones.sphere`, `CreateThread`, `exports()`, and ACE permission guards.
- **IntelliSense Configuration**:
  - Configures LuaLS (`Lua.runtime.version = "Lua 5.4"`, `Lua.workspace.library = ["${workspaceFolder}/sdk"]`) so `sdk/americasm_natives.lua` provides full native + resource export completion.
  - Exposes `americasm.sdk.typescriptDtsPath` (`${workspaceFolder}/sdk/americasm.d.ts`) for TypeScript resources scaffolded via `americasm-cli new <name> --template ts`.

## Local Usage

1. Open the AmericasM workspace in VS Code.
2. Ensure LuaLS (`sumneko.lua`) and Even Better TOML (`tamasfe.even-better-toml`) are installed for full Lua + TOML diagnostics.
3. For TypeScript resources, include `../../sdk/americasm.d.ts` in your resource's `tsconfig.json` (configured automatically by `americasm-cli new <name> --template ts`).
4. Run live hot-reload during development:
   ```powershell
   americasm-cli dev resources/my-resource --server http://127.0.0.1:40120 --token-file admin_token.txt
   ```
5. Validate custom streamable assets before mounting:
   ```powershell
   americasm-cli asset-check resources/my-resource --max-vram-mb 256
   ```
