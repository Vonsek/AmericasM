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

local function clearAllDrawnMarkers()
    for key, entry in pairs(drawnMarkers) do
        if type(RemoveWorldMarker) == "function" and entry and entry.handle then
            pcall(RemoveWorldMarker, entry.handle)
        end
        drawnMarkers[key] = nil
    end
end

local function startMarkerSweep()
    if markerSweepStarted or type(CreateThread) ~= "function" or type(Wait) ~= "function" then
        return
    end
    markerSweepStarted = true
    CreateThread(function()
        while next(drawnMarkers) ~= nil do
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
        markerSweepStarted = false
    end)
end

if type(AddEventHandler) == "function" then
    AddEventHandler("onResourceStop", function(resName)
        local cur = type(GetCurrentResourceName) == "function" and GetCurrentResourceName() or nil
        if resName == cur or resName == "americasm-compat-fivem" then
            clearAllDrawnMarkers()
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

-- Vehicles. A vehicle handle is its network id plus `Compat.VEHICLE_HANDLE_BASE`, so it never
-- equals a ped handle (a player server id). The client sees the vehicles players sit in.
Compat.VEHICLE_HANDLE_BASE = 0x100000

--- The network id behind a vehicle handle, or nil.
function Compat.VehicleNetId(entity)
    local h = math.tointeger(tonumber(entity))
    if h and h > Compat.VEHICLE_HANDLE_BASE then
        return h - Compat.VEHICLE_HANDLE_BASE
    end
    return nil
end

--- The host's view of a vehicle handle (`GetVehicleState`), or nil.
function Compat.VehicleState(entity)
    local net = Compat.VehicleNetId(entity)
    if not net or type(GetVehicleState) ~= "function" then
        return nil
    end
    return GetVehicleState(net)
end

local function pedPlayer(ped)
    local pid = math.tointeger(tonumber(ped))
    if pid == nil or pid == -1 then
        return Compat.LocalServerId()
    end
    return pid
end

local lastLocalVehicle = nil

function Compat.GetVehiclePedIsIn(ped, lastVehicle)
    if type(GetPlayerVehicle) ~= "function" then
        return 0
    end
    local pid = pedPlayer(ped)
    local net = math.tointeger(GetPlayerVehicle(pid)) or 0
    local isLocal = pid == Compat.LocalServerId()
    if net > 0 then
        if isLocal then
            lastLocalVehicle = net
        end
        return Compat.VEHICLE_HANDLE_BASE + net
    end
    if lastVehicle and isLocal and lastLocalVehicle then
        return Compat.VEHICLE_HANDLE_BASE + lastLocalVehicle
    end
    return 0
end

function Compat.IsPedInVehicle(ped, vehicle, _atGetIn)
    local v = math.tointeger(tonumber(vehicle))
    return v ~= nil and v ~= 0 and Compat.GetVehiclePedIsIn(ped, false) == v
end

--- Seat -1 is the driver, 0 and up the passengers (the host counts the driver as 0).
function Compat.GetPedInVehicleSeat(vehicle, seat)
    local st = Compat.VehicleState(vehicle)
    local s = math.tointeger(tonumber(seat))
    if not st or s == nil or type(st.occupants) ~= "table" then
        return 0
    end
    return math.tointeger(st.occupants[s + 1]) or 0
end

function Compat.IsVehicleSeatFree(vehicle, seat)
    return Compat.VehicleState(vehicle) ~= nil and Compat.GetPedInVehicleSeat(vehicle, seat) == 0
end

--- Metres per second. A vehicle or seated ped reads the vehicle's speed; a ped on foot reads
--- its measured movement velocity.
function Compat.GetEntitySpeed(entity)
    local st = Compat.VehicleState(entity)
    if not st then
        local veh = Compat.GetVehiclePedIsIn(entity, false)
        st = veh ~= 0 and Compat.VehicleState(veh) or nil
    end
    if st then
        return tonumber(st.speed) or 0.0
    end
    local v = Compat.GetEntityVelocity(entity)
    return math.sqrt(v.x * v.x + v.y * v.y + v.z * v.z)
end

function Compat.GetEntityModel(entity)
    local st = Compat.VehicleState(entity)
    return st and (math.tointeger(st.model) or 0) or 0
end

function Compat.IsEntityAVehicle(entity)
    return Compat.VehicleState(entity) ~= nil
end

function Compat.IsEntityAPed(entity)
    return Compat.VehicleNetId(entity) == nil and Compat.DoesEntityExist(entity)
end

-- Model hashes from GetHashKey are 32-bit; vehicles report the game's 64-bit model key.
local function vehicleModelKey(model)
    if model == nil or model == 0 then
        return nil
    end
    local name = type(model) == "string" and model or (type(Compat.NameForHash) == "function" and Compat.NameForHash(model) or nil)
    if name and type(GetModelKey) == "function" then
        return GetModelKey(name)
    end
    return math.tointeger(tonumber(model))
end

--- `GetVehicleNumberOfPassengers(vehicle)`: count of occupied non-driver seats (seat >= 1).
function Compat.GetVehicleNumberOfPassengers(vehicle)
    local st = Compat.VehicleState(vehicle)
    if not st or type(st.occupants) ~= "table" then
        return 0
    end
    local n = 0
    for seat in pairs(st.occupants) do
        local s = math.tointeger(seat)
        if s and s >= 1 then
            n = n + 1
        end
    end
    return n
end

--- `GetClosestVehicle(x, y, z, radius, modelHash, flags)`: nearest known vehicle within `radius`
--- metres matching `modelHash` (any model when nil or 0), or 0.
function Compat.GetClosestVehicle(x, y, z, radius, model, _flags)
    if type(GetKnownVehicles) ~= "function" or type(GetVehicleState) ~= "function" then
        return 0
    end
    x, y, z = tonumber(x) or 0.0, tonumber(y) or 0.0, tonumber(z) or 0.0
    local r = tonumber(radius) or 0.0
    if r < 0.0 then
        return 0
    end
    local best, bestSq = 0, r * r
    local wantKey = vehicleModelKey(model)
    for _, net in ipairs(GetKnownVehicles()) do
        local st = GetVehicleState(net)
        if type(st) == "table" then
            local m = math.tointeger(st.model) or 0
            if wantKey == nil or wantKey == 0 or m == wantKey then
                local dx = (tonumber(st.x) or 0.0) - x
                local dy = (tonumber(st.y) or 0.0) - y
                local dz = (tonumber(st.z) or 0.0) - z
                local sq = dx * dx + dy * dy + dz * dz
                if sq <= bestSq then
                    best, bestSq = Compat.VEHICLE_HANDLE_BASE + net, sq
                end
            end
        end
    end
    return best
end

function Compat.IsAnyVehicleNearPoint(x, y, z, radius)
    return Compat.GetClosestVehicle(x, y, z, radius, 0, 0) ~= 0
end

function Compat.IsVehicleModel(vehicle, model)
    local st = Compat.VehicleState(vehicle)
    local want = vehicleModelKey(model)
    return st ~= nil and want ~= nil and (math.tointeger(st.model) or 0) == want
end

--- `GetEntityType(entity)`: 1 for peds, 2 for vehicles, 0 otherwise.
function Compat.GetEntityType(entity)
    if Compat.IsEntityAVehicle(entity) then
        return 2
    end
    return Compat.IsEntityAPed(entity) and 1 or 0
end

--- Control: the local ped, or a vehicle the local player is driving.
function Compat.HasControlOf(entity)
    if Compat.IsEntityAVehicle(entity) then
        return Compat.GetPedInVehicleSeat(entity, -1) == Compat.LocalServerId()
    end
    return isLocalPed(entity)
end

-- Network IDs: a player's ped is its own network ID; vehicles use their vehicle net ID.
local function playerNetId(value)
    local id = math.tointeger(tonumber(value))
    if id and id > 0 and Compat.IsEntityAPed(id) then
        return id
    end
    return 0
end

function Compat.VehToNet(entity)
    return Compat.VehicleNetId(entity) or 0
end

function Compat.NetToVeh(netId)
    local net = math.tointeger(tonumber(netId))
    if not net or net <= 0 or type(GetVehicleState) ~= "function" or GetVehicleState(net) == nil then
        return 0
    end
    return Compat.VEHICLE_HANDLE_BASE + net
end

function Compat.NetworkGetNetworkIdFromEntity(entity)
    local vehNet = Compat.VehicleNetId(entity)
    if vehNet then
        return vehNet
    end
    return playerNetId(entity)
end

function Compat.NetworkGetEntityFromNetworkId(netId)
    local veh = Compat.NetToVeh(netId)
    if veh ~= 0 then
        return veh
    end
    return playerNetId(netId)
end

function Compat.NetworkDoesNetworkIdExist(netId)
    return Compat.NetworkGetEntityFromNetworkId(netId) ~= 0
end

--- `GetGamePool("CVehicle")` / `GetGamePool("CPed")`: known vehicles or active player peds.
function Compat.GetGamePool(pool)
    local out = {}
    if pool == "CVehicle" and type(GetKnownVehicles) == "function" then
        for _, net in ipairs(GetKnownVehicles()) do
            out[#out + 1] = Compat.VEHICLE_HANDLE_BASE + net
        end
    elseif pool == "CPed" then
        out = Compat.GetActivePlayers()
    end
    return out
end

--- `GetEntityCoords(entity)` as a vector3: player peds and the vehicles players sit in.
function Compat.GetEntityCoordsVec(entity)
    local st = Compat.VehicleState(entity)
    if st then
        return Compat.vector3(st.x or 0.0, st.y or 0.0, st.z or 0.0)
    end
    local x, y, z = Compat.GetEntityCoords(entity == Compat.LocalServerId() and -1 or entity)
    return Compat.vector3(x, y, z)
end

--- Heading in degrees (0..360), FiveM convention.
function Compat.GetEntityHeading(entity)
    local st = Compat.VehicleState(entity)
    if st then
        return math.deg(tonumber(st.heading) or 0.0) % 360.0
    end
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
    if Compat.VehicleNetId(entity) then
        return Compat.VehicleState(entity) ~= nil
    end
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

-- GTA's text commands for the notification feed and help text, as ESX's ShowNotification and
-- many scripts call them: Begin* names the text (a label, or "STRING"), AddTextComponent*
-- adds its parts, End* shows it as an AmericasM notice. GTA colour codes (~g~, ~s~, ...) are
-- dropped and ~n~ is a space.
local textCommand = { entry = "STRING", parts = {} }

local function beginTextCommand(entry)
    textCommand.entry = tostring(entry or "STRING")
    textCommand.parts = {}
end

local function addTextComponent(value)
    local parts = textCommand.parts
    if #parts < 32 and value ~= nil then
        parts[#parts + 1] = tostring(value)
    end
end

Compat.BeginTextCommand = beginTextCommand
Compat.AddTextComponent = addTextComponent

--- The text built since the last Begin*, its parts in a label's ~a~ places (or joined).
function Compat.TakeCommandText()
    local entry, parts = textCommand.entry, textCommand.parts
    textCommand.entry, textCommand.parts = "STRING", {}
    local text
    local label = Compat.TextEntries[entry]
    if label ~= nil then
        local i = 0
        text = label:gsub("~a~", function()
            i = i + 1
            return parts[i] or ""
        end)
    else
        text = table.concat(parts)
    end
    text = text:gsub("~n~", " "):gsub("~[%a_]+~", "")
    return text
end

local function showNotice(notice)
    if type(Notify) == "function" then
        Notify(notice)
    elseif type(ShowNotification) == "function" then
        ShowNotification(type(notice) == "table" and (notice.description or "") or notice)
    end
end

function Compat.EndTextCommandThefeedPostTicker()
    local text = Compat.TakeCommandText()
    if text ~= "" then
        showNotice(text)
    end
    return 0
end

--- `EndTextCommandThefeedPostMessagetext(txd, txn, flash, iconType, sender, subject)`: a
--- notice titled with the sender (the picture is not shown).
function Compat.EndTextCommandThefeedPostMessagetext(_txd, _txn, _flash, _icon, sender, subject)
    local text = Compat.TakeCommandText()
    local title = tostring(sender or "")
    if subject ~= nil and tostring(subject) ~= "" then
        title = title ~= "" and (title .. " - " .. tostring(subject)) or tostring(subject)
    end
    if text ~= "" or title ~= "" then
        showNotice({ title = title, description = text })
    end
    return 0
end

function Compat.EndTextCommandDisplayHelp()
    local text = Compat.TakeCommandText()
    if text ~= "" and type(ShowHelpText) == "function" then
        ShowHelpText(text)
    end
end

-- ============================================================================
-- Entity maths, motion and weapons (client)
-- ============================================================================
-- Ped handles are player server IDs (see GetPlayerPed). These natives answer from the
-- player's position, heading and weapon wheel; other entities give the usual "not found" values.

local function headingRad(entity)
    return math.rad(Compat.GetEntityHeading(entity))
end

--- `GetEntityForwardVector(entity)`: unit vector the ped faces (heading 0 = +Y).
function Compat.GetEntityForwardVector(entity)
    local h = headingRad(entity)
    return Compat.vector3(-math.sin(h), math.cos(h), 0.0)
end

--- `GetOffsetFromEntityInWorldCoords(entity, x, y, z)`: x to the ped's right, y ahead, z up.
function Compat.GetOffsetFromEntityInWorldCoords(entity, ox, oy, oz)
    local px, py, pz = Compat.GetEntityCoords(entity == Compat.LocalServerId() and -1 or entity)
    local h = headingRad(entity)
    local s, c = math.sin(h), math.cos(h)
    ox, oy, oz = tonumber(ox) or 0.0, tonumber(oy) or 0.0, tonumber(oz) or 0.0
    return Compat.vector3(px + ox * c - oy * s, py + ox * s + oy * c, pz + oz)
end

--- `GetEntityRotation(entity)`: peds stand upright, so pitch and roll are 0.
function Compat.GetEntityRotation(entity)
    return Compat.vector3(0.0, 0.0, Compat.GetEntityHeading(entity))
end

-- Velocity from position samples: one sample per player per game time, kept for 1 s. A jump
-- faster than any car (a teleport or respawn) restarts the measurement instead of reporting it.
local MOTION_WINDOW_MS = 1000
local MOTION_MAX_SPEED = 150.0
local motion = {}

local function now_ms()
    if type(GetGameTimer) == "function" then
        return tonumber(GetGameTimer()) or 0
    end
    return 0
end

--- One position sample at game time `t` (ms) into motion state `m` (nil to start); returns the
--- new state with its velocity `vx, vy, vz`. Pure, for tests.
function Compat.MotionStep(m, x, y, z, t)
    if m == nil then
        return { x = x, y = y, z = z, t = t, vx = 0.0, vy = 0.0, vz = 0.0 }
    end
    local dt = (t - m.t) / 1000.0
    if dt <= 0 then
        return m
    end
    local vx, vy, vz = (x - m.x) / dt, (y - m.y) / dt, (z - m.z) / dt
    if (t - m.t) > MOTION_WINDOW_MS or math.sqrt(vx * vx + vy * vy + vz * vz) > MOTION_MAX_SPEED then
        vx, vy, vz = 0.0, 0.0, 0.0
    end
    return { x = x, y = y, z = z, t = t, vx = vx, vy = vy, vz = vz }
end

function Compat.GetEntityVelocity(entity)
    local pid = math.tointeger(tonumber(entity))
    if pid == nil or pid == -1 then
        pid = Compat.LocalServerId()
    end
    if not Compat.DoesEntityExist(pid) then
        return Compat.vector3(0.0, 0.0, 0.0)
    end
    local x, y, z = Compat.GetEntityCoords(pid == Compat.LocalServerId() and -1 or pid)
    local m = Compat.MotionStep(motion[pid], x, y, z, now_ms())
    motion[pid] = m
    return Compat.vector3(m.vx, m.vy, m.vz)
end

-- Weapons: the game's own items are not GTA V weapons, so a legacy `WEAPON_*` name matches
-- any owned weapon of the same kind (WEAPON_PISTOL -> a pistol).
local LEGACY_WEAPON_GROUPS = {
    pistol = { "WEAPON_PISTOL", "WEAPON_PISTOL_MK2", "WEAPON_COMBATPISTOL", "WEAPON_APPISTOL",
        "WEAPON_HEAVYPISTOL", "WEAPON_SNSPISTOL", "WEAPON_VINTAGEPISTOL", "WEAPON_PISTOL50" },
    revolver = { "WEAPON_REVOLVER", "WEAPON_REVOLVER_MK2", "WEAPON_DOUBLEACTION" },
    smg = { "WEAPON_MICROSMG", "WEAPON_SMG", "WEAPON_SMG_MK2", "WEAPON_ASSAULTSMG", "WEAPON_COMBATPDW",
        "WEAPON_MINISMG", "WEAPON_MACHINEPISTOL" },
    rifle = { "WEAPON_ASSAULTRIFLE", "WEAPON_ASSAULTRIFLE_MK2", "WEAPON_CARBINERIFLE",
        "WEAPON_CARBINERIFLE_MK2", "WEAPON_ADVANCEDRIFLE", "WEAPON_SPECIALCARBINE", "WEAPON_BULLPUPRIFLE",
        "WEAPON_COMPACTRIFLE" },
    shotgun = { "WEAPON_PUMPSHOTGUN", "WEAPON_SAWNOFFSHOTGUN", "WEAPON_ASSAULTSHOTGUN",
        "WEAPON_BULLPUPSHOTGUN", "WEAPON_HEAVYSHOTGUN", "WEAPON_DBSHOTGUN" },
    sniper = { "WEAPON_SNIPERRIFLE", "WEAPON_HEAVYSNIPER", "WEAPON_MARKSMANRIFLE" },
    launcher = { "WEAPON_RPG", "WEAPON_GRENADELAUNCHER", "WEAPON_HOMINGLAUNCHER" },
    heavy = { "WEAPON_MINIGUN", "WEAPON_MG", "WEAPON_COMBATMG" },
    thrown = { "WEAPON_GRENADE", "WEAPON_MOLOTOV", "WEAPON_STICKYBOMB", "WEAPON_PIPEBOMB",
        "WEAPON_SMOKEGRENADE", "WEAPON_BZGAS" },
    stungun = { "WEAPON_STUNGUN" },
    melee = { "WEAPON_KNIFE", "WEAPON_BAT", "WEAPON_NIGHTSTICK", "WEAPON_CROWBAR", "WEAPON_HAMMER",
        "WEAPON_GOLFCLUB", "WEAPON_MACHETE", "WEAPON_SWITCHBLADE", "WEAPON_KNUCKLE", "WEAPON_FLASHLIGHT" },
}
local legacyWeaponGroup = {}
for group, names in pairs(LEGACY_WEAPON_GROUPS) do
    for i = 1, #names do
        legacyWeaponGroup[Compat.GetHashKey(names[i])] = group
    end
end
local WEAPON_UNARMED = Compat.GetHashKey("WEAPON_UNARMED")

local function weaponHash(value)
    if type(value) == "string" then
        return Compat.GetHashKey(value)
    end
    return math.tointeger(tonumber(value)) or 0
end

local function sameHash(a, b)
    return (a & 0xFFFFFFFF) == (b & 0xFFFFFFFF)
end

--- The owned item (a `GetOwnedWeapons` entry) that `hash` names: the game's own item hash, or a
--- legacy `WEAPON_*` name/hash matched by kind. Pure, for tests: `owned` is the wheel's list.
function Compat.FindOwnedWeapon(owned, hash)
    local h = weaponHash(hash)
    if h == 0 or type(owned) ~= "table" then
        return nil
    end
    for i = 1, #owned do
        local w = owned[i]
        if type(w) == "table" and sameHash(math.tointeger(w.hash) or 0, h) then
            return w
        end
    end
    local group = legacyWeaponGroup[h] or legacyWeaponGroup[h - 0x100000000] or legacyWeaponGroup[h + 0x100000000]
    if group then
        for i = 1, #owned do
            local w = owned[i]
            if type(w) == "table" and w.group == group then
                return w
            end
        end
    end
    return nil
end

--- `IsPedArmed` flags for a weapon group: 1 melee, 2 explosives, 4 other guns.
function Compat.WeaponGroupArmedFlags(group)
    if group == "melee" then
        return 1
    elseif group == "thrown" then
        return 2
    elseif group == nil or group == "unarmed" or group == "gadget" then
        return 0
    end
    return 4
end

local function ownedWeapons()
    if type(GetOwnedWeapons) == "function" then
        return GetOwnedWeapons() or {}
    end
    return {}
end

local function heldItem()
    if type(GetSelectedWeapon) ~= "function" then
        return 0, nil
    end
    local held = math.tointeger(tonumber(GetSelectedWeapon())) or 0
    if held == 0 then
        return 0, nil
    end
    local w = Compat.FindOwnedWeapon(ownedWeapons(), held)
    return held, w and w.group or nil
end

--- `GetSelectedPedWeapon(ped)`: the game's item hash in the local player's hands, or
--- `WEAPON_UNARMED` (also for other players, whose hands this client does not read).
function Compat.GetSelectedPedWeapon(ped)
    if not isLocalPed(ped) then
        return WEAPON_UNARMED
    end
    local held = heldItem()
    return held ~= 0 and held or WEAPON_UNARMED
end

--- `GetCurrentPedWeapon(ped)` -> armed, hash.
function Compat.GetCurrentPedWeapon(ped, _p2)
    local hash = Compat.GetSelectedPedWeapon(ped)
    return hash ~= WEAPON_UNARMED, hash
end

function Compat.IsPedArmed(ped, flags)
    if not isLocalPed(ped) then
        return false
    end
    local held, group = heldItem()
    if held == 0 then
        return false
    end
    return (Compat.WeaponGroupArmedFlags(group) & (math.tointeger(tonumber(flags)) or 7)) ~= 0
end

function Compat.HasPedGotWeapon(ped, hash, _p2)
    return isLocalPed(ped) and Compat.FindOwnedWeapon(ownedWeapons(), hash) ~= nil
end

--- `SetCurrentPedWeapon(ped, hash, equipNow)`: draws an owned weapon (legacy names match by
--- kind); `WEAPON_UNARMED` puts the hands away. Other players' peds are not ours to change.
function Compat.SetCurrentPedWeapon(ped, hash, _equipNow)
    if not isLocalPed(ped) or type(SelectWeapon) ~= "function" then
        return
    end
    local h = weaponHash(hash)
    if sameHash(h, WEAPON_UNARMED) then
        SelectWeapon(0)
        return
    end
    local w = Compat.FindOwnedWeapon(ownedWeapons(), h)
    if w then
        SelectWeapon(w.hash)
    end
end

-- The game clock as the server runs it (`GetWorldTime`); noon when the server does not control
-- the clock.
local function clockPart(index, fallback)
    if type(GetWorldTime) ~= "function" then
        return fallback
    end
    local parts = { GetWorldTime() }
    return math.tointeger(parts[index]) or fallback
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
        { "IsPedSittingInAnyVehicle", Compat.IsPedInAnyVehicle },
        { "GetVehiclePedIsIn", Compat.GetVehiclePedIsIn },
        { "GetVehiclePedIsUsing", function(ped) return Compat.GetVehiclePedIsIn(ped, false) end },
        { "IsPedInVehicle", Compat.IsPedInVehicle },
        { "IsPedSittingInVehicle", Compat.IsPedInVehicle },
        { "GetPedInVehicleSeat", Compat.GetPedInVehicleSeat },
        { "IsVehicleSeatFree", Compat.IsVehicleSeatFree },
        { "GetVehicleNumberOfPassengers", Compat.GetVehicleNumberOfPassengers },
        { "GetClosestVehicle", Compat.GetClosestVehicle },
        { "IsAnyVehicleNearPoint", Compat.IsAnyVehicleNearPoint },
        { "IsVehicleModel", Compat.IsVehicleModel },
        { "GetEntityType", Compat.GetEntityType },
        { "GetEntitySpeed", Compat.GetEntitySpeed },
        { "GetEntityModel", Compat.GetEntityModel },
        { "IsEntityAVehicle", Compat.IsEntityAVehicle },
        { "IsEntityAPed", Compat.IsEntityAPed },
        { "NetworkGetNetworkIdFromEntity", Compat.NetworkGetNetworkIdFromEntity },
        { "NetworkGetEntityFromNetworkId", Compat.NetworkGetEntityFromNetworkId },
        { "NetworkDoesNetworkIdExist", Compat.NetworkDoesNetworkIdExist },
        { "NetworkDoesEntityExistWithNetworkId", Compat.NetworkDoesNetworkIdExist },
        { "VehToNet", Compat.VehToNet },
        { "NetToVeh", Compat.NetToVeh },
        { "GetGamePool", Compat.GetGamePool },
        { "IsPedAPlayer", Compat.IsEntityAPed },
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
        { "BeginTextCommandThefeedPost", beginTextCommand },
        { "SetNotificationTextEntry", beginTextCommand },
        { "BeginTextCommandDisplayHelp", beginTextCommand },
        { "AddTextComponentSubstringPlayerName", addTextComponent },
        { "AddTextComponentString", addTextComponent },
        { "AddTextComponentSubstringKeyboardDisplay", addTextComponent },
        { "AddTextComponentSubstringWebsite", addTextComponent },
        { "AddTextComponentInteger", addTextComponent },
        { "AddTextComponentFloat", function(value, decimals)
            addTextComponent(string.format("%." .. (math.tointeger(decimals) or 2) .. "f", tonumber(value) or 0))
        end },
        { "AddTextComponentSubstringTextLabel", function(label) addTextComponent(Compat.GetLabelText(label)) end },
        { "EndTextCommandThefeedPostTicker", Compat.EndTextCommandThefeedPostTicker },
        { "DrawNotification", Compat.EndTextCommandThefeedPostTicker },
        { "EndTextCommandThefeedPostMessagetext", Compat.EndTextCommandThefeedPostMessagetext },
        { "EndTextCommandDisplayHelp", Compat.EndTextCommandDisplayHelp },
        { "ThefeedSetNextPostBackgroundColor", function() end },
        { "ThefeedRemoveItem", function() end },
        { "GetEntityForwardVector", Compat.GetEntityForwardVector },
        { "GetOffsetFromEntityInWorldCoords", Compat.GetOffsetFromEntityInWorldCoords },
        { "GetEntityRotation", Compat.GetEntityRotation },
        { "GetEntityVelocity", Compat.GetEntityVelocity },
        { "IsPedOnFoot", function(ped) return Compat.IsEntityAPed(ped) and not Compat.IsPedInAnyVehicle(ped) end },
        { "GetSelectedPedWeapon", Compat.GetSelectedPedWeapon },
        { "GetCurrentPedWeapon", Compat.GetCurrentPedWeapon },
        { "IsPedArmed", Compat.IsPedArmed },
        { "HasPedGotWeapon", Compat.HasPedGotWeapon },
        { "SetCurrentPedWeapon", Compat.SetCurrentPedWeapon },
        { "PedToNet", playerNetId },
        { "NetToPed", playerNetId },
        { "NetworkHasControlOfEntity", Compat.HasControlOf },
        { "NetworkRequestControlOfEntity", Compat.HasControlOf },
        { "GetClockHours", function() return clockPart(1, 12) end },
        { "GetClockMinutes", function() return clockPart(2, 0) end },
        { "GetClockSeconds", function() return clockPart(3, 0) end },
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
    exports("FindOwnedWeapon", Compat.FindOwnedWeapon)
    exports("WeaponGroupArmedFlags", Compat.WeaponGroupArmedFlags)
    exports("MotionStep", Compat.MotionStep)
    exports("GetEntityVelocity", Compat.GetEntityVelocity)
    exports("GetOffsetFromEntityInWorldCoords", Compat.GetOffsetFromEntityInWorldCoords)
    exports("GetEntityForwardVector", Compat.GetEntityForwardVector)
    exports("GetVehiclePedIsIn", Compat.GetVehiclePedIsIn)
    exports("GetPedInVehicleSeat", Compat.GetPedInVehicleSeat)
    exports("GetVehicleNumberOfPassengers", Compat.GetVehicleNumberOfPassengers)
    exports("GetClosestVehicle", Compat.GetClosestVehicle)
    exports("IsAnyVehicleNearPoint", Compat.IsAnyVehicleNearPoint)
    exports("IsVehicleModel", Compat.IsVehicleModel)
    exports("GetEntityType", Compat.GetEntityType)
    exports("GetGamePool", Compat.GetGamePool)
    exports("HasControlOf", Compat.HasControlOf)
    exports("SafeExport", Compat.SafeExport)
    exports("SelfTest", Compat.SelfTest)
end
