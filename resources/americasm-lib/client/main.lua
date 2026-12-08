-- Client-side developer toolkit: async TriggerCallback, [E] interaction zones, and toast/help wrappers.

local nextReqId = 1
local pendingCallbacks = {}
local completedResults = {}
local interactZones = {}

local function notifyClient(text)
    local msg = CtaLib.Trim(tostring(text or ""))
    if msg == "" then
        return false
    end
    if ShowNotification then
        ShowNotification(msg)
    end
    print("[Notify] " .. msg)
    return true
end

local function showHelpClient(text)
    local msg = CtaLib.Trim(tostring(text or ""))
    if msg == "" then
        return false
    end
    if ShowHelpText then
        ShowHelpText(msg)
    end
    return true
end

local function triggerCallback(name, ...)
    local key = CtaLib.Trim(name)
    if key == "" then
        return 0
    end
    local reqId = nextReqId
    nextReqId = nextReqId + 1
    local args = { ... }
    pendingCallbacks[reqId] = {
        name = key,
        createdAt = os.time(),
    }
    TriggerServerEvent("cta:lib:callbackRequest", reqId, key, args)
    return reqId
end

local function registerInteractZone(id, x, y, z, radius, prompt, eventName)
    local key = CtaLib.Trim(id)
    if key == "" then
        return false
    end
    interactZones[key] = {
        id = key,
        x = tonumber(x) or 0.0,
        y = tonumber(y) or 0.0,
        z = tonumber(z) or 0.0,
        radius = CtaLib.Clamp(radius or CtaLibConfig.defaultInteractRadius, 0.5, 50.0),
        prompt = CtaLib.Trim(prompt or "[E] Interact"),
        eventName = CtaLib.Trim(eventName or ""),
    }
    return true
end

local function findNearestZone(px, py, pz)
    local best = nil
    local bestDist = 1e9
    for _, zone in pairs(interactZones) do
        local d = CtaLib.Distance3D(px, py, pz, zone.x, zone.y, zone.z)
        if d <= zone.radius and d < bestDist then
            best = zone
            bestDist = d
        end
    end
    return best
end

RegisterKeyMapping("+cta_lib_interact", "Interact With Nearby Point", "keyboard", CtaLibConfig.defaultInteractKey)

RegisterCommand("+cta_lib_interact", function(src, args)
    if not GetPlayerCoords then
        return
    end
    local px, py, pz = GetPlayerCoords(src or 0)
    if px == nil then
        return
    end
    local zone = findNearestZone(px, py, pz)
    if zone ~= nil then
        showHelpClient(zone.prompt)
        if zone.eventName ~= "" then
            TriggerEvent(zone.eventName, zone.id)
        end
    end
end, false)

RegisterNetEvent("cta:lib:callbackResponse", function(reqId, ok, result)
    local id = tonumber(reqId) or 0
    pendingCallbacks[id] = nil
    completedResults[id] = {
        ok = (ok == true),
        result = result,
    }
end)

RegisterNetEvent("cta:lib:notify", function(text)
    notifyClient(text)
    if type(SendNUIMessage) == "function" then
        pcall(SendNUIMessage, {
            action = "notify",
            data = { description = tostring(text or ""), type = "info", duration = 4000 },
        })
    end
end)

-- Shared Flat Industrial NUI bridge for all resources importing `@americasm-lib/init.lua`
AddEventHandler("americasm:lib:nui:send", function(action, data)
    if type(SendNUIMessage) == "function" then
        pcall(SendNUIMessage, {
            action = tostring(action or ""),
            data = type(data) == "table" and data or {},
        })
    end
end)

AddEventHandler("americasm:lib:nui:focus", function(hasFocus, hasCursor, keepInput)
    if type(SetNuiFocus) == "function" then
        pcall(SetNuiFocus, hasFocus == true, hasCursor == true)
    end
    if type(SetNuiFocusKeepInput) == "function" then
        pcall(SetNuiFocusKeepInput, keepInput == true)
    end
end)

if type(RegisterNUICallback) == "function" then
    local function releaseLibFocus()
        if type(SetNuiFocus) == "function" then
            pcall(SetNuiFocus, false, false)
        end
        if type(SetNuiFocusKeepInput) == "function" then
            pcall(SetNuiFocusKeepInput, false)
        end
    end

    RegisterNUICallback("lib:contextSelect", function(data, cb)
        releaseLibFocus()
        TriggerEvent("americasm:lib:nui:reply", "contextSelect", data or {})
        if type(cb) == "function" then cb({ ok = true }) end
    end)

    RegisterNUICallback("lib:contextBack", function(data, cb)
        TriggerEvent("americasm:lib:nui:reply", "contextBack", data or {})
        if type(cb) == "function" then cb({ ok = true }) end
    end)

    RegisterNUICallback("lib:contextClose", function(data, cb)
        releaseLibFocus()
        TriggerEvent("americasm:lib:nui:reply", "contextClose", data or {})
        if type(cb) == "function" then cb({ ok = true }) end
    end)

    RegisterNUICallback("lib:progressComplete", function(data, cb)
        TriggerEvent("americasm:lib:nui:reply", "progressComplete", data or {})
        if type(cb) == "function" then cb({ ok = true }) end
    end)

    RegisterNUICallback("lib:skillCheckResult", function(data, cb)
        releaseLibFocus()
        TriggerEvent("americasm:lib:nui:reply", "skillCheckResult", data or {})
        if type(cb) == "function" then cb({ ok = true }) end
    end)

    RegisterNUICallback("lib:inputSubmit", function(data, cb)
        releaseLibFocus()
        TriggerEvent("americasm:lib:nui:reply", "inputSubmit", data or {})
        if type(cb) == "function" then cb({ ok = true }) end
    end)

    RegisterNUICallback("lib:inputCancel", function(data, cb)
        releaseLibFocus()
        TriggerEvent("americasm:lib:nui:reply", "inputCancel", data or {})
        if type(cb) == "function" then cb({ ok = true }) end
    end)

    RegisterNUICallback("lib:targetSelect", function(data, cb)
        releaseLibFocus()
        TriggerEvent("americasm:lib:nui:reply", "targetSelect", data or {})
        if type(cb) == "function" then cb({ ok = true }) end
    end)

    RegisterNUICallback("lib:targetClose", function(data, cb)
        releaseLibFocus()
        TriggerEvent("americasm:lib:nui:reply", "targetClose", data or {})
        if type(cb) == "function" then cb({ ok = true }) end
    end)
end

exports("TriggerCallback", function(name, ...)
    return triggerCallback(name, ...)
end)

exports("GetCallbackResult", function(reqId)
    return completedResults[tonumber(reqId) or 0]
end)

exports("RegisterInteractZone", function(id, x, y, z, radius, prompt, eventName)
    return registerInteractZone(id, x, y, z, radius, prompt, eventName)
end)

exports("RemoveInteractZone", function(id)
    local key = CtaLib.Trim(id)
    if interactZones[key] ~= nil then
        interactZones[key] = nil
        return true
    end
    return false
end)

exports("FindNearestZone", function(px, py, pz)
    return findNearestZone(px, py, pz)
end)

exports("Notify", function(text)
    return notifyClient(text)
end)

exports("HelpText", function(text)
    return showHelpClient(text)
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-lib" then
        print("americasm-lib client toolkit ready")
    end
end)
