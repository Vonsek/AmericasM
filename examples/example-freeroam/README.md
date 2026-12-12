# example-freeroam

Copy this directory into the test server's resource folder. Add `ensure example-freeroam` to `server.cfg`.

Use an isolated world. This example lets every player teleport. Edit the destinations in `shared/config.lua`.

1. Run `/fr_places` and then `/fr_tp harbor`. The other player should stay put.
2. Immediately try `/fr_tp lot`. Check for a cooldown, then retry after three seconds.
3. Try `/fr_tp alley`, `/fr_tp medical` and an unknown name. Only a listed name should move you.
