-- Client-side ServerRespawn receiver for americasm-spawnmanager (V2 lib.notify integration).

local lastSpawn = nil

RegisterNetEvent("cta:spawn:ServerRespawn", function(directive)
    if type(directive) ~= "table" then
        return
    end
    lastSpawn = directive
    local label = tostring(directive.label or directive.spawn_id or "Harbor City")
    print(
        "[SpawnManager] ServerRespawn -> "
            .. label
            .. " ("
            .. string.format("%.1f, %.1f, %.1f", tonumber(directive.x) or 0, tonumber(directive.y) or 0, tonumber(directive.z) or 0)
            .. ")"
    )
    if type(lib) == "table" and type(lib.notify) == "function" then
        lib.notify({ title = "Spawn", description = "Spawned at " .. label, type = "info" })
    end
    TriggerEvent("cta:client:onPlayerSpawned", directive)
end)

exports("getLastSpawn", function()
    return lastSpawn
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-spawnmanager" then
        print("americasm-spawnmanager client v2 listener active")
    end
end)
