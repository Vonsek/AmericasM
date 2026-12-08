-- Client-side job HUD & route checkpoint tracker.

local clientJobState = {
    job = JobsConfig.defaultJob,
    label = "Unemployed",
    onDuty = false,
    vehicleModel = nil,
    checkpoint = nil,
}

RegisterNetEvent("cta:jobs:stateUpdated", function(st)
    if type(st) ~= "table" then
        return
    end
    clientJobState.job = tostring(st.job or JobsConfig.defaultJob)
    clientJobState.label = tostring(st.label or "Unemployed")
    clientJobState.onDuty = (st.onDuty == true)
    clientJobState.vehicleModel = st.vehicleModel
    clientJobState.checkpoint = st.checkpoint
    if ShowNotification then
        local dutyTag = clientJobState.onDuty and "ON DUTY" or "OFF DUTY"
        ShowNotification("Job: " .. clientJobState.label .. " (" .. dutyTag .. ")")
    end
    if clientJobState.checkpoint ~= nil and ShowHelpText then
        ShowHelpText("Route Target: " .. tostring(clientJobState.checkpoint.label or "Checkpoint"))
    end
end)

RegisterNetEvent("cta:jobs:vehicleApproved", function(info)
    if type(info) == "table" and ShowNotification then
        ShowNotification("Service vehicle ready: " .. tostring(info.model or "vehicle"))
    end
end)

exports("GetClientJobState", function()
    return clientJobState
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-jobs-starter" then
        print("americasm-jobs-starter client tracker ready")
    end
end)
