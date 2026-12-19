-- The built-in modes: race, deathmatch and team deathmatch.
-- Each one only says what is special about it; server/kit.lua runs lobbies, timers and the vote.
-- Your own mode works the same way: exports["americasm-gamemodes"]:RegisterMode({ ... }).

local cfg = GameModesConfig

------------------------------------------------------------------------------------------------
-- Race: cars on a grid, checkpoints in order, checked on the server.
------------------------------------------------------------------------------------------------

-- Fastest believable speed between two checkpoints (m/s), measured in a straight line: 70 m/s
-- is 252 km/h, more than a car averages between two checkpoints on a real road. Anything faster
-- is a teleport and does not count.
local MAX_RACE_SPEED = 70.0
local ROW_GAP = 9.0

local function gridSpot(track, i)
    local grid = track.grid
    local base = grid[(i - 1) % #grid + 1]
    local row = (i - 1) // #grid
    local h = math.rad(base.heading or 0.0)
    -- The game's forward is (-sin h, cos h); later rows line up behind the first.
    return {
        x = base.x + math.sin(h) * ROW_GAP * row,
        y = base.y - math.cos(h) * ROW_GAP * row,
        z = base.z,
        heading = base.heading or 0.0,
    }
end

local function sideOf(spot, metres)
    local h = math.rad(spot.heading or 0.0)
    return { x = spot.x + math.cos(h) * metres, y = spot.y + math.sin(h) * metres, z = spot.z, heading = spot.heading }
end

local function deleteCar(lobby, pid)
    local id = lobby.data.cars and lobby.data.cars[pid]
    if id and type(DeleteServerVehicle) == "function" then
        pcall(DeleteServerVehicle, id)
    end
    if lobby.data.cars then
        lobby.data.cars[pid] = nil
    end
end

local function giveCar(lobby, pid, spot)
    deleteCar(lobby, pid)
    if type(SpawnServerVehicle) ~= "function" then
        return
    end
    local ok, id = pcall(SpawnServerVehicle, lobby.data.car, spot.x, spot.y, spot.z + 0.3, math.rad(spot.heading or 0.0), {
        plate = "RACE" .. tostring(pid),
        locked = false,
        persist = false,
        routing_bucket = lobby.bucket,
    })
    if ok and type(id) == "number" and id > 0 then
        lobby.data.cars[pid] = id
    end
end

-- A checkpoint counts only from the driver's own race car. When the server does not know the
-- car (it blew up and is gone), the racer may go on in anything.
local function inOwnCar(lobby, pid)
    local car = lobby.data.cars and lobby.data.cars[pid]
    if car == nil or type(GetPlayerVehicle) ~= "function" or type(GetKnownVehicles) ~= "function" then
        return true
    end
    local okList, list = pcall(GetKnownVehicles)
    local known = false
    for _, id in ipairs(okList and type(list) == "table" and list or {}) do
        if id == car then
            known = true
            break
        end
    end
    if not known then
        return true
    end
    local ok, netId = pcall(GetPlayerVehicle, pid)
    return ok and netId == car
end

local function sendCheckpoint(lobby, pid)
    local track = lobby.data.track
    local idx = lobby.data.next[pid]
    local cp = track.checkpoints[idx]
    if cp == nil then
        TriggerClientEvent("gamemodes:checkpoint", pid, false)
        return
    end
    TriggerClientEvent("gamemodes:checkpoint", pid, {
        index = idx,
        total = #track.checkpoints,
        label = cp.label,
        x = cp.x,
        y = cp.y,
        z = cp.z,
        radius = track.radius,
    })
end

-- A Studio track's barriers and props: published objects stand in the open world only, so each
-- round puts its own copy up in its world and takes it down at the end.
local function showScene(lobby, sceneId)
    local ok, handle = pcall(function()
        return exports["americasm-studio"]:SpawnSceneInWorld(sceneId, lobby.bucket)
    end)
    if ok and type(handle) == "number" then
        lobby.data.sceneCopy = handle
    end
end

local function hideScene(lobby)
    local handle = lobby.data.sceneCopy
    lobby.data.sceneCopy = nil
    if handle then
        pcall(function()
            exports["americasm-studio"]:DespawnSceneInWorld(handle)
        end)
    end
end

local function raceTime(ms)
    local secs = ms / 1000
    return string.format("%d:%04.1f", math.floor(secs / 60), secs % 60)
end

-- One race mode per track: the built-in "race" and every track Studio publishes.
local function makeRace(id, label, trackId, description)
    local race = {
        id = id,
        label = label,
        description = description or "Get in the car and drive through every checkpoint. First over the line wins.",
        minPlayers = 1,
        maxPlayers = 16,
        durationSecs = 300,
        track = trackId,
        goalText = "Drive through the checkpoints",
    }

    function race.onPrepare(lobby)
        local track = cfg.tracks[race.track] or select(2, next(cfg.tracks))
        local cars = cfg.raceCars or {}
        lobby.data.track = track
        lobby.data.car = cars[math.random(math.max(1, #cars))] or "0x17E47FD641C94862"
        lobby.data.cars, lobby.data.next, lobby.data.passedAt = {}, {}, {}
        lobby.data.finished, lobby.data.grid, lobby.data.finishCount = {}, {}, 0
        if track.scene then
            showScene(lobby, track.scene)
        end
        local i = 0
        local list = {}
        for pid in pairs(lobby.players) do
            list[#list + 1] = pid
        end
        table.sort(list)
        for _, pid in ipairs(list) do
            i = i + 1
            lobby.data.grid[pid] = i
            local spot = gridSpot(track, i)
            giveCar(lobby, pid, spot)
            Kit.place(pid, sideOf(spot, 2.8))
            lobby.notes[pid] = "Grid " .. i
        end
        return true
    end

    -- Late joiners in the countdown get the next grid slot; a dead racer restarts at the last
    -- checkpoint they passed, in a fresh car.
    function race.spawnFor(lobby, pid)
        local track = lobby.data.track
        if track == nil then
            return nil
        end
        local spot
        local nextIdx = lobby.data.next[pid]
        if nextIdx and nextIdx > 1 then
            local cp = track.checkpoints[nextIdx - 1]
            local to = track.checkpoints[nextIdx] or cp
            local heading = math.deg(math.atan(-(to.x - cp.x), to.y - cp.y))
            spot = { x = cp.x, y = cp.y, z = cp.z, heading = heading }
        else
            if lobby.data.grid[pid] == nil then
                local n = 0
                for _ in pairs(lobby.data.grid) do
                    n = n + 1
                end
                lobby.data.grid[pid] = n + 1
            end
            spot = gridSpot(track, lobby.data.grid[pid])
        end
        -- After the round (results, vote) a respawn gets no car: nothing would remove it again.
        if lobby.state == "countdown" or lobby.state == "running" then
            giveCar(lobby, pid, spot)
        end
        return sideOf(spot, 2.8)
    end

    function race.onStart(lobby)
        for pid in pairs(lobby.players) do
            if lobby.data.grid[pid] then
                lobby.data.next[pid] = 1
                lobby.data.passedAt[pid] = lobby.startedAt
                lobby.notes[pid] = "0/" .. #lobby.data.track.checkpoints
                sendCheckpoint(lobby, pid)
            end
        end
    end

    function race.onTick(lobby, now)
        local track = lobby.data.track
        local total = #track.checkpoints
        local changed = false
        local racing = 0
        for pid in pairs(lobby.players) do
            local idx = lobby.data.next[pid]
            if idx and not lobby.data.finished[pid] then
                racing = racing + 1
                local cp = track.checkpoints[idx]
                local x, y, z = GetPlayerCoords(pid)
                if cp and type(x) == "number" and not lobby.dead[pid] then
                    local flat = math.sqrt((x - cp.x) ^ 2 + (y - cp.y) ^ 2)
                    if flat <= track.radius and math.abs(z - cp.z) <= 12.0 then
                        local prev = track.checkpoints[idx - 1] or gridSpot(track, lobby.data.grid[pid] or 1)
                        local length = math.sqrt((cp.x - prev.x) ^ 2 + (cp.y - prev.y) ^ 2) - track.radius
                        local minMs = math.max(0, length / MAX_RACE_SPEED * 1000)
                        if now - (lobby.data.passedAt[pid] or 0) >= minMs and inOwnCar(lobby, pid) then
                            lobby.data.passedAt[pid] = now
                            lobby.data.next[pid] = idx + 1
                            changed = true
                            if idx >= total then
                                lobby.data.finishCount = lobby.data.finishCount + 1
                                local place = lobby.data.finishCount
                                local took = now - lobby.startedAt
                                lobby.data.finished[pid] = { place = place, ms = took }
                                lobby.scores[pid] = math.max(0, 100 - place)
                                lobby.notes[pid] = raceTime(took)
                                racing = racing - 1
                                Kit.tell(pid, "Finished in place " .. place .. " (" .. raceTime(took) .. ").", "success")
                                TriggerClientEvent("gamemodes:checkpoint", pid, false)
                                if place == 1 then
                                    -- Everyone else has a minute to get home.
                                    Kit.endSoon(lobby, 60)
                                end
                            else
                                lobby.notes[pid] = idx .. "/" .. total
                                sendCheckpoint(lobby, pid)
                            end
                        end
                    end
                end
            end
        end
        if lobby.data.finishCount > 0 and racing == 0 then
            Kit.endSoon(lobby, 3)
        end
        if changed then
            Kit.push(lobby)
        end
    end

    -- Rewards go to racers who crossed the finish; any checkpoint passed counts as playing.
    function race.earned(lobby, pid)
        return lobby.data.finished ~= nil and lobby.data.finished[pid] ~= nil
    end

    function race.active(lobby, pid)
        local idx = lobby.data.next and lobby.data.next[pid]
        return (idx ~= nil and idx > 1) or race.earned(lobby, pid)
    end

    function race.rank(lobby)
        local track = lobby.data.track
        local list = {}
        for pid in pairs(lobby.players) do
            list[#list + 1] = pid
        end
        local function progress(pid)
            local f = lobby.data.finished and lobby.data.finished[pid]
            if f then
                return 1e9 - f.place
            end
            local idx = lobby.data.next and lobby.data.next[pid] or 0
            local cp = track and track.checkpoints[idx]
            local left = 0
            if cp then
                local x, y = GetPlayerCoords(pid)
                if type(x) == "number" then
                    left = math.min(9999, math.sqrt((x - cp.x) ^ 2 + (y - cp.y) ^ 2))
                end
            end
            return idx * 10000 - left
        end
        local p = {}
        for _, pid in ipairs(list) do
            p[pid] = progress(pid)
        end
        table.sort(list, function(a, b)
            if p[a] ~= p[b] then
                return p[a] > p[b]
            end
            return a < b
        end)
        return list
    end

    function race.onEnd(lobby)
        for pid in pairs(lobby.players) do
            if lobby.data.finished and not lobby.data.finished[pid] and lobby.data.next and lobby.data.next[pid] then
                lobby.notes[pid] = "Did not finish"
            end
            TriggerClientEvent("gamemodes:checkpoint", pid, false)
        end
        for pid in pairs(lobby.data.cars or {}) do
            deleteCar(lobby, pid)
        end
        hideScene(lobby)
    end

    function race.onLeave(lobby, pid)
        deleteCar(lobby, pid)
        TriggerClientEvent("gamemodes:checkpoint", pid, false)
    end

    return race
end

Modes = { makeRace = makeRace }

------------------------------------------------------------------------------------------------
-- Deathmatch: everyone for themselves.
------------------------------------------------------------------------------------------------

local arena = cfg.arenas.harbor

local deathmatch = {
    id = "deathmatch",
    label = "Deathmatch",
    description = "Everyone against everyone. First to 15 kills, or the most kills after 5 minutes.",
    minPlayers = 2,
    maxPlayers = 16,
    durationSecs = 300,
    scoreLimit = 15,
    pointsPerKill = 1,
    usesWeapons = true,
    spawns = arena.spawns,
    goalText = "First to 15 kills",
}

------------------------------------------------------------------------------------------------
-- Team deathmatch: red against blue, each team starts on its own side.
------------------------------------------------------------------------------------------------

local teamDeathmatch = {
    id = "team_deathmatch",
    label = "Team Deathmatch",
    description = "Red against blue. First team to 25 kills wins.",
    minPlayers = 2,
    maxPlayers = 24,
    durationSecs = 420,
    scoreLimit = 25,
    pointsPerKill = 1,
    usesWeapons = true,
    teams = true,
    spawns = arena.spawns,
    goalText = "First team to 25 kills",
}

function teamDeathmatch.spawnFor(lobby, pid)
    local spawns = arena.spawns
    local half = math.max(1, #spawns // 2)
    local side = {}
    for i, s in ipairs(spawns) do
        local first = i <= half
        if (lobby.teams[pid] == "red") == first then
            side[#side + 1] = s
        end
    end
    return Kit.freeSpawn(lobby, pid, #side > 0 and side or spawns)
end

function teamDeathmatch.onPrepare(lobby)
    for pid in pairs(lobby.players) do
        Kit.place(pid, teamDeathmatch.spawnFor(lobby, pid))
    end
    return true
end

Kit.registerMode(makeRace("race", "Race", "motel_sprint"))
Kit.registerMode(deathmatch)
Kit.registerMode(teamDeathmatch)
