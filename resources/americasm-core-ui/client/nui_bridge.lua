-- Client-side NUI keybind & event bridge for americasm-core-ui.
-- NOTE: Character Creator opens ONLY on first login when character is unlocked;
-- Clothing/Barber shops open ONLY inside server-verified ShopZones (never via /appearance or F10).
-- Single chat owner per profile: native DX12 overlay owns chat by default (`"native"`).
-- Set `GlobalState.chat_ui_owner = "nui"` to route chat exclusively through core-ui NUI.

local MAX_CHAT_BYTES = 256
local nuiChatOpen = false
local chatFocusOwned = false

local function getChatOwner()
    if type(GlobalState) == "table" and GlobalState.chat_ui_owner == "nui" then
        return "nui"
    end
    return "native"
end

local function isNuiChatOwner()
    return getChatOwner() == "nui"
end

local function normalizeChatText(raw)
    if type(SanitizeChatText) == "function" then
        return SanitizeChatText(raw)
    end
    local s = tostring(raw or "")
    s = string.gsub(s, "[%c]+", " ")
    s = string.gsub(s, "^%s+", "")
    s = string.gsub(s, "%s+$", "")
    if #s > MAX_CHAT_BYTES then
        if type(utf8) == "table" and type(utf8.offset) == "function" then
            local okOff, firstExcluded = pcall(utf8.offset, s, 0, MAX_CHAT_BYTES + 1)
            if okOff and type(firstExcluded) == "number" and firstExcluded > 1 then
                s = string.sub(s, 1, firstExcluded - 1)
            else
                s = string.sub(s, 1, MAX_CHAT_BYTES)
            end
        else
            s = string.sub(s, 1, MAX_CHAT_BYTES)
        end
    end
    return s
end

local function otherNuiOwnsFocus()
    if chatFocusOwned then
        return false
    end
    if type(IsNuiFocused) == "function" then
        local ok, focused = pcall(IsNuiFocused)
        if ok and focused == true then
            return true
        end
    end
    return false
end

local function releaseFocus(force)
    local hadFocus = chatFocusOwned or nuiChatOpen
    nuiChatOpen = false
    chatFocusOwned = false
    if type(SetNuiFocus) == "function" and (hadFocus or force == true) then
        pcall(SetNuiFocus, false, false)
    end
end

local function syncChatModeToNui()
    local owner = getChatOwner()
    if owner ~= "nui" and (nuiChatOpen or chatFocusOwned) then
        releaseFocus(true)
    end
    if type(SendNUIMessage) == "function" then
        pcall(SendNUIMessage, {
            type = "chat:mode",
            owner = owner,
        })
    end
end

if type(RegisterCommand) == "function" then
    RegisterCommand("+cta_chat", function()
        if not isNuiChatOwner() then
            return
        end
        if nuiChatOpen then
            releaseFocus(true)
            if type(SendNUIMessage) == "function" then
                pcall(SendNUIMessage, { type = "chat:close", owner = "nui" })
            end
            return
        end
        if otherNuiOwnsFocus() then
            return
        end
        if type(SetNuiFocus) == "function" then
            local okF, focused = pcall(SetNuiFocus, true, true)
            if not okF or focused == false then
                releaseFocus(true)
                return
            end
        end
        nuiChatOpen = true
        chatFocusOwned = true
        if type(SendNUIMessage) == "function" then
            pcall(SendNUIMessage, {
                type = "chat:open",
                owner = "nui",
            })
        end
    end, false)
end

-- Core `keybinds.rs` owns the default "T" chat keybind; avoid a dead duplicate `+cta_chat` registration.

if type(RegisterNUICallback) == "function" then
    RegisterNUICallback("ui:close", function(_data, cb)
        releaseFocus(true)
        if type(cb) == "function" then
            cb({ ok = true })
        end
    end)

    RegisterNUICallback("chat:close", function(_data, cb)
        releaseFocus(true)
        if type(cb) == "function" then
            cb({ ok = true })
        end
    end)

    RegisterNUICallback("chat:blur", function(_data, cb)
        releaseFocus(false)
        if type(cb) == "function" then
            cb({ ok = true })
        end
    end)

    RegisterNUICallback("chat:send", function(data, cb)
        releaseFocus(isNuiChatOwner())
        if not isNuiChatOwner() then
            if type(cb) == "function" then
                cb({ ok = false, reason = "inactive_chat_owner" })
            end
            return
        end
        local raw = type(data) == "table" and data.message or ""
        local cleaned = normalizeChatText(raw)
        if cleaned == "" then
            if type(cb) == "function" then
                cb({ ok = false, reason = "empty" })
            end
            return
        end
        if string.sub(cleaned, 1, 1) == "/" then
            -- A slash line is a command, never public chat. Run it through the command bridge when
            -- the engine offers one; otherwise tell the player instead of broadcasting it.
            local ran = false
            if type(ExecuteCommand) == "function" then
                -- The compat stub returns false (unsupported): only a real `true` counts as run.
                local okCall, res = pcall(ExecuteCommand, string.sub(cleaned, 2))
                ran = okCall and res == true
            end
            if not ran and type(SendNUIMessage) == "function" then
                pcall(SendNUIMessage, {
                    type = "chat:message",
                    sender = "System",
                    text = "Commands cannot be run from this chat window.",
                })
            end
            if type(cb) == "function" then
                cb({ ok = ran, delivered = false, command = true })
            end
            return
        end
        if type(TriggerServerEvent) == "function" then
            pcall(TriggerServerEvent, "cta:chat:say", cleaned)
        end
        if type(cb) == "function" then
            cb({ ok = true, delivered = true })
        end
    end)
end

RegisterNetEvent("cta:ui:chatMessage", function(sender, text)
    local who = tostring(sender or "Server")
    local body = normalizeChatText(text)
    if isNuiChatOwner() and type(SendNUIMessage) == "function" then
        pcall(SendNUIMessage, {
            type = "chat:message",
            sender = who,
            text = body,
        })
    end
    print("[Chat] " .. who .. ": " .. body)
end)

RegisterNetEvent("cta:ui:shopZoneChanged", function(zoneId, zoneKind)
    GlobalState.client_shop_zone = tostring(zoneId or "") .. ":" .. tostring(zoneKind or "")
end)

if type(AddStateBagChangeHandler) == "function" then
    AddStateBagChangeHandler("chat_ui_owner", "global", function()
        syncChatModeToNui()
    end)
end

if type(AddEventHandler) == "function" then
    AddEventHandler("onResourceStart", function(resName)
        if resName == "americasm-core-ui" then
            syncChatModeToNui()
        end
    end)
    AddEventHandler("onResourceStop", function(resName)
        if resName == "americasm-core-ui" then
            releaseFocus(true)
        end
    end)
end

if type(exports) == "function" or type(exports) == "table" then
    exports("GetChatOwner", getChatOwner)
    exports("IsNuiChatActive", isNuiChatOwner)
    exports("IsChatOpen", function() return nuiChatOpen end)
    exports("IsChatFocused", function() return chatFocusOwned end)
end
