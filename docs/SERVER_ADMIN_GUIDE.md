# CTA Dedicated Server Admin Guide (`americasm-server`)

Clean-room 100% Rust N-player dedicated multiplayer server (`apps/americasm-server`, `#![forbid(unsafe_code)]`) supporting `high` (64 slots default) and `standard` (32 slots default) profiles with zero invisible players.

## Choose a starter

In a fresh server folder, put the bundled `resources` directory next to the executable. Pick one startup mode. For example, run the following in PowerShell.

```powershell
.\americasm-server.exe --init --non-interactive --preset rp-starter
.\americasm-server.exe --config server.toml
```

The explicit preset option creates a new configuration and refuses to replace an existing one. Keep the generated `admin_token.txt` private. Starting without initialization uses the legacy template. Setting only the preset name in an existing file does not select scripts.

- **`rp-starter`** starts the bundled resources except the Freeroam menu. Create a character, select Parcel Delivery at the Job Center and type `/duty`. Check your bank after finishing a checkpoint. At the market try `/buy item_water 2` and `/inv`. At the garage try `/garage buy sultan`, `/garage list`, `/garage spawn PLATE` and `/garage store PLATE`, replacing PLATE with the assigned plate. Reconnect with the same identity and check your balance, inventory, job and stored car. Duty resets on reconnect.
- **`freeroam`** includes the F2 menu, chat, voice and vehicles. Try `/veh sultan` and `/dv`. These are temporary vehicles. The roleplay jobs, garage, shops, inventory, economy, character creator and death/respawn add-ons stay off.
- **`blank-sandbox`** starts no resources, even if the directory is populated. The core server still manages identities and account records. There are no scripted payouts or resource menus.

### Change modes between sessions

In World & Presets choose **Save for next start** twice. The built-in `/setup` page also has a separate startup selector. Saving updates the bundled resource list, mode and economy settings in `server.toml`. Only the wizard's default discovery tags follow the mode. Back up the database, restart the server, then check running resources with two clients. Saved character, wallet and garage data are shared if you reuse the same database.

**Apply live controls** changes world settings and a subset of add-ons for connected players. It does not save a startup mode. For a custom list, a disabled resource, a replicated `world_preset` override or `server.cfg`, manage the selection in the file. Keep an explicit empty `enabled_resources = []` for a blank TOML server. Omitting the key loads the bundled defaults.

## 1. Quick Start and Capacity Profiles

| Profile (`--profile` / `sv_profile`) | Default `max_players` | Recommended VFS Budget | Ambient NPCs & Police |
|---|---|---|---|
| `high` (default) | **64** | 512 MiB | **ON by default** (`server_controls_population = false`) |
| `standard` | **32** | 192 MiB | **ON by default** (`server_controls_population = false`) |

Hard server cap is configurable up to **1,024** via `--max-players` / `sv_maxclients`. **Zero players are ever culled/hidden** within `max_players`: the spatial `InterestGrid` (128 m cells) scales update frequency by distance (`25 / 12 / 5 Hz`) while preserving 100% visibility.

```powershell
# Start high-profile server (64 slots) with RCON, Admin REST API, and BLAKE3 asset HTTP:
americasm-server.exe `
  --profile high `
  --bind 0.0.0.0:30120 `
  --name "Harbor City Freeroam" `
  --rcon-password "CHANGE_ME" `
  --asset-http-bind 0.0.0.0:30122 `
  --admin-api-token "CHANGE_ME_LONG_TOKEN"
```

Supports both **`server.toml`** and **`server.cfg`**:
```cfg
sv_hostname "Harbor City RP"
sv_profile high
sv_maxclients 64
sv_bind 0.0.0.0:30120
sv_asset_http_bind 0.0.0.0:30122
sv_masterlist http://127.0.0.1:30130
sv_tags "rp,high,harbor"
sv_disable_sp_economy true
rcon_password "CHANGE_ME"
rcon_bind 127.0.0.1:30121
admin_api_token "CHANGE_ME_LONG_TOKEN"
admin_api_bind 127.0.0.1:30123
add_admin cta:0123456789abcdef0123456789abcdef
sv_allow_loopback_admin false
ensure americasm-freeroam-template
setr map "Harbor City"
# Police scanner and dispatch chatter for players (off unless you turn it on)
setr police_chatter false
```

---

## 2. LMP2 Security & Identity

