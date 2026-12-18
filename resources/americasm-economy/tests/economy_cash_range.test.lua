-- Cash hand-over needs proximity and the same routing bucket; bank transfers work at any distance.
Test.connectPlayer(1, "Giver")
Test.setLocalPlayerPos(500.0, 0.0, 0.0)
Test.connectPlayer(2, "Taker") -- stands at the origin; connecting refreshes server positions
Test.advanceTicks(2)

Test.callServerExport("americasm-economy", "AddMoney", 1, "cash", 1000)
Test.callServerExport("americasm-economy", "AddMoney", 1, "bank", 1000)

local far = Test.callServerExport("americasm-economy", "TransferMoney", 1, 2, "cash", 100)
Test.assert(far.ok == false, "cash hand-over refused when far apart")
Test.assert(type(far.message) == "string" and far.message:find("too far", 1, true) ~= nil, "refusal says why")
Test.assertEq(Test.callServerExport("americasm-economy", "GetMoney", 1, "cash"), 1000, "giver cash untouched")
Test.assertEq(Test.callServerExport("americasm-economy", "GetMoney", 2, "cash"), 0, "taker got no cash")

local bank = Test.callServerExport("americasm-economy", "TransferMoney", 1, 2, "bank", 100)
Test.assert(bank.ok == true, "bank transfer works at any distance")
Test.assertEq(Test.callServerExport("americasm-economy", "GetMoney", 2, "bank"), 100, "taker received the bank transfer")

Test.setLocalPlayerPos(1.0, 0.0, 0.0)
Test.connectPlayer(3, "Spare") -- refreshes the server position cache
Test.advanceTicks(2)
local near = Test.callServerExport("americasm-economy", "TransferMoney", 1, 2, "cash", 100)
Test.assert(near.ok == true, "cash hand-over works within 3 m")
Test.assertEq(Test.callServerExport("americasm-economy", "GetMoney", 2, "cash"), 100, "taker received the cash")

Test.setPlayerBucket(2, 7)
local otherWorld = Test.callServerExport("americasm-economy", "TransferMoney", 1, 2, "cash", 50)
Test.assert(otherWorld.ok == false, "cash hand-over refused across routing buckets")
