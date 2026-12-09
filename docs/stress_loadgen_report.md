# AmericasM LMP2/LMP3 Multi-Client UDP Stress & Rubber-Banding Verification Report

**Base Commit:** `531defe` (`feat/v3-dev`, edits left uncommitted in `K:\AmericasM-v3` per coordinator handoff)  
**Subcommand:** `americasm-cli stress --addr <host:port> --clients <N> --duration <secs>`  
**Implementation:** `tools/americasm-cli/src/stress.rs`, wired in `tools/americasm-cli/src/lib.rs` and `tools/americasm-cli/src/main.rs`  
**New Cargo Dependencies:** `0` (uses existing `americasm-proto`, `clap`, and `std`; `#![forbid(unsafe_code)]`)

---

## 1. Architecture & Verification Design

- **Independent Encrypted Clients:** Each of the `N` clients generates its own unique Ed25519 `PlayerIdentity`, binds its own non-blocking `UdpSocket`, and completes a full LMP2/LMP3 X25519 + Ed25519 + ChaCha20-Poly1305 AEAD handshake via `americasm_proto::ClientTransport`.
- **Rate-Limit-Safe Ramp-Up:** Connects an initial burst of 5 clients immediately, then staggers remaining clients at `--ramp-ms 520` (default) so loopback stress runs stay cleanly under the server's per-IP 4 handshakes/sec token bucket (`RateLimitPolicy::default()`) while already-connected clients remain live and moving at 25 Hz.
- **Smooth Circular Motion (25 Hz):** All `N` clients orbit a 25 m radius circle centered at `(100, 100, 10)` (diameter 50 m, well inside `NEAR_RADIUS_M = 120 m`) at `6.0 m/s` tangential speed (~`0.24 m` per 40 ms tick), evenly phase-spaced around the ring.
- **Periodic Reliable Traffic:** During steady-state, each client sends a chat message every 3 s and updates its own replicated state bag (`player:custom:stress_seq`) every 2 s.
- **Rubber-Banding & Discontinuity Detection (`SnapshotMotionTracker`):**
  - Deduplicates and inspects every chronological remote player snapshot from `RemotePlayer::snapshots_iter()` plus any server-issued `ForceTeleport` directives.
  - Flags a **rubber-banding snapback** whenever backward displacement projected onto the remote player's established travel direction exceeds `--snapback-threshold-m` (default `0.5 m`), either in a single tick or accumulated across consecutive backward ticks.
  - Flags a **position discontinuity** whenever single-step 3D displacement exceeds `--discontinuity-threshold-m` (default `3.0 m`).
  - Exits non-zero if any client fails handshake, is not AEAD-encrypted, disconnects unexpectedly, or detects any rubber-banding snapback or `ForceTeleport`.

---

## 2. Static & Unit Verification

Commands run in `K:\AmericasM-v3` with `$env:RUSTC_WRAPPER = ''`:

- `cargo clippy -p americasm-cli --all-targets -- -D warnings` — **PASS** (0 warnings)
- `cargo test -p americasm-cli` — **PASS** (`14/14`: 6 new unit tests in `stress::tests` + 8 existing integration tests in `tests/cli_tests.rs`)
- `cargo build --release -p americasm-cli -p americasm-server` — **PASS**

---

## 3. Live Multi-Client Stress Benchmarks

**Server Configuration:** `americasm-server.exe --bind 127.0.0.1:30129 --profile high --max-players 64 --tick-rate 25 --web-panel-bind off --non-interactive` (isolated temp working directory per tier; port `30129` to avoid colliding with `30120`).  
**Client Configuration:** `americasm-cli.exe stress --addr 127.0.0.1:30129 --clients <N> --duration 15` (release builds, 25 Hz movement, 15 s steady-state measurement after full N-client ramp-up and 350 ms orbit warm-up).

### Summary Table

