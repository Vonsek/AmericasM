-- Game modes on the player's screen: the Page Up menu, the round HUD, results, the vote and the race
-- checkpoint on the map. The server decides everything; this file only shows it.

local menuOpen = false
local focusOwned = false
local lastHud = nil
local checkpointBlip = nil

local function nui(msg)
    if type(SendNUIMessage) == "function" then
        pcall(SendNUIMessage, msg)
    end
end

local function setFocus(on)
    if type(SetNuiFocus) ~= "function" then
        focusOwned = on
        return on
    end
    if on then
        local ok, res = pcall(SetNuiFocus, true, true)
        focusOwned = ok and res ~= false
        return focusOwned
    end
    if focusOwned then
        focusOwned = false
        pcall(SetNuiFocus, false, false)
    end
    return false
end

local function needsFocus()
    return menuOpen or (lastHud ~= nil and lastHud.state == "voting" and lastHud.myVote == nil)
end

local function syncFocus()
    setFocus(needsFocus())
end

local function openMenu()
    menuOpen = true
    nui({ action = "menu", open = true })
    TriggerServerEvent("gamemodes:requestMenu")
    syncFocus()
    return true
end

local function closeMenu()
    menuOpen = false
    nui({ action = "menu", open = false })
    syncFocus()
end

local function clearCheckpoint()
    if checkpointBlip ~= nil and type(RemoveBlip) == "function" then
        pcall(RemoveBlip, checkpointBlip)
    end
    checkpointBlip = nil
end

RegisterCommand("modes", function()
    if menuOpen then
        closeMenu()
    else
        openMenu()
    end
end)
RegisterCommand("+gamemodes", function()
    if menuOpen then
        closeMenu()
    else
        openMenu()
    end
end)
RegisterCommand("-gamemodes", function() end)
RegisterKeyMapping("+gamemodes", "Game modes menu", "keyboard", GameModesConfig.menuKey)

RegisterNetEvent("gamemodes:menu", function(data)
    if type(data) ~= "table" then
        return
    end
    nui({ action = "modes", modes = data.modes or {}, inLobby = data.inLobby == true })
end)

RegisterNetEvent("gamemodes:hud", function(snap)
    if type(snap) ~= "table" then
        lastHud = nil
        clearCheckpoint()
        nui({ action = "hud", hud = false })
        syncFocus()
        return
    end
    lastHud = snap
    if snap.state ~= "running" then
        clearCheckpoint()
    end
    nui({ action = "hud", hud = snap })
    syncFocus()
end)

RegisterNetEvent("gamemodes:checkpoint", function(cp)
    clearCheckpoint()
    if type(cp) ~= "table" then
        nui({ action = "checkpoint", checkpoint = false })
        return
    end
    if type(AddBlipForCoord) == "function" then
        local ok, id = pcall(AddBlipForCoord, cp.x, cp.y, cp.z, "Checkpoint " .. tostring(cp.index))
        if ok and id then
            checkpointBlip = id
            if type(SetBlipColour) == "function" then
                pcall(SetBlipColour, id, 0x2EB872)
            end
            if type(SetBlipRoute) == "function" then
                pcall(SetBlipRoute, id, true)
            end
        end
    end
    nui({ action = "checkpoint", checkpoint = cp })
    if type(ShowNotification) == "function" and cp.index > 1 then
        pcall(ShowNotification, "Checkpoint " .. tostring(cp.index - 1) .. " / " .. tostring(cp.total))
    end
end)

if type(RegisterNUICallback) == "function" then
    RegisterNUICallback("join", function(data, cb)
        if type(data) == "table" and type(data.id) == "string" then
            TriggerServerEvent("gamemodes:join", data.id)
        end
        closeMenu()
        if type(cb) == "function" then
            cb({ ok = true })
        end
    end)
    RegisterNUICallback("leave", function(_data, cb)
        TriggerServerEvent("gamemodes:leave")
        closeMenu()
        if type(cb) == "function" then
            cb({ ok = true })
        end
    end)
    RegisterNUICallback("vote", function(data, cb)
        if type(data) == "table" and type(data.id) == "string" then
            TriggerServerEvent("gamemodes:vote", data.id)
            if lastHud then
                lastHud.myVote = data.id
            end
        end
        syncFocus()
        if type(cb) == "function" then
            cb({ ok = true })
        end
    end)
    RegisterNUICallback("close", function(_data, cb)
        closeMenu()
        if lastHud and lastHud.state == "voting" and lastHud.myVote == nil then
            -- Esc during the vote: no vote, give the mouse back.
            lastHud.myVote = ""
            syncFocus()
        end
        if type(cb) == "function" then
            cb({ ok = true })
        end
    end)
end

AddEventHandler("onResourceStop", function(resName)
    if resName == "americasm-gamemodes" then
        clearCheckpoint()
        menuOpen = false
        setFocus(false)
    end
end)

exports("OpenMenu", function()
    return openMenu()
end)

exports("IsInRound", function()
    return lastHud ~= nil and lastHud.state == "running"
end)
