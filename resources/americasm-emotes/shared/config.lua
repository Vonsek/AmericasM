-- Emote wheel catalogue. `dict` is the engine clip set key and `clip` the clip hash (joaat of the
-- lowercase clip name), both passed to PlayEmote and synced to nearby players. `flags`: 0 = play once and hold,
-- 0x8000 = play once then blend out, 0x20 = loop, 0x200000 = upper body only (for gestures taken
-- from seated clip sets). Up to 8 entries fit the wheel.

EmotesConfig = {
    -- Default key; players can rebind it in the key settings. Not F7: the game host switches
    -- first-person view on F7 (and F9/F10 are its panel and settings).
    key = "F5",
    emotes = {
        { id = "wave", label = "Wave", dict = "0xD90B970A", clip = "0xC6E5A1DB", flags = 0x208000 },
        { id = "cheer", label = "Cheer", dict = "0x5A344185", clip = "0xAB96B1DD", flags = 0x208000 },
        { id = "salute", label = "Salute", dict = "0x2268B225", clip = "0xE9A64B46", flags = 0x208000 },
        { id = "thumbsup", label = "Thumbs up", dict = "0x612F7A50", clip = "0xE6D1046F", flags = 0x8000 },
        { id = "dance", label = "Dance", dict = "0xB2946A75", clip = "0xFB769F36", flags = 0x8000 },
        { id = "crossarms", label = "Cross arms", dict = "0x4DD6436A", clip = "0xCD26EAEC", flags = 0 },
        { id = "facepalm", label = "Facepalm", dict = "0xD90B970A", clip = "0xD5E6C3FD", flags = 0x208000 },
        { id = "sit", label = "Sit", dict = "0x3E9DFD22", clip = "0xF3AB09F8", flags = 0 },
    },
}

function FindEmote(id)
    if type(id) ~= "string" then
        return nil
    end
    for i = 1, #EmotesConfig.emotes do
        if EmotesConfig.emotes[i].id == id then
            return EmotesConfig.emotes[i]
        end
    end
    return nil
end
