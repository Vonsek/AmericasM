-- Server-side routing bucket arena manager for example-deathmatch-buckets.
local participants = {}
local nextSpawnIdx = 1

local function updateArenaCount()
    local count = 0
    for _ in pairs(participants) do
        count = count + 1
    end
    SetStateBag("global", "dm:arena_players", count, true)
    return count
end

local function pickNextSpawn()
    local sp = DmArena.spawns[nextSpawnIdx]
    nextSpawnIdx = (nextSpawnIdx % #DmArena.spawns) + 1
    return sp
end

RegisterNetEvent("example_dm:join")
AddEventHandler("example_dm:join", function()
    local src = source
    if participants[src] then
        TriggerClientEvent("example_dm:notify", src, "You are already inside the Deathmatch arena (bucket " .. DmArena.bucket .. ").")
        return
    end

    local prevBucket = GetPlayerRoutingBucket(src) or 0
    if prevBucket ~= 0 then
        TriggerClientEvent("example_dm:notify", src, "Return to the main world before joining.")
        return
    end
    local px, py, pz = GetPlayerCoords(src)
    participants[src] = {
        prevBucket = prevBucket,
        returnX = px or DmArena.returnSpawn.x,
        returnY = py or DmArena.returnSpawn.y,
        returnZ = pz or DmArena.returnSpawn.z,
        kills = 0,
        deaths = 0,
    }

    SetPlayerRoutingBucket(src, DmArena.bucket)
    local sp = pickNextSpawn()
    SetPlayerCoords(src, sp.x, sp.y, sp.z)

    local total = updateArenaCount()
    TriggerClientEvent("example_dm:notify", src, "Joined Deathmatch Arena (bucket " .. DmArena.bucket .. "). Players in arena: " .. total)
end)

RegisterNetEvent("example_dm:leave")
AddEventHandler("example_dm:leave", function()
    local src = source
    local state = participants[src]
    if not state then
        TriggerClientEvent("example_dm:notify", src, "You are not in the Deathmatch arena.")
        return
    end

    participants[src] = nil
    SetPlayerRoutingBucket(src, state.prevBucket or 0)
    SetPlayerCoords(src, state.returnX, state.returnY, state.returnZ)

    updateArenaCount()
    TriggerClientEvent("example_dm:notify", src, "Returned to main world (bucket " .. (state.prevBucket or 0) .. ").")
end)

RegisterNetEvent("example_dm:score")
AddEventHandler("example_dm:score", function()
    local src = source
    local total = updateArenaCount()
    local state = participants[src]
    if state then
        TriggerClientEvent(
            "example_dm:notify",
            src,
            "Arena Bucket " .. DmArena.bucket .. " | Players: " .. total .. " | Your K/D: " .. state.kills .. "/" .. state.deaths
        )
    else
        TriggerClientEvent("example_dm:notify", src, "Arena Bucket " .. DmArena.bucket .. " | Active players: " .. total .. " (run /dm join)")
    end
end)

-- Track eliminations inside the arena and respawn the downed player at a fresh point.
AddEventHandler("playerDied", function(victimId, killerId)
    local vState = participants[victimId]
    if not vState then
        return
    end
    vState.deaths = vState.deaths + 1
    if killerId and killerId ~= victimId and participants[killerId] then
        participants[killerId].kills = participants[killerId].kills + 1
        TriggerClientEvent("example_dm:notify", killerId, "Elimination! Kills: " .. participants[killerId].kills)
    end
    local sp = pickNextSpawn()
    RevivePlayer(victimId, 100.0)
    SetPlayerCoords(victimId, sp.x, sp.y, sp.z)
end)

AddEventHandler("playerDropped", function(playerId)
    if participants[playerId] then
        participants[playerId] = nil
        updateArenaCount()
    end
end)

-- Never leave players in the example bucket when the resource reloads.
AddEventHandler("onResourceStop", function(name)
    if name ~= GetCurrentResourceName() then return end
    for id, state in pairs(participants) do
        if GetPlayerRoutingBucket(id) == DmArena.bucket then
            SetPlayerRoutingBucket(id, state.prevBucket)
            SetPlayerCoords(id, state.returnX, state.returnY, state.returnZ)
        end
    end
    participants = {}
    updateArenaCount()
end)
