-- Client-side staff menu UI state & command effect handlers.
-- Never grants permissions locally; all actions are validated server-side via `americasm-permissions`.

local clientAdminState = {
    menuOpen = false,
    noclip = false,
    spectateTarget = 0,
    lastTeleport = nil,
    lastVehicleModel = nil,
}

RegisterKeyMapping("+cta_admin_menu", "Toggle Staff Admin Menu", "keyboard", AdminMenuConfig.toggleKey)

RegisterCommand("+cta_admin_menu", function(_src, _args)
    clientAdminState.menuOpen = not clientAdminState.menuOpen
    if ShowHelpText then
        if clientAdminState.menuOpen then
            ShowHelpText("Staff Menu: /noclip | /spectate <id> | /tpwp <x> <y> <z> | /heal | /dv | /car <model>")
        else
            ShowHelpText("Staff Menu closed.")
        end
    end
end, false)

RegisterNetEvent("cta:adminmenu:setNoclip", function(enabled)
    clientAdminState.noclip = (enabled == true)
    if ShowNotification then
        ShowNotification("Noclip: " .. (clientAdminState.noclip and "ON" or "OFF"))
    end
end)

RegisterNetEvent("cta:adminmenu:setSpectate", function(targetId)
    clientAdminState.spectateTarget = math.floor(tonumber(targetId) or 0)
    if ShowNotification then
        if clientAdminState.spectateTarget > 0 then
            ShowNotification("Spectating player #" .. tostring(clientAdminState.spectateTarget))
        else
            ShowNotification("Spectate stopped.")
        end
    end
end)

RegisterNetEvent("cta:adminmenu:teleport", function(coords)
    if type(coords) == "table" then
        clientAdminState.lastTeleport = coords
        if ShowNotification then
            ShowNotification("Admin teleport applied.")
        end
    end
end)

RegisterNetEvent("cta:adminmenu:heal", function(_info)
    if ShowNotification then
        ShowNotification("Health & stamina restored by staff.")
    end
end)

RegisterNetEvent("cta:adminmenu:deleteVehicle", function(_info)
    if ShowNotification then
        ShowNotification("Vehicle removed.")
    end
end)

RegisterNetEvent("cta:adminmenu:spawnVehicle", function(info)
    if type(info) == "table" then
        clientAdminState.lastVehicleModel = info.model
        if ShowNotification then
            ShowNotification("Admin vehicle spawned: " .. tostring(info.model or ""))
        end
    end
end)

exports("GetAdminClientState", function()
    return clientAdminState
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-admin-menu" then
        print("americasm-admin-menu client ready (F9 toggle, server-enforced permissions)")
    end
end)
