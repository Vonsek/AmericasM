-- AmericasM V3 Opt-In Clean-Room Compatibility Adapter (Server)
-- Provides server-side player roster tracking, identifier/ACE helpers, and RPC callback shims.
local type = type


Compat.IS_SERVER = true

-- Captured before InstallGlobals can fill the global with a shim that calls back into Compat.
local nativeGetPlayers = type(GetPlayers) == "function" and GetPlayers or nil
local nativeGetPlayerIdentifiers = type(GetPlayerIdentifiers) == "function" and GetPlayerIdentifiers or nil
local nativeGetPlayerIdentifier = type(GetPlayerIdentifier) == "function" and GetPlayerIdentifier or nil

local activePlayers = {}
local MAX_TRACKED_PLAYERS = 2048

local function trackPlayerJoin(playerId)
    local pid = tonumber(playerId)
    if not pid or pid <= 0 then
        return
    end
    pid = math.floor(pid)
    if activePlayers[pid] == nil then
        local count = 0
        for _ in pairs(activePlayers) do
            count = count + 1
        end
        if count < MAX_TRACKED_PLAYERS then
            activePlayers[pid] = true
        end
    end
end

local function trackPlayerDrop(playerId)
    local pid = tonumber(playerId)
    if not pid then
        return
    end
    activePlayers[math.floor(pid)] = nil
end

-- [playerId] = os.time() when this resource saw the player join (GetPlayerTimeOnline).
local joinedAt = {}

if type(AddEventHandler) == "function" then
    AddEventHandler("playerJoining", function(playerId)
        trackPlayerJoin(playerId)
        local pid = math.tointeger(tonumber(playerId))
        if pid and activePlayers[pid] then
            joinedAt[pid] = os.time()
        end
    end)

    AddEventHandler("playerDropped", function(playerId)
        trackPlayerDrop(playerId)
        local pid = math.tointeger(tonumber(playerId))
        if pid then
            joinedAt[pid] = nil
        end
    end)
end

