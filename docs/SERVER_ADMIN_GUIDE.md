# CTA Dedicated Server Admin Guide (`americasm-server`)

Clean-room 100% Rust N-player dedicated multiplayer server (`apps/americasm-server`, `#![forbid(unsafe_code)]`) supporting `high` (64 slots default) and `standard` (32 slots default) profiles with zero invisible players.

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
