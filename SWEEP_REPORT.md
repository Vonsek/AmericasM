# AmericasM Sweep Report

- **Base SHA:** `f29dfa81f83ad43d0aca26cb42a42b7cb2445b60` (`dev`)
- **Author:** `Vonsek <45567075+Vonsek@users.noreply.github.com>`
- **Commits:** 45 code/docs/test commits + report commits (47 total on base, linear history, zero sync files touched)
- **Status:** Post-review fixes verified across all 11 modified crates (not pushed)

## Scope & Off-Limits Compliance

- Off-limits sync files verified untouched in `git diff --name-only f29dfa81..HEAD`: `world_sync*`, `projectile_sync*`, `prop_sync*`, `crates/americasm-proto/src/{client,sync,action_sync,combat_sync,explosion_sync}.rs`.
- Flat industrial CSS check: **0** `gradient(` matches across `resources/`.
- Public script APIs / FiveM compatibility functions removed: **0**.
- Unused direct dependencies / unused `[workspace.dependencies]` across all 27 crates (163 dep entries): **0** (`--force-warn=unused_crate_dependencies` emitted 0 warnings; `Cargo.lock` has 228 packages / 221 unique names, 6 multi-version transitive crates).

## Summary of Changes (34 commits)

### Server 1024p Scaling & Hardening (`apps/americasm-server/`, `apps/americasm-webpanel/`)
| Subject | Risk | Details |
|---|---|---|
| `fix(webpanel): reject CRLF and control chars in upstream request line and bearer token` | Low | Rejects control chars/whitespace in `method`/`path` and control chars in `bearer_token` before opening an upstream socket. |
| `fix(server): validate chunk size digits and trailing CRLF in http_fetch` | Low | Rejects signed chunk sizes (`+4`/`-4`) via strict ASCII hex digit check and verifies trailing CRLF after each chunk payload. |
| `fix(server): harden upload path checks against Windows extension bypasses and ADS` | Low | Rejects NTFS ADS colons (`:`), empty trimmed segments, and checks `BLOCKED_UPLOAD_EXTENSIONS` after trimming trailing `.`/` `. |
| `perf(server): index compact snapshot buffers and split fanout chunks from tail` | Low | Dense indexing for actor/vehicle compact snapshot buffers (`CompactActorBuffers::id_to_idx`, `CompactVehicleBuffers` below 16,384) and tail-split chunking in `ClientTable`; preserves exact sort order and chunk boundaries. Adds unit tests and ignored `--release` 1024p benchmarks. |

### Client FFI Crash-Proofing, Security & Memory (`crates/americasm-client-asi/`, `crates/americasm-hook/`, `crates/americasm-nui/`)
| Subject | Risk | Details |
|---|---|---|
| `feat(hook): add ffi_guard_else with a lazily computed fallback` | Low | Adds lazy-fallback panic containment helper with regression test. |
| `fix(client-asi): keep panics out of the input and UI panel hooks` | Low | Wraps `GetAsyncKeyState`/`GetRawInputData` hooks and `on_panel_call`/`on_prompt_call` vtable thunks with `ffi_guard_else`/`ffi_guard`. |
| `fix(client-asi): contain panics in DllMain and the crash handlers` | Low | Wraps client `DllMain`, `veh_handler`, `unhandled_filter`, and minidump callback with panic containment. |
| `fix(nui): no panic across the WebView2 COM boundary and no double borrow in the STA window procedure` | Low-Medium | Wraps WebView2 COM `CallbackHandler::invoke` (`E_FAIL`) and `sta_wndproc` (`DefWindowProcW`); replaces `rt.borrow_mut()` with `with_runtime_if_idle` to prevent nested pump re-entrancy panics. |
| `fix(client-asi): stop the native trace seen-sets growing for the whole session` | Low | Checks per-native line budget before inserting into `HashSet<u64>` in `story_guard::on_guarded_native` and `ability_probe`. |
| `fix(client-asi): keep each resource's persistent KVP file separate` | Medium | Adds 16-hex BLAKE3 suffix for non-plain, >64-char, or Windows device-name resource names to prevent cross-resource/server KVP file collisions. Existing plain-named bundled resources are unaffected. |
| `chore(client-asi): drop unused notification summary helper and protagonist hash constants` | None | Removes 3 provably dead items. |

