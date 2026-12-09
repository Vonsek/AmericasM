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
    EntityOrphanMode = {
        DeleteWhenNotRelevant = 0,
        DeleteOnOwnerDisconnect = 1,
        KeepEntity = 2,
    },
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
-- ConVars & Per-Resource Persistent KVP Shims (Shared)
-- ============================================================================

function Compat.GetConvar(key, defaultValue)
    if type(key) ~= "string" or key == "" then
        return defaultValue or ""
    end
    if type(GetConvar) == "function" then
        return GetConvar(key, defaultValue or "")
    end
    return defaultValue or ""
end

function Compat.GetConvarInt(key, defaultValue)
    local fallback = math.floor(tonumber(defaultValue) or 0)
    if type(key) ~= "string" or key == "" then
        return fallback
    end
    if type(GetConvarInt) == "function" then
        return GetConvarInt(key, fallback)
    end
    return fallback
end

function Compat.GetResourceKvpString(key)
    if type(key) ~= "string" or key == "" or type(GetResourceKvpString) ~= "function" then
        return nil
    end
    return GetResourceKvpString(key)
end

function Compat.GetResourceKvpInt(key)
    if type(key) ~= "string" or key == "" or type(GetResourceKvpInt) ~= "function" then
        return 0
    end
    return GetResourceKvpInt(key)
end

function Compat.GetResourceKvpFloat(key)
    if type(key) ~= "string" or key == "" or type(GetResourceKvpFloat) ~= "function" then
        return 0.0
    end
    return GetResourceKvpFloat(key)
end

function Compat.SetResourceKvp(key, value)
    if type(key) ~= "string" or key == "" or type(SetResourceKvp) ~= "function" then
        return false
    end
    SetResourceKvp(key, tostring(value))
    return true
end

function Compat.SetResourceKvpInt(key, value)
    if type(key) ~= "string" or key == "" or type(SetResourceKvpInt) ~= "function" then
        return false
    end
    SetResourceKvpInt(key, math.floor(tonumber(value) or 0))
    return true
end

function Compat.SetResourceKvpFloat(key, value)
    if type(key) ~= "string" or key == "" or type(SetResourceKvpFloat) ~= "function" then
        return false
    end
    SetResourceKvpFloat(key, tonumber(value) or 0.0)
    return true
end

function Compat.DeleteResourceKvp(key)
    if type(key) ~= "string" or key == "" or type(DeleteResourceKvp) ~= "function" then
        return false
    end
    return DeleteResourceKvp(key) == true
end

function Compat.StartFindKvp(prefix)
    if type(StartFindKvp) ~= "function" then
        return -1
    end
    return StartFindKvp(tostring(prefix or ""))
end

function Compat.FindKvp(handle)
    if type(FindKvp) ~= "function" then
        return nil
    end
    return FindKvp(math.floor(tonumber(handle) or -1))
end

function Compat.EndFindKvp(handle)
    if type(EndFindKvp) ~= "function" then
        return false
    end
    return EndFindKvp(math.floor(tonumber(handle) or -1)) == true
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

    local sharedGlobals = {
        { "GetConvar", Compat.GetConvar },
        { "GetConvarInt", Compat.GetConvarInt },
        { "GetResourceKvpString", Compat.GetResourceKvpString },
        { "GetResourceKvpInt", Compat.GetResourceKvpInt },
        { "GetResourceKvpFloat", Compat.GetResourceKvpFloat },
        { "SetResourceKvp", Compat.SetResourceKvp },
        { "SetResourceKvpInt", Compat.SetResourceKvpInt },
        { "SetResourceKvpFloat", Compat.SetResourceKvpFloat },
        { "DeleteResourceKvp", Compat.DeleteResourceKvp },
        { "StartFindKvp", Compat.StartFindKvp },
        { "FindKvp", Compat.FindKvp },
        { "EndFindKvp", Compat.EndFindKvp },
    }
    for i = 1, #sharedGlobals do
        local entry = sharedGlobals[i]
        if installIfMissing(entry[1], entry[2]) then
            installed[#installed + 1] = entry[1]
        end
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
