-- Client-side Flat Industrial NUI Staff Admin Panel & command effect handlers (V2).
-- Never grants permissions locally; all actions are validated server-side via `americasm-permissions` / ACE.

local clientAdminState = {
    menuOpen = false,
    noclip = false,
    spectateTarget = 0,
    lastTeleport = nil,
    lastVehicleModel = nil,
}

local function notifyAdmin(title, desc, kind)
    if type(lib) == "table" and type(lib.notify) == "function" then
        lib.notify({ title = title, description = desc, type = kind or "info" })
    elseif ShowNotification then
        ShowNotification(tostring(desc))
    end
end

local function registerAdminContexts()
    if type(lib) ~= "table" or type(lib.registerContext) ~= "function" then
        return
    end
    lib.registerContext({
        id = "americasm_admin_menu",
        title = "AmericasM Staff Admin Panel",
        onExit = function()
            clientAdminState.menuOpen = false
        end,
        options = {
            {
                title = "Toggle Noclip",
                description = "Toggle free-flight staff camera movement",
                onSelect = function()
                    TriggerServerEvent("cta:adminmenu:action", "noclip", {})
                end,
            },
            {
                title = "Heal / Revive Self",
                description = "Restore full health and clear downed state",
                onSelect = function()
                    TriggerServerEvent("cta:adminmenu:action", "heal", {})
                end,
            },
            {
                title = "Spawn Staff Vehicle",
                description = "Spawn a server-authoritative vehicle by model name",
                onSelect = function()
                    lib.inputDialog("Spawn Vehicle", {
                        { type = "input", label = "Model Name", default = "sultan" },
                    }, function(values)
                        if type(values) == "table" and values[1] and tostring(values[1]) ~= "" then
                            TriggerServerEvent("cta:adminmenu:action", "car", { tostring(values[1]) })
                        end
                    end)
                end,
            },
            {
                title = "Delete Nearby Vehicle",
                description = "Remove current or closest vehicle",
                onSelect = function()
                    TriggerServerEvent("cta:adminmenu:action", "dv", {})
                end,
            },
            {
                title = "Teleport to Coordinates",
                description = "Teleport to finite world X / Y / Z coordinates",
                onSelect = function()
                    lib.inputDialog("Teleport to Coords", {
                        { type = "number", label = "X", default = -5361 },
                        { type = "number", label = "Y", default = 3481 },
                        { type = "number", label = "Z", default = 67 },
                    }, function(values)
                        if type(values) == "table" and values[1] and values[2] and values[3] then
                            TriggerServerEvent("cta:adminmenu:action", "tpwp", { values[1], values[2], values[3] })
                        end
                    end)
                end,
            },
            {
                title = "Spectate Player",
                description = "Spectate a player by server ID (or 'off')",
                onSelect = function()
                    lib.inputDialog("Spectate Player", {
                        { type = "input", label = "Player ID or 'off'", default = "off" },
                    }, function(values)
                        if type(values) == "table" and values[1] then
                            TriggerServerEvent("cta:adminmenu:action", "spectate", { tostring(values[1]) })
                        end
                    end)
                end,
            },
            {
                title = "Toggle Live Resmon",
                description = "Request live server/client resource monitor telemetry",
                onSelect = function()
                    TriggerServerEvent("cta:resmon:requestSnapshot")
                end,
            },
        },
    })
end

local function toggleAdminMenu()
    clientAdminState.menuOpen = not clientAdminState.menuOpen
    if clientAdminState.menuOpen then
        if type(lib) == "table" and type(lib.showContext) == "function" then
            lib.showContext("americasm_admin_menu")
        elseif ShowHelpText then
            ShowHelpText("Staff Menu: /noclip | /spectate <id> | /tpwp <x> <y> <z> | /heal | /admindv | /car <model>")
        end
    else
        if type(lib) == "table" and type(lib.hideContext) == "function" then
            lib.hideContext(false)
        elseif ShowHelpText then
            ShowHelpText("Staff Menu closed.")
        end
    end
end

RegisterKeyMapping("+cta_admin_menu", "Toggle Staff Admin Menu", "keyboard", AdminMenuConfig.toggleKey)
RegisterKeyMapping("+americasm_admin_panel", "Open Staff Admin Panel (F10)", "keyboard", "F10")

RegisterCommand("+cta_admin_menu", function(_src, _args)
    toggleAdminMenu()
end, false)

RegisterCommand("+americasm_admin_panel", function(_src, _args)
    toggleAdminMenu()
end, false)

RegisterNetEvent("cta:adminmenu:setNoclip", function(enabled)
    clientAdminState.noclip = (enabled == true)
    notifyAdmin("Admin", "Noclip: " .. (clientAdminState.noclip and "ON" or "OFF"), "info")
end)

RegisterNetEvent("cta:adminmenu:setSpectate", function(targetId)
    clientAdminState.spectateTarget = math.floor(tonumber(targetId) or 0)
    if clientAdminState.spectateTarget > 0 then
        notifyAdmin("Admin", "Spectating player #" .. tostring(clientAdminState.spectateTarget), "info")
    else
        notifyAdmin("Admin", "Spectate stopped.", "info")
    end
end)

RegisterNetEvent("cta:adminmenu:teleport", function(coords)
    if type(coords) == "table" then
        clientAdminState.lastTeleport = coords
        notifyAdmin("Admin", "Admin teleport applied.", "success")
    end
end)

RegisterNetEvent("cta:adminmenu:heal", function(_info)
    notifyAdmin("Admin", "Health & stamina restored by staff.", "success")
end)

RegisterNetEvent("cta:adminmenu:deleteVehicle", function(_info)
    notifyAdmin("Admin", "Vehicle removed.", "info")
end)

RegisterNetEvent("cta:adminmenu:spawnVehicle", function(info)
    if type(info) == "table" then
        clientAdminState.lastVehicleModel = info.model
        notifyAdmin("Admin", "Admin vehicle spawned: " .. tostring(info.model or ""), "success")
    end
end)

exports("GetAdminClientState", function()
    return clientAdminState
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-admin-menu" then
        registerAdminContexts()
        print("americasm-admin-menu client v2 ready (F9/F10 Flat Industrial NUI, server-enforced ACE)")
    end
end)
