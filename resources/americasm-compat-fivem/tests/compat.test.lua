-- Headless checks for the FiveM compatibility layer (`americasm-cli test resources/americasm-compat-fivem`).

local function expectSelfTest(side, result)
    Test.assert(type(result) == "table", side .. " SelfTest returned a table")
    if not result.ok then
        local failures = result.failures or {}
        error(side .. " SelfTest failed: " .. table.concat(failures, "; "))
    end
    Test.assert((result.checks or 0) >= 20, side .. " SelfTest ran its checks")
end

expectSelfTest("server", Test.callServerExport("americasm-compat-fivem", "SelfTest"))
expectSelfTest("client", Test.callClientExport("americasm-compat-fivem", "SelfTest"))

Test.connectPlayer(3, "Alice")
Test.connectPlayer(7, "Bob")
Test.advanceTicks(2)

local players = Test.callServerExport("americasm-compat-fivem", "GetPlayers")
Test.assert(type(players) == "table", "GetPlayers returns a list")
local seen = {}
for _, id in ipairs(players) do
    seen[id] = true
end
Test.assert(seen[3] and seen[7], "GetPlayers lists connected players")

-- Looks: with no character creator running, players may change their look from client
-- scripts; a request with junk fields is cleaned and does not error.
Test.assert(Test.callServerExport("americasm-compat-fivem", "ClientAppearanceAllowed", 3) == true,
    "client looks are allowed when the character creator is not running")
Test.triggerServerEvent(3, "americasm-compat:appearance", { top = 2, evil = "x", model = "mp_m_freemode_01" })
Test.advanceTicks(1)

-- DrawMarker: the same marker drawn again stays one marker; markers go away once scripts
-- stop drawing them.
local function draw(markerType, x)
    Test.callClientExport("americasm-compat-fivem", "DrawMarker", markerType, x, 20.0, 30.0,
        0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.5, 1.5, 1.0, 255, 0, 0, 200)
end
local function markerCount()
    return Test.callClientExport("americasm-compat-fivem", "DrawnMarkerCount")
end
draw(1, 10.0)
draw(1, 10.0)
Test.assertEq(markerCount(), 1, "a marker drawn twice is one marker")
draw(2, 40.0)
Test.assertEq(markerCount(), 2, "a second marker is added")
Test.advanceTicks(40, 50)
Test.assertEq(markerCount(), 0, "markers are removed once scripts stop drawing them")

-- Vehicles from converted resources' vehicles.meta are listed and found by model name.
Test.assertEq(Test.callServerExport("americasm-compat-fivem", "RegisterDataVehicles", "my-cars", {
    { model = "MyCar", name = "MYCAR", type = "VEHICLE_TYPE_CAR", class = "VC_SUPER" },
    { model = "mybike", name = "MYBIKE", type = "VEHICLE_TYPE_BIKE" },
}), 2, "vehicles registered")
local found = Test.callServerExport("americasm-compat-fivem", "FindDataVehicle", "MYCAR")
Test.assert(type(found) == "table" and found.model == "mycar" and found.resource == "my-cars", "vehicle found by model name")
Test.assertEq(#Test.callServerExport("americasm-compat-fivem", "GetDataVehicles"), 2, "vehicles listed")