### Runtimes, Resources & Scripting (`crates/americasm-resources/`, `crates/americasm-scripting/`, `crates/americasm-script-*`, `crates/americasm-typescript/`)
| Subject | Risk | Details |
|---|---|---|
| `fix(script-cs): harden FFI boundaries and surrogate JSON decoding` | High | Null out-pointer checks, negative length rejection, `i32::try_from` bounds, canonical `root_dir` confinement, `catch_unwind` around `text_at`, strict surrogate validation. |
| `fix(script-wasm): cap control nesting depth and instruction count` | High | Bounds `decode_code_body` (`MAX_CONTROL_DEPTH = 256`, `MAX_CODE_INSTRS = 262_144`). |
| `fix(script-node): bound IPC line lengths and guard __proto__ in dec` | High | Caps stdout at 16 MiB / stderr at 16 KiB via `read_line_bounded`; uses `Object.defineProperty` for `__proto__`. |
| `fix(scripting): prevent UTF-8 slice panic and validate surrogates in JSON parser` | High | Slices raw bytes in `parse_hex4`, decodes valid surrogate pairs, rejects unpaired surrogates, requires quoted object keys. |
| `fix(resources): stream-hash bundle trees and validate stream dirs early` | Medium | Streams BLAKE3 hashes via `update_reader`, validates `[stream].dirs` and rejects symlinked roots before walking, deduplicates assets via `HashSet`. |
| `fix(typescript): stream cache-key hashing and skip Windows reparse points` | Low | Streams serialized compiler inputs into `blake3::Hasher` via `serde_json::to_writer`; skips Windows reparse points. |
| `fix(script-lua): verify func-ref owner and avoid metadata leak on failed load` | Medium | Checks owning resource on proxy mint/call with saturating refcount; inserts metadata only after DB-prefix and source checks succeed. |
| `perf(resources): parallelize discovery, reuse canon root and hash buffer, pre-expand globs` | Low | Parallelizes `ResourceCatalog::refresh` (up to 8 threads, deterministic order), canonicalizes resource roots once, reuses thread-local 64 KiB hash buffer, pre-expands brace patterns. |
| `perf(script-js): fast-exit unhandled events and avoid cloning VM keys` | Low | Checks handler presence before converting `ScriptValue` args, iterates `self.vms` directly, converts args lazily. |
| `perf(script-lua): single-pass array conversion and raw_set on new tables` | Low | Speculatively collects sequential `1..=N` Lua arrays in one `pairs()` pass and uses `raw_set` on freshly created tables. |
| `perf(script-wasm): iterate instances directly on event dispatch` | Low | Eliminates per-event `Vec<String>` clone of WASM resource names. |
| `chore(script-wasm): satisfy clippy::same_item_push in nesting test` | None | Clippy cleanup. |
| `chore(script-lua): satisfy clippy::op_ref in func_ref` | None | Clippy cleanup. |

### Launcher, CLI, Pcap & CI (`.github/workflows/`, `apps/americasm-installer/`, `tools/americasm-cli/`, `tools/americasm-pcap/`)
| Subject | Risk | Details |
|---|---|---|
| `fix(pcap): cap .ampcap file size in read_ampcap_file` | Low | Bounds disk reads to 64 MiB (`MAX_PCAP_FILE_BYTES`) via metadata + `File::take`. |
| `perf(launcher): read appdata launcher config once in State::new` | Low | Eliminates redundant synchronous config JSON reads/parses (up to 3 -> 1). |
| `test(cli): poll instead of fixed 80ms sleep for timeout callback` | Low | Replaces fixed 80 ms sleep with bounded 2 s poll loop. |
| `ci(release): reuse compiled release binaries and skip unused dotnet setup` | Low | Invokes prebuilt `--target x86_64-pc-windows-msvc` binaries directly in `ci-release.yml` and `experimental.yml`; gates `setup-dotnet` on `matrix.cross == false`. |
| `perf(launcher): reuse resolved AppDataLayout in State::new` | Low | Reuses resolved `AppDataLayout` (5 -> 1 calls). |

