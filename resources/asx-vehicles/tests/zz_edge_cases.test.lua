-- asx-vehicles edge cases: wrong arg types, unloaded player, disconnect auto-park,
-- rate limits, and money + vehicle conservation invariants.
local spare = 85
local function moveTo(x, y, z)
    Test.setLocalPlayerPos(x, y, z)
    spare = spare + 1
    Test.connectPlayer(spare, "VehSpare" .. spare, ("cta:0000000000000v%02x"):format(spare))
    Test.advanceTicks(2, 50)
end
local function pause(seconds)
    local t = os.clock()
    while os.clock() - t < seconds do end
end
local function call(src, name, ...)
    Test.advanceTicks(1, 50)
    local ok, res = Test.awaitCallback(src, name, ...)
    Test.assert(ok, name .. " raised: " .. tostring(res))
    if type(res) == "table" and res.__asxParts ~= nil then
        Test.advanceTicks(2, 50)
        res = Test.callServerExport("asx-vehicles", "AsxWirePeek", res.__asxParts)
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
    local r = Test.callServerExport("asx-vehicles", name, ...)
    if type(r) == "table" and type(r.ok) == "boolean" then
        return r.ok, r.ok and r.value or r.error
    end
    return r
end

Test.advanceTicks(5, 50)
if core("IsPlayerLoaded", 1) ~= true then
    Test.connectPlayer(1, "Driver", "cta:0000000000000v01")
    local _, c1 = core("CreateCharacter", 1, { firstname = "Vic", lastname = "Drive", dob = "1990-01-01", sex = "m", height = 180, slot = 1 })
    core("LoadCharacter", 1, c1)
end
Test.connectPlayer(81, "VehUnloaded", "cta:0000000000000v81")
Test.advanceTicks(1, 50)

local cid1 = core("GetPlayerData", 1).citizenid

-- 1. Unloaded player (81) refused everywhere.
Test.assert(call(81, "asx:vehicles:dealer").ok == false, "unloaded dealer refused")
Test.assert(call(81, "asx:vehicles:buy", "sanchez", "bank").ok == false, "unloaded buy refused")
Test.assert(call(81, "asx:vehicles:lock").ok == false, "unloaded lock refused")
Test.assert(call(81, "asx:vehicles:givekey", 1).ok == false, "unloaded givekey refused")
Test.assert(veh("Spawn", 81, "ABCD1234", 0, 0, 0, 0) == false, "unloaded Spawn refused")

