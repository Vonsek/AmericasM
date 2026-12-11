-- AmericasM V2 Standard Framework Primitives (`@americasm-lib/init.lua`).
-- Imported statically via `[imports] shared = ["@americasm-lib/init.lua"]` into
-- each resource's isolated Lua 5.4 VM so closures (`onEnter`, `onSelect`, callbacks)
-- execute natively with zero cross-VM overhead and automatic ownership attribution.

if type(lib) == "table" and lib.__americasm_v2 == true then
    return lib
end

local floor = math.floor
local sqrt = math.sqrt
local cos = math.cos
local sin = math.sin
local rad = math.rad
local abs = math.abs
local min = math.min
local max = math.max

lib = {
    __americasm_v2 = true,
    version = "2.0.0",
    resource = (type(GetCurrentResourceName) == "function" and GetCurrentResourceName()) or "unknown",
}

-- ============================================================================
-- lib.math
-- ============================================================================
lib.math = {}

function lib.math.vec3(x, y, z)
    return { x = tonumber(x) or 0.0, y = tonumber(y) or 0.0, z = tonumber(z) or 0.0 }
end

function lib.math.clamp(val, minVal, maxVal)
    local n = tonumber(val) or minVal
    if n < minVal then
        return minVal
    end
    if n > maxVal then
        return maxVal
    end
    return n
end

function lib.math.round(val, decimals)
    local n = tonumber(val) or 0.0
    local mult = 10 ^ (tonumber(decimals) or 0)
    return floor(n * mult + 0.5) / mult
end

function lib.math.lerp(a, b, t)
    local fa = tonumber(a) or 0.0
    local fb = tonumber(b) or 0.0
    local ft = lib.math.clamp(t or 0.0, 0.0, 1.0)
    return fa + (fb - fa) * ft
end

local function extractXYZ(a, b, c)
    if type(a) == "table" then
        return tonumber(a.x or a[1]) or 0.0,
            tonumber(a.y or a[2]) or 0.0,
            tonumber(a.z or a[3]) or 0.0
    end
    return tonumber(a) or 0.0, tonumber(b) or 0.0, tonumber(c) or 0.0
end

function lib.math.dist2d(ax, ay, bx, by)
    if type(ax) == "table" and type(ay) == "table" then
        local x1, y1 = extractXYZ(ax)
        local x2, y2 = extractXYZ(ay)
        local dx = x1 - x2
        local dy = y1 - y2
        return sqrt(dx * dx + dy * dy)
    end
    local dx = (tonumber(ax) or 0.0) - (tonumber(bx) or 0.0)
    local dy = (tonumber(ay) or 0.0) - (tonumber(by) or 0.0)
    return sqrt(dx * dx + dy * dy)
end

-- Supports:
--   dist3d(ax, ay, az, bx, by, bz)
--   dist3d(ax, ay, az, vecB)
--   dist3d(vecA, vecB)
function lib.math.dist3d(a, b, c, d, e, f)
    local x1, y1, z1, x2, y2, z2
    if type(a) == "table" then
        x1, y1, z1 = extractXYZ(a)
        if type(b) == "table" then
            x2, y2, z2 = extractXYZ(b)
        else
            x2, y2, z2 = tonumber(b) or 0.0, tonumber(c) or 0.0, tonumber(d) or 0.0
        end
    else
        x1, y1, z1 = tonumber(a) or 0.0, tonumber(b) or 0.0, tonumber(c) or 0.0
        if type(d) == "table" then
            x2, y2, z2 = extractXYZ(d)
        else
            x2, y2, z2 = tonumber(d) or 0.0, tonumber(e) or 0.0, tonumber(f) or 0.0
        end
    end
    local dx = x1 - x2
    local dy = y1 - y2
    local dz = z1 - z2
    return sqrt(dx * dx + dy * dy + dz * dz)
end

-- ============================================================================
-- lib.table
-- ============================================================================
lib.table = {}

function lib.table.deepClone(tbl, seen)
    if type(tbl) ~= "table" then
        return tbl
    end
    seen = seen or {}
    if seen[tbl] then
        return seen[tbl]
    end
    local copy = {}
    seen[tbl] = copy
    for k, v in pairs(tbl) do
        copy[lib.table.deepClone(k, seen)] = lib.table.deepClone(v, seen)
    end
    return copy
end

function lib.table.merge(dst, src)
    local out = type(dst) == "table" and dst or {}
    if type(src) ~= "table" then
        return out
    end
    for k, v in pairs(src) do
        if type(v) == "table" and type(out[k]) == "table" then
            lib.table.merge(out[k], v)
        else
            out[k] = lib.table.deepClone(v)
        end
    end
    return out
end

function lib.table.contains(tbl, value)
    if type(tbl) ~= "table" then
        return false
    end
    for _, v in pairs(tbl) do
        if v == value then
            return true
        end
    end
    return false
end

