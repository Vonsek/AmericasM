# Platform features: protected resources, pure mode, global bans, screenshots, password hashing

Code: `crates/americasm-platform` (pure Rust, unit tested), `americasm-cli protect/unprotect`, and in the
masterlist repo `/v1/protect/*`, `/v1/bans/check`, `/v1/admin/protect/*`, `/v1/admin/player-*`.

**Status (4.0 work in progress):** the libraries, the masterlist endpoints and the CLI are built and
tested. The server and client do not call them yet. Each one is wired into the game only after it is
tested in a real game run (rule R7). Error codes `AM-401` to `AM-411` are in [ERRORS.md](ERRORS.md).

## Protected resources (paid scripts)

1. Creator: `americasm-cli protect ./shop` writes `shop.amprot` and prints a key once.
2. Creator registers the key at the key service (`POST /v1/admin/protect/register`).
3. A licence is granted per server id (`/v1/admin/protect/grant`, expiry optional). A store purchase
   webhook will call the same endpoint once a store account exists; today an admin grants by hand.
4. A licensed server asks `POST /v1/protect/key` with a request signed by its own identity key
   (the server id comes from the public key), opens the file in memory and never writes the key or
   the plain files to disk. Unlicensed: `AM-410`.
5. Replacing the key withdraws every older copy of a leaked build.

This deters copying of server files. Client files must reach players and are only obscured, as in
FiveM. It does not make copying impossible.

## Pure mode (`[pure] level = 0|1|2`)

0 = off (default), 1 = graphics-only mods allowed, 2 = nothing extra. The client reports what it loads
besides the game; AmericasM's own files and the game host are never a mod. A refusal names the file
(`AM-402`). Not anticheat: a modified client can lie.

## Platform-wide bans

Keyed by `blake3 derive_key("americasm platform player ban v1", player_key)`, 64 hex characters. No
clear-text identifier and no IP address (hashed IPv4 addresses can be reversed in minutes). Every ban
has a reason, an evidence reference (kept private) and an expiry, and the refusal shows an appeal link
(`AM-401`). Servers ask `POST /v1/bans/check` with up to 64 hashes and learn only about those. A
server owner can switch the check off. Steam, Discord and IP identifiers are Dom-in's work; this reads
them when they land and does not build them.

## Screenshots for scripts

Rules in `americasm_platform::screenshot`: server switch, ACE permission, 5 s between captures, HTTPS
upload only to a listed host, 4 MiB cap, a notice in the join text. The capture itself (game frame
only, never the desktop) needs the client and a PC session.

## Password hashing

`americasm_platform::password`: Argon2id, random salt, PHC string; for the script natives
`GetPasswordHash` / `VerifyPasswordHash`.

## Not built

The Discord bot (P16) was cut by Lucas. Tebex webhook (needs a store account), server/client wiring,
the capture, and the in-game tests are open.
