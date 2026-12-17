-- Appearance API: read and change a player's saved look, and shop sessions where a player tries
-- pieces on (everyone sees the try-on), then pays for what they keep or goes back to the old look.

local RESOURCE = GetCurrentResourceName()
local SESSION_TIMEOUT_MS = 10 * 60 * 1000
local ZONE_POLL_MS = 1000
local REVERT_KVP = "revert:"

local sessions = {} -- [pid] = session
local nextSessionId = 0

local function parsePid(raw)
    local n = Appearance.toInt(raw)
    if n == nil or n < 1 or n > 65535 then
        return nil
    end
    return n
end

local function notify(pid, text, kind)
    TriggerClientEvent("americasm-appearance:notify", pid, tostring(text), kind or "inform")
end

local function lookOf(pid)
    if type(GetPlayerAppearance) ~= "function" then
        return nil
    end
    local look = GetPlayerAppearance(pid)
    return type(look) == "table" and look or nil
end

local function apply(pid, patch)
    if type(SetPlayerAppearance) ~= "function" or type(patch) ~= "table" or next(patch) == nil then
        return false
    end
    return SetPlayerAppearance(pid, patch) == true
end

local function convarSwitch(name, default)
    local v = string.lower(tostring(type(GetConvar) == "function" and GetConvar(name, default) or default))
    if v == "true" or v == "1" or v == "on" or v == "yes" then
        return true
    end
    if v == "false" or v == "0" or v == "off" or v == "no" then
        return false
    end
    return nil
end

--- Whether a player may change their own look for free from client scripts (FiveM clothing
--- menus call setPlayerAppearance from the client). Convar appearance_client_changes: true,
--- false or auto (default: allowed unless the character creator, which keeps looks to shops, runs).
--- ACE americasm.appearance always allows it.
local function clientChangesAllowed(pid)
    if type(IsPlayerAceAllowed) == "function" and IsPlayerAceAllowed(pid, "americasm.appearance") then
        return true
    end
    local switch = convarSwitch("appearance_client_changes", "auto")
    if switch ~= nil then
        return switch
    end
    return not (type(GetResourceState) == "function" and GetResourceState("americasm-character-creator") == "started")
end

-- ---------------------------------------------------------------------------------------------
-- Undo of a try-on, kept per identity so a player who quits mid-session gets the old look back.
-- Text form: "key=value;..." with "s<n>=x" for a body setting to remove.

