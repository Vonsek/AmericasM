-- Shop points, blips and the store screen. Purchases are requests; the server decides.

local isOpen = false
local current = nil

local function nui(action, data)
    SendNUIMessage({ action = action, data = data })
end

local function close()
    if not isOpen then
        return
    end
    isOpen = false
    current = nil
    SetNuiFocus(false, false)
    nui("close")
end

local function open(shopId)
    if isOpen or not ASX.IsPlayerLoaded() then
        return
    end
    CreateThread(function()
        local res = lib.callback.await("asx:shops:open", shopId)
        if type(res) ~= "table" or not res.ok then
            lib.notify({ title = "Shop", description = type(res) == "table" and res.error or "This shop is closed", type = "error" })
            return
        end
        current = shopId
        isOpen = true
        nui("open", res)
        SetNuiFocus(true, true)
    end)
end

for _, shop in ipairs(ASXShopsConfig.locations) do
    if type(lib.blips) == "table" and type(lib.blips.add) == "function" then
        lib.blips.add({ x = shop.x, y = shop.y, z = shop.z, label = shop.label })
    end
    if type(lib.target) == "table" and type(lib.target.addSphereZone) == "function" then
        lib.target.addSphereZone({
            coords = { x = shop.x, y = shop.y, z = shop.z },
            radius = 2.0,
            distance = ASXShopsConfig.interactDistance,
            label = shop.label,
            drawMarker = true,
            prompt = "[E] " .. shop.label,
            markerCoords = shop.marker,
            options = {
                { name = "asx_shop_" .. shop.id, label = "Browse " .. shop.label, onSelect = function() open(shop.id) end },
            },
        })
    end
end

RegisterNUICallback("buy", function(data, cb)
    data = type(data) == "table" and data or {}
    CreateThread(function()
        local res = current and lib.callback.await("asx:shops:buy", current, data.item, data.count, data.account)
        if type(res) ~= "table" then
            res = { ok = false, error = "no answer from the server" }
        end
        nui("result", res)
        cb(res)
    end)
end)

RegisterNUICallback("close", function(_, cb)
    close()
    cb({ ok = true })
end)

RegisterNetEvent("asx:playerLogout", close)
-- Going down closes the window and hands the mouse back, as the weapon wheel does.
RegisterNetEvent("cta:death:downed", close)

AddEventHandler("onResourceStop", function(name)
    if name == GetCurrentResourceName() and isOpen then
        SetNuiFocus(false, false)
    end
end)

-- Local event used by the in-game check (asx-livecheck) to open or close this screen without key
-- presses. The server cannot send it, and every action on the screen is still checked server-side.
AddEventHandler("asx:dev:screen", function(what, arg)
    if what == "shop" then
        open(arg)
    elseif what == "close" and isOpen then
        close()
    end
end)
