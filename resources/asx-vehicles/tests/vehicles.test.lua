-- Dealer purchase, spawn, keys, locks and despawn.
local function pause(seconds)
    local t = os.clock()
    while os.clock() - t < seconds do end
end
local function call(src, name, ...)
    pause(0.35)
    Test.advanceTicks(1, 50)
    local ok, res = Test.awaitCallback(src, name, ...)
    Test.assert(ok, name .. " raised: " .. tostring(res))
    -- A reply too big for one engine event arrives as a marker; read the value it stands for.
    -- (big_replies.test.lua covers the client fetching the parts.)
    if type(res) == "table" and res.__asxParts ~= nil then
        Test.advanceTicks(2, 50)
        local owner, id = "asx-" .. name:match("^asx:([%w]+):"), res.__asxParts
        res = Test.callServerExport(owner, "AsxWirePeek", id)
    end
    return res
end
local function core(name, ...)
    local r = Test.callServerExport("asx-core", name, ...)
    if type(r) == "table" and type(r.ok) == "boolean" then
        return r.ok, r.ok and r.value or r.error
    end
    return r
end
local function veh(name, ...)
    return Test.callServerExport("asx-vehicles", name, ...)
end
local spare = 70
local function moveTo(x, y, z)
    Test.setLocalPlayerPos(x, y, z)
    spare = spare + 1
    Test.connectPlayer(spare, "Spare" .. spare, ("cta:00000000000000%02x"):format(spare))
    Test.advanceTicks(2, 50)
end

Test.advanceTicks(40, 50)
Test.connectPlayer(1, "Buyer", "cta:00000000000000a1")
Test.connectPlayer(2, "Friend", "cta:00000000000000a2")
local _, buyer = core("CreateCharacter", 1, { firstname = "Rita", lastname = "Vance", dob = "1990-01-01", sex = "f", height = 168, slot = 1 })
local _, friend = core("CreateCharacter", 2, { firstname = "Sam", lastname = "Cole", dob = "1990-01-01", sex = "m", height = 180, slot = 1 })
core("LoadCharacter", 1, buyer)
core("LoadCharacter", 2, friend)

local r = call(1, "asx:vehicles:dealer")
Test.assert(not r.ok, "dealer needs you on the lot")
moveTo(-5284.2, 3467.0, 65.9)
r = call(1, "asx:vehicles:dealer")
Test.assert(r.ok and #r.vehicles >= 5, "dealer list: " .. tostring(r.error))
r = call(1, "asx:vehicles:buy", "police", "bank")
Test.assert(not r.ok, "work vehicles are not for sale")
r = call(1, "asx:vehicles:buy", "comet", "bank")
Test.assert(not r.ok and r.error == "not enough money", "too expensive")
Test.assertEq(#veh("GetOwned", buyer), 0, "nothing bought")
core("AddMoney", 1, "bank", 10000, "test")
r = call(1, "asx:vehicles:buy", "sanchez", "bank")
Test.assert(r.ok and r.bought, "bought: " .. tostring(r.error))
Test.assertEq(core("GetMoney", 1, "bank"), 7500, "paid 7,500")
local list = veh("GetOwned", buyer)
Test.assertEq(#list, 1, "one vehicle")
local plate = list[1].plate
Test.assertEq(list[1].state, "stored", "stored after purchase")
Test.assertEq(list[1].garage, "truck_route", "delivered to the dealer garage")

-- Spawn next to the buyer; only key holders may bring it out.
local res = veh("Spawn", 2, plate, -5284.0, 3470.0, 65.9, 90)
Test.assert(not res.ok, "no key, no spawn")
res = veh("Spawn", 1, plate, -5284.0, 3470.0, 65.9, 90)
Test.assert(res.ok, "spawned: " .. tostring(res.error))
res = veh("Spawn", 1, plate, -5284.0, 3470.0, 65.9, 90)
Test.assert(not res.ok, "cannot spawn twice")
Test.assertEq(veh("GetOwned", buyer)[1].state, "out", "marked out")

-- Lock: owner toggles, stranger cannot.
r = call(1, "asx:vehicles:lock")
Test.assert(r.ok and r.locked == false, "unlocked: " .. tostring(r.error))
r = call(1, "asx:vehicles:lock")
Test.assert(r.ok and r.locked == true, "locked again")
r = call(2, "asx:vehicles:lock")
Test.assert(not r.ok, "stranger cannot lock (far away or no key)")

-- Keys: a stranger cannot revoke, the owner can hand one out and take it back.
r = call(2, "asx:vehicles:revokekey", 1)
Test.assert(not r.ok, "stranger cannot revoke keys")
r = call(1, "asx:vehicles:givekey", 2)
if r.ok then
    Test.assert(veh("HasKey", friend, plate), "key handed out")
    r = call(1, "asx:vehicles:revokekey", 2)
    Test.assert(r.ok, "owner revokes the key: " .. tostring(r.error))
    Test.assert(not veh("HasKey", friend, plate), "key gone after revoke")
    r = call(1, "asx:vehicles:revokekey", 2)
    Test.assert(not r.ok, "second revoke finds no key")
end

-- Despawn to impound, then back to stored.
res = veh("Despawn", plate, "impound", "", 250)
Test.assert(res.ok, "impounded")
local row = veh("GetOwned", buyer)[1]
Test.assertEq(row.state, "impound", "impound state")
Test.assertEq(row.impound_fee, 250, "fee")
Test.assert(veh("GetSpawned", plate) == nil, "entity removed")
res = veh("Spawn", 1, plate, -5284.0, 3470.0, 65.9, 90)
Test.assert(not res.ok and res.error == "that vehicle is impounded", "impounded cars stay put")
res = veh("Despawn", plate, "stored", "loading_bay", 0)
Test.assert(res.ok and veh("GetOwned", buyer)[1].garage == "loading_bay", "stored at another garage")

-- Created without payment (job vehicles).
res = veh("CreateOwned", friend, "police", "truck_route", "police")
Test.assert(res.ok and #res.value == 8, "job vehicle created")
Test.assert(veh("HasKey", friend, res.value), "owner has key")
Test.assert(not veh("HasKey", buyer, res.value), "others do not")
