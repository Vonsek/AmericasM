-- Server-side developer toolkit: async server<->client callbacks & notification helpers.

local registeredCallbacks = {}
local callbackCount = 0

local function registerCallback(name, handler)
    local key = CtaLib.Trim(name)
    if key == "" or type(handler) ~= "function" then
        return false
    end
    if registeredCallbacks[key] == nil then
        callbackCount = callbackCount + 1
    end
    registeredCallbacks[key] = handler
    return true
end

local MAX_CALLBACK_ARGS = 16

local function invokeCallback(name, src, args)
    local key = CtaLib.Trim(name)
    local handler = registeredCallbacks[key]
    if type(handler) ~= "function" then
        return false, "unknown callback: " .. key
    end
    local argList = type(args) == "table" and args or {}
    -- `#` stops at the first nil; a call like cb(a, nil, c) must still reach the handler whole.
    local argCount = 0
    local declared = math.tointeger(tonumber(argList.n))
    if declared and declared > 0 then
        argCount = math.min(declared, MAX_CALLBACK_ARGS)
    end
    for i = MAX_CALLBACK_ARGS, argCount + 1, -1 do
        if rawget(argList, i) ~= nil then
            argCount = i
            break
        end
    end
    local ok, result = pcall(handler, src, table.unpack(argList, 1, argCount))
    if not ok then
        return false, tostring(result)
    end
    return true, result
end

-- Echoes how many arguments arrived (holes included); used by the regression tests.
registerCallback("cta:lib:argCount", function(_src, ...)
    return select("#", ...)
end)

-- Built-in server info callback so clients and tests always have a baseline health callback.
registerCallback("cta:lib:serverInfo", function(src)
    return {
        city = CtaLibConfig.cityName,
        players = GetPlayersCount(),
        caller = src,
        timestamp = os.time(),
    }
end)

RegisterNetEvent("cta:lib:callbackRequest", function(reqId, name, args)
    local src = source
    if not src or src <= 0 then
        return
    end
    local id = tonumber(reqId) or 0
    if type(lib) == "table" and type(lib.throttle) == "function" and not lib.throttle("lib:callback", src, 20, 10) then
        TriggerClientEvent("cta:lib:callbackResponse", src, id, false, "rate limited")
        return
    end
    local ok, result = invokeCallback(name, src, args)
    if not ok then
        -- Keep Lua error text (file/line) server-side; the client only gets a generic message.
        print("[americasm-lib] callback request from #" .. tostring(src) .. " failed: " .. tostring(result))
        result = "callback failed"
    end
    TriggerClientEvent("cta:lib:callbackResponse", src, id, ok, result)
end)

exports("RegisterCallback", function(name, handler)
    return registerCallback(name, handler)
end)

exports("InvokeCallback", function(name, src, args)
    local ok, result = invokeCallback(name, tonumber(src) or 0, args)
    return { ok = ok, result = result }
end)

exports("HasCallback", function(name)
    return registeredCallbacks[CtaLib.Trim(name)] ~= nil
end)

exports("GetCallbackCount", function()
    return callbackCount
end)

exports("Notify", function(target, message)
    local clean = CtaLib.Trim(tostring(message or ""))
    if clean == "" then
        return false
    end
    -- Only a literal -1 broadcasts; a missing or garbage target must not reach everyone.
    local to = math.tointeger(tonumber(target))
    if to == nil or to == 0 or to < -1 then
        print("[americasm-lib] Notify ignored: target must be a player id or -1, got " .. tostring(target))
        return false
    end
    TriggerClientEvent("cta:lib:notify", to, clean)
    return true
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-lib" then
        GlobalState.cta_lib_ready = true
        print("americasm-lib server toolkit ready (" .. tostring(callbackCount) .. " callbacks registered)")
    end
end)
