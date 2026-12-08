-- Client-side sandboxed Lua 5.4 V2 freeroam template resource.

RegisterNetEvent("freeroam:welcome", function(msg)
    print("[Freeroam] " .. tostring(msg))
    if type(lib) == "table" and type(lib.notify) == "function" then
        lib.notify({ title = "AmericasM Freeroam", description = tostring(msg), type = "info" })
    end
end)

RegisterKeyMapping("+freeroam_menu", "Toggle Freeroam Menu", "keyboard", "F2")

RegisterCommand("+freeroam_menu", function(_src, _args)
    if type(lib) == "table" and type(lib.showContext) == "function" then
        if lib.getOpenContextMenu() == "americasm_freeroam_menu" then
            lib.hideContext(false)
        else
            lib.showContext("americasm_freeroam_menu")
        end
    end
end, false)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-freeroam-template" then
        if type(lib) == "table" and type(lib.registerContext) == "function" then
            lib.registerContext({
                id = "americasm_freeroam_menu",
                title = "Freeroam Quick Menu",
                options = {
                    {
                        title = "Welcome Message",
                        description = "Request current server MOTD from host",
                        onSelect = function()
                            TriggerServerEvent("freeroam:requestWelcome", "LocalPlayer")
                        end,
                    },
                    {
                        title = "Wave Emote",
                        description = "Play synced wave animation",
                        onSelect = function()
                            if type(PlayEmote) == "function" then
                                pcall(PlayEmote, "friends@frj@ig_1", "wave_a", 1)
                            end
                        end,
                    },
                },
            })
        end
        TriggerServerEvent("freeroam:requestWelcome", "LocalPlayer")
    end
end)
