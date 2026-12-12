-- Shared track definition for example-race.
RaceTrack = {
    name = "Motel Sprint",
    checkpointRadius = 14.0,
    start = { x = -5340.0, y = 3495.0, z = 66.8 },
    checkpoints = {
        { label = "Back Alley", x = -5364.0, y = 3456.1, z = 66.8 },
        { label = "Roadside Lot", x = -5284.2, y = 3466.2, z = 65.7 },
        { label = "Motel Road", x = -5310.0, y = 3445.0, z = 66.8 },
        { label = "Gas Station", x = -5340.0, y = 3495.0, z = 66.8 },
    },
}

function RaceDistance3D(ax, ay, az, bx, by, bz)
    local dx = ax - bx
    local dy = ay - by
    local dz = az - bz
    return math.sqrt(dx * dx + dy * dy + dz * dz)
end
