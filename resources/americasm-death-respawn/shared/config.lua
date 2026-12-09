-- Shared configuration for the toggleable RP downed-state & hospital respawn add-on.

DeathRespawnConfig = {
    enabled = true,
    rpDownedStateEnabled = true,
    -- Other resources allowed to call the RevivePlayer export with src = 0 (trusted console),
    -- i.e. resources that do their own permission check first.
    trustedExportCallers = { "americasm-admin-menu" },
    respawnTimerSecs = 60,
    bleedoutTimerSecs = 300,
    hospitals = {
        {
            id = "harbor_medical",
            label = "Harbor Medical Center",
            x = -5310.0,
            y = 3420.0,
            z = 67.0,
            heading = 0.0,
        },
        {
            id = "north_clinic",
            label = "Northside Clinic",
            x = -4920.0,
            y = 3810.0,
            z = 69.5,
            heading = 90.0,
        },
    },
}

function IsFiniteDeathCoord(v)
    return type(v) == "number" and v == v and v ~= math.huge and v ~= -math.huge
end

function PickNearestHospital(x, y, z)
    local best = DeathRespawnConfig.hospitals[1]
    if not (IsFiniteDeathCoord(x) and IsFiniteDeathCoord(y) and IsFiniteDeathCoord(z)) then
        return best
    end
    local bestDistSq = math.huge
    for i = 1, #DeathRespawnConfig.hospitals do
        local h = DeathRespawnConfig.hospitals[i]
        local dx = x - h.x
        local dy = y - h.y
        local dz = z - h.z
        local dSq = (dx * dx) + (dy * dy) + (dz * dz)
        if dSq < bestDistSq then
            bestDistSq = dSq
            best = h
        end
    end
    return best
end
