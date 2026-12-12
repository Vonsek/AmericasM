-- Client checkpoint tracker and blip manager for example-race.
local currentCp = nil
local currentBlip = nil
local lastSubmitAt = 0

local function clearBlip()
    if currentBlip then
        RemoveBlip(currentBlip)
        currentBlip = nil
    end
end

RegisterNetEvent("example_race:notify")
AddEventHandler("example_race:notify", function(msg)
    if type(msg) == "string" then
        ShowNotification("[Race] " .. msg)
    end
end)

RegisterNetEvent("example_race:setCheckpoint")
AddEventHandler("example_race:setCheckpoint", function(cpIndex, total)
    clearBlip()
    currentCp = cpIndex
    local cp = RaceTrack.checkpoints[cpIndex]
    if cp then
        currentBlip = AddBlipForCoord(cp.x, cp.y, cp.z, cp.label .. " (" .. cpIndex .. "/" .. total .. ")")
        ShowHelpText("Drive to " .. cp.label .. " (" .. cpIndex .. "/" .. total .. ")")
    end
end)

RegisterNetEvent("example_race:clear")
AddEventHandler("example_race:clear", function()
    currentCp = nil
    clearBlip()
end)

-- Poll player position on tick while an active race checkpoint is set.
OnTick(function()
    if not currentCp then
        return
    end
    local cp = RaceTrack.checkpoints[currentCp]
    if not cp then
        return
    end
    local px, py, pz = GetPlayerCoords()
    if not px then
        return
    end
    local dist = RaceDistance3D(px, py, pz, cp.x, cp.y, cp.z)
    if dist <= RaceTrack.checkpointRadius then
        local now = os.time()
        if (now - lastSubmitAt) >= 1 then
            lastSubmitAt = now
            TriggerServerEvent("example_race:reachCheckpoint", currentCp)
        end
    end
end)

RegisterCommand("race", function(_, args)
    local sub = string.lower(args[1] or "")
    if sub == "start" then
        TriggerServerEvent("example_race:start")
    elseif sub == "cancel" or sub == "leave" then
        TriggerServerEvent("example_race:cancel")
    elseif sub == "top" then
        TriggerServerEvent("example_race:getTop")
    else
        ShowNotification("Usage: /race <start|cancel|top>")
    end
end, false)
