# Host Integration Guide

AmericasM separates multiplayer transport, server logic, and Lua 5.4 scripting from the host binary. Any x86-64 host runtime or fork can integrate AmericasM in one of two ways: loading the standalone `americasm.asi` plugin with a runtime `americasm-signatures.toml` profile, or linking `americasm-proto` directly inside the host process.

## 1. Standalone plugin integration (`americasm.asi` + `americasm-signatures.toml`)

Build the client DLL from the workspace root:

```powershell
cargo build --release -p americasm-client-asi
```

Copy `target\release\americasm.dll` into the host's plugin directory as `americasm.asi`, then place `americasm-signatures.toml` beside it (or set `AMERICASM_SIGNATURES_PATH` / legacy `CTA_SIGNATURES_PATH`; legacy `cta-signatures.toml` is also accepted).

### Singleplayer isolation gate

`americasm.asi` stays dormant on startup unless multiplayer is explicitly enabled by one of:

- Environment variable `AMERICASM_MP=1` (or legacy `CTA_MP=1` / `LARP_MP=1`)
- An empty marker file named `americasm-mp.enabled` (or legacy `cta-mp.enabled`) next to `americasm.asi`

When none of those are present, `DllMain` returns without spawning background threads, touching host memory, or opening sockets.

### Runtime signature profile (`americasm-signatures.toml`)

The root [americasm-signatures.toml](../americasm-signatures.toml) lists 56 masked x86-64 AOB patterns using generic symbol names and `??` wildcards for rel32/disp32 operands. `americasm-aob::SignatureProfile::from_toml_file` parses the profile and validates every pattern before scanning.

Each `[[signatures]]` entry supports three resolution modes:

| `resolve` | Required keys | Result |
|---|---|---|
| `"direct"` | `offset` (default `0`) | `match_rva + offset` |
| `"rip_rel32"` | `disp_offset`, `instr_end_offset` | `match_rva + instr_end_offset + i32_le(match + disp_offset)` |
| `"call_rel32"` | `call_offset` (default `0`) | Target of the `0xE8` call instruction at `match + call_offset` |

`Pattern::parse_tls_safe` automatically wildcards 9-byte `mov r64, gs:[0x58]` sequences so patterns still resolve on host runtimes that rewrite TLS slots. If any required pattern is missing or matches more than once, `americasm-aob` returns an explicit error and `americasm.asi` stays unattached instead of patching an unknown address.

### C-ABI exports

Hosts that map a target PE image in memory can call `americasm.asi` directly through its exported C ABI (`crates/americasm-client-asi/src/lib.rs`):

- `cta_mp_attach(base: usize, size: usize) -> bool`: scans `[base, base + size)` with the loaded `SignatureProfile` and installs `americasm-hook` trampolines (`script_tick_call_site`, optional `create_thread`).
- `cta_mp_connect(addr_utf8, addr_len, nick_utf8, nick_len, ped_model) -> bool`: loads or creates `identity.key` (failing closed on I/O error), pins `known_servers.json` TOFU keys, and starts the LMP2 handshake.
- `cta_mp_disconnect() -> bool`: closes the active UDP session cleanly.
- `cta_mp_status_json(out_buf, out_cap) -> usize`: writes a UTF-8 JSON snapshot of attach state, encryption state, RTT, player count, and last error.

## 2. Direct Rust integration (`americasm-proto`)

Host forks written in Rust can skip DLL injection and embed `crates/americasm-proto` directly:

1. Create a `ClientTransport` (`americasm_proto::ClientTransport::new()`), load the persistent Ed25519 keypair with `load_or_create_identity(path)` (aborting connection if loading fails), and configure TOFU persistence with `set_known_servers_path(path)`.
2. Call `connect(addr, nickname, ped_model)` to run the 4-step LMP2 handshake (`ClientHello` -> BLAKE3 cookie `ServerChallenge` -> Ed25519 `ClientAuth` -> X25519 `ServerHello`) and establish directional ChaCha20-Poly1305 AEAD keys with a 256-packet anti-replay window.
3. Each simulation tick, feed the local player's position, velocity, heading, and flags into `ClientTransport::poll(...)` and consume the returned `PollOutput` (`ClientEvent` and `WorldSyncEvent` streams) to drive remote peds, vehicles, clock/weather, State Bags, and Lua events.
4. For server discovery, use `crates/americasm-browser` (masterlist HTTP/JSON, LAN UDP discovery, favorites, and direct connect validation) and `crates/americasm-vfs` for BLAKE3-verified streamed assets.

## 3. Build hash allowlisting across host forks

Servers bind a 32-byte build hash into the LMP2 handshake transcript (`DEFAULT_GAME_BUILD_HASH` by default). To allow multiple host forks or client builds on the same server, configure `allowed_client_builds` in `server.toml` (or `sv_allowed_client_builds` in `server.cfg`) with the accepted build tags, and call `ClientTransport::set_game_build_hash(...)` on the client side before connecting.
