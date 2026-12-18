-- Server-authoritative personal vehicle garage with strict ownership & plate/model sanitization.
-- Automatically persists into isolated SQLite WAL table `res_americasm_garage_vehicles` via
-- parameterized `DbExecute`/`DbQuery` when configured on the server VM, with clean
-- in-memory fallback for standalone tests.

local playerGarages = {} -- [ownerCtaId] = { [plate] = { plate, model, garageId, stored, locked, state, ownerCtaId } }
local plateOwners = {}   -- [plate] = ownerCtaId
local activeCtaByPid = {} -- [playerId] = ownerCtaId
local pendingTxByCta = {} -- [ownerCtaId] = { status, txId, plate, model, garageId, amount }
local nextTxSeq = 0
local storage = "unloaded" -- "unloaded" | "memory" | "sqlite" | "unavailable"
local startupResetDone = false
local GARAGE_DB_UNAVAILABLE = "garage database unavailable, please try again"
local GARAGE_INTERACT_RADIUS = 15.0

local function isFiniteNumber(n)
    return type(n) == "number" and n == n and n ~= math.huge and n ~= -math.huge
end

local function parsePlayerId(raw)
    local n = tonumber(raw)
    if not isFiniteNumber(n) then
        return nil
    end
    local pid = math.floor(n)
    if pid < 1 or pid > 65535 then
        return nil
    end
    return pid
end

local function resolvePlayerIdentity(rawPlayerId)
    local pid = parsePlayerId(rawPlayerId)
    if pid == nil then
        return nil, nil
    end
    if type(GetPlayerIdentifier) ~= "function" then
        return nil, nil
    end
    local ctaId = GetPlayerIdentifier(pid)
    if type(ctaId) ~= "string" or ctaId == "" then
        return nil, nil
    end
    activeCtaByPid[pid] = ctaId
    return pid, ctaId
end

local function isNearGarage(pid, garageId)
    local spot = GarageConfig.garages[garageId]
    if spot == nil or type(GetPlayerCoords) ~= "function" then
        return false
    end
    local px, py, pz = GetPlayerCoords(pid)
    if not isFiniteNumber(px) or not isFiniteNumber(py) or not isFiniteNumber(pz) then
        return false
    end
    local dx = px - spot.x
    local dy = py - spot.y
    local dz = pz - spot.z
    local dist = math.sqrt(dx * dx + dy * dy + dz * dz)
    return isFiniteNumber(dist) and dist <= GARAGE_INTERACT_RADIUS
end

local function initGarageDb()
    if storage == "memory" or storage == "sqlite" then
        return storage == "sqlite"
    end
    if type(DbExecute) ~= "function" or type(DbQuery) ~= "function" then
        if storage == "unloaded" then
            storage = "memory"
        end
        return false
    end
    local ok, result = pcall(
        DbExecute,
        "CREATE TABLE IF NOT EXISTS res_americasm_garage_vehicles (plate TEXT PRIMARY KEY, owner_cta_id TEXT NOT NULL, model TEXT NOT NULL, garage_id TEXT NOT NULL, stored INTEGER NOT NULL, locked INTEGER NOT NULL)",
        {}
    )
    if ok and type(result) == "number" then
        storage = "sqlite"
        if not startupResetDone then
            local okReset = pcall(
                DbExecute,
                "UPDATE res_americasm_garage_vehicles SET stored = 1 WHERE stored = 0",
                {}
            )
            if okReset then
                startupResetDone = true
            end
        end
    elseif storage == "unloaded" and not ok
        and string.find(tostring(result), "database bridge is not available on this server", 1, true) then
        storage = "memory"
    else
        storage = "unavailable"
    end
    return storage == "sqlite"
end

local function persistNewVehicle(record)
    if storage == "unloaded" or storage == "unavailable" then
        initGarageDb()
    end
    if storage == "memory" then
        return true
    end
    if storage ~= "sqlite" then
        return false
    end
    local ok, affected = pcall(
        DbExecute,
        "INSERT INTO res_americasm_garage_vehicles (plate, owner_cta_id, model, garage_id, stored, locked) VALUES (?, ?, ?, ?, ?, ?)",
        {
            record.plate,
            record.ownerCtaId,
            record.model,
            record.garageId,
            record.stored and 1 or 0,
            record.locked and 1 or 0,
        }
    )
    return ok == true and affected == 1
end

local function persistVehicleState(record)
    if storage == "unloaded" or storage == "unavailable" then
        initGarageDb()
    end
    if storage == "memory" then
        return true
    end
    if storage ~= "sqlite" or type(record.ownerCtaId) ~= "string" or record.ownerCtaId == "" then
        return false
    end
    local ok, res = pcall(
        DbExecute,
        "UPDATE res_americasm_garage_vehicles SET stored = ?, locked = ?, garage_id = ? WHERE plate = ? AND owner_cta_id = ?",
        {
            record.stored and 1 or 0,
            record.locked and 1 or 0,
            record.garageId,
            record.plate,
            record.ownerCtaId,
        }
    )
    return ok == true and res == 1
