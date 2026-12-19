-- Owned vehicles. The server spawns them, keeps their state in asx_vehicles and decides who may
-- lock them; clients only ask.

local D = ASXDealerConfig
local spawned = {} -- plate -> { netId, owner, locked }
local busy = {}    -- plate -> true while a spawn or despawn runs
local PLATE_CHARS = "ABCDEFGHJKLMNPRSTUVWXYZ23456789"

local function trusted()
    local invoker = type(GetInvokingResource) == "function" and GetInvokingResource() or nil
    if invoker == nil or invoker == GetCurrentResourceName() or invoker:sub(1, 4) == "asx-" then
        return true
    end
    for _, name in ipairs(ASXConfig.trustedResources or {}) do
        if name == invoker then
            return true
        end
    end
    return false
end

local function result(ok, v)
    if ok then
        return { ok = true, value = v }
    end
    return { ok = false, error = tostring(v or "failed") }
end

local function db(fn, ...)
    local ok, a = pcall(fn, ...)
    if not ok then
        local msg = tostring(a)
        if msg:find("CreateThread", 1, true) or msg:find("DB calls per tick", 1, true) then
            return nil, "busy"
        end
        print(("[asx-vehicles] database error: %s"):format(msg))
        return nil, "failed"
    end
    return a
end

local function validPlate(p)
    return type(p) == "string" and #p >= 2 and #p <= 8 and p:find("^[%u%d]+$") ~= nil
end

