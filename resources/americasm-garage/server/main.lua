-- Server-authoritative personal vehicle garage with strict ownership & plate/model sanitization.
-- Automatically persists into isolated SQLite WAL table `res_americasm_garage_vehicles` via
-- parameterized `DbExecute`/`DbQuery` when configured on the server VM, with clean
-- in-memory fallback for standalone tests.

local playerGarages = {} -- [ownerCtaId] = { [plate] = { plate, model, garageId, stored, locked, ownerCtaId } }
local plateOwners = {}   -- [plate] = ownerCtaId
local activeCtaByPid = {} -- [playerId] = ownerCtaId
local dbReady = false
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
    if type(DbExecute) ~= "function" or type(DbQuery) ~= "function" then
        dbReady = false
        return false
    end
    local ok = pcall(
        DbExecute,
        "CREATE TABLE IF NOT EXISTS res_americasm_garage_vehicles (plate TEXT PRIMARY KEY, owner_cta_id TEXT NOT NULL, model TEXT NOT NULL, garage_id TEXT NOT NULL, stored INTEGER NOT NULL, locked INTEGER NOT NULL)",
        {}
    )
    dbReady = ok == true
    return dbReady
end

local function persistNewVehicle(record)
    if not dbReady or type(record.ownerCtaId) ~= "string" or record.ownerCtaId == "" then
        return
    end
    pcall(
        DbExecute,
        "INSERT OR REPLACE INTO res_americasm_garage_vehicles (plate, owner_cta_id, model, garage_id, stored, locked) VALUES (?, ?, ?, ?, ?, ?)",
        {
            record.plate,
            record.ownerCtaId,
            record.model,
            record.garageId,
            record.stored and 1 or 0,
            record.locked and 1 or 0,
        }
    )
end

local function persistVehicleState(record)
    if not dbReady or type(record.ownerCtaId) ~= "string" or record.ownerCtaId == "" then
        return true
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
    return ok == true and res ~= false
end

local function lookupPlateOwner(plate)
    if plateOwners[plate] ~= nil then
        return plateOwners[plate]
    end
    if not dbReady then
        return nil
    end
    local ok, rows = pcall(
        DbQuery,
        "SELECT owner_cta_id FROM res_americasm_garage_vehicles WHERE plate = ?",
        { plate }
    )
    if ok and type(rows) == "table" and type(rows[1]) == "table" then
        local owner = rows[1].owner_cta_id
        if type(owner) == "string" and owner ~= "" then
            plateOwners[plate] = owner
            return owner
        end
    end
    return nil
end

local function loadGarageFromDb(ownerCtaId)
    local garage = {}
    if not dbReady or type(ownerCtaId) ~= "string" or ownerCtaId == "" then
        return garage
    end
    local ok, rows = pcall(
        DbQuery,
        "SELECT plate, owner_cta_id, model, garage_id, stored, locked FROM res_americasm_garage_vehicles WHERE owner_cta_id = ?",
        { ownerCtaId }
    )
    if ok and type(rows) == "table" then
        for _, row in ipairs(rows) do
            if type(row) == "table" then
                local plate = SanitizePlate(row.plate)
                local model = SanitizeGarageVehicleModel(row.model)
                local garageId = NormalizeGarageId(row.garage_id)
                if plate ~= nil and model ~= nil and garageId ~= nil then
                    garage[plate] = {
                        plate = plate,
                        model = model,
                        garageId = garageId,
                        stored = (tonumber(row.stored) or 1) ~= 0,
                        locked = (tonumber(row.locked) or 1) ~= 0,
                        ownerCtaId = ownerCtaId,
                    }
                    plateOwners[plate] = ownerCtaId
                end
            end
        end
    end
    return garage
end

local function ensureGarage(ctaId)
    if type(ctaId) ~= "string" or ctaId == "" then
        return nil
    end
    if playerGarages[ctaId] == nil then
        playerGarages[ctaId] = loadGarageFromDb(ctaId)
    end
    return playerGarages[ctaId]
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
    if lookupPlateOwner(plate) ~= nil then
        return false, "license plate already registered"
    end
    local garage = ensureGarage(ctaId)
    if countOwnedVehicles(garage) >= GarageConfig.maxVehiclesPerPlayer then
        return false, "personal garage capacity reached"
    end
    local record = {
        plate = plate,
        model = model,
        garageId = garageId,
        stored = true,
        locked = true,
        ownerCtaId = ctaId,
    }
    garage[plate] = record
    plateOwners[plate] = ctaId
    persistNewVehicle(record)
    syncGarageSummary(pid, ctaId)
    return true, record
end

local spawnedNetIds = {} -- [plate] = serverNetEntityId

