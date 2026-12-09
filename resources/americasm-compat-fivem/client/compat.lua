-- AmericasM V3 Opt-In Clean-Room Compatibility Adapter (Client)
-- Provides client-side state bag proxy, ped handle shim, and RPC callback helpers.

Compat.LocalPlayerState = Compat.MakeStateBagProxy("player:local")

--- Returns a clean-room ped handle for the local player (omitted or -1 -> 1)
--- or a positive integer handle for a specified player ID (0 if invalid).
function Compat.GetPlayerPed(playerId)
    if playerId == nil or playerId == -1 then
        return 1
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
    if playerId == nil or playerId == -1 or playerId == 1 then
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
    if eid == 1 then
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
        return Compat.IsEntityDead(1)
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

-- Register non-destructive client global aliases for Compat.InstallGlobals()
Compat._registerSideInstaller(function(installIfMissing)
    local added = {}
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
    exports("SafeExport", Compat.SafeExport)
end
