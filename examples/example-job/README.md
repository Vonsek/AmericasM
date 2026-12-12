# example-job

Copy this directory into the test server's resource folder. Add `ensure example-job` to `server.cfg`.

Use disposable characters with the server economy bridge enabled. This example credits real test balances. Configure stops and rewards in `shared/routes.lua`.

1. Run `/courier start`. Try `/courier deliver` immediately and again away from the stop. Check that neither attempt paid.
2. After four seconds, stand within 12 units of your stop and run `/courier deliver`. Verify a single $180 cash increase on that character. The next stop pays $215. The reward caps at $320 on delivery five.
3. Have another player take a shift, then use `/courier stop` on your character. Only your blip should disappear.
