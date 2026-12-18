-- Player-initiated cash hand-over needs proximity and the same routing bucket; bank transfers work
-- at any distance; the TransferMoney export (other resources) is not range limited.
Test.connectPlayer(1, "Giver")
Test.setLocalPlayerPos(500.0, 0.0, 0.0)
Test.connectPlayer(2, "Taker") -- stands at the origin; connecting refreshes server positions
Test.advanceTicks(2)

Test.callServerExport("americasm-economy", "AddMoney", 1, "cash", 1000)
Test.callServerExport("americasm-economy", "AddMoney", 1, "bank", 1000)

local function pay(account, amount)
    local ok, res = Test.awaitCallback(1, "americasm:economy:transfer", 2, account, amount)
    return ok and res or { ok = false }
end

local far = pay("cash", 100)
Test.assert(far.ok == false, "cash hand-over refused when far apart")
Test.assert(type(far.message) == "string" and far.message:find("too far", 1, true) ~= nil, "refusal says why: " .. tostring(far.message))
Test.assertEq(Test.callServerExport("americasm-economy", "GetMoney", 1, "cash"), 1000, "giver cash untouched")

local bank = pay("bank", 100)
Test.assert(bank.ok == true, "bank transfer works at any distance")
Test.assertEq(Test.callServerExport("americasm-economy", "GetMoney", 2, "bank"), 100, "taker received the bank transfer")

local viaExport = Test.callServerExport("americasm-economy", "TransferMoney", 1, 2, "cash", 10)
Test.assert(viaExport.ok == true, "the TransferMoney export still moves cash at distance")
Test.assertEq(Test.callServerExport("americasm-economy", "GetMoney", 2, "cash"), 10, "export cash arrived")

Test.setLocalPlayerPos(1.0, 0.0, 0.0)
Test.connectPlayer(3, "Spare") -- refreshes the server position cache
Test.advanceTicks(2)
local near = pay("cash", 100)
Test.assert(near.ok == true, "cash hand-over works within 3 m")
Test.assertEq(Test.callServerExport("americasm-economy", "GetMoney", 2, "cash"), 110, "taker received the cash")

Test.setPlayerBucket(2, 7)
local otherWorld = pay("cash", 50)
Test.assert(otherWorld.ok == false, "cash hand-over refused across routing buckets")
