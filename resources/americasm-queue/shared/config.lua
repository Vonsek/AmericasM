-- Shared priority queue configuration for `americasm-queue` (owner / admin / vip / default).

QueueConfig = {
    enabled = true,
    maxQueue = 64,
    maxServerSlots = 64,
    graceReconnectSecs = 120,
    graceBonusPriority = 250,
    deferralTimeoutSecs = 180,
    tierPriorities = {
        owner = 1000,
        admin = 800,
        vip = 400,
        default = 100,
    },
}

function QueueIsFiniteNumber(v)
    return type(v) == "number" and v == v and v ~= math.huge and v ~= -math.huge
end

function NormalizeQueueTier(raw)
    if type(raw) ~= "string" then
        return nil
    end
    local key = string.lower(string.gsub(raw, "%s+", ""))
    if QueueConfig.tierPriorities[key] ~= nil then
        return key
    end
    return nil
end

function SanitizeQueueIdentifier(raw)
    if type(raw) ~= "string" then
        return nil
    end
    local s = string.gsub(string.gsub(raw, "^%s+", ""), "%s+$", "")
    if #s == 0 or #s > 64 or string.match(s, "^[%w_%-:.]+$") == nil then
        return nil
    end
    return s
end

function QueueEscapeJson(str)
    local s = tostring(str or "")
    s = string.gsub(s, "\\", "\\\\")
    s = string.gsub(s, '"', '\\"')
    s = string.gsub(s, "[%c]", "")
    return s
end
