-- Server-authoritative priority connection queue ready for `playerConnecting` deferrals.
-- Priority tiers: owner (1000) > admin (800) > vip (400) > default (100) + FIFO within tier.

local queueEntries = {}     -- array of { id, name, tier, priority, seq, enqueuedAt, deferrals }
local tierOverrides = {}    -- [identifier] = "owner" | "admin" | "vip" | "default"
local graceExpiresAt = {}   -- [identifier] = unixTimestamp
local activeCtaByPid = {}   -- [playerId] = verifiedCtaId
local lastGracePruneAt = os.time()
local nextSeq = 1

local function parsePlayerId(raw)
    local n = tonumber(raw)
    if not QueueIsFiniteNumber(n) then
        return nil
    end
    local pid = math.floor(n)
    if pid < 1 or pid > 65535 then
        return nil
    end
    return pid
end

local function hasAdminPermission(src, perm)
    if src == 0 then
        return true
    end
    local pid = parsePlayerId(src)
    if pid == nil then
        return false
    end
    if exports["americasm-permissions"] ~= nil then
        local ok, allowed = pcall(function()
            return exports["americasm-permissions"]:IsAllowed(pid, perm)
        end)
        if ok and allowed == true then
            return true
        end
    elseif type(IsPlayerAceAllowed) == "function" then
        local ok, allowed = pcall(IsPlayerAceAllowed, pid, perm)
        if ok and allowed == true then
            return true
        end
    end
    return false
end

local function resolveTierFor(identifier, srcPid)
    local override = tierOverrides[identifier]
    if override ~= nil then
        return override
    end
    if srcPid ~= nil and exports["americasm-permissions"] ~= nil then
        local ok, grp = pcall(function()
            return exports["americasm-permissions"]:GetGroup(srcPid)
        end)
        if ok then
            local normalized = NormalizeQueueTier(grp)
            if normalized ~= nil then
                return normalized
            end
        end
    end
    return "default"
end

local function sortQueue()
    table.sort(queueEntries, function(a, b)
        if a.priority ~= b.priority then
            return a.priority > b.priority
        end
        return a.seq < b.seq
    end)
end

local function syncQueueGlobalState()
    GlobalState.queue_length = #queueEntries
    GlobalState.queue_max = QueueConfig.maxQueue
end

local function findQueueIndex(identifier)
    for i = 1, #queueEntries do
        if queueEntries[i].id == identifier then
            return i
        end
    end
    return nil
end

