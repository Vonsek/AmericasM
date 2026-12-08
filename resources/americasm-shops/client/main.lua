-- Client-side shop interaction keybind & feedback handler for americasm-shops.

local activeShopZone = nil

local function notify(msg)
    if ShowNotification then
        ShowNotification(tostring(msg))
    end
end

RegisterKeyMapping("+cta_shop_interact", "Interact With Nearby Shop", "keyboard", "E")

RegisterCommand("+cta_shop_interact", function(src, args)
    TriggerServerEvent("cta:shops:open")
end, false)

RegisterNetEvent("cta:ui:shopZoneChanged", function(zoneId, zoneKind)
    if zoneId and zoneId ~= "" then
        notify("Entered " .. tostring(zoneKind or "shop") .. " zone (" .. tostring(zoneId) .. ") — press [E]")
    end
end)

RegisterNetEvent("cta:shops:openResult", function(res)
    if type(res) ~= "table" then
        return
    end
    if res.ok then
        activeShopZone = res
        local msg = "Opened " .. tostring(res.zone_name) .. " (" .. tostring(res.kind) .. ")"
        print("[Shops] " .. msg)
        notify(msg)
    else
        activeShopZone = nil
        local msg = "Shop access denied: " .. tostring(res.error or "not in shop zone")
        print("[Shops] " .. msg)
        notify(msg)
    end
end)

RegisterNetEvent("cta:shops:purchaseResult", function(res)
    if type(res) ~= "table" then
        return
    end
    if res.ok then
        local msg = "Purchased " .. tostring(res.label) .. " ($" .. tostring(res.price) .. ", cash left $" .. tostring(res.cash_remaining) .. ")"
        print("[Shops] " .. msg)
        notify(msg)
    else
        local msg = "Purchase rejected: " .. tostring(res.error or "denied")
        print("[Shops] " .. msg)
        notify(msg)
    end
end)

exports("getActiveShopZone", function()
    return activeShopZone
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-shops" then
        print("americasm-shops client bridge active")
    end
end)
