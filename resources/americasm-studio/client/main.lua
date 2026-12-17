-- Studio on the player's screen: the panel, the race markers on the map, and the key that
-- hands the mouse back so you can walk to the next spot.

local open = false
local focus = false
local blips = {}
local lastState = nil

local function nui(msg)
    if type(SendNUIMessage) == "function" then
        pcall(SendNUIMessage, msg)
    end
end

local function setFocus(on)
    focus = on == true
    if type(SetNuiFocus) == "function" then
        pcall(SetNuiFocus, focus, focus)
    end
    nui({ action = "focus", focus = focus })
end

local function clearBlips()
    for _, id in ipairs(blips) do
        pcall(RemoveBlip, id)
    end
    blips = {}
end

local function drawRace(state)
    clearBlips()
    if type(AddBlipForCoord) ~= "function" or type(state) ~= "table" then
        return
    end
    for i, p in ipairs(state.checkpoints or {}) do
        local ok, id = pcall(AddBlipForCoord, p.x, p.y, p.z, "Checkpoint " .. i)
        if ok and id then
            blips[#blips + 1] = id
        end
    end
    for i, p in ipairs(state.grid or {}) do
        local ok, id = pcall(AddBlipForCoord, p.x, p.y, p.z, "Start " .. i)
        if ok and id then
            blips[#blips + 1] = id
            if type(SetBlipColour) == "function" then
                pcall(SetBlipColour, id, 0x5B8E1C)
            end
        end
    end
end

local function show()
    open = true
    nui({ action = "open" })
    setFocus(true)
end

local function hide()
    open = false
    lastState = nil
    clearBlips()
    nui({ action = "close" })
    setFocus(false)
end

RegisterNetEvent("studio:open", function()
    show()
end)

RegisterNetEvent("studio:closed", function()
    hide()
end)

RegisterNetEvent("studio:home", function(data)
    lastState = nil
    clearBlips()
    if not open then
        show()
    end
    nui({ action = "home", data = data })
end)

RegisterNetEvent("studio:state", function(state)
    lastState = state
    if not open then
        show()
    end
    drawRace(state)
    nui({ action = "state", state = state })
end)

-- Panel buttons go to the server as one action each; the server checks the permission.
local ACTIONS = {
    home = true, create = true, edit = true, place = true, select = true, nudge = true, set = true,
    bring = true, visit = true, duplicate = true, remove = true, addGrid = true, addCheckpoint = true,
    removePoint = true, rename = true, save = true, close = true, exit = true, publish = true,
    unpublish = true, delete = true,
}

if type(RegisterNUICallback) == "function" then
    RegisterNUICallback("act", function(data, cb)
        if type(data) == "table" and type(data.action) == "string" and ACTIONS[data.action] then
            local a = type(data.args) == "table" and data.args or {}
            TriggerServerEvent("studio:act", data.action, a[1], a[2], a[3], a[4], a[5])
            -- Walk to the spot first: these use where you stand.
            if data.action == "addGrid" or data.action == "addCheckpoint" or data.action == "bring" or data.action == "place" then
                setFocus(true)
            end
        end
        if type(cb) == "function" then
            cb({ ok = true })
        end
    end)
    RegisterNUICallback("walk", function(_data, cb)
        setFocus(false)
        if type(cb) == "function" then
            cb({ ok = true })
        end
    end)
    RegisterNUICallback("hide", function(_data, cb)
        -- Esc on the start page closes Studio; inside a scene it only hands back the mouse.
        if lastState == nil then
            hide()
        else
            setFocus(false)
        end
        if type(cb) == "function" then
            cb({ ok = true })
        end
    end)
end

RegisterCommand("+studiofocus", function()
    if open then
        setFocus(not focus)
    end
end)
RegisterCommand("-studiofocus", function() end)
RegisterKeyMapping("+studiofocus", "Studio: switch between the panel and walking", "keyboard", StudioConfig.focusKey)

AddEventHandler("onResourceStop", function(name)
    if name == "americasm-studio" then
        clearBlips()
        if focus then
            setFocus(false)
        end
    end
end)
