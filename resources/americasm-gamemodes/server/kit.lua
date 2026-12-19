-- The game mode kit: lobbies, rounds, scores, respawns, results and the vote.
-- A mode only says what is special about it (see server/modes.lua); everything else is here.
--
-- Round life: waiting -> countdown -> running -> results -> voting -> countdown ...
-- Every lobby plays in its own world (routing bucket), so freeroam players never see it.

Kit = {}

local cfg = GameModesConfig
local modes = {} -- [id] = mode table
local modeOrder = {} -- ids in the order they were added
local lobbies = {} -- [lobbyId] = lobby
local removing = {} -- [modeId] = true: out of the menu and the vote, gone when its last round ends
local playerLobby = {} -- [playerId] = lobbyId
local nowMs = 0 -- tick clock: the harness and the server both drive it through OnTick

local TEAM_NAMES = { "red", "blue" }
local TEAM_LABELS = { red = "Red", blue = "Blue" }

function Kit.now()
    return nowMs
end

local function bag(pid)
    return "player:" .. tostring(pid)
end

local function count(t)
    local n = 0
    for _ in pairs(t) do
        n = n + 1
    end
    return n
end

local function sortedPlayers(lobby)
    local list = {}
    for pid in pairs(lobby.players) do
        list[#list + 1] = pid
    end
    table.sort(list)
    return list
end

local function fullName(pid)
    if type(GetPlayerCharacterName) == "function" then
        local ok, name = pcall(GetPlayerCharacterName, pid)
        if ok and type(name) == "string" and name ~= "" then
            return name
        end
    end
    if type(GetPlayerName) == "function" then
        local ok, name = pcall(GetPlayerName, pid)
        if ok and type(name) == "string" and name ~= "" then
            return name
        end
    end
    return "Player " .. tostring(pid)
end

local function nameOf(pid)
    local n = fullName(pid)
    if #n > 24 then
        n = n:sub(1, 23) .. "."
    end
    return n
end

local function tell(pid, text, kind)
    if type(NotifyPlayer) == "function" then
        pcall(NotifyPlayer, pid, { title = "Game modes", description = text, type = kind or "inform" })
    else
        TriggerClientEvent("cta:ui:chatMessage", pid, "Game modes", text)
    end
end
Kit.tell = tell

local function fire(name, ...)
    if type(TriggerEvent) == "function" then
        pcall(TriggerEvent, name, ...)
    end
end

-- Calls an optional function a mode table carries. Errors in a mode never stop the kit.
local function hook(mode, name, ...)
    local fn = mode and mode[name]
    if type(fn) ~= "function" then
        return nil
    end
    local ok, a, b = pcall(fn, ...)
    if not ok then
        print("[americasm-gamemodes] " .. tostring(mode.id) .. "." .. name .. " failed: " .. tostring(a))
        return nil
    end
    return a, b
end

------------------------------------------------------------------------------------------------
-- Modes
------------------------------------------------------------------------------------------------

local function cleanId(v)
    if type(v) ~= "string" or #v < 1 or #v > 32 or not v:match("^[%w_%-]+$") then
        return nil
    end
    return v
end

function Kit.registerMode(def)
    if type(def) ~= "table" then
        return false, "mode must be a table"
    end
    local id = cleanId(def.id)
    if id == nil then
        return false, "mode id must be 1-32 letters, digits, _ or -"
    end
    local minP = math.floor(tonumber(def.minPlayers) or 1)
    local maxP = math.floor(tonumber(def.maxPlayers) or 16)
    if minP < 1 or maxP < minP or maxP > 64 then
        return false, "minPlayers/maxPlayers must be 1..64 with min <= max"
    end
    local mode = {}
    for k, v in pairs(def) do
        mode[k] = v
    end
    mode.id = id
    mode.label = tostring(def.label or id):sub(1, 40)
    mode.description = tostring(def.description or ""):sub(1, 160)
    mode.minPlayers = minP
    mode.maxPlayers = maxP
    mode.durationSecs = math.max(30, math.min(3600, math.floor(tonumber(def.durationSecs) or 300)))
    mode.teams = def.teams == true
    if modes[id] == nil or removing[id] then
        modeOrder[#modeOrder + 1] = id
    end
    removing[id] = nil
    modes[id] = mode
    return true
end

local function roundOf(id)
    for _, l in pairs(lobbies) do
        if l.modeId == id and (l.state == "running" or l.state == "countdown") then
            return l
        end
    end
    return nil
end

local function finishRemoval(id)
    local mode = modes[id]
    removing[id] = nil
    modes[id] = nil
    hook(mode, "onRemoved")
end

-- Modes taken away while a round of them was on go once that round is over.
local function sweepRemovals()
    for id in pairs(removing) do
        if roundOf(id) == nil then
            finishRemoval(id)
        end
    end
end

-- Takes a mode out of the menu and the vote now. Lobbies waiting for it close; a round of it
-- that is on finishes first and the mode goes when it ends. Returns true, plus "queued" then.
function Kit.removeMode(id)
    if modes[id] == nil or removing[id] then
        return modes[id] ~= nil, removing[id] and "queued" or nil
    end
    for i, v in ipairs(modeOrder) do
        if v == id then
            table.remove(modeOrder, i)
            break
        end
    end
    if type(cfg.playlist) == "table" then
        for i = #cfg.playlist, 1, -1 do
            if cfg.playlist[i] == id then
                table.remove(cfg.playlist, i)
            end
        end
    end
    local waiting = {}
    for _, l in pairs(lobbies) do
        if l.modeId == id and l.state == "waiting" then
            waiting[#waiting + 1] = l
        end
    end
    for _, l in ipairs(waiting) do
        for pid in pairs(l.players) do
            tell(pid, (modes[id].label or id) .. " was taken away. Back to the open world.")
        end
        Kit.closeLobby(l)
    end
    if roundOf(id) then
        removing[id] = true
        return true, "queued"
    end
    finishRemoval(id)
    return true
end

function Kit.getMode(id)
    if removing[id] then
        return nil
    end
    return modes[id]
end

function Kit.listModes()
    local out = {}
    for _, id in ipairs(modeOrder) do
        local m = modes[id]
        out[#out + 1] = {
            id = m.id,
            label = m.label,
            description = m.description,
            minPlayers = m.minPlayers,
            maxPlayers = m.maxPlayers,
            teams = m.teams,
        }
    end
    return out
end

-- The modes offered in a vote: the playlist (if set) in order, else every mode.
local function playlist()
    local out = {}
    if type(cfg.playlist) == "table" and #cfg.playlist > 0 then
        for _, id in ipairs(cfg.playlist) do
            if modes[id] then
                out[#out + 1] = id
            end
        end
    end
    if #out == 0 then
        for _, id in ipairs(modeOrder) do
            out[#out + 1] = id
        end
    end
    return out
end

------------------------------------------------------------------------------------------------
-- Lobby snapshots for the HUD and for other resources
------------------------------------------------------------------------------------------------

local function timeLeft(lobby)
    if lobby.stateEndsAt == nil then
        return nil
    end
    return math.max(0, math.ceil((lobby.stateEndsAt - nowMs) / 1000))
end

-- Players ranked best first. A mode can rank itself (races rank by finish and progress).
function Kit.ranking(lobby)
    local mode = modes[lobby.modeId]
    local custom = hook(mode, "rank", lobby)
    if type(custom) == "table" then
        return custom
    end
    local list = sortedPlayers(lobby)
    table.sort(list, function(a, b)
        local sa, sb = lobby.scores[a] or 0, lobby.scores[b] or 0
        if sa ~= sb then
            return sa > sb
        end
        local da, db = lobby.deaths[a] or 0, lobby.deaths[b] or 0
        if da ~= db then
            return da < db
        end
        return a < b
    end)
    if mode and mode.teams and lobby.state ~= "waiting" then
        -- The winning team's players come first.
        local best = Kit.leadingTeam(lobby)
        if best then
            local first, rest = {}, {}
            for _, pid in ipairs(list) do
                if lobby.teams[pid] == best then
                    first[#first + 1] = pid
                else
                    rest[#rest + 1] = pid
                end
            end
            for _, pid in ipairs(rest) do
                first[#first + 1] = pid
            end
            list = first
        end
    end
    return list
end

function Kit.leadingTeam(lobby)
    local best, bestScore, tie = nil, -math.huge, false
    for _, t in ipairs(TEAM_NAMES) do
        local s = lobby.teamScores[t] or 0
        if s > bestScore then
            best, bestScore, tie = t, s, false
        elseif s == bestScore then
            tie = true
        end
    end
    if tie then
        return nil
    end
    return best
end

function Kit.snapshot(lobby, forPid)
    local mode = modes[lobby.modeId]
    local board = {}
    for i, pid in ipairs(Kit.ranking(lobby)) do
        board[i] = {
            id = pid,
            name = nameOf(pid),
            score = lobby.scores[pid] or 0,
            kills = lobby.kills[pid] or 0,
            deaths = lobby.deaths[pid] or 0,
            team = lobby.teams[pid],
            note = lobby.notes[pid],
        }
    end
    local snap = {
        lobby = lobby.id,
        mode = lobby.modeId,
        label = mode and mode.label or lobby.modeId,
        state = lobby.state,
        timeLeft = timeLeft(lobby),
        players = count(lobby.players),
        minPlayers = mode and mode.minPlayers or 1,
        board = board,
        goal = mode and mode.goalText or nil,
    }
    if mode and mode.teams then
        snap.teams = {
            { id = "red", label = TEAM_LABELS.red, score = lobby.teamScores.red or 0 },
            { id = "blue", label = TEAM_LABELS.blue, score = lobby.teamScores.blue or 0 },
        }
    end
    if forPid then
        snap.me = forPid
        snap.myTeam = lobby.teams[forPid]
        snap.myNote = lobby.notes[forPid]
    end
    if lobby.state == "voting" then
        local options = {}
        for _, id in ipairs(lobby.voteOptions or {}) do
            local votes = 0
            for _, v in pairs(lobby.votes) do
                if v == id then
                    votes = votes + 1
                end
            end
            options[#options + 1] = { id = id, label = modes[id] and modes[id].label or id, votes = votes }
        end
        snap.vote = options
        snap.myVote = forPid and lobby.votes[forPid] or nil
    end
    if lobby.state == "results" or lobby.state == "voting" then
        snap.results = lobby.results
    end
    return snap
end

function Kit.publicLobby(lobby)
    local players = sortedPlayers(lobby)
    -- A list, not a table keyed by player id: sparse keys don't survive the trip between resources.
    local scores = {}
    for i, pid in ipairs(players) do
        scores[i] = {
            id = pid,
            score = lobby.scores[pid] or 0,
            kills = lobby.kills[pid] or 0,
            deaths = lobby.deaths[pid] or 0,
            team = lobby.teams[pid],
        }
    end
    return {
        id = lobby.id,
        mode = lobby.modeId,
        state = lobby.state,
        players = players,
        scores = scores,
        teamScores = { red = lobby.teamScores.red or 0, blue = lobby.teamScores.blue or 0 },
        timeLeft = timeLeft(lobby),
        bucket = lobby.bucket,
    }
end

-- One client event carries at most 900 bytes and a bigger one is dropped without a word, so
-- lists go in small parts (`Kit.sendRows`) and the client puts them back together.
local ROWS_PER_EVENT = 3
local BOARD_ROWS = 8

function Kit.sendRows(pid, event, rows, extra, per)
    per = per or ROWS_PER_EVENT
    local total = #rows
    local from = 1
    repeat
        local part = {}
        for i = from, math.min(from + per - 1, total) do
            part[#part + 1] = rows[i]
        end
        local msg = { from = from, total = total, rows = part }
        if from == 1 and extra then
            for k, v in pairs(extra) do
                msg[k] = v
            end
        end
        TriggerClientEvent(event, pid, msg)
        from = from + per
    until from > total
end

-- Sends every lobby member their HUD (state, timer, scoreboard, vote, results).
function Kit.push(lobby)
    lobby.resultsSent = lobby.resultsSent or {}
    for pid in pairs(lobby.players) do
        local snap = Kit.snapshot(lobby, pid)
        local board, vote, results = snap.board, snap.vote, snap.results
        snap.board, snap.vote, snap.results = nil, nil, nil
        TriggerClientEvent("gamemodes:hud", pid, snap)
        local top = {}
        for i = 1, math.min(BOARD_ROWS, #board) do
            local r = board[i]
            top[i] = { id = r.id, name = r.name, score = r.score, team = r.team, note = r.note }
        end
        Kit.sendRows(pid, "gamemodes:board", top)
        if vote then
            TriggerClientEvent("gamemodes:vote", pid, { options = vote, myVote = snap.myVote })
        end
        if results and lobby.resultsSent[pid] ~= lobby.round then
            lobby.resultsSent[pid] = lobby.round
            Kit.sendRows(pid, "gamemodes:results", results.players, {
                mode = results.mode,
                label = results.label,
                winnerTeam = results.winnerTeam,
            })
        end
    end
end

------------------------------------------------------------------------------------------------
-- Moving players in and out of the round world
------------------------------------------------------------------------------------------------

local loadoutHashes = {}

function Kit.giveLoadout(pid, list)
    if type(GivePlayerWeapon) ~= "function" then
        return
    end
    for _, w in ipairs(list or cfg.loadout or {}) do
        pcall(GivePlayerWeapon, pid, w.hash, w.ammo or 100)
        loadoutHashes[w.hash] = true
    end
end

-- Weapons are kept on the player's account, so taking a round's loadout back must spare the
-- ones the player already owned before the round (bought in a shop, say): `owned` is that set.
local function hashKey(h)
    h = tonumber(h)
    if h == nil or h ~= h or math.floor(h) ~= h or h < -0x80000000 or h > 0xFFFFFFFF then
        return nil
    end
    return math.floor(h) % 0x100000000
end

function Kit.takeLoadout(pid, owned)
    if type(RemovePlayerWeapon) ~= "function" then
        return
    end
    for hash in pairs(loadoutHashes) do
        if not (owned and owned[hashKey(hash)]) then
            pcall(RemovePlayerWeapon, pid, hash)
        end
    end
end

-- The weapons on the player's account right now, from the server's own list (never the
-- client's). nil when the server can't tell: the round's weapons are then taken back as before.
function Kit.ownedWeapons(pid)
    if type(GetPlayerWeapons) ~= "function" then
        return nil
    end
    local ok, list = pcall(GetPlayerWeapons, pid)
    if not ok or type(list) ~= "table" then
        return nil
    end
    local set = {}
    for _, h in ipairs(list) do
        local k = hashKey(h)
        if k then
            set[k] = true
        end
    end
    return set
end

function Kit.place(pid, p)
    if type(SetPlayerCoords) == "function" and p then
        pcall(SetPlayerCoords, pid, p.x, p.y, p.z, p.heading or 0.0)
    end
end

-- The spawn point farthest from everyone else in the round.
function Kit.freeSpawn(lobby, pid, spawns)
    spawns = spawns or (cfg.arenas.harbor and cfg.arenas.harbor.spawns) or {}
    if #spawns == 0 then
        return nil
    end
    local best, bestDist = spawns[1], -1
    for i, s in ipairs(spawns) do
        local nearest = math.huge
        for other in pairs(lobby.players) do
            if other ~= pid then
                local x, y, z = GetPlayerCoords(other)
                if type(x) == "number" then
                    nearest = math.min(nearest, GM.dist3(x, y, z, s.x, s.y, s.z))
                end
            end
        end
        -- Nobody else around: spread players over the list instead of stacking them on 1.
        if nearest == math.huge then
            nearest = 1000 - ((i + pid) % #spawns)
        end
        if nearest > bestDist then
            best, bestDist = s, nearest
        end
    end
    return best
end

local function enterRoundWorld(lobby, pid)
    if lobby.inWorld[pid] then
        return
    end
    lobby.inWorld[pid] = true
    SetPlayerRoutingBucket(pid, lobby.bucket)
    SetStateBag(bag(pid), "gamemode:round", lobby.id, true)
    -- Before any round weapon is handed out: what they own now stays theirs afterwards.
    lobby.owned[pid] = Kit.ownedWeapons(pid)
end

local function revive(pid)
    SetStateBag(bag(pid), "death:respawnPending", false, false)
    SetStateBag(bag(pid), "spawn:alive", true, true)
    if type(RevivePlayer) == "function" then
        pcall(RevivePlayer, pid, 100.0)
    end
end

local function leaveRoundWorld(lobby, pid, teleport)
    lobby.respawnAt[pid] = nil
    if not lobby.inWorld[pid] then
        return
    end
    lobby.inWorld[pid] = nil
    SetStateBag(bag(pid), "gamemode:round", false, true)
    Kit.takeLoadout(pid, lobby.owned[pid])
    lobby.owned[pid] = nil
    local back = lobby.returnTo[pid]
    if teleport then
        SetPlayerRoutingBucket(pid, (back and back.bucket) or 0)
        if back and back.x then
            Kit.place(pid, back)
        end
        if lobby.dead[pid] then
            revive(pid)
        end
    end
    lobby.dead[pid] = nil
end

------------------------------------------------------------------------------------------------
-- Lobby lifecycle
------------------------------------------------------------------------------------------------

local function freeSlot()
    local used = {}
    for _, l in pairs(lobbies) do
        used[l.slot] = true
    end
    for slot = 0, (cfg.maxLobbies or 8) - 1 do
        if not used[slot] then
            return slot
        end
    end
    return nil
end

local nextLobbyId = 1

local function newLobby(modeId)
    local slot = freeSlot()
    if slot == nil then
        return nil
    end
    local lobby = {
        id = nextLobbyId,
        slot = slot,
        bucket = (cfg.firstBucket or 7100) + slot,
        modeId = modeId,
        state = "waiting",
        stateEndsAt = nil,
        players = {},
        inWorld = {},
        owned = {}, -- [pid] = { [weapon hash] = true } owned before the round
        returnTo = {},
        scores = {},
        kills = {},
        deaths = {},
        teams = {},
        teamScores = {},
        notes = {},
        dead = {},
        respawnAt = {},
        votes = {},
        data = {},
        round = 0,
    }
    nextLobbyId = nextLobbyId + 1
    lobbies[lobby.id] = lobby
    return lobby
end

local function setState(lobby, state, secs)
    lobby.state = state
    lobby.stateEndsAt = secs and (nowMs + secs * 1000) or nil
    Kit.push(lobby)
end

local function resetRound(lobby)
    lobby.scores, lobby.kills, lobby.deaths = {}, {}, {}
    lobby.teams, lobby.teamScores, lobby.notes = {}, { red = 0, blue = 0 }, {}
    lobby.votes, lobby.voteOptions, lobby.results = {}, nil, nil
    lobby.data = {}
    for pid in pairs(lobby.players) do
        lobby.scores[pid] = 0
        lobby.kills[pid] = 0
        lobby.deaths[pid] = 0
    end
end

local function assignTeams(lobby)
    local list = sortedPlayers(lobby)
    -- Shuffle so the same friends don't always end up together.
    for i = #list, 2, -1 do
        local j = math.random(i)
        list[i], list[j] = list[j], list[i]
    end
    for i, pid in ipairs(list) do
        lobby.teams[pid] = TEAM_NAMES[(i - 1) % 2 + 1]
    end
end

local function smallerTeam(lobby)
    local red, blue = 0, 0
    for _, t in pairs(lobby.teams) do
        if t == "red" then
            red = red + 1
        elseif t == "blue" then
            blue = blue + 1
        end
    end
    return red <= blue and "red" or "blue"
end

-- A player who opened a Studio scene meanwhile is in their own draft world: they leave the
-- lobby instead of being pulled into the round. True when the lobby still has enough players.
local function dropBuilders(lobby, mode)
    for _, pid in ipairs(sortedPlayers(lobby)) do
        local editing = GetStateBag(bag(pid), "studio:editing")
        if editing ~= nil and editing ~= false then
            -- Already in Studio's world: no teleport, just out of the round.
            leaveRoundWorld(lobby, pid, false)
            lobby.players[pid] = nil
            lobby.returnTo[pid] = nil
            lobby.votes[pid] = nil
            playerLobby[pid] = nil
            TriggerClientEvent("gamemodes:hud", pid, false)
            tell(pid, "You left the game: close your Studio scene to play.")
            fire("gamemodes:playerLeft", lobby.id, pid)
        end
    end
    return count(lobby.players) >= mode.minPlayers
end

-- Countdown: players move into the round world and onto their start spots.
local function startCountdown(lobby)
    local mode = modes[lobby.modeId]
    if not dropBuilders(lobby, mode) then
        if count(lobby.players) == 0 then
            lobbies[lobby.id] = nil
        else
            -- After a vote the others are still in the round world: send them back to wait.
            for p in pairs(lobby.players) do
                leaveRoundWorld(lobby, p, true)
                lobby.returnTo[p] = nil
            end
            setState(lobby, "waiting", nil)
        end
        return
    end
    resetRound(lobby)
    lobby.round = lobby.round + 1
    if mode.teams then
        assignTeams(lobby)
    end
    for _, pid in ipairs(sortedPlayers(lobby)) do
        if lobby.returnTo[pid] == nil then
            local x, y, z = GetPlayerCoords(pid)
            lobby.returnTo[pid] = { x = x, y = y, z = z, bucket = GetPlayerRoutingBucket(pid) }
        end
        enterRoundWorld(lobby, pid)
        if lobby.dead[pid] then
            revive(pid)
            lobby.dead[pid] = nil
        end
    end
    local placed = hook(mode, "onPrepare", lobby)
    if placed == nil then
        for _, pid in ipairs(sortedPlayers(lobby)) do
            Kit.place(pid, Kit.freeSpawn(lobby, pid, mode.spawns))
        end
    end
    setState(lobby, "countdown", cfg.countdownSecs or 10)
end

local function startRound(lobby)
    local mode = modes[lobby.modeId]
    lobby.startedAt = nowMs
    setState(lobby, "running", mode.durationSecs)
    hook(mode, "onStart", lobby)
    if mode.loadout ~= false and mode.usesWeapons then
        for pid in pairs(lobby.inWorld) do
            Kit.giveLoadout(pid, mode.loadout)
        end
    end
    fire("gamemodes:roundStarted", lobby.id, lobby.modeId, sortedPlayers(lobby))
    Kit.push(lobby)
end

-- Who earned a reward: a player who played this round in its world and did something (a mode can
-- say what counts; races: crossing the finish). Nobody earns one in a round with fewer than two.
local function earned(lobby, mode, pid)
    if not lobby.inWorld[pid] then
        return false
    end
    local custom = hook(mode, "earned", lobby, pid)
    if custom ~= nil then
        return custom == true
    end
    return (lobby.scores[pid] or 0) > 0
end

-- Whether anyone in the round world played at all (scored, killed, or made progress in the mode).
local function anyoneActive(lobby, mode)
    for pid in pairs(lobby.inWorld) do
        if (lobby.scores[pid] or 0) ~= 0 or (lobby.kills[pid] or 0) > 0 or hook(mode, "active", lobby, pid) == true then
            return true
        end
    end
    return false
end

local function reward(lobby, ranking)
    local mode = modes[lobby.modeId]
    if count(lobby.inWorld) < 2 then
        return
    end
    local places = math.max(0, math.floor(cfg.rewardPlaces or 0))
    for place = 1, math.min(places, #ranking) do
        local pid = ranking[place]
        if earned(lobby, mode, pid) then
            fire("gamemodes:reward", pid, place, lobby.modeId)
            local cash = cfg.rewardCash and cfg.rewardCash[place]
            if type(cash) == "number" and cash > 0 and exports["americasm-economy"] ~= nil then
                pcall(function()
                    exports["americasm-economy"]:AddMoney(pid, "cash", math.floor(cash))
                end)
            end
        end
    end
end

function Kit.endRound(lobby)
    if lobby.state ~= "running" and lobby.state ~= "countdown" then
        return false
    end
    local mode = modes[lobby.modeId]
    local ranking = Kit.ranking(lobby)
    local results = {}
    for i, pid in ipairs(ranking) do
        results[i] = {
            place = i,
            id = pid,
            name = nameOf(pid),
            score = lobby.scores[pid] or 0,
            kills = lobby.kills[pid] or 0,
            deaths = lobby.deaths[pid] or 0,
            team = lobby.teams[pid],
            note = lobby.notes[pid],
        }
    end
    lobby.results = {
        mode = lobby.modeId,
        label = mode.label,
        winnerTeam = mode.teams and Kit.leadingTeam(lobby) or nil,
        players = results,
    }
    lobby.idle = not anyoneActive(lobby, mode)
    hook(mode, "onEnd", lobby)
    for pid in pairs(lobby.players) do
        -- Late joiners waiting for the next round got nothing, so nothing is taken from them.
        if lobby.inWorld[pid] then
            Kit.takeLoadout(pid, lobby.owned[pid])
        end
        lobby.respawnAt[pid] = nil
        if lobby.dead[pid] then
            revive(pid)
            lobby.dead[pid] = nil
        end
    end
    if lobby.state == "running" then
        reward(lobby, ranking)
    end
    fire("gamemodes:roundEnded", lobby.id, lobby.modeId, ranking)
    setState(lobby, "results", cfg.resultsSecs or 8)
    sweepRemovals()
    return true
end

local function closeLobby(lobby)
    for _, pid in ipairs(sortedPlayers(lobby)) do
        leaveRoundWorld(lobby, pid, true)
        playerLobby[pid] = nil
        TriggerClientEvent("gamemodes:hud", pid, false)
    end
    lobbies[lobby.id] = nil
end
Kit.closeLobby = closeLobby

-- Three modes from the whole playlist, picked at random each vote so every mode (and every
-- published race) gets its turn. They are shown in playlist order, which also breaks ties.
local VOTE_OPTIONS = 3

local function startVote(lobby)
    local fits = {}
    for i, id in ipairs(playlist()) do
        local m = modes[id]
        if m and count(lobby.players) <= m.maxPlayers then
            fits[#fits + 1] = { id = id, order = i }
        end
    end
    for i = #fits, 2, -1 do
        local j = math.random(i)
        fits[i], fits[j] = fits[j], fits[i]
    end
    local picked = {}
    for i = 1, math.min(VOTE_OPTIONS, #fits) do
        picked[i] = fits[i]
    end
    table.sort(picked, function(a, b)
        return a.order < b.order
    end)
    local options = {}
    for i, p in ipairs(picked) do
        options[i] = p.id
    end
    if #options == 0 then
        options = { lobby.modeId }
    end
    lobby.voteOptions = options
    lobby.votes = {}
    setState(lobby, "voting", cfg.voteSecs or 15)
end

local function finishVote(lobby)
    local tally = {}
    local cast = 0
    for _, v in pairs(lobby.votes) do
        tally[v] = (tally[v] or 0) + 1
        cast = cast + 1
    end
    -- Nobody played the last round and nobody voted: don't loop rounds for people who are away.
    if cast == 0 and lobby.idle then
        for pid in pairs(lobby.players) do
            tell(pid, "Nobody played the last round. Back to the open world.")
        end
        closeLobby(lobby)
        return
    end
    -- Most votes wins; a tie goes to the mode that comes first in the playlist.
    local winner, best = lobby.voteOptions[1], -1
    for _, id in ipairs(lobby.voteOptions) do
        if (tally[id] or 0) > best then
            winner, best = id, tally[id] or 0
        end
    end
    if modes[winner] == nil or removing[winner] then
        winner = playlist()[1]
    end
    lobby.modeId = winner
    local mode = modes[winner]
    if mode and count(lobby.players) >= mode.minPlayers then
        startCountdown(lobby)
    else
        for pid in pairs(lobby.players) do
            tell(pid, "Not enough players for " .. (mode and mode.label or "the next round") .. ". Back to the open world.")
        end
        closeLobby(lobby)
    end
end

------------------------------------------------------------------------------------------------
-- Joining and leaving
------------------------------------------------------------------------------------------------

function Kit.join(pid, modeId)
    local mode = Kit.getMode(modeId)
    if mode == nil then
        return false, "No such game mode."
    end
    if playerLobby[pid] then
        return false, "You are already in a game. Leave it first (Page Up or /leavegame)."
    end
    -- Busy players can't jump in: dead, downed or waiting for a hospital.
    if GetStateBag(bag(pid), "player:downed") == true or GetStateBag(bag(pid), "death:respawnPending") == true then
        return false, "Wait until you are back on your feet."
    end
    -- A builder in Studio is in their own draft world: close the scene first.
    local editing = GetStateBag(bag(pid), "studio:editing")
    if editing ~= nil and editing ~= false then
        return false, "Close your Studio scene first."
    end
    local lobby
    for _, l in pairs(lobbies) do
        if l.modeId == modeId and (l.state == "waiting" or l.state == "countdown") and count(l.players) < mode.maxPlayers then
            lobby = l
            break
        end
    end
    -- A running round of the same mode takes late joiners into the next round.
    if lobby == nil then
        for _, l in pairs(lobbies) do
            if l.modeId == modeId and count(l.players) < mode.maxPlayers then
                lobby = l
                break
            end
        end
    end
    if lobby == nil then
        lobby = newLobby(modeId)
        if lobby == nil then
            return false, "All game worlds are busy. Try again in a minute."
        end
    end
    lobby.players[pid] = true
    playerLobby[pid] = lobby.id
    lobby.scores[pid] = lobby.scores[pid] or 0
    lobby.kills[pid] = lobby.kills[pid] or 0
    lobby.deaths[pid] = lobby.deaths[pid] or 0
    if lobby.state == "countdown" then
        -- Still time to line up with the others.
        local x, y, z = GetPlayerCoords(pid)
        lobby.returnTo[pid] = { x = x, y = y, z = z, bucket = GetPlayerRoutingBucket(pid) }
        if mode.teams then
            lobby.teams[pid] = smallerTeam(lobby)
        end
        enterRoundWorld(lobby, pid)
        local spot = hook(mode, "spawnFor", lobby, pid)
        Kit.place(pid, spot or Kit.freeSpawn(lobby, pid, mode.spawns))
    end
    fire("gamemodes:playerJoined", lobby.id, pid)
    if lobby.state == "waiting" then
        if count(lobby.players) >= mode.minPlayers then
            startCountdown(lobby)
        else
            Kit.push(lobby)
        end
    else
        if lobby.state == "running" then
            tell(pid, "A round is on. You play in the next one.")
        end
        Kit.push(lobby)
    end
    return true, lobby.id
end

function Kit.leave(pid, dropped)
    local lobbyId = playerLobby[pid]
    local lobby = lobbyId and lobbies[lobbyId]
    playerLobby[pid] = nil
    if lobby == nil then
        return false
    end
    local mode = modes[lobby.modeId]
    hook(mode, "onLeave", lobby, pid)
    leaveRoundWorld(lobby, pid, not dropped)
    lobby.players[pid] = nil
    lobby.returnTo[pid] = nil
    lobby.votes[pid] = nil
    lobby.teams[pid] = nil
    if not dropped then
        TriggerClientEvent("gamemodes:hud", pid, false)
    end
    fire("gamemodes:playerLeft", lobby.id, pid)
    local left = count(lobby.players)
    if left == 0 then
        if lobby.state == "running" or lobby.state == "countdown" then
            hook(mode, "onEnd", lobby)
        end
        lobbies[lobby.id] = nil
        sweepRemovals()
        return true
    end
    if lobby.state == "running" then
        -- Only players in the round world play it: late joiners wait for the next round.
        local playing, alive = 0, {}
        for p in pairs(lobby.inWorld) do
            playing = playing + 1
            if lobby.teams[p] then
                alive[lobby.teams[p]] = true
            end
        end
        local teamGone = mode.teams and not (alive.red and alive.blue)
        if playing == 0 or (playing < 2 and mode.minPlayers >= 2) or teamGone then
            Kit.endRound(lobby)
            return true
        end
    elseif lobby.state == "countdown" and left < mode.minPlayers then
        -- Cars, props and the like the mode set up for this round go away again.
        hook(mode, "onEnd", lobby)
        for p in pairs(lobby.players) do
            leaveRoundWorld(lobby, p, true)
            -- Back where they were: the next countdown remembers the spot they are at then.
            lobby.returnTo[p] = nil
        end
        if removing[lobby.modeId] then
            -- The mode was taken away meanwhile: nothing left to wait for.
            for p in pairs(lobby.players) do
                tell(p, (mode.label or lobby.modeId) .. " was taken away. Back to the open world.")
            end
            closeLobby(lobby)
        else
            setState(lobby, "waiting", nil)
        end
        sweepRemovals()
        return true
    end
    Kit.push(lobby)
    return true
end

function Kit.vote(pid, modeId)
    local lobby = lobbies[playerLobby[pid] or -1]
    if lobby == nil or lobby.state ~= "voting" then
        return false
    end
    for _, id in ipairs(lobby.voteOptions or {}) do
        if id == modeId then
            lobby.votes[pid] = modeId
            Kit.push(lobby)
            return true
        end
    end
    return false
end

function Kit.lobbyOf(pid)
    return playerLobby[pid]
end

function Kit.getLobby(id)
    return lobbies[id]
end

function Kit.lobbies()
    return lobbies
end

------------------------------------------------------------------------------------------------
-- Scores and deaths
------------------------------------------------------------------------------------------------

function Kit.addScore(lobby, pid, points)
    if lobby.state ~= "running" or not lobby.players[pid] then
        return false
    end
    points = tonumber(points) or 0
    if points ~= points or math.abs(points) > 1e6 then
        return false
    end
    lobby.scores[pid] = (lobby.scores[pid] or 0) + points
    local team = lobby.teams[pid]
    if team then
        lobby.teamScores[team] = (lobby.teamScores[team] or 0) + points
    end
    local mode = modes[lobby.modeId]
    local limit = mode.scoreLimit
    if type(limit) == "number" and limit > 0 then
        local reached = (team and mode.teams) and lobby.teamScores[team] or lobby.scores[pid]
        if reached >= limit then
            Kit.endRound(lobby)
            return true
        end
    end
    Kit.push(lobby)
    return true
end

-- A death inside a round: the kit claims the respawn (no hospital trip), counts it and
-- brings the player back at a spawn after `respawnSecs`.
function Kit.onDied(victim, killer)
    local lobby = lobbies[playerLobby[victim] or -1]
    if lobby == nil or not lobby.inWorld[victim] then
        return false
    end
    -- Tell the server's own respawn and the hospital script that this death is ours.
    SetStateBag(bag(victim), "death:respawnPending", true, false)
    lobby.dead[victim] = true
    if lobby.state ~= "running" then
        lobby.respawnAt[victim] = nowMs + 1000
        return true
    end
    local mode = modes[lobby.modeId]
    lobby.deaths[victim] = (lobby.deaths[victim] or 0) + 1
    lobby.respawnAt[victim] = nowMs + math.floor((mode.respawnSecs or cfg.respawnSecs or 3) * 1000)
    local k = GM.pid(killer)
    local scored = false
    if k and k ~= victim and lobby.players[k] then
        local friendly = mode.teams and lobby.teams[k] ~= nil and lobby.teams[k] == lobby.teams[victim]
        if not friendly then
            lobby.kills[k] = (lobby.kills[k] or 0) + 1
            fire("gamemodes:playerKilled", lobby.id, victim, k)
            local handled = hook(mode, "onKill", lobby, k, victim)
            if handled == nil and mode.pointsPerKill then
                scored = true
                Kit.addScore(lobby, k, mode.pointsPerKill)
            end
        end
    else
        fire("gamemodes:playerKilled", lobby.id, victim, nil)
    end
    if not scored and lobby.state == "running" then
        Kit.push(lobby)
    end
    return true
end

local function respawn(lobby, pid)
    lobby.respawnAt[pid] = nil
    lobby.dead[pid] = nil
    local mode = modes[lobby.modeId]
    local spot = hook(mode, "spawnFor", lobby, pid)
    Kit.place(pid, spot or Kit.freeSpawn(lobby, pid, mode and mode.spawns))
    revive(pid)
    if lobby.state == "running" and mode then
        if mode.usesWeapons then
            Kit.giveLoadout(pid, mode.loadout)
        end
        hook(mode, "onRespawn", lobby, pid)
    end
end

------------------------------------------------------------------------------------------------
-- Clock
------------------------------------------------------------------------------------------------

local sinceSlow = 0

function Kit.tick(dtMs)
    nowMs = nowMs + math.max(0, math.min(tonumber(dtMs) or 0, 1000))
    sinceSlow = sinceSlow + (tonumber(dtMs) or 0)
    if sinceSlow < 200 then
        return
    end
    sinceSlow = 0
    for _, lobby in pairs(lobbies) do
        for pid, at in pairs(lobby.respawnAt) do
            if nowMs >= at then
                respawn(lobby, pid)
            end
        end
        local mode = modes[lobby.modeId]
        if lobby.state == "running" then
            hook(mode, "onTick", lobby, nowMs)
        end
        if lobbies[lobby.id] and lobby.stateEndsAt and nowMs >= lobby.stateEndsAt then
            if lobby.state == "countdown" then
                startRound(lobby)
            elseif lobby.state == "running" then
                Kit.endRound(lobby)
            elseif lobby.state == "results" then
                startVote(lobby)
            elseif lobby.state == "voting" then
                finishVote(lobby)
            end
        end
    end
    sweepRemovals()
end

-- A mode can end the round early (first to the score limit, last racer home ...).
function Kit.endSoon(lobby, secs)
    local at = nowMs + secs * 1000
    if lobby.state == "running" and (lobby.stateEndsAt == nil or at < lobby.stateEndsAt) then
        lobby.stateEndsAt = at
        Kit.push(lobby)
    end
end

function Kit.stopAll()
    for _, lobby in pairs(lobbies) do
        local mode = modes[lobby.modeId]
        if lobby.state == "running" or lobby.state == "countdown" then
            hook(mode, "onEnd", lobby)
        end
        closeLobby(lobby)
    end
end