local function newPlate()
    local out = {}
    for i = 1, 8 do
        local n = math.random(1, #PLATE_CHARS)
        out[i] = PLATE_CHARS:sub(n, n)
    end
    return table.concat(out)
end

local function dist2(ax, ay, az, b)
    local dx, dy, dz = ax - b.x, ay - b.y, az - b.z
    return dx * dx + dy * dy + dz * dz
end

local function insertStep(plate, citizenid, model, garage, job)
    return {
        query = "INSERT INTO asx_vehicles (plate, citizenid, model, job, state, garage, state_changed_at, created_at) VALUES (?, ?, ?, NULLIF(?, ''), 'stored', ?, ?, ?)",
        values = { plate, citizenid, model, job or "", garage, os.time(), os.time() },
    }
end

local function hasKey(citizenid, plate)
    local row = db(MySQL.single.await, [[
        SELECT (SELECT COUNT(*) FROM asx_vehicles WHERE plate = ? AND citizenid = ?)
             + (SELECT COUNT(*) FROM asx_vehicle_keys WHERE plate = ? AND citizenid = ?) AS n]], { plate, citizenid, plate, citizenid })
    return row ~= nil and (tonumber(row.n) or 0) > 0
end

local function owned(citizenid)
    local rows = db(MySQL.query.await,
        "SELECT plate, model, state, garage, impound_fee FROM asx_vehicles WHERE citizenid = ? ORDER BY created_at", { citizenid }) or {}
    for _, r in ipairs(rows) do
        local def = ASXVehicles[r.model]
        r.label = def and def.label or r.model
        r.class = def and def.class or ""
    end
    return rows
end

--- Creates a vehicle without payment (jobs, admins, starter cars).
local function createOwned(citizenid, model, garage, job)
    if type(citizenid) ~= "string" or ASXVehicles[model] == nil or type(garage) ~= "string" then
        return false, "invalid vehicle"
    end
    for _ = 1, 3 do
        local plate = newPlate()
        if MySQL.transaction.await({ insertStep(plate, citizenid, model, garage, job) }) then
            return true, plate
        end
    end
    return false, "could not register the vehicle"
end

local function spawn(src, plate, x, y, z, heading)
    local xPlayer = ASX.GetPlayerFromId(tonumber(src) or -1)
    if xPlayer == nil or not validPlate(plate) then
        return false, "invalid vehicle"
    end
    if busy[plate] or spawned[plate] then
        return false, "that vehicle is already out"
    end
    busy[plate] = true
    local ok, a, b = pcall(function()
        local row = db(MySQL.single.await, "SELECT citizenid, model, state FROM asx_vehicles WHERE plate = ?", { plate })
        if row == nil then
            return false, "vehicle not found"
        end
        if row.state ~= "stored" then
            return false, row.state == "impound" and "that vehicle is impounded" or "that vehicle is already out"
        end
        if row.citizenid ~= xPlayer.citizenid and not hasKey(xPlayer.citizenid, plate) then
            return false, "you have no key for that vehicle"
        end
        local def = ASXVehicles[row.model]
        if def == nil then
            return false, "this model is no longer available"
        end
        local bucket = type(GetPlayerRoutingBucket) == "function" and GetPlayerRoutingBucket(src) or 0
        local okSpawn, netId = pcall(SpawnServerVehicle, def.hash, x, y, z, math.rad(heading or 0), {
            plate = plate, locked = true, owner_identity = row.citizenid, routing_bucket = bucket, persist = false,
        })
        if not okSpawn or type(netId) ~= "number" or netId <= 0 then
            return false, "the vehicle could not be brought out here"
        end
        local n = db(MySQL.update.await, "UPDATE asx_vehicles SET state = 'out', state_changed_at = ? WHERE plate = ? AND state = 'stored'", { os.time(), plate })
        if (n or 0) < 1 then
            pcall(DeleteServerVehicle, netId)
            return false, "that vehicle is already out"
        end
        spawned[plate] = { netId = netId, at = os.time(), owner = row.citizenid, locked = true, pos = { x = x, y = y, z = z } }
        SetStateBag("entity:" .. netId, "veh:locked", true, true)
        SetStateBag("entity:" .. netId, "asx:plate", plate, true)
        return true, netId
    end)
    busy[plate] = nil
    if not ok then
        print(("[asx-vehicles] spawn error: %s"):format(tostring(a)))
        return false, "failed"
    end
    return a, b
end

local tempSeq = 0
-- Temp plates carry a code for this server run, so a plate from before a restart never matches the
-- trunk or glovebox that was saved under it.
local tempRun
do
    local base = #PLATE_CHARS
    local n, out = os.time() % (base * base * base), {}
    for i = 3, 1, -1 do
        local k = n % base
        out[i] = PLATE_CHARS:sub(k + 1, k + 1)
        n = n // base
    end
    tempRun = table.concat(out)
end

--- Service vehicle for a job garage: spawned and tracked, never written to asx_vehicles.
local function spawnTemp(src, model, x, y, z, heading)
    local xPlayer = ASX.GetPlayerFromId(tonumber(src) or -1)
    local def = ASXVehicles[model]
    if xPlayer == nil or def == nil then
        return false, "invalid vehicle"
    end
    local plate
    repeat
        tempSeq = tempSeq + 1
        plate = ("T%s%04d"):format(tempRun, tempSeq % 10000)
    until spawned[plate] == nil
    local bucket = type(GetPlayerRoutingBucket) == "function" and GetPlayerRoutingBucket(src) or 0
    local okSpawn, netId = pcall(SpawnServerVehicle, def.hash, x, y, z, math.rad(heading or 0), {
        plate = plate, locked = false, owner_identity = xPlayer.citizenid, routing_bucket = bucket, persist = false,
    })
    if not okSpawn or type(netId) ~= "number" or netId <= 0 then
        return false, "the vehicle could not be brought out here"
    end
    spawned[plate] = { netId = netId, at = os.time(), owner = xPlayer.citizenid, locked = false, temp = true, pos = { x = x, y = y, z = z } }
    SetStateBag("entity:" .. netId, "asx:plate", plate, true)
    return true, plate
end

local function despawn(plate, state, garage, fee)
    if not validPlate(plate) or (state ~= "stored" and state ~= "impound") or busy[plate] then
        return false, "invalid request"
    end
    if spawned[plate] and spawned[plate].temp then
        pcall(DeleteServerVehicle, spawned[plate].netId)
        spawned[plate] = nil
        return true
    end
    fee = math.tointeger(tonumber(fee or 0)) or 0
    busy[plate] = true
    local car = spawned[plate]
    local n = db(MySQL.update.await,
        "UPDATE asx_vehicles SET state = ?, garage = COALESCE(NULLIF(?, ''), garage), impound_fee = ?, state_changed_at = ? WHERE plate = ?",
        { state, type(garage) == "string" and garage or "", math.max(0, fee), os.time(), plate })
    if (n or 0) < 1 then
        busy[plate] = nil
        return false, "vehicle not found"
    end
    if car then
        pcall(DeleteServerVehicle, car.netId)
        spawned[plate] = nil
    end
    busy[plate] = nil
    return true
end

--- Closest spawned owned vehicle to a player. With a citizenid, cars that character owns or holds a
--- key for win over closer cars of strangers.
local function nearest(src, radius, citizenid)
    local x, y, z = GetPlayerCoords(src)
    if not tonumber(x) then
        return nil
    end
    local reach2 = (tonumber(radius) or 5) ^ 2
    local best, bestD, mine, mineD = nil, reach2, nil, reach2
    for plate, car in pairs(spawned) do
        -- The live position is synced once per server tick; until then use where it was spawned.
        local st = GetSpawnedVehicleState(car.netId)
        car.pos = st and st.pos or car.pos
        if car.pos then
            local d = dist2(x, y, z, car.pos)
            if d <= reach2 then
                local found = {
                    plate = plate, netId = car.netId, owner = car.owner, locked = car.locked, distance = math.sqrt(d),
                    occupied = st ~= nil and next(st.seats or {}) ~= nil,
                    seats = st and st.seats or {},
                }
                if d <= bestD then
                    best, bestD = found, d
                end
                if citizenid ~= nil and d <= mineD and (car.owner == citizenid or hasKey(citizenid, plate)) then
                    mine, mineD = found, d
                end
            end
        end
    end
    return mine or best
end

-- Network --------------------------------------------------------------------------------------

lib.callback.register("asx:vehicles:lock", function(src)
    if not lib.throttle("asx:vehicles:lock", src, 4, 2) then
        return { ok = false, error = "slow down" }
    end
    local xPlayer = ASX.GetPlayerFromId(src)
    local car = xPlayer and nearest(src, D.keyReach, xPlayer.citizenid)
    if car == nil then
        return { ok = false, error = "no vehicle of yours nearby" }
    end
    if car.owner ~= xPlayer.citizenid and not hasKey(xPlayer.citizenid, car.plate) then
        return { ok = false, error = "you have no key for that vehicle" }
    end
    local locked = not spawned[car.plate].locked
    spawned[car.plate].locked = locked
    SetStateBag("entity:" .. car.netId, "veh:locked", locked, true)
    SetStateBag("entity:" .. car.netId, "vehicle:locked", locked, true)
    return { ok = true, locked = locked, plate = car.plate, netId = car.netId }
end)

local MAX_KEYS_PER_PLATE = 8

lib.callback.register("asx:vehicles:givekey", function(src, target)
    if not lib.throttle("asx:vehicles:key", src, 4, 1) then
        return { ok = false, error = "slow down" }
    end
    local xPlayer, other = ASX.GetPlayerFromId(src), ASX.GetPlayerFromId(tonumber(target) or -1)
    local car = xPlayer and nearest(src, D.keyReach, xPlayer.citizenid)
    if car == nil or car.owner ~= xPlayer.citizenid then
        return { ok = false, error = "stand next to a vehicle you own" }
    end
    if other == nil or other.citizenid == xPlayer.citizenid then
        return { ok = false, error = "that person is not here" }
    end
    local ax, ay, az = GetPlayerCoords(src)
    if dist2(ax, ay, az, other.getCoords()) > 25 then
        return { ok = false, error = "you need to be next to them" }
    end
    local held = db(MySQL.single.await, "SELECT COUNT(*) AS n FROM asx_vehicle_keys WHERE plate = ? AND citizenid <> ?", { car.plate, other.citizenid })
    if held == nil then
        return { ok = false, error = "busy" }
    end
    if (tonumber(held.n) or 0) >= MAX_KEYS_PER_PLATE then
        return { ok = false, error = "that vehicle already has too many keys out" }
    end
    local okInsert = db(MySQL.query.await,
        "INSERT INTO asx_vehicle_keys (plate, citizenid, granted_by, created_at) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE created_at = VALUES(created_at)",
        { car.plate, other.citizenid, xPlayer.citizenid, os.time() })
    if okInsert == nil then
        return { ok = false, error = "busy" }
    end
    TriggerClientEvent("asx:vehicles:notice", other.source, ("You got a key for %s."):format(car.plate))
    return { ok = true, plate = car.plate }
end)

--- The owner takes a key back; the target is a player id or, for someone offline, a citizen id.
lib.callback.register("asx:vehicles:revokekey", function(src, target)
    if not lib.throttle("asx:vehicles:key", src, 4, 1) then
        return { ok = false, error = "slow down" }
    end
    local xPlayer = ASX.GetPlayerFromId(src)
    local car = xPlayer and nearest(src, D.keyReach, xPlayer.citizenid)
    if car == nil or car.owner ~= xPlayer.citizenid then
        return { ok = false, error = "stand next to a vehicle you own" }
    end
    local citizenid
    if tonumber(target) then
        local other = ASX.GetPlayerFromId(tonumber(target))
        citizenid = other and other.citizenid or nil
    elseif type(target) == "string" and #target <= 12 then
        citizenid = target
    end
    if citizenid == nil or citizenid == xPlayer.citizenid then
        return { ok = false, error = "no such key" }
    end
    local n = db(MySQL.update.await, "DELETE FROM asx_vehicle_keys WHERE plate = ? AND citizenid = ?", { car.plate, citizenid })
    if n == nil then
        return { ok = false, error = "busy" }
    end
    if n < 1 then
        return { ok = false, error = "no such key" }
    end
    return { ok = true, plate = car.plate }
end)

local function dealerState(src)
    local list = {}
    for model, def in pairs(ASXVehicles) do
        if def.price then
            list[#list + 1] = { model = model, label = def.label, class = def.class, seats = def.seats, price = def.price }
        end
    end
    table.sort(list, function(a, b) return a.price < b.price end)
    return {
        ok = true, dealer = D.label, vehicles = list,
        cash = ASX.core("GetMoney", src, "cash") or 0, bank = ASX.core("GetMoney", src, "bank") or 0,
    }
end

local function atDealer(src)
    local x, y, z = GetPlayerCoords(src)
    return tonumber(x) and dist2(x, y, z, D) <= (D.reach + 2) ^ 2
end

lib.callback.register("asx:vehicles:dealer", function(src)
    if ASX.GetPlayerFromId(src) == nil or not atDealer(src) then
        return { ok = false, error = "you are too far away" }
    end
    return dealerState(src)
end)

lib.callback.register("asx:vehicles:buy", function(src, model, account)
    if not lib.throttle("asx:vehicles:buy", src, 4, 1) then
        return { ok = false, error = "slow down" }
    end
    local xPlayer = ASX.GetPlayerFromId(src)
    local def = type(model) == "string" and ASXVehicles[model]
    if xPlayer == nil or not def or not def.price then
        return { ok = false, error = "that vehicle is not for sale" }
    end
    if not atDealer(src) then
        return { ok = false, error = "you are too far away" }
    end
    if account ~= "cash" and account ~= "bank" then
        account = "bank"
    end
    local plate
    local ok, err
    for _ = 1, 3 do
        plate = newPlate()
        ok, err = ASX.core("ChangeMoneyWith", src, account, -def.price, "Bought " .. def.label,
            { insertStep(plate, xPlayer.citizenid, model, D.garage) })
        if ok or err == "insufficient funds" or err == "busy" then
            break
        end
    end
    if not ok then
        return { ok = false, error = err == "insufficient funds" and "not enough money" or err }
    end
    local res = dealerState(src)
    res.bought = { plate = plate, label = def.label }
    return res
end)

-- Lifecycle ------------------------------------------------------------------------------------

--- Puts away the empty cars of a character that leaves.
local function parkFor(citizenid)
    for plate, car in pairs(spawned) do
        if car.owner == citizenid then
            local st = GetSpawnedVehicleState(car.netId)
            if st == nil or next(st.seats or {}) == nil then
                despawn(plate, "stored")
            end
        end
    end
end

AddEventHandler("asx:playerLogout", function(src, citizenid)
    if type(citizenid) == "string" then
        parkFor(citizenid)
    end
end)

AddEventHandler("playerDropped", function()
    local live = {}
    for _, d in ipairs(ASX.core("GetPlayers") or {}) do
        live[d.citizenid] = true
    end
    for _, car in pairs(spawned) do
        if not live[car.owner] then
            parkFor(car.owner)
        end
    end
end)

-- Every minute: a car whose entity is gone goes back to its garage, and so does an empty car whose
-- owner is no longer playing (it may have been occupied when the owner left).
local SWEEP_SECONDS, SWEEP_GRACE = 60, 30

local EMPTY_PARK_SECONDS = 300 -- empty this long, continuously, before an owner-less car is parked

local function sweepSpawned()
    local players = ASX.core("GetPlayers")
    if type(players) ~= "table" then
        return
    end
    local live, liveList = {}, {}
    for _, d in ipairs(players) do
        live[d.citizenid] = true
        liveList[#liveList + 1] = d.citizenid
    end
    local now = os.time()
    local stale = {}
    for plate, car in pairs(spawned) do
        if now - (car.at or 0) >= SWEEP_GRACE and not busy[plate] then
            local st = GetSpawnedVehicleState(car.netId)
            if st == nil then
                -- One missed read can be a hiccup: the entity must be gone twice in a row.
                car.misses = (car.misses or 0) + 1
                if car.misses >= 2 then
                    stale[#stale + 1] = plate
                end
            else
                car.misses = nil
                if next(st.seats or {}) ~= nil then
                    car.emptySince = nil
                else
                    car.emptySince = car.emptySince or now
                    if not live[car.owner] and now - car.emptySince >= EMPTY_PARK_SECONDS then
                        -- A friend who is online and holds a key may still want the car.
                        local wanted = false
                        for _, cid in ipairs(liveList) do
                            if hasKey(cid, plate) then
                                wanted = true
                                break
                            end
                        end
                        if not wanted then
                            stale[#stale + 1] = plate
                        end
                    end
                end
            end
        end
    end
    for _, plate in ipairs(stale) do
        despawn(plate, "stored")
    end
end

CreateThread(function()
    while true do
        Wait(SWEEP_SECONDS * 1000)
        pcall(sweepSpawned)
    end
end)

CreateThread(function()
    -- Spawned cars do not survive a restart: put every car that was out back in its garage.
    db(MySQL.update.await, "UPDATE asx_vehicles SET state = 'stored', state_changed_at = ? WHERE state = 'out'", { os.time() })
end)

AddEventHandler("onResourceStop", function(name)
    if name == GetCurrentResourceName() then
        for _, car in pairs(spawned) do
            pcall(DeleteServerVehicle, car.netId)
        end
    end
end)

-- Exports --------------------------------------------------------------------------------------

exports("GetCatalog", function() return ASXVehicles end)
exports("GetOwned", function(citizenid) return type(citizenid) == "string" and owned(citizenid) or {} end)
exports("HasKey", function(citizenid, plate) return type(citizenid) == "string" and validPlate(plate) and hasKey(citizenid, plate) end)
exports("CreateOwned", function(...)
    if not trusted() then return result(false, "caller not allowed") end
    return result(createOwned(...))
end)
exports("Spawn", function(...)
    if not trusted() then return result(false, "caller not allowed") end
    return result(spawn(...))
end)
exports("SpawnTemp", function(...)
    if not trusted() then return result(false, "caller not allowed") end
    return result(spawnTemp(...))
end)
exports("Despawn", function(...)
    if not trusted() then return result(false, "caller not allowed") end
    return result(despawn(...))
end)
exports("GetSpawned", function(plate)
    local car = spawned[plate]
    if car == nil then
        return nil
    end
    local st = GetSpawnedVehicleState(car.netId)
    return { netId = car.netId, owner = car.owner, locked = car.locked, pos = st and st.pos or car.pos, occupied = st ~= nil and next(st.seats or {}) ~= nil }
end)
exports("SpawnedByNetId", function(netId)
    netId = tonumber(netId)
    for plate, car in pairs(spawned) do
        if car.netId == netId then
            return { plate = plate, netId = car.netId, owner = car.owner, locked = car.locked, distance = 0 }
        end
    end
    return nil
end)
exports("NearestSpawned", function(src, radius) return nearest(tonumber(src) or -1, radius) end)
