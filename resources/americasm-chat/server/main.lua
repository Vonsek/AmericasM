-- Server-side resource-based RP chat resource (/me, /do, /ooc, /players, /id, /pos)
-- and explicit RP-lock rejection for /appearance.

local function sendSystem(target, text)
    TriggerClientEvent("cta:ui:chatMessage", target, "System", tostring(text))
end

local function broadcastChat(prefix, text)
    TriggerClientEvent("cta:ui:chatMessage", -1, prefix, tostring(text))
end

RegisterCommand("me", function(src, args)
    local msg = JoinArgs(args, 1)
    if msg == "" then
        sendSystem(src, "Usage: /me <action>")
        return
    end
    if not lib.throttle("chat:broadcast", src, 5, 1) then
        sendSystem(src, "[DENIED] Slow down.")
        return
    end
    local x, y, z = GetPlayerCoords(src)
    if x ~= nil then
        TriggerClientEvent("cta:chat:proximity", -1, src, "me", "* Player #" .. tostring(src) .. " " .. msg, x, y, z, ChatConfig.proximityRadius)
    elseif src and src > 0 then
        TriggerClientEvent("cta:ui:chatMessage", src, "RP #" .. tostring(src), "* " .. msg)
    end
end, false)

RegisterCommand("do", function(src, args)
    local msg = JoinArgs(args, 1)
    if msg == "" then
        sendSystem(src, "Usage: /do <environment description>")
        return
    end
    if not lib.throttle("chat:broadcast", src, 5, 1) then
        sendSystem(src, "[DENIED] Slow down.")
        return
    end
    local x, y, z = GetPlayerCoords(src)
    if x ~= nil then
        TriggerClientEvent("cta:chat:proximity", -1, src, "do", "** " .. msg .. " (( #" .. tostring(src) .. " ))", x, y, z, ChatConfig.proximityRadius)
    elseif src and src > 0 then
        TriggerClientEvent("cta:ui:chatMessage", src, "DO #" .. tostring(src), "** " .. msg)
    end
end, false)

RegisterCommand("ooc", function(src, args)
    local msg = JoinArgs(args, 1)
    if msg == "" then
        sendSystem(src, "Usage: /ooc <out-of-character message>")
        return
    end
    if not lib.throttle("chat:broadcast", src, 5, 1) then
        sendSystem(src, "[DENIED] Slow down.")
        return
    end
    broadcastChat("OOC #" .. tostring(src), msg)
end, false)

RegisterCommand("players", function(src, args)
    local count = GetPlayersCount()
    sendSystem(src, "Players online: " .. tostring(count))
end, false)

RegisterCommand("id", function(src, args)
    local bag = "player:" .. tostring(src)
    local appearance = GetStateBag(bag, "character:appearance")
    local lockText = (appearance ~= nil) and "RP-locked" or "pending first-login creator"
    sendSystem(src, "Your server ID is #" .. tostring(src) .. " (" .. lockText .. ").")
end, false)

RegisterCommand("pos", function(src, args)
    local x, y, z = GetPlayerCoords(src)
    if x == nil then
        sendSystem(src, "Position unavailable (not spawned yet).")
        return
    end
    sendSystem(src, string.format("Coords: x=%.2f, y=%.2f, z=%.2f", x, y, z))
end, false)

-- Explicitly reject /appearance to uphold strict RP-locked character identity.
RegisterCommand("appearance", function(src, args)
    sendSystem(src, "[RP-LOCK] " .. ChatConfig.rpLockAppearanceMessage)
    TriggerClientEvent("cta:chat:appearanceRejected", src, ChatConfig.rpLockAppearanceMessage)
end, false)

-- Synced V2.3 RP emotes: /e <emote|c> and /stopemote
RegisterCommand("e", function(src, args)
    local name = args and args[1] and string.lower(tostring(args[1])) or ""
    if name == "" then
        local names = {}
        for k in pairs(ChatConfig.emotes) do
            names[#names + 1] = k
        end
        table.sort(names)
        sendSystem(src, "Usage: /e <" .. table.concat(names, "|") .. "|c>")
        return
    end
    if name == "c" or name == "cancel" or name == "stop" then
        TriggerClientEvent("cta:chat:stopEmote", src)
        return
    end
    local spec = ChatConfig.emotes[name]
    if spec == nil then
        sendSystem(src, "Unknown emote '" .. SanitizeChatText(name) .. "'. Try /e wave, /e cheer, /e sit, /e salute, /e dance.")
        return
    end
    TriggerClientEvent("cta:chat:playEmote", src, name, spec.dict, spec.clip, spec.flags)
end, false)

RegisterCommand("stopemote", function(src, _args)
    TriggerClientEvent("cta:chat:stopEmote", src)
end, false)

RegisterNetEvent("cta:chat:say", function(message)
    local src = source
    if not src or src <= 0 or not lib.throttle("chat:broadcast", src, 5, 1) then
        return
    end
    local msg = SanitizeChatText(message)
    if msg == "" then
        return
    end
    broadcastChat("Player #" .. tostring(src), msg)
end)

exports("sendSystemMessage", function(target, message)
    local clean = SanitizeChatText(message)
    if clean ~= "" then
        sendSystem(tonumber(target) or -1, clean)
    end
    return true
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-chat" then
        GlobalState.chat_enabled = true
        print("americasm-chat ready (/me, /do, /ooc, /players, /id, /pos; /appearance RP-locked)")
    end
end)
