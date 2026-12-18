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
    -- FiveM scripts listen for this after every spawn.
    TriggerEvent("playerSpawned", directive)
end)

exports("getLastSpawn", function()
    return lastSpawn
end)

-- FiveM spawnmanager compatibility (`exports.spawnmanager:...`, through `provides`). -----------
-- The server owns every spawn here: these calls ask it, they never move the player themselves.

local autoSpawnEnabled = true
local pendingSpawnCallbacks = {}

-- Every respawn or revive fires `playerSpawned` (this resource, americasm-death-respawn).
AddEventHandler("playerSpawned", function(spawn)
    if #pendingSpawnCallbacks == 0 then
        return
    end
    local callbacks = pendingSpawnCallbacks
    pendingSpawnCallbacks = {}
    for i = 1, #callbacks do
        local ok, err = pcall(callbacks[i], spawn)
        if not ok then
            print("[SpawnManager] spawnPlayer callback failed: " .. tostring(err))
        end
    end
end)

RegisterNetEvent("cta:spawn:fivemSpawnDone", function(spawn)
    TriggerEvent("playerSpawned", type(spawn) == "table" and spawn or {})
end)

exports("setAutoSpawn", function(enabled)
    autoSpawnEnabled = enabled == true
end)

-- Never called: the server, not a client callback, decides when a dead player respawns.
exports("setAutoSpawnCallback", function(_cb) end)

exports("spawnPlayer", function(spawn, cb)
    if type(spawn) == "function" and cb == nil then
        spawn, cb = nil, spawn
    end
    if type(cb) == "function" and #pendingSpawnCallbacks < 16 then
        pendingSpawnCallbacks[#pendingSpawnCallbacks + 1] = cb
    end
    local requestedId = nil
    if type(spawn) == "string" then
        requestedId = spawn
    elseif type(spawn) == "table" and type(spawn.id) == "string" then
        requestedId = spawn.id
    end
    TriggerServerEvent("cta:spawn:fivemSpawn", requestedId)
end)

exports("forceRespawn", function()
    TriggerServerEvent("cta:spawn:requestRespawn")
end)

exports("isAutoSpawnEnabled", function()
    return autoSpawnEnabled
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-spawnmanager" then
        print("americasm-spawnmanager client v2 listener active")
    end
end)
