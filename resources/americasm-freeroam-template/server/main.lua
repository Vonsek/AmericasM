-- Server-side sandboxed Lua 5.4 freeroam template resource.

GlobalState.gamemode = FreeroamConfig.mode
GlobalState.motd = FreeroamConfig.welcomeMessage

RegisterNetEvent("freeroam:requestWelcome", function(playerName)
    local msg = FreeroamConfig.welcomeMessage .. " (" .. tostring(playerName or "Player") .. ")"
    TriggerClientEvent("freeroam:welcome", source, msg)
end)

exports("getWelcomeMessage", function()
    return FreeroamConfig.welcomeMessage
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-freeroam-template" then
        print("americasm-freeroam-template started (players=" .. tostring(GetPlayersCount()) .. ")")
    end
end)
