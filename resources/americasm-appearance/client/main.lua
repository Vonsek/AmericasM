-- Shop browser page and the illenium-appearance / fivem-appearance client exports.

local RESOURCE = GetCurrentResourceName()
local open = nil -- the session the page shows
local customizeCb = nil -- startPlayerCustomization callback waiting for the page to close
local warned = {}

local function notify(text, kind)
    if type(lib) == "table" and type(lib.notify) == "function" then
        lib.notify({ title = "Appearance", description = tostring(text), type = kind or "inform" })
    end
end

local function localId()
    return type(GetLocalPlayerServerId) == "function" and GetLocalPlayerServerId() or nil
end

-- FiveM scripts pass a ped; here the local ped is the local server id (PlayerPedId()).
local function playerOfPed(ped)
    local n = Appearance.toInt(ped)
    if n == nil or n == -1 or n == 0 then
        return localId()
    end
    return n
end

local function isLocal(ped)
    local n = Appearance.toInt(ped)
    return n == nil or n == -1 or n == 0 or n == localId()
end

local function lookOf(ped)
    local pid = playerOfPed(ped)
    if pid == nil or type(GetPlayerAppearance) ~= "function" then
        return nil
    end
    local look = GetPlayerAppearance(pid)
    return type(look) == "table" and look or nil
end

local function unsupported(name, why)
    if not warned[name] then
        warned[name] = true
        print(("[%s] %s is not available: %s"):format(RESOURCE, name, why))
    end
end

local function closePage()
    if open == nil then
        return
    end
    open = nil
    SendNUIMessage({ action = "close" })
    SetNuiFocus(false, false)
end

RegisterNetEvent("americasm-appearance:open", function(data)
    if type(data) ~= "table" then
        return
    end
    open = data.session
    SendNUIMessage({ action = "open", data = data })
    SetNuiFocus(true, true)
end)

RegisterNetEvent("americasm-appearance:closed", function(result)
    closePage()
    result = type(result) == "table" and result or {}
    if result.ok then
        if (tonumber(result.price) or 0) > 0 then
            notify(("Paid $%d. Enjoy the new look."):format(result.price), "success")
        elseif result.changed and #result.changed > 0 then
            notify("New look saved.", "success")
        end
    elseif result.reason and result.reason ~= "Cancelled" then
        notify(result.reason, "error")
    end
    local cb = customizeCb
    customizeCb = nil
    if type(cb) == "function" then
        pcall(cb, result.ok and Appearance.toIllenium(lookOf()) or nil)
    end
end)

RegisterNetEvent("americasm-appearance:notify", function(text, kind)
    notify(text, kind)
end)

RegisterNUICallback("preview", function(change, cb)
    if open ~= nil and type(change) == "table" then
        TriggerServerEvent("americasm-appearance:preview", open, change)
    end
    cb({})
end)

RegisterNUICallback("finish", function(data, cb)
    if open ~= nil then
        TriggerServerEvent("americasm-appearance:finish", open, type(data) == "table" and data.save == true)
    end
    cb({})
end)

AddEventHandler("onResourceStop", function(name)
    if name == RESOURCE then
        closePage()
    end
end)

-- ---------------------------------------------------------------------------------------------
-- illenium-appearance / fivem-appearance client exports. Getters read the saved look of the
-- local player (or of another player by server id); setters change the local player's look
-- through the server, which allows it per its appearance_client_changes setting.

local function request(patch)
    if type(patch) ~= "table" or next(patch) == nil then
        return false
    end
    TriggerServerEvent("americasm-appearance:set", patch)
    return true
end

local function setter(name, build)
    return function(ped, ...)
        if not isLocal(ped) then
            unsupported(name .. " on another ped", "client scripts change only the local player's look")
            return false
        end
        return request(build(...))
    end
end

local api = {}

function api.getPedModel(ped)
    local look = lookOf(ped)
    return look and look.model or nil
end
function api.getPedComponents(ped)
    return Appearance.componentsOf(lookOf(ped))
end
function api.getPedProps(ped)
    return Appearance.propsOf(lookOf(ped))
