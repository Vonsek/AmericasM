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

-- Lists arrive in parts (one event carries at most 900 bytes): `from` 1 starts a new list.
local function collect(list, data)
    if data.from == 1 or list == nil then
        list = {}
    end
    for i, row in ipairs(type(data.rows) == "table" and data.rows or {}) do
        list[data.from + i - 1] = row
    end
    return list
end

local menuModes = {}
local menuInLobby = false
local results = nil

RegisterNetEvent("gamemodes:menu", function(data)
    if type(data) ~= "table" or type(data.from) ~= "number" then
        return
    end
    if data.from == 1 then
        menuInLobby = data.inLobby == true
    end
    menuModes = collect(menuModes, data)
    nui({ action = "modes", modes = menuModes, inLobby = menuInLobby })
end)

local function showHud()
    if lastHud == nil then
        nui({ action = "hud", hud = false })
        return
    end
    local st = lastHud.state
    lastHud.results = (st == "results" or st == "voting") and results or nil
    nui({ action = "hud", hud = lastHud })
end

RegisterNetEvent("gamemodes:hud", function(snap)
    if type(snap) ~= "table" then
        lastHud = nil
        results = nil
        clearCheckpoint()
        showHud()
        syncFocus()
        return
    end
    -- The board and the vote follow in their own events; keep the last ones until then.
    snap.board = lastHud and lastHud.board or {}
    if snap.state == "voting" and lastHud and lastHud.state == "voting" then
        snap.vote = lastHud.vote
        snap.myVote = lastHud.myVote
    end
    if snap.state ~= "results" and snap.state ~= "voting" then
        results = nil
    end
    lastHud = snap
    if snap.state ~= "running" then
        clearCheckpoint()
    end
    showHud()
    syncFocus()
end)

RegisterNetEvent("gamemodes:board", function(data)
    if lastHud == nil or type(data) ~= "table" or type(data.from) ~= "number" then
        return
    end
    lastHud.board = collect(data.from == 1 and nil or lastHud.board, data)
    showHud()
end)

RegisterNetEvent("gamemodes:vote", function(data)
    if lastHud == nil or type(data) ~= "table" then
        return
    end
    lastHud.vote = data.options
    if data.myVote ~= nil or lastHud.myVote == nil then
        lastHud.myVote = data.myVote
    end
    showHud()
    syncFocus()
end)

RegisterNetEvent("gamemodes:results", function(data)
    if type(data) ~= "table" or type(data.from) ~= "number" then
        return
    end
    if data.from == 1 then
        results = { mode = data.mode, label = data.label, winnerTeam = data.winnerTeam, players = {} }
    end
    if results then
        results.players = collect(results.players, data)
        showHud()
    end
end)

-- Entering a round: tell the server which weapons are ours already, so it hands back only the
-- round's own weapons afterwards and keeps the ones we bought.
RegisterNetEvent("gamemodes:ownedWeapons", function()
    local hashes = {}
    if type(GetOwnedWeapons) == "function" then
        local ok, list = pcall(GetOwnedWeapons)
        for _, w in ipairs(ok and type(list) == "table" and list or {}) do
            if type(w) == "table" and type(w.hash) == "number" and #hashes < 64 then
                hashes[#hashes + 1] = w.hash
            end
        end
    end
    TriggerServerEvent("gamemodes:ownedWeapons", hashes)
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
