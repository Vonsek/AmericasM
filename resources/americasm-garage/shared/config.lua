-- Shared configuration & plate/model sanitizers for the personal vehicle garage add-on.

GarageConfig = {
    enabled = true,
    defaultGarageId = "harbor_central",
    maxVehiclesPerPlayer = 12,
    -- Cars a player can buy at any garage with /garage buy <model>, paid from the bank. The car
    -- goes into that garage with a new plate; take it out with /garage spawn <plate>.
    forSale = {
        sanchez = 1200,
        sultan = 2500,
        granger = 3000,
        buffalo = 3500,
        comet = 6000,
    },
    garages = {
        harbor_central = { label = "Harbor Central Garage", x = -5365.0, y = 3468.0, z = 66.8, heading = 180.0 },
        roadside_lot = { label = "Harbor Roadside Parking", x = -5284.2, y = 3466.2, z = 65.9, heading = 90.0 },
        truck_route = { label = "Truck Route Parking", x = -5311.0, y = 3414.9, z = 65.4, heading = 270.0 },
    },
}

function SanitizePlate(raw)
    if type(raw) ~= "string" then
        return nil
    end
    local p = string.upper(string.gsub(raw, "%s+", ""))
    if #p < 2 or #p > 10 or string.match(p, "^[A-Z0-9%-]+$") == nil then
        return nil
    end
    return p
end

function SanitizeGarageVehicleModel(raw)
    if type(raw) ~= "string" then
        return nil
    end
    local m = string.lower(string.gsub(raw, "%s+", ""))
    if #m < 2 or #m > 48 or string.match(m, "^[%w_%-]+$") == nil then
        return nil
    end
    return m
end

function NormalizeGarageId(raw)
    if raw == nil then
        return GarageConfig.defaultGarageId
    end
    if type(raw) ~= "string" then
        return nil
    end
    local key = string.lower(string.gsub(raw, "%s+", ""))
    if GarageConfig.garages[key] == nil then
        return nil
    end
    return key
end

function GarageEscapeJson(str)
    local s = tostring(str or "")
    s = string.gsub(s, "\\", "\\\\")
    s = string.gsub(s, '"', '\\"')
    s = string.gsub(s, "[%c]", "")
    return s
end
