-- Server-authoritative handlers for example-freeroam.
local lastTeleportAt = {}

RegisterNetEvent("example_freeroam:requestTeleport")
AddEventHandler("example_freeroam:requestTeleport", function(presetKey)
    local src = source
    if type(presetKey) ~= "string" then
        return
    end

    local key = string.lower(presetKey)
    local spot = FreeroamConfig.presets[key]
    if not spot then
        TriggerClientEvent("example_freeroam:notify", src, "Unknown preset '" .. key .. "'. Try /fr_places.")
        return
    end

    local now = os.time()
    local prev = lastTeleportAt[src] or 0
    if (now - prev) < FreeroamConfig.teleportCooldownSec then
        TriggerClientEvent("example_freeroam:notify", src, "Teleport cooling down. Wait a moment.")
        return
    end

    lastTeleportAt[src] = now
    SetPlayerCoords(src, spot.x, spot.y, spot.z)
    TriggerClientEvent("example_freeroam:notify", src, "Teleported to " .. spot.label .. ".")
end)

AddEventHandler("playerDropped", function(playerId)
    lastTeleportAt[playerId] = nil
end)
