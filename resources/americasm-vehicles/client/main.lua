-- Client-side V2 vehicle keybinds, state tracker & Flat Industrial notifications for americasm-vehicles.

local knownVehicles = {}

local function notifyVeh(msg, kind)
    if type(lib) == "table" and type(lib.notify) == "function" then
        lib.notify({ title = "Vehicles", description = tostring(msg), type = kind or "info" })
    elseif ShowNotification then
        ShowNotification(tostring(msg))
    end
end

RegisterKeyMapping("+cta_vehicle_lock", "Lock / Unlock Personal Vehicle", "keyboard", "L")

RegisterCommand("+cta_vehicle_lock", function(_src, _args)
    TriggerServerEvent("cta:vehicles:toggleLock")
end, false)

RegisterNetEvent("cta:vehicles:spawned", function(info)
    if type(info) == "table" and info.net_id then
        knownVehicles[info.net_id] = info
        print("[Vehicles] Spawned " .. tostring(info.label or info.model) .. " #" .. tostring(info.net_id))
        notifyVeh("Spawned " .. tostring(info.label or info.model), "success")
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
    local label = locked and "LOCKED" or "UNLOCKED"
    print("[Vehicles] #" .. tostring(netId) .. " -> " .. label)
    notifyVeh("Vehicle " .. label, locked and "warn" or "success")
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
        print("americasm-vehicles client v2 tracker active")
    end
end)
