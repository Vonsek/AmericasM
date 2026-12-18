# AmericasM 3.6.2

## Players

- **Returning players no longer see the boot ped again.** The one-shot re-swap of a returning player's character no longer runs after the client already made the character. Before, a second swap 1.5 seconds after the first showed the default ped for a moment.

## Server owners and resource developers

- **Player ready event.** `americasm:playerReady` fires once per connection, when the world is ready, the landing is done and the ped is the saved character. On the server it reaches resources once, with `source`. The loading page waits for it (at most 90 seconds), so the character swap happens behind the loading screen.
- **Spawn hold and invincibility.** `SetPlayerSpawnHold(src, held)` keeps a player frozen, and `SetPlayerInvincible(src, on)` keeps a player free of damage, also after a model swap. The server refuses hits on them, and a held player deals none. `IsPlayerSpawnHeld` and `IsPlayerInvincible` read the state.

## Resource developers

- **Globs in `resource.toml`.** Script lists (`client_scripts`, `server_scripts`, `shared_scripts` and the file lists) now accept `*`, `**` and `{a,b}` patterns, like FiveM's `fxmanifest.lua`, plus an ignore list. The VS Code schema and the docs describe the syntax.

Everything from 3.6.1 is included.
