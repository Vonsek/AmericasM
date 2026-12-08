-- Client-side admin directive listener for americasm-admin.

local isFrozen = false
local lastAnnouncement = ""

RegisterNetEvent("admin:tp", function(pos)
    if type(pos) == "table" then
        print(string.format("[Admin] Teleport -> (%.1f, %.1f, %.1f)", tonumber(pos.x) or 0, tonumber(pos.y) or 0, tonumber(pos.z) or 0))
    end
end)

RegisterNetEvent("admin:freeze", function(frozen)
    isFrozen = (frozen == true)
    print("[Admin] Freeze state -> " .. tostring(isFrozen))
end)

RegisterNetEvent("admin:setTime", function(hour, minute)
    print(string.format("[Admin] Clock synced -> %02d:%02d", tonumber(hour) or 12, tonumber(minute) or 0))
end)

RegisterNetEvent("admin:setWeather", function(weather)
    print("[Admin] Weather synced -> " .. tostring(weather))
end)

RegisterNetEvent("admin:announce", function(message)
    lastAnnouncement = tostring(message or "")
    print("[ANNOUNCEMENT] " .. lastAnnouncement)
end)

exports("isPlayerFrozen", function()
    return isFrozen
end)

exports("getLastAnnouncement", function()
    return lastAnnouncement
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-admin" then
        print("americasm-admin client listener ready")
    end
end)
