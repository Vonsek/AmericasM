-- Game modes settings. Server owners change these numbers; every one is explained.

GameModesConfig = {
    -- The key that opens the menu. Players can change it in the game's key settings.
    -- Not F7-F10: the game uses those (first person, console, panel, settings).
    menuKey = "PAGEUP",
    -- Seconds between "enough players" and the start.
    countdownSecs = 10,
    -- Seconds the results stay on screen, then the vote.
    resultsSecs = 8,
    -- Seconds to vote for the next round.
    voteSecs = 15,
    -- Seconds a dead player waits before coming back in a round.
    respawnSecs = 3,
    -- Rounds run in their own world (routing bucket) from this number up, one per lobby.
    firstBucket = 7100,
    -- Most lobbies at the same time.
    maxLobbies = 8,
    -- Modes offered in the vote, in this order. Leave empty to offer every mode.
    playlist = { "race", "deathmatch", "team_deathmatch" },
    -- Weapons handed out in shooting modes: { hash, ammo }. 703302368 is the game's pistol.
    loadout = {
        { hash = 703302368, ammo = 250 },
    },
    -- Cars handed out in races, by model hash (see americasm-vehicles/shared/vehicles.lua).
    raceCars = {
        "0x17E47FD641C94862", -- Karin Sultan
        "0x4A107770FE63D53A", -- Bravado Buffalo
        "0xA7F6AF9F0637077C", -- Grotti Cheetah Classic
    },
    -- Reward event for economy servers: `gamemodes:reward(playerId, place, modeId)` fires for
    -- the top places of a round. 0 turns it off.
    rewardPlaces = 3,
    -- Cash paid to the top places when americasm-economy runs, e.g. { 500, 250, 100 }. Empty: none.
    rewardCash = {},
}

-- Places a round can use. Every point here was walked in game: solid ground, no water.
GameModesConfig.arenas = {
    harbor = {
        label = "Harbor",
        spawns = {
            { x = -5351.0, y = 3492.5, z = 66.8, heading = 0.0 },
            { x = -5329.7, y = 3437.0, z = 67.0, heading = 0.0 },
            { x = -5285.5, y = 3507.0, z = 65.7, heading = 0.0 },
            { x = -5284.2, y = 3466.2, z = 65.9, heading = 0.0 },
            { x = -5364.0, y = 3456.1, z = 66.8, heading = 0.0 },
            { x = -5310.0, y = 3445.0, z = 66.8, heading = 0.0 },
        },
    },
}

-- Race tracks. `grid` is where the cars stand at the start; checkpoints are driven in order.
GameModesConfig.tracks = {
    motel_sprint = {
        label = "Motel Sprint",
        radius = 14.0,
        laps = 1,
        grid = {
            { x = -5340.0, y = 3495.0, z = 66.8, heading = 0.0 },
            { x = -5345.0, y = 3495.0, z = 66.8, heading = 0.0 },
            { x = -5350.0, y = 3495.0, z = 66.8, heading = 0.0 },
            { x = -5355.0, y = 3495.0, z = 66.8, heading = 0.0 },
        },
        checkpoints = {
            { label = "Back Alley", x = -5364.0, y = 3456.1, z = 66.8 },
            { label = "Roadside Lot", x = -5284.2, y = 3466.2, z = 65.7 },
            { label = "Motel Road", x = -5310.0, y = 3445.0, z = 66.8 },
            { label = "Gas Station", x = -5285.5, y = 3507.0, z = 65.7 },
            { label = "Finish", x = -5340.0, y = 3495.0, z = 66.8 },
        },
    },
}
