-- Client-side chat receiver, proximity filter & V2.3 synced emote bridge for americasm-chat.

local recentMessages = {}
local MAX_HISTORY = 50
local activeEmote = nil

local function pushHistory(sender, text)
    recentMessages[#recentMessages + 1] = {
        sender = tostring(sender),
        text = tostring(text),
        ts = os.time(),
    }
    if #recentMessages > MAX_HISTORY then
        table.remove(recentMessages, 1)
    end
end

local function notify(msg, kind)
    if type(lib) == "table" and type(lib.notify) == "function" then
        lib.notify({ description = tostring(msg), type = kind or "info" })
    elseif ShowNotification then
        ShowNotification(tostring(msg))
    end
end

RegisterNetEvent("cta:chat:proximity", function(senderId, kind, formattedText, x, y, z, radius)
    pushHistory(kind, formattedText)
    print("[" .. string.upper(tostring(kind or "RP")) .. "] " .. tostring(formattedText))
    notify(formattedText, "info")
end)

RegisterNetEvent("cta:chat:appearanceRejected", function(reason)
    pushHistory("RP-LOCK", reason)
    print("[RP-LOCK] " .. tostring(reason))
    notify("[RP-LOCK] " .. tostring(reason), "warn")
end)

RegisterNetEvent("cta:chat:playEmote", function(name, dict, clip, flags)
    activeEmote = tostring(name or "emote")
    if type(PlayEmote) == "function" then
        pcall(PlayEmote, tostring(dict or ""), tostring(clip or ""), tonumber(flags) or 1)
    end
    notify("Playing emote: " .. activeEmote .. " (/e c to cancel)", "info")
end)

RegisterNetEvent("cta:chat:stopEmote", function()
    activeEmote = nil
    if type(StopEmote) == "function" then
        pcall(StopEmote)
    end
    notify("Emote stopped.", "info")
end)

exports("getChatHistoryCount", function()
    return #recentMessages
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-chat" then
        print("americasm-chat client v2 ready (proximity RP chat + synced PlayEmote/StopEmote)")
    end
end)
