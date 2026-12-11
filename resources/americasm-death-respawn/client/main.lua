-- Client-side V2 downed state bleedout HUD, hospital blips, EMS distress pings & lib.progressBar CPR revive.

local localDowned = false
local lastHospital = nil
local distressBlips = {} -- [patientId] = blipHandle

local function notifyMed(msg, kind)
    if type(lib) == "table" and type(lib.notify) == "function" then
        lib.notify({ title = "Medical", description = tostring(msg), type = kind or "info" })
    elseif ShowNotification then
        ShowNotification(tostring(msg))
    end
end

local function registerHospitalBlips()
    if type(lib) ~= "table" or type(lib.blips) ~= "table" or type(lib.blips.add) ~= "function" then
        return
    end
    for i = 1, #DeathRespawnConfig.hospitals do
        local h = DeathRespawnConfig.hospitals[i]
        lib.blips.add({ x = h.x, y = h.y, z = h.z, label = h.label })
    end
end

RegisterCommand("emsrevive", function(_src, args)
    local targetId = tonumber(args and args[1])
    if not targetId or targetId <= 0 then
        notifyMed("Usage: /emsrevive <player_id>", "warn")
        return
    end
    if type(lib) == "table" and type(lib.progressBar) == "function" then
        lib.progressBar({
            duration = 3500,
            label = "Administering CPR to #" .. tostring(math.floor(targetId)) .. "...",
            canCancel = true,
            onComplete = function(completed)
                if completed then
                    TriggerServerEvent("cta:chat:say", "/revive " .. tostring(math.floor(targetId)))
                end
            end,
        })
    end
end, false)

local respawnAt = nil -- os.time() at which /respawn unlocks while downed
local shownSecsLeft = nil

local function showDownedText(text)
    if type(lib) == "table" and type(lib.showTextUI) == "function" then
        lib.showTextUI(text, { key = "EMS" })
    elseif ShowHelpText then
        ShowHelpText(text)
    end
end

-- Redraws the downed prompt only when the whole-second countdown changes.
local function refreshDownedCountdown()
    if not localDowned or respawnAt == nil then
        return
    end
    local left = math.max(0, respawnAt - os.time())
    if left == shownSecsLeft then
        return
    end
    shownSecsLeft = left
    if left > 0 then
        showDownedText(string.format(
            "Incapacitated — wait for EMS or /respawn in %d:%02d",
            math.floor(left / 60),
            left % 60
        ))
    else
        showDownedText("Incapacitated — type /respawn to go to the hospital")
    end
end

local function clearDownedCountdown()
    localDowned = false
    respawnAt = nil
    shownSecsLeft = nil
end

RegisterNetEvent("cta:death:downed", function(info)
    localDowned = true
    local secs = (type(info) == "table" and tonumber(info.respawnTimerSecs)) or DeathRespawnConfig.respawnTimerSecs
    respawnAt = os.time() + math.max(0, math.floor(tonumber(secs) or 0))
    shownSecsLeft = nil
    refreshDownedCountdown()
end)

OnTick(function(_dtMs)
    refreshDownedCountdown()
end)

RegisterNetEvent("cta:death:emsDistress", function(info)
    if type(info) ~= "table" or not info.patientId then
        return
    end
    local pid = math.floor(tonumber(info.patientId) or 0)
    if pid <= 0 then
        return
    end
    if type(lib) == "table" and type(lib.blips) == "table" and type(lib.blips.add) == "function" then
        if distressBlips[pid] ~= nil then
            pcall(function() distressBlips[pid]:remove() end)
        end
        distressBlips[pid] = lib.blips.add({
            x = info.x,
            y = info.y,
            z = info.z,
            label = "EMS Distress #" .. tostring(pid),
        })
    end
end)

RegisterNetEvent("cta:death:revived", function(_info)
    clearDownedCountdown()
    if type(lib) == "table" and type(lib.hideTextUI) == "function" then
        lib.hideTextUI()
    end
    notifyMed("You were revived by EMS.", "success")
end)

RegisterNetEvent("cta:death:respawnAt", function(hosp)
    clearDownedCountdown()
    if type(lib) == "table" and type(lib.hideTextUI) == "function" then
        lib.hideTextUI()
    end
    if type(hosp) == "table" then
        lastHospital = hosp
        notifyMed("Respawned at " .. tostring(hosp.label or "Hospital"), "info")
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
        registerHospitalBlips()
        print("americasm-death-respawn client v2 state ready (hospital blips, bleedout HUD, EMS distress)")
    end
end)
