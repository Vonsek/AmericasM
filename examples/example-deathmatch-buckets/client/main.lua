-- Client commands for example-deathmatch-buckets.
RegisterNetEvent("example_dm:notify")
AddEventHandler("example_dm:notify", function(msg)
    if type(msg) == "string" then
        ShowNotification("[DM Arena] " .. msg)
    end
end)

RegisterCommand("dm", function(_, args)
    local sub = string.lower(args[1] or "")
    if sub == "join" then
        TriggerServerEvent("example_dm:join")
    elseif sub == "leave" then
        TriggerServerEvent("example_dm:leave")
    elseif sub == "score" or sub == "status" then
        TriggerServerEvent("example_dm:score")
    else
        ShowNotification("Usage: /dm <join|leave|score>")
    end
end, false)
