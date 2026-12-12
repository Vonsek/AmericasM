-- Server-authoritative courier job logic for example-job.
local onDuty = {}

local function dist3d(ax, ay, az, bx, by, bz)
    local dx = ax - bx
    local dy = ay - by
    local dz = az - bz
    return math.sqrt(dx * dx + dy * dy + dz * dz)
end

local function pickStopIndex(excludeIdx)
    local count = #CourierConfig.stops
    local idx = math.random(1, count)
    if excludeIdx and count > 1 and idx == excludeIdx then
        idx = (idx % count) + 1
    end
    return idx
end

RegisterNetEvent("example_job:start")
AddEventHandler("example_job:start", function()
    local src = source
    if onDuty[src] then
        local stop = CourierConfig.stops[onDuty[src].stopIdx]
        TriggerClientEvent("example_job:notify", src, "Already on duty. Next drop-off: " .. stop.label)
        return
    end

    local stopIdx = pickStopIndex(nil)
    onDuty[src] = {
        stopIdx = stopIdx,
        streak = 0,
        lastDeliverAt = os.time(),
    }
    TriggerClientEvent("example_job:assignStop", src, stopIdx)
    TriggerClientEvent("example_job:notify", src, "Courier shift started! Deliver to " .. CourierConfig.stops[stopIdx].label .. ".")
end)

RegisterNetEvent("example_job:deliver")
AddEventHandler("example_job:deliver", function()
    local src = source
    local job = onDuty[src]
    if not job then
        TriggerClientEvent("example_job:notify", src, "You are not on courier duty. Run /courier start.")
        return
    end

    local now = os.time()
    if (now - job.lastDeliverAt) < CourierConfig.cooldownSec then
        TriggerClientEvent("example_job:notify", src, "Please wait a few seconds before the next delivery.")
        return
    end

    local stop = CourierConfig.stops[job.stopIdx]
    local px, py, pz = GetPlayerCoords(src)
    if not px or not py or not pz then
        return
    end
    local distance = dist3d(px, py, pz, stop.x, stop.y, stop.z)
    if distance > CourierConfig.deliverRadius then
        TriggerClientEvent("example_job:notify", src, "Too far from " .. stop.label .. ".")
        return
    end

    local streak = math.min(CourierConfig.maxStreak, job.streak + 1)
    local payout = CourierConfig.basePayout + (streak - 1) * CourierConfig.streakBonus
    if not AddPlayerMoney(src, "cash", payout) then
        TriggerClientEvent("example_job:notify", src, "Payment unavailable. Retry at the same stop.")
        return
    end
    job.lastDeliverAt = now
    job.streak = streak

    local nextIdx = pickStopIndex(job.stopIdx)
    job.stopIdx = nextIdx
    local nextStop = CourierConfig.stops[nextIdx]

    TriggerClientEvent("example_job:assignStop", src, nextIdx)
    TriggerClientEvent(
        "example_job:notify",
        src,
        "Delivered! Paid $" .. payout .. " (streak " .. job.streak .. "x). Next: " .. nextStop.label .. "."
    )
end)

RegisterNetEvent("example_job:stop")
AddEventHandler("example_job:stop", function()
    local src = source
    if onDuty[src] then
        onDuty[src] = nil
        TriggerClientEvent("example_job:clearStop", src)
        TriggerClientEvent("example_job:notify", src, "Courier shift ended.")
    end
end)

AddEventHandler("playerDropped", function(playerId)
    onDuty[playerId] = nil
end)
