# Platform features: protected resources, pure mode, global bans, screenshots, password hashing

Code: `crates/americasm-platform` (pure Rust, unit tested), `americasm-cli protect/unprotect`, and in the
masterlist repo `/v1/protect/*`, `/v1/bans/check`, `/v1/admin/protect/*`, `/v1/admin/player-*`.

**Status (4.0 work in progress):** headless-tested, not yet verified in a real game (rule R7).
- Built and wired on the server: platform ban check at join (`sv_platformBans`, default on), password
  natives for scripts, `sv_pureLevel` parsing (`Server::pure_level`), protected-resource loading
  (an in-memory overlay in the resource loader; the plain files never touch the disk).
- Built, not wired: the client module report for pure mode (spec for Codex in
  `4.0/PURE_MODE_PROTOCOL.md`), the screenshot capture, and the client side of protected resources
  (clients receive the resource's client files like any other; not yet run with a real client).
Error codes `AM-401` to `AM-411` are in [ERRORS.md](ERRORS.md).

## Protected resources (paid scripts)

1. Creator: `americasm-cli protect ./shop` writes `shop.amprot` and prints a key once.
2. Creator registers the key at the key service (`POST /v1/admin/protect/register`).
3. A licence is granted per server id (`/v1/admin/protect/grant`, expiry optional). A store purchase
   webhook will call the same endpoint once a store account exists; today an admin grants by hand.
4. Put `shop.amprot` in the server's resources folder. At startup the server asks `POST /v1/protect/key`
   with a request signed by its own identity key (the server id comes from the public key), opens the
   file in memory and never writes the key or the plain files to disk. Unlicensed or key service down:
   `AM-410`; damaged file or a key that does not fit: `AM-411`. The resource is then simply absent, and
   `Server::protected_problems()` says why. A new `.amprot` needs a server restart.
   Limits: Lua scripts and NUI/page files only. Stream assets, .NET assemblies and Node.js/TypeScript
   scripts need a real file and are refused.
5. Replacing the key withdraws every older copy of a leaked build.

This deters copying of server files. Client files must reach players and are only obscured, as in
FiveM. It does not make copying impossible.

## Pure mode

`set sv_pureLevel 0|1|2` (FiveM's name). 0 = off (default), 1 = graphics-only mods allowed, 2 = nothing extra. The client reports what it loads
besides the game; AmericasM's own files and the game host are never a mod. A refusal names the file
(`AM-402`). Not anticheat: a modified client can lie.

## Platform-wide bans

Keyed by `blake3 derive_key("americasm platform player ban v1", player_key)`, 64 hex characters. No
clear-text identifier and no IP address (hashed IPv4 addresses can be reversed in minutes). Every ban
has a reason, an evidence reference (kept private) and an expiry, and the refusal shows an appeal link
(`AM-401`). The server never waits for the masterlist: a hash it has no answer for lets the player in
and the answer kicks them, a failed or nonsensical answer keeps nobody out, and answers are cached for
10 minutes. Servers ask `POST /v1/bans/check` with up to 64 hashes and learn only about those. A
server owner can switch the check off. Steam, Discord and IP identifiers are Dom-in's work; this reads
them when they land and does not build them.

## Screenshots for scripts

Rules in `americasm_platform::screenshot`: server switch, ACE permission, 5 s between captures, HTTPS
upload only to a listed host, 4 MiB cap, a notice in the join text. The capture itself (game frame
only, never the desktop) needs the client and a PC session.

## Password hashing

`GetPasswordHashAsync(password, cb)` and `VerifyPasswordHashAsync(password, hash, cb)` run Argon2id (random
salt, PHC string) on their own thread, so a script never stalls. FiveM's blocking `GetPasswordHash` and
`VerifyPasswordHash` work inside a `CreateThread`: the thread waits for the answer while the server keeps
running. At most 4 hashes run at once on a server; more wait (blocking forms) or get `nil, message`
(async forms).

## Not built

The Discord bot (P16) was cut by Lucas. Tebex webhook (needs a store account), server/client wiring,
the capture, and the in-game tests are open.
