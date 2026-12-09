-- Server-side Proximity & Radio Voice state coordinator for americasm-voice-ui.

local playerVoiceState = {} -- [playerId] = { rangeId, meters, radioFreq }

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

local function ensureVoiceState(playerId)
    local pid = parsePlayerId(playerId)
    if pid == nil then
        return nil
    end
    if playerVoiceState[pid] == nil then
        local def = VoiceUiConfig.ranges[VoiceUiConfig.defaultRangeIndex]
        playerVoiceState[pid] = {
            rangeId = def.id,
            meters = def.meters,
            radioFreq = 0,
        }
    end
    return playerVoiceState[pid]
end

local function syncPlayerVoice(pid)
    local st = ensureVoiceState(pid)
    if st == nil then
        return
    end
    local bag = "player:" .. tostring(pid)
    SetStateBag(bag, "player:voice_mode", st.rangeId, true)
    SetStateBag(bag, "voice:radio_freq", st.radioFreq, true)
    TriggerClientEvent("cta:voice:stateUpdated", pid, {
        range_id = st.rangeId,
        meters = st.meters,
        radio_freq = st.radioFreq,
    })
end

local function setPlayerRange(playerId, rangeId)
    local pid = math.floor(tonumber(playerId) or 0)
    local spec = FindVoiceRangeById(rangeId)
    if pid <= 0 or spec == nil then
        return false, "invalid voice range (use whisper, normal, or shout)"
    end
    local st = ensureVoiceState(pid)
    st.rangeId = spec.id
    st.meters = spec.meters
    syncPlayerVoice(pid)
    return true, spec.label .. " (" .. tostring(spec.meters) .. "m)"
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
    local st = ensureVoiceState(pid)
    st.radioFreq = f
    syncPlayerVoice(pid)
    if f == 0 then
        return true, "Radio turned OFF (3D proximity active)"
    end
    return true, "Radio tuned to channel " .. tostring(f)
end

-- /radio <freq|off>
RegisterCommand("radio", function(src, args)
    local pid = math.floor(tonumber(src) or 0)
    if pid <= 0 then
        return
    end
    local raw = args and args[1]
    if raw == nil then
        local st = ensureVoiceState(pid)
        local text = st.radioFreq > 0 and ("Active radio channel: " .. tostring(st.radioFreq)) or "Radio is OFF."
        TriggerClientEvent("cta:ui:chatMessage", pid, "Voice", text)
        return
    end
    local freq = (string.lower(tostring(raw)) == "off") and 0 or tonumber(raw)
    local ok, msg = setPlayerRadio(pid, freq, true)
    TriggerClientEvent("cta:ui:chatMessage", pid, "Voice", (ok and "[OK] " or "[ERROR] ") .. tostring(msg))
end, false)

-- /voicerange <whisper|normal|shout>
RegisterCommand("voicerange", function(src, args)
    local pid = math.floor(tonumber(src) or 0)
    if pid <= 0 then
        return
    end
    local ok, msg = setPlayerRange(pid, args and args[1])
    TriggerClientEvent("cta:ui:chatMessage", pid, "Voice", (ok and "Voice range: " or "[ERROR] ") .. tostring(msg))
end, false)

RegisterNetEvent("cta:voice:setRange", function(rangeId)
    local src = source
    if src and src > 0 then
        setPlayerRange(src, rangeId)
    end
end)

RegisterNetEvent("cta:voice:setRadio", function(freq)
    local src = source
    if src and src > 0 then
        setPlayerRadio(src, freq, true)
    end
end)

AddEventHandler("playerDropped", function(playerId)
    local pid = math.floor(tonumber(playerId) or tonumber(source) or 0)
    if pid > 0 then
        playerVoiceState[pid] = nil
    end
end)

exports("GetPlayerVoiceState", function(src)
    return ensureVoiceState(src)
end)

exports("SetPlayerRange", function(src, rangeId)
    local ok, msg = setPlayerRange(src, rangeId)
    return { ok = ok, message = msg }
end)

exports("SetPlayerRadio", function(src, freq)
    local ok, msg = setPlayerRadio(src, freq)
    return { ok = ok, message = msg }
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-voice-ui" then
        GlobalState.voice_ui_enabled = VoiceUiConfig.enabled
        if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
            lib.callback.register("americasm:voice:setRadio", function(src, freq)
                local ok, msg = setPlayerRadio(src, freq, true)
                return { ok = ok, message = msg }
            end)
        end
        print("americasm-voice-ui v2 ready (Whisper/Normal/Shout + /radio channel HUD)")
    end
end)
