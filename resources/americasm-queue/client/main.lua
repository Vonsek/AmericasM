-- Client-side queue status mirror (V2 lib.notify integration).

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
    if type(lib) == "table" and type(lib.notify) == "function" then
        lib.notify({
            title = "Queue",
            description = string.format(
                "%d / %d waiting (max slots %d)",
                lastQueueStatus.length,
                lastQueueStatus.maxQueue,
                lastQueueStatus.maxServerSlots
            ),
            type = "info",
        })
    end
end)

exports("GetLastQueueStatus", function()
    return lastQueueStatus
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-queue" then
        print("americasm-queue client v2 status ready")
    end
end)
