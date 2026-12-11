-- Shared configuration & strict validators for the staff admin menu/command controller.

AdminMenuConfig = {
    enabled = true,
    toggleKey = "HOME", -- not F9/F10/F7: the game host uses those (panel, settings, first person)
    maxTeleportCoord = 16000.0,
    maxAuditEntries = 200,
    actionPermissions = {
        noclip = "admin.noclip",
        spectate = "admin.spectate",
        tpwp = "admin.tpwp",
        heal = "admin.heal",
        dv = "admin.dv",
        car = "admin.car",
    },
}

function AdminIsFiniteNumber(v)
    return type(v) == "number" and v == v and v ~= math.huge and v ~= -math.huge
end

function AdminSanitizeVehicleModel(raw)
    if type(raw) ~= "string" then
        return nil
    end
    local m = string.lower(string.gsub(raw, "%s+", ""))
    if #m < 2 or #m > 48 or string.match(m, "^[%w_%-]+$") == nil then
        return nil
    end
    return m
end

function AdminEscapeJson(str)
    local s = tostring(str or "")
    s = string.gsub(s, "\\", "\\\\")
    s = string.gsub(s, '"', '\\"')
    s = string.gsub(s, "[%c]", "")
    return s
end
