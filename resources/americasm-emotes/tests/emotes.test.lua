-- Headless checks for the emote wheel (`americasm-cli test resources/americasm-emotes`).

Test.connectPlayer(3, "Wheel Tester")
Test.advanceTicks(2)

local emotes = Test.callClientExport("americasm-emotes", "GetEmotes")
Test.assert(type(emotes) == "table" and #emotes == 8, "eight emotes fill the wheel")
local ids = {}
for _, e in ipairs(emotes) do
    Test.assert(type(e.id) == "string" and type(e.dict) == "string" and type(e.clip) == "string", "emote fields")
    Test.assert(ids[e.id] == nil, "emote ids are unique")
    ids[e.id] = true
end

Test.assert(Test.callClientExport("americasm-emotes", "OpenWheel") == true, "wheel opens")
Test.assert(Test.callClientExport("americasm-emotes", "CloseWheel") == true, "wheel closes")
Test.assert(Test.callClientExport("americasm-emotes", "PlayEmoteById", "wave") == true, "known emote plays")
Test.assert(Test.callClientExport("americasm-emotes", "PlayEmoteById", "not-an-emote") == false, "unknown emote refused")
