-- Authoritative server-side spawn & ServerRespawn manager: join spawn, respawn points,
-- and /setdefaultspawn.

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

-- Join spawn ---------------------------------------------------------------------------

local KVP_DEFAULT_SPAWN = "default_spawn"
local KVP_LAST_POS_PREFIX = "last_pos:"
local MAX_SPAWN_XY = 16000.0
local MIN_SPAWN_Z = -500.0
local MAX_SPAWN_Z = 5000.0
-- Matches americasm_proto::CREATOR_STAGE (rooftop stage) so leaving during Character Creator
-- never persists the stage coordinates as a player's rejoin position.
local CREATOR_STAGE_X = -822.0
local CREATOR_STAGE_Y = -676.0
local CREATOR_STAGE_Z = 82.26
local CREATOR_STAGE_RADIUS_SQ = 6.0 * 6.0
local CREATOR_STAGE_HEIGHT = 30.0

-- Parses "x, y, z[, headingDegrees]" into a spawn point (heading converted to radians).
local function parseSpawnSpec(raw)
    if type(raw) ~= "string" or raw == "" or #raw > 128 then
        return nil
    end
    local nums = {}
    for part in string.gmatch(raw, "[^,%s]+") do
        nums[#nums + 1] = tonumber(part)
    end
    local x, y, z, hdg = nums[1], nums[2], nums[3], nums[4] or 0.0
    if not (isFiniteNumber(x) and isFiniteNumber(y) and isFiniteNumber(z) and isFiniteNumber(hdg)) then
        return nil
    end
    if math.abs(x) > MAX_SPAWN_XY or math.abs(y) > MAX_SPAWN_XY or z < MIN_SPAWN_Z or z > MAX_SPAWN_Z then
        return nil
    end
    return {
        id = "default",
        label = "Default spawn",
        region = "default",
        x = x,
        y = y,
        z = z,
        heading = math.rad(hdg % 360.0),
    }
end

local function formatSpawnSpec(x, y, z, headingDeg)
    return string.format("%.2f, %.2f, %.2f, %.1f", x, y, z, headingDeg)
end

local function getJoinSpawn()
    local saved = nil
    if type(GetResourceKvpString) == "function" then
        saved = GetResourceKvpString(KVP_DEFAULT_SPAWN)
    end
    return parseSpawnSpec(saved) or parseSpawnSpec(GetConvar("amspawn_default", "")) or SpawnConfig.joinSpawn
end

local function isAsxManagingSpawns()
    if type(GetResourceState) == "function" and GetResourceState("asx-core") == "started" then
        return true
    end
    if type(GlobalState) == "table" and GlobalState.asx_ready == true then
        return true
    end
    return false
end

local function shouldPersistLastPos()
    if isAsxManagingSpawns() then
        return false
    end
    if type(GetConvar) == "function" then
        local setting = tostring(GetConvar("amspawn_save_last_pos", "on")):lower()
        if setting == "off" or setting == "false" or setting == "0" then
            return false
        end
    end
    return true
end

local function isCreatorStagePos(x, y, z)
    local dx = x - CREATOR_STAGE_X
    local dy = y - CREATOR_STAGE_Y
    return (dx * dx + dy * dy) <= CREATOR_STAGE_RADIUS_SQ and math.abs(z - CREATOR_STAGE_Z) <= CREATOR_STAGE_HEIGHT
end

local function playerIdentityOf(pid)
    if type(GetPlayerIdentifier) ~= "function" then
        return nil
    end
    local ok, id = pcall(GetPlayerIdentifier, pid)
    if ok and type(id) == "string" and id ~= "" and #id <= 80 then
        return id
    end
    return nil
end

local function loadPlayerLastPos(pid)
    if not shouldPersistLastPos() or type(GetResourceKvpString) ~= "function" then
        return nil
    end
    local id = playerIdentityOf(pid)
    if id == nil then
        return nil
    end
    local saved = GetResourceKvpString(KVP_LAST_POS_PREFIX .. id)
    local sp = parseSpawnSpec(saved)
    if sp == nil then
        return nil
    end
    sp.id = "last_pos"
    sp.label = "Last Location"
    sp.region = "saved"
    return sp
end

local function savePlayerLastPos(pid)
    if not shouldPersistLastPos() or type(SetResourceKvp) ~= "function" or type(GetPlayerCoords) ~= "function" then
        return
    end
    if type(GetPlayerRoutingBucket) == "function" and GetPlayerRoutingBucket(pid) ~= 0 then
        return
    end
    local bag = "player:" .. tostring(pid)
    if GetStateBag(bag, "spawn:alive") == false or isDownedByDeathResource(pid) then
        return
    end
    local id = playerIdentityOf(pid)
    if id == nil then
        return
    end
    local x, y, z = GetPlayerCoords(pid)
    if not (isFiniteNumber(x) and isFiniteNumber(y) and isFiniteNumber(z)) then
        return
    end
    if x == 0.0 and y == 0.0 and z == 0.0 then
        return
    end
    if math.abs(x) > MAX_SPAWN_XY or math.abs(y) > MAX_SPAWN_XY or z < MIN_SPAWN_Z or z > MAX_SPAWN_Z then
        return
    end
    if isCreatorStagePos(x, y, z) then
        return
    end
    local hdg = type(GetPlayerHeading) == "function" and tonumber(GetPlayerHeading(pid)) or 0.0
    if not isFiniteNumber(hdg) then
        hdg = 0.0
    end
    SetResourceKvp(KVP_LAST_POS_PREFIX .. id, formatSpawnSpec(x, y, z, math.deg(hdg) % 360.0))
end

local function sendSpawnDirective(pid, sp, reason)
    playerSpawnHistory[pid] = {
        spawnId = sp.id,
        label = sp.label,
        ts = os.time(),
    }
    local bag = "player:" .. tostring(pid)
    SetStateBag(bag, "spawn:location", sp.id, true)
    SetStateBag(bag, "spawn:alive", true, true)
    SetStateBag(bag, "spawn:health", SpawnConfig.defaultHealth, true)
    -- Structured ServerRespawn directive matching americasm-server's ServerRespawn contract.
    TriggerClientEvent("cta:spawn:ServerRespawn", pid, {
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
end

local function issueRespawn(playerId, requestedSpawnId, reason)
    local pid = tonumber(playerId)
    if not pid or pid <= 0 then
        return nil
    end
    local sp = pickSpawnPoint(requestedSpawnId)
    sendSpawnDirective(math.floor(pid), sp, reason)
    return sp
end

RegisterNetEvent("cta:spawn:requestRespawn", function(requestedSpawnId)
    local pid = parsePlayerId(source)
    if pid == nil then
        return
    end
    if type(lib) == "table" and type(lib.throttle) == "function" and not lib.throttle("spawn:respawn", pid, 3, 0.5) then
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

-- `true` when americasm-death-respawn runs with its downed state off: it respawns the player at
-- once inside its own playerDied handler, so marking the player dead here (handlers run in
-- resource order) would leave a respawned player flagged dead.
local function deathResourceRespawnsInstantly()
    if exports["americasm-death-respawn"] == nil then
        return false
    end
    local ok, downedOn = pcall(function()
        return exports["americasm-death-respawn"]:IsDownedStateEnabled()
    end)
    return ok and downedOn == false
end

AddEventHandler("playerDied", function(playerId, _killerId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid == nil then
        return
    end
    if deathResourceRespawnsInstantly() then
        return
    end
    local bag = "player:" .. tostring(pid)
    -- Mark player dead; americasm-death-respawn owns the death countdown timer and hospital respawn.
    SetStateBag(bag, "spawn:alive", false, true)
end)

AddEventHandler("playerJoining", function(playerId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid == nil then
        return
    end
    local sp = loadPlayerLastPos(pid) or getJoinSpawn()
    if sp ~= nil then
        sendSpawnDirective(pid, sp, "join")
    end
end)

local function replySpawn(src, msg)
    if src == 0 then
        print("[spawnmanager] " .. msg)
    else
        TriggerClientEvent("cta:ui:chatMessage", src, "SpawnManager", msg)
    end
end

-- /setdefaultspawn               saves where you stand (in-game, admins)
-- /setdefaultspawn x y z [deg]   saves explicit coordinates (console or admins)
-- /setdefaultspawn clear         back to the client's boot spawn
RegisterCommand("setdefaultspawn", function(src, args)
    local caller = tonumber(src) or 0
    if caller ~= 0 then
        local pid = parsePlayerId(caller)
        if pid == nil then
            return
        end
        if not (type(lib) == "table" and type(lib.isAllowed) == "function" and lib.isAllowed(pid, "command.setdefaultspawn")) then
            replySpawn(pid, "[DENIED] Missing permission: command.setdefaultspawn")
            return
        end
    end
    args = args or {}
    if args[1] == "clear" then
        if type(DeleteResourceKvp) == "function" then
            DeleteResourceKvp(KVP_DEFAULT_SPAWN)
        end
        replySpawn(caller, "Default spawn cleared; players join at the client boot spawn.")
        return
    end
    local spec
    if args[1] ~= nil then
        spec = table.concat(args, " ", 1, math.min(#args, 4))
    elseif caller ~= 0 then
        local x, y, z = GetPlayerCoords(caller)
        local hdg = tonumber(GetPlayerHeading(caller)) or 0.0
        if not (isFiniteNumber(x) and isFiniteNumber(y) and isFiniteNumber(z)) then
            replySpawn(caller, "Your position is not known yet; try again in a moment.")
            return
        end
        spec = formatSpawnSpec(x, y, z, math.deg(hdg) % 360.0)
    else
        replySpawn(caller, "Usage: setdefaultspawn <x> <y> <z> [headingDegrees] | clear")
        return
    end
    local sp = parseSpawnSpec(spec)
    if sp == nil then
        replySpawn(caller, "Invalid spawn: " .. spec)
        return
    end
    SetResourceKvp(KVP_DEFAULT_SPAWN, formatSpawnSpec(sp.x, sp.y, sp.z, math.deg(sp.heading)))
    GlobalState.default_spawn_id = sp.id
    replySpawn(caller, "Default spawn set to " .. formatSpawnSpec(sp.x, sp.y, sp.z, math.deg(sp.heading)) .. ". New joins spawn here.")
    print("[spawnmanager] default spawn -> " .. formatSpawnSpec(sp.x, sp.y, sp.z, math.deg(sp.heading)))
end, true)

AddEventHandler("ServerRespawn", function(playerId, requestedSpawnId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid ~= nil then
        issueRespawn(pid, requestedSpawnId, "server_respawn")
    end
end)

AddEventHandler("playerDropped", function(playerId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid ~= nil then
        savePlayerLastPos(pid)
        playerSpawnHistory[pid] = nil
        lastClientRespawnAt[pid] = nil
    end
end)

AddEventHandler("onResourceStop", function(resName)
    if resName == "americasm-spawnmanager" and type(GetPlayers) == "function" then
        for _, raw in ipairs(GetPlayers()) do
            local pid = parsePlayerId(raw)
            if pid ~= nil then
                savePlayerLastPos(pid)
            end
        end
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

exports("getDefaultSpawn", function()
    return getJoinSpawn()
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-spawnmanager" then
        GlobalState.spawn_point_count = #SpawnConfig.locations
        local join = getJoinSpawn()
        GlobalState.default_spawn_id = join and join.id or SpawnConfig.locations[1].id
        if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
            lib.callback.register("americasm:spawn:list", function(src)
                if src and src > 0 and type(lib.throttle) == "function" and not lib.throttle("spawn:list", src, 6, 2) then
                    return {}
                end
                return SpawnConfig.locations
            end)
        end
        print("americasm-spawnmanager v2 ready (" .. tostring(#SpawnConfig.locations) .. " respawn points, join spawn " .. (join and formatSpawnSpec(join.x, join.y, join.z, math.deg(join.heading)) or "client default") .. ")")
    end
end)
