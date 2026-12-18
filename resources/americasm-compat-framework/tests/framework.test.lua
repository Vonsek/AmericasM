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
