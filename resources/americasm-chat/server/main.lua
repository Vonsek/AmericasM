-- Server-side resource-based RP chat resource (/me, /do, /ooc, /players, /id, /pos)
-- and explicit RP-lock rejection for /appearance.

local function sendSystem(target, text)
    -- Explicit 3rd arg `0` (`PlayerId::SERVER`) marks genuine server system notices so they
    -- remain unblockable even when triggered synchronously inside a player command (`M2-F06-01`).
    TriggerClientEvent("cta:ui:chatMessage", target, "System", tostring(text), 0)
end

local function broadcastPlayerChat(src, prefix, text)
    -- Always include authoritative numeric sender ID as 3rd arg so personal text blocks apply
    -- reliably and spoofed character names ("Admin", "System") can never bypass F06 blocking.
    TriggerClientEvent("cta:ui:chatMessage", -1, prefix, tostring(text), tonumber(src) or 0)
end

local function characterName(src)
    if type(GetPlayerCharacterName) == "function" then
        local name = GetPlayerCharacterName(src)
        if name then return name end
    end
    return "Player #" .. tostring(src)
end

local function nearbyChat(src, args, kind, usage)
    local msg = JoinArgs(args, 1)
    if msg == "" then
        sendSystem(src, usage)
        return
    end
    if not lib.throttle("chat:broadcast", src, 5, 1) then
        sendSystem(src, "[DENIED] Slow down.")
        return
    end
    local name = characterName(src)
    local text = kind == "me" and ("* " .. name .. " " .. msg) or ("** " .. msg .. " (( " .. name .. " ))")
    local x, y, z = GetPlayerCoords(src)
    if x == nil then
        if src and src > 0 then
            TriggerClientEvent("cta:ui:chatMessage", src, string.upper(kind), text, tonumber(src) or 0)
        end
        return
    end
    -- Do not give distant players the message or the sender's position.
    local bucket = GetPlayerRoutingBucket(src)
    local radius = ChatConfig.proximityRadius
    for _, raw in ipairs(GetPlayers()) do
        local pid = tonumber(raw)
        if pid and GetPlayerRoutingBucket(pid) == bucket then
            local px, py, pz = GetPlayerCoords(pid)
            if px then
                local dx, dy, dz = px - x, py - y, pz - z
                if dx * dx + dy * dy + dz * dz <= radius * radius then
                    TriggerClientEvent("cta:chat:proximity", pid, src, kind, text, x, y, z, radius)
                end
            end
        end
    end
end

RegisterCommand("me", function(src, args)
    nearbyChat(src, args, "me", "Usage: /me <action>")
end, false)

RegisterCommand("do", function(src, args)
    nearbyChat(src, args, "do", "Usage: /do <environment description>")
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
    broadcastPlayerChat(src, "OOC #" .. tostring(src), msg)
end, false)

RegisterCommand("players", function(src, _args)
    if not src or src <= 0 then
        return
    end
    local count = GetPlayersCount()
    sendSystem(src, "Players online: " .. tostring(count))
end, false)

RegisterCommand("id", function(src, _args)
    if not src or src <= 0 then
        return
    end
    local bag = "player:" .. tostring(src)
    local appearance = GetStateBag(bag, "character:appearance")
    local lockText = (appearance ~= nil) and "RP-locked" or "pending first-login creator"
    sendSystem(src, "Your server ID is #" .. tostring(src) .. " (" .. lockText .. ").")
end, false)

RegisterCommand("pos", function(src, _args)
    if not src or src <= 0 then
        return
    end
    local x, y, z = GetPlayerCoords(src)
    if x == nil then
        sendSystem(src, "Position unavailable (not spawned yet).")
        return
    end
    sendSystem(src, string.format("Coords: x=%.2f, y=%.2f, z=%.2f", x, y, z))
end, false)

-- Explicitly reject /appearance to uphold strict RP-locked character identity.
RegisterCommand("appearance", function(src, _args)
    if not src or src <= 0 then
        return
    end
    sendSystem(src, "[RP-LOCK] " .. ChatConfig.rpLockAppearanceMessage)
    TriggerClientEvent("cta:chat:appearanceRejected", src, ChatConfig.rpLockAppearanceMessage)
end, false)

-- Synced V2.3 RP emotes: /e <emote|c> and /stopemote
RegisterCommand("e", function(src, args)
    if not src or src <= 0 then
        return
    end
    if not lib.throttle("chat:emote", src, 4, 1) then
        sendSystem(src, "[DENIED] Slow down.")
        return
    end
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
    if not src or src <= 0 then
        return
    end
    if not lib.throttle("chat:emote", src, 4, 1) then
        return
    end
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
    -- A slash line is a command, never public chat: broadcasting "/pay 5 1000" would leak it to everyone.
    if IsChatCommandLine(msg) then
        sendSystem(src, "Commands cannot be sent from this chat window. Use the in-game command console.")
        return
    end
    broadcastPlayerChat(src, characterName(src), msg)
end)

exports("isChatCommandLine", function(text)
    return IsChatCommandLine(SanitizeChatText(text))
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
