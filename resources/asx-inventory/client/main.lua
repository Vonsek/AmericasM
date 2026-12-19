-- Inventory screen and hotbar keys. The client only shows what the server sends and asks for
-- moves; the server decides every change.

local isOpen = false
local pockets, other = nil, nil

local function nui(action, data)
    SendNUIMessage({ action = action, data = data })
end

local function close()
    if not isOpen then
        return
    end
    isOpen = false
    SetNuiFocus(false, false)
    nui("close")
    if other then
        other = nil
        CreateThread(function()
            lib.callback.await("asx:inventory:close")
        end)
    end
end

local function show()
    isOpen = true
    nui("open", { player = pockets, other = other, items = ASXItems, hotbar = ASXInventoryConfig.hotbarSlots })
    SetNuiFocus(true, true)
end

local function open()
    if isOpen or not ASX.IsPlayerLoaded() then
        return
    end
    CreateThread(function()
        local data = lib.callback.await("asx:inventory:get")
        if type(data) ~= "table" or data.player == nil then
            return
        end
        pockets, other = data.player, data.other
        show()
    end)
end

local function use(slot)
    if not ASX.IsPlayerLoaded() then
        return
    end
    CreateThread(function()
        local res = lib.callback.await("asx:inventory:use", slot)
        if type(res) == "table" and not res.ok and res.error then
            nui("toast", res.error)
        end
    end)
end

lib.addKeybind({ name = "asx_inventory", description = "Open inventory", defaultKey = "I", onPressed = function()
    if isOpen then
        close()
    else
        open()
    end
end })

--- Opens the trunk of the nearest unlocked car, or the glovebox when sitting in one; the
--- server checks reach and the lock.
local function trunk()
    if isOpen or not ASX.IsPlayerLoaded() then
        return
    end
    CreateThread(function()
        local res = lib.callback.await("asx:inventory:trunk")
        if type(res) == "table" and not res.ok and res.error then
            lib.notify(res.error)
        end
    end)
end

lib.addKeybind({ name = "asx_trunk", description = "Open the trunk of the car next to you, or the glovebox from inside", defaultKey = "K", onPressed = trunk })

--- Picks up the closest prop this player set down; the server checks reach and owner.
local function pickup()
    if isOpen or not ASX.IsPlayerLoaded() then
        return
    end
    CreateThread(function()
        local res = lib.callback.await("asx:inventory:pickup")
        if type(res) == "table" and res.ok then
            lib.notify(("Picked up the %s."):format(tostring(res.value):lower()))
        elseif type(res) == "table" and res.error then
            lib.notify(res.error)
        end
    end)
end

lib.addKeybind({ name = "asx_pickup", description = "Pick up something you set down", defaultKey = "G", onPressed = pickup })

for i = 1, ASXInventoryConfig.hotbarSlots do
    lib.addKeybind({ name = "asx_hotbar_" .. i, description = "Use hotbar slot " .. i, defaultKey = tostring(i), onPressed = function()
        if not isOpen then
            use(i)
        end
    end })
end

RegisterNetEvent("asx:inventory:update", function(snap)
    if type(snap) ~= "table" then
        return
    end
    if pockets == nil or snap.id == pockets.id or (snap.kind == "player" and other == nil) then
        pockets = snap
    elseif other and (snap.id == other.id or (snap.kind == "drop" and other.kind == "drop")) then
        -- A drop replaces the empty ground once something is put down, and the other way round.
        other = snap
    end
    if isOpen then
        nui("update", { player = pockets, other = other })
    end
end)

RegisterNetEvent("asx:inventory:open", function(data)
    if type(data) ~= "table" then
        return
    end
    pockets, other = data.player or pockets, data.other
    show()
end)

-- Going down closes the window and hands the mouse back, as the weapon wheel does.
RegisterNetEvent("cta:death:downed", function()
    close()
end)

RegisterNetEvent("asx:playerLogout", function()
    close()
    pockets, other = nil, nil
end)

RegisterNUICallback("move", function(data, cb)
    CreateThread(function()
        local res = lib.callback.await("asx:inventory:move", data.fromId, data.fromSlot, data.toId, data.toSlot, data.count)
        if type(res) ~= "table" then
            res = { ok = false, error = "no answer from the server" }
        end
        if not res.ok then
            nui("toast", res.error == "busy" and "The server is busy. Try again in a moment." or res.error)
        end
        nui("settled")
        cb(res)
    end)
end)

RegisterNUICallback("use", function(data, cb)
    use(tonumber(data.slot))
    cb({ ok = true })
end)

RegisterNUICallback("close", function(_, cb)
    close()
    cb({ ok = true })
end)

exports("IsOpen", function()
    return isOpen
end)

AddEventHandler("onResourceStop", function(name)
    if name == GetCurrentResourceName() and isOpen then
        SetNuiFocus(false, false)
    end
end)

-- Local event used by the in-game check (asx-livecheck) to open or close this screen without key
-- presses. The server cannot send it, and every action on the screen is still checked server-side.
AddEventHandler("asx:dev:screen", function(what, arg)
    if what == "inventory" then
        open()
    elseif what == "close" and isOpen then
        close()
    end
end)
