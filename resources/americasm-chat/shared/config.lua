-- Shared chat configuration, RP emotes catalog & message sanitization helpers.

ChatConfig = {
    maxLength = 240,
    proximityRadius = 25.0,
    rpLockAppearanceMessage = "Character appearance is RP-locked after first login. Visit a Clothing Store or Barber Shop zone to change clothes or hair.",
    emotes = {
        wave = { dict = "friends@frj@ig_1", clip = "wave_a", flags = 1, label = "Wave" },
        cheer = { dict = "amb@world_human_cheering@male_a", clip = "base", flags = 1, label = "Cheer" },
        sit = { dict = "anim@heists@prison_heistunfinished_biztarget_idle", clip = "target_idle", flags = 1, label = "Sit" },
        salute = { dict = "anim@mp_player_intuppersalute", clip = "idle_a", flags = 1, label = "Salute" },
        crossarms = { dict = "amb@world_human_hang_out_street@female_arms_crossed@base", clip = "base", flags = 1, label = "Cross Arms" },
        dance = { dict = "anim@amb@nightclub@dancers@solomun_entourage@", clip = "mi_dance_facedj_17_v1_female^1", flags = 1, label = "Dance" },
        medic = { dict = "mini@cpr@char_a@cpr_str", clip = "cpr_pumpchest", flags = 1, label = "CPR / Medic" },
    },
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
