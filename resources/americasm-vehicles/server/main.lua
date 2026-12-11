-- Server-authoritative vehicle spawning, lock/unlock, seat management & despawn cleanup (/dv).

local nextNetId = 1000
local vehiclesById = {}      -- [netId] = { id, owner, model, label, maxSeats, locked, seats = { [seatIdx] = playerId }, pos = {x,y,z} }
local playerOwnedVehicle = {} -- [playerId] = netId
local playerCurrentSeat = {}  -- [playerId] = { netId, seat }
local VEHICLE_SEAT_RADIUS = 15.0

local function isFiniteInRange(n, lo, hi)
    return type(n) == "number" and n == n and n >= lo and n <= hi
end

local function parseFiniteInt(raw, lo, hi)
    local n = tonumber(raw)
    if not isFiniteInRange(n, lo, hi) or math.floor(n) ~= n then
        return nil
    end
    return math.floor(n)
end

local function parsePlayerId(raw)
    return parseFiniteInt(raw, 1, 65535)
end

local function isNearVehicle(pid, veh)
    if veh == nil or veh.pos == nil or type(GetPlayerCoords) ~= "function" then
        return false
    end
    local px, py, pz = GetPlayerCoords(pid)
    if not isFiniteInRange(px, -1e6, 1e6) or not isFiniteInRange(py, -1e6, 1e6) or not isFiniteInRange(pz, -1e6, 1e6) then
        return false
    end
    local dx = px - veh.pos.x
    local dy = py - veh.pos.y
    local dz = pz - veh.pos.z
    local dist = math.sqrt(dx * dx + dy * dy + dz * dz)
    return isFiniteInRange(dist, 0.0, VEHICLE_SEAT_RADIUS)
end

local function countActiveVehicles()
    local n = 0
    for _ in pairs(vehiclesById) do
        n = n + 1
    end
    return n
end

local function clearPlayerSeat(playerId)
    local cur = playerCurrentSeat[playerId]
    if cur then
        local veh = vehiclesById[cur.netId]
        if veh and veh.seats[cur.seat] == playerId then
            veh.seats[cur.seat] = nil
        end
        playerCurrentSeat[playerId] = nil
        SetStateBag("player:" .. tostring(playerId), "vehicle:seat", -1, true)
    end
end

local function despawnVehicle(netId, reason)
    local veh = vehiclesById[netId]
    if not veh then
        return false
    end

    for seatIdx, occupantId in pairs(veh.seats) do
        playerCurrentSeat[occupantId] = nil
        SetStateBag("player:" .. tostring(occupantId), "vehicle:seat", -1, true)
        TriggerClientEvent("cta:vehicles:ejected", occupantId, netId, seatIdx, tostring(reason or "despawn"))
    end

    if playerOwnedVehicle[veh.owner] == netId then
        playerOwnedVehicle[veh.owner] = nil
        SetStateBag("player:" .. tostring(veh.owner), "vehicle:active_id", 0, true)
    end

    local entityBag = "entity:" .. tostring(netId)
    SetStateBag(entityBag, "vehicle:owner", nil, true)
    SetStateBag(entityBag, "vehicle:locked", nil, true)
    SetStateBag(entityBag, "vehicle:model", nil, true)

    if veh.serverEntityNetId and veh.serverEntityNetId > 0 and type(DeleteServerVehicle) == "function" then
        pcall(DeleteServerVehicle, veh.serverEntityNetId)
    end

    vehiclesById[netId] = nil
    GlobalState.active_vehicles = countActiveVehicles()
    TriggerClientEvent("cta:vehicles:despawned", -1, netId, tostring(reason or "despawn"))
    return true
end

