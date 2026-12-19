RegisterNetEvent("qa:send", function()
    TriggerClientEvent("qa:secure", source, "hello", "info")
end)
