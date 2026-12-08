# AmericasM

AmericasM is a clean-room multiplayer framework written in Rust for running dedicated N-player servers, sandboxed Lua 5.4 resources, positional voice, WebView2 NUI overlays, and a host-agnostic `.asi` client (`americasm.asi`).

The repository holds only the multiplayer crates, server binaries, example resources, generic masked AOB signature profile (`americasm-signatures.toml`), and modding SDK. It contains no emulator code, game files, hardcoded memory offsets, or proprietary binaries.

## How it fits together

The client side builds as a standard Windows x64 DLL (`americasm.dll`, renamed to `americasm.asi`). At attach time it reads a user-supplied TOML signature profile (`AMERICASM_SIGNATURES_PATH` / legacy `CTA_SIGNATURES_PATH`, or `americasm-signatures.toml` / legacy `cta-signatures.toml` beside the DLL), resolves symbols via `americasm-aob`, and installs x64 detours via `americasm-hook`. If no signature profile is present, the client logs cleanly and stays unattached without crashing. In singleplayer it stays dormant unless `AMERICASM_MP=1` (or legacy `CTA_MP=1` / `LARP_MP=1`) or an `americasm-mp.enabled` / `cta-mp.enabled` marker file is present beside the DLL.

The server (`americasm-server`) runs headless on UDP with `#![forbid(unsafe_code)]`. Capacity profiles set default slot limits and VFS cache budgets while allowing mixed-tier clients on the same server:

| Profile | Default `max_players` | VFS cache budget | Ambient NPCs and police |
|---|---|---|---|
| `high` (default) | 64 | 512 MiB | Enabled by default |
| `standard` | 32 | 192 MiB | Enabled by default |

`--max-players` can be raised up to 1,024. The 128 m spatial `InterestGrid` scales replication frequency by distance (25 Hz, 12 Hz, and 5 Hz) so distant players stay visible at a lower update rate. Players and entities can also be placed into isolated `u32` Routing Buckets (default `0`, with optional private character-creator buckets) via Lua natives or the `bucket` console command.

## Workspace layout

| Path | Role |
|---|---|
| `crates/americasm-proto` | LMP2 encrypted UDP wire protocol, 4-lane reliability, WAN impairment simulator, NAT roaming, `americasm-sign` CLI |
| `crates/americasm-aob` | Pure-Rust AOB pattern scanner, RIP-relative / `E8` resolver, runtime TOML signature profile loader |
| `crates/americasm-hook` | Windows x64 trampoline allocator (within +/-2 GiB), FFI panic guards, call-site hooks, entry detours |
| `crates/americasm-client-asi` | Standalone `americasm.dll` / `americasm.asi` client built on `americasm-aob`, `americasm-hook`, and `americasm-proto` |
| `crates/americasm-resources` | `resource.toml` manifest parser, dependency DAG, BLAKE3 file index, hot-reload diffs |
| `crates/americasm-scripting` | Language-agnostic `ScriptRuntime` / `ScriptHostApi` traits, State Bags, ConVars, SQLite Lua DB traits, 42-binding API metadata |
| `crates/americasm-script-lua` | Sandboxed Lua 5.4 runtime (vendored `mlua`) with memory caps, `LUA_MASKCOUNT` watchdog, `CreateThread`/`Wait`/`SetTimeout` scheduler, and parameterized DB API |
| `crates/americasm-vfs` | Overlay mount table, BLAKE3 LRU asset cache, shader/binary extension blocklist |
| `crates/americasm-voice` | Positional 3D voice engine, 48 kHz Opus (FEC/PLC), Windows WASAPI capture/playback, lock-free rings, VAD |
| `crates/americasm-nui` | WebView2 transparent overlay manager with `https://americasm-nui.local/` virtual host and strict CSP |
| `crates/americasm-browser` | Server browser client (masterlist HTTP/JSON, LAN UDP discovery, direct connect, favorites) |
| `apps/americasm-server` | Dedicated multiplayer server, SQLite WAL v3 store (whitelist, economy, inventory, vehicles), RTT lag-comp, AC Lua hooks, SSRF-safe webhooks, RCON, Admin REST API |
| `apps/americasm-webpanel` | Browser web admin panel with World & Presets (RP Starter, Freeroam, Blank Sandbox), Public/Whitelisted access control, and 16 add-on toggles |
| `apps/americasm-installer` | Signed client installer and auto-updater (`AmericasM-Setup.exe`) verifying Ed25519 + BLAKE3 sidecars |
| `apps/americasm-diag` | Diagnostics CLI (`americasm-diag.exe`) with bounded JSONL flight recorder, secret-redacting support-bundle collector, and health analyzer |
| `tools/americasm-api-docgen` | Generates `docs/CTA_LUA_API.md` and `sdk/cta_natives.lua` from Rust binding metadata |

