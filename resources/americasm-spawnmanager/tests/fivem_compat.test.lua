-- FiveM `exports.spawnmanager` compatibility: the calls exist, and a living player is never moved
-- by a client spawnPlayer / forceRespawn.

Test.connectPlayer(1, "CompatTester")
Test.advanceTicks(2)

Test.assertEq(Test.callClientExport("americasm-spawnmanager", "isAutoSpawnEnabled"), true, "auto spawn starts on")
Test.callClientExport("americasm-spawnmanager", "setAutoSpawn", false)
Test.assertEq(Test.callClientExport("americasm-spawnmanager", "isAutoSpawnEnabled"), false, "setAutoSpawn(false) is remembered")
Test.callClientExport("americasm-spawnmanager", "setAutoSpawnCallback", nil)

local spawns = Test.callServerExport("americasm-spawnmanager", "getSpawnPoints")
local issued = Test.callServerExport("americasm-spawnmanager", "requestRespawn", 1, spawns[1].id)
Test.assert(type(issued) == "table", "server respawn issued")
Test.advanceTicks(2)
Test.assertEq(Test.callClientExport("americasm-spawnmanager", "getLastSpawn").reason, "export", "server spawn received")

-- Alive: spawnPlayer with client coordinates must not teleport anywhere.
Test.callClientExport("americasm-spawnmanager", "spawnPlayer", { x = 1.0, y = 2.0, z = 3.0, heading = 0.0 })
Test.callClientExport("americasm-spawnmanager", "forceRespawn")
Test.advanceTicks(3)
Test.assertEq(
    Test.callClientExport("americasm-spawnmanager", "getLastSpawn").reason,
    "export",
    "a living player is not respawned by spawnPlayer or forceRespawn"
)

-- A spoofed request with a huge id is ignored, not an error.
Test.triggerServerEvent(1, "cta:spawn:fivemSpawn", string.rep("x", 200))
Test.advanceTicks(2)
Test.assertEq(Test.callClientExport("americasm-spawnmanager", "getLastSpawn").reason, "export", "oversized id ignored")

-- Calling through the `spawnmanager` provides alias reaches the same export.
Test.callClientExport("spawnmanager", "setAutoSpawn", true)
Test.assertEq(Test.callClientExport("spawnmanager", "isAutoSpawnEnabled"), true, "spawnmanager alias toggles autoSpawn back on")