end

local function lookupPlateOwner(plate)
    if plateOwners[plate] ~= nil then
        return plateOwners[plate], nil
    end
    if storage == "unloaded" or storage == "unavailable" then
        initGarageDb()
    end
    if storage == "memory" then
        return nil, nil
    end
    if storage ~= "sqlite" then
        return nil, GARAGE_DB_UNAVAILABLE
    end
    local ok, rows = pcall(
        DbQuery,
        "SELECT owner_cta_id FROM res_americasm_garage_vehicles WHERE plate = ?",
        { plate }
    )
    if not ok or type(rows) ~= "table" then
        return nil, GARAGE_DB_UNAVAILABLE
    end
    if type(rows[1]) == "table" then
        local owner = rows[1].owner_cta_id
        if type(owner) == "string" and owner ~= "" then
            plateOwners[plate] = owner
            return owner, nil
        end
    end
    return nil, nil
end

local function loadGarageFromDb(ownerCtaId)
    if storage == "unloaded" or storage == "unavailable" then
        initGarageDb()
    end
    if storage == "memory" then
        return {}
    end
    if storage ~= "sqlite" or type(ownerCtaId) ~= "string" or ownerCtaId == "" then
        return nil
    end
    local garage = {}
    local ok, rows = pcall(
        DbQuery,
        "SELECT plate, owner_cta_id, model, garage_id, stored, locked FROM res_americasm_garage_vehicles WHERE owner_cta_id = ?",
        { ownerCtaId }
    )
    if not ok or type(rows) ~= "table" then
        return nil
    end
    for _, row in ipairs(rows) do
        if type(row) == "table" then
            local plate = SanitizePlate(row.plate)
            local model = SanitizeGarageVehicleModel(row.model)
            local garageId = NormalizeGarageId(row.garage_id)
            if plate ~= nil and model ~= nil and garageId ~= nil then
                local isStored = (tonumber(row.stored) or 1) ~= 0
                garage[plate] = {
                    plate = plate,
                    model = model,
                    garageId = garageId,
                    stored = isStored,
                    locked = (tonumber(row.locked) or 1) ~= 0,
                    state = isStored and "stored" or "active",
                    ownerCtaId = ownerCtaId,
                }
                plateOwners[plate] = ownerCtaId
            end
        end
    end
    return garage
end

local function ensureGarage(ctaId)
    if type(ctaId) ~= "string" or ctaId == "" then
        return nil, "player identity unavailable"
    end
    if playerGarages[ctaId] == nil then
        local loaded = loadGarageFromDb(ctaId)
        if loaded == nil then
            return nil, GARAGE_DB_UNAVAILABLE
        end
        playerGarages[ctaId] = loaded
    end
    return playerGarages[ctaId], nil
end

local function countOwnedVehicles(garage)
    local n = 0
    for _ in pairs(garage) do
        n = n + 1
    end
    return n
end

local function syncGarageSummary(pid, ctaId)
    local garage = ensureGarage(ctaId)
    if garage == nil then
        return
    end
    local total = 0
    local stored = 0
    local list = {}
    for plate, veh in pairs(garage) do
        total = total + 1
        if veh.stored then
            stored = stored + 1
        end
        list[#list + 1] = {
            plate = plate,
            model = veh.model,
            garageId = veh.garageId,
            stored = veh.stored,
            locked = veh.locked,
        }
    end
    table.sort(list, function(a, b)
        return a.plate < b.plate
    end)
    SetStateBag(
        "player:" .. tostring(pid),
        "garage:summary",
        string.format('{"owned":%d,"stored":%d,"max":%d}', total, stored, GarageConfig.maxVehiclesPerPlayer),
        true
    )
    TriggerClientEvent("cta:garage:listUpdated", pid, list)
end

local function registerVehicle(playerId, rawModel, rawPlate, rawGarageId)
    local pid, ctaId = resolvePlayerIdentity(playerId)
    local model = SanitizeGarageVehicleModel(rawModel)
    local plate = SanitizePlate(rawPlate)
    local garageId = NormalizeGarageId(rawGarageId)
    if pid == nil or ctaId == nil then
        return false, "player identity unavailable"
    end
    if model == nil or plate == nil or garageId == nil then
        return false, "invalid model, plate (2-10 A-Z/0-9/-), or garage id"
    end
    local existingOwner, lookupErr = lookupPlateOwner(plate)
    if lookupErr ~= nil then
        return false, lookupErr
    end
    if existingOwner ~= nil then
        return false, "license plate already registered"
    end
    local garage, garageErr = ensureGarage(ctaId)
    if garage == nil then
        return false, garageErr
    end
    if countOwnedVehicles(garage) >= GarageConfig.maxVehiclesPerPlayer then
        return false, "personal garage capacity reached"
    end
    local record = {
        plate = plate,
        model = model,
        garageId = garageId,
        stored = true,
        locked = true,
        state = "stored",
        ownerCtaId = ctaId,
    }
    if not persistNewVehicle(record) then
        return false, "garage database write failed"
    end
    garage[plate] = record
    plateOwners[plate] = ctaId
    syncGarageSummary(pid, ctaId)
    return true, record
