-- Shared configuration for death handling: hospital respawn, plus an optional downed state.

DeathRespawnConfig = {
    enabled = true,
    -- Downed state: a killed player lies on the floor until the respawn timer, an EMS revive or the
    -- bleedout, on every preset. "auto" turns it on only when the server runs the rp-starter
    -- preset; false respawns at the hospital right after the death. The convar
    -- `amdeath_downed_state` (auto | on | off) overrides this without editing the file.
    rpDownedStateEnabled = true,
    -- A player who disconnects while downed is downed again (same timers) after their next
    -- join. "auto" is on for the roleplay preset only; the convar `amdeath_persist_downed`
    -- (auto | on | off) overrides this.
    persistDownedOnDisconnect = "auto",
    -- Other resources allowed to call the RevivePlayer export with src = 0 (trusted console),
    -- i.e. resources that do their own permission check first.
    trustedExportCallers = { "americasm-admin-menu" },
    respawnTimerSecs = 120,
    bleedoutTimerSecs = 300,
    -- The same on the other presets (freeroam): a short wait on the floor before /respawn, and
    -- the hospital on its own after the bleedout.
    freeroamRespawnTimerSecs = 10,
    freeroamBleedoutTimerSecs = 30,
    -- Without the downed state: wait this long after a death before the hospital respawn, so the
    -- game has finished the death (a ped revived mid-fall dies again on landing).
    freeroamRespawnDelayMs = 3000,
    hospitals = {
        -- Both points were walked in-game: solid floor at this height, off the road, no drop.
        {
            id = "harbor_medical",
            label = "Harbor Medical Center",
            x = -5329.7,
            y = 3437.0,
            z = 67.0,
            heading = 0.0,
        },
        {
            id = "harbor_plaza",
            label = "Harbor Plaza",
            x = -5351.0,
            y = 3492.5,
            z = 67.0,
            heading = 0.0,
        },
    },
}

-- `true` when the server's gameplay preset (`preset` in server.toml) is a roleplay one.
function IsRoleplayPreset()
    local preset = string.lower(tostring(GetConvar("world_preset", "freeroam")))
    return preset == "rp-starter" or preset == "rp_starter" or preset == "rp" or preset == "roleplay"
end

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