| Metric | 16 Clients | 32 Clients | 60 Clients |
|---|---:|---:|---:|
| **Verdict (Exit Code)** | **PASS (0)** | **PASS (0)** | **PASS (0)** |
| Connected / Requested | 16 / 16 | 32 / 32 | 60 / 60 |
| AEAD Encrypted | 16 / 16 | 32 / 32 | 60 / 60 |
| Handshake Failures | 0 | 0 | 0 |
| Unexpected Disconnects | 0 | 0 | 0 |
| Ramp / Steady Duration (ms) | 6,087 / 15,000 | 14,432 / 15,002 | 29,042 / 15,000 |
| Local State Updates Sent | 5,808 | 11,712 | 21,660 |
| Snapshot Events Received | 6,000 | 12,000 | 44,909 |
| Remote Samples Checked | 89,964 | 371,633 | 1,324,250 |
| Chat Sent / Received (Fanout) | 80 / 1,280 (100%) | 160 / 5,120 (100%) | 300 / 18,000 (100%) |
| State Bags Sent / Deltas Rx | 128 / 2,048 (100%) | 256 / 8,224 (100%) | 480 / 28,800 (100%) |
| **Rubber-Band Snapbacks (>0.5 m)** | **0** (max 0.000 m) | **0** (max 0.000 m) | **0** (max 0.000 m) |
| **ForceTeleports Received** | **0** | **0** | **0** |
| **Position Discontinuities (>3.0 m)** | **0** (max step 0.256 m) | **0** (max step 0.259 m) | **0** (max step 0.276 m) |
| Avg Downlink Packet Loss | 0.57% | 0.28% | 0.14% |
| Avg Rx Packets/sec/Client | 33.2 pkt/s | 39.1 pkt/s | 73.8 pkt/s |
| **RTT min / p50 / p95 / p99 / max (ms)** | **2 / 2 / 2 / 2 / 3** | **2 / 2 / 4 / 5 / 6** | **2 / 4 / 8 / 10 / 13** |
| RTT Samples (`n`) | 480 | 960 | 1,800 |

> **Note on `max_packet_loss_pct` (~65–67% on initial sample):** `ClientTransport::packet_loss_pct()` computes missing bits over the 64-tick sliding window `min(last_rx_snapshot_tick, 64)`. Because the server's global `server_tick` is already `> 64` when the final staggered client joins at the end of ramp-up, that client's first 500 ms telemetry sample only has ~21 ticks in its 64-tick history (`~43/64 = 67.2%`), after which its window fills and steady-state downlink loss settles to `0.00%` (reflected in the `0.14%–0.57%` overall average).

---

## 4. Raw JSON Receipts

### 16 Clients
```json
{"verdict":"PASS","addr":"127.0.0.1:30129","clients_requested":16,"clients_connected":16,"clients_encrypted":16,"handshake_failures":0,"unexpected_disconnects":0,"ramp_duration_ms":6087,"steady_duration_ms":15000,"tick_hz":25,"state_updates_sent":5808,"snapshots_received":6000,"remote_samples_checked":89964,"chat_sent":80,"chat_received":1280,"state_bags_sent":128,"state_bag_deltas_received":2048,"rubberband_snapbacks":0,"force_teleports_received":0,"max_snapback_m":0.0000,"position_discontinuities":0,"max_step_m":0.2557,"avg_packet_loss_pct":0.573,"max_packet_loss_pct":67.188,"avg_rx_pps":33.21,"rtt_samples":480,"rtt_min_ms":2,"rtt_p50_ms":2,"rtt_p95_ms":2,"rtt_p99_ms":2,"rtt_max_ms":3}
```

### 32 Clients
```json
{"verdict":"PASS","addr":"127.0.0.1:30129","clients_requested":32,"clients_connected":32,"clients_encrypted":32,"handshake_failures":0,"unexpected_disconnects":0,"ramp_duration_ms":14432,"steady_duration_ms":15002,"tick_hz":25,"state_updates_sent":11712,"snapshots_received":12000,"remote_samples_checked":371633,"chat_sent":160,"chat_received":5120,"state_bags_sent":256,"state_bag_deltas_received":8224,"rubberband_snapbacks":0,"force_teleports_received":0,"max_snapback_m":0.0000,"position_discontinuities":0,"max_step_m":0.2591,"avg_packet_loss_pct":0.282,"max_packet_loss_pct":67.188,"avg_rx_pps":39.07,"rtt_samples":960,"rtt_min_ms":2,"rtt_p50_ms":2,"rtt_p95_ms":4,"rtt_p99_ms":5,"rtt_max_ms":6}
```

### 60 Clients
```json
{"verdict":"PASS","addr":"127.0.0.1:30129","clients_requested":60,"clients_connected":60,"clients_encrypted":60,"handshake_failures":0,"unexpected_disconnects":0,"ramp_duration_ms":29042,"steady_duration_ms":15000,"tick_hz":25,"state_updates_sent":21660,"snapshots_received":44909,"remote_samples_checked":1324250,"chat_sent":300,"chat_received":18000,"state_bags_sent":480,"state_bag_deltas_received":28800,"rubberband_snapbacks":0,"force_teleports_received":0,"max_snapback_m":0.0000,"position_discontinuities":0,"max_step_m":0.2760,"avg_packet_loss_pct":0.145,"max_packet_loss_pct":65.625,"avg_rx_pps":73.79,"rtt_samples":1800,"rtt_min_ms":2,"rtt_p50_ms":4,"rtt_p95_ms":8,"rtt_p99_ms":10,"rtt_max_ms":13}
```
