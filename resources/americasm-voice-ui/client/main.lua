-- Client-side Proximity & Radio Voice HUD controller (F11 range cycle + N push-to-talk).

local currentRangeIdx = VoiceUiConfig.defaultRangeIndex
local activeRadioFreq = 0
local pttTalking = false

local function notify(msg)
    if ShowNotification then
        ShowNotification(tostring(msg))
    end
end

local function currentRangeSpec()
    return VoiceUiConfig.ranges[currentRangeIdx] or VoiceUiConfig.ranges[VoiceUiConfig.defaultRangeIndex]
end

RegisterKeyMapping("+americasm_voice_range", "Cycle Voice Proximity Range", "keyboard", "F11")
RegisterKeyMapping("+americasm_voice_ptt", "Voice Push-to-Talk", "keyboard", "N")

RegisterCommand("+americasm_voice_range", function(_src, _args)
    currentRangeIdx = (currentRangeIdx % #VoiceUiConfig.ranges) + 1
    local spec = currentRangeSpec()
    TriggerServerEvent("cta:voice:setRange", spec.id)
    notify("Voice Range: " .. spec.label .. " (" .. tostring(spec.meters) .. "m)")
end, false)

RegisterCommand("+americasm_voice_ptt", function(_src, _args)
    pttTalking = not pttTalking
end, false)

RegisterNetEvent("cta:voice:stateUpdated", function(st)
    if type(st) ~= "table" then
        return
    end
    local _, idx = FindVoiceRangeById(st.range_id)
    if idx ~= nil then
        currentRangeIdx = idx
    end
    local nextFreq = tonumber(st.radio_freq) or 0
    if nextFreq ~= activeRadioFreq then
        activeRadioFreq = nextFreq
        if activeRadioFreq > 0 then
            notify("Radio Channel: " .. tostring(activeRadioFreq))
        else
            notify("Radio OFF (3D Proximity)")
        end
    end
end)

exports("GetVoiceHudState", function()
    local spec = currentRangeSpec()
    return {
        range_id = spec.id,
        label = spec.label,
        meters = spec.meters,
        radio_freq = activeRadioFreq,
        talking = pttTalking,
    }
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-voice-ui" then
        print("americasm-voice-ui client HUD ready (F11 range cycle, N push-to-talk)")
    end
end)
