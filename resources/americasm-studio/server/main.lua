-- Studio on the server: building sessions, the draft world, publishing.
--
-- While building, a player is in their own world (routing bucket) where the draft scene stands
-- as real server objects, so what they see is what everyone will see after Publish.

local cfg = StudioConfig
local sessions = {} -- [playerId] = { scene, drafts = { [index] = { kind, id } }, bucket, returnTo, dirty }
local live = {} -- [sceneId] = { { kind, id } } published objects
local copies = {} -- [handle] = { { kind, id } } a published scene shown in another world (a race round)
-- Handles start from the clock, so one left over in game modes from before a Studio restart
-- never matches a new copy.
local nextCopy = os.time() * 1000
local liveCount = 0

local function pidOf(v)
    local n = tonumber(v)
    if n == nil or n ~= n or n < 1 or n > 65535 or math.floor(n) ~= n then
        return nil
    end
    return math.floor(n)
end

local function allowed(pid)
    return type(lib) == "table" and lib.isAllowed(pid, cfg.ace)
end

local function tell(pid, text, kind)
    if type(NotifyPlayer) == "function" then
        pcall(NotifyPlayer, pid, { title = "Studio", description = text, type = kind or "inform" })
    else
        TriggerClientEvent("cta:ui:chatMessage", pid, "Studio", text)
    end
end

local function finite(n)
    return type(n) == "number" and n == n and n ~= math.huge and n ~= -math.huge
end

------------------------------------------------------------------------------------------------
-- Objects in the world
------------------------------------------------------------------------------------------------

local function spawn(o, bucket)
    if o.t == "v" then
        if type(SpawnServerVehicle) ~= "function" then
            return nil
        end
        local spec = type(LookupVehicleModel) == "function" and LookupVehicleModel(o.m) or nil
        local ok, id = pcall(SpawnServerVehicle, spec and spec.hash or o.m, o.x, o.y, o.z, math.rad(o.h), {
            routing_bucket = bucket,
            persist = false,
            locked = true,
            plate = "STUDIO",
        })
        if ok and type(id) == "number" and id > 0 then
            return { kind = "v", id = id }
        end
        return nil
    end
    if type(SpawnWorldProp) ~= "function" then
        return nil
    end
    local ok, id = pcall(SpawnWorldProp, o.m, o.x, o.y, o.z, math.rad(o.h), {
        frozen = true,
        routing_bucket = bucket,
        persist = false,
    })
    if ok and type(id) == "number" and id > 0 then
        return { kind = "p", id = id }
    end
    return nil
end

local function despawn(ref)
    if ref == nil then
        return
    end
    if ref.kind == "v" then
        pcall(DeleteServerVehicle, ref.id)
    else
        pcall(DeleteWorldProp, ref.id)
    end
end

------------------------------------------------------------------------------------------------
-- What the editor shows
------------------------------------------------------------------------------------------------

local function labelOf(o)
    if o.t == "v" then
        local spec = type(LookupVehicleModel) == "function" and LookupVehicleModel(o.m) or nil
        return spec and spec.label or o.m
    end
    for _, p in ipairs(cfg.props) do
        if p.model == o.m then
            return p.label
        end
    end
    return o.m
end

local function summary(scene)
    return {
        id = scene.id,
        name = scene.name,
        kind = scene.kind,
        author = scene.author,
        objects = #scene.objects,
        checkpoints = #scene.checkpoints,
        published = scene.published,
    }
end

-- A server event to a client carries at most 900 bytes, so lists go in small parts after a
-- header that holds their lengths. The client puts them back together (studio:part).
local PART_SIZE = { objects = 3, grid = 12, checkpoints = 12, scenes = 4 }
local partSerial = 0

