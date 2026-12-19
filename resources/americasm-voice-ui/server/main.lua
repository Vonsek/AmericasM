-- Server-side Proximity & Radio Voice state coordinator for americasm-voice-ui.

local playerVoiceState = {} -- [playerId] = { rangeId, meters, radioFreq, rangeLocked, lockReason }

local function isFiniteInRange(n, lo, hi)
    return type(n) == "number" and n == n and n >= lo and n <= hi
end

local function parsePlayerId(raw)
    local n = tonumber(raw)
    if not isFiniteInRange(n, 1, 65535) or math.floor(n) ~= n then
        return nil
    end
    return math.floor(n)
end

local function globalLockedRangeSpec()
    if type(VoiceUiConfig.lockedRange) == "string" and VoiceUiConfig.lockedRange ~= "" then
        return FindVoiceRangeById(VoiceUiConfig.lockedRange)
    end
    return nil
end

local function ensureVoiceState(playerId)
    local pid = parsePlayerId(playerId)
    if pid == nil then
        return nil
    end
    if playerVoiceState[pid] == nil then
        local lockedSpec = globalLockedRangeSpec()
        local def = lockedSpec or VoiceUiConfig.ranges[VoiceUiConfig.defaultRangeIndex]
        playerVoiceState[pid] = {
            rangeId = def.id,
            meters = def.meters,
            radioFreq = 0,
            rangeLocked = lockedSpec ~= nil,
            lockReason = lockedSpec ~= nil and "voice range is locked by server policy" or nil,
            carStation = "off",
        }
    end
    return playerVoiceState[pid]
end

local function syncPlayerVoice(pid, opts)
    local st = ensureVoiceState(pid)
    if st == nil then
        return
    end
    local bag = "player:" .. tostring(pid)
    SetStateBag(bag, "player:voice_mode", st.rangeId, true)
    -- Server-only key: the server relays this player's proximity voice at this range whatever
    -- range the client claims.
    SetStateBag(bag, "voice:range", st.rangeId, true)
    SetStateBag(bag, "voice:radio_freq", st.radioFreq, true)
    SetStateBag(bag, "player:voice_range_locked", st.rangeLocked == true, true)
    SetStateBag(bag, "voice:car_station", st.carStation or "off", true)
    local payload = {
        range_id = st.rangeId,
        meters = st.meters,
        radio_freq = st.radioFreq,
        locked = st.rangeLocked == true,
        car_station = st.carStation or "off",
    }
    if type(opts) == "table" then
        if opts.denied == true then
            payload.denied = true
            payload.reason = tostring(opts.reason or st.lockReason or "voice range change denied")
        end
    end
    TriggerClientEvent("cta:voice:stateUpdated", pid, payload)
end

-- checkPolicy = true for player-initiated changes; server exports may override policy.
local function setPlayerRange(playerId, rangeId, checkPolicy)
    local pid = parsePlayerId(playerId)
    if pid == nil then
        return false, "invalid player id"
    end
    local st = ensureVoiceState(pid)
    local spec = FindVoiceRangeById(rangeId)
    if spec == nil then
        local msg = "invalid voice range (use whisper, normal, or shout)"
        if checkPolicy == true then
            syncPlayerVoice(pid, { denied = true, reason = msg })
        end
        return false, msg
    end
    if checkPolicy == true then
        local globalSpec = globalLockedRangeSpec()
        if globalSpec ~= nil and spec.id ~= globalSpec.id then
            local msg = "voice range is locked to " .. globalSpec.label .. " by server policy"
            st.rangeId = globalSpec.id
            st.meters = globalSpec.meters
            st.rangeLocked = true
            st.lockReason = msg
            syncPlayerVoice(pid, { denied = true, reason = msg })
            return false, msg
        end
        if st.rangeLocked == true and spec.id ~= st.rangeId then
            local msg = st.lockReason or "voice range is locked by server policy"
            syncPlayerVoice(pid, { denied = true, reason = msg })
            return false, msg
        end
    end
    st.rangeId = spec.id
    st.meters = spec.meters
    syncPlayerVoice(pid)
    return true, spec.label .. " (" .. tostring(spec.meters) .. "m)"
