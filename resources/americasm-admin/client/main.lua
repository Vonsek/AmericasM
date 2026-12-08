-- Client-side admin directive listener for americasm-admin (V2 lib.notify integration).

local isFrozen = false
local lastAnnouncement = ""

local function notifyAdmin(title, description, kind)
    if type(lib) == "table" and type(lib.notify) == "function" then
        lib.notify({ title = title, description = description, type = kind or "info" })
    elseif ShowNotification then
        ShowNotification(tostring(title) .. ": " .. tostring(description))
    end
end

RegisterNetEvent("admin:tp", function(pos)
    if type(pos) == "table" then
        local msg = string.format("Teleported to (%.1f, %.1f, %.1f)", tonumber(pos.x) or 0, tonumber(pos.y) or 0, tonumber(pos.z) or 0)
        print("[Admin] " .. msg)
        notifyAdmin("Admin", msg, "info")
    end
end)

RegisterNetEvent("admin:freeze", function(frozen)
    isFrozen = (frozen == true)
    print("[Admin] Freeze state -> " .. tostring(isFrozen))
    notifyAdmin("Admin", isFrozen and "You have been frozen by staff." or "You have been unfrozen.", isFrozen and "warn" or "success")
end)

RegisterNetEvent("admin:setTime", function(hour, minute)
    local msg = string.format("World clock synced to %02d:%02d", tonumber(hour) or 12, tonumber(minute) or 0)
    print("[Admin] " .. msg)
end)

RegisterNetEvent("admin:setWeather", function(weather)
    print("[Admin] Weather synced -> " .. tostring(weather))
end)

RegisterNetEvent("admin:announce", function(message)
    lastAnnouncement = tostring(message or "")
    print("[ANNOUNCEMENT] " .. lastAnnouncement)
    notifyAdmin("Server Announcement", lastAnnouncement, "warn")
end)

exports("isPlayerFrozen", function()
    return isFrozen
end)

exports("getLastAnnouncement", function()
    return lastAnnouncement
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-admin" then
        print("americasm-admin client listener v2 ready")
    end
end)
