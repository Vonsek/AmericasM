# Player & Vehicle Sync, Zero Rubber-Banding, Zero Car Despawn & 32–64 Player Scaling Audit

**Scope:**
- `apps/americasm-server/src/entity_authority.rs`
- `apps/americasm-server/src/server.rs`
- `crates/americasm-client-asi/src/world_sync.rs`

*(Read-only cross-checks performed against `apps/americasm-server/src/{anticheat,config,interest,security}.rs`, `crates/americasm-client-asi/src/{locomotion,runtime}.rs`, and `crates/americasm-proto/src/{client,codec,crypto,reliability}.rs`.)*

---

## Executive Summary

| Pillar | Findings | Fixed in This Pass | Follow-Up (Out-of-Scope File) |
| --- | --- | --- | --- |
| 1. Local/Remote Ped & Vehicle Rubber-Banding | 4 | 3 (`SYNC-RB-01` .. `SYNC-RB-03`) | 1 (`SYNC-RB-04` in `anticheat.rs`) |
| 2. Zero Car Despawn / Flicker / Seat Handoff / Orphan Eviction | 5 | 5 (`SYNC-VEH-01` .. `SYNC-VEH-05`) | 0 |
| 3. 32–64 Player Scaling (MTU, AoI/Interest, State-Bag Join Burst) | 2 | 2 (`SYNC-SCALE-01`, `SYNC-SCALE-02`) | 0 |
| **Total** | **11** | **10 fixed + 8 new regression tests** | **1 documented** |

---

## Pillar 1: Local/Remote Ped & Vehicle Rubber-Banding

### `SYNC-RB-01` (Fixed) — `VehicleInterpBuffer` dead-reckoning backward snapback on stall recovery
- **Location:** `crates/americasm-client-asi/src/world_sync.rs` (`VehicleInterpBuffer::sample`)
- **Root Cause:** When network snapshots stalled past `VEH_INTERP_DELAY_MS` (100 ms), `sample()` linearly extrapolated forward at full velocity (`latest.pos + latest.vel * dt`) up to `VEH_DEAD_RECKON_MAX_MS` (250 ms — up to `7.5 m` at `30 m/s`). When the next snapshot arrived (e.g., driver braked or turned), `render_at = now - 100 ms` immediately fell back into bracketed interpolation `[a, b]`, snapping the vehicle backward instantaneously by several meters.
- **Fix:** Preserved bounded `<= 250 ms` dead-reckoning and added smooth exponential recovery (`tau = 120 ms`) when exiting dead-reckoning back into bracketed interpolation for divergences `0.02..=10.0 m`, eliminating instant backward snapbacks while still snapping genuine `> 10 m` warps.
- **Regression Test:** `world_sync::tests::audit_vehicle_interp_dead_reckoning_recovery_has_zero_backward_snap`

### `SYNC-RB-02` (Fixed) — Local driver vehicle exit snaps car backward by 1 RTT + 100 ms
- **Location:** `crates/americasm-client-asi/src/world_sync.rs` (`RemoteVehicle`, `sync_remote_vehicles`)
- **Root Cause:** While the local player drove a synced vehicle (`local_is_driver && local_veh_ptr == Some(rv.veh_ptr)`), `sync_remote_vehicles` pushed 1-RTT-delayed server-echoed `st.pos` into `rv.interp`. On the very first tick the driver exited, `sync_remote_vehicles` sampled `rv.interp.sample(now)` (now `100 ms + RTT` behind the parked car) and called `engine_set_veh_matrix`, snapping the car backward in front of the player.
- **Fix:**
  1. Added `VehicleInterpBuffer::reset_to(...)` and `RemoteVehicle::{was_local_driver, driver_exit_grace_until}`.
  2. While driving, `rv.last_pos` tracks the live engine position and `rv.interp.push(...)` is skipped.
  3. On `was_local_driver: true -> false`, `rv.interp.reset_to(...)` re-anchors at the live engine pose and arms a `250 ms` grace window ignoring stale `<= 10 m` 1-RTT server echoes.
