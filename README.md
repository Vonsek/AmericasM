<p align="center">
  <img src="docs/media/banner.jpg" alt="AmericasM" width="100%">
</p>

<p align="center">
  <a href="https://github.com/Vonsek/AmericasM/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/Vonsek/AmericasM?style=flat-square&color=5B8E1C&label=release"></a>
  <a href="https://github.com/Vonsek/AmericasM/actions/workflows/ci.yml"><img alt="CI" src="https://img.shields.io/github/actions/workflow/status/Vonsek/AmericasM/ci.yml?branch=main&style=flat-square&label=build"></a>
  <a href="LICENSE"><img alt="License: AGPL-3.0" src="https://img.shields.io/badge/license-AGPL--3.0-4CA3E8?style=flat-square"></a>
  <img alt="Written in Rust" src="https://img.shields.io/badge/built_with-Rust-232C39?style=flat-square&logo=rust">
  <img alt="Platform: Windows" src="https://img.shields.io/badge/client-Windows_x64-232C39?style=flat-square">
</p>

<p align="center">
  <a href="#play">Play</a> ·
  <a href="#host-a-server">Host a server</a> ·
  <a href="#make-a-gamemode">Make a gamemode</a> ·
  <a href="#documentation">Docs</a> ·
  <a href="#contributing">Contributing</a>
</p>

---

AmericasM is a multiplayer mod. You install it with a small setup program, join a server from the in-game list, and play in the same city as the other people on that server.

The server owner decides what the server is. Roleplay, freeroam, racing, something else. A gamemode is a set of Lua or JavaScript resources, and you can restart them while people are playing. If you've run a FiveM server, most of it will feel familiar, and a lot of FiveM scripts run with little or no change.

## What's in it

- Other players' movement is smoothed, so they don't stutter or rubberband, even on a bad connection or at low fps. Traffic is shared, so everyone sees the same cars on the street.
- Character Creator with male and female bodies, clothing, hair, beards and body shape. You can also pick any of about 2,000 of the game's own characters and play as them.
- Positional voice chat with push-to-talk. Mouths move when people talk.
- `/veh` spawns cars. You can lock them, and parked cars stay where you left them.
- Damage, money and ownership are handled by the server. There's an optional anticheat for teleport and speed hacks, and admin actions are logged.
- Resources run sandboxed (Lua 5.4, JavaScript or WASM) with memory and CPU limits.
- FiveM compatibility: `fxmanifest.lua` and `server.cfg` load as-is, the common natives and events exist, and oxmysql / mysql-async scripts work against the built-in database.
- A web admin panel for players, kicks and bans, resources, presets and the loading screen.
- `AmericasM-Setup.exe` installs, updates, repairs and uninstalls. It can also back up your player ID.
- Network traffic is encrypted (ChaCha20-Poly1305, Ed25519 identities). The client remembers each server's key and warns you if it changes.

## Screenshots

<table>
  <tr>
    <td width="50%"><img src="docs/media/two-players.jpg" alt="Two players meeting outside the airport terminal"><br><sub>Two players outside the airport.</sub></td>
    <td width="50%"><img src="docs/media/creator-player.jpg" alt="Character Creator"><br><sub>Character Creator. Other players see the same outfit you pick here.</sub></td>
  </tr>
  <tr>
    <td><img src="docs/media/character-search.jpg" alt="Searching all characters"><br><sub>Searching the character list. Any of these can be played.</sub></td>
    <td><img src="docs/media/webpanel.jpg" alt="Admin web panel dashboard"><br><sub>Web admin panel.</sub></td>
  </tr>
</table>

## Play

