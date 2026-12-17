# Forking AmericasM

AmericasM is GPL-friendly open source and forks are welcome. These rules keep a
fork's players able to join normal servers, and the other way round.

## Identify your fork

- Set your own release name in the client build info (`fork` field), for example
  `myfork-1.2.0`. Do not reuse `americasm`.
- Keep the version number of the AmericasM release you are based on visible, so a
  server's `min_client_release` rule can judge it.

## Protocol rules

- Never change the meaning of an existing capability bit. Bits 48 to 63 are kept
  for forks; see [CAPABILITY_BITS.md](CAPABILITY_BITS.md).
- New events go under your own prefix, `__<fork>:`. Unknown events are dropped by
  other servers without a strike.
- Keep `__americasm:lmp3:build` at 256 bytes or less. Put extra facts in your own
  event, the way 4.0 added `__americasm:lmp3:env`.

## Signing

Your fork must use its own release key. Launchers built from this repository only
accept files signed with the AmericasM key, so a fork ships its own launcher with
its own public key in `locator.rs`.

## Servers

Server owners can allow or block forks with `[compat] allowed_forks`. The default
allows all.
