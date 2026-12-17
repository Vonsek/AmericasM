local R = "americasm-appearance"
local function key(t, k)
    if t[k] ~= nil then return t[k] end
    return t[tostring(k)]
end
local function call(name, ...)
    return Test.callServerExport(R, name, ...)
end

-- illenium-appearance format round trip
local look = { model = "0x682f75490eda43fb", top = 12, undershirt = 0, pants = 3, shoes = 1, accessories = 0,
    hat = 5, glasses = 0, hair = 2, hairColor = 4, beard = 0, eyebrows = 3 }
local ill = call("ToIllenium", look)
Test.assertEq(ill.model, look.model, "model kept")
local comps = {}
for _, c in ipairs(ill.components) do comps[c.component_id] = c.drawable end
Test.assertEq(comps[11], 11, "top 12 is drawable 11")
Test.assertEq(comps[4], 2, "pants")
Test.assertEq(comps[8], -1, "no undershirt is -1")
Test.assertEq(ill.hair.style, 1, "hair style")
Test.assertEq(ill.hair.color, 3, "hair colour")
Test.assertEq(ill.headOverlays.eyebrows.style, 2, "eyebrows")
Test.assertEq(ill.headOverlays.beard.opacity, 0, "no beard")
local back = call("FromIllenium", ill)
for _, key in ipairs({ "top", "undershirt", "pants", "shoes", "hat", "glasses", "hair", "hairColor", "beard", "eyebrows" }) do
    Test.assertEq(back[key], look[key], "round trip " .. key)
end

-- qb-clothing style partial changes
local p = call("FromIllenium", { components = { { component_id = 11, drawable = 0, texture = 0 } } })
Test.assertEq(p.top, 1, "drawable 0 is the first top")
p = call("FromIllenium", { props = { { prop_id = 0, drawable = -1, texture = -1 } } })
Test.assertEq(p.hat, 0, "prop -1 removes the hat")
p = call("FromIllenium", { headOverlays = { beard = { style = 255, opacity = 1 } } })
Test.assertEq(p.beard, 0, "overlay 255 removes the beard")
Test.assert(call("FromIllenium", { components = { { component_id = 1, drawable = 3 } } }) == nil, "masks have no slot")

-- shop checks (the harness hands back the first return value only)
local male = { mode = "clothing", gender = "male", current = look }
local ok = call("CheckChange", { top = 20 }, male)
Test.assert(ok and ok.top == 20, "a top in a clothing store")
ok = call("CheckChange", { hair = 1 }, male)
Test.assert(ok == nil, "no haircuts in a clothing store")
ok = call("CheckChange", { top = 100000 }, male)
Test.assert(ok == nil, "no piece past the end")
ok = call("CheckChange", { top = -1 }, male)
Test.assert(ok == nil, "no negative values")
ok = call("CheckChange", { top = 601 }, male)
Test.assert(ok == nil, "a piece that never shows is refused")
ok = call("CheckChange", { top = 601 }, { mode = "clothing", gender = "male", current = { top = 601 } })
Test.assert(ok ~= nil, "unless it is already worn")
ok = call("CheckChange", { beard = 1 }, { mode = "barber", gender = "female", current = {} })
Test.assert(ok == nil, "female bodies have no beards")
ok = call("CheckChange", { top = 5 }, { mode = "clothing", gender = "male", current = {}, allowed = { top = { 1, 2, 3 } } })
Test.assert(ok == nil, "allowed list")
ok = call("CheckChange", { top = 2 }, { mode = "clothing", gender = "male", current = {}, allowed = { top = { min = 1, max = 3 } } })
Test.assert(ok ~= nil, "allowed range")
ok = call("CheckChange", { pants = 2 }, { mode = "clothing", gender = "male", current = {}, categories = { top = true } })
Test.assert(ok == nil, "category not sold")
ok = call("CheckChange", { settings = { ["5"] = 800 } }, { mode = "surgeon", gender = "female", current = {} })
Test.assert(ok and key(ok.settings, 5) == 800, "surgeon moves a body control")
ok = call("CheckChange", { settings = { ["5"] = 1600 } }, { mode = "surgeon", gender = "female", current = {} })
Test.assert(ok == nil, "body control out of range")
ok = call("CheckChange", { settings = { ["12"] = 100 } }, { mode = "surgeon", gender = "female", current = {} })
Test.assert(ok == nil, "unknown body control")
ok = call("CheckChange", { settings = { ["5"] = 100 } }, male)
Test.assert(ok == nil, "no surgery in a clothing store")
ok = call("CheckChange", { model = "0x1" }, { mode = "full", gender = "male", current = {} })
Test.assert(ok == nil, "a shop cannot change the model")

-- prices
local price = call("PriceOf", { top = 1, pants = 1 }, { top = 2, pants = 1 }, { top = 80, default = 50 })
Test.assertEq(price, 80, "only the changed top is charged")
price = call("PriceOf", { hair = 1 }, { hair = 2, beard = 3 }, { barber = 40 })
Test.assertEq(price, 80, "per kind price")
price = call("PriceOf", { settings = { [1] = 0 } }, { settings = { [1] = 300, [2] = 200 } }, { body = 500 })
Test.assertEq(price, 500, "body shape is charged once")
price = call("PriceOf", { top = 1 }, { top = 1 }, 99)
Test.assertEq(price, 0, "nothing changed, nothing to pay")

-- undo text for players who quit mid try-on
local text = call("EncodeUndo", { top = 3, hat = 0, settings = { [5] = false, [6] = 250 } })
local undo = call("DecodeUndo", text)
Test.assertEq(undo.top, 3, "undo top")
Test.assertEq(undo.hat, 0, "undo hat")
Test.assertEq(key(undo.settings, 6), 250, "undo body setting")
Test.assertEq(text, "hat=0;s5=x;s6=250;top=3", "a body setting to remove is kept as x")
Test.assert(call("DecodeUndo", "evil=1;x") == nil, "unknown keys are dropped")

-- sessions need a character on a player body
Test.connectPlayer(1, "Shopper")
local opened = call("OpenCreator", 1, { mode = "clothing" })
Test.assert(not opened, "no session without a character")
opened = call("OpenCreator", 1, { mode = "tattoo" })
Test.assert(not opened, "no tattoo mode")
opened = call("OpenCreator", 1, { mode = "disco" })
Test.assert(not opened, "unknown mode")
Test.assert(not call("IsCreatorOpen", 1), "nothing open")
Test.assert(call("ClientChangesAllowed", 1), "client changes allowed when the creator is not running")
