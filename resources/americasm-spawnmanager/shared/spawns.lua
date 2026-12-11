-- Shared spawn point definitions (Leonida). Headings here are radians.

SpawnConfig = {
    defaultHealth = 200,
    respawnDelayMs = 3000,
    -- Where players appear when they join. nil keeps the client's own boot spawn (the motel lot).
    -- An admin sets it in-game with /setdefaultspawn (saved in this resource's KVP), or the
    -- server sets the convar `amspawn_default` to "x, y, z, headingDegrees". Saved KVP wins.
    -- New characters land here after the Character Creator; with no join spawn set they land
    -- outside the airport terminal entrance.
    joinSpawn = nil,
    locations = {
        {
            id = "harbor_plaza",
            label = "Harbor Plaza (Downtown)",
            region = "downtown",
            x = -5351.0,
            y = 3492.5,
            z = 66.8,
            heading = 0.0,
        },
        -- Every point below was walked in-game: solid ground at this height, no drop, no water.
        {
            id = "harbor_medical",
            label = "Harbor Medical Center",
            region = "harbor",
            x = -5329.7,
            y = 3437.0,
            z = 67.0,
            heading = 0.0,
        },
        {
            id = "alpha_station",
            label = "Alpha Gas Station",
            region = "harbor",
            x = -5285.5,
            y = 3507.0,
            z = 65.7,
            heading = 0.0,
        },
        {
            id = "harbor_roadside",
            label = "Harbor Roadside Lot",
            region = "harbor",
            x = -5284.2,
            y = 3466.2,
            z = 65.9,
            heading = 0.0,
        },
    },
}

function FindSpawnById(spawnId)
    if type(spawnId) ~= "string" or spawnId == "" then
        return nil
    end
    for i = 1, #SpawnConfig.locations do
        if SpawnConfig.locations[i].id == spawnId then
            return SpawnConfig.locations[i]
        end
    end
    return nil
end
