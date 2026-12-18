-- Shared chat configuration, RP emotes catalog & message sanitization helpers.

ChatConfig = {
    maxLength = 256, -- UTF-8 bytes, matching americasm_proto::MAX_STRING_LEN
    proximityRadius = 25.0,
    rpLockAppearanceMessage = "Character appearance is RP-locked after first login. Visit a Clothing Store or Barber Shop zone to change clothes or hair.",
    emotes = {
        -- dict = engine clip set key, clip = clip hash; flags 0 = play once and hold, 0x8000 = play once then blend out, 0x20 = loop, 0x200000 = upper body only (gestures from seated clip sets).
        wave = { dict = "0xD90B970A", clip = "0xC6E5A1DB", flags = 0x208000, label = "Wave" },
        cheer = { dict = "0x5A344185", clip = "0xAB96B1DD", flags = 0x208000, label = "Cheer" },
        sit = { dict = "0x3E9DFD22", clip = "0xF3AB09F8", flags = 0, label = "Sit" },
        salute = { dict = "0x2268B225", clip = "0xE9A64B46", flags = 0x208000, label = "Salute" },
        crossarms = { dict = "0x4DD6436A", clip = "0xCD26EAEC", flags = 0, label = "Cross Arms" },
        dance = { dict = "0xB2946A75", clip = "0xFB769F36", flags = 0x8000, label = "Dance" },
        thumbsup = { dict = "0x612F7A50", clip = "0xE6D1046F", flags = 0x8000, label = "Thumbs Up" },
        facepalm = { dict = "0xD90B970A", clip = "0xD5E6C3FD", flags = 0x208000, label = "Facepalm" },
    },
}

function IsChatCommandLine(text)
    return type(text) == "string" and string.sub(text, 1, 1) == "/"
end

function SanitizeChatText(text)
    if type(text) ~= "string" then
        return ""
    end
    local cleaned = string.gsub(text, "[%c]", " ")
    cleaned = string.gsub(cleaned, "^%s+", "")
    cleaned = string.gsub(cleaned, "%s+$", "")
    if #cleaned > ChatConfig.maxLength then
        -- Lua counts bytes. Start of the first excluded codepoint can fall
        -- before maxLength when the limit would split a multibyte character.
        -- Guard against invalid UTF-8 byte sequences with `pcall`.
        local ok, firstExcluded = pcall(utf8.offset, cleaned, 0, ChatConfig.maxLength + 1)
        if ok and type(firstExcluded) == "number" and firstExcluded > 1 then
            cleaned = string.sub(cleaned, 1, firstExcluded - 1)
        else
            cleaned = string.sub(cleaned, 1, ChatConfig.maxLength)
        end
    end
    return cleaned
end

function JoinArgs(args, startIndex)
    if type(args) ~= "table" then
        return ""
    end
    local parts = {}
    local startAt = startIndex or 1
    for i = startAt, #args do
        parts[#parts + 1] = tostring(args[i])
    end
    return SanitizeChatText(table.concat(parts, " "))
end