local function enqueueCandidate(rawId, displayName, rawTier, deferrals, srcPid)
    local id = SanitizeQueueIdentifier(rawId)
    if id == nil then
        return false, "invalid queue identifier"
    end
    local existingIdx = findQueueIndex(id)
    if existingIdx ~= nil then
        return true, existingIdx
    end
    if #queueEntries >= QueueConfig.maxQueue then
        return false, "server queue is full (" .. tostring(QueueConfig.maxQueue) .. "/" .. tostring(QueueConfig.maxQueue) .. ")"
    end

    local tier = NormalizeQueueTier(rawTier) or resolveTierFor(id, srcPid)
    local prio = QueueConfig.tierPriorities[tier] or QueueConfig.tierPriorities.default
    local now = os.time()
    if graceExpiresAt[id] ~= nil and now <= graceExpiresAt[id] then
        prio = prio + QueueConfig.graceBonusPriority
    end

    local safeName = QueueEscapeJson(displayName or id)
    if #safeName > 48 then
        safeName = string.sub(safeName, 1, 48)
    end

    local entry = {
        id = id,
        name = safeName,
        tier = tier,
        priority = prio,
        seq = nextSeq,
        enqueuedAt = now,
        deferrals = deferrals,
    }
    nextSeq = nextSeq + 1
    queueEntries[#queueEntries + 1] = entry
    sortQueue()
    syncQueueGlobalState()

    local pos = findQueueIndex(id) or #queueEntries
    if type(deferrals) == "table" and type(deferrals.update) == "function" then
        pcall(function()
            deferrals.update(string.format(
                "Queued [%s]: position %d of %d",
                tier,
                pos,
                #queueEntries
            ))
        end)
    end
    return true, pos
end

local function dequeueCandidate(rawId)
    local id = SanitizeQueueIdentifier(rawId)
    if id == nil then
        return false
    end
    local idx = findQueueIndex(id)
    if idx == nil then
        return false
    end
    table.remove(queueEntries, idx)
    syncQueueGlobalState()
    return true
end

local function pruneExpiredGrace(now)
    for ident, exp in pairs(graceExpiresAt) do
        if not QueueIsFiniteNumber(exp) or now > exp then
            graceExpiresAt[ident] = nil
        end
    end
    lastGracePruneAt = now
end

local function processQueue(availableSlots)
    local slots = tonumber(availableSlots)
    if not QueueIsFiniteNumber(slots) then
        slots = 1
    end
    slots = math.floor(slots)
    if slots < 0 then
        slots = 0
    end

    local now = os.time()
    pruneExpiredGrace(now)
    -- Evict timed-out deferrals first.
    local i = 1
    while i <= #queueEntries do
        local entry = queueEntries[i]
        if now - entry.enqueuedAt >= QueueConfig.deferralTimeoutSecs then
            if type(entry.deferrals) == "table" and type(entry.deferrals.done) == "function" then
                pcall(function()
                    entry.deferrals.done("Connection queue timed out. Please reconnect.")
                end)
            end
            table.remove(queueEntries, i)
        else
            i = i + 1
        end
    end

    local admitted = {}
    while slots > 0 and #queueEntries > 0 do
        local nextEntry = table.remove(queueEntries, 1)
        slots = slots - 1
        admitted[#admitted + 1] = nextEntry.id
        if type(nextEntry.deferrals) == "table" and type(nextEntry.deferrals.done) == "function" then
            pcall(function()
                nextEntry.deferrals.done()
            end)
        end
    end

    -- Refresh position messages for remaining queued players.
    for idx = 1, #queueEntries do
        local entry = queueEntries[idx]
        if type(entry.deferrals) == "table" and type(entry.deferrals.update) == "function" then
            pcall(function()
                entry.deferrals.update(string.format(
                    "Queued [%s]: position %d of %d",
                    entry.tier,
                    idx,
                    #queueEntries
                ))
            end)
        end
    end
    syncQueueGlobalState()
    return admitted
end

-- Native connection deferral hook (`playerConnecting`).
-- Uses cryptographic Ed25519 `ctaId` (4th param or GetPlayerIdentifier), NEVER client-controlled playerName.
AddEventHandler("playerConnecting", function(playerName, _setKickReason, deferrals, ctaId)
    if not QueueConfig.enabled then
        return
    end
    local srcPid = parsePlayerId(source)
    local verifiedId = SanitizeQueueIdentifier(ctaId)
    if verifiedId == nil and srcPid ~= nil and type(GetPlayerIdentifier) == "function" then
        verifiedId = SanitizeQueueIdentifier(GetPlayerIdentifier(srcPid))
    end
    local ident
    local forcedTier = nil
    if verifiedId ~= nil then
        ident = verifiedId
        if srcPid ~= nil then
            activeCtaByPid[srcPid] = verifiedId
        end
    else
        -- Anonymous non-spoofable slot: never grants display-name priority or grace bonus.
        ident = "anon:" .. tostring(nextSeq)
        forcedTier = "default"
    end
    if type(deferrals) == "table" and type(deferrals.defer) == "function" then
        pcall(function()
            deferrals.defer()
        end)
    end
    local ok, posOrErr = enqueueCandidate(ident, playerName, forcedTier, deferrals, srcPid)
    if not ok then
        if type(deferrals) == "table" and type(deferrals.done) == "function" then
            pcall(function()
                deferrals.done(tostring(posOrErr))
            end)
        end
        return
    end
    local activePlayers = tonumber(GetStateBag("global", "net:player_count")) or 0
    if QueueIsFiniteNumber(activePlayers) and activePlayers < QueueConfig.maxServerSlots then
        processQueue(QueueConfig.maxServerSlots - math.floor(activePlayers))
    end
end)

local lastQueueProcessAt = 0

local function admitAvailableSlots()
    if #queueEntries == 0 then
        return
    end
    local activePlayers = tonumber(GetStateBag("global", "net:player_count")) or 0
    if QueueIsFiniteNumber(activePlayers) and activePlayers < QueueConfig.maxServerSlots then
        processQueue(QueueConfig.maxServerSlots - math.floor(activePlayers))
    end
end

AddEventHandler("playerDropped", function(playerId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid ~= nil then
        local ident = activeCtaByPid[pid]
        if ident == nil and type(GetPlayerIdentifier) == "function" then
            ident = SanitizeQueueIdentifier(GetPlayerIdentifier(pid))
        end
        activeCtaByPid[pid] = nil
        if ident ~= nil then
            dequeueCandidate(ident)
            graceExpiresAt[ident] = os.time() + QueueConfig.graceReconnectSecs
        end
    end
    admitAvailableSlots()
end)

OnTick(function(_dtMs)
    local now = os.time()
    if now - lastGracePruneAt >= 30 then
        pruneExpiredGrace(now)
    end
    if now - lastQueueProcessAt >= 2 then
        lastQueueProcessAt = now
        admitAvailableSlots()
    end
end)

-- /queue : shows current priority queue depth and capacity.
RegisterCommand("queue", function(src, _args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    TriggerClientEvent(
        "cta:ui:chatMessage",
        pid,
        "Queue",
        string.format("Queue: %d/%d waiting (max slots %d).", #queueEntries, QueueConfig.maxQueue, QueueConfig.maxServerSlots)
    )
    TriggerClientEvent("cta:queue:status", pid, {
        length = #queueEntries,
        maxQueue = QueueConfig.maxQueue,
        maxServerSlots = QueueConfig.maxServerSlots,
    })
end, false)

-- Admin /setprio <identifier> <owner|admin|vip|default>
RegisterCommand("setprio", function(src, args)
    if not hasAdminPermission(src, "admin.queue") then
        local pid = parsePlayerId(src)
        if pid ~= nil then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Queue", "[DENIED] Missing permission: admin.queue")
        end
        return
    end
    local id = SanitizeQueueIdentifier(args and args[1])
    local tier = NormalizeQueueTier(args and args[2])
    if id == nil or tier == nil then
        local pid = parsePlayerId(src)
        if pid ~= nil then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Queue", "Usage: /setprio <identifier> <owner|admin|vip|default>")
        end
        return
    end
    tierOverrides[id] = tier
    local pid = parsePlayerId(src)
    if pid ~= nil then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Queue", "Set queue priority for " .. id .. " to '" .. tier .. "'.")
    end
end, true)

exports("Enqueue", function(identifier, displayName, tier)
    local ok, res = enqueueCandidate(identifier, displayName, tier, nil, nil)
    return { ok = ok, position = ok and res or nil, error = (not ok) and res or nil }
end)

exports("Dequeue", function(identifier)
    return dequeueCandidate(identifier)
end)

exports("GetQueuePosition", function(identifier)
    local id = SanitizeQueueIdentifier(identifier)
    if id == nil then
        return nil
    end
    return findQueueIndex(id)
end)

exports("GetQueueSnapshot", function()
    local snap = {}
    for i = 1, #queueEntries do
        local e = queueEntries[i]
        snap[i] = {
            position = i,
            id = e.id,
            name = e.name,
            tier = e.tier,
            priority = e.priority,
        }
    end
    return snap
end)

exports("SetPriorityTier", function(identifier, tier)
    local id = SanitizeQueueIdentifier(identifier)
    local cleanTier = NormalizeQueueTier(tier)
    if id == nil or cleanTier == nil then
        return false
    end
    tierOverrides[id] = cleanTier
    return true
end)

exports("SetMaxQueue", function(newMax)
    local n = tonumber(newMax)
    if not QueueIsFiniteNumber(n) or math.floor(n) ~= n or n < 1 or n > 4096 then
        return false
    end
    QueueConfig.maxQueue = math.floor(n)
    syncQueueGlobalState()
    return true
end)

exports("GetMaxQueue", function()
    return QueueConfig.maxQueue
end)

exports("ProcessQueue", function(availableSlots)
    return processQueue(availableSlots)
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-queue" then
        GlobalState.queue_addon_enabled = QueueConfig.enabled
        syncQueueGlobalState()
        if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
            lib.callback.register("americasm:queue:status", function(_src)
                return {
                    length = #queueEntries,
                    maxQueue = QueueConfig.maxQueue,
                    maxServerSlots = QueueConfig.maxServerSlots,
                }
            end)
        end
        print("americasm-queue v2 ready (owner/admin/vip/default priority tiers, playerConnecting deferrals)")
    end
end)