local function encodePatch(p)
    local parts = {}
    for k, v in pairs(p) do
        if k ~= "settings" then
            parts[#parts + 1] = k .. "=" .. tostring(v)
        end
    end
    for k, v in pairs(Appearance.settingsOf(p.settings)) do
        parts[#parts + 1] = "s" .. k .. "=" .. (v == false and "x" or tostring(v))
    end
    table.sort(parts)
    return table.concat(parts, ";")
end

local function decodePatch(text)
    if type(text) ~= "string" or text == "" then
        return nil
    end
    local p, any = {}, false
    for k, v in text:gmatch("([%w]+)=([%-%w]+)") do
        local sk = k:match("^s(%d+)$")
        if sk then
            p.settings = p.settings or {}
            p.settings[tonumber(sk)] = (v == "x") and false or Appearance.toInt(v)
            any = true
        elseif Appearance.slotByKey[k] then
            p[k] = Appearance.toInt(v)
            any = true
        end
    end
    return any and p or nil
end

local function identityOf(pid)
    local id = type(GetPlayerIdentifier) == "function" and GetPlayerIdentifier(pid) or nil
    return type(id) == "string" and id ~= "" and id or nil
end

local function kvpSet(key, value)
    if type(SetResourceKvp) == "function" then
        pcall(SetResourceKvp, key, value)
    end
end

local function kvpGet(key)
    if type(GetResourceKvpString) == "function" then
        local ok, v = pcall(GetResourceKvpString, key)
        return ok and v or nil
    end
    return nil
end

local function kvpDelete(key)
    if type(DeleteResourceKvp) == "function" then
        pcall(DeleteResourceKvp, key)
    end
end

--- The patch that puts back `baseline` for everything `tried` changed.
local function undoPatch(baseline, tried)
    local p, any = {}, false
    for k in pairs(tried) do
        if k ~= "settings" and Appearance.slotByKey[k] then
            p[k] = Appearance.toInt(baseline[k]) or 0
            any = true
        end
    end
    if type(tried.settings) == "table" then
        local before = Appearance.settingsOf(baseline.settings)
        for k in pairs(Appearance.settingsOf(tried.settings)) do
            p.settings = p.settings or {}
            p.settings[k] = before[k] ~= nil and before[k] or false
            any = true
        end
    end
    return any and p or nil
end

-- ---------------------------------------------------------------------------------------------
-- Money

local function bridgeMissing(err)
    return type(err) == "string" and err:find("not available", 1, true) ~= nil
end

local function charge(pid, amount)
    if amount <= 0 then
        return true, nil
    end
    if type(RemovePlayerMoney) == "function" then
        local ok, err = RemovePlayerMoney(pid, "cash", amount)
        if ok then
            return true, "cash"
        end
        if not bridgeMissing(err) then
            ok = RemovePlayerMoney(pid, "bank", amount)
            if ok then
                return true, "bank"
            end
            return false, "not enough money"
        end
    end
    for _, account in ipairs({ "cash", "bank" }) do
        local ok, res = pcall(function()
            return exports["americasm-economy"]:RemoveMoney(pid, account, amount)
        end)
        if ok and res ~= false and res ~= nil then
            return true, account
        end
    end
    return false, "not enough money"
end

-- ---------------------------------------------------------------------------------------------
-- Sessions

local function mergedLook(session)
    local look = {}
    for k, v in pairs(session.baseline) do
        look[k] = v
    end
    local settings = {}
    for k, v in pairs(Appearance.settingsOf(session.baseline.settings)) do
        settings[k] = v
    end
    for k, v in pairs(session.tried) do
        if k ~= "settings" then
            look[k] = v
        end
    end
    for k, v in pairs(Appearance.settingsOf(session.tried.settings)) do
        settings[k] = v
    end
    look.settings = settings
    return look
end

local function finish(pid, save, reason)
    local s = sessions[pid]
    if s == nil then
        return nil
    end
    sessions[pid] = nil
    local result = { ok = false, mode = s.mode, price = 0, changed = {}, reason = reason }
    local after = mergedLook(s)
    if save then
        local price, keys = Appearance.priceOf(s.baseline, after, s.prices)
        local paid, from = true, nil
        if not s.free then
            paid, from = charge(pid, price)
        end
        if paid then
            result = { ok = true, mode = s.mode, price = s.free and 0 or price, paidFrom = from, changed = keys,
                appearance = after }
        else
            result.reason = from or "payment failed"
            save = false
        end
    end
    if not save then
        apply(pid, undoPatch(s.baseline, s.tried))
        result.appearance = s.baseline
    end
    TriggerClientEvent("americasm-appearance:closed", pid, {
        ok = result.ok, price = result.price, changed = result.changed, reason = result.reason, mode = s.mode,
    })
    -- Money and the look are settled above. The rest (a disk write and other resources' handlers)
    -- runs on the next ticks so one purchase stays inside the per-call watchdog budget.
    SetTimeout(0, function()
        if s.identity and sessions[pid] == nil then -- a new session has written its own undo
            kvpDelete(REVERT_KVP .. s.identity)
        end
        SetTimeout(0, function()
            if type(s.cb) == "function" then
                local ok, err = pcall(s.cb, result)
                if not ok then
                    print(("[%s] OpenCreator callback of %s failed: %s"):format(RESOURCE, tostring(s.invoker),
                        tostring(err)))
                end
            end
            TriggerEvent("americasm-appearance:finished", pid, result)
        end)
    end)
    return result
end

local function watch(pid, session)
    SetTimeout(ZONE_POLL_MS, function()
        if sessions[pid] ~= session then
            return
        end
        session.ageMs = session.ageMs + ZONE_POLL_MS
        if session.ageMs >= SESSION_TIMEOUT_MS then
            finish(pid, false, "The shop closed: you took too long.")
            return
        end
        local z = session.zone
        if z ~= nil and type(GetPlayerCoords) == "function" then
            local x, y, zz = GetPlayerCoords(pid)
            if x ~= nil then
                local dx, dy, dz = x - z.x, y - z.y, zz - (z.z or zz)
                if dx * dx + dy * dy + dz * dz > z.radius * z.radius then
                    finish(pid, false, "You left the shop.")
                    return
                end
            end
        end
        watch(pid, session)
    end)
end

local function setOf(list)
    if type(list) ~= "table" then
        return nil
    end
    local out = {}
    for k, v in pairs(list) do
        if type(k) == "number" then
            out[tostring(v)] = true
        elseif v then
            out[tostring(k)] = true
        end
    end
    return out
end

--- Opens the shop browser for a player. opts: mode ("clothing", "barber", "surgeon", "full"),
--- categories (slot keys and/or "body"), prices, allowed, free, title, zone {x, y, z, radius}.
--- `cb(result)` gets { ok, price, changed, reason, appearance } when the player closes it.
local function openCreator(src, opts, cb, invoker)
    local pid = parsePid(src)
    if pid == nil then
        return false, "invalid player"
    end
    opts = type(opts) == "table" and opts or {}
    local mode = tostring(opts.mode or "clothing")
    if mode == "tattoo" then
        return false, "this game has no tattoos for player bodies yet"
    end
    if Appearance.MODES[mode] == nil then
        return false, "unknown mode " .. mode
    end
    if sessions[pid] ~= nil then
        return false, "a shop is already open for this player"
    end
    if type(GetStateBag) == "function" and GetStateBag("player:" .. pid, "creator:active") == true then
        return false, "the player is in the character creator"
    end
    local look = lookOf(pid)
    if look == nil then
        return false, "the player has no character yet"
    end
    local body = Appearance.bodyOf(look.model)
    if body == nil then
        return false, "this character's look is fixed (only the Creator's player bodies can change clothes)"
    end
    local zone
    if type(opts.zone) == "table" then
        local x, y, z = tonumber(opts.zone.x), tonumber(opts.zone.y), tonumber(opts.zone.z)
        local r = tonumber(opts.zone.radius) or 10.0
        if x and y then
            zone = { x = x, y = y, z = z, radius = math.max(2.0, r) }
        end
    end
    nextSessionId = nextSessionId + 1
    local session = {
        id = nextSessionId,
        mode = mode,
        gender = body.gender,
        categories = setOf(opts.categories),
        allowed = type(opts.allowed) == "table" and opts.allowed or nil,
        prices = opts.prices,
        free = opts.free == true,
        baseline = look,
        tried = {},
        cb = cb,
        invoker = invoker,
        zone = zone,
        ageMs = 0,
        identity = identityOf(pid),
    }
    sessions[pid] = session
    local categories = {}
    for _, slot in ipairs(Appearance.SLOTS) do
        if Appearance.MODES[mode][slot.kind] and (session.categories == nil or session.categories[slot.key])
            and Appearance.slotInfo(body.gender, slot.key) > 0 then
            categories[#categories + 1] = slot.key
        end
    end
    if Appearance.MODES[mode].surgeon and (session.categories == nil or session.categories.body) then
        categories[#categories + 1] = "body"
    end
    local prices = {}
    for _, key in ipairs(categories) do
        if key == "body" then
            prices.body = select(1, Appearance.priceOf({}, { settings = { [0] = 1 } }, session.prices))
        else
            prices[key] = select(1, Appearance.priceOf({}, { [key] = 1 }, session.prices))
        end
    end
    TriggerClientEvent("americasm-appearance:open", pid, {
        session = session.id,
        mode = mode,
        title = tostring(opts.title or (mode:sub(1, 1):upper() .. mode:sub(2))),
        gender = body.gender,
        categories = categories,
        prices = session.free and {} or prices,
        allowed = session.allowed,
        look = look,
        body = Appearance.BODY,
    })
    watch(pid, session)
    return true, session.id
end

RegisterNetEvent("americasm-appearance:preview", function(sessionId, change)
    local pid = parsePid(source)
    local s = pid and sessions[pid]
    if s == nil or Appearance.toInt(sessionId) ~= s.id then
        return
    end
    if type(lib) == "table" and type(lib.throttle) == "function" and not lib.throttle("appearance:preview", pid, 10, 6) then
        return
    end
    local current = mergedLook(s)
    local patch, why = Appearance.checkChange(change, {
        mode = s.mode, gender = s.gender, categories = s.categories, allowed = s.allowed, current = current,
    })
    if patch == nil then
        notify(pid, why, "error")
        return
    end
    if not apply(pid, patch) then
        notify(pid, "That could not be tried on.", "error")
        return
    end
    for k, v in pairs(patch) do
        if k == "settings" then
            s.tried.settings = s.tried.settings or {}
            for sk, sv in pairs(v) do
                s.tried.settings[sk] = sv
            end
        else
            s.tried[k] = v
        end
    end
    if s.identity then
        local undo = undoPatch(s.baseline, s.tried)
        if undo then
            kvpSet(REVERT_KVP .. s.identity, encodePatch(undo))
        end
    end
end)

RegisterNetEvent("americasm-appearance:finish", function(sessionId, save)
    local pid = parsePid(source)
    local s = pid and sessions[pid]
    if s == nil or Appearance.toInt(sessionId) ~= s.id then
        return
    end
    finish(pid, save == true, save == true and nil or "Cancelled")
end)

-- Client scripts (illenium-appearance / fivem-appearance exports) change the look directly when
-- the server allows it; otherwise the player is told to visit a shop.
RegisterNetEvent("americasm-appearance:set", function(raw)
    local pid = parsePid(source)
    if pid == nil or (type(lib) == "table" and type(lib.throttle) == "function" and not lib.throttle("appearance:set", pid, 5, 2)) then
        return
    end
    if sessions[pid] ~= nil then
        return
    end
    if not clientChangesAllowed(pid) then
        notify(pid, "Visit a clothing store or barber to change your look.", "error")
        return
    end
    local patch = Appearance.isIllenium(raw) and Appearance.fromIllenium(raw) or raw
    local look = lookOf(pid)
    if type(patch) ~= "table" or look == nil then
        return
    end
    local model = patch.model
    patch.model = nil
    local body = Appearance.bodyOf(look.model)
    local clean = {}
    if body ~= nil and next(patch) ~= nil then
        local why
        clean, why = Appearance.checkChange(patch, { mode = "full", gender = body.gender, current = look })
        if clean == nil then
            notify(pid, why, "error")
            return
        end
    end
    if model ~= nil and Appearance.bodyOf(model) ~= nil then
        clean.model = Appearance.modelKey(model)
    end
    apply(pid, clean)
end)

-- startPlayerCustomization from a client script: a free session when client changes are allowed.
RegisterNetEvent("americasm-appearance:customize", function(config)
    local pid = parsePid(source)
    if pid == nil or (type(lib) == "table" and type(lib.throttle) == "function" and not lib.throttle("appearance:customize", pid, 3, 0.5)) then
        return
    end
    if not clientChangesAllowed(pid) then
        TriggerClientEvent("americasm-appearance:closed", pid, { ok = false, reason = "Visit a clothing store or barber to change your look." })
        return
    end
    config = type(config) == "table" and config or {}
    local clothing = config.components ~= false or config.props ~= false
    local barber = config.headOverlays ~= false
    local mode = (clothing and barber) and "full" or (barber and "barber" or "clothing")
    local ok, err = openCreator(pid, { mode = mode, free = true, title = "Appearance" }, nil, RESOURCE)
    if not ok then
        TriggerClientEvent("americasm-appearance:closed", pid, { ok = false, reason = err })
    end
end)

AddEventHandler("playerDropped", function()
    local pid = parsePid(source)
    if pid ~= nil and sessions[pid] ~= nil then
        -- The player is gone, so the undo stays in the KVP and runs on their next join.
        local s = sessions[pid]
        sessions[pid] = nil
        if type(s.cb) == "function" then
            pcall(s.cb, { ok = false, mode = s.mode, price = 0, changed = {}, reason = "The player left." })
        end
    end
end)

local function restoreAfterJoin(pid, identity, tries)
    if tries <= 0 then
        return
    end
    SetTimeout(2000, function()
        if identityOf(pid) ~= identity then
            return
        end
        if lookOf(pid) == nil then
            restoreAfterJoin(pid, identity, tries - 1)
            return
        end
        local undo = decodePatch(kvpGet(REVERT_KVP .. identity))
        if undo == nil or apply(pid, undo) then
            kvpDelete(REVERT_KVP .. identity)
        end
    end)
end

AddEventHandler("playerJoining", function(raw)
    local pid = parsePid(raw or source)
    local identity = pid and identityOf(pid)
    if identity and kvpGet(REVERT_KVP .. identity) then
        restoreAfterJoin(pid, identity, 30)
    end
end)

AddEventHandler("onResourceStop", function(name)
    if name ~= RESOURCE then
        return
    end
    for pid in pairs(sessions) do
        finish(pid, false, "The shop closed.")
    end
end)

-- ---------------------------------------------------------------------------------------------
-- Exports

local function getAppearance(src)
    local pid = parsePid(src)
    local look = pid and lookOf(pid)
    if look == nil then
        return nil
    end
    local body = Appearance.bodyOf(look.model)
    look.gender = body and body.gender or nil
    look.body = body and body.label or nil
    return look
end

local function setAppearance(src, look)
    local pid = parsePid(src)
    if pid == nil or type(look) ~= "table" then
        return false
    end
    local patch = Appearance.isIllenium(look) and Appearance.fromIllenium(look) or look
    if type(patch) ~= "table" then
        return false
    end
    local clean, any = {}, false
    for k, v in pairs(patch) do
        if Appearance.slotByKey[k] or k == "model" or k == "outfit" or k == "settings" then
            clean[k] = v
            any = true
        end
    end
    return any and apply(pid, clean)
end

local function invoker()
    return type(GetInvokingResource) == "function" and GetInvokingResource() or nil
end

exports("GetPlayerAppearance", getAppearance)
exports("SetPlayerAppearance", setAppearance)
exports("OpenCreator", function(src, opts, cb)
    return openCreator(src, opts, cb, invoker())
end)
exports("CloseCreator", function(src, save)
    local pid = parsePid(src)
    return pid ~= nil and finish(pid, save == true, "Closed by the server") ~= nil
end)
exports("IsCreatorOpen", function(src)
    local pid = parsePid(src)
    return pid ~= nil and sessions[pid] ~= nil
end)
exports("ToIllenium", function(look)
    return Appearance.toIllenium(look)
end)
exports("FromIllenium", function(app)
    return Appearance.fromIllenium(app)
end)
exports("CheckChange", function(change, opts)
    return Appearance.checkChange(change, opts)
end)
exports("PriceOf", function(before, after, prices)
    return Appearance.priceOf(before, after, prices)
end)
exports("ClientChangesAllowed", function(src)
    local pid = parsePid(src)
    return pid ~= nil and clientChangesAllowed(pid)
end)

-- illenium-appearance / fivem-appearance server names.
exports("getPlayerAppearance", function(src)
    return Appearance.toIllenium(getAppearance(src))
end)
exports("setPlayerAppearance", setAppearance)

-- Test hooks for the undo text (pure functions).
exports("EncodeUndo", encodePatch)
exports("DecodeUndo", decodePatch)
