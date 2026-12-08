-- Client-side queue status mirror.

local lastQueueStatus = {
    length = 0,
    maxQueue = QueueConfig.maxQueue,
    maxServerSlots = QueueConfig.maxServerSlots,
}

RegisterNetEvent("cta:queue:status", function(st)
    if type(st) ~= "table" then
        return
    end
    lastQueueStatus.length = tonumber(st.length) or 0
    lastQueueStatus.maxQueue = tonumber(st.maxQueue) or QueueConfig.maxQueue
    lastQueueStatus.maxServerSlots = tonumber(st.maxServerSlots) or QueueConfig.maxServerSlots
end)

exports("GetLastQueueStatus", function()
    return lastQueueStatus
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-queue" then
        print("americasm-queue client status ready")
    end
end)
