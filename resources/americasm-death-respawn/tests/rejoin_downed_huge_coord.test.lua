-- A downed spot too far out to save still leaves a record: relogging never escapes the downed state.

Test.setConvar("amdeath_persist_downed", "true")
Test.connectPlayer(1, "FarAway")
Test.callServerExport("americasm-death-respawn", "SetRpDownedEnabled", true)

local m = Test.callServerExport("americasm-death-respawn", "MarkDowned", 1, 1e300, 3418.0, 65.6)
Test.assert(type(m) == "table" and m.ok == true, "MarkDowned must succeed")
Test.advanceTicks(1)

Test.triggerLocalServerEvent("playerDropped", 1)
Test.triggerLocalServerEvent("americasm:playerReady", 1)
Test.advanceTicks(1)
Test.assertEq(Test.callServerExport("americasm-death-respawn", "IsDowned", 1), true, "downed again after the rejoin")
