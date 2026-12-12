-- Server-side custom map prop placement & catalog broadcaster for example-custom-content.
local spawnedPropIds = {}

local function clearSpawnedProps()
    local removed = 0
    for i = #spawnedPropIds, 1, -1 do
        local netId = spawnedPropIds[i]
        if netId then
            DeleteWorldProp(netId)
            removed = removed + 1
        end
        spawnedPropIds[i] = nil
    end
    return removed
end

RegisterNetEvent("example_custom:spawnProps")
AddEventHandler("example_custom:spawnProps", function()
    local src = source
    if not IsPlayerAceAllowed(src, "example.props") then
        TriggerClientEvent("example_custom:notify", src, "Requires example.props permission.")
        return
    end
    if #spawnedPropIds > 0 then
        TriggerClientEvent("example_custom:notify", src, "Custom map props are already spawned (" .. #spawnedPropIds .. " active).")
        return
    end

    local count = 0
    for _, prop in ipairs(CustomContentCatalog.mapProps) do
        local netId = SpawnWorldProp(prop.model, prop.x, prop.y, prop.z, math.rad(prop.heading or 0.0), { frozen = true })
        if netId then
            spawnedPropIds[#spawnedPropIds + 1] = netId
            count = count + 1
        end
    end
    TriggerClientEvent("example_custom:notify", src, "Requested " .. count .. " map prop(s) from example-custom-content.")
end)

RegisterNetEvent("example_custom:clearProps")
AddEventHandler("example_custom:clearProps", function()
    local src = source
    if not IsPlayerAceAllowed(src, "example.props") then
        TriggerClientEvent("example_custom:notify", src, "Requires example.props permission.")
        return
    end
    local removed = clearSpawnedProps()
    TriggerClientEvent("example_custom:notify", src, "Cleared " .. removed .. " custom map prop(s).")
end)

AddEventHandler("onResourceStop", function(resName)
    if resName == GetCurrentResourceName() then
        clearSpawnedProps()
    end
end)
