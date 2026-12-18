-- Shared Proximity & Radio Voice HUD configuration for americasm-voice-ui.

VoiceUiConfig = {
    enabled = true,
    maxRadioFreq = 9999,
    -- Server switch: when on, tuning to a radio channel needs the radio item in the inventory.
    -- Off by default; the server.cfg convar amvoice_radio_requires_item overrides this value.
    radioRequiresItem = false,
    -- Item ids that count as a radio. americasm-inventory, asx-inventory and americasm-oxinventory
    -- are asked in turn (any yes wins). The oxinventory stand-in sits over americasm-inventory, so it
    -- sees the same items; other inventories have no check here and count as no radio.
    radioItems = { "radio_handset", "radio" },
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
    carRadioKey = "Q",
    vehicleStations = {
        { id = "vice_fm", label = "Vice FM", genre = "80s / Synth", freq = "88.5" },
        { id = "leonida_wave", label = "Leonida Wave", genre = "Electronic", freq = "91.3" },
        { id = "key_rock", label = "Key Rock", genre = "Classic Rock", freq = "98.7" },
        { id = "bayfront_hiphop", label = "Bayfront 104", genre = "Hip-Hop / R&B", freq = "104.1" },
        { id = "suncoast_talk", label = "Suncoast Talk", genre = "Talk / News", freq = "95.9" },
        { id = "harbor_latin", label = "Ritmo Harbor", genre = "Latin", freq = "101.5" },
        { id = "gulf_country", label = "Gulf Country", genre = "Country", freq = "106.3" },
        { id = "comms_radio", label = "Comms Radio", genre = "Voice CH", freq = "CH", action = "comms" },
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

function FindVehicleStationById(raw)
    if type(raw) ~= "string" then
        return nil, nil
    end
    local key = string.lower(string.gsub(raw, "%s+", ""))
    if key == "off" then
        return { id = "off", label = "Radio OFF", genre = "Silence", freq = "OFF" }, 0
    end
    local list = VoiceUiConfig.vehicleStations
    if type(list) ~= "table" then
        return nil, nil
    end
    for i = 1, #list do
        if list[i].id == key then
            return list[i], i
        end
    end
    return nil, nil
end