end
function api.getPedHair(ped)
    return Appearance.hairOf(lookOf(ped))
end
function api.getPedHeadOverlays(ped)
    return Appearance.headOverlaysOf(lookOf(ped))
end
function api.getPedHeadBlend()
    return Appearance.headBlendOf()
end
function api.getPedFaceFeatures()
    return Appearance.faceFeaturesOf()
end
function api.getPedTattoos()
    return {}
end
function api.getPedAppearance(ped)
    return Appearance.toIllenium(lookOf(ped))
end

function api.setPlayerModel(model)
    if Appearance.bodyOf(model) == nil then
        unsupported("setPlayerModel(" .. tostring(model) .. ")", "only the Creator's player bodies (see AppearanceCatalogData.bodies)")
        return false
    end
    return request({ model = Appearance.modelKey(model) })
end
api.setPedComponent = setter("setPedComponent", function(c)
    return Appearance.fromIllenium({ components = { c } })
end)
api.setPedComponents = setter("setPedComponents", function(list)
    return Appearance.fromIllenium({ components = list })
end)
api.setPedProp = setter("setPedProp", function(p)
    return Appearance.fromIllenium({ props = { p } })
end)
api.setPedProps = setter("setPedProps", function(list)
    return Appearance.fromIllenium({ props = list })
end)
api.setPedHair = setter("setPedHair", function(hair)
    return Appearance.fromIllenium({ hair = hair })
end)
api.setPedHeadOverlays = setter("setPedHeadOverlays", function(overlays)
    return Appearance.fromIllenium({ headOverlays = overlays })
end)
function api.setPedHeadBlend()
    unsupported("setPedHeadBlend", "the game's player bodies have no head blend; faces come with the body (Male 1/2/3, Female)")
    return false
end
function api.setPedFaceFeatures()
    unsupported("setPedFaceFeatures", "the game has no face shape controls for player bodies")
    return false
end
function api.setPedEyeColor()
    unsupported("setPedEyeColor", "eye colour is not a choice yet")
    return false
end
function api.setPedTattoos()
    unsupported("setPedTattoos", "the game has no tattoos for player bodies yet")
    return false
end
function api.setPlayerAppearance(app)
    return request(Appearance.fromIllenium(app) or app)
end
function api.setPedAppearance(ped, app)
    if not isLocal(ped) then
        unsupported("setPedAppearance on another ped", "client scripts change only the local player's look")
        return false
    end
    return api.setPlayerAppearance(app)
end
function api.startPlayerCustomization(cb, config)
    if open ~= nil then
        return false
    end
    customizeCb = cb
    TriggerServerEvent("americasm-appearance:customize", type(config) == "table" and config or {})
    return true
end

exports("getPedModel", api.getPedModel)
exports("getPedComponents", api.getPedComponents)
exports("getPedProps", api.getPedProps)
exports("getPedHair", api.getPedHair)
exports("getPedHeadOverlays", api.getPedHeadOverlays)
exports("getPedHeadBlend", api.getPedHeadBlend)
exports("getPedFaceFeatures", api.getPedFaceFeatures)
exports("getPedTattoos", api.getPedTattoos)
exports("getPedAppearance", api.getPedAppearance)
exports("setPlayerModel", api.setPlayerModel)
exports("setPedComponent", api.setPedComponent)
exports("setPedComponents", api.setPedComponents)
exports("setPedProp", api.setPedProp)
exports("setPedProps", api.setPedProps)
exports("setPedHair", api.setPedHair)
exports("setPedHeadOverlays", api.setPedHeadOverlays)
exports("setPedHeadBlend", api.setPedHeadBlend)
exports("setPedFaceFeatures", api.setPedFaceFeatures)
exports("setPedEyeColor", api.setPedEyeColor)
exports("setPedTattoos", api.setPedTattoos)
exports("setPlayerAppearance", api.setPlayerAppearance)
exports("setPedAppearance", api.setPedAppearance)
exports("startPlayerCustomization", api.startPlayerCustomization)

exports("IsCreatorOpen", function()
    return open ~= nil
end)
exports("GetPlayerAppearance", function(playerId)
    return lookOf(playerId)
end)
