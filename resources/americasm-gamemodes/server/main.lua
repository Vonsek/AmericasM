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
    -- One mode per event: descriptions are long and an event carries at most 900 bytes.
    Kit.sendRows(pid, "gamemodes:menu", list, { inLobby = Kit.lobbyOf(pid) ~= nil }, 1)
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

-- The weapons the player owned when they entered a round (answer to the server's request).
RegisterNetEvent("gamemodes:ownedWeapons", function(list)
    local pid = pidFrom(source)
    if pid == nil or slowDown("gamemodes:owned", pid) then
        return
    end
    Kit.setOwnedWeapons(pid, list)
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


-- A race track built in Studio (or any script): becomes its own race mode `race_<id>` and joins
-- the vote. track = { label?, radius?, grid = { {x, y, z, heading}, ... }, checkpoints = { {x, y, z, label?}, ... },
-- scene? } where `scene` is a published Studio scene whose objects stand in each round's world.
exports("RegisterRaceTrack", function(id, label, track)
    if type(id) ~= "string" or not id:match("^[%w_%-]+$") or #id > 24 or type(track) ~= "table" then
        return false, "id must be 1-24 letters, digits, _ or -, and track a table"
    end
    local function point(p, needHeading)
        if type(p) ~= "table" then
            return nil
        end
        local x, y, z = tonumber(p.x), tonumber(p.y), tonumber(p.z)
        if not (x and y and z) or x ~= x or y ~= y or z ~= z or math.abs(x) > 50000 or math.abs(y) > 50000 then
            return nil
        end
        local out = { x = x, y = y, z = z, label = p.label and tostring(p.label):sub(1, 32) or nil }
        if needHeading then
            out.heading = tonumber(p.heading) or 0.0
        end
        return out
    end
    local grid, cps = {}, {}
    for i, p in ipairs(type(track.grid) == "table" and track.grid or {}) do
        grid[i] = point(p, true)
        if grid[i] == nil or i > 32 then
            return false, "bad grid point " .. i
        end
    end
    for i, p in ipairs(type(track.checkpoints) == "table" and track.checkpoints or {}) do
        cps[i] = point(p, false)
        if cps[i] == nil or i > 100 then
            return false, "bad checkpoint " .. i
        end
        cps[i].label = cps[i].label or ("Checkpoint " .. i)
    end
    if #grid < 1 or #cps < 2 then
        return false, "a race needs at least 1 grid spot and 2 checkpoints"
    end
    cps[#cps].label = "Finish"
    local trackId = "studio_" .. id
    local radius = math.max(4.0, math.min(40.0, tonumber(track.radius) or 14.0))
    local scene = type(track.scene) == "string" and track.scene:match("^[%w_%-]+$") and #track.scene <= 24 and track.scene or nil
    GameModesConfig.tracks[trackId] = {
        label = tostring(label or id):sub(1, 40),
        radius = radius,
        laps = 1,
        grid = grid,
        checkpoints = cps,
        scene = scene,
    }
    local modeId = "race_" .. id
    local thisTrack = GameModesConfig.tracks[trackId]
    local race = Modes.makeRace(modeId, tostring(label or id):sub(1, 40), trackId,
        "A race built in Studio: " .. #cps .. " checkpoints.")
    -- When the mode goes, its track goes too (unless the race was published again meanwhile).
    function race.onRemoved()
        if GameModesConfig.tracks[trackId] == thisTrack then
            GameModesConfig.tracks[trackId] = nil
        end
    end
    local ok, err = Kit.registerMode(race)
    if ok and type(GameModesConfig.playlist) == "table" and #GameModesConfig.playlist > 0 then
        local listed = false
        for _, v in ipairs(GameModesConfig.playlist) do
            listed = listed or v == modeId
        end
        if not listed then
            GameModesConfig.playlist[#GameModesConfig.playlist + 1] = modeId
        end
    end
    return ok, ok and modeId or err
end)

exports("RemoveMode", function(modeId)
    if type(modeId) ~= "string" then
        return false
    end
    return Kit.removeMode(modeId)
end)
