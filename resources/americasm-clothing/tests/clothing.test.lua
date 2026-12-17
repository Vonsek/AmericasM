local R = "americasm-clothing"
Test.assert(Test.callServerExport(R, "AddShop", { id = "t_barber", kind = "barber", name = "Test Barber", x = 10, y = 20, z = 30, radius = 6 }), "add a barber")
Test.assert(not Test.callServerExport(R, "AddShop", { id = "t_barber", kind = "barber", x = 1, y = 2, z = 3 }), "ids are unique")
Test.assert(not Test.callServerExport(R, "AddShop", { id = "t_bad", kind = "tattoo", x = 1, y = 2, z = 3 }), "unknown kinds are refused")
Test.assert(not Test.callServerExport(R, "AddShop", { id = "t_nowhere", kind = "clothing" }), "a shop needs coordinates")
local found
for _, s in ipairs(Test.callServerExport(R, "GetShops")) do
    if s.id == "t_barber" then found = s end
end
Test.assert(found and found.kind == "barber" and found.radius == 6, "the shop is listed")
Test.connectPlayer(1, "Walker")
Test.assert(not Test.callServerExport(R, "EnterShop", 1, "nope"), "unknown shop")
Test.assert(not Test.callServerExport(R, "EnterShop", 1, "t_barber"), "only from inside the shop")
Test.assertEq(Test.callServerExport(R, "GetPurchaseCount"), 0, "nothing bought")
