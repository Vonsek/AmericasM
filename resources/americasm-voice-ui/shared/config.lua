-- Shared Proximity & Radio Voice HUD configuration for americasm-voice-ui.

VoiceUiConfig = {
    enabled = true,
    maxRadioFreq = 9999,
    -- Radio channels reserved for a permission (americasm-permissions: police has radio.gov,
    -- ems has radio.ems). Set to {} to leave every channel open.
    restrictedChannels = {
        { min = 1, max = 10, permission = "radio.gov" },
        { min = 11, max = 20, permission = "radio.ems" },
    },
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