- **Regression Test:** `world_sync::tests::audit_vehicle_interp_reset_to_prevents_driver_exit_snapback`

### `SYNC-RB-03` (Fixed) — Multi-vehicle `dt_s` cross-contamination & missing `rejected_pos` / `anticheat_v2` sync on snapback
- **Location:** `apps/americasm-server/src/server.rs` (`ClientSlot`, `handle_local_state`, `handle_local_vehicle_state`)
- **Root Cause:**
  1. `ClientSlot::last_vehicle_state_at` was a single `Option<Instant>` shared across all vehicles owned by a client and updated **before** `register_or_update_checked` succeeded. Updating vehicle B right before vehicle A collapsed A's `dt_s` to `0.05 s`, causing false `ImpossibleTeleport` snapbacks.
  2. On `VehicleAuthError::ImpossibleTeleport`, `server.rs` called `set_snap_back_target(prev_pos, ...)` (missing `rejected_pos` and using `Instant::now()` instead of `now`), so 1-RTT in-flight packets were not dropped as `PendingSnapBack` and piled up strikes.
  3. When `ClientGuard` issued a `ForceTeleport` snapback in either `handle_local_state` or `handle_local_vehicle_state`, `self.anticheat_v2` was not granted teleport grace, risking a double-snapback loop when the client complied.
- **Fix:**
  1. Replaced `last_vehicle_state_at` with per-vehicle `last_vehicle_update_at: HashMap<NetEntityId, Instant>`, updated **only** on accepted updates.
  2. Switched vehicle teleport snapback to `set_snap_back_target_with_origin(prev_pos, Some(rejected_pos), now, now + Duration::from_secs(3))`.
  3. Called `self.anticheat_v2.grant_teleport_grace(client_id, snap_pos, now, DEFAULT_TELEPORT_GRACE)` whenever `ClientGuard` issues a snapback.

### `SYNC-RB-04` (Documented Follow-Up — Out of Disjoint File Scope) — `AntiCheatEngine::movement_mode_for_seat` 2 s `OnFoot` hold on vehicle entry
- **Location:** `apps/americasm-server/src/anticheat.rs:307-338` (`SEAT_ENVELOPE_GRACE = 2s`)
- **Observation:** When a player authoritatively enters a vehicle (`None -> Some(veh_id)`), `movement_mode_for_seat` holds the prior `MovementMode::OnFoot` (`max_speed_mps = 14.0`, `base_jitter_m = 6.0`) for **2 full seconds**. Fast sports cars (`coquette4`, `tempesta`, `infernus2`) reach `25–35 m/s` within `1.2–2.0 s`, which can trigger a false `MovementSpeed` `Snapback` when `config.anticheat.enabled` is turned on with default `Snapback` policy.
- **Recommended Follow-Up:** Keep `SEAT_ENVELOPE_GRACE` (`2 s`) strictly on vehicle **exit** (`Some -> None`, where a player ejecting at speed needs the higher envelope), and switch immediately to `GroundVehicle` on server-verified seat **entry** (`None -> Some`, since `try_reserve_seat_checked` already enforces vehicle existence, bucket match, and `<= 15 m` proximity).

*(On-foot ped locomotion audit: `LOCO_HARD_SNAP_DIST_M = 15.0 m`, `LOCO_SMOOTH_TIME_SECS = 0.18 s`, `LOCO_DAMP_MAX_SPEED_MPS = 14.0 m/s`, `LOCO_DAMP_DEADBAND_M = 0.08 m`, `GROUND_Z_PRESERVE_THRESHOLD_M = 2.5 m`, and `ClientGuard` thresholds `MAX_FOOT_SPEED_MPS = 250.0` / `MAX_VEHICLE_SPEED_MPS = 450.0` / `JITTER_ALLOWANCE_M = 35.0 m` were verified clean with zero normal-sprint/driving false positives.)*

---

## Pillar 2: Zero Car Despawn, Flicker, Seat Handoff Drop & Orphan Eviction