-- 2. Wrong argument types on exports & callbacks.
Test.assertEq(#veh("GetOwned", nil), 0, "GetOwned nil")
Test.assertEq(#veh("GetOwned", 123), 0, "GetOwned numeric")
Test.assertEq(veh("HasKey", nil, "ABCD1234"), false, "HasKey nil cid")
Test.assertEq(veh("HasKey", cid1, nil), false, "HasKey nil plate")
Test.assertEq(veh("HasKey", cid1, "bad!"), false, "HasKey invalid plate")
Test.assertEq(veh("GetSpawned", nil), nil, "GetSpawned nil")
Test.assertEq(veh("GetSpawned", 123), nil, "GetSpawned numeric")
Test.assertEq(veh("NearestSpawned", "abc", 5), nil, "NearestSpawned string src")
Test.assertEq(veh("SpawnedByNetId", 987654), nil, "SpawnedByNetId unknown net id")
Test.assert(veh("CreateOwned", nil, "sultan", "truck_route") == false, "CreateOwned nil cid")
Test.assert(veh("CreateOwned", cid1, "not_a_car", "truck_route") == false, "CreateOwned unknown model")
Test.assert(veh("CreateOwned", cid1, nil, "truck_route") == false, "CreateOwned nil model")
Test.assert(veh("CreateOwned", cid1, "sultan", nil) == false, "CreateOwned nil garage")
Test.assert(veh("Spawn", "abc", "ABCD1234", 0, 0, 0, 0) == false, "Spawn string src")
Test.assert(veh("Spawn", 1, nil, 0, 0, 0, 0) == false, "Spawn nil plate")
Test.assert(veh("Spawn", 1, "bad plate", 0, 0, 0, 0) == false, "Spawn bad plate")
Test.assert(veh("Despawn", nil, "stored") == false, "Despawn nil plate")
Test.assert(veh("Despawn", "ABCD1234", "exploded") == false, "Despawn bad state")

moveTo(-5284.2, 3466.2, 65.9) -- harbor_motors
local owned0 = #veh("GetOwned", cid1)
local bank0 = core("GetMoney", 1, "bank")
local cash0 = core("GetMoney", 1, "cash")

pause(1.2)
local badModels = table.pack(nil, 123, {}, "nosuch", "police") -- police is a job car, not for sale
for i = 1, badModels.n do
    pause(0.35)
    Test.assert(call(1, "asx:vehicles:buy", badModels[i], "bank").ok == false, "buy rejects model=" .. tostring(badModels[i]))
end
-- Overdraft buy (infernus costs 160000): ensure bank < 160000 and verify refusal + conservation.
if core("GetMoney", 1, "bank") >= 160000 then
    core("SetMoney", 1, "bank", 5000, "cap")
    bank0 = 5000
end
pause(0.35)
Test.assert(call(1, "asx:vehicles:buy", "infernus", "bank").ok == false, "unaffordable buy refused")
Test.assertEq(core("GetMoney", 1, "bank"), bank0, "bank conserved after failed buys")
Test.assertEq(core("GetMoney", 1, "cash"), cash0, "cash conserved after failed buys")
Test.assertEq(#veh("GetOwned", cid1), owned0, "no vehicle created on failed buys")

-- Valid buy conservation: exact price deducted, 1 vehicle created.
core("AddMoney", 1, "bank", 10000, "car fund")
Test.advanceTicks(1, 50)
local bankBeforeBuy = core("GetMoney", 1, "bank")
pause(0.35)
local bought = call(1, "asx:vehicles:buy", "sanchez", "bank")
Test.assert(bought.ok == true and bought.bought and type(bought.bought.plate) == "string", "bought sanchez: " .. tostring(bought.error))
Test.assertEq(core("GetMoney", 1, "bank"), bankBeforeBuy - 7500, "exact sanchez price deducted")
Test.assertEq(#veh("GetOwned", cid1), owned0 + 1, "one vehicle added")
local plate = bought.bought.plate

-- 3. Disconnect mid-action: spawn owned vehicle, disconnect player -> empty car auto-parked, post-drop lock refused.
Test.advanceTicks(1, 50)
local spOk, netId = veh("Spawn", 1, plate, -5284.2, 3466.2, 65.9, 0.0)
Test.assert(spOk == true and type(netId) == "number", "spawned car: " .. tostring(netId))
Test.assert(veh("GetSpawned", plate) ~= nil, "car is tracked as spawned")
Test.assert(veh("Spawn", 1, plate, -5284.2, 3466.2, 65.9, 0.0) == false, "cannot spawn twice")

Test.callServerExport("asx-core", "AsxEngineEmit", "playerDropped", 1, "disconnected")
Test.advanceTicks(3, 50)
Test.assertEq(veh("GetSpawned", plate), nil, "empty owned car auto-parked on disconnect")
pause(0.6)
Test.assert(call(1, "asx:vehicles:lock").ok == false, "lock refused after drop")
Test.assert(core("LoadCharacter", 1, cid1) == true, "driver reloaded")
Test.advanceTicks(1, 50)
Test.assertEq(#veh("GetOwned", cid1), owned0 + 1, "ownership preserved after disconnect")

-- 4. Rate limit on asx:vehicles:lock (4 per 2s) and recovery.
local sp2 = veh("Spawn", 1, plate, -5284.2, 3466.2, 65.9, 0.0)
Test.assert(sp2 == true, "respawned after reload")
pause(2.1)
local hitThrottle = false
for _ = 1, 8 do
    local rl = call(1, "asx:vehicles:lock")
    if not rl.ok and rl.error == "slow down" then
        hitThrottle = true
        break
    end
end
Test.assert(hitThrottle == true, "vehicles lock throttle triggered")
pause(1.0)
Test.assert(call(1, "asx:vehicles:lock").ok == true, "vehicles lock recovers after throttle drain")
veh("Despawn", plate, "stored")