### Documentation & API Reference (`README.md`, `docs/`, `sdk/`, `dotnet/`, `crates/americasm-scripting/`, `tools/americasm-api-docgen/`)
| Subject | Risk | Details |
|---|---|---|
| `fix(docgen): normalize line endings in --check mode` | Low | Normalizes CRLF to LF in `--check` mode so Windows checkouts pass while catching real drift. |
| `docs(readme): update version to 3.6.0, resource count to 57, and drop broken discord badge` | Low | Aligns README with `Cargo.toml` (3.6.0) and `resources/` (57); removes broken `docs/media/discord.svg` link. |
| `docs(resource-toml): fix invalid hud collapse_policy example` | Low | Replaces `"collapse"` with `"collapse-on-pause"` and documents valid values/aliases against `manifest.rs`. |
| `docs: remove stale orphaned CTA_LUA_API.md` | Low | Removes unreferenced 163 KB legacy doc superseded by `docs/AMERICASM_LUA_API.md`. |
| `docs(api): document 35 missing Lua globals and regenerate API reference` | Low | Adds all 35 registered Lua globals (incl. 6 previously undocumented anywhere) to `BUILTIN_API_DOCS`; bindings **335 -> 370** across `docs/`, `sdk/`, and `dotnet/AmericasM.Runtime/API.g.cs`. |

### Review Follow-up Fixes (11 commits)
| Commit | Subject | Risk | Details |
|---|---|---|---|
| `b0126483` | `fix(nui): defer re-entrant WM_APP_NUI_CMD drain instead of reposting` | Low | Uses thread-local `CMD_DRAIN_DEFERRED` flag instead of busy-spin `PostMessageW`; drains once when outer borrow finishes or on `FOLLOW_TIMER_ID`. |
| `7b4a93b7` | `fix(client-asi): separate KVP hash suffix with dot to block forged-name collisions` | Medium | Uses `.` separator outside `[A-Za-z0-9_-]` so plain names can never collide with hashed non-plain, device, or >64-char KVP filenames; adds forged-name tests. |
| `e455a5dd` | `fix(client-asi): avoid loader-lock allocation in DllMain and double GetRawInputData call` | Low | Raw `catch_unwind` in `DllMain` (zero allocation/I/O under loader lock); single `GetRawInputData` call outside `ffi_guard`. |
| `419e0670` | `fix(script-lua): validate table key before converting value in single-pass conversion` | Low | Validates table keys before recursing on values to avoid errors/`FuncRef` leaks on skipped keys while preserving `MAX_LUA_CONVERT_NODES`; adds 4 unit tests. |
| `081a3a81` | `fix(json): reject signed and non-hex \uXXXX escapes in scripting and script-cs parsers` | Low | Enforces `is_ascii_hexdigit` in `parse_hex4` and `hex4`; adds tests rejecting `\u+041`, `\u-041`, and `\u 041` in both crates. |
| `395a849c` | `fix(script-node): handle exact-cap CRLF lines and close bridge on truncated stdout frames` | Low | Tracks trailing CR across buffer boundaries so exact-cap CRLF lines succeed; logs diagnostic to `stderr` and closes reader on oversized stdout frames; adds CRLF and `__proto__` tests. |
| `af0efc21` | `docs(api): fix RegisterTypedNetEvent callback argument order and regenerate outputs` | Low | Updates `RegisterTypedNetEvent` example to `function(payload, src)` and clarifies server/client callback args; regenerates `docs/`, `sdk/`, and `dotnet/AmericasM.Runtime/API.g.cs`. |
| `5410f3b8` | `test(webpanel): assert InvalidInput error kind in CRLF rejection test` | Low | Asserts `io::ErrorKind::InvalidInput` for CRLF, space, DEL, and NUL inputs instead of `.is_err()`. |
| `3629ef31` | `fix(resources): surface parallel refresh panics and confine intermediate stream dir links` | Low | Records `ResourceError::Io` on parallel worker panic; canonicalizes `root_dir` and `start` in `expand_stream_dirs` and checks containment; adds 3 unit tests. |
| `024c3f49` | `fix(script-js): clear event_canceled after dispatch and tighten fast-exit and target lookup` | Low | Clears `vm.event_canceled` after VM dispatch, simplifies `!any_handler` guard, and uses direct `self.vms.get_mut(only)` lookup; adds regression test. |
| `2d67c0dd` | `test: add regression tests for func_ref, metadata, typescript, script-cs, and upload paths` | Low | Adds tests for func-ref owner mismatch, non-leaking Lua load metadata, streaming TS cache-key equivalence + link skipping, `load_in_root` outside-root rejection (checked before runtime init), and empty-after-trim upload path segments. |