Modular Lua resources live in `resources/` (19 total: `americasm-admin`, `americasm-admin-menu`, `americasm-character-creator`, `americasm-chat`, `americasm-core-ui`, `americasm-death-respawn`, `americasm-economy`, `americasm-freeroam-template`, `americasm-garage`, `americasm-inventory`, `americasm-jobs-starter`, `americasm-lib`, `americasm-permissions`, `americasm-queue`, `americasm-resmon`, `americasm-shops`, `americasm-spawnmanager`, `americasm-vehicles`, `americasm-voice-ui`). Linux container definitions live in `docker/`. LuaLS editor stubs live in `sdk/cta_natives.lua`.

## Quickstart

Requires Rust 1.88 or newer (Rust 2024 edition). Building `americasm.dll` and the Windows hook layer targets `x86_64-pc-windows-msvc`.

```powershell
# Build all binaries and americasm.dll
cargo build --release --workspace

# Run tests across all 16 workspace members
cargo test --workspace
```

Start a dedicated server with RCON, the Admin REST API, and BLAKE3 resource HTTP enabled:

```powershell
.\target\release\americasm-server.exe `
  --profile high `
  --bind 0.0.0.0:30120 `
  --name "Harbor City Freeroam" `
  --rcon-password "CHANGE_ME" `
  --asset-http-bind 0.0.0.0:30122 `
  --admin-api-token "CHANGE_ME_LONG_TOKEN"
```

Optional web admin panel:

```powershell
# Web admin panel (default UI on http://127.0.0.1:30125/)
.\target\release\americasm-webpanel.exe `
  --api-url http://127.0.0.1:30123 `
  --api-token "CHANGE_ME_LONG_TOKEN"
```

To load the client into a compatible host runtime, copy `target\release\americasm.dll` to `<host>\mods\americasm.asi`, place `americasm-signatures.toml` beside it (or point `AMERICASM_SIGNATURES_PATH` at it; legacy `cta-signatures.toml` and `CTA_SIGNATURES_PATH` are also accepted), and place an empty `americasm-mp.enabled` (or `cta-mp.enabled`) file beside the DLL or set `AMERICASM_MP=1`.

## Writing a Lua 5.4 resource

Each resource sits in `resources/<name>/` with a `resource.toml` manifest:

```toml
[resource]
name = "americasm-freeroam-template"
version = "0.1.0"
author = "CTA Community"
dependencies = []

[scripts]
shared = ["shared/config.lua"]
server = ["server/main.lua"]
client = ["client/main.lua"]
```

Server scripts never leave the host; only client scripts, declared NUI files, and streamed assets are exposed over the BLAKE3 HTTP endpoint. A minimal `server/main.lua`:

```lua
GlobalState.gamemode = FreeroamConfig.mode

RegisterNetEvent("freeroam:requestWelcome", function(playerName)
    local msg = FreeroamConfig.welcomeMessage .. " (" .. tostring(playerName or "Player") .. ")"
    TriggerClientEvent("freeroam:welcome", source, msg)
end)

