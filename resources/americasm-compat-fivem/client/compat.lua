-- AmericasM V3 Opt-In Clean-Room Compatibility Adapter (Client)
-- Provides client-side state bag proxy, ped handle shim, and RPC callback helpers.

Compat.IS_SERVER = false

Compat.LocalPlayerState = Compat.MakeStateBagProxy("player:local")

--- The local player's server ID (falls back to 1 before the host reports it).
function Compat.LocalServerId()
    if type(GetLocalPlayerServerId) == "function" then
        local id = math.tointeger(tonumber(GetLocalPlayerServerId()))
        if id and id > 0 then
            return id
        end
    end
    return 1
end

--- Ped handles are player server IDs: omitted / -1 / PlayerId() -> the local player's ped,
--- any other player ID -> that player's ped (0 if invalid).
function Compat.GetPlayerPed(playerId)
    if playerId == nil or playerId == -1 then
        return Compat.LocalServerId()
    end
    local pid = tonumber(playerId)
    if not pid or pid < 0 then
        return 0
    end
    return math.floor(pid)
end

--- Returns `(x, y, z)` world coordinates using native `GetPlayerCoords`.
function Compat.GetEntityCoords(playerId)
    if type(GetPlayerCoords) ~= "function" then
        return 0.0, 0.0, 0.0
    end
    if playerId == nil or playerId == -1 or playerId == Compat.LocalServerId() then
        local x, y, z = GetPlayerCoords()
        return x or 0.0, y or 0.0, z or 0.0
    end
    local pid = tonumber(playerId)
    if not pid or pid <= 0 then
        return 0.0, 0.0, 0.0
    end
    local x, y, z = GetPlayerCoords(math.floor(pid))
    return x or 0.0, y or 0.0, z or 0.0
end

--- Thin wrapper around `TriggerServerEvent`.
function Compat.TriggerServerEvent(eventName, ...)
    if type(eventName) ~= "string" or eventName == "" or type(TriggerServerEvent) ~= "function" then
        return false
    end
    TriggerServerEvent(eventName, ...)
    return true
end

--- `TriggerLatentServerEvent(name, bytesPerSecond, ...)`: sent at once (payloads are bounded).
function Compat.TriggerLatentServerEvent(eventName, _bytesPerSecond, ...)
    return Compat.TriggerServerEvent(eventName, ...)
end

local function isLocalPed(ped)
    local n = tonumber(ped)
    return n == nil or n == -1 or n == Compat.LocalServerId()
end

--- `TaskPlayAnim(ped, dict, clip, blendIn, blendOut, duration, flag, ...)` for the local ped:
--- plays through the synced emote system, so other players see it too. Other peds are not
--- driven from client scripts here.
function Compat.TaskPlayAnim(ped, dict, clip, _blendIn, _blendOut, _duration, flag)
    if not isLocalPed(ped) then
        Compat.Unsupported("TaskPlayAnim on another ped", "only the local player's ped plays animations from client scripts")
        return false
    end
    if type(PlayEmote) ~= "function" then
        return false
    end
    return PlayEmote(dict, clip, math.tointeger(tonumber(flag)) or 1) == true
end

--- `ClearPedTasks` / `ClearPedTasksImmediately` / `StopAnimTask` for the local ped.
function Compat.ClearPedTasks(ped)
    if isLocalPed(ped) and type(StopEmote) == "function" then
        return StopEmote() == true
    end
    return false
end

-- ============================================================================
-- Player model & clothing (client)
-- ============================================================================
-- Clothing menus call these many times per change. Changes to the local player are collected
-- for a moment and sent to the server as one request; the server applies them to the saved
-- character when the server allows looks from client scripts (see amcompat_client_appearance).

local pendingLook, lookFlushQueued = nil, false

local function flushLook()
    lookFlushQueued = false
    local patch = pendingLook
    pendingLook = nil
    if patch ~= nil then
        Compat.TriggerServerEvent(Compat.APPEARANCE_EVENT, patch)
    end
end

local function queueLook(patch)
    if patch == nil then
        return false
    end
    pendingLook = pendingLook or {}
    for k, v in pairs(patch) do
        pendingLook[k] = v
    end
    if not lookFlushQueued then
        lookFlushQueued = true
        if type(SetTimeout) == "function" then
            SetTimeout(150, flushLook)
        else
            flushLook()
        end
    end
    return true