end

local spawnedNetIds = {} -- [plate] = serverNetEntityId

local function encodePendingTx(tx)
    return table.concat({
        tostring(tx.status),
        tostring(tx.txId),
        tostring(tx.plate),
        tostring(tx.model),
        tostring(tx.garageId),
        tostring(math.floor(tonumber(tx.amount) or 0)),
    }, "|")
end

local function decodePendingTx(raw)
    if type(raw) ~= "string" or raw == "" then
        return nil
    end
    local status, txId, plate, model, garageId, amtStr =
        string.match(raw, "^([^|]+)|([^|]+)|([^|]+)|([^|]+)|([^|]+)|(%d+)$")
    local amount = tonumber(amtStr)
    if not status or not txId or not plate or not amount or amount <= 0 then
        return nil
    end
    return {
        status = status,
        txId = txId,
        plate = plate,
        model = model,
        garageId = garageId,
        amount = math.floor(amount),
    }
end

local function pendingTxKey(ctaId)
    return "garage_tx:" .. tostring(ctaId)
end

local function savePendingTx(ctaId, tx)
    pendingTxByCta[ctaId] = tx
    if type(SetResourceKvp) == "function" then
        pcall(SetResourceKvp, pendingTxKey(ctaId), encodePendingTx(tx))
    end
end

local function loadPendingTx(ctaId)
    if pendingTxByCta[ctaId] ~= nil then
        return pendingTxByCta[ctaId]
    end
    if type(GetResourceKvpString) == "function" then
        local ok, raw = pcall(GetResourceKvpString, pendingTxKey(ctaId))
        if ok and type(raw) == "string" and raw ~= "" then
            local decoded = decodePendingTx(raw)
            if decoded ~= nil then
                pendingTxByCta[ctaId] = decoded
                return decoded
            end
        end
    end
    return nil
end

local function clearPendingTx(ctaId)
    pendingTxByCta[ctaId] = nil
    if type(DeleteResourceKvp) == "function" then
        pcall(DeleteResourceKvp, pendingTxKey(ctaId))
    elseif type(SetResourceKvp) == "function" then
        pcall(SetResourceKvp, pendingTxKey(ctaId), "")
    end
end

-- Picks a plate nobody owns yet ("AM" + 5 digits).
local function freshPlate()
    for _ = 1, 64 do
        local plate = string.format("AM%05d", math.random(0, 99999))
        local owner, err = lookupPlateOwner(plate)
        if err ~= nil then
            return nil, err
        end
        if owner == nil then
            return plate, nil
        end
    end
    return nil, "no free plate, try again"
end

local function chargeBank(pid, price)
    local ok, res = pcall(function()
        return exports["americasm-economy"]:RemoveMoney(pid, "bank", price)
    end)
    if ok and type(res) == "table" and res.ok == true then
        return true
    end
    local why = (ok and type(res) == "table" and res.error) or "bank unavailable"
    return false, tostring(why)
end

local function refundBank(pid, price)
    local ok, res = pcall(function()
        return exports["americasm-economy"]:AddMoney(pid, "bank", price)
    end)
    return ok and type(res) == "table" and res.ok == true
end

local function reconcilePendingTx(pid, ctaId)
    local tx = loadPendingTx(ctaId)
    if tx == nil then
        return true, "none"
    end
    if tx.status == "pending" then
        -- Crash occurred before bank debit was recorded; drop safely without crediting.
        clearPendingTx(ctaId)
        return true, "cleared_unconfirmed"
    end
    if tx.status == "charged" or tx.status == "refund_pending" then
        local owner, err = lookupPlateOwner(tx.plate)
        if err ~= nil then
            return false, err
        end
        if owner == ctaId then
            -- Vehicle insert committed before crash; do not double-refund.
            clearPendingTx(ctaId)
            return true, "committed"
        end
        if refundBank(pid, tx.amount) then
            clearPendingTx(ctaId)
            return true, "refunded"
        end
        tx.status = "refund_pending"
        savePendingTx(ctaId, tx)
        return false, "refund_pending"
    end
    clearPendingTx(ctaId)
    return true, "none"
end

