-- Shared configuration for modular starter RP jobs (unemployed, delivery, police, ems).

JobsConfig = {
    enabled = true,
    defaultJob = "unemployed",
    paycheckIntervalSecs = 300,
    checkpointCooldownSecs = 3,
    jobs = {
        unemployed = {
            label = "Unemployed",
            paycheck = 50,
            vehicleModel = nil,
            canToggleDuty = false,
            routes = {},
        },
        delivery = {
            label = "Parcel Delivery",
            paycheck = 220,
            vehicleModel = "delivery_van",
            canToggleDuty = true,
            routes = {
                { label = "Harbor Depot Dropoff", x = -5340.0, y = 3495.0, z = 66.8, radius = 6.0, reward = 125 },
                { label = "East Pier Warehouse", x = -5180.0, y = 3560.0, z = 67.2, radius = 6.0, reward = 140 },
                { label = "North Market Loading Bay", x = -5045.0, y = 3710.0, z = 68.5, radius = 6.0, reward = 160 },
            },
        },
        police = {
            label = "City Police",
            paycheck = 380,
            vehicleModel = "patrol_cruiser",
            canToggleDuty = true,
            routes = {
                { label = "Downtown Patrol Point", x = -5290.0, y = 3510.0, z = 67.0, radius = 8.0, reward = 90 },
                { label = "Waterfront Checkpoint", x = -5420.0, y = 3390.0, z = 66.2, radius = 8.0, reward = 95 },
            },
        },
        ems = {
            label = "Emergency Medical",
            paycheck = 360,
            vehicleModel = "ambulance_unit",
            canToggleDuty = true,
            routes = {
                { label = "Harbor Medical Standby", x = -5310.0, y = 3420.0, z = 67.0, radius = 8.0, reward = 100 },
                { label = "Northside Clinic Standby", x = -4920.0, y = 3810.0, z = 69.5, radius = 8.0, reward = 110 },
            },
        },
    },
}

function NormalizeJobId(raw)
    if type(raw) ~= "string" then
        return nil
    end
    local key = string.lower(string.gsub(raw, "%s+", ""))
    if #key == 0 or #key > 32 or string.match(key, "^[%w_]+$") == nil then
        return nil
    end
    if JobsConfig.jobs[key] == nil then
        return nil
    end
    return key
end

function JobsEscapeJson(str)
    local s = tostring(str or "")
    s = string.gsub(s, "\\", "\\\\")
    s = string.gsub(s, '"', '\\"')
    s = string.gsub(s, "[%c]", "")
    return s
end
