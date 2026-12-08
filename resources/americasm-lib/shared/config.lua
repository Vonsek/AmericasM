-- Shared developer toolkit configuration & utility helpers for americasm-lib.

CtaLibConfig = {
    debug = false,
    callbackTimeoutMs = 10000,
    defaultInteractKey = "E",
    defaultInteractRadius = 2.5,
    cityName = "Harbor City",
}

CtaLib = {}

function CtaLib.Clamp(val, minVal, maxVal)
    local n = tonumber(val) or minVal
    if n < minVal then
        return minVal
    end
    if n > maxVal then
        return maxVal
    end
    return n
end

function CtaLib.Distance3D(ax, ay, az, bx, by, bz)
    local dx = (tonumber(ax) or 0) - (tonumber(bx) or 0)
    local dy = (tonumber(ay) or 0) - (tonumber(by) or 0)
    local dz = (tonumber(az) or 0) - (tonumber(bz) or 0)
    return math.sqrt(dx * dx + dy * dy + dz * dz)
end

function CtaLib.Trim(str)
    if type(str) ~= "string" then
        return ""
    end
    local s = string.gsub(str, "^%s+", "")
    s = string.gsub(s, "%s+$", "")
    return s
end

function CtaLib.ValidateConfig(cfg, schema)
    if type(cfg) ~= "table" or type(schema) ~= "table" then
        return false, "config and schema must be tables"
    end
    for key, expectedType in pairs(schema) do
        local actual = type(cfg[key])
        if actual ~= expectedType then
            return false, "config key '" .. tostring(key) .. "' expected " .. tostring(expectedType) .. ", got " .. actual
        end
    end
    return true, nil
end
