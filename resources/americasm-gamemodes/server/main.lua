-- Game modes: player requests, deaths, exports and the round clock.

local function pidFrom(src)
    return GM.pid(src)
end

local function slowDown(name, pid)
    return type(lib) == "table" and type(lib.throttle) == "function" and not lib.throttle(name, pid, 4, 1)
end

local function sendMenu(pid)
    local list = {}
    for _, m in ipairs(Kit.listModes()) do
        local playing, waiting = 0, 0
        for _, lobby in pairs(Kit.lobbies()) do
            if lobby.modeId == m.id then
                for _ in pairs(lobby.players) do
                    if lobby.state == "waiting" then
                        waiting = waiting + 1
                    else
                        playing = playing + 1
                    end
                end
            end
        end
        m.playing = playing
        m.waiting = waiting
        list[#list + 1] = m
    end
    TriggerClientEvent("gamemodes:menu", pid, { modes = list, inLobby = Kit.lobbyOf(pid) ~= nil })
end

RegisterNetEvent("gamemodes:requestMenu", function()
    local pid = pidFrom(source)
    if pid == nil or slowDown("gamemodes:menu", pid) then
        return
    end
    sendMenu(pid)
end)

RegisterNetEvent("gamemodes:join", function(modeId)
    local pid = pidFrom(source)
    if pid == nil or slowDown("gamemodes:join", pid) or type(modeId) ~= "string" then
        return
    end
    local ok, err = Kit.join(pid, modeId)
    if not ok then
        Kit.tell(pid, err, "error")
    end
    sendMenu(pid)
end)

RegisterNetEvent("gamemodes:leave", function()
    local pid = pidFrom(source)
    if pid == nil or slowDown("gamemodes:leave", pid) then
        return
    end
    if Kit.leave(pid, false) then
        Kit.tell(pid, "You left the game.")
    end
end)

RegisterNetEvent("gamemodes:vote", function(modeId)
    local pid = pidFrom(source)
    if pid == nil or slowDown("gamemodes:vote", pid) or type(modeId) ~= "string" then
        return
    end
    Kit.vote(pid, modeId)
end)

-- /play race, /play deathmatch ... and /leavegame work from chat too.
RegisterCommand("play", function(src, args)
    local pid = pidFrom(src)
    if pid == nil then
        return
    end
    local want = args and args[1] and string.lower(tostring(args[1])) or ""
    if Kit.getMode(want) == nil then
        local names = {}
        for _, m in ipairs(Kit.listModes()) do
            names[#names + 1] = m.id
        end
        Kit.tell(pid, "Pick a mode: /play " .. table.concat(names, ", /play "))
        return
    end
    local ok, err = Kit.join(pid, want)
    if not ok then
        Kit.tell(pid, err, "error")
    end
end, false)

RegisterCommand("leavegame", function(src)
    local pid = pidFrom(src)
    if pid ~= nil and Kit.leave(pid, false) then
        Kit.tell(pid, "You left the game.")
    end
end, false)

-- Admins (ACE gamemodes.admin) end a round: /endround, in the lobby you are in or by lobby id.
RegisterCommand("endround", function(src, args)
    local pid = pidFrom(src)
    if src ~= 0 and (pid == nil or type(lib) ~= "table" or not lib.isAllowed(pid, "gamemodes.admin")) then
        if pid then
            Kit.tell(pid, "Only admins can end a round.", "error")
        end
        return
    end
    local id = tonumber(args and args[1]) or (pid and Kit.lobbyOf(pid))
    local lobby = id and Kit.getLobby(id)
    if lobby and Kit.endRound(lobby) then
        print("[americasm-gamemodes] round in lobby " .. tostring(id) .. " ended by " .. tostring(src))
    elseif pid then
        Kit.tell(pid, "No running round to end.", "error")
    end
end, false)

AddEventHandler("playerDied", function(playerId, killerId)
    local victim = GM.pid(playerId) or GM.pid(source)
    if victim ~= nil then
        Kit.onDied(victim, killerId)
    end
end)

AddEventHandler("playerDropped", function(playerId)
    local pid = GM.pid(playerId) or GM.pid(source)
    if pid ~= nil then
        Kit.leave(pid, true)
    end
end)

AddEventHandler("onResourceStop", function(resName)
    if resName == "americasm-gamemodes" then
        Kit.stopAll()
    end
end)

OnTick(function(dtMs)
    Kit.tick(dtMs)
end)

------------------------------------------------------------------------------------------------
-- Exports
------------------------------------------------------------------------------------------------

exports("RegisterMode", function(mode)
    return Kit.registerMode(mode)
end)

exports("AddScore", function(lobbyId, playerId, points)
    local lobby = Kit.getLobby(tonumber(lobbyId) or -1)
    local pid = GM.pid(playerId)
    if lobby == nil or pid == nil then
        return false
    end
    return Kit.addScore(lobby, pid, points)
end)

exports("EndRound", function(lobbyId)
    local lobby = Kit.getLobby(tonumber(lobbyId) or -1)
    return lobby ~= nil and Kit.endRound(lobby)
end)

exports("GetLobby", function(lobbyId)
    local lobby = Kit.getLobby(tonumber(lobbyId) or -1)
    return lobby and Kit.publicLobby(lobby) or nil
end)

exports("GetPlayerLobby", function(playerId)
    local pid = GM.pid(playerId)
    return pid and Kit.lobbyOf(pid) or nil
end)

exports("JoinMode", function(playerId, modeId)
    local pid = GM.pid(playerId)
    if pid == nil then
        return false, "invalid player id"
    end
    return Kit.join(pid, tostring(modeId))
end)

exports("LeaveLobby", function(playerId)
    local pid = GM.pid(playerId)
    return pid ~= nil and Kit.leave(pid, false)
end)

exports("ListModes", function()
    return Kit.listModes()
end)

