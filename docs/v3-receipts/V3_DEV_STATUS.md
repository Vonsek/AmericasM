# AmericasM V3 Development Status (`feat/v3-dev`)

> **Pause-Anywhere Progress Receipt** — Branch: `feat/v3-dev` (`K:\AmericasM-v3`)
> `main` (`K:\AmericasM`) remains frozen for Mythos V2 review. All V3 code is 100% original clean-room Rust with zero heavy external dependencies.

## Completed & Active Waves (Waves 1–4)

| Track | Scope | Wave / Commit | Key Crates / Paths | Status |
|---|---|---|---|---|
| **V3.0** | LMP3 capability negotiation (100% LMP2 wire compat), 40-bit smallest-three quat & 16-bit mm delta quantization (63.42% BW savings @ 128 clients), `AMPCAP01` anonymized pcap recorder + Hermite/SLERP/lag-comp replay, 64/128/256-client synthetic bench | Wave 1 (`57d87dd`) | `crates/americasm-proto/{lmp3,quant}.rs`, `tools/americasm-pcap`, `tools/americasm-bench` | Landed & Verified |
| **V3.1** | OneSync Infinity: 80m `SpatialHashGrid`, 4-tier LOD (30/15/5/0 Hz), `max_peds=64` / `max_vehicles=64` caps, deterministic `ScopeDelta`, 160m `ZonePopulationOwner` lowest-RTT election (`onesync_population_mode='infinity'`), monotonic `owner_epoch: u32` entity migration | Wave 2 (`f47036e`) | `apps/americasm-server/src/{interest,entity_authority,server}.rs` | Landed & Verified |
| **V3.2** | Action / Vehicle / Attachment Sync Core: `PedActionFlags` & `PedActionStateV2`, `VehiclePhysicsStateV2` (16B), `EntityAttachmentEdge` (27B q40) with cycle-safe `AttachmentGraph` (`MAX_ATTACHMENT_DEPTH=4`), `SyncedExplosion`/`Projectile`, deterministic `TrafficLightPhase` clock, client transition trackers | Wave 3 (`2913757`) | `crates/americasm-proto/src/action_sync.rs`, `crates/americasm-client-asi/src/{locomotion,world_sync}.rs` | Landed & Verified |
| **V3.3** | `#![forbid(unsafe_code)]` VFS asset validator (PE/DXBC/SPIR-V smuggling block, ADS/traversal block, DDS 4K/2K + VRAM budget, OGG/WAV header checks), CLI `asset-check`, plus CDN/HTTP Range streaming & bounded LRU cache | Waves 2–4 (`f47036e`, `2913757`, Wave 4) | `crates/americasm-vfs`, `tools/americasm-cli/src/asset_check.rs`, `apps/americasm-server` | Landed (W2–W3) / In Wave 4 |
| **V3.4** | Clean-room `americasm-compat-fivem` RP adapter + `docs/MIGRATING_FROM_FIVEM.md`, TypeScript `americasm.d.ts` generator (78 natives, 19 resources / 117 exports) synced to `sdk/` & `docs/`, `americasm-cli dev` (<150ms watcher + hot-reload), `americasm-cli new --template ts`, VS Code extension (`resource.toml` schema + Lua/TS snippets) | Waves 1 & 3 (`57d87dd`, `2913757`) | `resources/americasm-compat-fivem`, `tools/americasm-api-docgen`, `tools/americasm-cli`, `editors/vscode-americasm`, `sdk/americasm.d.ts` | Landed & Verified |
| **V3.5** | Voice v2 DSP: 3D `SpatialVoiceMixer` (ILD/ITD HRTF, inverse-distance, per-player mute/volume), `AcousticOcclusionFilter` (18 kHz -> 900 Hz LPF), `RadioDspProcessor` (300–3400 Hz bandpass, squelch, static, priority ducking), `EnergyZcrVad` & `NoiseGate` | Wave 2 (`f47036e`) | `crates/americasm-voice/src/{dsp,spatial}.rs` | Landed & Verified |
| **V3.6** | Anti-Cheat v2 (`AntiCheatEngine` physics/combat/entity-spam heuristics with teleport/ragdoll/RTT grace, keyed BLAKE3 `SaltedBanMatcher`, 3-minute `QueueGraceTable`) + Masterlist v2 Ed25519 `SignedServerHeartbeat` (120s replay window, `<=1024` players, `HeartbeatAntiSpoofGuard`, tag/region/language sanitization) & `FederatedIdentity` (`discord:`, `steam:`, `github:`, `sso:`) | Waves 2 & 4 (`f47036e`, Wave 4) | `apps/americasm-server/src/anticheat.rs`, `crates/americasm-browser/src/masterlist_v2.rs` | Landed (W2) / Verified (W4) |
| **V3.7** | Cloud Ops & Cross-Platform: multi-arch `Dockerfile`, `docker-compose.yml` (optional Postgres profile), Pterodactyl `PTDL_v2` egg, Grafana dashboard JSON, Bearer-protected Prometheus `GET /metrics`, traversal-safe `VACUUM INTO` SQLite backup, Postgres DSN/schema parity, `americasm://connect/` deep links + zero-UAC HKCU registration, and Proton/Wine/Steam Deck detection + `ProtonFallbackBridge` (`ProtonNativeDx12Fallback`) | Waves 1, 2 & 4 (`57d87dd`, `f47036e`, Wave 4) | `deploy/**`, `apps/americasm-server`, `apps/americasm-installer/src/deeplink.rs`, `crates/americasm-nui/src/proton_fallback.rs` | Landed (W1–W2) / Verified (W4) |

