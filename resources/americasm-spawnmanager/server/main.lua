-- Authoritative server-side spawn & ServerRespawn manager for Harbor / Westside.

local nextSpawnIndex = 1
local playerSpawnHistory = {}
local lastClientRespawnAt = {} -- [playerId] = unixTimestamp
local CLIENT_RESPAWN_COOLDOWN_SECS = 60

local function isFiniteNumber(n)
    return type(n) == "number" and n == n and n ~= math.huge and n ~= -math.huge
end

local function parsePlayerId(raw)
    local n = tonumber(raw)
    if not isFiniteNumber(n) or math.floor(n) ~= n then
        return nil
    end
    local pid = math.floor(n)
    if pid < 1 or pid > 65535 then
        return nil
    end
    return pid
end

local function isDownedByDeathResource(pid)
    if exports["americasm-death-respawn"] == nil then
        return false
    end
    local ok, downed = pcall(function()
        return exports["americasm-death-respawn"]:IsDowned(pid)
    end)
    return ok and downed == true
end

local function pickSpawnPoint(requestedId)
    local byId = FindSpawnById(requestedId)
    if byId ~= nil then
        return byId
    end
    local idx = ((nextSpawnIndex - 1) % #SpawnConfig.locations) + 1
    nextSpawnIndex = nextSpawnIndex + 1
    return SpawnConfig.locations[idx]
end

local function issueRespawn(playerId, requestedSpawnId, reason)
    local pid = tonumber(playerId)
    if not pid or pid <= 0 then
        return nil
    end
    local sp = pickSpawnPoint(requestedSpawnId)
    playerSpawnHistory[pid] = {
        spawnId = sp.id,
        label = sp.label,
        ts = os.time(),
    }

    local bag = "player:" .. tostring(math.floor(pid))
    SetStateBag(bag, "spawn:location", sp.id, true)
    SetStateBag(bag, "spawn:alive", true, true)
    SetStateBag(bag, "spawn:health", SpawnConfig.defaultHealth, true)

    -- Emit structured ServerRespawn directive matching americasm-server's ServerRespawn contract.
    TriggerClientEvent("cta:spawn:ServerRespawn", math.floor(pid), {
        spawn_id = sp.id,
        label = sp.label,
        region = sp.region,
        x = sp.x,
        y = sp.y,
        z = sp.z,
        heading = sp.heading,
        health = SpawnConfig.defaultHealth,
        reason = tostring(reason or "respawn"),
    })
    return sp
end

RegisterNetEvent("cta:spawn:requestRespawn", function(requestedSpawnId)
    local pid = parsePlayerId(source)
    if pid == nil then
        return
    end
    -- Refuse client-triggered respawns while managed by americasm-death-respawn death timer.
    if isDownedByDeathResource(pid) then
        TriggerClientEvent("cta:ui:chatMessage", pid, "SpawnManager", "[DENIED] Wait for the death timer or EMS revive.")
        return
    end
    -- Refuse respawn requests from living players (prevents combat-logging / free heal teleport).
    local bag = "player:" .. tostring(pid)
    if GetStateBag(bag, "spawn:alive") ~= false then
        TriggerClientEvent("cta:ui:chatMessage", pid, "SpawnManager", "[DENIED] You cannot request respawn while alive.")
        return
    end
    -- Enforce per-player cooldown between client respawn requests.
    local now = os.time()
    local prevTs = lastClientRespawnAt[pid] or 0
    if now - prevTs < CLIENT_RESPAWN_COOLDOWN_SECS then
        TriggerClientEvent("cta:ui:chatMessage", pid, "SpawnManager", "[DENIED] Respawn cooldown active.")
        return
    end
    lastClientRespawnAt[pid] = now
    local sp = issueRespawn(pid, requestedSpawnId, "player_request")
    if sp then
        print("ServerRespawn player #" .. tostring(pid) .. " -> " .. sp.id)
    end
end)

AddEventHandler("playerDied", function(playerId, _killerId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid == nil then
        return
    end
    local bag = "player:" .. tostring(pid)
    -- Mark player dead; americasm-death-respawn owns the death countdown timer and hospital respawn.
    SetStateBag(bag, "spawn:alive", false, true)
end)

AddEventHandler("ServerRespawn", function(playerId, requestedSpawnId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid ~= nil then
        issueRespawn(pid, requestedSpawnId, "server_respawn")
    end
end)

AddEventHandler("playerDropped", function(playerId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid ~= nil then
        playerSpawnHistory[pid] = nil
        lastClientRespawnAt[pid] = nil
    end
end)

exports("getSpawnPoints", function()
    return SpawnConfig.locations
end)

exports("pickSpawnPoint", function(requestedId)
    return pickSpawnPoint(requestedId)
end)

exports("requestRespawn", function(playerId, requestedSpawnId)
    return issueRespawn(playerId, requestedSpawnId, "export")
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-spawnmanager" then
        GlobalState.spawn_point_count = #SpawnConfig.locations
        GlobalState.default_spawn_id = SpawnConfig.locations[1].id
        if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
            lib.callback.register("americasm:spawn:list", function(_src)
                return SpawnConfig.locations
            end)
        end
        print("americasm-spawnmanager v2 ready (" .. tostring(#SpawnConfig.locations) .. " Harbor/Westside spawns)")
    end
end)