end

local function localPedOnly(name, ped)
    if isLocalPed(ped) then
        return true
    end
    Compat.Unsupported(name .. " on another ped", "client scripts change only the local player's look")
    return false
end

function Compat.SetPlayerModelClient(player, model)
    if not localPedOnly("SetPlayerModel", player) then
        return false
    end
    local value = Compat.ModelForAppearance(model)
    if value == nil then
        Compat.Unsupported("SetPlayerModel with a bare GTA V model hash",
            "pass the model name, or a GetHashKey(\"name\") result")
        return false
    end
    return queueLook({ model = value })
end

function Compat.SetPedComponentVariationClient(ped, componentId, drawableId)
    return localPedOnly("SetPedComponentVariation", ped)
        and queueLook(Compat.ComponentAppearancePatch(componentId, drawableId))
end

function Compat.SetPedHeadOverlayClient(ped, overlayId, index)
    return localPedOnly("SetPedHeadOverlay", ped)
        and queueLook(Compat.HeadOverlayAppearancePatch(overlayId, index))
end

function Compat.SetPedHairColorClient(ped, colorId)
    return localPedOnly("SetPedHairColor", ped) and queueLook(Compat.HairColorAppearancePatch(colorId))
end

-- ============================================================================
-- DrawMarker (client)
-- ============================================================================
-- FiveM draws a marker for one frame per call. Here each distinct marker becomes a world
-- marker while scripts keep drawing it, and is removed about a quarter second after they stop.

local drawnMarkers, markerGen, markerSweepStarted = {}, 0, false
-- FiveM marker types that are cylinders, circles or spheres; arrows, chevrons, cones and
-- numbers draw as a chevron.
local ringMarkerTypes = { [1] = true, [23] = true, [25] = true, [26] = true, [27] = true, [28] = true }

local function markerKind(markerType, scaleZ)
    local t = math.tointeger(tonumber(markerType)) or 1
    if ringMarkerTypes[t] then
        return (scaleZ >= 3.0) and 2 or 0
    end
    return 1
end

local function colorByte(v, default)
    local n = math.tointeger(tonumber(v)) or default
    return math.max(0, math.min(255, n))
end

local function startMarkerSweep()
    if markerSweepStarted or type(CreateThread) ~= "function" or type(Wait) ~= "function" then
        return
    end
    markerSweepStarted = true
    CreateThread(function()
        while true do
            Wait(250)
            for key, entry in pairs(drawnMarkers) do
                if entry.gen ~= markerGen then
                    if type(RemoveWorldMarker) == "function" then
                        RemoveWorldMarker(entry.handle)
                    end
                    drawnMarkers[key] = nil
                end
            end
            markerGen = markerGen + 1
        end
    end)
end

--- `DrawMarker(type, x, y, z, dirX, dirY, dirZ, rotX, rotY, rotZ, scaleX, scaleY, scaleZ,
--- r, g, b, a, ...)`. Direction, rotation, bobbing, facing and textures are not drawn.
function Compat.DrawMarker(markerType, x, y, z, _dx, _dy, _dz, _rx, _ry, _rz, sx, sy, sz, r, g, b, a)
    if type(RegisterWorldMarker) ~= "function" then
        return
    end
    x, y, z = tonumber(x), tonumber(y), tonumber(z)
    if x == nil or y == nil or z == nil then
        return
    end
    sx, sy, sz = tonumber(sx) or 1.0, tonumber(sy) or 1.0, tonumber(sz) or 1.0
    local kind = markerKind(markerType, sz)
    r, g, b, a = colorByte(r, 255), colorByte(g, 255), colorByte(b, 255), colorByte(a, 255)
    local key = string.format("%d|%.1f|%.1f|%.1f|%.1f|%.1f|%.1f|%d|%d|%d|%d", kind, x, y, z, sx, sy, sz, r, g, b, a)
    local entry = drawnMarkers[key]
    if entry == nil then
        local handle = RegisterWorldMarker({
            x = x, y = y, z = z, kind = kind, drawDist = 100.0,
            scale = { x = sx, y = sy, z = sz },
            color = { r = r, g = g, b = b, a = a },
        })
        if handle == nil or handle == 0 then
            return -- this resource already has as many markers as it may
        end
        entry = { handle = handle }
        drawnMarkers[key] = entry
        startMarkerSweep()
    end
    entry.gen = markerGen