1. Download `AmericasM-Setup.exe` from the [latest release](https://github.com/Vonsek/AmericasM/releases/latest).
2. Run it. It looks for your game folder (you can pick another one), installs, and adds a **Play AmericasM** shortcut. Leave auto-update on.
3. Start it from the shortcut and pick a server, or type an address and press **Connect**. `americasm://connect/<address>` links also work.

The first time you join a server you'll land in the Character Creator.

You need Windows 10 or 11 (64-bit) and your own copy of the game. AmericasM doesn't touch your singleplayer saves or settings, and stays off when you play singleplayer.

> [!TIP]
> Your player ID is what servers use to recognise you (your characters and money are tied to it). Back it up from Setup.

Run Setup again to update, repair or uninstall. Uninstalling removes AmericasM's files and leaves the game alone.

## Host a server

The server runs on Windows or Linux and doesn't need the game installed, so a cheap VPS works fine.

```powershell
# Windows: from the server package or your own build
.\americasm-server.exe --bind 0.0.0.0:30120 --name "My City" --asset-http-bind 0.0.0.0:30122
```

```bash
# Linux with Docker (runs as a non-root user)
cd docker
CTA_ADMIN_API_TOKEN="$(openssl rand -hex 32)" docker compose up -d
```

Open UDP 30120 (game) and TCP 30122 (resource downloads). Config goes in `server.toml` or a FiveM-style `server.cfg`:

```cfg
sv_hostname "My City"
sv_maxclients 64
sv_tags "freeroam,eu"
ensure americasm-chat
ensure americasm-spawnmanager
ensure americasm-vehicles
```

About 20 resources come with the server: character creator, chat, shops, economy, garage, inventory, jobs, death/respawn, an admin menu, a loading screen and a few more. `ensure` the ones you want, or use one of the presets in the web panel (RP Starter, Freeroam, Blank Sandbox).

Default is 64 slots, max 1,024. Police and wanted levels are off unless you enable them.

Permissions, bans, RCON, the admin API, PostgreSQL, metrics and Discord webhooks are in the [Server Admin Guide](docs/SERVER_ADMIN_GUIDE.md).

## Make a gamemode

A resource is a folder with a manifest and scripts:

```
resources/my-mode/
├── resource.toml        (or fxmanifest.lua)
├── server/main.lua
└── client/main.lua
```

```lua
-- server/main.lua
RegisterCommand("hello", function(source)
    TriggerClientEvent("chat:addMessage", source, { args = { "Server", "Welcome to the city!" } })
end, false)

AddEventHandler("playerJoining", function()
    print(("%s joined"):format(GetPlayerName(source)))
end)
```

Run `ensure my-mode` in the server console. After edits, `restart my-mode` reloads it without kicking anyone, or run `americasm-cli dev` and it reloads on save.

Coming from FiveM, `americasm-cli import-fivem <folder>` converts a resource, and [Migrating from FiveM](docs/MIGRATING_FROM_FIVEM.md) covers the differences.

For editor autocomplete there are Lua stubs in [`sdk/`](sdk/), TypeScript types in [`docs/americasm.d.ts`](docs/americasm.d.ts), and a [VS Code extension](editors/vscode-americasm).

If a script gets stuck in a loop or uses too much memory, only that resource is stopped.

## Documentation

Build a searchable offline reference and matching editor stubs from this checkout.
Run these commands at the repository root, then open `target/docs-site/index.html`.

```sh
cargo run --locked -p americasm-api-docgen -- --html-site target/docs-site
cargo run --locked -p americasm-cli -- validate examples
cargo run --locked -p americasm-cli -- test examples/example-freeroam
```

The [example resources](examples/) include per-resource instructions for a private test server.

| Guide | For |
|---|---|
| [Server Admin Guide](docs/SERVER_ADMIN_GUIDE.md) | Running, securing and moderating a server |
| [Modding and Scripting SDK](docs/MODDING_SDK.md) | Writing resources in Lua, JavaScript or WASM |
| [Lua API Reference](docs/AMERICASM_LUA_API.md) | Natives and events (generated from the source) |
| [Migrating from FiveM](docs/MIGRATING_FROM_FIVEM.md) | Moving FiveM scripts over |
| [Host Integration](docs/HOST_INTEGRATION.md) | How the client attaches to the game |
| [Design System](DESIGN.md) | UI colours and rules |

## Code layout

Everything is Rust:

| Part | What it does |
|---|---|
| `crates/americasm-client-asi` | The client mod (`americasm.asi`). Finds what it needs in the game by byte signatures, not hardcoded addresses. |
| `crates/americasm-proto` | The UDP protocol (X25519 handshake, ChaCha20-Poly1305, reliable lanes). |
| `crates/americasm-script-*` | Lua, JavaScript and WASM runtimes. |
| `crates/americasm-voice` | Voice chat (Opus). |
| `crates/americasm-nui` | WebView2 overlays for resource UIs. |
| `apps/americasm-server` | Dedicated server. SQLite or PostgreSQL. |
| `apps/americasm-webpanel` | The admin web panel. |
| `apps/americasm-installer` | Setup and updater. Checks release signatures before installing. |
| `tools/` | `americasm-cli`, packet capture, benchmarks, docs generator. |

Needs Rust 1.88+:

```powershell
cargo build --release --workspace
cargo test --workspace
```

The client only builds for Windows (`x86_64-pc-windows-msvc`). The server and tools build on Linux too.

## Contributing

Issues and PRs are welcome. For bugs, say what you did and what happened, and attach the report from `americasm-diag.exe` if you can (it strips passwords and tokens).

For PRs, run `cargo fmt`, `cargo clippy` and `cargo test --workspace` first, and write down how you tested it.

Please report security problems privately, not in a public issue.

## License

`crates/`, `apps/`, `tools/` and `docker/` are [AGPL-3.0-or-later](LICENSE). The example resources in `resources/` and the stubs in `sdk/` are [MIT](resources/LICENSE), so your own gamemodes built on them can use any license. Third-party licenses are in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

## Disclaimer

AmericasM is a fan project and has nothing to do with the game's publisher or developer. Trademarks belong to their owners. There are no game files or game code in this repo, and nothing here bypasses DRM or online services. You need your own copy of the game. Full text in [DISCLAIMER.md](DISCLAIMER.md).

<p align="center">
  <img src="assets/americasm-icon.svg" width="48" alt="AmericasM icon">
</p>