local function spawnVehicleForPlayer(playerId, modelName)
    local pid = math.floor(tonumber(playerId) or 0)
    if pid <= 0 then
        return nil, "invalid player"
    end
    local spec = LookupVehicleModel(modelName)
    if not spec then
        return nil, "unknown vehicle model (try: cheetah, sultan, buffalo, granger, comet, sanchez)"
    end

    -- Enforce single personal vehicle limit by cleaning up previous vehicle first.
    local prevId = playerOwnedVehicle[pid]
    if prevId then
        despawnVehicle(prevId, "replaced")
    end
    clearPlayerSeat(pid)

    local x, y, z = GetPlayerCoords(pid)
    if x == nil then
        x, y, z = -5354.0, 3489.0, 66.8
    end
    local hdg = (type(GetPlayerHeading) == "function" and GetPlayerHeading(pid)) or 0.0
    -- Spawn 4.8m ahead of the player and offset laterally if another vehicle occupies the bay.
    local spawnX = x - math.sin(hdg) * 4.8
    local spawnY = y + math.cos(hdg) * 4.8
    local spawnZ = z + 0.35
    local rightX = math.cos(hdg)
    local rightY = math.sin(hdg)
    for attempt = 0, 5 do
        local cx = spawnX + rightX * (attempt * 6.5)
        local cy = spawnY + rightY * (attempt * 6.5)
        local occupied = false
        for _, existing in pairs(vehiclesById) do
            if existing.pos then
                local dx = existing.pos.x - cx
                local dy = existing.pos.y - cy
                if (dx * dx + dy * dy) < (6.0 * 6.0) then
                    occupied = true
                    break
                end
            end
        end
        if not occupied then
            spawnX = cx
            spawnY = cy
            break
        end
    end
    local vehHeading = hdg + 1.5707963

    local netId = nextNetId
    nextNetId = nextNetId + 1

    local serverEntityNetId = nil
    if type(SpawnServerVehicle) == "function" then
        local spawnModel = spec.hash or spec.model
        local okSpawn, srvNet = pcall(SpawnServerVehicle, spawnModel, spawnX, spawnY, spawnZ, vehHeading, {
            plate = "AM" .. tostring(netId % 100000),
            locked = false,
            persist = false,
        })
        if okSpawn and type(srvNet) == "number" and srvNet > 0 then
            serverEntityNetId = srvNet
        end
    end

    local veh = {
        id = netId,
        serverEntityNetId = serverEntityNetId,
        owner = pid,
        model = spec.model,
        label = spec.label,
        maxSeats = spec.seats,
        locked = false,
        headlights = false,
        engine = true,
        seats = { [0] = pid },
        pos = { x = spawnX, y = spawnY, z = spawnZ },
    }
    vehiclesById[netId] = veh
    playerOwnedVehicle[pid] = netId
    playerCurrentSeat[pid] = { netId = netId, seat = 0 }

    local entityBag = "entity:" .. tostring(netId)
    SetStateBag(entityBag, "vehicle:owner", pid, true)
    SetStateBag(entityBag, "vehicle:locked", false, true)
    SetStateBag(entityBag, "vehicle:model", spec.model, true)

    local playerBag = "player:" .. tostring(pid)
    SetStateBag(playerBag, "vehicle:active_id", netId, true)
    SetStateBag(playerBag, "vehicle:seat", 0, true)

    GlobalState.active_vehicles = countActiveVehicles()

    TriggerClientEvent("cta:vehicles:spawned", -1, {
        net_id = netId,
        owner = pid,
        model = spec.model,
        label = spec.label,
        seats = spec.seats,
        locked = false,
        x = spawnX,
        y = spawnY,
        z = spawnZ,
    })
    return veh, nil
end

local function toggleVehicleLock(playerId)
    local pid = math.floor(tonumber(playerId) or 0)
    local netId = playerOwnedVehicle[pid]
    if not netId or not vehiclesById[netId] then
        return nil, "you do not own an active vehicle"
    end
    local veh = vehiclesById[netId]
    veh.locked = not veh.locked
    SetStateBag("entity:" .. tostring(netId), "vehicle:locked", veh.locked, true)
    -- The server enforces locks from the authoritative "veh:locked" bag (seat and ownership claims).
    -- That bag lives on the real server entity id, not this script's local registry id.
    SetStateBag("entity:" .. tostring(veh.serverEntityNetId or netId), "veh:locked", veh.locked, true)
    TriggerClientEvent("cta:vehicles:lockChanged", -1, netId, veh.locked)
    return veh.locked, nil
end

local function assignSeat(playerId, netId, seatIndex)
    local pid = parsePlayerId(playerId)
    local vid = parseFiniteInt(netId, 1, 2147483647)
    local seat = parseFiniteInt(seatIndex, 0, 15)
    if pid == nil or vid == nil or seat == nil then
        return false, "invalid player, vehicle id, or seat index"
    end
    local veh = vehiclesById[vid]
    if not veh then
        return false, "vehicle not found"
    end
    if veh.locked and veh.owner ~= pid then
        return false, "vehicle is locked"
    end
    if not isNearVehicle(pid, veh) then
        return false, "too far from vehicle (must be within 15m)"
    end
    if seat < 0 or seat >= veh.maxSeats then
        return false, "invalid seat index (0.." .. tostring(veh.maxSeats - 1) .. ")"
    end
    if veh.seats[seat] ~= nil and veh.seats[seat] ~= pid then
        return false, "seat is already occupied"
    end
    clearPlayerSeat(pid)
    veh.seats[seat] = pid
    playerCurrentSeat[pid] = { netId = vid, seat = seat }
    SetStateBag("player:" .. tostring(pid), "vehicle:seat", seat, true)
    TriggerClientEvent("cta:vehicles:seatChanged", -1, vid, pid, seat)
    return true, "moved to seat " .. tostring(seat)
end

-- /veh <model>
RegisterCommand("veh", function(src, args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    if not lib.throttle("vehicles:spawn", pid, 3, 0.2) then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "[DENIED] Slow down.")
        return
    end
    local model = args and args[1] or "sultan"
    local veh, err = spawnVehicleForPlayer(pid, model)
    if veh then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "Spawned " .. veh.label .. " (net #" .. tostring(veh.id) .. ").")
    else
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "[ERROR] " .. tostring(err))
    end
end, false)

