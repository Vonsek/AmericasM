-- Client-side chat receiver and proximity filter for americasm-chat.

local recentMessages = {}
local MAX_HISTORY = 50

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

local function notify(msg)
    if ShowNotification then
        ShowNotification(tostring(msg))
    end
end

RegisterNetEvent("cta:chat:proximity", function(senderId, kind, formattedText, x, y, z, radius)
    pushHistory(kind, formattedText)
    print("[" .. string.upper(tostring(kind or "RP")) .. "] " .. tostring(formattedText))
    notify(formattedText)
end)

RegisterNetEvent("cta:chat:appearanceRejected", function(reason)
    pushHistory("RP-LOCK", reason)
    print("[RP-LOCK] " .. tostring(reason))
    notify("[RP-LOCK] " .. tostring(reason))
end)

exports("getChatHistoryCount", function()
    return #recentMessages
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-chat" then
        print("americasm-chat client ready")
    end
end)
