RegisterNetEvent("example_nui:runAction")
AddEventHandler("example_nui:runAction", function(actionId)
    local src = source
    local message
    if actionId == "position" then
        local x, y, z = GetPlayerCoords(src)
        if x and y and z then
            message = string.format("Position %.1f, %.1f, %.1f", x, y, z)
        else
            TriggerClientEvent("example_nui:result", src, false, "Waiting for position.")
            return
        end
    elseif actionId == "player" then
        message = "Player ID " .. src
    else
        TriggerClientEvent("example_nui:result", src, false, "Unknown action.")
        return
    end
    TriggerClientEvent("example_nui:result", src, true, message)
end)
