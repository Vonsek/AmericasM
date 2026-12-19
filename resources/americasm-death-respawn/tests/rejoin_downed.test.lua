-- A player who left while downed is downed again on rejoin with the timers they left with, and
-- their hospital is the one nearest to where they went down, not to where they stand when ready.

Test.setConvar("amdeath_persist_downed", "true")
Test.connectPlayer(1, "Rejoiner")
Test.callServerExport("americasm-death-respawn", "SetRpDownedEnabled", true)

-- Down at the Harbor Plaza point.
Test.setLocalPlayerPos(-5350.0, 3490.0, 67.0)
local m = Test.callServerExport("americasm-death-respawn", "MarkDowned", 1, -5350.0, 3490.0, 67.0)
Test.assert(type(m) == "table" and m.ok == true, "MarkDowned must succeed")
Test.advanceTicks(1)
local before = Test.callServerExport("americasm-death-respawn", "GetDownedTimers", 1)
Test.assert(type(before) == "table" and before.respawnSecsLeft > 0, "downed timers before the drop")

Test.triggerLocalServerEvent("playerDropped", 1)
Test.assertEq(Test.callServerExport("americasm-death-respawn", "IsDowned", 1), false, "drop clears the live state")

-- The rejoin is ready somewhere else (the join spawn), before a character resource puts the
-- player back where they went down.
Test.setLocalPlayerPos(-5311.0, 3418.0, 65.6)
Test.triggerLocalServerEvent("americasm:playerReady", 1)
Test.advanceTicks(1)
Test.assertEq(Test.callServerExport("americasm-death-respawn", "IsDowned", 1), true, "downed again after the rejoin")
local after = Test.callServerExport("americasm-death-respawn", "GetDownedTimers", 1)
Test.assert(
    math.abs(after.respawnSecsLeft - before.respawnSecsLeft) <= 1,
    "the respawn timer carries over (before=" .. tostring(before.respawnSecsLeft)
        .. ", after=" .. tostring(after.respawnSecsLeft) .. ")"
)
local cliLeft = Test.callClientExport("americasm-death-respawn", "GetRespawnSecondsLeft")
Test.assert(
    math.abs(cliLeft - after.respawnSecsLeft) <= 1,
    "the client countdown shows the server's time (cli=" .. tostring(cliLeft)
        .. ", srv=" .. tostring(after.respawnSecsLeft) .. ")"
)

-- A stop or the bleedout sends the patient to the hospital nearest the spot they went down.
local r = Test.callServerExport("americasm-death-respawn", "RespawnPlayer", 1, true)
Test.assert(type(r) == "table" and r.ok == true, "forced respawn succeeds")
Test.advanceTicks(1)
local hosp = Test.callClientExport("americasm-death-respawn", "GetLastHospital")
Test.assert(type(hosp) == "table", "client got the respawn spot")
Test.assertEq(hosp.hospitalId, "harbor_plaza", "respawn at the hospital nearest the downed spot")
