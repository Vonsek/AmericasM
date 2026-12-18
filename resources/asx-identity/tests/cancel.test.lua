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
Test.assert(cancelled.ok == true, "cancel answers")
local _, relist = Test.awaitCallback(1, "asx:multichar:list")
Test.assertEq(#relist.characters, 0, "cancelled character is gone")