## Wave 4 Highlights (Uncommitted on `feat/v3-dev`)

- **Masterlist v2 & Federated Identity (`crates/americasm-browser/src/masterlist_v2.rs`)**:
  - `SignedServerHeartbeat` using existing workspace `ed25519-dalek` over a domain-separated, length-prefixed canonical payload.
  - Strict verification: `verify_strict`, `|now - timestamp_s| <= 120`, `1 <= max_players <= 1024`, `players <= max_players`, safe UTF-8/ASCII tags (max 8 tags, max 24 chars, zero control/CRLF/markup chars), region/language/endpoint validation.
  - `HeartbeatAntiSpoofGuard`: enforces monotonic timestamps & sequence numbers and rejects sudden player-count spoofing spikes per server key.
  - `FederatedIdentity`: strict parser/formatter for `discord:<digits>`, `steam:<hex>`, `github:<digits>`, and `sso:<provider>:<id>`.
- **Proton / Wine / Steam Deck NUI Fallback (`crates/americasm-nui/src/proton_fallback.rs`)**:
  - `HostEnvSnapshot` / `detect_host_runtime_env()` classifies `NativeWindows | Wine | ProtonSteamDeck` via `WINEPREFIX`, `STEAM_COMPAT_DATA_PATH`, `PROTON_VERSION`, `SteamDeck`, and a crash-safe `ntdll.dll!wine_get_version` export probe on Windows.
  - `ProtonFallbackBridge` selects `FallbackRenderMode::ProtonNativeDx12Fallback` when Edge WebView2 is absent under Wine/Proton and emits deterministic render commands for HUD banners, bounded chat log, expiring toasts, server browser rows, and focus lease state.
- **VFS CDN / Range Streaming & Postgres Parity** (`crates/americasm-vfs`, `apps/americasm-server`, sibling worker `v3-storage-cdn`):
  - HTTP Range streaming, bounded LRU cache, and Postgres DSN/schema parity.

## Remaining Live-RE & Runtime Milestones (Future Sessions)

1. **Live RAGE9 Game-Memory Hooks for V3.2 Sync**:
   - Wire `PedActionStateV2`, `VehiclePhysicsStateV2`, and `EntityAttachmentEdge` from `americasm-client-asi` into verified live RAGE9 locomotion, vehicle physics/siren, and entity attachment AOBs/hooks.
2. **Native DX12 Overlay Consumer for `ProtonFallbackBridge`**:
   - Connect `ProtonFallbackBridge::build_render_commands()` to the client DX12 overlay draw pass and validate end-to-end under Proton Experimental / Steam Deck Game Mode.
3. **Live Multi-Client Soak & Pcap Replay Calibration**:
   - Run 64–256 player synthetic & LAN/WAN soak tests, capture `AMPCAP01` traces, and tune Hermite/SLERP interpolation + Anti-Cheat v2 thresholds against real jitter/packet-loss.
4. **Masterlist v2 Server Ingest & OAuth/OIDC Bridge**:
   - Expose Masterlist v2 heartbeat ingest endpoint using `HeartbeatAntiSpoofGuard` and wire live Discord/Steam/GitHub/SSO OAuth verification into `FederatedIdentity`.
5. **Live PostgreSQL & CDN Integration Tests**:
   - Run end-to-end integration tests against containerized PostgreSQL (`deploy/docker/docker-compose.yml --profile postgres`) and HTTP Range CDN edge caches.
6. **Voice v2 Live Acoustic Raycast Occlusion**:
   - Feed live client world-geometry raycast hits into `AcousticOcclusionFilter` for real-time wall/vehicle muffled voice attenuation.
