-- Client-side ServerRespawn receiver for cta-spawnmanager.

local lastSpawn = nil

RegisterNetEvent("cta:spawn:ServerRespawn", function(directive)
    if type(directive) ~= "table" then
        return
    end
    lastSpawn = directive
    print(
        "[SpawnManager] ServerRespawn -> "
            .. tostring(directive.label or directive.spawn_id or "unknown")
            .. " ("
            .. string.format("%.1f, %.1f, %.1f", tonumber(directive.x) or 0, tonumber(directive.y) or 0, tonumber(directive.z) or 0)
            .. ")"
    )
    TriggerEvent("cta:client:onPlayerSpawned", directive)
end)

exports("getLastSpawn", function()
    return lastSpawn
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "cta-spawnmanager" then
        print("cta-spawnmanager client listener active")
    end
end)
