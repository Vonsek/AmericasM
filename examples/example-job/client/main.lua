-- Client blip & command interface for example-job.
local activeBlip = nil

local function clearBlip()
    if activeBlip then
        RemoveBlip(activeBlip)
        activeBlip = nil
    end
end

RegisterNetEvent("example_job:notify")
AddEventHandler("example_job:notify", function(msg)
    if type(msg) == "string" then
        ShowNotification("[Courier] " .. msg)
    end
end)

RegisterNetEvent("example_job:assignStop")
AddEventHandler("example_job:assignStop", function(stopIdx)
    clearBlip()
    local stop = CourierConfig.stops[stopIdx]
    if stop then
        activeBlip = AddBlipForCoord(stop.x, stop.y, stop.z, "Delivery: " .. stop.label)
        ShowHelpText("Deliver package to " .. stop.label .. " and run /courier deliver.")
    end
end)

RegisterNetEvent("example_job:clearStop")
AddEventHandler("example_job:clearStop", function()
    clearBlip()
end)

RegisterCommand("courier", function(_, args)
    local sub = string.lower(args[1] or "")
    if sub == "start" then
        TriggerServerEvent("example_job:start")
    elseif sub == "deliver" then
        TriggerServerEvent("example_job:deliver")
    elseif sub == "stop" or sub == "quit" then
        TriggerServerEvent("example_job:stop")
    else
        ShowNotification("Usage: /courier <start|deliver|stop>")
    end
end, false)