local function sendInParts(pid, kind, header, lists)
    partSerial = partSerial + 1
    header.serial = partSerial
    header.counts = {}
    for key, list in pairs(lists) do
        header.counts[key] = #list
    end
    TriggerClientEvent("studio:" .. kind, pid, header)
    for key, list in pairs(lists) do
        local per = PART_SIZE[key] or 4
        for first = 1, #list, per do
            local part = {}
            for i = first, math.min(#list, first + per - 1) do
                part[#part + 1] = list[i]
            end
            TriggerClientEvent("studio:part", pid, partSerial, key, first, part)
        end
    end
end

local function objectView(s, i)
    local o = s.scene.objects[i]
    return { t = o.t, m = o.m, label = labelOf(o), x = o.x, y = o.y, z = o.z, h = o.h, ok = s.drafts[i] ~= nil }
end

local function sendState(pid, selected)
    local s = sessions[pid]
    if s == nil then
        return
    end
    local scene = s.scene
    local objs = {}
    for i in ipairs(scene.objects) do
        objs[i] = objectView(s, i)
    end
    if selected then
        s.selected = selected
    end
    sendInParts(pid, "state", {
        scene = summary(scene),
        selected = s.selected,
        dirty = s.dirty == true,
        limit = cfg.maxObjectsPerScene,
    }, { objects = objs, grid = scene.grid or {}, checkpoints = scene.checkpoints or {} })
end

-- The server's per-area prop cap: warn when a spot goes over it, once per crowded area (a spot
-- within the radius of the last warning counts as the same area).
local function zoneCheck(pid, s, i)
    local o = s.scene.objects[i]
    if o == nil or o.t ~= "p" then
        return
    end
    local r2, n = cfg.zoneRadius * cfg.zoneRadius, 0
    for _, p in ipairs(s.scene.objects) do
        if p.t == "p" then
            local dx, dy, dz = p.x - o.x, p.y - o.y, p.z - o.z
            if dx * dx + dy * dy + dz * dz <= r2 then
                n = n + 1
            end
        end
    end
    if n <= cfg.zoneProps then
        return
    end
    local w = s.zoneWarnedAt
    if w then
        local dx, dy, dz = w.x - o.x, w.y - o.y, w.z - o.z
        if dx * dx + dy * dy + dz * dz <= r2 then
            return
        end
    end
    s.zoneWarnedAt = { x = o.x, y = o.y, z = o.z }
    tell(pid, n .. " props within " .. math.floor(cfg.zoneRadius) .. " m here. The server shows at most "
        .. cfg.zoneProps .. " in one area: spread them out or some will not appear.", "warning")
end

-- One object changed (or was added at the end): send just that one, not the whole scene.
local function sendObject(pid, i, moved)
    local s = sessions[pid]
    if s == nil or s.scene.objects[i] == nil then
        return
    end
    if moved then
        zoneCheck(pid, s, i)
    end
    s.selected = i
    TriggerClientEvent("studio:obj", pid, {
        scene = s.scene.id,
        i = i,
        n = #s.scene.objects,
        obj = objectView(s, i),
        selected = i,
        dirty = s.dirty == true,
    })
end

local function sendHome(pid)
    local list = {}
    for _, id in ipairs(Storage.ids()) do
        local scene = Storage.load(id)
        if scene then
            list[#list + 1] = summary(scene)
        end
    end
    sendInParts(pid, "home", { live = liveCount, liveLimit = cfg.maxPublishedObjects }, { scenes = list })
end

------------------------------------------------------------------------------------------------
-- Building sessions
------------------------------------------------------------------------------------------------

local function enter(pid, scene)
    local s = {
        scene = scene,
        drafts = {},
        bucket = cfg.buildBucketBase + pid,
        dirty = false,
    }
    local x, y, z = GetPlayerCoords(pid)
    s.returnTo = { x = x, y = y, z = z, bucket = GetPlayerRoutingBucket(pid) }
    sessions[pid] = s
    SetPlayerRoutingBucket(pid, s.bucket)
    SetStateBag("player:" .. tostring(pid), "studio:editing", scene.id, true)
    local failed = 0
    for i, o in ipairs(scene.objects) do
        s.drafts[i] = spawn(o, s.bucket)
        if s.drafts[i] == nil then
            failed = failed + 1
        end
    end
    if failed > 0 then
        tell(pid, failed .. " object(s) could not be shown (unknown model or the server's object limit).", "warning")
    end
    sendState(pid, #scene.objects > 0 and 1 or nil)
end

local function leave(pid, dropped)
    local s = sessions[pid]
    if s == nil then
        return
    end
    sessions[pid] = nil
    for _, ref in pairs(s.drafts) do
        despawn(ref)
    end
    if s.dirty then
        if s.scene.published then
            -- What everyone sees changes only with Save or Publish: a published scene is never
            -- overwritten by a draft that was left (it would go live at the next restart).
            if not dropped then
                tell(pid, "Unsaved changes were thrown away. A published scene changes only with Save.", "warning")
            end
        else
            Storage.save(s.scene)
        end
    end
    SetStateBag("player:" .. tostring(pid), "studio:editing", false, true)
    if not dropped then
        SetPlayerRoutingBucket(pid, s.returnTo.bucket or 0)
        if finite(s.returnTo.x) then
            pcall(SetPlayerCoords, pid, s.returnTo.x, s.returnTo.y, s.returnTo.z)
        end
    end
end

-- Object `i` changed: show it again where it is now.
local function refresh(s, i)
    despawn(s.drafts[i])
    s.drafts[i] = s.scene.objects[i] and spawn(s.scene.objects[i], s.bucket) or nil
end

-- Indexes shift after a delete: rebuild the draft table from `from` on.
local function reindexFrom(s, from)
    for i = from, #s.scene.objects + 1 do
        despawn(s.drafts[i])
        s.drafts[i] = nil
    end
    for i = from, #s.scene.objects do
        s.drafts[i] = spawn(s.scene.objects[i], s.bucket)
    end
end

local function inFront(pid, dist)
    local x, y, z = GetPlayerCoords(pid)
    local h = tonumber(GetPlayerHeading(pid)) or 0.0
    if not finite(x) then
        return nil
    end
    return x - math.sin(h) * dist, y + math.cos(h) * dist, z, math.deg(h) % 360
end

------------------------------------------------------------------------------------------------
-- Publishing
------------------------------------------------------------------------------------------------

local function unpublishLive(id)
    for _, ref in ipairs(live[id] or {}) do
        despawn(ref)
        liveCount = liveCount - 1
    end
    live[id] = nil
end

local function trackOf(scene)
    local grid, cps = {}, {}
    for i, p in ipairs(scene.grid) do
        grid[i] = { x = p.x, y = p.y, z = p.z, heading = p.h }
    end
    for i, p in ipairs(scene.checkpoints) do
        cps[i] = { x = p.x, y = p.y, z = p.z }
    end
    -- `scene`: game modes puts this scene's barriers and props up in each round's own world.
    return { grid = grid, checkpoints = cps, scene = scene.id }
end

local function gamemodes()
    return exports["americasm-gamemodes"]
end

local function showLive(scene)
    unpublishLive(scene.id)
    local refs, failed = {}, 0
    for _, o in ipairs(scene.objects) do
        if liveCount >= cfg.maxPublishedObjects then
            failed = failed + 1
        else
            local ref = spawn(o, 0)
            if ref then
                refs[#refs + 1] = ref
                liveCount = liveCount + 1
            else
                failed = failed + 1
            end
        end
    end
    live[scene.id] = refs
    if scene.kind == "race" and gamemodes() ~= nil then
        local ok, res = pcall(function()
            return gamemodes():RegisterRaceTrack(scene.id, scene.name, trackOf(scene))
        end)
        if not ok or res ~= true then
            print("[americasm-studio] race " .. scene.id .. " not added to game modes: " .. tostring(res))
        end
    end
    return failed
end

-- What a race still lacks before it can be raced, or nil when it is ready.
local function raceProblem(scene)
    if scene.kind == "race" and (#scene.grid < 1 or #scene.checkpoints < 2) then
        return "A race needs at least 1 start spot and 2 checkpoints."
    end
    return nil
end

local function publish(id)
    local scene = Storage.load(id)
    if scene == nil then
        return false, "No such scene."
    end
    local problem = raceProblem(scene)
    if problem then
        return false, problem
    end
    scene.published = true
    Storage.save(scene)
    for _, s in pairs(sessions) do
        if s.scene.id == id then
            s.scene.published = true
        end
    end
    local failed = showLive(scene)
    if failed > 0 then
        return true, failed .. " object(s) could not be shown (unknown model or the object limit)."
    end
    return true
end

local function unpublish(id)
    local scene = Storage.load(id)
    if scene == nil then
        return false
    end
    scene.published = false
    Storage.save(scene)
    for _, s in pairs(sessions) do
        if s.scene.id == id then
            s.scene.published = false
        end
    end
    unpublishLive(id)
    local note = nil
    if scene.kind == "race" and gamemodes() ~= nil then
        local ok, removed, how = pcall(function()
            return gamemodes():RemoveMode("race_" .. id)
        end)
        if ok and removed == true and how == "queued" then
            note = "The race on it now finishes first, then it leaves game modes."
        end
    end
    return true, note
end

------------------------------------------------------------------------------------------------
-- Actions from the panel
------------------------------------------------------------------------------------------------

local actions = {}

-- A builder works in one scene at a time: opening another would lose track of the first.
local function canEnter(pid)
    if sessions[pid] then
        tell(pid, "Close the scene you are building first.", "error")
        sendState(pid)
        return false
    end
    -- A player in a game mode round is in that round's world: building would pull them out.
    local ok, round = false, nil
    if type(GetStateBag) == "function" then
        ok, round = pcall(GetStateBag, "player:" .. tostring(pid), "gamemode:round")
    end
    -- Also a lobby still waiting or voting (no round world yet): ask game modes itself.
    local inLobby = false
    if not (ok and round ~= nil and round ~= false) and exports["americasm-gamemodes"] ~= nil then
        local okLobby, lobby = pcall(function()
            return exports["americasm-gamemodes"]:GetPlayerLobby(pid)
        end)
        inLobby = okLobby and lobby ~= nil and lobby ~= false
    end
    if (ok and round ~= nil and round ~= false) or inLobby then
        tell(pid, "Leave your game mode round first (Page Up or /leavegame).", "error")
        return false
    end
    return true
end

function actions.home(pid)
    sendHome(pid)
end

function actions.create(pid, name, kind)
    if not canEnter(pid) then
        return
    end
    name = Storage.cleanName(name)
    if name == "" then
        name = kind == "race" and "My race" or "My scene"
    end
    local scene = {
        id = Storage.newId(),
        name = name,
        kind = kind == "race" and "race" or "scene",
        author = (type(GetPlayerCharacterName) == "function" and GetPlayerCharacterName(pid)) or ("Player " .. pid),
        published = false,
        objects = {},
        grid = {},
        checkpoints = {},
    }
    Storage.save(scene)
    enter(pid, scene)
end

function actions.edit(pid, id)
    if type(id) ~= "string" or not canEnter(pid) then
        return
    end
    local scene = Storage.load(id)
    if scene == nil then
        tell(pid, "That scene is gone.", "error")
        return sendHome(pid)
    end
    for other, s in pairs(sessions) do
        if other ~= pid and s.scene.id == id then
            tell(pid, "Someone is building in it right now.", "error")
            return sendHome(pid)
        end
    end
    enter(pid, scene)
end

function actions.place(pid, kind, model)
    local s = sessions[pid]
    if s == nil or not Storage.validModel(model) then
        return
    end
    if #s.scene.objects >= cfg.maxObjectsPerScene then
        return tell(pid, "This scene is full (" .. cfg.maxObjectsPerScene .. " objects).", "error")
    end
    local t = kind == "vehicle" and "v" or "p"
    local x, y, z, h = inFront(pid, t == "v" and cfg.placeDistance + 2.0 or cfg.placeDistance)
    if x == nil then
        return
    end
    -- Props stand on the ground at your feet; cars a little above it.
    local o = { t = t, m = model, x = x, y = y, z = t == "v" and z + 0.3 or z - 0.95, h = h }
    local i = #s.scene.objects + 1
    s.scene.objects[i] = o
    s.drafts[i] = spawn(o, s.bucket)
    s.dirty = true
    if s.drafts[i] == nil then
        tell(pid, "'" .. model .. "' did not appear. The model may not exist in this game.", "warning")
    end
    sendObject(pid, i, true)
end

-- Mouse placement: how far from the player a point picked with the mouse may be.
local function inReach(pid, x, y, z)
    if not (finite(x) and finite(y) and finite(z)) then
        return false
    end
    local px, py, pz = GetPlayerCoords(pid)
    if not finite(px) then
        return false
    end
    local dx, dy, dz = x - px, y - py, z - pz
    return dx * dx + dy * dy + dz * dz <= cfg.mouseReach * cfg.mouseReach
end

-- A new object where the mouse points (x, y, z is the ground or surface under the cursor).
function actions.placeAt(pid, kind, model, x, y, z, h)
    local s = sessions[pid]
    x, y, z, h = tonumber(x), tonumber(y), tonumber(z), tonumber(h) or 0.0
    if s == nil or not Storage.validModel(model) or not finite(h) then
        return
    end
    if not inReach(pid, x, y, z) then
        return tell(pid, "That spot is too far from you (" .. math.floor(cfg.mouseReach) .. " m at most).", "error")
    end
    if #s.scene.objects >= cfg.maxObjectsPerScene then
        return tell(pid, "This scene is full (" .. cfg.maxObjectsPerScene .. " objects).", "error")
    end
    local t = kind == "vehicle" and "v" or "p"
    local o = { t = t, m = model, x = x, y = y, z = t == "v" and z + 0.3 or z, h = h % 360 }
    local i = #s.scene.objects + 1
    s.scene.objects[i] = o
    s.drafts[i] = spawn(o, s.bucket)
    s.dirty = true
    if s.drafts[i] == nil then
        tell(pid, "'" .. model .. "' did not appear. The model may not exist in this game.", "warning")
    end
    sendObject(pid, i, true)
end

-- Moves an object to where the mouse dropped it (the surface point; cars stand a bit above).
function actions.put(pid, i, x, y, z, h)
    local s = sessions[pid]
    i = tonumber(i)
    local o = s and i and s.scene.objects[i]
    x, y, z = tonumber(x), tonumber(y), tonumber(z)
    h = tonumber(h) or (o and o.h) or 0.0
    if o == nil or not finite(h) then
        return
    end
    if not inReach(pid, x, y, z) then
        return tell(pid, "That spot is too far from you (" .. math.floor(cfg.mouseReach) .. " m at most).", "error")
    end
    o.x, o.y, o.z, o.h = x, y, o.t == "v" and z + 0.3 or z, h % 360
    s.dirty = true
    refresh(s, i)
    sendObject(pid, i, true)
end

function actions.select(pid, i)
    local s = sessions[pid]
    i = tonumber(i)
    if s and i and s.scene.objects[i] then
        sendObject(pid, i)
    end
end

-- Move relative to where the player looks: right, forward, up (metres) and turn (degrees).
function actions.nudge(pid, i, right, forward, up, turn)
    local s = sessions[pid]
    i = tonumber(i)
    local o = s and i and s.scene.objects[i]
    right, forward, up, turn = tonumber(right) or 0, tonumber(forward) or 0, tonumber(up) or 0, tonumber(turn) or 0
    if o == nil or not (finite(right) and finite(forward) and finite(up) and finite(turn)) then
        return
    end
    if math.abs(right) > cfg.maxMove or math.abs(forward) > cfg.maxMove or math.abs(up) > cfg.maxMove then
        return
    end
    local h = tonumber(GetPlayerHeading(pid)) or 0.0
    -- Snap the view to the nearest 90 degrees so arrow keys move along clean lines.
    h = math.floor(h / (math.pi / 2) + 0.5) * (math.pi / 2)
    o.x = o.x + math.cos(h) * right - math.sin(h) * forward
    o.y = o.y + math.sin(h) * right + math.cos(h) * forward
    o.z = o.z + up
    o.h = (o.h + turn) % 360
    s.dirty = true
    refresh(s, i)
    sendObject(pid, i, true)
end

function actions.set(pid, i, x, y, z, h)
    local s = sessions[pid]
    i = tonumber(i)
    local o = s and i and s.scene.objects[i]
    x, y, z, h = tonumber(x), tonumber(y), tonumber(z), tonumber(h)
    if o == nil or not (finite(x) and finite(y) and finite(z) and finite(h)) then
        return
    end
    if math.abs(x - o.x) > cfg.maxMove or math.abs(y - o.y) > cfg.maxMove or math.abs(z - o.z) > cfg.maxMove then
        return tell(pid, "That is more than " .. cfg.maxMove .. " m away. Use Bring here instead.", "error")
    end
    o.x, o.y, o.z, o.h = x, y, z, h % 360
    s.dirty = true
    refresh(s, i)
    sendObject(pid, i, true)
end

function actions.bring(pid, i)
    local s = sessions[pid]
    i = tonumber(i)
    local o = s and i and s.scene.objects[i]
    if o == nil then
        return
    end
    local x, y, z, h = inFront(pid, o.t == "v" and cfg.placeDistance + 2.0 or cfg.placeDistance)
    if x == nil then
        return
    end
    o.x, o.y, o.z, o.h = x, y, o.t == "v" and z + 0.3 or z - 0.95, h
    s.dirty = true
    refresh(s, i)
    sendObject(pid, i, true)
end

function actions.visit(pid, i)
    local s = sessions[pid]
    i = tonumber(i)
    local o = s and i and s.scene.objects[i]
    if o then
        pcall(SetPlayerCoords, pid, o.x + 2.0, o.y, o.z + 1.0)
        sendObject(pid, i)
    end
end

function actions.duplicate(pid, i)
    local s = sessions[pid]
    i = tonumber(i)
    local o = s and i and s.scene.objects[i]
    if o == nil or #s.scene.objects >= cfg.maxObjectsPerScene then
        return
    end
    local h = math.rad(o.h)
    local copy = { t = o.t, m = o.m, x = o.x + math.cos(h) * 1.5, y = o.y + math.sin(h) * 1.5, z = o.z, h = o.h }
    local n = #s.scene.objects + 1
    s.scene.objects[n] = copy
    s.drafts[n] = spawn(copy, s.bucket)
    s.dirty = true
    sendObject(pid, n, true)
end

function actions.remove(pid, i)
    local s = sessions[pid]
    i = tonumber(i)
    if s == nil or i == nil or s.scene.objects[i] == nil then
        return
    end
    table.remove(s.scene.objects, i)
    reindexFrom(s, i)
    s.dirty = true
    local n = #s.scene.objects
    sendState(pid, n > 0 and math.min(i, n) or false)
end

function actions.addGrid(pid)
    local s = sessions[pid]
    if s == nil or s.scene.kind ~= "race" or #s.scene.grid >= 32 then
        return
    end
    local x, y, z = GetPlayerCoords(pid)
    local h = math.deg(tonumber(GetPlayerHeading(pid)) or 0.0) % 360
    s.scene.grid[#s.scene.grid + 1] = { x = x, y = y, z = z, h = h }
    s.dirty = true
    sendState(pid)
end

function actions.addCheckpoint(pid)
    local s = sessions[pid]
    if s == nil or s.scene.kind ~= "race" or #s.scene.checkpoints >= 100 then
        return
    end
    local x, y, z = GetPlayerCoords(pid)
    s.scene.checkpoints[#s.scene.checkpoints + 1] = { x = x, y = y, z = z }
    s.dirty = true
    sendState(pid)
end

function actions.removePoint(pid, list, i)
    local s = sessions[pid]
    i = tonumber(i)
    if s == nil or i == nil then
        return
    end
    local t = list == "grid" and s.scene.grid or s.scene.checkpoints
    if t[i] then
        table.remove(t, i)
        s.dirty = true
        sendState(pid)
    end
end

function actions.rename(pid, name)
    local s = sessions[pid]
    name = Storage.cleanName(name)
    if s and name ~= "" then
        s.scene.name = name
        s.dirty = true
        sendState(pid)
    end
end

function actions.save(pid)
    local s = sessions[pid]
    if s == nil then
        return
    end
    local problem = raceProblem(s.scene)
    if problem and s.scene.published then
        -- Everyone races the saved version: keep the last good one until this one is complete.
        return tell(pid, "Not saved. " .. problem .. " Add them, or take the race down first.", "error")
    end
    Storage.save(s.scene)
    s.dirty = false
    if problem then
        tell(pid, "Saved. Not ready to race yet: " .. problem, "warning")
    elseif s.scene.published then
        -- Saving a published scene shows the new version to everyone.
        showLive(Storage.load(s.scene.id))
        tell(pid, "Saved. Everyone sees the new version.", "success")
    else
        tell(pid, "Saved.", "success")
    end
    sendState(pid)
end

function actions.close(pid)
    leave(pid, false)
    sendHome(pid)
end

function actions.exit(pid)
    leave(pid, false)
    TriggerClientEvent("studio:closed", pid)
end

-- Someone else has the scene open: publishing or taking it down under them would leave their
-- copy saying the opposite (and their next Save would undo it).
local function openByOther(pid, id)
    for other, s in pairs(sessions) do
        if other ~= pid and s.scene.id == id then
            tell(pid, "Someone is building in it right now.", "error")
            if sessions[pid] then
                sendState(pid)
            else
                sendHome(pid)
            end
            return true
        end
    end
    return false
end

function actions.publish(pid, id)
    id = tostring(id)
    if openByOther(pid, id) then
        return
    end
    local s = sessions[pid]
    if s and s.scene.id == id and s.dirty and not (s.scene.published and raceProblem(s.scene)) then
        Storage.save(s.scene)
        s.dirty = false
    end
    local ok, msg = publish(id)
    tell(pid, ok and ("Published. " .. (msg or "Everyone sees it now.")) or msg, ok and "success" or "error")
    if s then
        if ok and s.scene.id == id then
            s.scene.published = true
        end
        sendState(pid)
    else
        sendHome(pid)
    end
end

function actions.unpublish(pid, id)
    id = tostring(id)
    if openByOther(pid, id) then
        return
    end
    local ok, note = unpublish(id)
    if ok then
        tell(pid, "Taken down. Only you see it while building." .. (note and (" " .. note) or ""))
    end
    local s = sessions[pid]
    if s then
        if s.scene.id == id then
            s.scene.published = false
        end
        sendState(pid)
    else
        sendHome(pid)
    end
end

function actions.delete(pid, id)
    id = tostring(id)
    for other, s in pairs(sessions) do
        if s.scene.id == id then
            return tell(pid, other == pid and "Close the scene first." or "Someone is building in it right now.", "error")
        end
    end
    unpublish(id)
    Storage.delete(id)
    sendHome(pid)
end

local MENU_ACTIONS = { save = true, close = true, exit = true, publish = true, unpublish = true }

RegisterNetEvent("studio:act", function(action, a, b, c, d, e, f)
    local pid = pidOf(source)
    if pid == nil or type(action) ~= "string" or actions[action] == nil then
        return
    end
    -- Building moves share one budget (about 10 a second); Save, Close, Publish and the like have
    -- their own, so a builder who just dragged things around can always save and leave.
    local bucket = MENU_ACTIONS[action] and "studio:menu" or "studio:act"
    local burst, rate = 20, 10
    if MENU_ACTIONS[action] then
        burst, rate = 6, 2
    end
    if type(lib) == "table" and type(lib.throttle) == "function" and not lib.throttle(bucket, pid, burst, rate) then
        return
    end
    -- Closing always works, so a builder whose permission was taken away is not stuck inside.
    if not allowed(pid) and action ~= "close" and action ~= "exit" then
        return tell(pid, "You need the " .. cfg.ace .. " permission to build.", "error")
    end
    if not allowed(pid) and action == "close" then
        leave(pid, false)
        return TriggerClientEvent("studio:closed", pid)
    end
    actions[action](pid, a, b, c, d, e, f)
end)

RegisterCommand("studio", function(src)
    local pid = pidOf(src)
    if pid == nil then
        return
    end
    if not allowed(pid) then
        return tell(pid, "You need the " .. cfg.ace .. " permission to build.", "error")
    end
    if sessions[pid] then
        TriggerClientEvent("studio:open", pid)
        return sendState(pid)
    end
    TriggerClientEvent("studio:open", pid)
    sendHome(pid)
end, false)

AddEventHandler("playerDropped", function(playerId)
    local pid = pidOf(playerId) or pidOf(source)
    if pid then
        leave(pid, true)
    end
end)

AddEventHandler("onResourceStart", function(name)
    if name ~= "americasm-studio" then
        return
    end
    -- Published scenes come back after a restart. Game modes may start after us: retry races.
    for _, id in ipairs(Storage.ids()) do
        local scene = Storage.load(id)
        if scene and scene.published then
            showLive(scene)
        end
    end
end)

AddEventHandler("onResourceStart", function(name)
    if name ~= "americasm-gamemodes" then
        return
    end
    for _, id in ipairs(Storage.ids()) do
        local scene = Storage.load(id)
        if scene and scene.published and scene.kind == "race" then
            pcall(function()
                gamemodes():RegisterRaceTrack(scene.id, scene.name, trackOf(scene))
            end)
        end
    end
end)

AddEventHandler("onResourceStop", function(name)
    if name ~= "americasm-studio" then
        return
    end
    for pid in pairs(sessions) do
        leave(pid, false)
        TriggerClientEvent("studio:closed", pid)
    end
    -- Published scenes come back at the next start; their objects must not stay behind twice.
    local ids = {}
    for id in pairs(live) do
        ids[#ids + 1] = id
    end
    for _, id in ipairs(ids) do
        unpublishLive(id)
    end
    for handle, refs in pairs(copies) do
        for _, ref in ipairs(refs) do
            despawn(ref)
        end
        copies[handle] = nil
    end
end)

exports("ListScenes", function()
    local out = {}
    for _, id in ipairs(Storage.ids()) do
        local scene = Storage.load(id)
        if scene then
            out[#out + 1] = summary(scene)
        end
    end
    return out
end)

exports("GetScene", function(id)
    return Storage.load(tostring(id))
end)

exports("PublishScene", function(id)
    return publish(tostring(id))
end)

exports("UnpublishScene", function(id)
    return unpublish(tostring(id))
end)

-- A published scene's objects in another world (routing bucket), e.g. a race round: published
-- objects stand in the open world (bucket 0) only. Returns a handle for DespawnSceneInWorld and
-- how many objects could not be shown. They count toward maxPublishedObjects.
exports("SpawnSceneInWorld", function(id, bucket)
    bucket = tonumber(bucket)
    if bucket == nil or bucket < 1 or bucket > 0x7FFFFFFF or math.floor(bucket) ~= bucket then
        return nil, "bucket must be a whole number above 0"
    end
    local scene = Storage.load(tostring(id))
    if scene == nil or not scene.published then
        return nil, "no such published scene"
    end
    local refs, failed = {}, 0
    for _, o in ipairs(scene.objects) do
        local ref = liveCount < cfg.maxPublishedObjects and spawn(o, math.floor(bucket)) or nil
        if ref then
            refs[#refs + 1] = ref
            liveCount = liveCount + 1
        else
            failed = failed + 1
        end
    end
    if failed > 0 then
        print("[americasm-studio] scene " .. scene.id .. " in world " .. math.floor(bucket) .. ": " .. failed
            .. " of " .. #scene.objects .. " object(s) not shown (unknown model or the object limit)")
    end
    nextCopy = nextCopy + 1
    copies[nextCopy] = refs
    return nextCopy, failed
end)

exports("DespawnSceneInWorld", function(handle)
    local refs = copies[tonumber(handle) or -1]
    if refs == nil then
        return false
    end
    copies[tonumber(handle)] = nil
    for _, ref in ipairs(refs) do
        despawn(ref)
        liveCount = liveCount - 1
    end
    return true
end)
