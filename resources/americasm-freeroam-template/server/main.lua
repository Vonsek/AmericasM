-- Server-side sandboxed Lua 5.4 V2 freeroam template resource.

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
        if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
            lib.callback.register("americasm:freeroam:info", function(_src)
                return {
                    mode = FreeroamConfig.mode,
                    motd = FreeroamConfig.welcomeMessage,
                    weather = FreeroamConfig.defaultWeather,
                    players = GetPlayersCount(),
                }
            end)
        end
        print("americasm-freeroam-template v2 started (players=" .. tostring(GetPlayersCount()) .. ")")
    end
end)
