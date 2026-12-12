# AmericasM server administration

You can host AmericasM on Windows, Linux or macOS. The server runs without a local copy of the game. A startup preset selects the resources to load. A capacity profile sets the initial number of player slots.

## Choose a starter

Put the bundled `resources` directory next to the executable in a new server folder. On Windows, open PowerShell in that folder and run the following commands.

```powershell
.\americasm-server.exe --init --non-interactive --preset rp-starter
.\americasm-server.exe --config server.toml
```

On Linux or macOS, build the server from the repository root with Rust 1.88 or later. Run the server from the same directory so it can find `resources/`.

```sh
cargo build --locked --release -p americasm-server
./target/release/americasm-server --init --non-interactive --preset rp-starter
./target/release/americasm-server --config server.toml
```

Run `--init` once. The preset creates a new configuration and refuses to replace an existing one. Keep `admin_token.txt` private. On later starts, run only the command with `--config`.

Starting without initialization uses the legacy template. To change presets on an existing server, use the panel. Editing the preset name alone leaves the list of scripts unchanged.

- **`rp-starter`** starts the bundled resources except the Freeroam menu. Create a character, select Parcel Delivery at the Job Center and type `/duty`. Check your bank after finishing a checkpoint. At the market try `/buy item_water 2` and `/inv`. At the garage try `/garage buy sultan`, `/garage list`, `/garage spawn PLATE` and `/garage store PLATE`, replacing PLATE with the assigned plate. Reconnect with the same identity and check your balance, inventory, job and stored car. Duty resets on reconnect.
- **`freeroam`** includes the F2 menu, chat, voice and vehicles. Try `/veh sultan` and `/dv`. These are temporary vehicles. The roleplay jobs, garage, shops, inventory, economy, character creator and death/respawn add-ons stay off.
- **`blank-sandbox`** starts no resources, even if the directory is populated. The core server still manages identities and account records. There are no scripted payouts or resource menus.

### Change modes between sessions

In World & Presets choose **Save for next start** twice. The built-in `/setup` page also has a separate startup selector. Saving updates the bundled resource list, mode and economy settings in `server.toml`. Only the wizard's default discovery tags follow the mode. Back up the database, restart the server, then check running resources with two clients. Saved character, wallet and garage data are shared if you reuse the same database.

**Apply live controls** changes world settings and a subset of add-ons for connected players. It does not save a startup mode. For a custom list, a disabled resource, a replicated `world_preset` override or `server.cfg`, manage the selection in the file. Keep an explicit empty `enabled_resources = []` for a blank TOML server. Omitting the key loads the bundled defaults.

## 1. Capacity profiles

| Profile (`--profile` or `sv_profile`) | Default slots | Suggested file budget | Ambient characters |
|---|---|---|---|
| `high` (default) | 64 | 512 MiB | On (`server_controls_population = false`) |
| `standard` | 32 | 192 MiB | On (`server_controls_population = false`) |

Set `--max-players` or `sv_maxclients` to change the slot count, up to 1,024. The server groups players in 128 m cells and sends more frequent updates for nearby players. The slot limit is a configuration setting. Test your own scripts and hardware before opening a large server.

```powershell
# Start a server with the high profile
.\americasm-server.exe `
  --profile high `
  --bind 0.0.0.0:30120 `
  --name "Harbor City Freeroam" `
  --asset-http-bind 0.0.0.0:30122
```

The server reads `server.toml` or `server.cfg`. This example uses the `server.cfg` format.

```cfg
sv_hostname "Harbor City RP"
sv_profile high
sv_maxclients 64
sv_bind 0.0.0.0:30120
sv_asset_http_bind 0.0.0.0:30122
sv_masterlist http://127.0.0.1:30130
sv_tags "rp,high,harbor"
sv_disable_sp_economy true
rcon_bind 127.0.0.1:30121
admin_api_bind 127.0.0.1:30123
add_admin cta:0123456789abcdef0123456789abcdef
sv_allow_loopback_admin false
ensure americasm-freeroam-template
setr map "Harbor City"
# Police scanner and dispatch chatter for players (off unless you turn it on)
setr police_chatter false
```

---

## 2. Connections and player identity