end

local function setPlayerRangeLocked(playerId, locked, rangeId, reason)
    local pid = parsePlayerId(playerId)
    if pid == nil then
        return false, "invalid player id"
    end
    local st = ensureVoiceState(pid)
    if rangeId ~= nil then
        local spec = FindVoiceRangeById(rangeId)
        if spec == nil then
            return false, "invalid voice range (use whisper, normal, or shout)"
        end
        st.rangeId = spec.id
        st.meters = spec.meters
    end
    st.rangeLocked = (locked == true)
    if st.rangeLocked then
        st.lockReason = (type(reason) == "string" and reason ~= "") and reason
            or "voice range is locked by server policy"
    else
        st.lockReason = nil
    end
    syncPlayerVoice(pid)
    return true, st.rangeLocked and ("locked to " .. st.rangeId) or "unlocked"
end

local function canUseRadioChannel(pid, freq)
    local list = VoiceUiConfig.restrictedChannels
    if freq == 0 or type(list) ~= "table" then
        return true
    end
    for i = 1, #list do
        local r = list[i]
        if type(r) == "table" and freq >= (tonumber(r.min) or 1) and freq <= (tonumber(r.max) or 0) then
            return type(r.permission) == "string" and lib.isAllowed(pid, r.permission)
        end
    end
    return true
end

local function radioRequiresItem()
    local raw = GetConvar("amvoice_radio_requires_item", "")
    if raw == nil or raw == "" then
        return VoiceUiConfig.radioRequiresItem == true
    end
    raw = string.lower(tostring(raw))
    return raw == "true" or raw == "1" or raw == "yes" or raw == "on"
end

-- Asks each inventory in turn whether the player holds a radio item and ORs the answers.
-- Fails closed: an inventory that is not running, or whose call errors, counts as no radio.
local function playerHasRadioItem(pid)
    local items = VoiceUiConfig.radioItems
    if type(items) ~= "table" or #items == 0 then
        items = { "radio_handset" }
    end
    local function anyItem(check)
        for i = 1, #items do
            local ok, has = pcall(check, items[i])
            if ok and has == true then
                return true
            end
        end
        return false
    end
    -- americasm-inventory: HasItem(src, item, qty)
    if anyItem(function(item)
        return exports["americasm-inventory"]:HasItem(pid, item, 1)
    end) then
        return true
    end
    -- asx-inventory: pockets id from PlayerInventoryId(src), then GetItemCount(invId, item)
    local okInv, invId = pcall(function()
        return exports["asx-inventory"]:PlayerInventoryId(pid)
    end)
    if okInv and invId ~= nil and anyItem(function(item)
        return (tonumber(exports["asx-inventory"]:GetItemCount(invId, item)) or 0) > 0
    end) then
        return true
    end
    -- americasm-oxinventory: GetItemCount(src, item)
    return anyItem(function(item)
        return (tonumber(exports["americasm-oxinventory"]:GetItemCount(pid, item)) or 0) > 0
    end)
end

-- checkAccess = true for player-initiated changes; server exports may assign any channel.
local function setPlayerRadio(playerId, freq, checkAccess)
    local pid = parsePlayerId(playerId)
    local n = tonumber(freq)
    if pid == nil or not isFiniteInRange(n, 0, VoiceUiConfig.maxRadioFreq) or math.floor(n) ~= n then
        return false, "invalid radio frequency (must be integer 0.." .. tostring(VoiceUiConfig.maxRadioFreq) .. ")"
    end
    local f = math.floor(n)
    if checkAccess == true and not canUseRadioChannel(pid, f) then
        return false, "radio channel " .. tostring(f) .. " is restricted"
    end
    if checkAccess == true and f ~= 0 and radioRequiresItem() and not playerHasRadioItem(pid) then
        return false, "you need a radio to use radio channels"
    end
    local st = ensureVoiceState(pid)
    st.radioFreq = f
    syncPlayerVoice(pid)
    if f == 0 then
        return true, "Radio turned OFF (3D proximity active)"
    end
    return true, "Radio tuned to channel " .. tostring(f)
