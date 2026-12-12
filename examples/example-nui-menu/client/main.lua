-- Client NUI controller for example-nui-menu.
local isOpen = false

local ACTIONS = {
    { id = "position", title = "Position", detail = "Show my last position on the server." },
    { id = "player", title = "Player ID", detail = "Show my session ID." },
}

local function setMenuOpen(open)
    isOpen = open
    SetNuiFocus(open, open)
    SendNUIMessage({
        type = "example_nui:toggle",
        open = open,
        actions = ACTIONS,
    })
end

RegisterCommand("nui_example", function()
    setMenuOpen(not isOpen)
end, false)

RegisterKeyMapping("nui_example", "Toggle Example NUI Menu", "keyboard", "F3")

RegisterNUICallback("close", function(_, cb)
    setMenuOpen(false)
    if cb then
        cb({ ok = true })
    end
end)

RegisterNUICallback("selectAction", function(data, cb)
    local actionId = type(data) == "table" and data.actionId or nil
    if type(actionId) == "string" then
        TriggerServerEvent("example_nui:runAction", actionId)
    end
    setMenuOpen(false)
    if cb then
        cb({ ok = true })
    end
end)

RegisterNetEvent("example_nui:result")
AddEventHandler("example_nui:result", function(_, message)
    if type(message) == "string" then
        ShowNotification("[NUI Menu] " .. message)
    end
end)
