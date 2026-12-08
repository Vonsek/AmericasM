-- Client-side inventory state mirror & HUD toast notifications.

local localInventory = {
    items = {},
    slots = 0,
    maxSlots = InventoryConfig.maxSlots,
    weightGrams = 0,
    maxWeightGrams = InventoryConfig.maxWeightGrams,
}

RegisterNetEvent("cta:inventory:updated", function(payload)
    if type(payload) ~= "table" then
        return
    end
    localInventory.items = (type(payload.items) == "table") and payload.items or {}
    localInventory.slots = tonumber(payload.slots) or 0
    localInventory.maxSlots = tonumber(payload.maxSlots) or InventoryConfig.maxSlots
    localInventory.weightGrams = tonumber(payload.weightGrams) or 0
    localInventory.maxWeightGrams = tonumber(payload.maxWeightGrams) or InventoryConfig.maxWeightGrams
    if ShowNotification then
        ShowNotification(string.format(
            "Inventory updated (%d/%d slots, %.1f kg)",
            localInventory.slots,
            localInventory.maxSlots,
            localInventory.weightGrams / 1000.0
        ))
    end
end)

exports("GetLocalInventory", function()
    return localInventory
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-inventory" then
        print("americasm-inventory client mirror ready")
    end
end)
