-- A client script that lost its downed screen (restart) gets it back from the server.

Test.connectPlayer(1, "Resync")
Test.callServerExport("americasm-death-respawn", "SetRpDownedEnabled", true)
local m = Test.callServerExport("americasm-death-respawn", "MarkDowned", 1, -5340.0, 3495.0, 66.8)
Test.assert(type(m) == "table" and m.ok == true, "MarkDowned must succeed")
Test.advanceTicks(1)
Test.assertEq(Test.callClientExport("americasm-death-respawn", "IsLocalDowned"), true, "client is downed")
local gen = Test.callServerExport("americasm-death-respawn", "GetRecoveryGeneration", 1)

-- Lose the client state the way a fresh client script starts.
Test.triggerClientEvent("cta:death:respawnCancelled", { generation = gen })
Test.assertEq(Test.callClientExport("americasm-death-respawn", "IsLocalDowned"), false, "client state lost")

Test.triggerServerEvent(1, "cta:death:syncRequest")
Test.advanceTicks(2)
Test.assertEq(Test.callClientExport("americasm-death-respawn", "IsLocalDowned"), true, "server sent the downed state again")
Test.assert(
    Test.callClientExport("americasm-death-respawn", "GetRespawnSecondsLeft") > 0,
    "the respawn countdown continues"
)

-- Not downed: a sync request changes nothing.
local rev = Test.callServerExport("americasm-death-respawn", "RevivePlayer", 0, 1)
Test.assert(type(rev) == "table" and rev.ok == true, "revive")
Test.advanceTicks(1)
Test.triggerServerEvent(1, "cta:death:syncRequest")
Test.advanceTicks(3)
Test.assertEq(Test.callClientExport("americasm-death-respawn", "IsLocalDowned"), false, "alive player stays up")