-- /dv — despawn owned vehicle (or explicit netId if owned by caller)
RegisterCommand("dv", function(src, args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    local vid
    if args and args[1] ~= nil then
        vid = parseFiniteInt(args[1], 1, 2147483647)
        if vid == nil then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "Invalid vehicle id.")
            return
        end
    else
        vid = playerOwnedVehicle[pid]
    end
    if not vid then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "No active vehicle to despawn.")
        return
    end
    local veh = vehiclesById[vid]
    if not veh or veh.owner ~= pid then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "You can only despawn your own vehicle.")
        return
    end
    despawnVehicle(vid, "player_dv")
    TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "Despawned vehicle #" .. tostring(vid) .. ".")
end, false)

-- /vlock — toggle owner vehicle lock
RegisterCommand("vlock", function(src, _args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    if not lib.throttle("vehicles:lock", pid, 4, 1) then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "[DENIED] Slow down.")
        return
    end
    local locked, err = toggleVehicleLock(pid)
    if err then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "[ERROR] " .. tostring(err))
    else
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "Vehicle " .. (locked and "LOCKED" or "UNLOCKED") .. ".")
    end
end, false)

-- /seat <index> [net_id]
RegisterCommand("seat", function(src, args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    local seatIdx = parseFiniteInt(args and args[1], 0, 15)
    if seatIdx == nil then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "Usage: /seat <0-3> [vehicle_id]")
        return
    end
    local cur = playerCurrentSeat[pid]
    local vid
    if args and args[2] ~= nil then
        vid = parseFiniteInt(args[2], 1, 2147483647)
    else
        vid = (cur and cur.netId) or playerOwnedVehicle[pid]
    end
    if not vid then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "No target vehicle.")
        return
    end
    if not lib.throttle("vehicles:seat", pid, 4, 2) then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "[DENIED] Slow down.")
        return
    end
    local ok, msg = assignSeat(pid, vid, seatIdx)
    TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", (ok and "[OK] " or "[DENIED] ") .. tostring(msg))
end, false)

RegisterNetEvent("cta:vehicles:toggleLock", function()
    local src = source
    if src and src > 0 and lib.throttle("vehicles:lock", src, 4, 1) then
        toggleVehicleLock(src)
    end
end)

RegisterNetEvent("cta:vehicles:enterSeat", function(netId, seatIdx)
    local src = source
    if src and src > 0 and lib.throttle("vehicles:seat", src, 4, 2) then
        assignSeat(src, netId, seatIdx)
    end
end)

AddEventHandler("playerDropped", function(playerId)
    local pid = math.floor(tonumber(playerId) or tonumber(source) or 0)
    if pid <= 0 then
        return
    end
    clearPlayerSeat(pid)
    local owned = playerOwnedVehicle[pid]
    if owned then
        despawnVehicle(owned, "owner_disconnected")
    end
end)

AddEventHandler("onResourceStop", function(resName)
    if resName == "americasm-vehicles" then
        local ids = {}
        for id in pairs(vehiclesById) do
            ids[#ids + 1] = id
        end
        for i = 1, #ids do
            despawnVehicle(ids[i], "resource_stop")
        end
    end
end)

exports("getPlayerVehicle", function(playerId)
    local netId = playerOwnedVehicle[math.floor(tonumber(playerId) or 0)]
    if not netId then
        return nil
    end
    return vehiclesById[netId]
end)

exports("isVehicleLocked", function(netId)
    local veh = vehiclesById[math.floor(tonumber(netId) or 0)]
    return veh ~= nil and veh.locked == true
end)

exports("getActiveVehicleCount", function()
    return countActiveVehicles()
end)

exports("enterSeat", function(playerId, netId, seatIdx)
    local ok, msg = assignSeat(playerId, netId, seatIdx)
    return { ok = ok, message = msg }
end)

-- /vlights — toggle headlights on owned vehicle
RegisterCommand("vlights", function(src, _args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    local netId = playerOwnedVehicle[pid]
    local veh = netId and vehiclesById[netId]
    if not veh then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "[ERROR] You do not own an active vehicle.")
        return
    end
    veh.headlights = not veh.headlights
    SetStateBag("entity:" .. tostring(netId), "vehicle:headlights", veh.headlights, true)
    TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "Headlights " .. (veh.headlights and "ON" or "OFF") .. ".")
end, false)

-- /vengine — toggle engine on owned vehicle
RegisterCommand("vengine", function(src, _args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    local netId = playerOwnedVehicle[pid]
    local veh = netId and vehiclesById[netId]
    if not veh then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "[ERROR] You do not own an active vehicle.")
        return
    end
    veh.engine = not veh.engine
    SetStateBag("entity:" .. tostring(netId), "vehicle:engine", veh.engine, true)
    TriggerClientEvent("cta:ui:chatMessage", pid, "Vehicles", "Engine " .. (veh.engine and "STARTED" or "STOPPED") .. ".")
end, false)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-vehicles" then
        GlobalState.active_vehicles = 0
        if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
            lib.callback.register("americasm:vehicles:mine", function(src)
                local netId = playerOwnedVehicle[parsePlayerId(src) or 0]
                return netId and vehiclesById[netId] or nil
            end)
        end
        print("americasm-vehicles v2 ready (/veh, /dv, /vlock, /vlights, /vengine, /seat with SpawnServerVehicle)")
    end
end)
