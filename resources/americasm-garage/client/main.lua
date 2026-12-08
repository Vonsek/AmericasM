-- Client-side garage list cache & lock/spawn HUD notifications.

local cachedVehicles = {}

RegisterNetEvent("cta:garage:listUpdated", function(list)
    if type(list) == "table" then
        cachedVehicles = list
    end
end)

RegisterNetEvent("cta:garage:spawned", function(info)
    if type(info) == "table" and ShowNotification then
        ShowNotification("Spawned " .. tostring(info.model or "vehicle") .. " [" .. tostring(info.plate or "") .. "]")
    end
end)

RegisterNetEvent("cta:garage:stored", function(info)
    if type(info) == "table" and ShowNotification then
        ShowNotification("Stored vehicle [" .. tostring(info.plate or "") .. "]")
    end
end)

RegisterNetEvent("cta:garage:lockChanged", function(info)
    if type(info) == "table" and ShowNotification then
        local state = (info.locked == true) and "LOCKED" or "UNLOCKED"
        ShowNotification("Vehicle [" .. tostring(info.plate or "") .. "] " .. state)
    end
end)

exports("GetCachedGarageVehicles", function()
    return cachedVehicles
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-garage" then
        print("americasm-garage client controller ready")
    end
end)
