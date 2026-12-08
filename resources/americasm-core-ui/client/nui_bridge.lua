-- Client-side NUI keybind & event bridge for americasm-core-ui.
-- NOTE: Character Creator opens ONLY on first login when character is unlocked;
-- Clothing/Barber shops open ONLY inside server-verified ShopZones (never via /appearance or F10).

RegisterKeyMapping("+cta_chat", "Open Multiplayer Chat", "keyboard", "T")
RegisterKeyMapping("+cta_scoreboard", "Hold Multiplayer Scoreboard", "keyboard", "TAB")
RegisterKeyMapping("+cta_scoreboard_alt", "Toggle Multiplayer Scoreboard", "keyboard", "Z")
RegisterKeyMapping("+americasm_browser", "Open Server Browser", "keyboard", "F3")

RegisterNetEvent("cta:ui:chatMessage", function(sender, text)
    print("[Chat] " .. tostring(sender) .. ": " .. tostring(text))
end)

RegisterNetEvent("cta:ui:shopZoneChanged", function(zoneId, zoneKind)
    GlobalState.client_shop_zone = tostring(zoneId or "") .. ":" .. tostring(zoneKind or "")
end)