--- Returns a sorted list of connected player IDs (integers). Uses the native roster when the
--- host provides one, so players who joined before this resource started are included.
function Compat.GetPlayers()
    local list = {}
    if nativeGetPlayers ~= nil then
        local native = nativeGetPlayers()
        if type(native) == "table" then
            for i = 1, #native do
                local pid = math.tointeger(tonumber(native[i]))
                if pid then
                    list[#list + 1] = pid
                end
            end
            table.sort(list)
            return list
        end
    end
    for pid in pairs(activePlayers) do
        list[#list + 1] = pid
    end
    table.sort(list)
    return list
end

--- Returns the verified Ed25519 `cta:<hex>` identity string for a connected player, or nil.
function Compat.GetPlayerIdentifier(src)
    local pid = tonumber(src)
    if not pid or pid <= 0 then
        return nil
    end
    if type(GetPlayerIdentifier) == "function" then
        return GetPlayerIdentifier(math.floor(pid))
    end
    return nil
end

--- Returns a 1-indexed array of verified identifiers for scripts expecting a list: the host's
--- own list (`cta:` first) plus `license:` and `license2:` derived from the `cta:` identity the
--- way `GetPlayerIdentifierByType` maps them, so FiveM loops that look for `license:` work.
function Compat.GetPlayerIdentifiers(src)
    local out = {}
    local seen = {}
    local pid = tonumber(src)
    if pid and pid > 0 and nativeGetPlayerIdentifiers ~= nil then
        local native = nativeGetPlayerIdentifiers(math.floor(pid))
        if type(native) == "table" then
            for i = 1, #native do
                local id = native[i]
                if type(id) == "string" and id ~= "" and not seen[id] then
                    seen[id] = true
                    out[#out + 1] = id
                end
            end
        end
    end
    local cta = Compat.GetPlayerIdentifier(src)
    if type(cta) ~= "string" or cta == "" then
        return out
    end
    if not seen[cta] then
        seen[cta] = true
        table.insert(out, 1, cta)
    end
    local hex = cta:gsub("^cta:", "")
    local hasLicense, hasLicense2 = false, false
    for i = 1, #out do
        hasLicense = hasLicense or out[i]:sub(1, 8) == "license:"
        hasLicense2 = hasLicense2 or out[i]:sub(1, 9) == "license2:"
    end
    if not hasLicense then
        out[#out + 1] = "license:" .. hex
    end
    if not hasLicense2 then
        out[#out + 1] = "license2:" .. hex
    end
    return out
end

--- Evaluates whether `src` holds native AmericasM ACE permission `object`.
function Compat.IsAceAllowed(src, object)
    local pid = math.tointeger(tonumber(src))
    -- Player 0 is the server console (always allowed by the engine); fractions, NaN and
    -- infinity must not collapse onto it, so require a real integer id >= 1.
    if pid == nil or pid < 1 or type(object) ~= "string" or object == "" then
        return false
    end
    if type(IsPlayerAceAllowed) == "function" then
        return IsPlayerAceAllowed(pid, object) == true
    end
    return false
end

--- Thin wrapper around `TriggerClientEvent`.
function Compat.TriggerClientEvent(eventName, target, ...)
    if type(eventName) ~= "string" or eventName == "" or type(TriggerClientEvent) ~= "function" then
        return false
    end
    -- Only a literal -1 broadcasts; a missing or garbage target is a bug in the caller (stricter than FiveM, which silently drops a garbage string),
    -- never an event to everyone.
    local to = math.tointeger(tonumber(target))
    if to == nil then
        error("TriggerClientEvent: target must be a player id or -1, got " .. tostring(target), 2)
    end
    TriggerClientEvent(eventName, to, ...)
    return true
end

--- `TriggerLatentClientEvent(name, target, bytesPerSecond, ...)`: event payloads are already
--- bounded and sent reliably here, so the bandwidth cap is ignored and the event goes out at once.
function Compat.TriggerLatentClientEvent(eventName, target, _bytesPerSecond, ...)
    return Compat.TriggerClientEvent(eventName, target, ...)
end

--- Registers a server RPC callback via `lib.callback.register` or native `RegisterServerCallback`.
function Compat.Callback.register(name, handler)
    if type(name) ~= "string" or name == "" or type(handler) ~= "function" then
        return false
    end
    if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
        return lib.callback.register(name, handler)
    end
    if type(RegisterServerCallback) == "function" then
        return RegisterServerCallback(name, handler)
    end
    return false
end

--- Thin wrapper around `SetConvar` (server-only ConVar).
function Compat.SetConvar(key, value)
    if type(key) ~= "string" or key == "" or type(SetConvar) ~= "function" then
        return false
    end
    SetConvar(key, tostring(value))
    return true
end

--- Thin wrapper around `SetConvarReplicated` (replicated to clients via `__convar:<key>`).
function Compat.SetConvarReplicated(key, value)
    if type(key) ~= "string" or key == "" or type(SetConvarReplicated) ~= "function" then
        return false
    end
    SetConvarReplicated(key, tostring(value))
    return true
end

--- Thin wrapper around `SetConvarServerInfo` (server metadata ConVar).
function Compat.SetConvarServerInfo(key, value)
    if type(key) ~= "string" or key == "" or type(SetConvarServerInfo) ~= "function" then
        return false
    end
    SetConvarServerInfo(key, tostring(value))
    return true
end

--- Sets the server-authoritative orphan retention mode (0/1/2) for a replicated entity.
function Compat.SetEntityOrphanMode(netId, mode)
    local nid = tonumber(netId)
    local m = tonumber(mode)
    if not nid or nid <= 0 or not m then
        return false
    end
    m = math.floor(m)
    if m < 0 or m > 2 then
        return false
    end
    if type(SetEntityOrphanMode) == "function" then
        SetEntityOrphanMode(math.floor(nid), m)
        return true
    end
    return false
end

--- Sets the server `gametype` ServerInfo metadata ConVar.
function Compat.SetGameType(name)
    if type(name) ~= "string" then
        return false
    end
    if type(SetGameType) == "function" then
        SetGameType(name)
        return true
    end
    return Compat.SetConvarServerInfo("gametype", name)
end

--- Sets the server `mapname` ServerInfo metadata ConVar.
function Compat.SetMapName(name)
    if type(name) ~= "string" then
        return false
    end
    if type(SetMapName) == "function" then
        SetMapName(name)
        return true
    end
    return Compat.SetConvarServerInfo("mapname", name)
end

--- Registers a `playerConnecting` handler with guaranteed `deferrals` (`defer`, `update`, `done`)
--- normalization while preserving backward compatibility for handlers that never call `defer()`.
function Compat.OnPlayerConnecting(handler)
    if type(handler) ~= "function" or type(AddEventHandler) ~= "function" then
        return false
    end
    AddEventHandler("playerConnecting", function(playerName, setKickReason, deferrals, ctaId)
        local kickFn = type(setKickReason) == "function" and setKickReason or function(_reason) end
        local def = type(deferrals) == "table" and deferrals or {
            defer = function() end,
            update = function(_msg) end,
            done = function(reason)
                if type(reason) == "string" and reason ~= "" then
                    kickFn(reason)
                end
            end,
        }
        handler(playerName, kickFn, def, ctaId)
    end)
    return true
end

-- ============================================================================
-- FiveM-style player & entity natives (server)
-- ============================================================================
-- Ped handles are player server IDs; entity handles are network IDs. Both are the same
-- number on the server, so NetworkGetEntityFromNetworkId / NetworkGetNetworkIdFromEntity
-- are identity functions.

local function toPlayerId(src)
    local pid = math.tointeger(tonumber(src))
    if pid == nil or pid < 1 then
        return nil
    end
    return pid
end

--- FiveM-style player list: an array of player IDs as strings.
function Compat.GetPlayersAsStrings()
    local out = {}
    for _, pid in ipairs(Compat.GetPlayers()) do
        out[#out + 1] = tostring(pid)
    end
    return out
end

function Compat.GetNumPlayerIndices()
    return #Compat.GetPlayers()
end

--- FiveM indexes players from 0.
function Compat.GetPlayerFromIndex(index)
    local list = Compat.GetPlayersAsStrings()
    return list[(math.tointeger(tonumber(index)) or -1) + 1]
end

--- Display name: the `name` state bag key if a resource set one, else `Player <id>`.
function Compat.GetPlayerName(src)
    local pid = toPlayerId(src)
    if pid == nil then
        return nil
    end
    local bag = "player:" .. pid
    if type(GetStateBag) == "function" then
        local name = GetStateBag(bag, "name")
        if type(name) == "string" and name ~= "" then
            return name
        end
        local first = GetStateBag(bag, "character:firstName")
        local last = GetStateBag(bag, "character:lastName")
        if type(first) == "string" and first ~= "" then
            return first .. (type(last) == "string" and last ~= "" and (" " .. last) or "")
        end
    end
    return "Player " .. pid
end

--- `GetPlayerIdentifierByType(src, "license")`. `license` / `license2` map onto the verified
--- `cta:` identity (stable per player); other types come from linked federated identities.
function Compat.GetPlayerIdentifierByType(src, idType)
    local pid = toPlayerId(src)
    if pid == nil or type(idType) ~= "string" or idType == "" then
        return nil
    end
    local wanted = idType:lower()
    local ids = {}
    if type(GetPlayerIdentifiers) == "function" then
        ids = Compat.GetPlayerIdentifiers(pid) or {}
    end
    for _, id in ipairs(ids) do
        if type(id) == "string" and id:sub(1, #wanted + 1):lower() == wanted .. ":" then
            return id
        end
    end
    if wanted == "license" or wanted == "license2" or wanted == "cta" then
        local cta = Compat.GetPlayerIdentifier(pid)
        if type(cta) == "string" and cta ~= "" then
            if wanted == "cta" then
                return cta
            end
            return wanted .. ":" .. (cta:gsub("^cta:", ""))
        end
    end
    return nil
end

--- `GetPlayerEndpoint(src)`: the player's address, from its `ip:` identifier. Nil unless the
--- server sets `script_player_ips = true`.
function Compat.GetPlayerEndpoint(src)
    local pid = toPlayerId(src)
    if pid == nil then
        return nil
    end
    local ip = Compat.GetPlayerIdentifierByType(pid, "ip")
    if type(ip) ~= "string" then
        return nil
    end
    return (ip:gsub("^ip:", ""))
end

function Compat.GetNumPlayerIdentifiers(src)
    local pid = toPlayerId(src)
    if pid == nil then
        return 0
    end
    return #Compat.GetPlayerIdentifiers(pid)
end

-- Server-spawned entities created through the shims below: netId -> record.
local entities = {}
local entityBuckets = {}
local liveVehicle -- defined below; `GetVehicleState` of a car, or nil

-- A server-spawned car is queued and appears in the host state a tick or two later; one that
-- never shows up within this long (ms) was refused, one that vanished was deleted.
local SPAWN_GRACE_MS = 10000

local function trackEntity(netId, kind, model, x, y, z, heading)
    local nid = math.tointeger(tonumber(netId))
    if nid == nil or nid <= 0 then
        return 0
    end
    entities[nid] = {
        kind = kind,
        model = model,
        coords = Compat.vector3(x, y, z),
        heading = tonumber(heading) or 0.0,
        owner = GetInvokingResource and GetInvokingResource() or Compat.resource,
        spawnedAt = Compat.GetGameTimer(),
    }
    return nid
end

--- The compat record of a server-spawned entity. A car whose host state is gone (deleted by
--- anyone) loses its record, so stale handles stop existing.
local function entityRecord(nid)
    local rec = nid and entities[nid]
    if rec == nil then
        return nil
    end
    if rec.kind == "vehicle" and type(GetVehicleState) == "function" then
        if liveVehicle(nid) then
            rec.seen = true
        elseif rec.seen or (Compat.GetGameTimer() - (rec.spawnedAt or 0)) > SPAWN_GRACE_MS then
            entities[nid] = nil
            entityBuckets[nid] = nil
            return nil
        end
    end
    return rec
end

--- `CreateVehicle(model, x, y, z, heading, isNetwork, netMissionEntity)` -> entity (= net ID).
function Compat.CreateVehicle(model, x, y, z, heading, _isNetwork, _netMission)
    if type(SpawnServerVehicle) ~= "function" then
        return Compat.Unsupported("CreateVehicle", "needs [capabilities] entity_spawn = true") or 0
    end
    local netId = SpawnServerVehicle(model, tonumber(x) or 0.0, tonumber(y) or 0.0, tonumber(z) or 0.0, tonumber(heading) or 0.0)
    return trackEntity(netId, "vehicle", model, x, y, z, heading)
end

--- `CreateVehicleServerSetter(model, type, x, y, z, heading)`.
function Compat.CreateVehicleServerSetter(model, _vehicleType, x, y, z, heading)
    return Compat.CreateVehicle(model, x, y, z, heading, true, true)
end

--- `CreatePed(pedType, model, x, y, z, heading, isNetwork, bScriptHostPed)`.
function Compat.CreatePed(_pedType, model, x, y, z, heading)
    if type(SpawnServerPed) ~= "function" then
        return Compat.Unsupported("CreatePed", "needs [capabilities] entity_spawn = true") or 0
    end
    local netId = SpawnServerPed(model, tonumber(x) or 0.0, tonumber(y) or 0.0, tonumber(z) or 0.0, tonumber(heading) or 0.0)
    return trackEntity(netId, "ped", model, x, y, z, heading)
end

--- `CreateObject(model, x, y, z, isNetwork, netMissionEntity, doorFlag)`.
function Compat.CreateObject(model, x, y, z)
    if type(SpawnWorldProp) ~= "function" then
        return Compat.Unsupported("CreateObject", "needs [capabilities] entity_spawn = true") or 0
    end
    local netId = SpawnWorldProp(model, tonumber(x) or 0.0, tonumber(y) or 0.0, tonumber(z) or 0.0, 0.0)
    return trackEntity(netId, "object", model, x, y, z, 0.0)
end

function Compat.DeleteEntity(entity)
    local nid = math.tointeger(tonumber(entity))
    local rec = entityRecord(nid)
    if rec == nil then
        -- A car the server knows (a player's, one from GetAllVehicles) but did not spawn here.
        if nid and nid > 0 and liveVehicle(nid) and type(DeleteServerVehicle) == "function" then
            return DeleteServerVehicle(nid) == true
        end
        return false
    end
    local ok = false
    if rec.kind == "vehicle" and type(DeleteServerVehicle) == "function" then
        ok = DeleteServerVehicle(nid)
    elseif rec.kind == "ped" and type(DeleteServerPed) == "function" then
        ok = DeleteServerPed(nid)
    elseif rec.kind == "object" and type(DeleteWorldProp) == "function" then
        ok = DeleteWorldProp(nid)
    end
    entities[nid] = nil
    entityBuckets[nid] = nil
    return ok == true
end

local function isOnlinePlayer(pid)
    if pid == nil then
        return false
    end
    for _, p in ipairs(Compat.GetPlayers()) do
        if p == pid then
            return true
        end
    end
    return false
end

function Compat.DoesEntityExist(entity)
    local nid = math.tointeger(tonumber(entity))
    if nid == nil or nid <= 0 then
        return false
    end
    return entityRecord(nid) ~= nil or isOnlinePlayer(nid) or liveVehicle(nid) ~= nil
end

function Compat.GetEntityType(entity)
    local nid = math.tointeger(tonumber(entity))
    local rec = entityRecord(nid)
    if rec then
        return ({ ped = 1, vehicle = 2, object = 3 })[rec.kind] or 0
    end
    if isOnlinePlayer(nid) then
        return 1
    end
    return (nid and nid > 0 and liveVehicle(nid)) and 2 or 0
end

function Compat.GetEntityModel(entity)
    local nid = math.tointeger(tonumber(entity))
    local rec = entityRecord(nid)
    if rec then
        return rec.model or 0
    end
    local car = (not isOnlinePlayer(nid)) and nid and nid > 0 and liveVehicle(nid) or nil
    return car and car.model or 0
end

--- `GetVehicleNumberPlateText(vehicle)`: the plate in the vehicle's `veh:plate` state bag.
function Compat.GetVehicleNumberPlateTextServer(vehicle)
    return Compat.PlateForNetId(vehicle)
end

--- `SetVehicleNumberPlateText(vehicle, text)`: stores the cleaned plate in the vehicle's
--- replicated `veh:plate` state bag. Clients apply it, and persisted vehicles keep it.
function Compat.SetVehicleNumberPlateTextServer(vehicle, text)
    local nid = math.tointeger(tonumber(vehicle))
    if nid == nil or nid <= 0 or type(SetStateBag) ~= "function" then
        return false
    end
    SetStateBag("entity:" .. tostring(nid), "veh:plate", Compat.SanitizePlate(text), true)
    return true
end

--- `SetVehicleDirtLevel(vehicle, level)`: dirt 0.0-15.0, synced to all clients by the server.
function Compat.SetVehicleDirtLevelServer(vehicle, level)
    local nid = math.tointeger(tonumber(vehicle))
    level = tonumber(level)
    if nid == nil or nid <= 0 or level == nil or type(SetVehicleDirt) ~= "function" then
        return false
    end
    return SetVehicleDirt(nid, level) == true
end

--- Server ped handle of a player (the player ID itself).
function Compat.GetPlayerPedServer(src)
    return toPlayerId(src) or 0
end

--- The server's live state of a car (`GetVehicleState`): its own cars and the ones players sit in.
function liveVehicle(nid)
    if nid == nil or type(GetVehicleState) ~= "function" then
        return nil
    end
    local st = GetVehicleState(nid)
    return type(st) == "table" and st or nil
end

--- Entity coordinates as a vector3. Players and cars the server knows: where they are now;
--- other spawned entities: where they were spawned.
function Compat.GetEntityCoordsServer(entity)
    local nid = math.tointeger(tonumber(entity))
    local rec = entityRecord(nid)
    if rec then
        local car = rec.kind == "vehicle" and liveVehicle(nid)
        if car then
            return Compat.vector3(car.x, car.y, car.z)
        end
        return rec.coords
    end
    if nid and type(GetPlayerCoords) == "function" then
        local x, y, z = GetPlayerCoords(nid)
        if x ~= nil then
            return Compat.vector3(x, y, z)
        end
    end
    local car = liveVehicle(nid)
    if car then
        return Compat.vector3(car.x, car.y, car.z)
    end
    return Compat.vector3(0.0, 0.0, 0.0)
end

--- Heading in degrees (0..360), FiveM convention.
function Compat.GetEntityHeadingServer(entity)
    local nid = math.tointeger(tonumber(entity))
    local rec = entityRecord(nid)
    local rad
    if rec then
        local car = rec.kind == "vehicle" and liveVehicle(nid)
        rad = car and car.heading or rec.heading
    elseif nid and type(GetPlayerHeading) == "function" then
        rad = GetPlayerHeading(nid)
    end
    if rad == nil and rec == nil then
        local car = liveVehicle(nid)
        rad = car and car.heading
    end
    if type(rad) ~= "number" then
        return 0.0
    end
    return (math.deg(rad) % 360.0)
end

--- Teleports a player (`SetEntityCoords(GetPlayerPed(src), x, y, z)`).
function Compat.SetEntityCoordsServer(entity, x, y, z, _alive, _deadFlag, _ragdoll, _clearArea)
    local pid = toPlayerId(entity)
    -- A spawned entity wins over a player that happens to have the same number.
    if pid and entityRecord(pid) then
        pid = nil
    end
    if pid and isOnlinePlayer(pid) and type(SetPlayerCoords) == "function" then
        return SetPlayerCoords(pid, tonumber(x) or 0.0, tonumber(y) or 0.0, tonumber(z) or 0.0)
    end
    return Compat.Unsupported("SetEntityCoords", "only player peds can be moved from the server")
end

--- `GiveWeaponToPed(ped, weaponHash, ammo, isHidden, forceInHand)`: the weapon goes into the
--- player's server-side loadout (GivePlayerWeapon); the two display flags have no counterpart.
function Compat.GiveWeaponToPedServer(ped, weaponHash, ammo, _isHidden, _forceInHand)
    local pid = toPlayerId(ped)
    if pid and isOnlinePlayer(pid) and weaponHash ~= nil and type(GivePlayerWeapon) == "function" then
        local n = math.tointeger(math.floor(tonumber(ammo) or 0)) or 0
        return GivePlayerWeapon(pid, weaponHash, math.max(0, math.min(n, 9999))) == true
    end
    return false
end

--- `RemoveWeaponFromPed(ped, weaponHash)`: takes the weapon out of the player's loadout.
function Compat.RemoveWeaponFromPedServer(ped, weaponHash)
    local pid = toPlayerId(ped)
    if pid and isOnlinePlayer(pid) and weaponHash ~= nil and type(RemovePlayerWeapon) == "function" then
        return RemovePlayerWeapon(pid, weaponHash) == true
    end
    return false
end

--- Sets a player's heading in degrees, keeping the current position.
function Compat.SetEntityHeadingServer(entity, headingDeg)
    local pid = toPlayerId(entity)
    if pid and entityRecord(pid) then
        pid = nil
    end
    if pid and isOnlinePlayer(pid) and type(SetPlayerCoords) == "function" and type(GetPlayerCoords) == "function" then
        local x, y, z = GetPlayerCoords(pid)
        if x ~= nil then
            return SetPlayerCoords(pid, x, y, z, math.rad(tonumber(headingDeg) or 0.0))
        end
    end
    return Compat.Unsupported("SetEntityHeading", "only player peds can be turned from the server")
end

function Compat.GetEntityRoutingBucket(entity)
    local nid = math.tointeger(tonumber(entity))
    if nid == nil then
        return 0
    end
    if entityBuckets[nid] then
        return entityBuckets[nid]
    end
    if entityRecord(nid) == nil and isOnlinePlayer(nid) and type(GetPlayerRoutingBucket) == "function" then
        return GetPlayerRoutingBucket(nid)
    end
    return 0
end

--- Wraps SetEntityRoutingBucket so GetEntityRoutingBucket can report it back.
function Compat.SetEntityRoutingBucketTracked(entity, bucket)
    local nid = math.tointeger(tonumber(entity))
    local b = math.tointeger(tonumber(bucket)) or 0
    if nid == nil then
        return
    end
    if entityRecord(nid) == nil and isOnlinePlayer(nid) and type(SetPlayerRoutingBucket) == "function" then
        SetPlayerRoutingBucket(nid, b)
        return
    end
    if type(SetEntityRoutingBucket) == "function" then
        SetEntityRoutingBucket(nid, b)
        entityBuckets[nid] = b
    end
end

-- ============================================================================
-- ExecuteCommand (server): ACE and convar console commands
-- ============================================================================

-- Console-style split: whitespace separates arguments, "double quotes" group words (so
-- `set sv_hostname "My Server"` keeps its name whole), `\"` is a literal quote inside them.
local function splitCommand(cmd)
    local out = {}
    local s = tostring(cmd or "")
    local i, n = 1, #s
    while i <= n do
        local c = s:sub(i, i)
        if c:match("%s") then
            i = i + 1
        else
            local buf, quoted = {}, false
            while i <= n do
                c = s:sub(i, i)
                if c == "\\" and quoted and s:sub(i + 1, i + 1) == '"' then
                    buf[#buf + 1] = '"'
                    i = i + 2
                elseif c == '"' then
                    quoted = not quoted
                    i = i + 1
                elseif c:match("%s") and not quoted then
                    break
                else
                    buf[#buf + 1] = c
                    i = i + 1
                end
            end
            out[#out + 1] = table.concat(buf)
        end
    end
    return out
end
Compat.SplitCommand = splitCommand


--- Runs the subset of console commands resources use at runtime: `add_ace`, `remove_ace`,
--- `add_principal`, `remove_principal` (need [capabilities] ace_mutate and server allowlist),
--- and `set` / `setr` / `sets`. Anything else prints a warning and returns false.
function Compat.ExecuteCommand(cmd)
    local t = splitCommand(cmd)
    local verb = (t[1] or ""):lower()
    if verb == "add_ace" and #t >= 4 and type(AddAce) == "function" then
        return AddAce(t[2], t[3], t[4]:lower() ~= "deny") == true
    elseif verb == "remove_ace" and #t >= 3 and type(RemoveAce) == "function" then
        return RemoveAce(t[2], t[3]) == true
    elseif verb == "add_principal" and #t >= 3 and type(AddPrincipal) == "function" then
        return AddPrincipal(t[2], t[3]) == true
    elseif verb == "remove_principal" and #t >= 3 and type(RemovePrincipal) == "function" then
        return RemovePrincipal(t[2], t[3]) == true
    elseif (verb == "set" or verb == "setr" or verb == "sets") and #t >= 3 then
        local value = table.concat(t, " ", 3)
        if verb == "set" then
            return Compat.SetConvar(t[2], value)
        elseif verb == "setr" then
            return Compat.SetConvarReplicated(t[2], value)
        end
        return Compat.SetConvarServerInfo(t[2], value)
    end
    Compat.Unsupported("ExecuteCommand('" .. verb .. "')", "only ACE and convar commands run from scripts")
    return false
end

-- ============================================================================
-- PerformHttpRequest with FiveM's callback signature
-- ============================================================================

local nativeHttp = PerformHttpRequest

--- Accepts both `PerformHttpRequest(url, cb, method, data, headers)` (FiveM) and the native
--- `PerformHttpRequest(url, method, body, headers)` form.
function Compat.PerformHttpRequest(url, cbOrMethod, method, data, headers)
    if type(nativeHttp) ~= "function" then
        return Compat.Unsupported("PerformHttpRequest", "enable [capabilities] http and allow_http_resources")
    end
    -- The native call takes both forms and hands the callback the real status, body and
    -- headers, so every argument goes straight through.
    return nativeHttp(url, cbOrMethod, method, data, headers)
end

-- ============================================================================
-- Player model & clothing (server)
-- ============================================================================
-- These change the player's saved character through SetPlayerAppearance, so the new look is
-- kept across reconnects and every player sees it.

local function setAppearance(pid, patch)
    if pid == nil or patch == nil then
        return false
    end
    if type(SetPlayerAppearance) ~= "function" then
        Compat.Unsupported("SetPlayerAppearance", "this server build cannot change player looks")
        return false
    end
    return SetPlayerAppearance(pid, patch) == true
end

local function playerFromPed(ped)
    local pid = toPlayerId(ped)
    if pid ~= nil and isOnlinePlayer(pid) then
        return pid
    end
    return nil
end

function Compat.SetPlayerModelServer(src, model)
    local value = Compat.ModelForAppearance(model)
    if value == nil then
        Compat.Unsupported("SetPlayerModel with a bare GTA V model hash",
            "pass the model name, or a GetHashKey(\"name\") result")
        return false
    end
    return setAppearance(playerFromPed(src), { model = value })
end

function Compat.SetPedComponentVariationServer(ped, componentId, drawableId)
    return setAppearance(playerFromPed(ped), Compat.ComponentAppearancePatch(componentId, drawableId))
end

function Compat.SetPedHeadOverlayServer(ped, overlayId, index)
    return setAppearance(playerFromPed(ped), Compat.HeadOverlayAppearancePatch(overlayId, index))
end

function Compat.SetPedHairColorServer(ped, colorId)
    return setAppearance(playerFromPed(ped), Compat.HairColorAppearancePatch(colorId))
end

local function convarSwitch(name, default)
    local raw = default
    if type(GetConvar) == "function" then
        raw = GetConvar(name, default)
    end
    local v = string.lower(tostring(raw or default))
    if v == "true" or v == "1" or v == "on" or v == "yes" then
        return true
    end
    if v == "false" or v == "0" or v == "off" or v == "no" then
        return false
    end
    return nil
end

--- Whether a player may change their own look from client scripts (FiveM clothing menus do).
--- `amcompat_client_appearance`: true, false, or auto (the default: allowed unless the
--- character creator, which keeps looks to shops, is running). ACE `americasm.appearance`
--- always allows it.
function Compat.ClientAppearanceAllowed(src)
    if type(IsPlayerAceAllowed) == "function" and IsPlayerAceAllowed(src, "americasm.appearance") then
        return true
    end
    local switch = convarSwitch("amcompat_client_appearance", "auto")
    if switch ~= nil then
        return switch
    end
    return not (type(GetResourceState) == "function"
        and GetResourceState("americasm-character-creator") == "started")
end

local refusedLookWarned = {}

--- Applies a client script's look change for `src` when allowed. Returns true when applied.
function Compat.HandleClientAppearance(src, patch)
    local pid = toPlayerId(src)
    if pid == nil then
        return false
    end
    if not Compat.ClientAppearanceAllowed(pid) then
        if not refusedLookWarned[pid] then
            refusedLookWarned[pid] = true
            print(string.format("[compat-fivem] player %d tried to change their look from a client script; "
                .. "set amcompat_client_appearance true (or grant americasm.appearance) to allow it", pid))
        end
        return false
    end
    return setAppearance(pid, Compat.SanitizeAppearancePatch(patch))
end

-- Only the compat resource itself listens, so resources that import this file do not apply a
-- request twice. Throttle per-player writes to prevent SQLite spam (`SEC-LOW-01`).
if type(GetCurrentResourceName) == "function" and GetCurrentResourceName() == "americasm-compat-fivem"
    and type(RegisterNetEvent) == "function" and type(AddEventHandler) == "function" then
    local lastAppearanceAt = {}
    RegisterNetEvent(Compat.APPEARANCE_EVENT)
    AddEventHandler(Compat.APPEARANCE_EVENT, function(patch)
        local pid = toPlayerId(source)
        if pid == nil then
            return
        end
        if type(lib) == "table" and type(lib.throttle) == "function" then
            if not lib.throttle("compat:appearance", pid, 3, 0.5) then
                return
            end
        elseif type(os) == "table" and type(os.clock) == "function" then
            local now = os.clock()
            local prev = lastAppearanceAt[pid]
            if prev ~= nil and (now - prev) < 1.0 then
                return
            end
            lastAppearanceAt[pid] = now
        end
        Compat.HandleClientAppearance(pid, patch)
    end)
    AddEventHandler("playerDropped", function(playerId)
        local pid = toPlayerId(playerId) or toPlayerId(source)
        if pid ~= nil then
            refusedLookWarned[pid] = nil
            lastAppearanceAt[pid] = nil
        end
    end)
end

--- Whether a client script may revive its own downed player (`NetworkResurrectLocalPlayer`, as
--- FiveM ambulance jobs do after the server decided to revive). `amcompat_client_revive`:
--- true (the default, as on FiveM) or false (only server revives count). ACE
--- `americasm.revive` always allows it.
function Compat.ClientReviveAllowed(src)
    if type(IsPlayerAceAllowed) == "function" and IsPlayerAceAllowed(src, "americasm.revive") then
        return true
    end
    return convarSwitch("amcompat_client_revive", "true") ~= false
end

local refusedReviveWarned = {}

--- Revives `src` in place when a client script resurrected them and that is allowed. Only a
--- player the server holds downed is revived. Returns true when revived.
function Compat.HandleClientResurrect(src)
    local pid = toPlayerId(src)
    if pid == nil or type(RevivePlayer) ~= "function" or type(GetStateBag) ~= "function" then
        return false
    end
    if GetStateBag("player:" .. tostring(pid), "player:downed") ~= true then
        return false
    end
    if not Compat.ClientReviveAllowed(pid) then
        if not refusedReviveWarned[pid] then
            refusedReviveWarned[pid] = true
            print(string.format("[compat-fivem] player %d was revived by a client script; "
                .. "set amcompat_client_revive true (or grant americasm.revive) to allow it", pid))
        end
        return false
    end
    print(string.format("[compat-fivem] player %d revived by a client script (NetworkResurrectLocalPlayer)", pid))
    RevivePlayer(pid, 100.0)
    return true
end

if type(GetCurrentResourceName) == "function" and GetCurrentResourceName() == "americasm-compat-fivem"
    and type(RegisterNetEvent) == "function" and type(AddEventHandler) == "function" then
    RegisterNetEvent(Compat.RESURRECT_EVENT)
    AddEventHandler(Compat.RESURRECT_EVENT, function()
        local pid = toPlayerId(source)
        if pid == nil then
            return
        end
        if type(lib) == "table" and type(lib.throttle) == "function"
            and not lib.throttle("compat:resurrect", pid, 2, 0.2) then
            return
        end
        Compat.HandleClientResurrect(pid)
    end)
    AddEventHandler("playerDropped", function(playerId)
        local pid = toPlayerId(playerId) or toPlayerId(source)
        if pid ~= nil then
            refusedReviveWarned[pid] = nil
        end
    end)
end

-- Vehicles from converted resources' vehicles.meta files, gathered in the compat resource so
-- spawn commands and menus in any resource can list and find them.
local dataVehiclesByResource = {}

local function cleanText(v, max)
    if type(v) ~= "string" or v == "" then
        return nil
    end
    return v:sub(1, max or 64)
end

function Compat.RegisterDataVehicles(resource, list)
    if type(resource) ~= "string" or resource == "" or type(list) ~= "table" then
        return 0
    end
    local out = {}
    for _, v in ipairs(list) do
        local model = type(v) == "table" and cleanText(v.model)
        if model and #out < Compat.MAX_DATA_VEHICLES then
            out[#out + 1] = {
                model = model:lower(),
                name = cleanText(v.name) or model:upper(),
                make = cleanText(v.make),
                type = cleanText(v.type),
                class = cleanText(v.class),
                resource = resource,
            }
        end
    end
    dataVehiclesByResource[resource] = out
    return #out
end

--- All vehicles converted resources declared, sorted by model name.
function Compat.GetDataVehicles()
    local all = {}
    for _, list in pairs(dataVehiclesByResource) do
        for _, v in ipairs(list) do
            all[#all + 1] = v
        end
    end
    table.sort(all, function(a, b)
        return a.model < b.model
    end)
    return all
end

--- The declared vehicle with this model name, or nil.
function Compat.FindDataVehicle(model)
    if type(model) ~= "string" then
        return nil
    end
    local key = model:lower()
    for _, list in pairs(dataVehiclesByResource) do
        for _, v in ipairs(list) do
            if v.model == key then
                return v
            end
        end
    end
    return nil
end

if type(GetCurrentResourceName) == "function" and GetCurrentResourceName() == "americasm-compat-fivem"
    and type(AddEventHandler) == "function" then
    AddEventHandler("onResourceStop", function(res)
        if type(res) == "string" then
            dataVehiclesByResource[res] = nil
        end
    end)
end

-- `msgpack.pack_args(...)` + `TriggerClientEventInternal(name, target, payload, len)`: scripts
-- that pack event arguments once for many players. The "payload" keeps the values as they are.
Compat.msgpack = {
    pack_args = function(...)
        local packed = table.pack(...)
        return setmetatable({ args = packed }, {
            __index = { len = function() return 0 end },
        })
    end,
    unpack_args = function(payload)
        if type(payload) == "table" and type(payload.args) == "table" then
            return table.unpack(payload.args, 1, payload.args.n)
        end
    end,
}

function Compat.TriggerClientEventInternal(eventName, target, payload, _len)
    if type(payload) ~= "table" or type(payload.args) ~= "table" then
        return
    end
    Compat.TriggerClientEvent(eventName, target, table.unpack(payload.args, 1, payload.args.n))
end

-- Entity lists, seats, health and rotation on the server.

local function sortedIds(set)
    local out = {}
    for nid in pairs(set) do
        out[#out + 1] = nid
    end
    table.sort(out)
    return out
end

local function ownEntitiesOfKind(kind, into)
    for nid, rec in pairs(entities) do
        if rec.kind == kind then
            into[nid] = true
        end
    end
    return into
end

--- `GetAllVehicles()`: every car the server knows (its own and the ones players sit in) and the
--- ones this resource spawned, as entities (= net IDs).
function Compat.GetAllVehicles()
    local set = {}
    if type(GetKnownVehicles) == "function" then
        for _, nid in ipairs(GetKnownVehicles()) do
            local id = math.tointeger(nid)
            if id then
                set[id] = true
            end
        end
    end
    return sortedIds(ownEntitiesOfKind("vehicle", set))
end

--- `GetAllPeds()`: every player's ped (the player ID) and the peds this resource spawned.
function Compat.GetAllPeds()
    local set = {}
    for _, pid in ipairs(Compat.GetPlayers()) do
        set[pid] = true
    end
    return sortedIds(ownEntitiesOfKind("ped", set))
end

--- `GetAllObjects()`: the objects this resource spawned.
function Compat.GetAllObjects()
    return sortedIds(ownEntitiesOfKind("object", {}))
end

--- `GetGamePool(name)`: "CVehicle", "CPed" or "CObject" as GetAllVehicles/Peds/Objects;
--- other pools (CPickup) are empty.
function Compat.GetGamePool(name)
    if name == "CVehicle" then
        return Compat.GetAllVehicles()
    elseif name == "CPed" then
        return Compat.GetAllPeds()
    elseif name == "CObject" then
        return Compat.GetAllObjects()
    end
    return {}
end

--- `DoesPlayerExist(src)`: true while the player is connected.
function Compat.DoesPlayerExist(src)
    return isOnlinePlayer(toPlayerId(src))
end

--- `GetPlayerTimeOnline(src)`: seconds since the player joined (0 when this resource started
--- after they joined, or for a player who is not connected).
function Compat.GetPlayerTimeOnline(src)
    local pid = toPlayerId(src)
    local t = pid and joinedAt[pid]
    if t == nil or not isOnlinePlayer(pid) then
        return 0
    end
    return math.max(0, os.time() - t)
end

--- `GetIsVehicleEngineRunning(vehicle)`: from the server's car state (engine_on); false for a
--- car the server doesn't know.
function Compat.GetIsVehicleEngineRunningServer(vehicle)
    local st = liveVehicle(math.tointeger(tonumber(vehicle)))
    return st ~= nil and st.engine_on ~= false
end

--- `GetVehiclePedIsIn(ped, lastVehicle)`: the car a player sits in, or 0. Only the current car is
--- known, so `lastVehicle` gives the same answer.
function Compat.GetVehiclePedIsInServer(ped, _lastVehicle)
    local pid = toPlayerId(ped)
    if pid == nil or type(GetPlayerVehicle) ~= "function" then
        return 0
    end
    return math.tointeger(GetPlayerVehicle(pid)) or 0
end

--- `GetPedInVehicleSeat(vehicle, seat)`: the player in that seat, or 0. Seat -1 is the driver,
--- 0 the front passenger (AmericasM counts from 0 for the driver).
function Compat.GetPedInVehicleSeatServer(vehicle, seat)
    local car = liveVehicle(math.tointeger(tonumber(vehicle)))
    local index = math.tointeger(tonumber(seat))
    if car == nil or index == nil or type(car.occupants) ~= "table" then
        return 0
    end
    return math.tointeger(car.occupants[index + 1]) or 0
end

--- `IsPedAPlayer(ped)`: whether the ped is a connected player's.
function Compat.IsPedAPlayer(ped)
    local nid = math.tointeger(tonumber(ped))
    return nid ~= nil and entities[nid] == nil and isOnlinePlayer(nid)
end

--- `GetEntityHealth(entity)` for players and the peds this resource spawned (0..200).
function Compat.GetEntityHealthServer(entity)
    local nid = math.tointeger(tonumber(entity))
    local rec = nid and entities[nid]
    local hp
    if rec and rec.kind == "ped" and type(GetPedHealth) == "function" then
        hp = GetPedHealth(nid)
    elseif rec == nil and isOnlinePlayer(nid) and type(GetPlayerHealth) == "function" then
        hp = GetPlayerHealth(nid)
    end
    return math.floor(tonumber(hp) or 0)
end

--- `SetEntityHealth(entity, health)` for players and the peds this resource spawned.
function Compat.SetEntityHealthServer(entity, health)
    local nid = math.tointeger(tonumber(entity))
    local rec = nid and entities[nid]
    local hp = tonumber(health)
    if hp == nil then
        return false
    end
    if rec and rec.kind == "ped" and type(SetPedHealth) == "function" then
        return SetPedHealth(nid, hp)
    elseif rec == nil and isOnlinePlayer(nid) and type(SetPlayerHealth) == "function" then
        return SetPlayerHealth(nid, hp)
    end
    return Compat.Unsupported("SetEntityHealth", "only players and the peds this resource spawned")
end

--- `GetEntityRotation(entity)`: pitch and roll 0, yaw is the heading in -180..180 degrees.
function Compat.GetEntityRotationServer(entity)
    local yaw = Compat.GetEntityHeadingServer(entity)
    if yaw > 180.0 then
        yaw = yaw - 360.0
    end
    return Compat.vector3(0.0, 0.0, yaw)
end

-- Register non-destructive server global aliases for Compat.InstallGlobals()
Compat._registerSideInstaller(function(installIfMissing)
    local added = {}
    local fivemNatives = {
        { "msgpack", Compat.msgpack },
        { "TriggerClientEventInternal", Compat.TriggerClientEventInternal },
        { "MumbleCreateChannel", function() end },
        { "SetPlayerModel", Compat.SetPlayerModelServer },
        { "SetPedComponentVariation", Compat.SetPedComponentVariationServer },
        { "SetPedHeadOverlay", Compat.SetPedHeadOverlayServer },
        { "SetPedHairColor", Compat.SetPedHairColorServer },
        { "GetNumPlayerIndices", Compat.GetNumPlayerIndices },
        { "TriggerLatentClientEvent", Compat.TriggerLatentClientEvent },
        { "GetPlayerFromIndex", Compat.GetPlayerFromIndex },
        { "GetPlayerName", Compat.GetPlayerName },
        { "GetPlayerIdentifierByType", Compat.GetPlayerIdentifierByType },
        { "GetNumPlayerIdentifiers", Compat.GetNumPlayerIdentifiers },
        { "GetPlayerPed", Compat.GetPlayerPedServer },
        { "GetEntityCoords", Compat.GetEntityCoordsServer },
        { "GetEntityHeading", Compat.GetEntityHeadingServer },
        { "SetEntityCoords", Compat.SetEntityCoordsServer },
        { "SetEntityHeading", Compat.SetEntityHeadingServer },
        { "GiveWeaponToPed", Compat.GiveWeaponToPedServer },
        { "RemoveWeaponFromPed", Compat.RemoveWeaponFromPedServer },
        { "CreateVehicle", Compat.CreateVehicle },
        { "CreateVehicleServerSetter", Compat.CreateVehicleServerSetter },
        { "CreatePed", Compat.CreatePed },
        { "CreateObject", Compat.CreateObject },
        { "CreateObjectNoOffset", Compat.CreateObject },
        { "DeleteEntity", Compat.DeleteEntity },
        { "DoesEntityExist", Compat.DoesEntityExist },
        { "GetEntityType", Compat.GetEntityType },
        { "GetEntityModel", Compat.GetEntityModel },
        { "GetVehicleNumberPlateText", Compat.GetVehicleNumberPlateTextServer },
        { "SetVehicleNumberPlateText", Compat.SetVehicleNumberPlateTextServer },
        { "SetVehicleDirtLevel", Compat.SetVehicleDirtLevelServer },
        { "NetworkGetEntityFromNetworkId", function(netId) return math.tointeger(tonumber(netId)) or 0 end },
        { "NetworkGetNetworkIdFromEntity", function(entity) return math.tointeger(tonumber(entity)) or 0 end },
        { "GetEntityRoutingBucket", Compat.GetEntityRoutingBucket },
        { "GetAllVehicles", Compat.GetAllVehicles },
        { "GetAllPeds", Compat.GetAllPeds },
        { "GetAllObjects", Compat.GetAllObjects },
        { "GetGamePool", Compat.GetGamePool },
        { "DoesPlayerExist", Compat.DoesPlayerExist },
        { "GetPlayerTimeOnline", Compat.GetPlayerTimeOnline },
        { "GetIsVehicleEngineRunning", Compat.GetIsVehicleEngineRunningServer },
        { "GetVehiclePedIsIn", Compat.GetVehiclePedIsInServer },
        { "GetPedInVehicleSeat", Compat.GetPedInVehicleSeatServer },
        { "IsPedAPlayer", Compat.IsPedAPlayer },
        { "GetEntityHealth", Compat.GetEntityHealthServer },
        { "SetEntityHealth", Compat.SetEntityHealthServer },
        { "GetEntityRotation", Compat.GetEntityRotationServer },
        { "EnsureEntityStateBag", function() end },
        { "ExecuteCommand", Compat.ExecuteCommand },
        { "GetPlayerPing", function() return 0 end },
        { "GetPlayerEndpoint", Compat.GetPlayerEndpoint },
        { "GetPlayerToken", Compat.UnsupportedStub("GetPlayerToken", nil) },
        { "GetNumPlayerTokens", function() return 0 end },
        { "SetRoutingBucketPopulationEnabled", Compat.UnsupportedStub("SetRoutingBucketPopulationEnabled", nil, "population is set per server in server.toml [world]") },
        { "SetRoutingBucketEntityLockdownMode", Compat.UnsupportedStub("SetRoutingBucketEntityLockdownMode", nil, "clients cannot create networked entities here") },
        { "LoadResourceFile", Compat.UnsupportedStub("LoadResourceFile", nil, "ship data as Lua tables in shared scripts, or use KVP / DbQuery") },
        { "SaveResourceFile", Compat.UnsupportedStub("SaveResourceFile", false, "use SetResourceKvp or DbExecute") },
    }
    for i = 1, #fivemNatives do
        if installIfMissing(fivemNatives[i][1], fivemNatives[i][2]) then
            added[#added + 1] = fivemNatives[i][1]
        end
    end
    -- FiveM's GetPlayers() returns strings; only fill it when the host has no native.
    if installIfMissing("GetPlayers", Compat.GetPlayersAsStrings) then
        added[#added + 1] = "GetPlayers"
    end
    -- Dual-signature wrappers: keep the native form working, add the FiveM form.
    if type(nativeHttp) == "function" and PerformHttpRequest == nativeHttp then
        PerformHttpRequest = Compat.PerformHttpRequest
        added[#added + 1] = "PerformHttpRequest"
    end
    if type(SetEntityRoutingBucket) == "function" and rawget(_G, "__compat_routing_wrapped") == nil then
        rawset(_G, "__compat_routing_wrapped", true)
        local native = SetEntityRoutingBucket
        SetEntityRoutingBucket = function(entity, bucket)
            local nid = math.tointeger(tonumber(entity))
            if nid and isOnlinePlayer(nid) and type(SetPlayerRoutingBucket) == "function" then
                return SetPlayerRoutingBucket(nid, bucket)
            end
            if nid then
                entityBuckets[nid] = math.tointeger(tonumber(bucket)) or 0
            end
            return native(entity, bucket)
        end
        added[#added + 1] = "SetEntityRoutingBucket"
    end
    if installIfMissing("GetPlayers", Compat.GetPlayers) then
        added[#added + 1] = "GetPlayers"
    end
    if installIfMissing("GetPlayerIdentifiers", Compat.GetPlayerIdentifiers) then
        added[#added + 1] = "GetPlayerIdentifiers"
    end
    -- The host's own list has `cta:` only; FiveM scripts loop it looking for `license:`. Wrap the
    -- natives so the list, its count and the indexed getter agree and include the license forms.
    if nativeGetPlayerIdentifiers ~= nil and GetPlayerIdentifiers == nativeGetPlayerIdentifiers then
        GetPlayerIdentifiers = Compat.GetPlayerIdentifiers
        added[#added + 1] = "GetPlayerIdentifiers"
        if type(GetNumPlayerIdentifiers) == "function" then
            GetNumPlayerIdentifiers = Compat.GetNumPlayerIdentifiers
        end
        if nativeGetPlayerIdentifier ~= nil and GetPlayerIdentifier == nativeGetPlayerIdentifier then
            GetPlayerIdentifier = function(src, index)
                if index == nil then
                    return nativeGetPlayerIdentifier(src)
                end
                local idx = math.tointeger(tonumber(index))
                if idx == nil or idx < 0 then
                    return nil
                end
                return Compat.GetPlayerIdentifiers(src)[idx + 1]
            end
        end
    end
    if installIfMissing("IsAceAllowed", Compat.IsAceAllowed) then
        added[#added + 1] = "IsAceAllowed"
    end
    if installIfMissing("SetConvar", Compat.SetConvar) then
        added[#added + 1] = "SetConvar"
    end
    if installIfMissing("SetConvarReplicated", Compat.SetConvarReplicated) then
        added[#added + 1] = "SetConvarReplicated"
    end
    if installIfMissing("SetConvarServerInfo", Compat.SetConvarServerInfo) then
        added[#added + 1] = "SetConvarServerInfo"
    end
    if installIfMissing("SetEntityOrphanMode", Compat.SetEntityOrphanMode) then
        added[#added + 1] = "SetEntityOrphanMode"
    end
    if installIfMissing("SetGameType", Compat.SetGameType) then
        added[#added + 1] = "SetGameType"
    end
    if installIfMissing("SetMapName", Compat.SetMapName) then
        added[#added + 1] = "SetMapName"
    end
    return added
end)

-- Cross-resource exports
if type(exports) == "function" or type(exports) == "table" then
    exports("GetPlayers", Compat.GetPlayers)
    exports("GetPlayerIdentifier", Compat.GetPlayerIdentifier)
    exports("GetPlayerIdentifiers", Compat.GetPlayerIdentifiers)
    -- Any server compat function by name, errors caught, for the resource's own tests.
    exports("TryCompat", function(name, ...)
        local fn = Compat[name]
        if type(fn) ~= "function" then
            return { ok = false, err = "no compat function " .. tostring(name) }
        end
        local ok, res = pcall(fn, ...)
        if not ok then
            return { ok = false, err = tostring(res) }
        end
        return { ok = true, value = res }
    end)
    exports("IsAceAllowed", Compat.IsAceAllowed)
    exports("ClientAppearanceAllowed", Compat.ClientAppearanceAllowed)
    exports("SetEntityOrphanMode", Compat.SetEntityOrphanMode)
    exports("SetGameType", Compat.SetGameType)
    exports("SetMapName", Compat.SetMapName)
    exports("OnPlayerConnecting", Compat.OnPlayerConnecting)
    exports("SafeExport", Compat.SafeExport)
    exports("SelfTest", Compat.SelfTest)
    exports("RegisterDataVehicles", Compat.RegisterDataVehicles)
    exports("GetDataVehicles", Compat.GetDataVehicles)
    exports("FindDataVehicle", Compat.FindDataVehicle)
    exports("GetVehicleNumberPlateText", Compat.GetVehicleNumberPlateTextServer)
    exports("SetVehicleNumberPlateText", Compat.SetVehicleNumberPlateTextServer)
    exports("SetVehicleDirtLevel", Compat.SetVehicleDirtLevelServer)
    exports("GetGamePool", Compat.GetGamePool)
    exports("DoesPlayerExist", Compat.DoesPlayerExist)
    exports("GetPlayerTimeOnline", Compat.GetPlayerTimeOnline)
    exports("GiveWeaponToPed", Compat.GiveWeaponToPedServer)
    exports("RemoveWeaponFromPed", Compat.RemoveWeaponFromPedServer)
end
