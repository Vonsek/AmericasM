-- Shared item registry & capacity configuration for the server-authoritative inventory add-on.

InventoryConfig = {
    enabled = true,
    maxSlots = 30,
    maxWeightGrams = 50000,
    minQty = 1,
    maxQty = 100000,
    items = {
        water_bottle = { label = "Water Bottle", weightGrams = 500, stackable = true, maxStack = 20 },
        bread_loaf = { label = "Bread Loaf", weightGrams = 350, stackable = true, maxStack = 20 },
        bandage = { label = "Medical Bandage", weightGrams = 150, stackable = true, maxStack = 25 },
        medkit = { label = "First Aid Kit", weightGrams = 1800, stackable = true, maxStack = 5 },
        repair_kit = { label = "Vehicle Repair Kit", weightGrams = 3500, stackable = true, maxStack = 3 },
        radio_handset = { label = "Handheld Radio", weightGrams = 600, stackable = false, maxStack = 1 },
        id_card = { label = "Citizen ID Card", weightGrams = 20, stackable = false, maxStack = 1 },
        toolkit = { label = "Mechanic Toolkit", weightGrams = 4200, stackable = false, maxStack = 1 },
    },
}

function NormalizeInventoryItemId(raw)
    if type(raw) ~= "string" then
        return nil
    end
    local key = string.lower(string.gsub(raw, "%s+", ""))
    if #key == 0 or #key > 48 or string.match(key, "^[%w_]+$") == nil then
        return nil
    end
    if InventoryConfig.items[key] == nil then
        return nil
    end
    return key
end

function InventoryEscapeJson(str)
    local s = tostring(str or "")
    s = string.gsub(s, "\\", "\\\\")
    s = string.gsub(s, '"', '\\"')
    s = string.gsub(s, "[%c]", "")
    return s
end
