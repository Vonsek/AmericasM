<p align="center">
  <img src="docs/media/banner.jpg" alt="AmericasM. Play on a community server or host one of your own." width="100%">
</p>

<p align="center">
  <a href="https://github.com/Vonsek/AmericasM/releases/latest/download/AmericasM-Setup.exe"><img src="docs/media/download.svg" width="231" height="46" alt="Download for Windows"></a>
  <a href="#host-a-server"><img src="docs/media/host.svg" width="231" height="46" alt="Host a server"></a>
  <a href="#make-a-gamemode"><img src="docs/media/develop.svg" width="231" height="46" alt="Build a game mode"></a>
</p>

<p align="center">
  <a href="https://americasm.tech/">Website</a> &nbsp;·&nbsp;
  <a href="https://americasm.tech/servers.html">Servers</a> &nbsp;·&nbsp;
  <a href="https://github.com/Vonsek/AmericasM/releases/latest">Releases</a> &nbsp;·&nbsp;
  <a href="#screenshots">Screenshots</a> &nbsp;·&nbsp;
  <a href="#documentation">Docs</a>
</p>

AmericasM is a multiplayer mod written in Rust. You can [host a server](#host-a-server) on **Windows, Linux or macOS**. Each server runs its own scripts and saves its own player data.

## Play

The installer above is for **Windows 10 or 11 (64-bit)**. You need your own copy of the game. Your story saves and settings stay separate.

1. Run [AmericasM-Setup.exe](https://github.com/Vonsek/AmericasM/releases/latest/download/AmericasM-Setup.exe) and confirm your game folder.
2. Open **Play AmericasM**. In Quick Play, choose a server from **Internet**, **LAN** or **Favorites**, then select **Connect**.
3. Pick a character and outfit if the server asks you to. Each server sets its own rules for new players.

Already have an address? Use **Direct Connect** or follow an `americasm://connect/<address>` link.

> [!TIP]
> Before switching PCs, select **Back up player ID** in Quick Play. Keep that file private. Restore it on the new PC so servers recognize you and load your characters.

Run Setup again to update, repair or uninstall the client.

<details>
<summary>Can I play on Linux, Steam Deck or Mac?</summary>

On Linux and Steam Deck, the Windows client has a fallback for some on-screen menus when Proton or Wine can't load WebView2. We haven't verified a full play session there. The current release has no native Linux or macOS game client.

</details>

## Screenshots

<table>
  <tr>
    <td width="43%" valign="top"><a href="docs/media/quick-play.png"><img src="docs/media/quick-play.png" alt="Quick Play showing LAN and Internet servers"></a><br><sub>Quick Play · Sample servers</sub></td>
    <td valign="top"><a href="docs/media/webpanel.jpg"><img src="docs/media/webpanel.jpg" alt="Server dashboard showing player count, resources and loading screen settings"></a><br><sub>Admin panel · Sample session</sub></td>
  </tr>
</table>

<details>
<summary>In-game browser with sample servers</summary>

![In-game server browser with a recent server, favorites and direct connect](docs/media/browser.png)

</details>

<details>
<summary>Gameplay and character selection in an earlier build</summary>

![Two players outside the airport terminal](docs/media/two-players.jpg)

[Character creator](docs/media/creator-player.jpg) · [Character search](docs/media/character-search.jpg)

</details>

## What's in it

| Area | How it works |
| --- | --- |
| Players | Talk to nearby players with push-to-talk, share traffic and park vehicles between sessions. Some servers also let you spawn a vehicle with `/veh`. |
| Hosts | Manage players and resources from the web panel. The server tracks money, damage and ownership. You can enable movement checks and review staff actions in the audit log. |
| Scripting | Run Lua 5.4, JavaScript and WASM resources in separate sandboxes. A script that exceeds its CPU or memory limit stops without taking the other resources down. |
| Connections | The client encrypts traffic and uses Ed25519 identities. If a server's key changes after your first visit, the client warns you. |

<details>
<summary>Can I bring over a FiveM server?</summary>

AmericasM reads `fxmanifest.lua` and `server.cfg` and supports many common natives and events. Its built-in database can run scripts that use oxmysql or mysql-async. Check the [migration guide](docs/MIGRATING_FROM_FIVEM.md) for differences before you switch.

</details>

## Host a server

The dedicated server runs on **Windows, Linux or macOS**. The host doesn't need the game installed. You can choose a preset in the [admin panel](docs/SERVER_ADMIN_GUIDE.md) or start the server from the command line.

On Linux or macOS, build the server and tools from the repository root with Rust 1.88 or later. The binaries go in `target/release/`.

```sh
cargo build --locked --release -p americasm-server -p americasm-webpanel -p americasm-cli -p americasm-diag
./target/release/americasm-server --bind 0.0.0.0:30120 --name "My City" --asset-http-bind 0.0.0.0:30122
```

```powershell
# Windows: from the server package or your own build
.\americasm-server.exe --bind 0.0.0.0:30120 --name "My City" --asset-http-bind 0.0.0.0:30122
```

```bash
# Linux with Docker (runs as a non-root user)
cd docker
CTA_ADMIN_API_TOKEN="$(openssl rand -hex 32)" docker compose up -d
```

Allow UDP traffic on port 30120 for players and TCP traffic on port 30122 for resource downloads. Configure the server in `server.toml` or start with this FiveM-style `server.cfg`.

```cfg
sv_hostname "My City"
sv_maxclients 64
sv_tags "freeroam,eu"
ensure americasm-chat
ensure americasm-spawnmanager
ensure americasm-vehicles
```

The default `high` profile has 64 slots. The `standard` profile has 32. Both allow up to 1,024. The RP Starter preset enables police and leaves wanted levels off.

Use `ensure` to load individual [bundled resources](resources/), such as the garage or inventory. To start with a group of resources, choose **RP Starter**, **Freeroam** or **Blank Sandbox** in the web panel.

See the [server admin guide](docs/SERVER_ADMIN_GUIDE.md) for permissions, bans and backups. The [Linux VPS guide](docs/VPS_HOSTING.md) covers running the server and web panel under systemd.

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

| Guide | What it covers |
| --- | --- |
| [Server administration](docs/SERVER_ADMIN_GUIDE.md) | Permissions, moderation, RCON, the admin API, PostgreSQL and metrics |
| [Hosting on a Linux VPS](docs/VPS_HOSTING.md) | Setting up the game server, directory and web panel with systemd |
| [Modding and scripting](docs/MODDING_SDK.md) | Writing resources in Lua, JavaScript and WASM |
| [Lua API reference](docs/AMERICASM_LUA_API.md) | Native functions and events generated from the source |
| [Migrating from FiveM](docs/MIGRATING_FROM_FIVEM.md) | Which scripts you can reuse and what needs to change |
| [Host integration](docs/HOST_INTEGRATION.md) | How the client connects to the game |
| [Design system](DESIGN.md) | Colors, typography and interface conventions |

### Offline reference

Run these commands from the repository root to build the searchable reference, validate the [examples](examples/) and test the freeroam resource.

```sh
cargo run --locked -p americasm-api-docgen -- --html-site target/docs-site
cargo run --locked -p americasm-cli -- validate examples
cargo run --locked -p americasm-cli -- test examples/example-freeroam
```

Open `target/docs-site/index.html` in your browser. Each example has instructions for trying it on a private server.

## Code layout

<details>
<summary>Find the client, server and developer tools</summary>

| Directory | Contents |
| --- | --- |
| [Client](crates/americasm-client-asi/) | Windows client, server browser and in-game overlays |
| [Protocol](crates/americasm-proto/) | UDP transport, X25519 handshake, ChaCha20-Poly1305 and reliable lanes |
| `crates/americasm-script-*` | Lua, JavaScript and WASM runtimes |
| [Voice](crates/americasm-voice/) | Proximity voice chat using Opus |
| [NUI](crates/americasm-nui/) | WebView2 overlays for resource interfaces |
| [Server](apps/americasm-server/) | Dedicated server with SQLite or PostgreSQL storage |
| [Web panel](apps/americasm-webpanel/) | Browser-based server administration |
| [Installer](apps/americasm-installer/) | Setup, release signature checks and updates |
| [Tools](tools/) | CLI, packet capture, benchmarks and documentation generator |

</details>

### Build from source

The full workspace includes the Windows client (`x86_64-pc-windows-msvc`). Run the following on Windows with Rust 1.88 or later. For Linux and macOS, use the [server build command](#host-a-server).

```powershell
cargo build --release --workspace
cargo test --workspace
```

## Contributing

[Build status](https://github.com/Vonsek/AmericasM/actions/workflows/ci.yml) · [Open issues](https://github.com/Vonsek/AmericasM/issues) · [Pull requests](https://github.com/Vonsek/AmericasM/pulls)

For a bug report, include the steps to reproduce it, what you expected and what happened. If you have a report from `americasm-diag.exe`, check it for private information before attaching it. Please report security issues privately.

Before opening a pull request, run `cargo fmt`, `cargo clippy` and `cargo test --workspace`. Describe how you tested your change.

## License

The code in `crates/`, `apps/`, `tools/` and `docker/` uses [AGPL-3.0-or-later](LICENSE). The example resources in `resources/` and the stubs in `sdk/` use the [MIT license](resources/LICENSE). You can choose your own license for game modes built on them. See [third-party notices](THIRD_PARTY_NOTICES.md) for other licenses.

## Disclaimer

AmericasM is an independent fan project with no affiliation to the game's developer or publisher. All trademarks belong to their owners. This repository contains no game files or game code. AmericasM requires your own copy of the game and does not bypass DRM or online services. [Read the full disclaimer](DISCLAIMER.md).

<p align="center">
  <a href="#play"><img src="assets/americasm-icon.svg" width="48" alt="Back to Play"></a>
</p>