end

-- /radio [freq|off] — no args opens the client Radio UI.
RegisterCommand("radio", function(src, args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    local raw = args and args[1]
    if raw == nil or tostring(raw) == "" then
        TriggerClientEvent("cta:voice:openRadio", pid)
        return
    end
    local freq = (string.lower(tostring(raw)) == "off") and 0 or tonumber(raw)
    local ok, msg = setPlayerRadio(pid, freq, true)
    TriggerClientEvent("cta:ui:chatMessage", pid, "Voice", (ok and "[OK] " or "[ERROR] ") .. tostring(msg))
    if not ok then
        TriggerClientEvent("cta:voice:radioResult", pid, false, tostring(msg))
    end
end, false)

-- /voicerange <whisper|normal|shout>
RegisterCommand("voicerange", function(src, args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    local ok, msg = setPlayerRange(pid, args and args[1], true)
    TriggerClientEvent("cta:ui:chatMessage", pid, "Voice", (ok and "Voice range: " or "[ERROR] ") .. tostring(msg))
end, false)

RegisterNetEvent("cta:voice:setRange", function(rangeId)
    local pid = parsePlayerId(source)
    if pid ~= nil then
        if type(lib) == "table" and type(lib.throttle) == "function" and not lib.throttle("voice:range", pid, 6, 2) then
            return
        end
        setPlayerRange(pid, rangeId, true)
    end
end)

RegisterNetEvent("cta:voice:setRadio", function(freq)
    local pid = parsePlayerId(source)
    if pid == nil then
        return
    end
    if type(lib) == "table" and type(lib.throttle) == "function" and not lib.throttle("voice:radio", pid, 6, 2) then
        TriggerClientEvent("cta:voice:radioResult", pid, false, "Wait a moment before changing the radio channel again.")
        return
    end
    local ok, msg = setPlayerRadio(pid, freq, true)
    TriggerClientEvent("cta:voice:radioResult", pid, ok, tostring(msg))
end)

RegisterNetEvent("cta:voice:requestSync", function()
    local pid = parsePlayerId(source)
    if pid ~= nil then
        if type(lib) == "table" and type(lib.throttle) == "function" and not lib.throttle("voice:sync", pid, 4, 1) then
            return
        end
        syncPlayerVoice(pid)
    end
end)

AddEventHandler("playerJoining", function(playerId)
    local pid = parsePlayerId(playerId or source)
    if pid ~= nil then
        syncPlayerVoice(pid)
    end
end)

RegisterNetEvent("cta:voice:setCarStation", function(stationId)
    local pid = parsePlayerId(source)
    if pid == nil then
        return
    end
    if type(lib) == "table" and type(lib.throttle) == "function" and not lib.throttle("voice:car_station", pid, 8, 2) then
        return
    end
    local station = FindVehicleStationById(stationId)
    if station == nil or station.action == "comms" then
        return
    end
    -- The car radio belongs to the car: only a player sitting in one may tune it.
    local inCar = false
    if type(IsPlayerInVehicle) == "function" then
        local okV, seated = pcall(IsPlayerInVehicle, pid)
        inCar = okV and seated == true
    end
    if not inCar then
        return
    end
    local st = ensureVoiceState(pid)
    st.carStation = station.id
    syncPlayerVoice(pid)
end)

-- Phone calls: one-to-one, server-routed. The server relays a caller's voice to the other
-- party at any distance only while both players' `voice:call` bags name each other, so a call
-- that still rings carries no audio and either side hanging up stops it for both.
local calls = {} -- [playerId] = { peer = id, state = "ringing" | "active", outgoing = bool }

local function setCallBag(pid, peer)
    SetStateBag("player:" .. tostring(pid), "voice:call", peer or 0, true)
end

local function callPayload(pid)
    local c = calls[pid]
    if c == nil then
        return { state = "idle" }
    end
    return { state = c.state, peer = c.peer, outgoing = c.outgoing == true }
end

local function notifyCall(pid, reason)
    local payload = callPayload(pid)
    payload.reason = reason
    TriggerClientEvent("cta:voice:callState", pid, payload)
    TriggerEvent("americasm:voice:callChanged", pid, payload)
end

local function playerOnline(pid)
    if type(GetPlayerName) ~= "function" then
        return true
    end
    local ok, name = pcall(GetPlayerName, pid)
    return ok and name ~= nil and name ~= ""
end

local function endCall(playerId, reason)
    local pid = parsePlayerId(playerId)
    if pid == nil or calls[pid] == nil then
        return false, "not in a call"
    end
    local peer = calls[pid].peer
    calls[pid] = nil
    setCallBag(pid, 0)
    notifyCall(pid, reason or "ended")
    if calls[peer] ~= nil and calls[peer].peer == pid then
        calls[peer] = nil
        setCallBag(peer, 0)
        notifyCall(peer, reason or "ended")
    end
    return true, "call ended"
end

local RING_TIMEOUT_MS = 30000
local RING_COOLDOWN_SECONDS = 10
local lastRing = {} -- ["caller:callee"] = os.time() of the last ring

local function startCall(callerId, calleeId)
    local caller, callee = parsePlayerId(callerId), parsePlayerId(calleeId)
    if caller == nil or callee == nil or caller == callee then
        return false, "invalid player id"
    end
    if not playerOnline(callee) then
        return false, "player " .. tostring(callee) .. " is not online"
    end
    if calls[caller] ~= nil then
        return false, "you are already in a call"
    end
    if calls[callee] ~= nil then
        return false, "line busy"
    end
    local pairKey = caller .. ":" .. callee
    local now = os.time()
    if lastRing[pairKey] ~= nil and now - lastRing[pairKey] < RING_COOLDOWN_SECONDS then
        return false, "wait a moment before calling them again"
    end
    lastRing[pairKey] = now
    local mine = { peer = callee, state = "ringing", outgoing = true }
    calls[caller] = mine
    calls[callee] = { peer = caller, state = "ringing", outgoing = false }
    -- An unanswered call stops ringing after a while.
    if type(SetTimeout) == "function" then
        SetTimeout(RING_TIMEOUT_MS, function()
            if calls[caller] == mine and mine.state == "ringing" then
                endCall(caller, "no answer")
            end
        end)
    end
    -- Only the caller names the callee: no audio until the callee answers.
    setCallBag(caller, callee)
    notifyCall(caller, "ringing")
    notifyCall(callee, "incoming")
    return true, "calling " .. tostring(callee)
end

local function acceptCall(playerId)
    local pid = parsePlayerId(playerId)
    local c = pid and calls[pid]
    if c == nil or c.state ~= "ringing" or c.outgoing then
        return false, "no incoming call"
    end
    local peer = calls[c.peer]
    if peer == nil or peer.peer ~= pid then
        calls[pid] = nil
        return false, "the caller hung up"
    end
    lastRing[c.peer .. ":" .. pid] = nil -- an answered call is not spam
    c.state = "active"
    peer.state = "active"
    setCallBag(pid, c.peer)
    setCallBag(c.peer, pid)
    notifyCall(pid, "connected")
    notifyCall(c.peer, "connected")
    return true, "call connected"
end

local function callThrottled(pid)
    return type(lib) == "table" and type(lib.throttle) == "function" and not lib.throttle("voice:call", pid, 6, 3)
end

local function callReply(pid, ok, msg)
    TriggerClientEvent("cta:ui:chatMessage", pid, "Phone", (ok and "[OK] " or "[ERROR] ") .. tostring(msg))
end

-- /call <id>, /answer, /hangup
RegisterCommand("call", function(src, args)
    local pid = parsePlayerId(src)
    if pid == nil or callThrottled(pid) then
        return
    end
    callReply(pid, startCall(pid, args and args[1]))
end, false)

RegisterCommand("answer", function(src)
    local pid = parsePlayerId(src)
    if pid == nil or callThrottled(pid) then
        return
    end
    callReply(pid, acceptCall(pid))
end, false)

RegisterCommand("hangup", function(src)
    local pid = parsePlayerId(src)
    if pid == nil or callThrottled(pid) then
        return
    end
    callReply(pid, endCall(pid, "hung up"))
end, false)

RegisterNetEvent("cta:voice:callStart", function(target)
    local pid = parsePlayerId(source)
    if pid ~= nil and not callThrottled(pid) then
        local ok, msg = startCall(pid, target)
        if not ok then
            TriggerClientEvent("cta:voice:callState", pid, { state = "idle", reason = msg })
        end
    end
end)

RegisterNetEvent("cta:voice:callAnswer", function()
    local pid = parsePlayerId(source)
    if pid ~= nil and not callThrottled(pid) then
        acceptCall(pid)
    end
end)

RegisterNetEvent("cta:voice:callHangup", function()
    local pid = parsePlayerId(source)
    if pid ~= nil and not callThrottled(pid) then
        endCall(pid, "hung up")
    end
end)

AddEventHandler("playerDropped", function(playerId)
    local pid = parsePlayerId(playerId or source)
    if pid ~= nil then
        endCall(pid, "disconnected")
        playerVoiceState[pid] = nil
        for key in pairs(lastRing) do
            local a, b = key:match("^(%d+):(%d+)$")
            if tonumber(a) == pid or tonumber(b) == pid then
                lastRing[key] = nil
            end
        end
    end
end)

exports("StartCall", function(caller, callee)
    local ok, msg = startCall(caller, callee)
    return { ok = ok, message = msg }
end)

exports("AcceptCall", function(src)
    local ok, msg = acceptCall(src)
    return { ok = ok, message = msg }
end)

exports("EndCall", function(src)
    local ok, msg = endCall(src, "ended by server")
    return { ok = ok, message = msg }
end)

exports("GetCall", function(src)
    local pid = parsePlayerId(src)
    if pid == nil then
        return { state = "idle" }
    end
    return callPayload(pid)
end)

exports("GetPlayerVoiceState", function(src)
    return ensureVoiceState(src)
end)

exports("SetPlayerRange", function(src, rangeId)
    local ok, msg = setPlayerRange(src, rangeId, false)
    return { ok = ok, message = msg }
end)

exports("SetPlayerRangeLocked", function(src, locked, rangeId, reason)
    local ok, msg = setPlayerRangeLocked(src, locked, rangeId, reason)
    return { ok = ok, message = msg }
end)

exports("SetPlayerRadio", function(src, freq)
    local ok, msg = setPlayerRadio(src, freq, false)
    return { ok = ok, message = msg }
end)

local radioCallbackRegistered = false
local function registerRadioCallbacks()
    if radioCallbackRegistered then
        return
    end
    if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
        radioCallbackRegistered = true
        lib.callback.register("americasm:voice:setRadio", function(src, freq)
            local pid = parsePlayerId(src)
            if pid ~= nil and not lib.throttle("voice:radio", pid, 6, 2) then
                return { ok = false, message = "Wait a moment before changing the radio channel again." }
            end
            local ok, msg = setPlayerRadio(src, freq, true)
            return { ok = ok, message = msg }
        end)
    end
end
registerRadioCallbacks()

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-voice-ui" then
        GlobalState.voice_ui_enabled = VoiceUiConfig.enabled
        registerRadioCallbacks()
        print("americasm-voice-ui v2 ready (Whisper/Normal/Shout + /radio channel HUD)")
    end
end)

AddEventHandler("onResourceStop", function(resName)
    if resName == "americasm-voice-ui" then
        for pid, c in pairs(calls) do
            if c.state == "active" or c.outgoing then
                setCallBag(pid, 0)
            end
        end
        calls = {}
        playerVoiceState = {}
    end
end)
