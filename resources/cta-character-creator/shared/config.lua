-- Shared configuration for the modular RP-locked Character Creator add-on.

CreatorConfig = {
    enabled = true,
    isolateRoutingBucket = true,
    creatorBucketBase = 10000,
    starterCash = 500,
    starterBank = 5000,
    defaultCity = "Harbor City",
    maxNameLen = 32,
}

function ValidateCharacterName(firstName, lastName)
    if type(firstName) ~= "string" or type(lastName) ~= "string" then
        return false, "first and last name are required"
    end
    local f = string.gsub(string.gsub(firstName, "^%s+", ""), "%s+$", "")
    local l = string.gsub(string.gsub(lastName, "^%s+", ""), "%s+$", "")
    if #f == 0 or #l == 0 then
        return false, "first and last name must not be empty"
    end
    if #f > CreatorConfig.maxNameLen or #l > CreatorConfig.maxNameLen then
        return false, "name exceeds maximum length"
    end
    if string.find(f, '[%c"\\]') ~= nil or string.find(l, '[%c"\\]') ~= nil then
        return false, "name contains forbidden characters"
    end
    return true, f .. " " .. l
end

function ValidatePedModel(raw)
    if raw == nil then
        return true, "human_default"
    end
    if type(raw) ~= "string" then
        return false, "invalid ped model type"
    end
    local m = string.gsub(string.gsub(raw, "^%s+", ""), "%s+$", "")
    if #m == 0 or #m > 64 or string.match(m, "^[%w_%-:]+$") == nil then
        return false, "ped model contains forbidden characters"
    end
    return true, m
end

function EscapeJsonString(str)
    local s = tostring(str or "")
    s = string.gsub(s, "\\", "\\\\")
    s = string.gsub(s, '"', '\\"')
    s = string.gsub(s, "[%c]", "")
    return s
end
