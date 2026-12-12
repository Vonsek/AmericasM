-- Server-authoritative race timer and checkpoint validation for example-race.
local activeRuns = {}
local leaderboard = {}

local function recordTime(playerId, elapsedSec)
    local name = "Player " .. tostring(playerId)
    leaderboard[#leaderboard + 1] = {
        name = name,
        seconds = elapsedSec,
    }
    table.sort(leaderboard, function(a, b)
        return a.seconds < b.seconds
    end)
    while #leaderboard > 5 do
        table.remove(leaderboard)
    end
end

RegisterNetEvent("example_race:start")
AddEventHandler("example_race:start", function()
    local src = source
    local startPos = RaceTrack.start
    if activeRuns[src] or not SetPlayerCoords(src, startPos.x, startPos.y, startPos.z) then
        return
    end

    activeRuns[src] = {
        checkpoint = 1,
        startedAt = os.time(),
    }

    TriggerClientEvent("example_race:setCheckpoint", src, 1, #RaceTrack.checkpoints)
    TriggerClientEvent("example_race:notify", src, RaceTrack.name .. ": " .. #RaceTrack.checkpoints .. " checkpoints.")
end)

RegisterNetEvent("example_race:cancel")
AddEventHandler("example_race:cancel", function()
    local src = source
    if activeRuns[src] then
        activeRuns[src] = nil
        TriggerClientEvent("example_race:clear", src)
        TriggerClientEvent("example_race:notify", src, "Race run cancelled.")
    end
end)

RegisterNetEvent("example_race:reachCheckpoint")
AddEventHandler("example_race:reachCheckpoint", function(cpIndex)
    local src = source
    local run = activeRuns[src]
    if not run or cpIndex ~= run.checkpoint then
        return
    end

    local cp = RaceTrack.checkpoints[cpIndex]
    if not cp then
        return
    end

    -- Server-side proximity verification (generous tolerance for network latency).
    local px, py, pz = GetPlayerCoords(src)
    if not px or not py or not pz then
        return
    end
    if RaceDistance3D(px, py, pz, cp.x, cp.y, cp.z) > RaceTrack.checkpointRadius then
        return
    end

    if cpIndex >= #RaceTrack.checkpoints then
        local elapsed = math.max(1, os.time() - run.startedAt)
        activeRuns[src] = nil
        recordTime(src, elapsed)
        TriggerClientEvent("example_race:clear", src)
        TriggerClientEvent(
            "example_race:notify",
            src,
            ("Player " .. src) .. " finished " .. RaceTrack.name .. " in " .. elapsed .. "s!"
        )
    else
        run.checkpoint = cpIndex + 1
        TriggerClientEvent("example_race:setCheckpoint", src, run.checkpoint, #RaceTrack.checkpoints)
        TriggerClientEvent("example_race:notify", src, "Checkpoint " .. cpIndex .. "/" .. #RaceTrack.checkpoints .. " cleared!")
    end
end)

RegisterNetEvent("example_race:getTop")
AddEventHandler("example_race:getTop", function()
    local src = source
    if #leaderboard == 0 then
        TriggerClientEvent("example_race:notify", src, "No recorded finishes yet. Run /race start!")
        return
    end
    -- Four HUD rows are visible. Pair short results, with first place at the top.
    local parts = {}
    for idx, entry in ipairs(leaderboard) do
        parts[idx] = "#" .. idx .. " " .. entry.name .. " (" .. entry.seconds .. "s)"
        if idx % 2 == 0 or idx == #leaderboard then
            local first = idx % 2 == 0 and idx - 1 or idx
            TriggerClientEvent("example_race:notify", src, table.concat(parts, " | ", first, idx))
        end
    end
end)

AddEventHandler("playerDropped", function(playerId)
    activeRuns[playerId] = nil
end)
