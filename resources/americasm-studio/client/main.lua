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

local stopWorldTools -- set below: free camera off, markers away

local function hide()
    open = false
    lastState = nil
    stopWorldTools()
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
    stopWorldTools()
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

-- One object changed: patch the last full state instead of sending the whole scene again.
RegisterNetEvent("studio:obj", function(msg)
    local st = lastState
    if pending ~= nil or st == nil or type(msg) ~= "table" or type(st.scene) ~= "table" or st.scene.id ~= msg.scene then
        return
    end
    local i, n = tonumber(msg.i), tonumber(msg.n)
    if i == nil or n == nil or type(msg.obj) ~= "table" or type(st.objects) ~= "table" or i < 1 or i > n then
        return
    end
    for k = #st.objects, n + 1, -1 do
        st.objects[k] = nil
    end
    st.objects[i] = msg.obj
    st.scene.objects = n
    st.selected = tonumber(msg.selected) or st.selected
    st.dirty = msg.dirty == true
    showState(st)
end)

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
            TriggerServerEvent("studio:act", data.action, a[1], a[2], a[3], a[4], a[5], a[6])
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
        stopWorldTools()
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

------------------------------------------------------------------------------------------------
-- Free camera and the mouse in the world
------------------------------------------------------------------------------------------------
-- The panel keeps the mouse. Clicks outside the panel land on the page behind it, which sends
-- them here: a picked catalogue item is placed where you click, a click near an object selects
-- it, and dragging it moves it. With the free camera (F) WASD flies and the right mouse button
-- looks around; the page sends those keys too, because a focused page keeps them from the game.

local cfg = StudioConfig
local MOUSE_LOOK = 0.0035 -- radians per pixel the mouse moves with the right button held
local PICK_RADIUS = 2.5 -- metres from the clicked point to an object to select it
local camMove = { forward = 0.0, right = 0.0, up = 0.0, fast = false }
local camLook = { yaw = 0.0, pitch = 0.0 }
local armed = nil -- { kind, model, label } placed with the next click
local drag = nil -- { index, hit, moved }
local marks = {} -- name -> { handle, key }
local flying = false

local function num(v, d)
    v = tonumber(v)
    if v == nil or v ~= v or v == math.huge or v == -math.huge then
        return d
    end
    return v
end

local function mark(name, p, kind, size, r, g, b)
    local m = marks[name]
    if p == nil then
        if m and type(RemoveWorldMarker) == "function" then
            pcall(RemoveWorldMarker, m.handle)
        end
        marks[name] = nil
        return
    end
    local key = string.format("%.1f|%.1f|%.1f", p.x, p.y, p.z)
    if m and m.key == key then
        return
    end
    mark(name, nil)
    if type(RegisterWorldMarker) ~= "function" then
        return
    end
    local ok, handle = pcall(RegisterWorldMarker, {
        x = p.x, y = p.y, z = p.z, kind = kind, drawDist = 150.0,
        scale = { x = size, y = size, z = 0.6 },
        color = { r = r, g = g, b = b, a = 200 },
    })
    if ok and handle and handle ~= 0 then
        marks[name] = { handle = handle, key = key }
    end
end

local function playerPos()
    if type(GetEntityCoords) ~= "function" or type(PlayerPedId) ~= "function" then
        return nil
    end
    local ok, c = pcall(GetEntityCoords, PlayerPedId())
    if not ok or c == nil then
        return nil
    end
    return { x = num(c.x or c[1], 0.0), y = num(c.y or c[2], 0.0), z = num(c.z or c[3], 0.0) }
end

local function showSelected()
    local o = lastState and lastState.selected and lastState.objects and lastState.objects[lastState.selected]
    if o and drag == nil then
        mark("selected", { x = o.x, y = o.y, z = o.z + 0.05 }, 0, 1.4, 91, 142, 28)
    elseif drag == nil then
        mark("selected", nil)
    end
end

local function setFlying(on)
    if on and not flying then
        flying = StudioView.startFree()
        if not flying then
            nui({ action = "notice", text = "The free camera is not available in this game build." })
        end
    elseif not on and flying then
        StudioView.stopFree()
        flying = false
    end
    camMove = { forward = 0.0, right = 0.0, up = 0.0, fast = false }
    nui({ action = "freecam", on = flying })
end

stopWorldTools = function()
    setFlying(false)
    armed, drag = nil, nil
    for name in pairs(marks) do
        mark(name, nil)
    end
end

-- The camera moves on the script tick (20 times a second).
CreateThread(function()
    local last = GetGameTimer()
    while true do
        Wait(0)
        local now = GetGameTimer()
        local dt = math.min(0.25, math.max(0.0, (now - last) / 1000.0))
        last = now
        if flying then
            local look = { yaw = camLook.yaw, pitch = camLook.pitch }
            camLook.yaw, camLook.pitch = 0.0, 0.0
            local speed = cfg.freeCamSpeed * (camMove.fast and cfg.fastFactor or 1.0)
            StudioView.fly(camMove, look, dt, speed, playerPos(), cfg.freeCamRange)
        end
        if open then
            showSelected()
        end
    end
end)

