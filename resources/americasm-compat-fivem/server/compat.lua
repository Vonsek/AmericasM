-- AmericasM V3 Opt-In Clean-Room Compatibility Adapter (Server)
-- Provides server-side player roster tracking, identifier/ACE helpers, and RPC callback shims.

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

if type(AddEventHandler) == "function" then
    AddEventHandler("playerJoining", function(playerId)
        trackPlayerJoin(playerId)
    end)

    AddEventHandler("playerDropped", function(playerId)
        trackPlayerDrop(playerId)
    end)
end

--- Returns a sorted list of currently tracked connected player IDs.
function Compat.GetPlayers()
    local list = {}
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

--- Returns a 1-indexed array of verified identifiers for scripts expecting a list.
function Compat.GetPlayerIdentifiers(src)
    local id = Compat.GetPlayerIdentifier(src)
    if type(id) == "string" and id ~= "" then
        return { id }
    end
    return {}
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
    TriggerClientEvent(eventName, math.floor(tonumber(target) or -1), ...)
    return true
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

-- Register non-destructive server global aliases for Compat.InstallGlobals()
Compat._registerSideInstaller(function(installIfMissing)
    local added = {}
    if installIfMissing("GetPlayers", Compat.GetPlayers) then
        added[#added + 1] = "GetPlayers"
    end
    if installIfMissing("GetPlayerIdentifiers", Compat.GetPlayerIdentifiers) then
        added[#added + 1] = "GetPlayerIdentifiers"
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
    exports("IsAceAllowed", Compat.IsAceAllowed)
    exports("SetEntityOrphanMode", Compat.SetEntityOrphanMode)
    exports("SetGameType", Compat.SetGameType)
    exports("SetMapName", Compat.SetMapName)
    exports("OnPlayerConnecting", Compat.OnPlayerConnecting)
    exports("SafeExport", Compat.SafeExport)
end
