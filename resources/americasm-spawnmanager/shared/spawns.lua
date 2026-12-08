-- Shared Harbor City spawn point definitions.

SpawnConfig = {
    defaultHealth = 200,
    respawnDelayMs = 3000,
    locations = {
        {
            id = "harbor_plaza",
            label = "Harbor Plaza (Downtown)",
            region = "downtown",
            x = -5361.0,
            y = 3481.0,
            z = 66.8,
            heading = 0.0,
        },
        {
            id = "midtown_medical",
            label = "Midtown Medical Center",
            region = "midtown",
            x = 298.5,
            y = -584.2,
            z = 43.3,
            heading = 1.22,
        },
        {
            id = "westside_clinic",
            label = "Westside Clinic",
            region = "westside",
            x = -449.7,
            y = -340.8,
            z = 34.5,
            heading = 0.45,
        },
        {
            id = "harbor_docks",
            label = "Harbor Port Docks",
            region = "harbor",
            x = 356.1,
            y = -1396.4,
            z = 32.5,
            heading = 2.10,
        },
        {
            id = "bayshore_promenade",
            label = "Bayshore Promenade",
            region = "bayshore",
            x = -1154.0,
            y = -1520.5,
            z = 4.4,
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
