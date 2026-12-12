-- Client commands and notifications for example-freeroam.
RegisterNetEvent("example_freeroam:notify")
AddEventHandler("example_freeroam:notify", function(message)
    if type(message) == "string" then
        ShowNotification("[Freeroam] " .. message)
    end
end)

RegisterCommand("fr_tp", function(_, args)
    local target = args[1]
    if not target or target == "" then
        ShowNotification("Usage: /fr_tp <harbor|alley|lot|medical>")
        return
    end
    TriggerServerEvent("example_freeroam:requestTeleport", target)
end, false)

RegisterCommand("fr_places", function()
    local names = {}
    for key, spot in pairs(FreeroamConfig.presets) do
        names[#names + 1] = key .. " (" .. spot.label .. ")"
    end
    table.sort(names)
    ShowNotification("Freeroam presets: " .. table.concat(names, ", "))
end, false)
