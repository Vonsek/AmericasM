-- Headless checks for game modes (`americasm-cli test resources/americasm-gamemodes`).

local RES = "americasm-gamemodes"

local function lobbyOf(pid)
    return Test.callServerExport(RES, "GetPlayerLobby", pid)
end

local function lobby(id)
    return Test.callServerExport(RES, "GetLobby", id)
end

local function scoreOf(id, pid)
    for _, row in ipairs(lobby(id).scores) do
        if row.id == pid then
            return row.score
        end
    end
    return nil
end

local modes = Test.callServerExport(RES, "ListModes")
local ids = {}
for _, m in ipairs(modes) do
    ids[m.id] = true
end
Test.assert(ids.race and ids.deathmatch and ids.team_deathmatch, "race, deathmatch and team deathmatch are built in")

-- A bad mode is refused with a reason.
local ok = Test.callServerExport(RES, "RegisterMode", { id = "bad id!" })
Test.assert(ok == false, "mode ids are checked")
Test.assert(Test.callServerExport(RES, "RegisterMode", { id = "tag", label = "Tag", minPlayers = 2, maxPlayers = 8 }) == true,
    "another resource can add a mode")

------------------------------------------------------------------------------------------------
-- Race, alone: countdown, checkpoints in order, results, vote, back to the open world.
------------------------------------------------------------------------------------------------

Test.connectPlayer(3, "Racer")
Test.setLocalPlayerPos(-5300.0, 3480.0, 66.0)
Test.advanceTicks(2)
Test.triggerServerEvent(3, "gamemodes:join", "race")
Test.advanceTicks(2)
local id = lobbyOf(3)
Test.assert(id ~= nil, "joining a race puts the player in a lobby")
local l = lobby(id)
Test.assertEq(l.state, "countdown", "one racer is enough to start")
Test.assertEq(l.bucket, 7100, "the round has its own world")

Test.advanceTicks(60, 200) -- 12 s: past the 10 s countdown
Test.assertEq(lobby(id).state, "running", "the race is live after the countdown")

local track = GameModesConfig and GameModesConfig.tracks.motel_sprint or nil
local cps = track and track.checkpoints or {
    { x = -5364.0, y = 3456.1, z = 66.8 },
    { x = -5284.2, y = 3466.2, z = 65.7 },
    { x = -5310.0, y = 3445.0, z = 66.8 },
    { x = -5285.5, y = 3507.0, z = 65.7 },
    { x = -5340.0, y = 3495.0, z = 66.8 },
}

-- Skipping ahead does not count: checkpoint 2 before checkpoint 1.
Test.setLocalPlayerPos(cps[2].x, cps[2].y, cps[2].z)
Test.advanceTicks(10, 200)
Test.assertEq(scoreOf(id, 3), 0, "a checkpoint out of order does not count")

for i = 1, #cps do
    Test.setLocalPlayerPos(cps[i].x, cps[i].y, cps[i].z)
    Test.advanceTicks(10, 200)
end
Test.assert(scoreOf(id, 3) == 99, "first over the line scores as place 1")

Test.advanceTicks(20, 200) -- the round ends 3 s after the last racer is home
Test.assertEq(lobby(id).state, "results", "results after the race")
Test.advanceTicks(45, 200) -- 9 s of results
Test.assertEq(lobby(id).state, "voting", "then the vote")
Test.triggerServerEvent(3, "gamemodes:vote", "deathmatch")
Test.advanceTicks(80, 200) -- 16 s vote
-- Deathmatch needs two players: the lone racer goes back to the open world.
Test.assertEq(lobbyOf(3), nil, "not enough players for the vote winner: lobby closes")

------------------------------------------------------------------------------------------------
-- Deathmatch: two players, a kill scores, leaving ends the round.
------------------------------------------------------------------------------------------------

Test.connectPlayer(4, "Shooter")
Test.advanceTicks(2)
Test.triggerServerEvent(3, "gamemodes:join", "deathmatch")
Test.advanceTicks(2)
local dm = lobbyOf(3)
Test.assertEq(lobby(dm).state, "waiting", "one player waits for a second")
Test.triggerServerEvent(4, "gamemodes:join", "deathmatch")
Test.advanceTicks(2)
Test.assertEq(lobbyOf(4), dm, "the second player joins the same lobby")
Test.assertEq(lobby(dm).state, "countdown", "two players start the countdown")
Test.advanceTicks(60, 200)
Test.assertEq(lobby(dm).state, "running", "deathmatch is live")

Test.assert(Test.callServerExport(RES, "AddScore", dm, 4, 2) == true, "AddScore works in a running round")
Test.assertEq(scoreOf(dm, 4), 2, "score added")

-- `playerDied` is the server's own hook: a client can't send it as a net event.
Test.triggerServerEvent(4, "playerDied", 4, 3, 703302368, 0.0, 0.0, 0.0)
Test.advanceTicks(2)
Test.assertEq(scoreOf(dm, 3), 0, "a client-sent playerDied is ignored")

-- A player can't be in two games at once.
Test.triggerServerEvent(3, "gamemodes:join", "race")
Test.advanceTicks(2)
Test.assertEq(lobbyOf(3), dm, "second join is refused while in a game")

Test.triggerServerEvent(3, "gamemodes:leave")
Test.advanceTicks(2)
Test.assertEq(lobbyOf(3), nil, "leave takes the player out")
Test.assertEq(lobby(dm).state, "results", "a deathmatch with one player left ends")

Test.assert(Test.callServerExport(RES, "LeaveLobby", 4) == true, "LeaveLobby export")
Test.assertEq(lobby(dm), nil, "an empty lobby is removed")

------------------------------------------------------------------------------------------------
-- A track from Studio becomes its own race mode.
------------------------------------------------------------------------------------------------

local added = Test.callServerExport(RES, "RegisterRaceTrack", "harbor_loop", "Harbor Loop", {
    grid = { { x = -5340.0, y = 3495.0, z = 66.8, heading = 0.0 } },
    checkpoints = { { x = -5364.0, y = 3456.1, z = 66.8 }, { x = -5340.0, y = 3495.0, z = 66.8 } },
})
Test.assert(added == true, "a Studio track registers")
local found = false
for _, m in ipairs(Test.callServerExport(RES, "ListModes")) do
    found = found or m.id == "race_harbor_loop"
end
Test.assert(found, "the track shows as a mode")
Test.assert(Test.callServerExport(RES, "RegisterRaceTrack", "bad", "Bad", { grid = {}, checkpoints = {} }) == false,
    "a track without grid and checkpoints is refused")
Test.triggerServerEvent(3, "gamemodes:join", "race_harbor_loop")
Test.advanceTicks(2)
local hl = lobbyOf(3)
Test.assert(hl ~= nil and lobby(hl).mode == "race_harbor_loop", "players can race the new track")
Test.assert(Test.callServerExport(RES, "RemoveMode", "race_harbor_loop") == false, "a mode in use can't be removed")
Test.triggerServerEvent(3, "gamemodes:leave")
Test.advanceTicks(2)
Test.assert(Test.callServerExport(RES, "RemoveMode", "race_harbor_loop") == true, "then it can")
