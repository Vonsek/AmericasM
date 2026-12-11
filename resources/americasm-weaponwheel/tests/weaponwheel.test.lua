-- Headless checks for the weapon wheel (`americasm-cli test resources/americasm-weaponwheel`).

Test.connectPlayer(3, "Wheel Tester")
Test.advanceTicks(2)

local entries = Test.callClientExport("americasm-weaponwheel", "GetEntries")
Test.assert(type(entries) == "table", "entries are a list")
Test.assert(#entries <= 12, "the wheel holds at most twelve entries")
local ids = {}
for _, e in ipairs(entries) do
    Test.assert(type(e.id) == "string" and type(e.label) == "string" and type(e.hash) == "number", "entry fields")
    Test.assert(ids[e.id] == nil, "entry ids are unique")
    ids[e.id] = true
end

Test.assert(Test.callClientExport("americasm-weaponwheel", "OpenWheel") == true, "wheel opens")
Test.assert(Test.callClientExport("americasm-weaponwheel", "CloseWheel") == true, "wheel closes")
Test.assert(Test.callClientExport("americasm-weaponwheel", "SelectById", "no-such-entry") == false, "unknown entry refused")