### `SYNC-VEH-01` (Fixed) — `release_player_seat` did not refresh `last_active_tick`
- **Location:** `apps/americasm-server/src/entity_authority.rs` (`release_player_seat`)
- **Root Cause:** Exiting a vehicle released the seat without updating `last_active_tick`. A vehicle occupied for longer than `idle_ttl_ticks` without movement updates became immediately eligible for eviction on the very next 5-second housekeeping sweep as soon as the occupant stepped out.
- **Fix:** `release_player_seat` now refreshes `self.last_active_tick.insert(net_id, self.current_tick)`.
- **Regression Test:** `entity_authority::tests::audit_release_seat_refreshes_idle_gc_tick_and_nearby_observer_protects_parked_car`

### `SYNC-VEH-02` (Fixed) — Idle vehicle GC could despawn parked cars in front of active players
- **Location:** `apps/americasm-server/src/entity_authority.rs` (`gc_idle_unoccupied_with_observers`), `apps/americasm-server/src/server.rs` (housekeeping loop)
- **Root Cause:** `gc_idle_unoccupied` had no observer proximity check; parked vehicles at RP hubs/car meets past the 60-minute TTL could vanish right in front of standing players.
- **Fix:** Added `gc_idle_unoccupied_with_observers(..., observers, ONESYNC_ZONE_RADIUS_M)` which protects any unoccupied vehicle with a same-bucket observer within `160 m` and refreshes its `last_active_tick`.
- **Regression Test:** `entity_authority::tests::audit_release_seat_refreshes_idle_gc_tick_and_nearby_observer_protects_parked_car`

### `SYNC-VEH-03` (Fixed) — Unowned vehicle claim gave up when nearest player was at quota; Infinity migration lacked seated-driver & quota guards
- **Location:** `apps/americasm-server/src/entity_authority.rs` (`check_distance_migrations_in_bucket_into`, `check_infinity_migrations_with_epoch`, `nearest_eligible_player_in_bucket`)
- **Root Cause:**
  1. In `check_distance_migrations_in_bucket_into`, if the single nearest player to an unowned vehicle was at `MAX_VEHICLES_PER_PLAYER`, it aborted instead of falling back to the nearest under-quota peer.
  2. In `check_infinity_migrations_with_epoch`, vehicles lacked both the `own-01` seated-driver guard (risking mid-drive ownership rip) and the `MAX_VEHICLES_PER_PLAYER` quota guard on unowned claims.
- **Fix:** Added `nearest_eligible_player_in_bucket` (filtering out at-quota players) and applied both the seated-driver guard and quota guard in `check_infinity_migrations_with_epoch`.
- **Regression Tests:**
  - `entity_authority::tests::audit_unowned_claim_falls_back_to_second_nearest_under_quota`
  - `entity_authority::tests::audit_infinity_migration_protects_seated_driver_and_respects_quota`

### `SYNC-VEH-04` (Fixed) — OneSync ambient sweep destroyed recently-promoted and recently-exited local vehicles
- **Location:** `crates/americasm-client-asi/src/world_sync.rs` (`step_onesync_ambient_vehicles`, `should_sweep_ambient_vehicle`)
- **Root Cause:** When `world:pop_owner == false` (any 2+ player zone), the 1 Hz ambient cleanup loop destroyed any `VEH_POOL` vehicle not yet in `self.vehicles` and not equal to `local_veh_ptr`. This destroyed cars that this client just promoted (before server echo arrived) or just exited (before `try_adopt_matching_local_vehicle` bound them).
- **Fix:** Extracted `should_sweep_ambient_vehicle(...)` and protected `local_veh_ptr`, tracked `self.vehicles`, `self.promoted_local_vehs`, and `self.last_local_veh_ptr` (5-second post-exit grace).
- **Regression Test:** `world_sync::tests::audit_ambient_sweep_protects_promoted_and_recently_exited_vehicles`

