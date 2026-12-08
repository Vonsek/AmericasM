-- Client-side sandboxed Lua 5.4 freeroam template resource.

RegisterNetEvent("freeroam:welcome", function(msg)
    print("[Freeroam] " .. tostring(msg))
end)

RegisterKeyMapping("+freeroam_menu", "Toggle Freeroam Menu", "keyboard", "F2")

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-freeroam-template" then
        TriggerServerEvent("freeroam:requestWelcome", "LocalPlayer")
    end
end)
