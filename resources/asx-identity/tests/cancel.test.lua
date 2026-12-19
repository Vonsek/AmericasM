-- Cancelling registration throws the new character away.
local awaitCallback = Test.awaitCallback
Test.awaitCallback = function(...)
    Test.advanceTicks(1, 50)
    return awaitCallback(...)
end

Test.advanceTicks(30, 50)
Test.connectPlayer(1, "Canceller", "cta:00000000000000c1")
local okL, list = Test.awaitCallback(1, "asx:multichar:list")
Test.assert(okL and #list.characters == 0, "no characters at the start")
local _, created = Test.awaitCallback(1, "asx:identity:create", { firstname = "Cy", lastname = "Cole", dob = "1990-01-01", sex = "m", height = 170, slot = 1 })
Test.assert(created.ok == true, "registered: " .. tostring(created.error))
local _, cancelled = Test.awaitCallback(1, "asx:identity:cancel")
Test.assert(type(cancelled) == "table" and cancelled.ok == true, "cancel answers: " .. tostring(cancelled))
local _, relist = Test.awaitCallback(1, "asx:multichar:list")
Test.assertEq(#relist.characters, 0, "cancelled character is gone")

-- A character that was loaded is never deleted by a late cancel.
Test.connectPlayer(7, "Keeper", "cta:00000000000000c2")
Test.awaitCallback(7, "asx:multichar:list")
local _, made = Test.awaitCallback(7, "asx:identity:create", { firstname = "Kay", lastname = "Dean", dob = "1990-01-01", sex = "f", height = 165, slot = 1 })
Test.assert(made.ok == true, "second registration: " .. tostring(made.error))
local _, placed = Test.awaitCallback(7, "asx:identity:spawn", "nowhere")
Test.assert(placed.ok == true, "placed: " .. tostring(placed.error))
Test.awaitCallback(7, "asx:identity:cancel")
Test.assertEq(Test.callServerExport("asx-core", "IsPlayerLoaded", 7), true, "loaded character survives a late cancel")
Test.callServerExport("asx-core", "UnloadCharacter", 7, "switch")
local _, after = Test.awaitCallback(7, "asx:multichar:list")
Test.assertEq(#after.characters, 1, "the played character is still in the list")