-- /garage buy <model> [garage]: pays from the bank and registers the car, stored, in that garage.
local function buyVehicle(playerId, rawModel, rawGarageId)
    local pid, ctaId = resolvePlayerIdentity(playerId)
    if pid == nil or ctaId == nil then
        return false, "player identity unavailable"
    end
    local model = SanitizeGarageVehicleModel(rawModel)
    local price = model and GarageConfig.forSale[model] or nil
    if price == nil then
        local names = {}
        for m in pairs(GarageConfig.forSale) do
            names[#names + 1] = m
        end
        table.sort(names)
        return false, "not for sale; choose one of: " .. table.concat(names, ", ")
    end
    local garageId = NormalizeGarageId(rawGarageId)
    if garageId == nil then
        return false, "unknown garage"
    end
    if not isNearGarage(pid, garageId) then
        return false, "must be within 15m of garage " .. garageId
    end
    if storage == "unloaded" or storage == "unavailable" then
        initGarageDb()
    end
    if storage ~= "sqlite" then
        return false, "garage database unavailable"
    end
    local reconOk, reconStatus = reconcilePendingTx(pid, ctaId)
    if not reconOk then
        return false, "previous purchase compensation still pending (" .. tostring(reconStatus) .. ")"
    end
    local garage, garageErr = ensureGarage(ctaId)
    if garage == nil then
        return false, garageErr
    end
    if countOwnedVehicles(garage) >= GarageConfig.maxVehiclesPerPlayer then
        return false, "personal garage capacity reached"
    end
    local plate, plateErr = freshPlate()
    if plate == nil then
        return false, plateErr or "no free plate, try again"
    end
    nextTxSeq = nextTxSeq + 1
    local tx = {
        status = "pending",
        txId = string.format("gtx_%d_%d", pid, nextTxSeq),
        plate = plate,
        model = model,
        garageId = garageId,
        amount = price,
    }
    savePendingTx(ctaId, tx)
    local paid, payErr = chargeBank(pid, price)
    if not paid then
        clearPendingTx(ctaId)
        return false, "payment declined ($" .. tostring(price) .. "): " .. payErr
    end
    tx.status = "charged"
    savePendingTx(ctaId, tx)
    local ok, res = registerVehicle(pid, model, plate, garageId)
    if not ok then
        tx.status = "refund_pending"
        savePendingTx(ctaId, tx)
        if not refundBank(pid, price) then
            return false, tostring(res) .. "; refund pending (tx " .. tx.txId .. "), contact support or reconnect to reconcile"
        end
        clearPendingTx(ctaId)
        return false, tostring(res) .. "; payment refunded"
    end
    clearPendingTx(ctaId)
    return true, { plate = plate, model = model, garageId = garageId, price = price }
end



local function storeVehicle(playerId, rawPlate, rawGarageId)
    local pid, ctaId = resolvePlayerIdentity(playerId)
    local plate = SanitizePlate(rawPlate)
    local garageId = NormalizeGarageId(rawGarageId)
    if pid == nil or ctaId == nil then
        return false, "player identity unavailable"
    end
    if plate == nil or garageId == nil then
        return false, "invalid plate or garage id"
    end
    if not isNearGarage(pid, garageId) then
        return false, "must be within 15m of garage " .. garageId
    end
    local garage, garageErr = ensureGarage(ctaId)
    if garage == nil then
        return false, garageErr
    end
    local owner, ownerErr = lookupPlateOwner(plate)
    if ownerErr ~= nil then
        return false, ownerErr
    end
    if owner ~= ctaId then
        return false, "only the vehicle owner can store this vehicle"
    end
    local veh = garage[plate]
    if veh == nil then
        return false, "vehicle not found"
    end
    if veh.stored or veh.state == "stored" then
        return false, "vehicle is already stored"
    end
    if veh.state == "spawning" or veh.state == "storing" then
        return false, "vehicle transition already in progress"
    end
    local prevLocked = veh.locked
    local prevGarageId = veh.garageId
    local netId = spawnedNetIds[plate]
    local liveState = nil
    local liveChecked = false
    -- Validate routing bucket & 25 m proximity BEFORE persisting `stored = 1` so a DB rollback
    -- failure or crash can never leave a distant/other-bucket vehicle marked stored (`SEC-MED-04`).
    if netId ~= nil and type(GetSpawnedVehicleState) == "function" then
        liveChecked = true
        liveState = GetSpawnedVehicleState(netId)
        if liveState ~= nil then
            local liveBucket = liveState.bucket
            if liveBucket == nil then
                liveBucket = liveState.routing_bucket
            end
            if liveBucket ~= nil and type(GetPlayerRoutingBucket) == "function" then
                local okB, pBucket = pcall(GetPlayerRoutingBucket, pid)
                if okB and isFiniteNumber(pBucket) and math.floor(pBucket) ~= math.floor(tonumber(liveBucket) or 0) then
                    return false, "vehicle is in a different routing bucket"
                end
            end
            local spot = GarageConfig.garages[garageId]
            if liveState.pos and spot then
                local dx = (liveState.pos.x or 0) - spot.x
                local dy = (liveState.pos.y or 0) - spot.y
                local dz = (liveState.pos.z or 0) - spot.z
                if (dx * dx + dy * dy + dz * dz) > (25.0 * 25.0) then
                    return false, "vehicle must be within 25m of the garage to store"
                end
            end
        end
    end
    veh.state = "storing"
    -- Persist stored state BEFORE deleting the live vehicle entity so a missing/deleted DB row or
    -- DB outage is rejected before deleting the world vehicle. If live world deletion fails, roll
    -- the row back to stored=0; if the entity was already gone (`liveChecked and liveState == nil`),
    -- clear the stale netId cleanly instead of softlocking storage (`SEC-MED-04`).
    veh.stored = true
    veh.locked = true
    veh.garageId = garageId
    if not persistVehicleState(veh) then
        veh.stored = false
        veh.locked = prevLocked
        veh.garageId = prevGarageId
        veh.state = "active"
        return false, "garage database write failed"
    end
    if netId ~= nil then
        if liveChecked and liveState == nil then
            spawnedNetIds[plate] = nil
        else
            if type(DeleteServerVehicle) ~= "function" then
                veh.stored = false
                veh.locked = prevLocked
                veh.garageId = prevGarageId
                veh.state = "active"
                persistVehicleState(veh)
                return false, "vehicle removal service unavailable"
            end
            local okDel, deleted = pcall(DeleteServerVehicle, netId)
            if not okDel or deleted ~= true then
                veh.stored = false
                veh.locked = prevLocked
                veh.garageId = prevGarageId
                veh.state = "active"
                persistVehicleState(veh)
                return false, "failed to remove the vehicle from the world"
            end
            spawnedNetIds[plate] = nil
        end
    end
    veh.state = "stored"
    syncGarageSummary(pid, ctaId)
    TriggerClientEvent("cta:garage:stored", pid, { plate = plate, garageId = garageId })
    return true, veh
end

local function spawnVehicle(playerId, rawPlate, rawGarageId)
    local pid, ctaId = resolvePlayerIdentity(playerId)
    local plate = SanitizePlate(rawPlate)
    local garageId = NormalizeGarageId(rawGarageId)
    if pid == nil or ctaId == nil then
        return false, "player identity unavailable"
    end
    if plate == nil or garageId == nil then
        return false, "invalid plate or garage id"
    end
    if not isNearGarage(pid, garageId) then
        return false, "must be within 15m of garage " .. garageId
    end
    local garage, garageErr = ensureGarage(ctaId)
    if garage == nil then
        return false, garageErr
    end
    local owner, ownerErr = lookupPlateOwner(plate)
    if ownerErr ~= nil then
        return false, ownerErr
    end
    if owner ~= ctaId then
        return false, "only the vehicle owner can spawn this vehicle"
    end
    local veh = garage[plate]
    if veh == nil then
        return false, "vehicle not found"
    end
    if not veh.stored or veh.state == "active" then
        return false, "vehicle is already spawned outside"
    end
    if veh.state == "spawning" or veh.state == "storing" then
        return false, "vehicle transition already in progress"
    end
    local existingNetId = spawnedNetIds[plate]
    if existingNetId ~= nil then
        local stillLive = true
        if type(GetSpawnedVehicleState) == "function" then
            stillLive = GetSpawnedVehicleState(existingNetId) ~= nil
        end
        if stillLive then
            veh.stored = false
            veh.state = "active"
            return false, "vehicle is already spawned outside"
        end
        spawnedNetIds[plate] = nil
    end
    local spot = GarageConfig.garages[garageId]
    local serverNetId = nil
    -- Never stack a car on top of one that still stands on the spot: try a few spots 3 m to each
    -- side along the garage heading, and refuse only when all of them are taken.
    local sx, sy, sz = spot.x, spot.y, spot.z
    if spot ~= nil and type(GetSpawnedVehicleState) == "function" then
        local function taken(x, y, z)
            for otherPlate, otherNetId in pairs(spawnedNetIds) do
                local okS, st = pcall(GetSpawnedVehicleState, otherNetId)
                if otherPlate ~= plate and okS and type(st) == "table" and type(st.pos) == "table" then
                    local dx = (tonumber(st.pos.x) or 0) - x
                    local dy = (tonumber(st.pos.y) or 0) - y
                    local dz = (tonumber(st.pos.z) or 0) - z
                    if dx * dx + dy * dy + dz * dz < 3.0 * 3.0 then
                        return true
                    end
                end
            end
            return false
        end
        local rad = math.rad(spot.heading or 0.0)
        -- Sideways is perpendicular to the heading (heading 0 faces +Y).
        local ux, uy = math.cos(rad), math.sin(rad)
        local found = false
        for _, off in ipairs({ 0.0, 3.5, -3.5, 7.0, -7.0 }) do
            local cx, cy = spot.x + ux * off, spot.y + uy * off
            if not taken(cx, cy, spot.z) then
                sx, sy, found = cx, cy, true
                break
            end
        end
        if not found then
            return false, "the garage spot is occupied; move the vehicles standing there first"
        end
    end
    if type(SpawnServerVehicle) ~= "function" then
        -- Without the spawn binding no entity would exist: never mark the car "outside".
        return false, "vehicle spawn service unavailable"
    end
    local bucket = (type(GetPlayerRoutingBucket) == "function" and GetPlayerRoutingBucket(pid)) or 0
    veh.state = "spawning"
    do
        -- Not persisted: the garage DB is the source of truth and resets stored = 1 on start, so a
        -- persisted entity would survive a restart next to a fresh spawn (garage-01).
        local okSpawn, netId = pcall(SpawnServerVehicle, veh.model, sx, sy, sz, math.rad(spot.heading or 0.0), {
            plate = veh.plate,
            locked = veh.locked,
            owner_identity = ctaId,
            routing_bucket = bucket,
            persist = false,
        })
        if not okSpawn or type(netId) ~= "number" or netId <= 0 then
            veh.state = "stored"
            return false, "failed to spawn server vehicle"
        end
        serverNetId = netId
        -- Re-check the player's routing bucket after creation: cancel if the player switched
        -- worlds in flight so no vehicle or event leaks across routing buckets (D07).
        local currentBucket = (type(GetPlayerRoutingBucket) == "function" and GetPlayerRoutingBucket(pid)) or 0
        if currentBucket ~= bucket then
            veh.state = "stored"
            if type(DeleteServerVehicle) == "function" then
                pcall(DeleteServerVehicle, serverNetId)
            end
            return false, "world changed during spawn; cancelled"
        end
        spawnedNetIds[veh.plate] = netId
    end
    local prevGarageId = veh.garageId
    veh.stored = false
    veh.state = "active"
    veh.garageId = garageId
    if not persistVehicleState(veh) then
        -- Not confirmed durable: take the entity back out instead of leaving a car the record
        -- still says is stored.
        veh.stored = true
        veh.state = "stored"
        veh.garageId = prevGarageId
        spawnedNetIds[veh.plate] = nil
        if type(DeleteServerVehicle) == "function" then
            pcall(DeleteServerVehicle, serverNetId)
        end
        return false, "garage database write failed"
    end
    syncGarageSummary(pid, ctaId)
    TriggerClientEvent("cta:garage:spawned", pid, {
        plate = veh.plate,
        model = veh.model,
        garageId = garageId,
        locked = veh.locked,
        net_id = serverNetId,
        x = sx,
        y = sy,
        z = sz,
        heading = spot.heading,
    })
    return true, veh
end

local LOCK_REACH = 15.0

local function toggleLock(playerId, rawPlate)
    local pid, ctaId = resolvePlayerIdentity(playerId)
    local plate = SanitizePlate(rawPlate)
    if pid == nil or ctaId == nil then
        return false, "player identity unavailable"
    end
    if plate == nil then
        return false, "invalid plate"
    end
    local garage, garageErr = ensureGarage(ctaId)
    if garage == nil then
        return false, garageErr
    end
    local owner, ownerErr = lookupPlateOwner(plate)
    if ownerErr ~= nil then
        return false, ownerErr
    end
    if owner ~= ctaId then
        return false, "access denied: you do not own plate " .. plate
    end
    local veh = garage[plate]
    if veh == nil then
        return false, "vehicle not found"
    end
    -- Locking works on the car standing next to you, never on a stored one or from across the map.
    if veh.stored or veh.state == "stored" then
        return false, "vehicle is stored"
    end
    local netId = spawnedNetIds[plate]
    if netId == nil or type(GetPlayerCoords) ~= "function" then
        return false, "vehicle is not in the world"
    end
    -- The live position is synced once per server tick; until then the garage spot it came out of.
    local live = type(GetSpawnedVehicleState) == "function" and GetSpawnedVehicleState(netId) or nil
    if live == nil or type(live.pos) ~= "table" then
        live = { pos = GarageConfig.garages[veh.garageId or ""] }
    end
    if type(live.pos) ~= "table" then
        return false, "vehicle is not in the world"
    end
    local px, py, pz = GetPlayerCoords(pid)
    if not (isFiniteNumber(px) and isFiniteNumber(py) and isFiniteNumber(pz)) then
        return false, "player coordinates unavailable"
    end
    local dx, dy, dz = px - (live.pos.x or 0), py - (live.pos.y or 0), pz - (live.pos.z or 0)
    if dx * dx + dy * dy + dz * dz > LOCK_REACH * LOCK_REACH then
        return false, "you are too far from the vehicle"
    end
    local prevLocked = veh.locked
    veh.locked = not prevLocked
    if not persistVehicleState(veh) then
        veh.locked = prevLocked
        return false, "garage database write failed"
    end
    if netId ~= nil then
        SetStateBag("entity:" .. tostring(netId), "vehicle:locked", veh.locked, true)
        -- The server enforces locks from the authoritative "veh:locked" bag (seat and ownership claims).
        SetStateBag("entity:" .. tostring(netId), "veh:locked", veh.locked, true)
    end
    syncGarageSummary(pid, ctaId)
    TriggerClientEvent("cta:garage:lockChanged", pid, { plate = plate, locked = veh.locked, net_id = netId })
    return true, veh.locked
end

-- /garage [list|buy <model>|spawn <plate>|store <plate>]
RegisterCommand("garage", function(src, args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    if not lib.throttle("garage:write", pid, 4, 1) then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Garage", "[DENIED] Slow down.")
        return
    end
    local sub = string.lower(tostring((args and args[1]) or "list"))
    if sub == "list" then
        local _, ctaId = resolvePlayerIdentity(pid)
        if ctaId == nil then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Garage", "[DENIED] Player identity unavailable.")
            return
        end
        local garage, garageErr = ensureGarage(ctaId)
        if garage == nil then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Garage", "[DENIED] " .. tostring(garageErr))
            return
        end
        local entries = {}
        for plate, veh in pairs(garage) do
            entries[#entries + 1] = string.format(
                "%s (%s, %s, %s)",
                plate,
                veh.model,
                veh.stored and "stored" or "out",
                veh.locked and "locked" or "unlocked"
            )
        end
        table.sort(entries)
        local msg = (#entries > 0) and table.concat(entries, " | ") or "No owned vehicles registered."
        TriggerClientEvent("cta:ui:chatMessage", pid, "Garage", msg)
    elseif sub == "buy" then
        local ok, res = buyVehicle(pid, args and args[2], args and args[3])
        TriggerClientEvent(
            "cta:ui:chatMessage",
            pid,
            "Garage",
            ok and string.format("Bought %s for $%d, plate [%s], stored in %s. /garage spawn %s takes it out.", res.model, res.price, res.plate, res.garageId, res.plate)
                or ("[DENIED] " .. tostring(res))
        )
    elseif sub == "spawn" then
        local ok, res = spawnVehicle(pid, args and args[2], args and args[3])
        TriggerClientEvent(
            "cta:ui:chatMessage",
            pid,
            "Garage",
            ok and ("Spawned " .. res.model .. " [" .. res.plate .. "].") or ("[DENIED] " .. tostring(res))
        )
    elseif sub == "store" then
        local ok, res = storeVehicle(pid, args and args[2], args and args[3])
        TriggerClientEvent(
            "cta:ui:chatMessage",
            pid,
            "Garage",
            ok and ("Stored [" .. res.plate .. "] in " .. res.garageId .. ".") or ("[DENIED] " .. tostring(res))
        )
    else
        TriggerClientEvent("cta:ui:chatMessage", pid, "Garage", "Usage: /garage [list|buy <model>|spawn <plate>|store <plate>]")
    end
end, false)

-- /lock <plate> : strictly owner-only vehicle lock/unlock.
RegisterCommand("lock", function(src, args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    local plate = args and args[1]
    if plate == nil then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Garage", "Usage: /lock <plate>")
        return
    end
    if not lib.throttle("garage:write", pid, 4, 1) then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Garage", "[DENIED] Slow down.")
        return
    end
    local ok, res = toggleLock(pid, plate)
    TriggerClientEvent(
        "cta:ui:chatMessage",
        pid,
        "Garage",
        ok and ("Vehicle [" .. tostring(SanitizePlate(plate)) .. "] is now " .. (res and "LOCKED" or "UNLOCKED") .. ".")
            or ("[DENIED] " .. tostring(res))
    )
end, false)

RegisterNetEvent("cta:garage:spawn", function(plate, garageId)
    local pid = parsePlayerId(source)
    if pid ~= nil and lib.throttle("garage:write", pid, 4, 1) then
        local ok, res = spawnVehicle(pid, plate, garageId)
        if not ok then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Garage", "[DENIED] " .. tostring(res))
        end
    end
end)

RegisterNetEvent("cta:garage:store", function(plate, garageId)
    local pid = parsePlayerId(source)
    if pid ~= nil and lib.throttle("garage:write", pid, 4, 1) then
        local ok, res = storeVehicle(pid, plate, garageId)
        if not ok then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Garage", "[DENIED] " .. tostring(res))
        end
    end
end)

RegisterNetEvent("cta:garage:toggleLock", function(plate)
    local pid = parsePlayerId(source)
    if pid ~= nil and lib.throttle("garage:write", pid, 4, 1) then
        local ok, res = toggleLock(pid, plate)
        if not ok then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Garage", "[DENIED] " .. tostring(res))
        end
    end
end)

AddEventHandler("playerDropped", function(playerId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid ~= nil then
        local ctaId = activeCtaByPid[pid]
        if ctaId == nil and type(GetPlayerIdentifier) == "function" then
            ctaId = GetPlayerIdentifier(pid)
        end
        if storage == "sqlite" and type(ctaId) == "string" and ctaId ~= "" and playerGarages[ctaId] ~= nil then
            -- Evict memory cache only when SQLite persistence is active; persisted rows keyed by owner_cta_id survive reconnects.
            for plate in pairs(playerGarages[ctaId]) do
                if plateOwners[plate] == ctaId then
                    plateOwners[plate] = nil
                end
            end
            playerGarages[ctaId] = nil
        end
        activeCtaByPid[pid] = nil
    end
end)

AddEventHandler("onResourceStop", function(resName)
    if resName == "americasm-garage" then
        if type(DeleteServerVehicle) == "function" then
            for plate, netId in pairs(spawnedNetIds) do
                if type(netId) == "number" and netId > 0 then
                    pcall(DeleteServerVehicle, netId)
                end
                spawnedNetIds[plate] = nil
            end
        else
            spawnedNetIds = {}
        end
        playerGarages = {}
        plateOwners = {}
        activeCtaByPid = {}
    end
end)

exports("RegisterVehicle", function(src, model, plate, garageId)
    local ok, res = registerVehicle(src, model, plate, garageId)
    return { ok = ok, vehicle = ok and res or nil, error = (not ok) and res or nil }
end)

exports("StoreVehicle", function(src, plate, garageId)
    local ok, res = storeVehicle(src, plate, garageId)
    return { ok = ok, vehicle = ok and res or nil, error = (not ok) and res or nil }
end)

exports("SpawnVehicle", function(src, plate, garageId)
    local ok, res = spawnVehicle(src, plate, garageId)
    return { ok = ok, vehicle = ok and res or nil, error = (not ok) and res or nil }
end)

exports("ToggleLock", function(src, plate)
    local ok, res = toggleLock(src, plate)
    return { ok = ok, locked = ok and res or nil, error = (not ok) and res or nil }
end)

exports("IsOwner", function(src, plate)
    local _, ctaId = resolvePlayerIdentity(src)
    local clean = SanitizePlate(plate)
    if ctaId == nil or clean == nil then
        return false
    end
    local owner, err = lookupPlateOwner(clean)
    return err == nil and owner == ctaId
end)

exports("GetOwnedVehicles", function(src)
    local _, ctaId = resolvePlayerIdentity(src)
    if ctaId == nil then
        return {}
    end
    local garage = ensureGarage(ctaId)
    return garage or {}
end)

exports("ReconcilePendingRefunds", function(src)
    local pid, ctaId = resolvePlayerIdentity(src)
    if pid == nil or ctaId == nil then
        return { ok = false, status = "player identity unavailable" }
    end
    local ok, status = reconcilePendingTx(pid, ctaId)
    return { ok = ok, status = status }
end)

exports("GetPendingCompensations", function(src)
    local _, ctaId = resolvePlayerIdentity(src)
    if ctaId == nil then
        return nil
    end
    return loadPendingTx(ctaId)
end)

exports("IsVehicleSpawned", function(plate)
    local clean = SanitizePlate(plate)
    return clean ~= nil and spawnedNetIds[clean] ~= nil
end)

AddEventHandler("playerJoining", function(playerId)
    local pid, ctaId = resolvePlayerIdentity(playerId or source)
    if pid ~= nil and ctaId ~= nil then
        reconcilePendingTx(pid, ctaId)
        syncGarageSummary(pid, ctaId)
    end
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-garage" then
        local persisted = initGarageDb()
        GlobalState.garage_addon_enabled = GarageConfig.enabled
        if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
            lib.callback.register("americasm:garage:list", function(src)
                if not lib.throttle("garage:list", src, 5, 1) then
                    return {}
                end
                local _, ctaId = resolvePlayerIdentity(src)
                if ctaId == nil then
                    return {}
                end
                local garage = ensureGarage(ctaId)
                if garage == nil then
                    return {}
                end
                local out = {}
                for plate, veh in pairs(garage) do
                    out[#out + 1] = {
                        plate = plate,
                        model = veh.model,
                        garageId = veh.garageId,
                        stored = veh.stored,
                        locked = veh.locked,
                    }
                end
                table.sort(out, function(a, b)
                    return a.plate < b.plate
                end)
                return out
            end)
        end
        print("americasm-garage v2 ready (sqlite=" .. tostring(persisted) .. ", /garage, owner-only /lock, SpawnServerVehicle)")
    end
end)
