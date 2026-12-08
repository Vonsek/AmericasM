-- Shared Proximity & Radio Voice HUD configuration for americasm-voice-ui.

VoiceUiConfig = {
    enabled = true,
    maxRadioFreq = 9999,
    defaultRangeIndex = 2, -- Normal (12 m)
    ranges = {
        { id = "whisper", label = "Whisper", meters = 3 },
        { id = "normal", label = "Normal", meters = 12 },
        { id = "shout", label = "Shout", meters = 30 },
    },
}

function FindVoiceRangeById(raw)
    if type(raw) ~= "string" then
        return nil, nil
    end
    local key = string.lower(string.gsub(raw, "%s+", ""))
    for i = 1, #VoiceUiConfig.ranges do
        if VoiceUiConfig.ranges[i].id == key then
            return VoiceUiConfig.ranges[i], i
        end
    end
    return nil, nil
end
