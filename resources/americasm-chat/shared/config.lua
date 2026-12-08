-- Shared chat configuration & message sanitization helpers.

ChatConfig = {
    maxLength = 240,
    proximityRadius = 25.0,
    rpLockAppearanceMessage = "Character appearance is RP-locked after first login. Visit a Clothing Store or Barber Shop zone to change clothes or hair.",
}

function SanitizeChatText(text)
    if type(text) ~= "string" then
        return ""
    end
    local cleaned = string.gsub(text, "[%c]", " ")
    cleaned = string.gsub(cleaned, "^%s+", "")
    cleaned = string.gsub(cleaned, "%s+$", "")
    if #cleaned > ChatConfig.maxLength then
        cleaned = string.sub(cleaned, 1, ChatConfig.maxLength)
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