end

--- Number of markers DrawMarker is currently showing (for tests and debugging).
function Compat.DrawnMarkerCount()
    local n = 0
    for _ in pairs(drawnMarkers) do
        n = n + 1
    end
    return n
end

-- Models and animation dictionaries stream in on demand when they are used, so the request /
-- release pair is a no-op and the "loaded" checks report ready (scripts that wait on them in a
-- loop carry on at once).
local function streamedNoop() end
local function streamedReady()
    return true
end

--- Invokes a server RPC callback asynchronously via `lib.callback.trigger` or native `TriggerServerCallback`.
function Compat.Callback.trigger(name, cb, ...)
    if type(name) ~= "string" or name == "" or type(cb) ~= "function" then
        return 0
    end
    if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.trigger) == "function" then
        return lib.callback.trigger(name, cb, ...)
    end
    if type(TriggerServerCallback) == "function" then
        return TriggerServerCallback(name, cb, ...)
    end
    return 0
end

--- Coroutine-yielding client RPC call (must run inside CreateThread/SetTimeout).
--- Returns `(ok, result)` with bounded timeout cleanup (default 10000 ms).
function Compat.Callback.await(name, timeoutMs, ...)
    if type(name) ~= "string" or name == "" then
        return false, "invalid callback name"
    end
    local timeout = tonumber(timeoutMs) or 10000
    if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.awaitWithTimeout) == "function" then
        local res, ok = lib.callback.awaitWithTimeout(name, timeout, ...)
        if ok == true then
            return true, res
        end
        return false, ok
    end
    if type(AwaitServerCallback) == "function" then
        return AwaitServerCallback(name, timeout, ...)
    end
    return false, "rpc unavailable"
end

--- Returns true if the given entity handle is dead (delegates to native `IsEntityDead` if
--- available, falling back to `GetEntityHealth` / local or entity state bag `isDead`).
function Compat.IsEntityDead(entity)
    if type(IsEntityDead) == "function" then
        return IsEntityDead(entity) == true
    end
    local eid = tonumber(entity)
    if not eid or eid <= 0 then
        return false
    end
    eid = math.floor(eid)
    if eid == Compat.LocalServerId() then
        if Compat.LocalPlayerState.isDead == true then
            return true
        end
        if type(GetPlayerHealth) == "function" then
            local hp = tonumber(GetPlayerHealth())
            if hp ~= nil and hp <= 0 then
                return true
            end
        end
    end
    local bag = Compat.EntityState(eid)
    return bag.state.isDead == true
end

--- Returns true if the given ped handle is dead or dying (FiveM `IsPedDeadOrDying` parity).
function Compat.IsPedDeadOrDying(ped, _checkMelee)
    if type(IsPedDeadOrDying) == "function" then
        return IsPedDeadOrDying(ped, _checkMelee) == true
    end
    return Compat.IsEntityDead(ped)
end

--- Returns true if the specified player (omitted or -1 = local player) is currently dead.
function Compat.IsPlayerDead(playerId)
    if type(IsPlayerDead) == "function" then
        return IsPlayerDead(playerId) == true
    end
    if playerId == nil or playerId == -1 then
        return Compat.IsEntityDead(Compat.LocalServerId())
    end
    local pid = tonumber(playerId)
    if not pid or pid <= 0 then
        return false
    end
    local pstate = Compat.PlayerState(math.floor(pid))
    if pstate.state.isDead == true then
        return true
    end
    return Compat.IsEntityDead(Compat.GetPlayerPed(pid))
end

-- ============================================================================
-- FiveM-style player & entity natives (client)
-- ============================================================================

local function knownPlayer(pid)
    if pid == Compat.LocalServerId() then
        return true
    end
    if type(GetPlayerCoords) == "function" then
        return GetPlayerCoords(pid) ~= nil
    end
    return false
end

function Compat.PlayerPedId()
    return Compat.LocalServerId()
end

--- Client player index; equal to the server ID here, so GetPlayerServerId is the identity.
function Compat.PlayerId()
    return Compat.LocalServerId()