- After the LMP2 handshake, the client and server use separate encryption keys for each direction. The protocol uses X25519 for key exchange and ChaCha20-Poly1305 for traffic.
- The client creates an Ed25519 key pair in `data-mp\identity.key`. The public key determines the player ID, written as `cta:` followed by 32 hexadecimal characters. Players can use Quick Play to back up this identity.
- Use `ban <id> [reason]`, `unban <cta_id|ip>` and `bans` to manage bans. A ban can apply to a player ID, an IP address or both. You can set an expiry time.
- The server limits connection attempts by IP and tracks how often each client sends events, chat messages and voice data. It also checks player movement against the world bounds.

---

## 3. Characters and appearance changes

- On a roleplay server, the initial `CharacterCreateRequest` sets the character’s name and base model (`ped_model`). The client can’t change those fields through `LocalState`, `SetModel` or a direct write to `character:appearance`.
- The server checks the player’s current position before accepting a `ShopAppearanceRequest`. The player must have a synchronized position (`has_state == true`) inside a registered `ShopZone`.
  - `downtown_clothing_1` (`[-5333, 3481, 66.8]`, r = 12 m), `midtown_clothing_1` (`[125, -220, 54]`, r = 15 m), and `westside_clothing_1` (`[-1190, -770, 17]`, r = 15 m): **Clothing only**
  - `harbor_barber_1` (`[-5361, 3451, 66.5]`, r = 12 m), `midtown_barber_1` (`[-815, -184, 37.5]`, r = 12 m), and `westside_barber_1` (`[136, -1708, 29.3]`, r = 12 m): **Hair & beard only**

---

## 4. Economy, admin commands and audit history

With `disable_sp_economy = true`, the server tracks accounts by `cta:` ID. Review staff actions in `admin_audit.jsonl`. The commands below work in the server console and over authenticated RCON.

| Command | Effect |
|---|---|
| `status` / `players` / `bans` | Show server status, connected players or bans |
| `say <msg>` / `announce <msg>` | Server chat or global announcement banner |
| `kick <id>` / `ban <id> [reason]` / `unban <cta\|ip>` | Disconnect a player or manage bans |
| `mute <id>` / `unmute <id>` | Server-authoritative voice mute |
| `tp <id> <x> <y> <z>` / `bring <id> [dest]` | Teleport (auto-grants 5 s anticheat grace) |
| `freeze <id> <on\|off>` / `spectate <admin_id> <target\|off>` | Replicated State Bag admin controls |
| `givecash <id> <amount>` / `giveweapon <id> <hash>` | Authoritative economy & loadout grants |
| `start` / `stop` / `restart` / `ensure <res>`, `refresh`, `resources` | Manage resources while players stay connected |
| `bot add [mirror\|orbit\|crowd]` / `bot stress <n>` / `bot clear` | Solo & 64/128-player stress-test bots |

---

## 5. RCON, the server directory and the admin API

- RCON uses `rcon_bind` (default `127.0.0.1:30121`). Set a private `rcon_password` to enable it. The client authenticates with a BLAKE3 challenge and response.
- The admin API uses `admin_api_bind` (default `127.0.0.1:30123`). Configure an admin token and send it in the `Authorization: Bearer <token>` header. Common routes include the following.
  - `GET /v1/status`, `GET /v1/players`, `GET /v1/resources`
  - `POST /v1/kick` (`{"player_id":1,"reason":"..."}`), `POST /v1/ban`, `POST /v1/resource/restart` (`{"resource":"..."}`)
- A server configured with `sv_masterlist` sends periodic status updates signed with its Ed25519 identity.

## 6. Signed resources

Set `require_signed_resources = true` and list trusted keys in `resource_signing_pubkeys` (under `[resources]` in `server.toml`) to refuse any resource that is not signed by one of them. The signature covers every file in the resource folder, so an edited script is refused too.

```powershell
americasm-sign keygen --out resource-signing.key        # once; keep the key file private
americasm-cli sign-resource resources\my-script --key resource-signing.key
```

`sign-resource` writes `resource.toml.sig.json` next to `resource.toml` and prints the `public_key_hex` to add to `resource_signing_pubkeys`. Sign again after every change. With signing on, the bundled `americasm-*` resources need a signature as well.

