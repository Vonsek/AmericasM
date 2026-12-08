-- Client-side NUI keybind & event bridge for americasm-core-ui.
-- NOTE: Character Creator opens ONLY on first login when character is unlocked;
-- Clothing/Barber shops open ONLY inside server-verified ShopZones (never via /appearance or F10).

RegisterKeyMapping("+cta_chat", "Open Multiplayer Chat", "keyboard", "T")
RegisterKeyMapping("+cta_scoreboard", "Hold Multiplayer Scoreboard", "keyboard", "TAB")
RegisterKeyMapping("+cta_scoreboard_alt", "Toggle Multiplayer Scoreboard", "keyboard", "Z")
RegisterKeyMapping("+americasm_browser", "Open Server Browser", "keyboard", "F3")

if type(RegisterNUICallback) == "function" then
    RegisterNUICallback("ui:close", function(_data, cb)
        if type(SetNuiFocus) == "function" then
            SetNuiFocus(false, false)
        end
        if type(cb) == "function" then
            cb({ ok = true })
        end
    end)
end

RegisterNetEvent("cta:ui:chatMessage", function(sender, text)
    local who = tostring(sender or "Server")
    local body = tostring(text or "")
    if type(SendNUIMessage) == "function" then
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
