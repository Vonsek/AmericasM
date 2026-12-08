-- Client-side downed state overlay & hospital respawn handler.

local localDowned = false
local lastHospital = nil

RegisterNetEvent("cta:death:downed", function(info)
    localDowned = true
    local secs = (type(info) == "table" and tonumber(info.respawnTimerSecs)) or DeathRespawnConfig.respawnTimerSecs
    if ShowHelpText then
        ShowHelpText("Incapacitated - wait for EMS or type /respawn in " .. tostring(math.floor(secs)) .. "s")
    end
end)

RegisterNetEvent("cta:death:revived", function(_info)
    localDowned = false
    if ShowNotification then
        ShowNotification("You were revived by EMS.")
    end
end)

RegisterNetEvent("cta:death:respawnAt", function(hosp)
    localDowned = false
    if type(hosp) == "table" then
        lastHospital = hosp
        if ShowNotification then
            ShowNotification("Respawned at " .. tostring(hosp.label or "Hospital"))
        end
    end
end)

exports("IsLocalDowned", function()
    return localDowned
end)

exports("GetLastHospital", function()
    return lastHospital
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-death-respawn" then
        print("americasm-death-respawn client state ready")
    end
end)