## 7. Discord and other webhooks

To use `PerformHttpRequest`, allow the resource in `allow_http_resources` and the destination in `webhook_allowed_hosts`. In `server.cfg`, the matching settings are `sv_allow_http_resources "my-logs"` and `sv_webhook_allowed_hosts "discord.com"`. The server refuses requests to private, loopback and cloud metadata addresses. For HTTPS webhooks, check that `curl` is installed on the host.

## 8. Upload a resource from the panel

In the built-in panel, open Dashboard and choose **Upload Resource Pack**. Select the folder that contains `resource.toml` or `fxmanifest.lua` at its root. The panel uses the folder name as the resource name.

- Up to 64 MiB and 4096 files per upload. Hidden files and folders (such as `.git`) are skipped.
- Programs, libraries and shell scripts (`.exe`, `.dll`, `.asi`, `.bat`, `.ps1`, `.sh`, ... and any
  file that starts with a Windows or Linux executable header) are refused, as are paths with `..`,
  drive letters, absolute paths or backslashes.
- Bundled `americasm-*` resources can't be replaced by an upload. An existing resource is only
  replaced when **Replace existing** is ticked.
- The server tries to load and start the upload. If a script has a syntax error, a dependency is missing or a signature check fails, the server removes the failed upload. When replacing an existing resource, it puts the previous files back and restarts the resource.
- Every upload, and every refused one, is written to the admin audit log.
- To upload through the API, send an `AMPACK1` body to `POST /v1/resources/upload` with the Bearer token. See
  `parse_upload_pack` in `admin_http.rs`). The larger body limit is granted only after the token,
  Host and Origin were checked, and only one upload runs at a time.

## 9. PostgreSQL

Set `database_url = "postgres://user:password@host:5432/database"` (or the
`AMERICASM_DATABASE_URL` environment variable) to store core server data in PostgreSQL. This includes
characters, economy accounts, bans, whitelist, saved world vehicles and props, and ACE rules.
Resource data (KVP and the MySQL compatibility tables) stays in the local SQLite file.

- At start the server creates its tables (`americasm_*`) if needed. If the database is new, the
  server's existing local data is uploaded once, so switching an existing server keeps everything.
  On later starts, the server refreshes the local copy from PostgreSQL.
- The server writes changes to PostgreSQL in the background. During an outage, it keeps pending changes
  and retries when the connection returns. It logs one warning per outage.
- If PostgreSQL can't be reached at start, or `database_url` is not valid, the server does not
  start, so it never runs on old data by mistake.
- Logins use SCRAM-SHA-256 (the PostgreSQL default). Plain-text passwords are only accepted from
  PostgreSQL on the same machine, and MD5 is not supported. Special characters in the password
  must be %-encoded (`@` is `%40`).
- The built-in client rejects `sslmode=require` because it has no TLS support. Run PostgreSQL on the same machine
  or a private network, or reach it through an SSH tunnel.

## 10. Backup and restore

A SQLite backup includes the whitelist, bans, characters,
money, inventory, garage vehicles, saved world objects, ACE rules and resource data (KVP and
MySQL compatibility tables). It is taken with `VACUUM INTO`, so it is consistent even while
players are online.

Choose one of these methods.

- Type `backup` in the server console or over RCON.
- Select **Backup** in the panel.
- Send `POST /v1/backup` to the admin API with your token.

The server writes the file to `backup_dir` (default `backups` next to the database) as
`americasm-YYYYMMDD-HHMMSS.db`, and the command prints its full path.

### Restore a backup

1. Stop the server.
2. Create an empty data folder. Keep the old folder until you have checked the restore.
3. Copy the backup file into it and rename it to `americasm.db`.
4. Copy the old `server_identity.key` into it. This keeps the server's identity, so players'
   clients still trust it (they pin the key). Without it every player sees a "server changed"
   refusal.
5. Copy `server.toml` (and `admin_token.txt` if you use one). Check that the folder contains no old
   `americasm.db-wal` or `americasm.db-shm` files.
6. Start the server. Data saved after the backup was taken is not in it.

If you use PostgreSQL (section 9), back it up separately with `pg_dump`. The server reads core data
from PostgreSQL at startup and replaces the local copy.
