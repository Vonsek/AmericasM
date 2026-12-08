-- Client-side V2 inventory state mirror, [I] Flat Industrial NUI panel & 3D WorldProp [E] pickups.

local localInventory = {
    items = {},
    slots = 0,
    maxSlots = InventoryConfig.maxSlots,
    weightGrams = 0,
    maxWeightGrams = InventoryConfig.maxWeightGrams,
}
local dropTargets = {} -- [dropId] = targetZoneId

local function notifyInv(msg, kind)
    if type(lib) == "table" and type(lib.notify) == "function" then
        lib.notify({ title = "Inventory", description = tostring(msg), type = kind or "info" })
    elseif ShowNotification then
        ShowNotification(tostring(msg))
    end
end

local function openInventoryMenu()
    if type(lib) ~= "table" or type(lib.registerContext) ~= "function" then
        return
    end
    local options = {}
    for itemId, count in pairs(localInventory.items) do
        if count > 0 then
            local def = InventoryConfig.items[itemId]
            local label = (def and def.label) or itemId
            local grams = ((def and def.weightGrams) or 0) * count
            options[#options + 1] = {
                title = string.format("%s x%d", label, count),
                description = string.format("%.2f kg — click to drop 1 on ground", grams / 1000.0),
                onSelect = function()
                    TriggerServerEvent("cta:inventory:drop", itemId, 1)
                end,
            }
        end
    end
    table.sort(options, function(a, b)
        return a.title < b.title
    end)
    if #options == 0 then
        options[1] = { title = "Inventory Empty", description = "Visit a 24/7 Market to stock up.", disabled = true }
    end
    lib.registerContext({
        id = "americasm_inventory_grid",
        title = string.format(
            "Inventory (%d/%d slots · %.1f/%.1f kg)",
            localInventory.slots,
            localInventory.maxSlots,
            localInventory.weightGrams / 1000.0,
            localInventory.maxWeightGrams / 1000.0
        ),
        options = options,
    })
    lib.showContext("americasm_inventory_grid")
end

RegisterKeyMapping("+americasm_inventory", "Open Inventory", "keyboard", "I")

RegisterCommand("+americasm_inventory", function(_src, _args)
    if type(lib) == "table" and type(lib.getOpenContextMenu) == "function" then
        if lib.getOpenContextMenu() == "americasm_inventory_grid" then
            lib.hideContext(false)
            return
        end
    end
    openInventoryMenu()
end, false)

RegisterNetEvent("cta:inventory:updated", function(payload)
    if type(payload) ~= "table" then
        return
    end
    localInventory.items = (type(payload.items) == "table") and payload.items or {}
    localInventory.slots = tonumber(payload.slots) or 0
    localInventory.maxSlots = tonumber(payload.maxSlots) or InventoryConfig.maxSlots
    localInventory.weightGrams = tonumber(payload.weightGrams) or 0
    localInventory.maxWeightGrams = tonumber(payload.maxWeightGrams) or InventoryConfig.maxWeightGrams
    notifyInv(string.format(
        "Inventory updated (%d/%d slots, %.1f kg)",
        localInventory.slots,
        localInventory.maxSlots,
        localInventory.weightGrams / 1000.0
    ), "info")
end)

RegisterNetEvent("cta:inventory:dropSpawned", function(drop)
    if type(drop) ~= "table" or not drop.id then
        return
    end
    if type(lib) == "table" and type(lib.target) == "table" and type(lib.target.addSphereZone) == "function" then
        if dropTargets[drop.id] then
            lib.target.removeZone(dropTargets[drop.id])
        end
        local label = string.format("%s x%d", tostring(drop.label or drop.itemId), tonumber(drop.qty) or 1)
        dropTargets[drop.id] = lib.target.addSphereZone({
            coords = { x = drop.x, y = drop.y, z = drop.z },
            radius = 1.8,
            distance = 3.0,
            label = label,
            drawMarker = true,
            prompt = "[E] Pick up " .. label,
            options = {
                {
                    name = "pickup_drop",
                    label = "Pick up " .. label,
                    onSelect = function()
                        TriggerServerEvent("cta:inventory:pickup", drop.id)
                    end,
                },
            },
        })
    end
end)

RegisterNetEvent("cta:inventory:dropRemoved", function(dropId)
    local zid = dropTargets[dropId]
    if zid ~= nil then
        dropTargets[dropId] = nil
        if type(lib) == "table" and type(lib.target) == "table" and type(lib.target.removeZone) == "function" then
            lib.target.removeZone(zid)
        end
    end
end)

exports("GetLocalInventory", function()
    return localInventory
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-inventory" then
        print("americasm-inventory client v2 ready ([I] Flat Industrial panel + 3D WorldProp pickups)")
    end
end)
