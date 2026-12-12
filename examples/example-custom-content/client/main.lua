-- Client commands for inspecting and testing example-custom-content.
RegisterNetEvent("example_custom:notify")
AddEventHandler("example_custom:notify", function(msg)
    if type(msg) == "string" then
        ShowNotification("[Custom Content] " .. msg)
    end
end)

RegisterCommand("custom_list", function()
    local names = {}
    for _, veh in ipairs(CustomContentCatalog.vehicles) do
        names[#names + 1] = veh.id
    end
    ShowNotification(
        "Custom vehicles: " .. table.concat(names, ", ") .. " | Map props: " .. #CustomContentCatalog.mapProps
    )
end, false)

RegisterCommand("custom_props", function(_, args)
    local sub = string.lower(args[1] or "")
    if sub == "spawn" then
        TriggerServerEvent("example_custom:spawnProps")
    elseif sub == "clear" then
        TriggerServerEvent("example_custom:clearProps")
    else
        ShowNotification("Usage: /custom_props <spawn|clear>")
    end
end, false)
