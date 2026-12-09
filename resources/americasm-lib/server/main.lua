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
    local argCount = math.min(#argList, MAX_CALLBACK_ARGS)
    local ok, result = pcall(handler, src, table.unpack(argList, 1, argCount))
    if not ok then
        return false, tostring(result)
    end
    return true, result
end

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
    TriggerClientEvent("cta:lib:notify", tonumber(target) or -1, clean)
    return true
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-lib" then
        GlobalState.cta_lib_ready = true
        print("americasm-lib server toolkit ready (" .. tostring(callbackCount) .. " callbacks registered)")
    end
end)
