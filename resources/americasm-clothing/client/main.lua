-- Blips and walk-in prompts for clothing stores, barbers and surgeons.

local RESOURCE = GetCurrentResourceName()
local blips, zones = {}, {}

local function clear()
    for _, b in ipairs(blips) do
        if type(b) == "table" and type(b.remove) == "function" then
            pcall(function() b:remove() end)
        end
    end
    if type(lib) == "table" and type(lib.target) == "table" and type(lib.target.removeZone) == "function" then
        for _, id in ipairs(zones) do
            pcall(lib.target.removeZone, id)
        end
    end
    blips, zones = {}, {}
end

local function place(shops)
    clear()
    for _, shop in ipairs(type(shops) == "table" and shops or {}) do
        if ClothingConfig.blips and type(lib.blips) == "table" and type(lib.blips.add) == "function" then
            blips[#blips + 1] = lib.blips.add({ x = shop.x, y = shop.y, z = shop.z, label = shop.name })
        end
        if type(lib.target) == "table" and type(lib.target.addSphereZone) == "function" then
            local id = lib.target.addSphereZone({
                coords = { x = shop.x, y = shop.y, z = shop.z },
                radius = math.min(shop.radius, 4.0),
                distance = 4.5,
                label = shop.name,
                drawMarker = true,
                prompt = "[E] " .. shop.name,
                options = {
                    {
                        name = "americasm_clothing_" .. shop.id,
                        label = shop.kind == "barber" and "Get a haircut"
                            or (shop.kind == "surgeon" and "Change body shape" or "Browse clothes"),
                        onSelect = function()
                            TriggerServerEvent("americasm-clothing:enter", shop.id)
                        end,
                    },
                },
            })
            if id ~= nil then
                zones[#zones + 1] = id
            end
        end
    end
end

AddEventHandler("onResourceStart", function(name)
    if name ~= RESOURCE then
        return
    end
    CreateThread(function()
        local shops = lib.callback.await("americasm-clothing:shops")
        place(shops)
    end)
end)

AddEventHandler("onResourceStop", function(name)
    if name == RESOURCE then
        clear()
    end
end)
