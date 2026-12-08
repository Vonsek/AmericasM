-- Client-side V2 garage blips, 3D markers, [E] lib.target Flat Industrial NUI garage menu & notifications.

local cachedVehicles = {}

local function notifyGarage(msg, kind)
    if type(lib) == "table" and type(lib.notify) == "function" then
        lib.notify({ title = "Garage", description = tostring(msg), type = kind or "info" })
    elseif ShowNotification then
        ShowNotification(tostring(msg))
    end
end

local function openGarageMenu(garageId, garageLabel)
    if type(lib) ~= "table" or type(lib.registerContext) ~= "function" then
        return
    end
    local options = {}
    for i = 1, #cachedVehicles do
        local v = cachedVehicles[i]
        local status = v.stored and "Stored" or "Outside"
        local lockStr = v.locked and "Locked" or "Unlocked"
        options[#options + 1] = {
            title = string.format("%s [%s] — %s", tostring(v.model), tostring(v.plate), status),
            description = string.format("Garage: %s | %s", tostring(v.garageId), lockStr),
            onSelect = function()
                if v.stored then
                    TriggerServerEvent("cta:garage:spawn", v.plate, garageId)
                else
                    TriggerServerEvent("cta:garage:store", v.plate, garageId)
                end
            end,
        }
    end
    if #options == 0 then
        options[1] = {
            title = "No Personal Vehicles Stored",
            description = "Register or purchase a vehicle to access it here.",
            disabled = true,
        }
    end
    lib.registerContext({
        id = "americasm_garage_menu",
        title = tostring(garageLabel or "Personal Garage"),
        options = options,
    })
    lib.showContext("americasm_garage_menu")
end

local function registerGarageZones()
    if type(lib) ~= "table" or type(GarageConfig.garages) ~= "table" then
        return
    end
    for garageId, spot in pairs(GarageConfig.garages) do
        local label = tostring(spot.label or garageId)
        if type(lib.blips) == "table" and type(lib.blips.add) == "function" then
            lib.blips.add({ x = spot.x, y = spot.y, z = spot.z, label = label })
        end
        if type(lib.target) == "table" and type(lib.target.addSphereZone) == "function" then
            lib.target.addSphereZone({
                coords = { x = spot.x, y = spot.y, z = spot.z },
                radius = 3.5,
                distance = 4.5,
                label = label,
                drawMarker = true,
                prompt = "[E] " .. label,
                options = {
                    {
                        name = "open_garage",
                        label = "Open " .. label,
                        onSelect = function()
                            openGarageMenu(garageId, label)
                        end,
                    },
                },
            })
        end
    end
end

RegisterNetEvent("cta:garage:listUpdated", function(list)
    if type(list) == "table" then
        cachedVehicles = list
    end
end)

RegisterNetEvent("cta:garage:spawned", function(info)
    if type(info) == "table" then
        notifyGarage("Spawned " .. tostring(info.model or "vehicle") .. " [" .. tostring(info.plate or "") .. "]", "success")
    end
end)

RegisterNetEvent("cta:garage:stored", function(info)
    if type(info) == "table" then
        notifyGarage("Stored vehicle [" .. tostring(info.plate or "") .. "]", "info")
    end
end)

RegisterNetEvent("cta:garage:lockChanged", function(info)
    if type(info) == "table" then
        local state = (info.locked == true) and "LOCKED" or "UNLOCKED"
        notifyGarage("Vehicle [" .. tostring(info.plate or "") .. "] " .. state, info.locked and "warn" or "success")
    end
end)

exports("GetCachedGarageVehicles", function()
    return cachedVehicles
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-garage" then
        registerGarageZones()
        print("americasm-garage client v2 controller ready (blips, 3D markers, lib.target NUI)")
    end
end)
