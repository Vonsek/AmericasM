-- Server-side developer resource monitor & net-telemetry publisher (`/resmon`).

local startedAt = os.time()
local lastSampleAt = startedAt
local tickCount = 0
local tickSumMs = 0.0
local peakTickMs = 0.0
local resourceSamples = {} -- [resName] = { lastMs, peakMs, samples }
local history = {}
local lastSnapshotRequestAt = {} -- [playerId] = unixTimestamp
local SNAPSHOT_COOLDOWN_SECS = 2

local function parsePlayerId(raw)
    local n = tonumber(raw)
    if not ResmonIsFiniteNumber(n) or math.floor(n) ~= n then
        return nil
    end
    local pid = math.floor(n)
    if pid < 1 or pid > 65535 then
        return nil
    end
    return pid
end

local function hasResmonPermission(src)
    if src == 0 then
        return true
    end
    local pid = parsePlayerId(src)
    if pid == nil then
        return false
    end
    if exports["americasm-permissions"] ~= nil then
        local ok, allowed = pcall(function()
            return exports["americasm-permissions"]:IsAllowed(pid, "admin.resmon")
        end)
        if ok and allowed == true then
            return true
        end
    elseif type(IsPlayerAceAllowed) == "function" then
        local ok, allowed = pcall(IsPlayerAceAllowed, pid, "admin.resmon")
        if ok and allowed == true then
            return true
        end
    end
    return false
end

local function allowSnapshotRequest(pid)
    local now = os.time()
    local prev = lastSnapshotRequestAt[pid] or 0
    if now - prev < SNAPSHOT_COOLDOWN_SECS then
        return false
    end
    lastSnapshotRequestAt[pid] = now
    return true
end

local function countMapEntries(tbl)
    local n = 0
    for _ in pairs(tbl) do
        n = n + 1
    end
    return n
end

local function recordResourceSample(rawName, rawMs)
    local name = ResmonSanitizeName(rawName)
    local ms = tonumber(rawMs)
    if name == nil or not ResmonIsFiniteNumber(ms) or ms < 0.0 or ms > 10000.0 then
        return false, "invalid resource name or tick duration"
    end
    local entry = resourceSamples[name]
    if entry == nil then
        if countMapEntries(resourceSamples) >= ResmonConfig.maxTrackedResources then
            return false, "tracked resource limit reached"
        end
        entry = { lastMs = ms, peakMs = ms, samples = 1 }
        resourceSamples[name] = entry
    else
        entry.lastMs = ms
        if ms > entry.peakMs then
            entry.peakMs = ms
        end
        entry.samples = entry.samples + 1
    end
    return true, entry
end

local function buildSnapshot()
    local avgMs = (tickCount > 0) and (tickSumMs / tickCount) or 0.0
    local uptime = math.max(0, os.time() - startedAt)
    local resCount = countMapEntries(resourceSamples)
    local netTickMs = tonumber(GetStateBag("global", "net:tick_ms")) or avgMs
    local netPlayers = tonumber(GetStateBag("global", "net:player_count")) or 0
    if not ResmonIsFiniteNumber(netTickMs) then
        netTickMs = avgMs
    end
    if not ResmonIsFiniteNumber(netPlayers) then
        netPlayers = 0
    end
    return {
        avgTickMs = avgMs,
        peakTickMs = peakTickMs,
        netTickMs = netTickMs,
        playerCount = math.floor(netPlayers),
        resourceCount = resCount,
        uptimeSecs = uptime,
        warnThresholdMs = ResmonConfig.warnTickMs,
        sampledAt = os.time(),
    }
end

local function publishTelemetry()
    local snap = buildSnapshot()
    history[#history + 1] = snap
    if #history > ResmonConfig.maxHistorySamples then
        table.remove(history, 1)
    end
    GlobalState.resmon_telemetry = string.format(
        '{"avgTickMs":%.3f,"peakTickMs":%.3f,"netTickMs":%.3f,"playerCount":%d,"resourceCount":%d,"uptimeSecs":%d}',
        snap.avgTickMs,
        snap.peakTickMs,
        snap.netTickMs,
        snap.playerCount,
        snap.resourceCount,
        snap.uptimeSecs
    )
    return snap
end

-- /resmon [toggle|snapshot] (admin-only + rate-limited)
RegisterCommand("resmon", function(src, args)
    if not hasResmonPermission(src) then
        local pid = parsePlayerId(src)
        if pid ~= nil then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Resmon", "[DENIED] Missing permission: admin.resmon")
        end
        return
    end
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    if not allowSnapshotRequest(pid) then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Resmon", "[DENIED] Telemetry rate limit active (max 1 per 2s).")
        return
    end
    local sub = string.lower(tostring((args and args[1]) or "toggle"))
    local snap = publishTelemetry()
    if sub == "snapshot" then
        TriggerClientEvent("cta:resmon:snapshot", pid, snap)
        TriggerClientEvent("cta:ui:chatMessage", pid, "Resmon", FormatResmonSummary(snap))
    else
        TriggerClientEvent("cta:resmon:toggle", pid, snap)
    end
end, true)

RegisterNetEvent("cta:resmon:requestSnapshot", function()
    local pid = parsePlayerId(source)
    if pid == nil then
        return
    end
    if not hasResmonPermission(pid) then
        return
    end
    if not allowSnapshotRequest(pid) then
        return
    end
    TriggerClientEvent("cta:resmon:snapshot", pid, publishTelemetry())
end)

AddEventHandler("playerDropped", function(playerId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid ~= nil then
        lastSnapshotRequestAt[pid] = nil
    end
end)

OnTick(function(dtMs)
    if not ResmonConfig.enabled then
        return
    end
    local dt = tonumber(dtMs)
    if ResmonIsFiniteNumber(dt) and dt >= 0.0 and dt <= 10000.0 then
        tickCount = tickCount + 1
        tickSumMs = tickSumMs + dt
        if dt > peakTickMs then
            peakTickMs = dt
        end
    end
    local now = os.time()
    if now - lastSampleAt >= ResmonConfig.sampleIntervalSecs then
        lastSampleAt = now
        publishTelemetry()
    end
end)

exports("GetTelemetrySnapshot", function()
    return buildSnapshot()
end)

exports("RecordResourceSample", function(resName, ms)
    local ok, res = recordResourceSample(resName, ms)
    return { ok = ok, sample = ok and res or nil, error = (not ok) and res or nil }
end)

exports("GetSampleHistory", function()
    return history
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-resmon" then
        GlobalState.resmon_addon_enabled = ResmonConfig.enabled
        publishTelemetry()
        if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
            lib.callback.register("americasm:resmon:snapshot", function(src)
                if not hasResmonPermission(src) then
                    return { ok = false, error = "missing permission: admin.resmon" }
                end
                return { ok = true, snapshot = publishTelemetry() }
            end)
        end
        print("americasm-resmon v2 ready (/resmon live resource & net telemetry monitor)")
    end
end)
