-- AmericasM V3 Opt-In Clean-Room Compatibility Adapter (Shared)
-- 100% original Lua 5.4 implementation wrapping native AmericasM V2/V3 APIs.
-- Import into your resource via `[imports] shared = ["@americasm-compat-fivem/shared/compat.lua"]`
-- or call exported helpers via `exports["americasm-compat-fivem"]`.

if type(Compat) == "table" and Compat.__americasm_compat == true then
    return Compat
end

local currentResource = (type(GetCurrentResourceName) == "function" and GetCurrentResourceName()) or "unknown"

Compat = {
    __americasm_compat = true,
    version = "3.0.0",
    resource = currentResource,
    _sideInstallers = {},
}

-- ============================================================================
-- State Bag Proxies (GlobalState, Player(src).state, Entity(netId).state)
-- ============================================================================

local function readStateBag(bagName, key)
    if type(GetStateBag) == "function" then
        return GetStateBag(bagName, tostring(key))
    end
    return nil
end

local function writeStateBag(bagName, key, value, replicated)
    if type(SetStateBag) == "function" then
        local rep = true
        if replicated ~= nil then
            rep = replicated == true
        end
        SetStateBag(bagName, tostring(key), value, rep)
        return true
    end
    return false
end

--- Creates a lightweight read/write State Bag proxy for `bagName`.
--- Supports `bag[key]`, `bag[key] = value`, and `bag:set(key, value, replicated)`.
function Compat.MakeStateBagProxy(bagName)
    local name = tostring(bagName)
    local proxy = {}
    local methods = {
        set = function(_self, key, value, replicated)
            return writeStateBag(name, key, value, replicated)
        end,
        get = function(_self, key)
            return readStateBag(name, key)
        end,
        bagName = name,
    }
    return setmetatable(proxy, {
        __index = function(_tbl, key)
            if methods[key] ~= nil then
                return methods[key]
            end
            return readStateBag(name, key)
        end,
        __newindex = function(_tbl, key, value)
            writeStateBag(name, key, value, true)
        end,
    })
end

Compat.GlobalState = Compat.MakeStateBagProxy("global")

--- Returns a `{ state = <proxy> }` wrapper for `player:<src>`.
function Compat.PlayerState(src)
    local pid = tonumber(src)
    if not pid or pid < 0 then
        return { state = Compat.MakeStateBagProxy("player:0") }
    end
    return { state = Compat.MakeStateBagProxy("player:" .. tostring(math.floor(pid))) }
end

--- Returns a `{ state = <proxy> }` wrapper for `entity:<netId>`.
function Compat.EntityState(netId)
    local nid = tonumber(netId)
    if not nid or nid < 0 then
        return { state = Compat.MakeStateBagProxy("entity:0") }
    end
    return { state = Compat.MakeStateBagProxy("entity:" .. tostring(math.floor(nid))) }
end

-- ============================================================================
-- Scheduling & Commands Shims
-- ============================================================================

function Compat.RegisterCommand(commandName, handler, restricted)
    if type(commandName) ~= "string" or commandName == "" or type(handler) ~= "function" then
        return false
    end
    if type(RegisterCommand) ~= "function" then
        return false
    end
    RegisterCommand(commandName, handler, restricted == true)
    return true
end

function Compat.CreateThread(fn)
    if type(fn) ~= "function" or type(CreateThread) ~= "function" then
        return false
    end
    CreateThread(fn)
    return true
end

function Compat.Wait(ms)
    if type(Wait) ~= "function" then
        return false
    end
    Wait(math.max(0, math.floor(tonumber(ms) or 0)))
    return true
end

function Compat.SetTimeout(delayMs, fn)
    if type(fn) ~= "function" or type(SetTimeout) ~= "function" then
        return false
    end
    SetTimeout(math.max(0, math.floor(tonumber(delayMs) or 0)), fn)
    return true
end

-- ============================================================================
-- Event Helpers
-- ============================================================================

function Compat.RegisterNetEvent(eventName, handler)
    if type(eventName) ~= "string" or eventName == "" or type(RegisterNetEvent) ~= "function" then
        return false
    end
    if type(handler) == "function" then
        RegisterNetEvent(eventName, handler)
    else
        RegisterNetEvent(eventName)
    end
    return true
end

function Compat.AddEventHandler(eventName, handler)
    if type(eventName) ~= "string" or eventName == "" or type(handler) ~= "function" then
        return false
    end
    if type(AddEventHandler) ~= "function" then
        return false
    end
    AddEventHandler(eventName, handler)
    return true
end

function Compat.TriggerEvent(eventName, ...)
    if type(eventName) ~= "string" or eventName == "" or type(TriggerEvent) ~= "function" then
        return false
    end
    TriggerEvent(eventName, ...)
    return true
end

-- ============================================================================
-- Safe Cross-Resource Export Invocation
-- ============================================================================

--- Safely calls `exports[resourceName][exportName](...)` inside `pcall`.
--- Returns `(ok, resultOrErrorMessage)`.
function Compat.SafeExport(resourceName, exportName, ...)
    if type(resourceName) ~= "string" or resourceName == "" then
        return false, "invalid resource name"
    end
    if type(exportName) ~= "string" or exportName == "" then
        return false, "invalid export name"
    end
    if type(exports) ~= "table" then
        return false, "exports table unavailable"
    end

    local okRes, resProxy = pcall(function()
        return exports[resourceName]
    end)
    if not okRes or resProxy == nil then
        return false, "resource export proxy unavailable: " .. resourceName
    end

    local okFn, fn = pcall(function()
        return resProxy[exportName]
    end)
    if not okFn or type(fn) ~= "function" then
        return false, "export not found: " .. resourceName .. "." .. exportName
    end

    return pcall(fn, ...)
end

-- ============================================================================
-- Callback Namespace (populated by server/compat.lua and client/compat.lua)
-- ============================================================================

Compat.Callback = {}

-- ============================================================================
-- Opt-In Non-Destructive Global Alias Installer
-- ============================================================================

function Compat._registerSideInstaller(fn)
    if type(fn) == "function" then
        Compat._sideInstallers[#Compat._sideInstallers + 1] = fn
    end
end

local function installIfMissing(name, value)
    if _G[name] == nil and value ~= nil then
        _G[name] = value
        return true
    end
    return false
end

Compat._installIfMissing = installIfMissing

--- Installs optional ergonomic global aliases ONLY when the global slot is nil.
--- Never overwrites any existing native AmericasM binding.
function Compat.InstallGlobals()
    local installed = {}

    if installIfMissing("Citizen", {
        CreateThread = Compat.CreateThread,
        Wait = Compat.Wait,
        SetTimeout = Compat.SetTimeout,
    }) then
        installed[#installed + 1] = "Citizen"
    end

    if installIfMissing("Player", Compat.PlayerState) then
        installed[#installed + 1] = "Player"
    end

    if installIfMissing("Entity", Compat.EntityState) then
        installed[#installed + 1] = "Entity"
    end

    if installIfMissing("GlobalState", Compat.GlobalState) then
        installed[#installed + 1] = "GlobalState"
    end

    for i = 1, #Compat._sideInstallers do
        local ok, names = pcall(Compat._sideInstallers[i], installIfMissing)
        if ok and type(names) == "table" then
            for j = 1, #names do
                installed[#installed + 1] = names[j]
            end
        end
    end

    return installed
end

return Compat