## Measured Before / After Gains (`--release`)

| Area | Metric | Before | After | Speedup / Delta |
|---|---|---:|---:|---:|
| Server 1024p (`1024p/1000v/scoped=64`) | `actor_gather` (p50) | `3415.5 us` | `47.6 us` | **71.8x** |
| Server 1024p (`1024p/1000v/scoped=64`) | `veh_gather` (p50) | `4435.5 us` | `50.1 us` | **88.5x** (**7.75 ms/tick** saved combined) |
| Server 1024p | `actor_resv` (`has_other_actor_in_bucket`) | `0.5 us` | `0.3 us` | **1.7x** (O(N) -> O(1) worst case) |
| Server 1024p | `take_chunks` (1024 x 1 KB model; real slot 3928 B) | `245.9 us` | `212.4 us` | **1.2x** |
| Client native trace (2 h @ 100 fps model) | ns/call after budget | `83.4 ns` | `0.2 ns` | **417x** (`2.16M -> 40` entries) |
| Resources | `resources_refresh` (57 bundled) | `46.322 ms` | `11.972 ms` | **3.87x** |
| JS runtime | `js_dispatch_miss` (20 VMs) | `2264.9 ns` | `59.9 ns` | **37.8x** |
| JS runtime | `js_dispatch_hit` (20 VMs) | `3552.5 ns` | `477.0 ns` | **7.45x** |
| Lua runtime | `lua_convert_arr50` | `6.03 us` | `4.66 us` | **1.29x** |
| WASM runtime | `wasm_dispatch_miss` (10 instances) | `559.4 ns` | `13.2 ns` | **42.4x** |
| Launcher startup | `State::new` config + layout init | `331.89 us` | `99.64 us` | **3.33x** (-232.25 us) |

Reverted experiment: `world_facets` `HashSet<u32>` (`4.3 -> 5.0 us`, 0.9x) was reverted because SipHash overhead exceeded linear scan on early hits.

End-to-end 1024p compact fanout (`bench_1024p_compact_fanout`, includes AEAD + loopback UDP): `total_fanout_p50 = 11416.7 us` (initial), `12138.1 us` (rerun), `sent_pkts = 41048`. Caveat: `bench_1024p_compact_fanout` reuses a single `ClientSlot` across all 1,024 iterations (sharing `seen_peers`/`peer_priority`/`seen_vehicles`/`vehicle_priority` and staying hot in L1 cache rather than exercising 1,024 distinct ~4 KB slots); `bench_1024p_before_vs_after_hot_paths` accurately isolates the gather/reserve/split improvements.

## Binary Sizes (`--release`, `debug = "line-tables-only"`, `lto = "thin"`, `codegen-units = 1`)

