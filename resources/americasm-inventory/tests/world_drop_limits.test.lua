-- World drops expire, and a player at their own cap evicts their oldest drop instead of blocking.

Test.connectPlayer(1, "DropTester")
Test.setLocalPlayerPos(5.0, 5.0, 10.0)
Test.advanceTicks(2)

local add = Test.callServerExport("americasm-inventory", "AddItem", 1, "bandage", 25)
Test.assert(add.ok == true, "stock bandages")

for i = 1, 17 do
    local d = Test.callServerExport("americasm-inventory", "DropItem", 1, "bandage", 1)
    Test.assert(type(d) == "table" and d.ok == true, "drop " .. i .. " is accepted")
end
Test.assertEq(Test.callServerExport("americasm-inventory", "GetWorldDropCount"), 16, "own cap evicts the oldest drop")
Test.assertEq(Test.callServerExport("americasm-inventory", "HasItem", 1, "bandage", 9), true, "the evicted drop went back to the owner")
Test.assertEq(Test.callServerExport("americasm-inventory", "HasItem", 1, "bandage", 10), false, "and nothing extra appeared")

-- Nothing expires early, everything expires after the lifetime.
Test.assertEq(Test.callServerExport("americasm-inventory", "ExpireWorldDrops", os.time()), 0, "fresh drops stay")
Test.assertEq(Test.callServerExport("americasm-inventory", "ExpireWorldDrops", os.time() + 100000), 16, "old drops expire")
Test.assertEq(Test.callServerExport("americasm-inventory", "GetWorldDropCount"), 0, "no drops remain")
Test.assertEq(Test.callServerExport("americasm-inventory", "HasItem", 1, "bandage", 25), true, "expired drops return to the owner")
