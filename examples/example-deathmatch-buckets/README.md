# example-deathmatch-buckets

Copy this directory into the test server's resource folder. Add `ensure example-deathmatch-buckets` to `server.cfg`.

Reserve bucket 42 in `shared/arena.lua` and disable other death and respawn handlers for this test. The manifest requests `routing_buckets`. The example grants no equipment.

1. From the main world, run `/dm join`. Check that the other player can no longer see you.
2. Have them join too. After an elimination, check `/dm score` on both clients and verify that only the defeated player moves.
3. Run `/dm leave` to return to your original position. Check that stopping the resource returns the other player as well.
