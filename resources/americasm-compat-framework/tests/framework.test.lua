-- Headless checks for the ESX-style / QBCore-style bridge
-- (`americasm-cli test resources/americasm-compat-framework`).

Test.connectPlayer(4, "Alice Example")
Test.advanceTicks(2)

Test.assert(Test.callServerExport("americasm-compat-framework", "IsPlayerLoaded", 4) == true,
    "playerJoining loads the player into the bridge")

local data = Test.callServerExport("americasm-compat-framework", "GetPlayerData", 4)
Test.assert(type(data) == "table" and data.name == "Alice Example", "GetPlayerData returns plain data")
Test.assert(data.money.cash == 500 and data.money.bank == 2500, "starting balances come from the defaults")

local result = Test.callServerExport("americasm-compat-framework", "SelfTest", 4)
Test.assert(type(result) == "table", "SelfTest returned a table")
if not result.ok then
    error("framework SelfTest failed: " .. table.concat(result.failures or {}, "; "))
end
Test.assert((result.checks or 0) >= 30, "SelfTest ran its checks")

Test.assert(Test.callServerExport("americasm-compat-framework", "RemoveMoney", 4, "cash", 10 ^ 9) == false,
    "overdraft is refused through the export too")

-- A false metadata value reads back as false, not nil.
Test.assertEq(Test.callServerExport("americasm-compat-framework", "SetMetadata", 4, "isCuffed", false), true, "SetMetadata false")
Test.assertEq(Test.callServerExport("americasm-compat-framework", "GetMetadata", 4, "isCuffed"), false, "GetMetadata returns false")

-- Direct bridge client side must mark the player loaded and retain the plain snapshot.
Test.assertEq(Test.callClientExport("americasm-compat-framework", "IsPlayerLoaded"), true, "client bridge marks player loaded")
local clientData = Test.callClientExport("americasm-compat-framework", "GetPlayerData")
Test.assert(type(clientData) == "table" and clientData.name == "Alice Example", "client GetPlayerData returns player snapshot")

-- Client DrawText / ChangeText / KeyPressed / HideText compatibility.
Test.callClientExport("americasm-compat-framework", "DrawText", "Open Bank", "right")
local dt = Test.callClientExport("americasm-compat-framework", "GetDrawTextState")
Test.assert(dt.visible == true and dt.text == "Open Bank" and dt.position == "right" and dt.keyPressed == false,
    "DrawText activates prompt")

Test.callClientExport("americasm-compat-framework", "ChangeText", "Access ATM")
dt = Test.callClientExport("americasm-compat-framework", "GetDrawTextState")
Test.assert(dt.visible == true and dt.text == "Access ATM" and dt.position == "left",
    "ChangeText updates prompt text and defaults position")

Test.callClientExport("americasm-compat-framework", "KeyPressed", 38)
dt = Test.callClientExport("americasm-compat-framework", "GetDrawTextState")
Test.assert(dt.keyPressed == true, "KeyPressed records pressed state")
Test.advanceTicks(12, 50)
dt = Test.callClientExport("americasm-compat-framework", "GetDrawTextState")
Test.assert(dt.visible == false and dt.keyPressed == false, "KeyPressed hides prompt after 500ms")

Test.triggerClientEvent("qb-core:client:DrawText", "Bed Out", "left")
dt = Test.callClientExport("americasm-compat-framework", "GetDrawTextState")
Test.assert(dt.visible == true and dt.text == "Bed Out", "qb-core:client:DrawText event activates prompt")
Test.callClientExport("americasm-compat-framework", "HideText")
dt = Test.callClientExport("americasm-compat-framework", "GetDrawTextState")
Test.assert(dt.visible == false and dt.text == "", "HideText clears prompt")