### `SYNC-VEH-05` (Fixed) — Stale vehicle cleanup could destroy the local driver's vehicle during a transient snapshot gap
- **Location:** `crates/americasm-client-asi/src/world_sync.rs` (`sync_remote_vehicles`)
- **Root Cause:** If a transient network drop exceeded `CLIENT_VEHICLE_STALE_TTL` (10 s) or the server evicted a vehicle while the local player was actively driving it, `sync_remote_vehicles` called `engine_destroy_vehicle(base, ws, rv.veh_ptr)` out from under the local driver.
- **Fix:** When `local_is_driver && local_veh_ptr == Some(rv.veh_ptr)`, untrack `rv` and record `last_local_veh_ptr` without calling `engine_destroy_vehicle`, allowing seamless local continuation and re-registration.

---

## Pillar 3: High-Player-Count Scaling (32–64 Players)

### `SYNC-SCALE-01` (Fixed) — Stationary vehicles broadcast at full 25 Hz and bypassed per-client egress budget
- **Location:** `apps/americasm-server/src/server.rs` (`CompactVehicleBuffers`, `vehicle_state_changed`, `broadcast_snapshots_and_vehicles`, `send_compact_vehicles_for_client`)
- **Root Cause:** Unlike player snapshots (which throttle idle peers to `IDLE_HEARTBEAT_DIVISOR = 15` and enforce `max_egress_bytes_per_sec`), `send_compact_vehicles_for_client` transmitted every near vehicle at full 25 Hz forever even when parked/stationary, and ignored `client.egress_budget_bytes` / `client.egress_bytes_sent`. At 64 players with 64 parked cars in a hub, stationary vehicles alone consumed ~54 KB/s per client (~3.5 MB/s server egress).
- **Fix:**
  1. Added per-vehicle dirty tracking (`last_broadcast_vehicles` + `vehicle_state_changed`).
  2. Throttled stationary (`!is_dirty`) vehicles to `IDLE_HEARTBEAT_DIVISOR = 15` ticks (~0.6 s at 25 Hz — 16× faster than `CLIENT_VEHICLE_STALE_TTL = 10 s`, and phase-aligned with `VEHICLE_MODEL_REFRESH_DIVISOR = 60`), cutting parked-car egress by ~93%.
  3. Enforced `max_egress_bps` / `client.egress_budget_bytes` and debited `client.egress_bytes_sent` inside `send_compact_vehicles_for_client`.
- **Regression Test:** `server::tests::audit_vehicle_state_changed_throttles_stationary_parked_cars`

### `SYNC-SCALE-02` (Fixed) — Unpaced join-burst could exceed `ReplayWindow::WINDOW_SIZE = 256` on populated 64-player servers
- **Location:** `apps/americasm-server/src/server.rs` (`finalize_client_join`, `drain_pending_join_msgs`, `JOIN_INITIAL_BURST_PACKETS`, `JOIN_DRAIN_PER_TICK`)
- **Root Cause:** On a 64-player server with 128–256 vehicles, 100+ world props, and 64 player state bags, `finalize_client_join` synchronously blasted `Welcome` + 55 overflow `PlayerJoin` + `ResourceManifest` + 100+ `StateBagBatch` + `DoorState` datagrams in a single tight loop. Exceeding 256 datagrams before the first ACK risks advancing past `ReplayWindow::WINDOW_SIZE = 256` under UDP reordering and overflowing OS `SO_RCVBUF`.
- **Fix:** Capped the synchronous join burst to `Welcome` + `JOIN_INITIAL_BURST_PACKETS = 48` packets and queued the tail in `ClientSlot::pending_join_msgs`, drained smoothly at `JOIN_DRAIN_PER_TICK = 24` packets/tick (~600 pkt/s at 25 Hz; 200 packets finish in ~280 ms with zero replay-window or socket-buffer overflow).
- **Regression Test:** `server::tests::audit_join_burst_pacing_caps_initial_burst_below_replay_window`

---

## Verification

- `$env:RUSTC_WRAPPER = ''`
- `cargo clippy -p americasm-server -p americasm-client-asi --all-targets -- -D warnings`: **PASS (0 warnings)**
- `cargo test -p americasm-server -p americasm-client-asi`: **295 passed, 0 failed, 1 ignored** (`americasm-client-asi`: 109/109; `americasm-server`: 186/186 + 1 ignored release bench, including all 8 new regression tests and 32/64-client soak tests).