-- Index of the scene object nearest to a world point, within PICK_RADIUS.
local function objectNear(p)
    if lastState == nil or type(lastState.objects) ~= "table" then
        return nil
    end
    local best, bestD = nil, PICK_RADIUS * PICK_RADIUS
    for i, o in ipairs(lastState.objects) do
        local dx, dy, dz = o.x - p.x, o.y - p.y, (o.z - p.z) * 0.5
        local d = dx * dx + dy * dy + dz * dz
        if d < bestD then
            best, bestD = i, d
        end
    end
    return best
end

local function pickAt(data)
    local w, h = num(data.w, 0), num(data.h, 0)
    if w <= 0 or h <= 0 then
        return nil
    end
    local nx = num(data.x, w / 2) / w * 2.0 - 1.0
    local ny = 1.0 - num(data.y, h / 2) / h * 2.0
    -- The server takes nothing past mouseReach from the player, so the ray only needs to reach
    -- that far past the camera's distance from the player.
    local reach = cfg.mouseReach + cfg.freeCamRange
    local me, cam = playerPos(), StudioView.pose()
    if me and cam then
        local dx, dy, dz = cam.x - me.x, cam.y - me.y, cam.z - me.z
        reach = math.min(reach, cfg.mouseReach + math.sqrt(dx * dx + dy * dy + dz * dz))
    end
    return StudioView.pick(nx, ny, w / h, reach)
end

local function act(action, ...)
    TriggerServerEvent("studio:act", action, ...)
end

local function onMouse(data)
    if lastState == nil then
        return
    end
    local phase = data.phase
    local hit = pickAt(data)
    if phase == "down" then
        if armed then
            return
        end
        local i = hit and objectNear(hit)
        if i then
            drag = { index = i, hit = hit, moved = false }
            if lastState.selected ~= i then
                act("select", i)
            end
        end
    elseif phase == "move" then
        if drag and hit then
            drag.hit, drag.moved = hit, true
            mark("selected", nil)
            mark("drop", { x = hit.x, y = hit.y, z = hit.z + 0.05 }, 0, 1.4, 220, 226, 232)
        elseif armed and hit then
            mark("drop", { x = hit.x, y = hit.y, z = hit.z + 0.05 }, 0, 1.0, 91, 142, 28)
        end
    elseif phase == "up" then
        mark("drop", nil)
        if armed then
            local a = armed
            if hit then
                act("placeAt", a.kind, a.model, hit.x, hit.y, hit.z, StudioView.headingDegrees())
            else
                act("place", a.kind, a.model)
                nui({ action = "notice", text = "No ground under the mouse: placed in front of you." })
            end
            if not data.shift then
                armed = nil
                nui({ action = "armed", model = nil })
            end
        elseif drag then
            local d = drag
            drag = nil
            if d.moved and d.hit then
                local o = lastState.objects[d.index]
                act("put", d.index, d.hit.x, d.hit.y, d.hit.z, o and o.h or 0.0)
            end
        end
    end
end

if type(RegisterNUICallback) == "function" then
    local function reply(cb)
        if type(cb) == "function" then
            cb({ ok = true })
        end
    end
    RegisterNUICallback("freecam", function(data, cb)
        setFlying(type(data) == "table" and data.on == true)
        reply(cb)
    end)
    RegisterNUICallback("camKeys", function(data, cb)
        if type(data) == "table" then
            camMove.forward = math.max(-1.0, math.min(1.0, num(data.forward, 0.0)))
            camMove.right = math.max(-1.0, math.min(1.0, num(data.right, 0.0)))
            camMove.up = math.max(-1.0, math.min(1.0, num(data.up, 0.0)))
            camMove.fast = data.fast == true
        end
        reply(cb)
    end)
    RegisterNUICallback("camLook", function(data, cb)
        if type(data) == "table" and flying then
            -- Mouse right turns right (the game's yaw grows to the left), mouse up looks up.
            camLook.yaw = camLook.yaw - num(data.dx, 0.0) * MOUSE_LOOK
            camLook.pitch = camLook.pitch - num(data.dy, 0.0) * MOUSE_LOOK
        end
        reply(cb)
    end)
    RegisterNUICallback("arm", function(data, cb)
        if type(data) == "table" and type(data.model) == "string" then
            armed = { kind = data.kind == "vehicle" and "vehicle" or "prop", model = data.model }
        else
            armed = nil
            mark("drop", nil)
        end
        reply(cb)
    end)
    RegisterNUICallback("mouse", function(data, cb)
        if type(data) == "table" then
            onMouse(data)
        end
        reply(cb)
    end)
end

RegisterCommand("+studiofocus", function()
    if open then
        if focus then
            stopWorldTools()
        end
        setFocus(not focus)
    end
end)
RegisterCommand("-studiofocus", function() end)
RegisterKeyMapping("+studiofocus", "Studio: switch between the panel and walking", "keyboard", StudioConfig.focusKey)

AddEventHandler("onResourceStop", function(name)
    if name == "americasm-studio" then
        stopWorldTools()
        clearBlips()
        if focus then
            setFocus(false)
        end
    end
end)