end

function Compat.GetPlayerServerId(player)
    if player == nil or player == -1 then
        return Compat.LocalServerId()
    end
    return math.tointeger(tonumber(player)) or 0
end

function Compat.GetPlayerFromServerId(serverId)
    local pid = math.tointeger(tonumber(serverId))
    if pid and knownPlayer(pid) then
        return pid
    end
    return -1
end

--- Players this client knows about (local player first), as integers.
function Compat.GetActivePlayers()
    local out = { Compat.LocalServerId() }
    if type(GetPlayers) == "function" then
        for _, id in ipairs(GetPlayers() or {}) do
            local pid = math.tointeger(tonumber(id))
            if pid and pid ~= out[1] then
                out[#out + 1] = pid
            end
        end
    end
    return out
end

function Compat.NetworkIsPlayerActive(player)
    local pid = math.tointeger(tonumber(player))
    return pid ~= nil and knownPlayer(pid)
end

function Compat.GetPlayerNameClient(player)
    local pid = Compat.GetPlayerServerId(player)
    if type(GetStateBag) == "function" then
        local name = GetStateBag("player:" .. pid, "name")
        if type(name) == "string" and name ~= "" then
            return name
        end
    end
    return "Player " .. pid
end

--- `GetEntityCoords(ped)` as a vector3 (player peds only).
function Compat.GetEntityCoordsVec(entity)
    local x, y, z = Compat.GetEntityCoords(entity == Compat.LocalServerId() and -1 or entity)
    return Compat.vector3(x, y, z)
end

--- Heading in degrees (0..360), FiveM convention.
function Compat.GetEntityHeading(entity)
    if type(GetPlayerHeading) ~= "function" then
        return 0.0
    end
    local pid = math.tointeger(tonumber(entity))
    local rad
    if pid == nil or pid == Compat.LocalServerId() then
        rad = GetPlayerHeading()
    else
        rad = GetPlayerHeading(pid)
    end
    if type(rad) ~= "number" then
        return 0.0
    end
    return math.deg(rad) % 360.0
end

function Compat.GetEntityHealth(entity)
    if type(GetPlayerHealth) ~= "function" then
        return 0
    end
    local pid = math.tointeger(tonumber(entity))
    local hp
    if pid == nil or pid == Compat.LocalServerId() then
        hp = GetPlayerHealth()
    else
        hp = GetPlayerHealth(pid)
    end
    return math.floor(tonumber(hp) or 0)
end

function Compat.IsPedInAnyVehicle(ped, _atGetIn)
    if type(IsPlayerInVehicle) ~= "function" then
        return false
    end
    local pid = math.tointeger(tonumber(ped))
    if pid == nil or pid == Compat.LocalServerId() then
        return IsPlayerInVehicle() == true
    end
    return IsPlayerInVehicle(pid) == true
end

function Compat.DoesEntityExist(entity)
    local pid = math.tointeger(tonumber(entity))
    return pid ~= nil and pid > 0 and knownPlayer(pid)
end

-- FiveM GetGroundZFor_3dCoord(x, y, z, ignoreWater) -> found, groundZ. Backed by the host's
-- `GetGroundZAt`, which gives the topmost surface at (x, y): indoors that is the roof, so a
-- result far above z means the point is under cover. `found` is false where the world is not
-- loaded yet.
function Compat.GetGroundZFor_3dCoord(x, y, _z, _ignoreWater)
    if type(GetGroundZAt) ~= "function" then
        return false, 0.0
    end
    local gz = GetGroundZAt(tonumber(x) or 0.0, tonumber(y) or 0.0)
    if gz == nil then
        return false, 0.0
    end
    return true, gz
end

function Compat.ExecuteCommandClient(cmd)
    Compat.Unsupported("ExecuteCommand", "call the command's handler function directly, or TriggerEvent")
    return false, cmd
end

-- Register non-destructive client global aliases for Compat.InstallGlobals()
Compat._registerSideInstaller(function(installIfMissing)
    local added = {}
    local fivemNatives = {
        { "PlayerPedId", Compat.PlayerPedId },
        { "PlayerId", Compat.PlayerId },
        { "GetPlayerServerId", Compat.GetPlayerServerId },
        { "GetPlayerFromServerId", Compat.GetPlayerFromServerId },
        { "GetActivePlayers", Compat.GetActivePlayers },
        { "NetworkIsPlayerActive", Compat.NetworkIsPlayerActive },
        { "GetPlayerName", Compat.GetPlayerNameClient },
        { "GetEntityCoords", Compat.GetEntityCoordsVec },
        { "GetEntityHeading", Compat.GetEntityHeading },
        { "GetEntityHealth", Compat.GetEntityHealth },
        { "GetEntityMaxHealth", function() return 200 end },
        { "GetGroundZFor_3dCoord", Compat.GetGroundZFor_3dCoord },
        { "IsPedInAnyVehicle", Compat.IsPedInAnyVehicle },
        { "IsPedAPlayer", Compat.DoesEntityExist },
        { "DoesEntityExist", Compat.DoesEntityExist },
        { "NetworkGetPlayerIndexFromPed", function(ped) return math.tointeger(tonumber(ped)) or -1 end },
        { "ExecuteCommand", Compat.ExecuteCommandClient },
        { "TriggerLatentServerEvent", Compat.TriggerLatentServerEvent },
        { "TaskPlayAnim", Compat.TaskPlayAnim },
        { "SetPlayerModel", Compat.SetPlayerModelClient },
        { "SetPedComponentVariation", Compat.SetPedComponentVariationClient },
        { "SetPedHeadOverlay", Compat.SetPedHeadOverlayClient },
        { "SetPedHairColor", Compat.SetPedHairColorClient },
        { "DrawMarker", Compat.DrawMarker },
        { "ClearPedTasks", Compat.ClearPedTasks },
        { "ClearPedTasksImmediately", Compat.ClearPedTasks },
        { "StopAnimTask", function(ped) return Compat.ClearPedTasks(ped) end },
        { "RequestAnimDict", streamedNoop },
        { "RemoveAnimDict", streamedNoop },
        { "HasAnimDictLoaded", streamedReady },
        { "DoesAnimDictExist", streamedReady },
        { "RequestModel", streamedNoop },
        { "SetModelAsNoLongerNeeded", streamedNoop },
        { "HasModelLoaded", streamedReady },
        { "IsModelInCdimage", streamedReady },
        { "IsModelValid", streamedReady },
        { "GetDisplayNameFromVehicleModel", Compat.GetDisplayNameFromVehicleModel },
        { "AddTextEntry", Compat.AddTextEntry },
        { "GetLabelText", Compat.GetLabelText },
        { "LoadResourceFile", Compat.UnsupportedStub("LoadResourceFile", nil, "ship data as Lua tables in shared scripts") },
    }
    for i = 1, #fivemNatives do
        if installIfMissing(fivemNatives[i][1], fivemNatives[i][2]) then
            added[#added + 1] = fivemNatives[i][1]
        end
    end
    if installIfMissing("LocalPlayer", { state = Compat.LocalPlayerState }) then
        added[#added + 1] = "LocalPlayer"
    end
    if installIfMissing("GetPlayerPed", Compat.GetPlayerPed) then
        added[#added + 1] = "GetPlayerPed"
    end
    if installIfMissing("IsEntityDead", Compat.IsEntityDead) then
        added[#added + 1] = "IsEntityDead"
    end
    if installIfMissing("IsPedDeadOrDying", Compat.IsPedDeadOrDying) then
        added[#added + 1] = "IsPedDeadOrDying"
    end
    if installIfMissing("IsPlayerDead", Compat.IsPlayerDead) then
        added[#added + 1] = "IsPlayerDead"
    end
    return added
end)

-- Cross-resource exports
if type(exports) == "function" or type(exports) == "table" then
    exports("GetPlayerPed", Compat.GetPlayerPed)
    exports("IsEntityDead", Compat.IsEntityDead)
    exports("IsPedDeadOrDying", Compat.IsPedDeadOrDying)
    exports("IsPlayerDead", Compat.IsPlayerDead)
    exports("DrawMarker", Compat.DrawMarker)
    exports("DrawnMarkerCount", Compat.DrawnMarkerCount)
    exports("SafeExport", Compat.SafeExport)
    exports("SelfTest", Compat.SelfTest)
end