- **Zero Plaintext UDP:** Every game, State Bag, and voice datagram is authenticated and encrypted via **LMP2** (`ClientHello` 118 B anti-amplification -> stateless BLAKE3 cookie `ServerChallenge` -> signed `ClientAuth` -> forward-secret ephemeral `X25519` `ServerHello` -> directional `ChaCha20-Poly1305` AEAD + 64-packet `ReplayWindow`).
- **Self-Sovereign `Ed25519` Player IDs:** Clients generate a local keypair (`data-mp\identity.key`) producing a deterministic `cta:<32-hex>` ID with no third-party platform accounts required.
- **Persistent Bans (`bans.json`):** Ban by `cta:` ID and/or IP with optional expiry (`ban <id> [reason]`, `unban <cta_id|ip>`, `bans`).
- **Anticheat & Rate Limits:** Per-IP handshake/packet buckets, per-client event/chat/vehicle-spawn/voice-byte buckets, world-bounds & velocity/teleport validation, `MAX_AUTHORITATIVE_VEHICLES = 256`, `MAX_SHOT_ORIGIN_OFFSET_M = 8.0` anti-magic-bullet check, and server-authoritative weapon ownership when `disable_sp_economy = true`.

---

## 3. RP-Locked Character Persistence & ShopZones (`characters.json`)