| Binary | Size (bytes) | Size (MiB) | PDB (MiB) |
|---|---:|---:|---:|
| `AmericasM-Setup.exe` | 5,843,456 | 5.57 | 15.77 |
| `americasm-diag.exe` | 964,096 | 0.92 | 3.69 |
| `americasm-assetconv.exe` | 593,920 | 0.57 | 2.46 |
| `americasm-pcap.exe` | 783,360 | 0.75 | 3.29 |
| `americasm-cli.exe` | 15,630,848 | 14.91 | 39.14 |

## Post-Review Verification Results

- `cargo clippy --locked -p americasm-nui -p americasm-client-asi -p americasm-script-lua -p americasm-scripting -p americasm-script-cs -p americasm-script-node -p americasm-script-js -p americasm-resources -p americasm-typescript -p americasm-webpanel -p americasm-server --all-targets -- -D warnings`: **PASS** (exit 0)
- `cargo test --locked -p <all 11 modified crates> --lib -- --test-threads=1`: **2,137 passed, 0 failed, 12 ignored** (exit 0)
  - `americasm-client-asi`: 1,270 passed, 0 failed, 7 ignored
  - `americasm-nui`: 30 passed, 0 failed
  - `americasm-resources`: 61 passed, 0 failed
  - `americasm-script-cs`: 6 passed, 0 failed
  - `americasm-script-js`: 18 passed, 0 failed
  - `americasm-script-lua`: 91 passed, 0 failed
  - `americasm-script-node`: 3 passed, 0 failed
  - `americasm-scripting`: 85 passed, 0 failed
  - `americasm-server`: 532 passed, 0 failed, 5 ignored
  - `americasm-typescript`: 3 passed, 0 failed
  - `americasm-webpanel`: 38 passed, 0 failed
- `tools/gen-api.sh --check`: **PASS** (`Generated API files are up to date.`, exit 0)
- `tools/ci/check-traces.sh f29dfa81..HEAD`: **PASS** (exit 0, zero AI attributions or forbidden names)

## Prior Full Windows Workspace Gate Results (pre-follow-up baseline `b3576d74`)

- `cargo clippy --locked --workspace --all-targets -- -D warnings`: **PASS** (exit 0)
- `cargo test --locked --no-fail-fast --workspace -- --test-threads=1` (skipping the 3 CI-skipped WAN soak tests): **4,151 passed, 0 failed, 28 ignored** across **236 suites** (exit 0)
- `cargo run --locked -p americasm-cli -- validate resources`: **PASS** (exit 0)
- `cargo run --locked -p americasm-cli -- conflicts resources`: **PASS** (exit 0)
- `cargo run --locked --release -p americasm-cli -- test resources --profile --budget-ms 0.02`: **57/57 passed, 0 failed** (exit 0)
- `tools/gen-api.sh --check`: **PASS** (`Generated API files are up to date.`, exit 0)
- `tools/ci/check-traces.sh f29dfa81..HEAD`: **PASS** (exit 0, zero AI attributions or forbidden names)

## Unverified Items

- Live-game behavior of the new client/NUI FFI panic guards (requires isolated hidden-desktop game run).
- Live client FPS measurement toward 200 FPS (no live game frame-time harness used in this sweep).
- Full multi-process 1024-client live UDP soak and the 3 CI-skipped WAN soak tests (`v3_128_bot_wan_impaired_soak_exit_gates`, `v3_256_bot_wan_impaired_soak_exit_gates`, `soak_32_clients_wan_3pct_loss_100ms_rtt_jitter_reordering_and_nat_rebind`).
- Interactive browser inspection of `--html-site` output and external `https://` URL reachability.
- Existing resources whose names contain characters outside `[A-Za-z0-9_-]` (or >64 chars / Windows device names) will start a new `.`-suffixed hashed KVP file (old file remains on disk; all bundled resources use plain names).