function lib.table.keys(tbl)
    local out = {}
    if type(tbl) ~= "table" then
        return out
    end
    for k in pairs(tbl) do
        out[#out + 1] = k
    end
    return out
end

function lib.table.count(tbl)
    if type(tbl) ~= "table" then
        return 0
    end
    local n = 0
    for _ in pairs(tbl) do
        n = n + 1
    end
    return n
end

function lib.table.isEmpty(tbl)
    if type(tbl) ~= "table" then
        return true
    end
    return next(tbl) == nil
end

function lib.table.filter(tbl, pred)
    local out = {}
    if type(tbl) ~= "table" or type(pred) ~= "function" then
        return out
    end
    for i = 1, #tbl do
        if pred(tbl[i], i) then
            out[#out + 1] = tbl[i]
        end
    end
    return out
end

function lib.table.map(tbl, fn)
    local out = {}
    if type(tbl) ~= "table" or type(fn) ~= "function" then
        return out
    end
    for i = 1, #tbl do
        out[i] = fn(tbl[i], i)
    end
    return out
end

-- ============================================================================
-- lib.cache
-- ============================================================================
local cacheStore = {
    resource = lib.resource,
}
local cacheListeners = {}
local nextCacheListenerId = 1

lib.cache = {}

function lib.cache.get(key)
    return cacheStore[key]
end

function lib.cache.set(key, value)
    local old = cacheStore[key]
    if old == value then
        return false
    end
    cacheStore[key] = value
    local listeners = cacheListeners[key]
    if listeners then
        for _, fn in pairs(listeners) do
            pcall(fn, value, old)
        end
    end
    return true
end

function lib.cache.onChange(key, fn)
    if type(fn) ~= "function" then
        return 0
    end
    local id = nextCacheListenerId
    nextCacheListenerId = nextCacheListenerId + 1
    cacheListeners[key] = cacheListeners[key] or {}
    cacheListeners[key][id] = fn
    return id
end

function lib.cache.removeListener(key, id)
    local listeners = cacheListeners[key]
    if listeners and listeners[id] then
        listeners[id] = nil
        return true
    end
    return false
end

-- ============================================================================
-- lib.callback (Native Async Coroutine RPC)
-- ============================================================================
lib.callback = {}

function lib.callback.register(name, handler)
    if type(RegisterServerCallback) ~= "function" then
        error("lib.callback.register can only be called on the server", 2)
    end
    return RegisterServerCallback(name, handler)
end

function lib.callback.trigger(name, cb, ...)
    if type(TriggerServerCallback) ~= "function" then
        error("lib.callback.trigger can only be called on the client", 2)
    end
    return TriggerServerCallback(name, cb, ...)
end

function lib.callback.awaitWithTimeout(name, timeoutMs, ...)
    if type(AwaitServerCallback) ~= "function" then
        error("lib.callback.await can only be called on the client", 2)
    end
    local ok, res = AwaitServerCallback(name, timeoutMs or 10000, ...)
    if not ok then
        return nil, res
    end
    return res, true
end

function lib.callback.await(name, ...)
    return lib.callback.awaitWithTimeout(name, 10000, ...)
end

-- ============================================================================
-- lib.isAllowed / lib.throttle (server-side guards for network handlers)
-- ============================================================================

-- Asks americasm-permissions first. `exports[...]` always returns a proxy, so availability is
-- probed by the call itself: only when that call fails (resource stopped or erroring) does the
-- check fall back to the engine's native ACE. Fails closed.
function lib.isAllowed(playerId, perm)
    local pid = tonumber(playerId)
    if pid == nil or pid ~= pid or pid < 1 or floor(pid) ~= pid or type(perm) ~= "string" or perm == "" then
        return false
    end
    local ok, allowed = pcall(function()
        return exports["americasm-permissions"]:IsAllowed(pid, perm)
    end)
    if ok then
        return allowed == true
    end
    if type(IsPlayerAceAllowed) == "function" then
        local okAce, aceAllowed = pcall(IsPlayerAceAllowed, pid, perm)
        return okAce and aceAllowed == true
    end
    return false
end

-- Per-player token bucket for handlers that write to the DB or broadcast to every client.
-- Allows `burst` calls at once, refilled at `perSec` per second. Returns true if the call may
-- proceed. The console (playerId <= 0) is never throttled.
local throttleBuckets = {}
local throttleEntries = 0
local MAX_THROTTLE_ENTRIES = 4096

function lib.throttle(name, playerId, burst, perSec)
    local pid = tonumber(playerId)
    if pid == nil or pid ~= pid or pid <= 0 or type(os) ~= "table" or type(os.clock) ~= "function" then
        return true
    end
    local cap = max(1, tonumber(burst) or 5)
    local rate = max(0, tonumber(perSec) or 1)
    local key = tostring(name) .. ":" .. tostring(floor(pid))
    local now = os.clock()
    local b = throttleBuckets[key]
    if b == nil then
        if throttleEntries >= MAX_THROTTLE_ENTRIES then
            throttleBuckets = {}
            throttleEntries = 0
        end
        b = { tokens = cap, at = now }
        throttleBuckets[key] = b
        throttleEntries = throttleEntries + 1
    else
        b.tokens = min(cap, b.tokens + (now - b.at) * rate)
        b.at = now
    end
    if b.tokens < 1 then
        return false
    end
    b.tokens = b.tokens - 1
    return true
end

-- ============================================================================
-- Shared NUI Bridge Helpers (routes through americasm-lib shared NUI frame)
-- ============================================================================
local isClientSide = (type(SendNUIMessage) == "function")
    or (type(TriggerServerCallback) == "function")
    or (type(ShowNotification) == "function")

local function sendLibNui(action, data)
    if not isClientSide then
        return false
    end
    if lib.resource == "americasm-lib" and type(SendNUIMessage) == "function" then
        local ok = pcall(SendNUIMessage, { action = action, data = data })
        return ok
    end
    if type(TriggerEvent) == "function" then
        TriggerEvent("americasm:lib:nui:send", action, data)
        return true
    end
    if type(SendNUIMessage) == "function" then
        local ok = pcall(SendNUIMessage, { action = action, data = data })
        return ok
    end
    return false
end

local function setLibNuiFocus(hasFocus, hasCursor, keepInput)
    if not isClientSide then
        return false
    end
    if lib.resource == "americasm-lib" and type(SetNuiFocus) == "function" then
        pcall(SetNuiFocus, hasFocus == true, hasCursor == true)
        if keepInput ~= nil and type(SetNuiFocusKeepInput) == "function" then
            pcall(SetNuiFocusKeepInput, keepInput == true)
        end
        return true
    end
    if type(TriggerEvent) == "function" then
        TriggerEvent("americasm:lib:nui:focus", hasFocus == true, hasCursor == true, keepInput == true)
        return true
    end
    return false
end

-- ============================================================================
-- lib.notify & lib.showTextUI
-- ============================================================================
local textUiOpen = false
local textUiCurrent = nil

function lib.notify(msgOrOpts, targetOrNil)
    local title = ""
    local desc = ""
    local kind = "info"
    local duration = 4000
    if type(msgOrOpts) == "table" then
        title = msgOrOpts.title and tostring(msgOrOpts.title) or ""
        desc = msgOrOpts.description and tostring(msgOrOpts.description) or ""
        kind = tostring(msgOrOpts.type or "info")
        duration = tonumber(msgOrOpts.duration) or 4000
    else
        desc = tostring(msgOrOpts or "")
    end
    local text = ""
    if title ~= "" and desc ~= "" then
        text = title .. ": " .. desc
    elseif title ~= "" then
        text = title
    else
        text = desc
    end
    if text == "" then
        return false
    end
    if type(TriggerClientEvent) == "function" and type(RegisterServerCallback) == "function" then
        TriggerClientEvent("cta:lib:notify", tonumber(targetOrNil) or -1, text)
        return true
    end
    sendLibNui("notify", {
        title = title ~= "" and title or nil,
        description = desc ~= "" and desc or title,
        type = kind,
        duration = duration,
    })
    if type(ShowNotification) == "function" then
        ShowNotification(text)
    end
    return true
end

function lib.showTextUI(text, opts)
    local msg = tostring(text or "")
    if msg == "" then
        return false
    end
    opts = type(opts) == "table" and opts or {}
    textUiOpen = true
    textUiCurrent = msg
    sendLibNui("showTextUI", {
        text = msg,
        key = opts.key and tostring(opts.key) or nil,
    })
    if type(ShowHelpText) == "function" then
        ShowHelpText(msg)
    end
    return true
end

function lib.hideTextUI()
    textUiOpen = false
    textUiCurrent = nil
    sendLibNui("hideTextUI", {})
    return true
end

function lib.isTextUIOpen()
    return textUiOpen, textUiCurrent
end

-- ============================================================================
-- lib.registerContext / lib.showContext / lib.hideContext (Flat Industrial NUI)
-- ============================================================================
local registeredContexts = {}
local openContextId = nil

function lib.registerContext(ctx)
    if type(ctx) ~= "table" or type(ctx.id) ~= "string" or ctx.id == "" then
        error("lib.registerContext requires a table with a non-empty string 'id'", 2)
    end
    registeredContexts[ctx.id] = {
        id = ctx.id,
        title = tostring(ctx.title or ctx.id),
        menu = ctx.menu and tostring(ctx.menu) or nil,
        onExit = ctx.onExit,
        options = type(ctx.options) == "table" and ctx.options or {},
    }
    return true
end

function lib.showContext(id)
    local ctx = registeredContexts[tostring(id or "")]
    if not ctx then
        return false
    end
    openContextId = ctx.id
    local wireOptions = {}
    for i = 1, #ctx.options do
        local opt = ctx.options[i]
        if type(opt) == "table" then
            wireOptions[i] = {
                title = tostring(opt.title or ("Option " .. tostring(i))),
                description = opt.description and tostring(opt.description) or nil,
                disabled = opt.disabled == true,
                arrow = opt.arrow == true,
                menu = opt.menu and tostring(opt.menu) or nil,
            }
        end
    end
    setLibNuiFocus(true, true, false)
    sendLibNui("showContext", {
        id = ctx.id,
        caller = lib.resource,
        title = ctx.title,
        menu = ctx.menu,
        options = wireOptions,
    })
    return true
end

function lib.hideContext(invokeExit)
    local prevId = openContextId
    openContextId = nil
    setLibNuiFocus(false, false, false)
    sendLibNui("hideContext", {})
    if invokeExit == true and prevId and registeredContexts[prevId] then
        local onExit = registeredContexts[prevId].onExit
        if type(onExit) == "function" then
            pcall(onExit)
        end
    end
    return true
end

function lib.getOpenContextMenu()
    return openContextId
end

-- ============================================================================
-- lib.progressBar / lib.cancelProgress (Flat Industrial NUI)
-- ============================================================================
local nextUiOpId = 1
local activeProgress = nil

function lib.progressBar(opts)
    opts = type(opts) == "table" and opts or {}
    local duration = max(100, floor(tonumber(opts.duration) or 2000))
    local label = tostring(opts.label or "Working...")
    local canCancel = opts.canCancel == true
    local id = nextUiOpId
    nextUiOpId = nextUiOpId + 1
    activeProgress = {
        id = id,
        label = label,
        duration = duration,
        canCancel = canCancel,
        onComplete = opts.onComplete or opts.cb,
    }
    sendLibNui("progressStart", {
        id = id,
        caller = lib.resource,
        label = label,
        duration = duration,
        canCancel = canCancel,
    })
    return id
end

function lib.progressActive()
    return activeProgress ~= nil
end

function lib.cancelProgress()
    if not activeProgress then
        return false
    end
    local prev = activeProgress
    activeProgress = nil
    sendLibNui("progressCancel", { id = prev.id })
    if type(prev.onComplete) == "function" then
        pcall(prev.onComplete, false)
    end
    return true
end

-- ============================================================================
-- lib.skillCheck / lib.cancelSkillCheck (Flat Industrial NUI)
-- ============================================================================
local activeSkillCheck = nil

local SKILL_PRESETS = {
    easy = { areaSize = 26, speed = 55 },
    medium = { areaSize = 18, speed = 78 },
    hard = { areaSize = 12, speed = 108 },
}

local function normalizeSkillRounds(difficulty)
    local list = type(difficulty) == "table" and difficulty or { difficulty or "medium" }
    local out = {}
    for i = 1, #list do
        local entry = list[i]
        if type(entry) == "string" then
            local p = SKILL_PRESETS[entry:lower()] or SKILL_PRESETS.medium
            out[i] = { areaSize = p.areaSize, speed = p.speed }
        elseif type(entry) == "table" then
            out[i] = {
                areaSize = tonumber(entry.areaSize) or 18,
                speed = tonumber(entry.speed) or 75,
            }
        else
            out[i] = { areaSize = 18, speed = 75 }
        end
    end
    if #out == 0 then
        out[1] = { areaSize = 18, speed = 75 }
    end
    return out
end

function lib.skillCheck(difficulty, inputs, cb)
    if type(inputs) == "function" and cb == nil then
        cb = inputs
        inputs = { "E" }
    end
    local keyList = type(inputs) == "table" and inputs or { "E" }
    local id = nextUiOpId
    nextUiOpId = nextUiOpId + 1
    activeSkillCheck = {
        id = id,
        cb = cb,
    }
    setLibNuiFocus(true, false, true)
    sendLibNui("skillCheckStart", {
        id = id,
        caller = lib.resource,
        rounds = normalizeSkillRounds(difficulty),
        inputs = keyList,
    })
    return id
end

function lib.skillCheckActive()
    return activeSkillCheck ~= nil
end

function lib.cancelSkillCheck()
    if not activeSkillCheck then
        return false
    end
    local prev = activeSkillCheck
    activeSkillCheck = nil
    setLibNuiFocus(false, false, false)
    sendLibNui("skillCheckCancel", { id = prev.id })
    if type(prev.cb) == "function" then
        pcall(prev.cb, false)
    end
    return true
end

-- ============================================================================
-- lib.inputDialog / lib.closeInputDialog (Flat Industrial NUI)
-- ============================================================================
local activeInputDialog = nil

function lib.inputDialog(heading, rows, optsOrCb)
    local opts = type(optsOrCb) == "table" and optsOrCb or {}
    local cb = type(optsOrCb) == "function" and optsOrCb or opts.onSubmit or opts.cb
    local id = nextUiOpId
    nextUiOpId = nextUiOpId + 1
    activeInputDialog = {
        id = id,
        cb = cb,
    }
    setLibNuiFocus(true, true, false)
    sendLibNui("openInputDialog", {
        id = id,
        caller = lib.resource,
        heading = tostring(heading or "Input"),
        rows = type(rows) == "table" and rows or {},
    })
    return id
end

function lib.closeInputDialog()
    if not activeInputDialog then
        return false
    end
    local prev = activeInputDialog
    activeInputDialog = nil
    setLibNuiFocus(false, false, false)
    sendLibNui("closeInputDialog", { id = prev.id })
    if type(prev.cb) == "function" then
        pcall(prev.cb, nil)
    end
    return true
end

if isClientSide and type(AddEventHandler) == "function" then
    AddEventHandler("americasm:lib:nui:reply", function(kind, payload)
        if type(payload) ~= "table" or payload.caller ~= lib.resource then
            return
        end
        if kind == "contextSelect" then
            local ctx = registeredContexts[tostring(payload.id or "")]
            local idx = tonumber(payload.index) or 0
            openContextId = nil
            if ctx and ctx.options[idx] then
                local opt = ctx.options[idx]
                if opt.menu and registeredContexts[opt.menu] then
                    lib.showContext(opt.menu)
                    return
                end
                if type(opt.onSelect) == "function" then
                    pcall(opt.onSelect, opt.args)
                elseif type(opt.event) == "string" and opt.event ~= "" and type(TriggerEvent) == "function" then
                    TriggerEvent(opt.event, opt.args)
                elseif type(opt.serverEvent) == "string" and opt.serverEvent ~= "" and type(TriggerServerEvent) == "function" then
                    TriggerServerEvent(opt.serverEvent, opt.args)
                end
            end
        elseif kind == "contextBack" then
            local menuId = tostring(payload.menu or "")
            if menuId ~= "" and registeredContexts[menuId] then
                lib.showContext(menuId)
            end
        elseif kind == "contextClose" then
            local prevId = tostring(payload.id or openContextId or "")
            openContextId = nil
            local ctx = registeredContexts[prevId]
            if ctx and type(ctx.onExit) == "function" then
                pcall(ctx.onExit)
            end
        elseif kind == "progressComplete" then
            if activeProgress and activeProgress.id == tonumber(payload.id) then
                local prev = activeProgress
                activeProgress = nil
                if type(prev.onComplete) == "function" then
                    pcall(prev.onComplete, payload.completed == true)
                end
            end
        elseif kind == "skillCheckResult" then
            if activeSkillCheck and activeSkillCheck.id == tonumber(payload.id) then
                local prev = activeSkillCheck
                activeSkillCheck = nil
                if type(prev.cb) == "function" then
                    pcall(prev.cb, payload.passed == true)
                end
            end
        elseif kind == "inputSubmit" then
            if activeInputDialog and activeInputDialog.id == tonumber(payload.id) then
                local prev = activeInputDialog
                activeInputDialog = nil
                if type(prev.cb) == "function" then
                    pcall(prev.cb, payload.values)
                end
            end
        elseif kind == "inputCancel" then
            if activeInputDialog and activeInputDialog.id == tonumber(payload.id) then
                local prev = activeInputDialog
                activeInputDialog = nil
                if type(prev.cb) == "function" then
                    pcall(prev.cb, nil)
                end
            end
        elseif kind == "targetSelect" then
            if type(lib.target) == "table" and type(lib.target._handleNuiSelect) == "function" then
                lib.target._handleNuiSelect(payload)
            end
        elseif kind == "targetClose" then
            if type(lib.target) == "table" and type(lib.target._handleNuiClose) == "function" then
                lib.target._handleNuiClose(payload)
            end
        end
    end)
end

-- ============================================================================
-- lib.blips (Managed Client Blips)
-- ============================================================================
local managedBlips = {}
lib.blips = {}

function lib.blips.add(opts)
    opts = type(opts) == "table" and opts or {}
    local x, y, z = extractXYZ(opts.coords or opts)
    local label = tostring(opts.label or opts.name or "Point")
    local id = 0
    if type(AddBlipForCoord) == "function" then
        id = AddBlipForCoord(x, y, z, label, opts.sprite, opts.color) or 0
    end
    local handle = {
        id = id,
        x = x,
        y = y,
        z = z,
        label = label,
        sprite = opts.sprite,
        color = opts.color,
    }
    function handle:remove()
        return lib.blips.remove(self.id)
    end
    if id > 0 then
        managedBlips[id] = handle
    end
    return handle
end

function lib.blips.remove(id)
    local num = tonumber(id) or 0
    if num <= 0 then
        return false
    end
    managedBlips[num] = nil
    if type(RemoveBlip) == "function" then
        return RemoveBlip(num) == true
    end
    return false
end

function lib.blips.getAll()
    return managedBlips
end

function lib.blips.clear()
    for id in pairs(managedBlips) do
        lib.blips.remove(id)
    end
end

-- ============================================================================
-- lib.markers (Managed Client 3D Markers + Optional Floating World Text)
-- ============================================================================
local managedMarkers = {}
local nextMarkerId = 1
lib.markers = {}

local function resolveMarkerKindInt(rawKind)
    if type(rawKind) == "number" then
        return floor(rawKind)
    end
    local k = tostring(rawKind or "ring"):lower()
    if k == "chevron" or k == "diamond" then
        return 1
    elseif k == "pillar" or k == "cylinder" then
        return 2
    end
    return 0
end

function lib.markers.add(opts)
    opts = type(opts) == "table" and opts or {}
    local x, y, z = extractXYZ(opts.coords or opts)
    local id = nextMarkerId
    nextMarkerId = nextMarkerId + 1
    local radius = tonumber(opts.radius) or 1.5
    local drawDist = tonumber(opts.drawDist or opts.draw_dist) or 40.0
    local kindInt = resolveMarkerKindInt(opts.kind or opts.type)
    local nativeHandle = nil
    if type(RegisterWorldMarker) == "function" then
        nativeHandle = RegisterWorldMarker({
            x = x,
            y = y,
            z = z,
            kind = kindInt,
            radius = radius,
            scale = opts.scale,
            color = opts.color,
            drawDist = drawDist,
        })
    end
    local textHandle = nil
    local promptText = opts.text or opts.worldText or opts.prompt
    if type(promptText) == "string" and promptText ~= "" and type(RegisterWorldText) == "function" then
        local tz = tonumber(opts.textZ) or (z + 1.0)
        textHandle = RegisterWorldText(x, y, tz, promptText, tonumber(opts.textDist) or min(drawDist, 20.0))
    end
    local entry = {
        id = id,
        nativeHandle = nativeHandle,
        textHandle = textHandle,
        x = x,
        y = y,
        z = z,
        radius = radius,
        kind = tostring(opts.kind or "ring"),
        color = opts.color,
        drawDist = drawDist,
    }
    function entry:remove()
        return lib.markers.remove(self.id)
    end
    managedMarkers[id] = entry
    return entry
end

function lib.markers.remove(id)
    local entry = managedMarkers[id]
    if not entry then
        return false
    end
    managedMarkers[id] = nil
    if entry.nativeHandle and entry.nativeHandle > 0 and type(RemoveWorldMarker) == "function" then
        RemoveWorldMarker(entry.nativeHandle)
    end
    if entry.textHandle and entry.textHandle > 0 and type(RemoveWorldText) == "function" then
        RemoveWorldText(entry.textHandle)
    end
    return true
end

function lib.markers.getAll()
    return managedMarkers
end

function lib.markers.clear()
    for id in pairs(managedMarkers) do
        lib.markers.remove(id)
    end
end

-- ============================================================================
-- lib.zones (128 m Spatial Cell-Bucketed Sphere / Box / Poly Zones)
-- ============================================================================
local ZONE_CELL_SIZE = 128.0
local zonesById = {}
local zoneCells = {}
local activeZoneCount = 0
local nextZoneId = 1
local insideZones = {}
local zoneTickInstalled = false

local function cellKey(cx, cy)
    return cx * 1000003 + cy
end

local function cellCoord(v)
    return floor(v / ZONE_CELL_SIZE)
end

local function insertZoneIntoCells(zone)
    local minCx = cellCoord(zone.minX)
    local maxCx = cellCoord(zone.maxX)
    local minCy = cellCoord(zone.minY)
    local maxCy = cellCoord(zone.maxY)
    zone._cells = {}
    for cx = minCx, maxCx do
        for cy = minCy, maxCy do
            local key = cellKey(cx, cy)
            local bucket = zoneCells[key]
            if not bucket then
                bucket = {}
                zoneCells[key] = bucket
            end
            bucket[#bucket + 1] = zone
            zone._cells[#zone._cells + 1] = key
        end
    end
end

local function removeZoneFromCells(zone)
    local keys = zone._cells
    if not keys then
        return
    end
    for i = 1, #keys do
        local key = keys[i]
        local bucket = zoneCells[key]
        if bucket then
            for j = #bucket, 1, -1 do
                if bucket[j].id == zone.id then
                    bucket[j] = bucket[#bucket]
                    bucket[#bucket] = nil
                    break
                end
            end
            if #bucket == 0 then
                zoneCells[key] = nil
            end
        end
    end
    zone._cells = nil
end

local function pointInPoly2D(px, py, pts)
    local inside = false
    local n = #pts
    if n < 3 then
        return false
    end
    local j = n
    for i = 1, n do
        local xi, yi = pts[i][1], pts[i][2]
        local xj, yj = pts[j][1], pts[j][2]
        local intersect = ((yi > py) ~= (yj > py))
            and (px < (xj - xi) * (py - yi) / ((yj - yi) ~= 0 and (yj - yi) or 1e-9) + xi)
        if intersect then
            inside = not inside
        end
        j = i
    end
    return inside
end

local function attachZoneVisuals(zone, opts)
    if not isClientSide then
        return
    end
    if opts.marker then
        local mOpts = type(opts.marker) == "table" and lib.table.deepClone(opts.marker) or {}
        mOpts.x = mOpts.x or zone.x or ((zone.minX + zone.maxX) * 0.5)
        mOpts.y = mOpts.y or zone.y or ((zone.minY + zone.maxY) * 0.5)
        mOpts.z = mOpts.z or zone.z or zone.minZ or 0.0
        mOpts.radius = mOpts.radius or zone.radius or zone.halfX or 1.5
        zone._marker = lib.markers.add(mOpts)
    end
    local wt = opts.worldText or opts.prompt
    if type(wt) == "string" and wt ~= "" and type(RegisterWorldText) == "function" then
        local tx = zone.x or ((zone.minX + zone.maxX) * 0.5)
        local ty = zone.y or ((zone.minY + zone.maxY) * 0.5)
        local tz = (zone.z or zone.minZ or 0.0) + 1.0
        zone._worldTextHandle = RegisterWorldText(tx, ty, tz, wt, tonumber(opts.promptDist) or 15.0)
    end
end

local function attachZoneMethods(zone)
    function zone:remove()
        if not zonesById[self.id] then
            return false
        end
        zonesById[self.id] = nil
        removeZoneFromCells(self)
        if self._marker then
            self._marker:remove()
            self._marker = nil
        end
        if self._worldTextHandle and self._worldTextHandle > 0 and type(RemoveWorldText) == "function" then
            RemoveWorldText(self._worldTextHandle)
            self._worldTextHandle = nil
        end
        if insideZones[self.id] then
            insideZones[self.id] = nil
            if type(self.onExit) == "function" then
                pcall(self.onExit, self)
            end
        end
        activeZoneCount = max(0, activeZoneCount - 1)
        return true
    end
end

local function ensureZoneTick()
    if zoneTickInstalled or type(OnTick) ~= "function" or type(TriggerServerCallback) ~= "function" then
        return
    end
    zoneTickInstalled = true
    OnTick(function()
        if activeZoneCount == 0 or type(GetPlayerCoords) ~= "function" then
            return
        end
        local px, py, pz = GetPlayerCoords()
        if px == nil then
            return
        end
        lib.zones.step(px, py, pz)
    end)
end

lib.zones = {}

function lib.zones.sphere(opts)
    opts = type(opts) == "table" and opts or {}
    local x, y, z = extractXYZ(opts.coords or opts)
    local r = max(0.1, tonumber(opts.radius) or 2.0)
    local rSq = r * r
    local id = nextZoneId
    nextZoneId = nextZoneId + 1
    local zone = {
        id = id,
        kind = "sphere",
        x = x,
        y = y,
        z = z,
        radius = r,
        minX = x - r,
        maxX = x + r,
        minY = y - r,
        maxY = y + r,
        onEnter = opts.onEnter,
        onExit = opts.onExit,
        inside = opts.inside,
        onInteract = opts.onInteract,
        interactKey = tostring(opts.interactKey or "E"),
        data = opts.data,
    }
    function zone:contains(px, py, pz)
        local dx = px - self.x
        local dy = py - self.y
        local dz = pz - self.z
        return (dx * dx + dy * dy + dz * dz) <= rSq
    end
    attachZoneMethods(zone)
    attachZoneVisuals(zone, opts)
    zonesById[id] = zone
    activeZoneCount = activeZoneCount + 1
    insertZoneIntoCells(zone)
    ensureZoneTick()
    return zone
end

function lib.zones.box(opts)
    opts = type(opts) == "table" and opts or {}
    local x, y, z = extractXYZ(opts.coords or opts)
    local sx, sy, sz = extractXYZ(opts.size or { x = 2.0, y = 2.0, z = 2.0 })
    local hx = max(0.05, abs(sx) * 0.5)
    local hy = max(0.05, abs(sy) * 0.5)
    local hz = max(0.05, abs(sz) * 0.5)
    local rot = rad(tonumber(opts.rotation) or 0.0)
    local cosR = cos(-rot)
    local sinR = sin(-rot)
    local bound = sqrt(hx * hx + hy * hy)
    local id = nextZoneId
    nextZoneId = nextZoneId + 1
    local zone = {
        id = id,
        kind = "box",
        x = x,
        y = y,
        z = z,
        halfX = hx,
        halfY = hy,
        halfZ = hz,
        minX = x - bound,
        maxX = x + bound,
        minY = y - bound,
        maxY = y + bound,
        onEnter = opts.onEnter,
        onExit = opts.onExit,
        inside = opts.inside,
        onInteract = opts.onInteract,
        interactKey = tostring(opts.interactKey or "E"),
        data = opts.data,
    }
    function zone:contains(px, py, pz)
        if abs(pz - self.z) > self.halfZ then
            return false
        end
        local dx = px - self.x
        local dy = py - self.y
        local lx = dx * cosR - dy * sinR
        local ly = dx * sinR + dy * cosR
        return abs(lx) <= self.halfX and abs(ly) <= self.halfY
    end
    attachZoneMethods(zone)
    attachZoneVisuals(zone, opts)
    zonesById[id] = zone
    activeZoneCount = activeZoneCount + 1
    insertZoneIntoCells(zone)
    ensureZoneTick()
    return zone
end

function lib.zones.poly(opts)
    opts = type(opts) == "table" and opts or {}
    local rawPts = type(opts.points) == "table" and opts.points or {}
    local pts = {}
    local minX, maxX = 1e18, -1e18
    local minY, maxY = 1e18, -1e18
    local defaultZ = 0.0
    for i = 1, #rawPts do
        local px, py, pz = extractXYZ(rawPts[i])
        pts[i] = { px, py }
        if px < minX then minX = px end
        if px > maxX then maxX = px end
        if py < minY then minY = py end
        if py > maxY then maxY = py end
        if i == 1 then defaultZ = pz end
    end
    if #pts < 3 then
        error("lib.zones.poly requires at least 3 points", 2)
    end
    local thickness = tonumber(opts.thickness) or 4.0
    local minZ = tonumber(opts.minZ) or (defaultZ - thickness * 0.5)
    local maxZ = tonumber(opts.maxZ) or (defaultZ + thickness * 0.5)
    local id = nextZoneId
    nextZoneId = nextZoneId + 1
    local zone = {
        id = id,
        kind = "poly",
        points = pts,
        minX = minX,
        maxX = maxX,
        minY = minY,
        maxY = maxY,
        minZ = minZ,
        maxZ = maxZ,
        onEnter = opts.onEnter,
        onExit = opts.onExit,
        inside = opts.inside,
        onInteract = opts.onInteract,
        interactKey = tostring(opts.interactKey or "E"),
        data = opts.data,
    }
    function zone:contains(px, py, pz)
        if pz < self.minZ or pz > self.maxZ then
            return false
        end
        if px < self.minX or px > self.maxX or py < self.minY or py > self.maxY then
            return false
        end
        return pointInPoly2D(px, py, self.points)
    end
    attachZoneMethods(zone)
    attachZoneVisuals(zone, opts)
    zonesById[id] = zone
    activeZoneCount = activeZoneCount + 1
    insertZoneIntoCells(zone)
    ensureZoneTick()
    return zone
end

function lib.zones.queryPoint(px, py, pz)
    local out = {}
    if activeZoneCount == 0 then
        return out
    end
    local key = cellKey(cellCoord(px), cellCoord(py))
    local bucket = zoneCells[key]
    if not bucket then
        return out
    end
    for i = 1, #bucket do
        local z = bucket[i]
        if z:contains(px, py, pz) then
            out[#out + 1] = z
        end
    end
    return out
end

function lib.zones.step(px, py, pz)
    if type(px) == "table" then
        px, py, pz = extractXYZ(px)
    elseif px == nil and type(GetPlayerCoords) == "function" then
        px, py, pz = GetPlayerCoords()
    end
    if type(px) ~= "number" or type(py) ~= "number" or type(pz) ~= "number" then
        return {}
    end
    local nowInside = {}
    local hits = lib.zones.queryPoint(px, py, pz)
    for i = 1, #hits do
        local z = hits[i]
        nowInside[z.id] = z
        if not insideZones[z.id] then
            insideZones[z.id] = z
            if type(z.onEnter) == "function" then
                pcall(z.onEnter, z)
            end
        end
        if type(z.inside) == "function" then
            pcall(z.inside, z)
        end
        if type(z.onInteract) == "function" and type(IsControlJustPressed) == "function" then
            if IsControlJustPressed(z.interactKey or "E") then
                pcall(z.onInteract, z)
            end
        end
    end
    for id, z in pairs(insideZones) do
        if not nowInside[id] then
            insideZones[id] = nil
            if type(z.onExit) == "function" then
                pcall(z.onExit, z)
            end
        end
    end
    return hits
end

function lib.zones.tick(px, py, pz)
    return lib.zones.step(px, py, pz)
end

function lib.zones.count()
    return activeZoneCount
end

function lib.zones.getActive()
    return zonesById
end

function lib.zones.clear()
    for _, z in pairs(zonesById) do
        if z._marker then
            z._marker:remove()
            z._marker = nil
        end
        if z._worldTextHandle and z._worldTextHandle > 0 and type(RemoveWorldText) == "function" then
            RemoveWorldText(z._worldTextHandle)
            z._worldTextHandle = nil
        end
        removeZoneFromCells(z)
    end
    zonesById = {}
    zoneCells = {}
    insideZones = {}
    activeZoneCount = 0
end

-- ============================================================================
-- lib.target (V2.3 3D Proximity / Target-Eye Interaction System)
-- ============================================================================
local targetZones = {}
local nextTargetId = 1
local targetEyeOpen = false
local targetActiveZone = nil
local targetTickInstalled = false

lib.target = {}

local function filterTargetOptions(zone, dist)
    local out = {}
    local raw = type(zone.options) == "table" and zone.options or {}
    for i = 1, #raw do
        local opt = raw[i]
        if type(opt) == "table" then
            local maxD = tonumber(opt.distance) or zone.distance or 3.0
            local allowed = dist <= maxD
            if allowed and type(opt.canInteract) == "function" then
                local ok, res = pcall(opt.canInteract, zone, dist)
                allowed = ok and (res == true)
            end
            if allowed then
                out[#out + 1] = {
                    index = i,
                    name = tostring(opt.name or ("opt_" .. tostring(i))),
                    label = tostring(opt.label or opt.name or "Interact"),
                    opt = opt,
                }
            end
        end
    end
    return out
end

local function invokeTargetOption(zone, opt)
    if type(opt) ~= "table" then
        return false
    end
    if type(opt.onSelect) == "function" then
        pcall(opt.onSelect, { zone = zone, args = opt.args })
        return true
    elseif type(opt.event) == "string" and opt.event ~= "" and type(TriggerEvent) == "function" then
        TriggerEvent(opt.event, opt.args or zone.data)
        return true
    elseif type(opt.serverEvent) == "string" and opt.serverEvent ~= "" and type(TriggerServerEvent) == "function" then
        TriggerServerEvent(opt.serverEvent, opt.args or zone.data)
        return true
    end
    return false
end

local function closeTargetUi()
    if targetEyeOpen then
        targetEyeOpen = false
        targetActiveZone = nil
        setLibNuiFocus(false, false, false)
        sendLibNui("targetHide", {})
    end
end

function lib.target._handleNuiSelect(payload)
    local zid = tonumber(payload.zoneId) or 0
    local optIdx = tonumber(payload.index) or 0
    local zone = targetZones[zid]
    closeTargetUi()
    if zone and type(zone.options) == "table" and zone.options[optIdx] then
        invokeTargetOption(zone, zone.options[optIdx])
    end
end

function lib.target._handleNuiClose()
    closeTargetUi()
end

local function findNearestTarget(px, py, pz)
    local bestZone = nil
    local bestDist = 1e9
    local bestOpts = nil
    for _, zone in pairs(targetZones) do
        local dist = lib.math.dist3d(px, py, pz, zone.x, zone.y, zone.z)
        if dist <= zone.distance and dist < bestDist then
            local opts = filterTargetOptions(zone, dist)
            if #opts > 0 then
                bestZone = zone
                bestDist = dist
                bestOpts = opts
            end
        end
    end
    return bestZone, bestDist, bestOpts
end

function lib.target.step(px, py, pz)
    if type(px) == "table" then
        px, py, pz = extractXYZ(px)
    elseif px == nil and type(GetPlayerCoords) == "function" then
        px, py, pz = GetPlayerCoords()
    end
    if type(px) ~= "number" or type(py) ~= "number" or type(pz) ~= "number" then
        return nil
    end
    local zone, dist, opts = findNearestTarget(px, py, pz)
    local altPressed = type(IsControlJustPressed) == "function" and IsControlJustPressed("Alt")
    local ePressed = type(IsControlJustPressed) == "function" and IsControlJustPressed("E")

    if altPressed then
        if targetEyeOpen then
            closeTargetUi()
        elseif zone and opts and #opts > 0 then
            targetEyeOpen = true
            targetActiveZone = zone
            local uiOpts = {}
            for i = 1, #opts do
                uiOpts[i] = {
                    index = opts[i].index,
                    name = opts[i].name,
                    label = opts[i].label,
                }
            end
            setLibNuiFocus(true, true, false)
            sendLibNui("targetShow", {
                caller = lib.resource,
                zoneId = zone.id,
                title = zone.label,
                options = uiOpts,
            })
        end
    elseif ePressed and not targetEyeOpen and zone and opts and opts[1] then
        invokeTargetOption(zone, opts[1].opt)
    elseif targetEyeOpen and (not zone or (targetActiveZone and targetActiveZone.id ~= zone.id)) then
        closeTargetUi()
    end

    return zone, dist, opts
end

local function ensureTargetTick()
    if targetTickInstalled or not isClientSide or type(OnTick) ~= "function" then
        return
    end
    targetTickInstalled = true
    OnTick(function()
        if next(targetZones) == nil then
            if targetEyeOpen then
                closeTargetUi()
            end
            return
        end
        lib.target.step()
    end)
end

local function registerTargetZone(kind, opts)
    opts = type(opts) == "table" and opts or {}
    local x, y, z = extractXYZ(opts.coords or opts)
    local id = nextTargetId
    nextTargetId = nextTargetId + 1
    local radius = max(0.3, tonumber(opts.radius) or 2.0)
    local distance = max(radius, tonumber(opts.distance) or 3.0)
    local label = tostring(opts.label or opts.name or "Target")
    local markerHandle = nil
    if opts.drawMarker and isClientSide then
        -- Zone coords are player-position style (about 1 m above the ground), so the ground
        -- ring goes 1 m lower; it floated at waist height otherwise. `markerCoords` and
        -- `markerRadius` put the ring somewhere a player can stand when the zone's point is at
        -- a wall or inside a building (the ring would cross the wall otherwise).
        local mx, my, mz = x, y, z
        if type(opts.markerCoords) == "table" then
            mx, my, mz = extractXYZ(opts.markerCoords)
            if opts.markerCoords.z == nil and opts.markerCoords[3] == nil then
                mz = z
            end
        end
        markerHandle = lib.markers.add({
            x = mx,
            y = my,
            z = mz - (tonumber(opts.markerZOffset) or 1.0),
            radius = min(tonumber(opts.markerRadius) or radius, 1.5),
            kind = opts.markerKind or "ring",
            drawDist = max(distance * 3.0, 20.0),
        })
    end
    local textHandle = nil
    local prompt = opts.prompt or opts.worldText
    if type(prompt) == "string" and prompt ~= "" and type(RegisterWorldText) == "function" then
        textHandle = RegisterWorldText(x, y, z + 0.95, prompt, max(distance * 2.0, 10.0))
    end
    local zone = {
        id = id,
        kind = kind,
        label = label,
        x = x,
        y = y,
        z = z,
        radius = radius,
        distance = distance,
        options = type(opts.options) == "table" and opts.options or {},
        data = opts.data,
        _marker = markerHandle,
        _textHandle = textHandle,
    }
    function zone:remove()
        return lib.target.removeZone(self.id)
    end
    targetZones[id] = zone
    ensureTargetTick()
    return id, zone
end

function lib.target.addSphereZone(opts)
    local id = registerTargetZone("sphere", opts)
    return id
end

function lib.target.addBoxZone(opts)
    local id = registerTargetZone("box", opts)
    return id
end

function lib.target.addLocalPoint(opts)
    local id = registerTargetZone("point", opts)
    return id
end

function lib.target.removeZone(id)
    local zid = tonumber(id) or 0
    local zone = targetZones[zid]
    if not zone then
        return false
    end
    targetZones[zid] = nil
    if zone._marker then
        zone._marker:remove()
    end
    if zone._textHandle and zone._textHandle > 0 and type(RemoveWorldText) == "function" then
        RemoveWorldText(zone._textHandle)
    end
    if targetActiveZone and targetActiveZone.id == zid then
        closeTargetUi()
    end
    return true
end

function lib.target.getZones()
    return targetZones
end

function lib.target.clear()
    for id in pairs(targetZones) do
        lib.target.removeZone(id)
    end
    closeTargetUi()
end

-- ============================================================================
-- Ergonomic State Bag proxies: Player(id).state & Entity(id).state
-- ============================================================================
local function makeStateBagProxy(bagName)
    local proxy = {}
    function proxy:set(key, value, replicated)
        if type(SetStateBag) == "function" then
            return SetStateBag(bagName, tostring(key), value, replicated == true)
        end
        return false
    end
    return setmetatable(proxy, {
        __index = function(_, key)
            if type(GetStateBag) == "function" then
                return GetStateBag(bagName, tostring(key))
            end
            return nil
        end,
        __newindex = function(_, key, value)
            if type(SetStateBag) == "function" then
                SetStateBag(bagName, tostring(key), value, true)
            end
        end,
    })
end

if type(Player) ~= "function" then
    function Player(playerId)
        local pid = floor(tonumber(playerId) or 0)
        return {
            id = pid,
            state = makeStateBagProxy("player:" .. tostring(pid)),
        }
    end
end

if type(Entity) ~= "function" then
    function Entity(netId)
        local nid = floor(tonumber(netId) or 0)
        return {
            id = nid,
            state = makeStateBagProxy("entity:" .. tostring(nid)),
        }
    end
end

return lib
