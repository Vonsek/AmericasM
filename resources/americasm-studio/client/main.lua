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

-- The server sends a header with list lengths, then the lists in parts (studio:part), because
-- one event can carry at most 900 bytes. `done(data)` runs once every list is complete.
local pending = nil

local function finishIfComplete()
    local p = pending
    if p == nil then
        return
    end
    for key, n in pairs(p.counts) do
        if p.got[key] < n then
            return
        end
    end
    pending = nil
    p.done(p.data)
end

local function receive(header, done)
    if type(header) ~= "table" then
        return
    end
    local counts = type(header.counts) == "table" and header.counts or {}
    local got = {}
    for key, n in pairs(counts) do
        header[key] = {}
        got[key] = 0
        counts[key] = tonumber(n) or 0
    end
    pending = { serial = header.serial, counts = counts, got = got, data = header, done = done }
    finishIfComplete()
end

RegisterNetEvent("studio:part", function(serial, key, first, items)
    local p = pending
    if p == nil or p.serial ~= serial or p.counts[key] == nil or type(items) ~= "table" then
        return
    end
    local list = p.data[key]
    first = math.floor(tonumber(first) or 1)
    for i, item in ipairs(items) do
        local at = first + i - 1
        if at >= 1 and at <= p.counts[key] and list[at] == nil then
            list[at] = item
            p.got[key] = p.got[key] + 1
        end
    end
    finishIfComplete()
end)

local function showHome(data)
    lastState = nil
    clearBlips()
    if not open then
        show()
    end
    -- The catalogue is shared data: built here, not sent (it is over the 900-byte event limit).
    if type(data) == "table" then
        data.catalogue = StudioCatalogue()
    end
    nui({ action = "home", data = data })
end

local function showState(state)
    lastState = state
    if not open then
        show()
    end
    drawRace(state)
    nui({ action = "state", state = state })
end

RegisterNetEvent("studio:home", function(header)
    receive(header, showHome)
end)

RegisterNetEvent("studio:state", function(header)
    receive(header, showState)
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
