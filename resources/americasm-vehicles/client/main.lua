-- Client-side vehicle keybinds & state tracker for americasm-vehicles.

local knownVehicles = {}

RegisterKeyMapping("+cta_vehicle_lock", "Lock / Unlock Personal Vehicle", "keyboard", "L")

RegisterCommand("+cta_vehicle_lock", function(src, args)
    TriggerServerEvent("cta:vehicles:toggleLock")
end, false)

RegisterNetEvent("cta:vehicles:spawned", function(info)
    if type(info) == "table" and info.net_id then
        knownVehicles[info.net_id] = info
        print("[Vehicles] Spawned " .. tostring(info.label or info.model) .. " #" .. tostring(info.net_id))
    end
end)

RegisterNetEvent("cta:vehicles:despawned", function(netId, reason)
    knownVehicles[netId] = nil
    print("[Vehicles] Despawned #" .. tostring(netId) .. " (" .. tostring(reason or "") .. ")")
end)

RegisterNetEvent("cta:vehicles:lockChanged", function(netId, locked)
    if knownVehicles[netId] then
        knownVehicles[netId].locked = (locked == true)
    end
    print("[Vehicles] #" .. tostring(netId) .. " -> " .. (locked and "LOCKED" or "UNLOCKED"))
end)

RegisterNetEvent("cta:vehicles:seatChanged", function(netId, playerId, seatIdx)
    print("[Vehicles] Player #" .. tostring(playerId) .. " -> vehicle #" .. tostring(netId) .. " seat " .. tostring(seatIdx))
end)

exports("getKnownVehicleCount", function()
    local n = 0
    for _ in pairs(knownVehicles) do
        n = n + 1
    end
    return n
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-vehicles" then
        print("americasm-vehicles client tracker active")
    end
end)