RegisterCommand("players", function(src, args)
    print("Online players: " .. tostring(GetPlayersCount()))
end, false)
```

Each resource runs in its own Lua 5.4 VM capped at 16 MiB of memory with a `LUA_MASKCOUNT` watchdog (0.5 ms warning, 2.0 ms hard abort) that propagates across coroutines, cannot be caught by `pcall`/`xpcall`, and quarantines runaway resources while leaving other VMs running. Dangerous standard library modules (`io`, `package`, `debug`, `dofile`, `loadfile`, `load`, `require`, `collectgarbage`, and `os.execute` / `os.remove` / `os.getenv` / `os.exit`) are stripped, `string` pattern/repeat calls are bounded, and chunks load strictly in text mode.

Run `refresh`, `ensure <name>`, or `restart <name>` on the server console to reload a resource without disconnecting clients. Add `sdk/` to `Lua.workspace.library` in VS Code or Neovim for LuaLS autocomplete via `sdk/cta_natives.lua`.

## Protocol and security

All UDP traffic uses LMP2 with no plaintext fallback. A 118-byte `ClientHello` guards against reflection amplification, followed by a stateless BLAKE3 cookie `ServerChallenge`, an Ed25519-signed `ClientAuth`, and an ephemeral X25519 `ServerHello` binding the protocol version and build hash into the handshake transcript. Session traffic is encrypted with directional ChaCha20-Poly1305 AEAD and checked against a 256-packet replay window. Clients generate a local Ed25519 keypair (`data-mp/identity.key`) yielding a deterministic `cta:<32-hex>` player ID and support TOFU server key pinning (`known_servers.json`). Resource manifests are delivered over the authenticated LMP2 channel and verified against HTTP asset bytes by BLAKE3 hash.

Character records persist in `characters.json` keyed by `cta:` ID. First name, last name, and base `ped_model` lock permanently after creation. Client State Bag writes are restricted to an explicit allowlist (`player:anim`, `player:voice_mode`, `player:custom:*`), so `character:*`, `admin:*`, and `economy:*` keys are server-only. Later clothing or hair/beard changes require a server-verified player position inside a registered `ShopZone`.

When `disable_sp_economy` is enabled, balances and owned weapons persist in `economy.json` (or SQLite WAL when `db_path` is configured), and `WeaponFire` rejects unowned weapons. Bans persist in `bans.json`, and every admin command writes a JSONL line to `admin_audit.jsonl`. RCON uses BLAKE3 challenge-response auth, the Admin REST API verifies bearer tokens in constant time over non-blocking sockets, and `americasm-webpanel` enforces `Host`/`Origin` DNS-rebinding guards, strict `default-src 'self'` CSP, and brute-force throttling.

UDP sessions bind a 64-bit `session_id` into ChaCha20-Poly1305 AAD so authenticated clients can survive NAT IP/port rebinding without disconnecting. Reliable messaging runs across four independent ordered lanes (`Events`, `StateBags`, `VoiceControl`, `Resources`) to prevent head-of-line blocking, and per-client acked-baseline snapshots enforce a configurable egress bandwidth cap.

Streamed custom assets (`americasm-vfs`) are verified by BLAKE3 hash and stored under `data-mp/resource-cache/`. Shader and binary extensions (`.fxc`, `.cso`, `.dxil`, `.hlsl`, `.pso`, `.spv`, `.dll`, `.exe`) are rejected so host PSO caches stay unmodified.

## Documentation

- [Host Integration Guide](docs/HOST_INTEGRATION.md)
- [Runtime AOB Signature Profile](americasm-signatures.toml)
- [Server Admin Guide](docs/SERVER_ADMIN_GUIDE.md)
- [Modding and Scripting SDK](docs/MODDING_SDK.md)
- [Lua 5.4 API Reference](docs/CTA_LUA_API.md)
- [LuaLS Stubs](sdk/cta_natives.lua)
- [Design System](DESIGN.md)
- [Product Specification](PRODUCT.md)
- [Legal Notice & Disclaimer](DISCLAIMER.md)

## Legal Notice & Disclaimer

AmericasM is an independent, clean-room, open-source networking and Lua 5.4 scripting framework. It is unaffiliated with and not endorsed by any game publisher, developer, or platform holder. This repository contains zero proprietary game files, assets, code, hardcoded memory offsets, keys, emulator code, or DRM/online-service bypasses. Users must supply their own legally obtained software and comply with all applicable laws and terms of service. Any third-party trademarks belong to their respective owners. See [DISCLAIMER.md](DISCLAIMER.md) for the full notice.

## License

The AmericasM core framework (`crates/`, `apps/`, `tools/`, and `docker/`) is licensed under the GNU Affero General Public License v3.0 or later ([LICENSE](LICENSE), `AGPL-3.0-or-later`).

The default example resources under `resources/` and the LuaLS scripting SDK stubs under `sdk/` are licensed under the MIT License ([resources/LICENSE](resources/LICENSE), [sdk/LICENSE](sdk/LICENSE)) so server owners and script authors can freely fork, modify, and build custom gamemodes on top of them.
