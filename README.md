<p align="center">
  <img src="docs/media/banner.jpg" alt="AmericasM — multiplayer on dedicated servers" width="100%">
</p>

<p align="center">
  <a href="https://github.com/Vonsek/AmericasM/releases/latest/download/AmericasM-Setup.exe"><strong>Download for Windows</strong></a> &nbsp; · &nbsp;
  <a href="#host-a-server">Host a server</a> &nbsp; · &nbsp;
  <a href="#make-a-gamemode">Build a game mode</a> &nbsp; · &nbsp;
  <a href="#documentation">Documentation</a> &nbsp; · &nbsp;
  <a href="https://github.com/Vonsek/AmericasM/releases/latest">Release notes</a>
</p>

AmericasM is a multiplayer mod for community-run servers. Meet friends in the same city, race on a private server or build a roleplay world with its own jobs, shops and rules.

## Play

You'll need **Windows 10 or 11 (64-bit)** and your own copy of the game. Multiplayer keeps your story saves and settings separate.

1. [Download AmericasM-Setup.exe](https://github.com/Vonsek/AmericasM/releases/latest/download/AmericasM-Setup.exe) and confirm your game folder. Setup adds a **Play AmericasM** shortcut.
2. Open **Quick Play**. Pick an Internet or LAN server, select a favorite or enter an address and press **Connect**. You can also follow an `americasm://connect/<address>` link.
3. Choose your character and outfit when you first join. The server decides which characters and activities are available.

> [!TIP]
> Back up your player ID in Setup. Servers use it to find your characters and money when you return.

Run Setup again to update, repair or uninstall. Leave auto-update on to keep the client current.

## Screenshots

<p align="center">
  <img src="docs/media/browser.png" width="100%" alt="In-game server browser with a recent server, favorites and direct connect">
  <br><sub>In-game server browser · Sample directory</sub>
</p>

<table>
  <tr>
    <td width="45%" valign="top"><img src="docs/media/quick-play.png" alt="Quick Play showing LAN and Internet servers"><br><sub>Quick Play · Sample servers</sub></td>
    <td valign="top"><img src="docs/media/webpanel.jpg" alt="Admin dashboard with player count, resources and a loading screen preview"><br><sub>Server administration · Sample session</sub></td>
  </tr>
</table>

<details>
<summary>Gameplay and character selection in an earlier build</summary>

![Two players outside the airport terminal](docs/media/two-players.jpg)

[Character creator](docs/media/creator-player.jpg) · [Character search](docs/media/character-search.jpg)

</details>

## What's in it

| Area | Features |
| --- | --- |
| **Players** | Character creation, shared traffic, proximity voice with push-to-talk, and persistent parked vehicles. Use `/veh` on servers that enable it. |
| **Hosts** | Server-side money, damage and ownership, optional movement checks, staff accounts and an audit log. Manage players, resources and starter presets from the web panel. |
| **Creators** | Sandboxed Lua 5.4, JavaScript and WASM resources with memory and CPU limits. Restart a resource without disconnecting players. |
| **Connections** | Encrypted traffic and Ed25519 identities. The client remembers the server key and warns you if it changes. |

<details>
<summary>Bringing over a FiveM server?</summary>

AmericasM reads `fxmanifest.lua` and `server.cfg` and implements common natives and events. The built-in database supports oxmysql and mysql-async scripts. Check the [migration guide](docs/MIGRATING_FROM_FIVEM.md) for differences before switching.

</details>

## Host a server

Run the server on **Windows or Linux** without installing the game. Start with a preset from the [Server Admin Guide](docs/SERVER_ADMIN_GUIDE.md) or use the commands below.

```powershell
# Windows: from the server package or your own build
.\americasm-server.exe --bind 0.0.0.0:30120 --name "My City" --asset-http-bind 0.0.0.0:30122
```

```bash
# Linux with Docker (runs as a non-root user)
cd docker
CTA_ADMIN_API_TOKEN="$(openssl rand -hex 32)" docker compose up -d
```

Open UDP 30120 (game) and TCP 30122 (resource downloads). Configure `server.toml` or use a FiveM-style `server.cfg` like this one.

```cfg
sv_hostname "My City"
sv_maxclients 64
sv_tags "freeroam,eu"
ensure americasm-chat
ensure americasm-spawnmanager
ensure americasm-vehicles
```

The [bundled resources](resources/) include a character creator, chat, shops, an economy, a garage, inventory, jobs, respawning, admin tools and a loading screen. Use `ensure` to enable the ones you want, or choose RP Starter, Freeroam or Blank Sandbox in the web panel.

Default is 64 slots, max 1,024. Police and wanted levels are off unless you enable them.

Permissions, bans, RCON, the admin API, PostgreSQL, metrics and Discord webhooks are in the [Server Admin Guide](docs/SERVER_ADMIN_GUIDE.md).

## Make a gamemode

Start with a chat command. Create the folder `resources/my-mode/` and save these two files inside it.

**`resource.toml`**

```toml
[resource]
api_version = 2
name = "my-mode"
version = "0.1.0"
author = "My City"
description = "Greet the player who types /hello."

[scripts]
server = ["server/main.lua"]
```

**`server/main.lua`**

```lua
RegisterCommand("hello", function(source)
    TriggerClientEvent("cta:ui:chatMessage", source, "Server", "Welcome to the city!")
end, false)
```

Run `ensure my-mode` in the server console. Join the server and type `/hello` in chat. Only you should see the reply.

Edit the greeting and run `restart my-mode` to try it again without disconnecting. For automatic reloads, point `americasm-cli dev resources/my-mode --token-file <path>` at the file containing your admin token. Use `--server` if your admin API uses a different address.

The [race example](examples/example-race/) shows how to share checkpoints between a client script and the server. You can also use `fxmanifest.lua` or convert an existing resource with `americasm-cli import-fivem <folder>`.

For autocomplete, use the [Lua stubs](sdk/), [TypeScript definitions](docs/americasm.d.ts) or [VS Code extension](editors/vscode-americasm).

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

The Rust workspace is organised by responsibility.

| Part | What it does |
|---|---|
| `crates/americasm-client-asi` | Windows client, server browser and in-game overlays. |
| `crates/americasm-proto` | The UDP protocol (X25519 handshake, ChaCha20-Poly1305, reliable lanes). |
| `crates/americasm-script-*` | Lua, JavaScript and WASM runtimes. |
| `crates/americasm-voice` | Voice chat (Opus). |
| `crates/americasm-nui` | WebView2 overlays for resource UIs. |
| `apps/americasm-server` | Dedicated server. SQLite or PostgreSQL. |
| `apps/americasm-webpanel` | The admin web panel. |
| `apps/americasm-installer` | Setup and updater. Checks release signatures before installing. |
| `tools/` | `americasm-cli`, packet capture, benchmarks, docs generator. |

Build and test with Rust 1.88 or later.

```powershell
cargo build --release --workspace
cargo test --workspace
```

The client only builds for Windows (`x86_64-pc-windows-msvc`). The server and tools build on Linux too.

## Contributing

[Build status](https://github.com/Vonsek/AmericasM/actions/workflows/ci.yml) · [Open issues](https://github.com/Vonsek/AmericasM/issues) · [Pull requests](https://github.com/Vonsek/AmericasM/pulls)

Issues and PRs are welcome. For bugs, say what you did and what happened, and attach the report from `americasm-diag.exe` if you can (it strips passwords and tokens).

For PRs, run `cargo fmt`, `cargo clippy` and `cargo test --workspace` first, and write down how you tested it.

Please report security problems privately.

## License

`crates/`, `apps/`, `tools/` and `docker/` are [AGPL-3.0-or-later](LICENSE). The example resources in `resources/` and the stubs in `sdk/` are [MIT](resources/LICENSE), so your own gamemodes built on them can use any license. Third-party licenses are in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

## Disclaimer

AmericasM is a fan project and has nothing to do with the game's publisher or developer. Trademarks belong to their owners. There are no game files or game code in this repo, and nothing here bypasses DRM or online services. You need your own copy of the game. Full text in [DISCLAIMER.md](DISCLAIMER.md).

<p align="center">
  <img src="assets/americasm-icon.svg" width="48" alt="AmericasM icon">
</p>
