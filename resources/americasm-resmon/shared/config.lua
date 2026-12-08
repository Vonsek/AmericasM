-- Shared configuration & telemetry formatting for the developer resource monitor (`/resmon`).

ResmonConfig = {
    enabled = true,
    sampleIntervalSecs = 5,
    warnTickMs = 0.5,
    maxTrackedResources = 64,
    maxHistorySamples = 60,
}

function ResmonIsFiniteNumber(v)
    return type(v) == "number" and v == v and v ~= math.huge and v ~= -math.huge
end

function ResmonSanitizeName(raw)
    if type(raw) ~= "string" then
        return nil
    end
    local s = string.gsub(string.gsub(raw, "^%s+", ""), "%s+$", "")
    if #s == 0 or #s > 64 or string.match(s, "^[%w_%-%.:]+$") == nil then
        return nil
    end
    return s
end

function ResmonEscapeJson(str)
    local s = tostring(str or "")
    s = string.gsub(s, "\\", "\\\\")
    s = string.gsub(s, '"', '\\"')
    s = string.gsub(s, "[%c]", "")
    return s
end

function FormatResmonSummary(snap)
    if type(snap) ~= "table" then
        return "Resmon: no telemetry"
    end
    return string.format(
        "Resmon | tick=%.2fms | peak=%.2fms | resources=%d | uptime=%ds",
        tonumber(snap.avgTickMs) or 0.0,
        tonumber(snap.peakTickMs) or 0.0,
        tonumber(snap.resourceCount) or 0,
        tonumber(snap.uptimeSecs) or 0
    )
end