-- Picks a plate nobody owns yet ("AM" + 5 digits).
local function freshPlate()
    for _ = 1, 64 do
        local plate = string.format("AM%05d", math.random(0, 99999))
        if lookupPlateOwner(plate) == nil then
            return plate
        end
    end
    return nil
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
    pcall(function()
        return exports["americasm-economy"]:AddMoney(pid, "bank", price)
    end)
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
    local garage = ensureGarage(ctaId)
    if countOwnedVehicles(garage) >= GarageConfig.maxVehiclesPerPlayer then
        return false, "personal garage capacity reached"
    end
    local plate = freshPlate()
    if plate == nil then
        return false, "no free plate, try again"
    end
    local paid, payErr = chargeBank(pid, price)
    if not paid then
        return false, "payment declined ($" .. tostring(price) .. "): " .. payErr
    end
    local ok, res = registerVehicle(pid, model, plate, garageId)
    if not ok then
        refundBank(pid, price)
        return false, tostring(res) .. "; payment refunded"
    end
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
    local garage = ensureGarage(ctaId)
    if lookupPlateOwner(plate) ~= ctaId then
        return false, "only the vehicle owner can store this vehicle"
    end
    local veh = garage[plate]
    if veh == nil then
        return false, "vehicle not found"
    end
    if veh.stored then
        return false, "vehicle is already stored"
    end
    -- Only mark the car stored once its entity is confirmed gone; a failed removal leaves the
    -- logical state "out" so the player keeps access to the car that still exists.
    local netId = spawnedNetIds[plate]
    if netId ~= nil then
        if type(DeleteServerVehicle) ~= "function" then
            return false, "vehicle removal service unavailable"
        end
        local okDel, deleted = pcall(DeleteServerVehicle, netId)
        if not okDel or deleted ~= true then
            return false, "failed to remove the vehicle from the world"
        end
        spawnedNetIds[plate] = nil
    end
    veh.stored = true
    veh.locked = true
    veh.garageId = garageId
    persistVehicleState(veh)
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
    local garage = ensureGarage(ctaId)
    if lookupPlateOwner(plate) ~= ctaId then
        return false, "only the vehicle owner can spawn this vehicle"
    end
    local veh = garage[plate]
    if veh == nil then
        return false, "vehicle not found"
    end
    if not veh.stored then
        return false, "vehicle is already spawned outside"
    end
    local spot = GarageConfig.garages[garageId]
    local serverNetId = nil
    if type(SpawnServerVehicle) ~= "function" then
        -- Without the spawn binding no entity would exist: never mark the car "outside".
        return false, "vehicle spawn service unavailable"
    end
    do
        -- Not persisted: the garage DB is the source of truth and resets stored = 1 on start, so a
        -- persisted entity would survive a restart next to a fresh spawn (garage-01).
        local okSpawn, netId = pcall(SpawnServerVehicle, veh.model, spot.x, spot.y, spot.z, math.rad(spot.heading or 0.0), {
            plate = veh.plate,
            locked = veh.locked,
            owner_identity = ctaId,
            persist = false,
        })
        if not okSpawn or type(netId) ~= "number" or netId <= 0 then
            return false, "failed to spawn server vehicle"
        end
        serverNetId = netId
        spawnedNetIds[veh.plate] = netId
    end
    local prevGarageId = veh.garageId
    veh.stored = false
    veh.garageId = garageId
    if not persistVehicleState(veh) then
        -- Not confirmed durable: take the entity back out instead of leaving a car the record
        -- still says is stored.
        veh.stored = true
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
        x = spot.x,
        y = spot.y,
        z = spot.z,
        heading = spot.heading,
    })
    return true, veh
end

local function toggleLock(playerId, rawPlate)
    local pid, ctaId = resolvePlayerIdentity(playerId)
    local plate = SanitizePlate(rawPlate)
    if pid == nil or ctaId == nil then
        return false, "player identity unavailable"
    end
    if plate == nil then
        return false, "invalid plate"
    end
    local garage = ensureGarage(ctaId)
    if lookupPlateOwner(plate) ~= ctaId then
        return false, "access denied: you do not own plate " .. plate
    end
    local veh = garage[plate]
    if veh == nil then
        return false, "vehicle not found"
    end
    veh.locked = not veh.locked
    persistVehicleState(veh)
    local netId = spawnedNetIds[plate]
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
        local garage = ensureGarage(ctaId)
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
        spawnVehicle(pid, plate, garageId)
    end
end)

RegisterNetEvent("cta:garage:store", function(plate, garageId)
    local pid = parsePlayerId(source)
    if pid ~= nil and lib.throttle("garage:write", pid, 4, 1) then
        storeVehicle(pid, plate, garageId)
    end
end)

RegisterNetEvent("cta:garage:toggleLock", function(plate)
    local pid = parsePlayerId(source)
    if pid ~= nil and lib.throttle("garage:write", pid, 4, 1) then
        toggleLock(pid, plate)
    end
end)

AddEventHandler("playerDropped", function(playerId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid ~= nil then
        local ctaId = activeCtaByPid[pid]
        if ctaId == nil and type(GetPlayerIdentifier) == "function" then
            ctaId = GetPlayerIdentifier(pid)
        end
        if type(ctaId) == "string" and ctaId ~= "" and playerGarages[ctaId] ~= nil then
            -- Evict memory cache only; persisted SQLite WAL vehicles keyed by owner_cta_id survive reconnects/restarts.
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
    return ctaId ~= nil and clean ~= nil and lookupPlateOwner(clean) == ctaId
end)

exports("GetOwnedVehicles", function(src)
    local _, ctaId = resolvePlayerIdentity(src)
    if ctaId == nil then
        return {}
    end
    return ensureGarage(ctaId)
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-garage" then
        local persisted = initGarageDb()
        if persisted and type(DbExecute) == "function" then
            -- Reset any orphaned stored=false vehicles from a prior server run/restart.
            pcall(DbExecute, "UPDATE res_americasm_garage_vehicles SET stored = 1 WHERE stored = 0", {})
        end
        GlobalState.garage_addon_enabled = GarageConfig.enabled
        if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
            lib.callback.register("americasm:garage:list", function(src)
                local _, ctaId = resolvePlayerIdentity(src)
                if ctaId == nil then
                    return {}
                end
                local garage = ensureGarage(ctaId)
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