- Each `Ed25519` `cta:` identity may create their character **once** (`CharacterCreateRequest`). First name, last name, and base `ped_model` are **permanently locked** (`LocalState` and `SetModel` cannot override a locked character's model, and direct State Bag writes to `character:appearance` are blocked!).
- Subsequent clothing or hair/beard edits (`ShopAppearanceRequest`) are **rejected** unless the server verifies the player's synchronized position (`has_state == true`) is inside a registered `ShopZone`:
  - `downtown_clothing_1` (`[-5333, 3481, 66.8]`, r = 12 m), `midtown_clothing_1` (`[125, -220, 54]`, r = 15 m), and `westside_clothing_1` (`[-1190, -770, 17]`, r = 15 m): **Clothing only**
  - `harbor_barber_1` (`[-5361, 3451, 66.5]`, r = 12 m), `midtown_barber_1` (`[-815, -184, 37.5]`, r = 12 m), and `westside_barber_1` (`[136, -1708, 29.3]`, r = 12 m): **Hair & beard only**

---

## 4. Server-Authoritative Economy, Admin Console & Audit Log (`admin_audit.jsonl`)

When `disable_sp_economy = true`, accounts persist in `economy.json` (keyed by `cta:` ID) and unowned weapons are rejected on `WeaponFire`. Every privileged action appends an immutable JSONL receipt to `admin_audit.jsonl`:

| Command (Console & Authenticated RCON) | Effect |
|---|---|
| `status` / `players` / `bans` | Live server, player, and ban telemetry |
| `say <msg>` / `announce <msg>` | Server chat or global announcement banner |
| `kick <id>` / `ban <id> [reason]` / `unban <cta\|ip>` | Moderation with persistent `bans.json` |
| `mute <id>` / `unmute <id>` | Server-authoritative voice mute |
| `tp <id> <x> <y> <z>` / `bring <id> [dest]` | Teleport (auto-grants 5 s anticheat grace) |
| `freeze <id> <on\|off>` / `spectate <admin_id> <target\|off>` | Replicated State Bag admin controls |
| `givecash <id> <amount>` / `giveweapon <id> <hash>` | Authoritative economy & loadout grants |
| `start` / `stop` / `restart` / `ensure <res>`, `refresh`, `resources` | Live resource lifecycle & zero-disconnect hot-reload |
| `bot add [mirror\|orbit\|crowd]` / `bot stress <n>` / `bot clear` | Solo & 64/128-player stress-test bots |

---

## 5. RCON, Masterlist & Token-Protected Admin REST API

- **RCON (`rcon_bind`, default `127.0.0.1:30121`):** Disabled unless `rcon_password` is set; uses BLAKE3 challenge-response authentication (no plaintext passwords on the wire).
- **Admin REST API (`admin_api_bind`, default `127.0.0.1:30123`):** Disabled unless `admin_api_token` is set. Uses constant-time BLAKE3 verification of `Authorization: Bearer <token>` and strictly non-blocking sockets (Slowloris-proof):
  - `GET /v1/status`, `GET /v1/players`, `GET /v1/resources`
  - `POST /v1/kick` (`{"player_id":1,"reason":"..."}`), `POST /v1/ban`, `POST /v1/resource/restart` (`{"resource":"..."}`)
- **Masterlist:** Servers periodically send Ed25519-signed heartbeats (`SignedHeartbeat`) to `sv_masterlist`, preventing endpoint/player-count spoofing.

## 6. Signed Resources

Set `require_signed_resources = true` and list trusted keys in `resource_signing_pubkeys` (under `[resources]` in `server.toml`) to refuse any resource that is not signed by one of them. The signature covers every file in the resource folder, so an edited script is refused too.

```powershell
americasm-sign keygen --out resource-signing.key        # once; keep the key file private
americasm-cli sign-resource resources\my-script --key resource-signing.key
```

`sign-resource` writes `resource.toml.sig.json` next to `resource.toml` and prints the `public_key_hex` to add to `resource_signing_pubkeys`. Sign again after every change. With signing on, the bundled `americasm-*` resources need a signature as well.

## 7. Discord and Other Webhooks

`PerformHttpRequest` stays off until the server owner allows it twice: the resource in `allow_http_resources` (`server.toml`) or `sv_allow_http_resources "my-logs"` (`server.cfg`), and the host in `webhook_allowed_hosts` / `sv_webhook_allowed_hosts "discord.com"`. Private, loopback and cloud-metadata addresses are always refused. HTTPS requests (every Discord webhook) are sent through the system `curl`, which Windows 10 and later and every Linux image include.

## 8. Uploading Resources from the Web Panel

The built-in web panel (Dashboard tab, **Upload Resource Pack**) installs a resource folder without
touching the server's files by hand. Pick the folder that has `resource.toml` or `fxmanifest.lua` at
its top; the name is filled in from the folder name.

- Up to 64 MiB and 4096 files per upload. Hidden files and folders (such as `.git`) are skipped.
- Programs, libraries and shell scripts (`.exe`, `.dll`, `.asi`, `.bat`, `.ps1`, `.sh`, ... and any
  file that starts with a Windows or Linux executable header) are refused, as are paths with `..`,
  drive letters, absolute paths or backslashes.
- Bundled `americasm-*` resources can't be replaced by an upload. An existing resource is only
  replaced when **Replace existing** is ticked.
- The upload is checked by starting it. If it does not load or start (syntax error, bad signature
  on a server with `require_signed_resources`, missing dependency...), nothing changes: a new
  resource is removed again and a replaced one gets its previous files back and is restarted.
- Every upload, and every refused one, is written to the admin audit log.
- API: `POST /v1/resources/upload` with the Bearer token and an `AMPACK1` body (see
  `parse_upload_pack` in `admin_http.rs`). The larger body limit is granted only after the token,
  Host and Origin were checked, and only one upload runs at a time.

## 9. PostgreSQL

Set `database_url = "postgres://user:password@host:5432/database"` (or the
`AMERICASM_DATABASE_URL` environment variable) to keep the server's core data in PostgreSQL:
characters, economy accounts, bans, whitelist, saved world vehicles and props, and ACE rules.
Resource data (KVP and the MySQL compatibility tables) stays in the local SQLite file.

- At start the server creates its tables (`americasm_*`) if needed. If the database is new, the
  server's existing local data is uploaded once, so switching an existing server keeps everything.
  After that PostgreSQL is the store of record: its rows replace the local copy at every start.
- Changes are saved to PostgreSQL in the background; the game never waits for it. If PostgreSQL
  goes away, changes are kept and saved when it is back (one warning in the log per outage).
- If PostgreSQL can't be reached at start, or `database_url` is not valid, the server does not
  start, so it never runs on old data by mistake.
- Logins use SCRAM-SHA-256 (the PostgreSQL default). Plain-text passwords are only accepted from
  PostgreSQL on the same machine, and MD5 is not supported. Special characters in the password
  must be %-encoded (`@` is `%40`).
- The built-in client has no TLS: `sslmode=require` is refused. Run PostgreSQL on the same machine
  or a private network, or reach it through an SSH tunnel.

## 10. Backup and Restore

A backup is one SQLite file holding everything the server keeps: whitelist, bans, characters,
money, inventory, garage vehicles, saved world objects, ACE rules and resource data (KVP and
MySQL compatibility tables). It is taken with `VACUUM INTO`, so it is consistent even while
players are online.

**Take a backup** (any of these):

- type `backup` in the server console or over RCON;
- press **Backup** in the web panel;
- `POST /v1/backup` on the admin API (token required).

The file lands in `backup_dir` (default `backups` next to the database) as
`americasm-YYYYMMDD-HHMMSS.db`, and the command prints its full path.

**Restore** (tested end to end: a player rejoined the restored server with the same character,
money, items and car):

1. Stop the server.
2. Make an empty data folder (or move the old one aside; never delete it until the restore works).
3. Copy the backup file into it and rename it to `americasm.db`.
4. Copy the old `server_identity.key` into it. This keeps the server's identity, so players'
   clients still trust it (they pin the key). Without it every player sees a "server changed"
   refusal.
5. Copy `server.toml` (and `admin_token.txt` if you use one). Make sure no old
   `americasm.db-wal` / `americasm.db-shm` files are left beside the restored file.
6. Start the server. Data saved after the backup was taken is not in it.

If you use PostgreSQL (section 9), back that database up with `pg_dump` as well: PostgreSQL is
then the store of record for core data and overwrites the local copy at start.
