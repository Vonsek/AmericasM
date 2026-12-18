-- New-character registration and first spawn. The interface sends what the player typed; asx-core
-- validates it. Spawn points come from americasm-spawnmanager by id, never as client coordinates.

local pending = {} -- [src] = { citizenid, first } created this session and not spawned yet

local function core(name, ...)
    return ASX.core(name, ...)
end

local function selecting(src)
    local ok, res = pcall(function()
        return exports["asx-multichar"]:IsSelecting(src)
    end)
    return ok and res == true
end

local function spawnPoints()
    local ok, list = pcall(function()
        return exports["americasm-spawnmanager"]:getSpawnPoints()
    end)
    if not ok or type(list) ~= "table" then
        return {}
    end
    return list
end

lib.callback.register("asx:identity:create", function(src, data)
    if not lib.throttle("asx:identity", src, 6, 1) then
        return { ok = false, error = "slow down" }
    end
    if not selecting(src) or core("IsPlayerLoaded", src) then
        return { ok = false, error = "open character selection first" }
    end
    if pending[src] then
        return { ok = false, error = "finish placing your new character first" }
    end
    local ok, res = core("CreateCharacter", src, data)
    if not ok then
        return { ok = false, error = res }
    end
    local okCount, count = pcall(function()
        return exports["asx-multichar"]:CharacterCount(src)
    end)
    pending[src] = { citizenid = res, first = okCount and count == 0 }
    local spawns = {}
    for i, sp in ipairs(spawnPoints()) do
        spawns[i] = { id = sp.id, label = sp.label, region = sp.region }
    end
    return { ok = true, citizenid = res, spawns = spawns }
end)

lib.callback.register("asx:identity:spawn", function(src, spawnId)
    if not lib.throttle("asx:identity", src, 6, 1) then
        return { ok = false, error = "slow down" }
    end
    local new = pending[src]
    if new == nil then
        return { ok = false, error = "no new character to place" }
    end
    local point
    for _, sp in ipairs(spawnPoints()) do
        if sp.id == spawnId then
            point = { x = sp.x, y = sp.y, z = sp.z, heading = math.deg(tonumber(sp.heading) or 0) }
        end
    end
    local ok, err = core("LoadCharacter", src, new.citizenid, point)
    if not ok then
        return { ok = false, error = err }
    end
    pending[src] = nil
    pcall(function()
        exports["asx-multichar"]:EndSelection(src)
    end)
    -- The platform look editor runs once per identity, for its first character.
    if new.first then
        pcall(function()
            local creator = exports["americasm-character-creator"]
            if creator:IsEnabled() and not creator:IsCharacterLocked(src) then
                creator:BeginCreator(src)
            end
        end)
    end
    return { ok = true }
end)

lib.callback.register("asx:identity:cancel", function(src)
    -- A character that was created but never placed is thrown away, so cancelling does not
    -- leave empty characters behind. Only from the selection screen, only a character this
    -- session created, and never one that has been played.
    local new = pending[src]
    pending[src] = nil
    if new ~= nil and selecting(src) and not core("IsPlayerLoaded", src) then
        local data = core("ListCharacters", src)
        local fresh = false
        for _, c in ipairs(type(data) == "table" and data.characters or {}) do
            -- Never saved: no playtime and no stored position.
            if c.citizenid == new.citizenid then
                fresh = (tonumber(c.playtime) or 0) == 0 and not c.hasPosition
            end
        end
        if fresh then
            core("DeleteCharacter", src, new.citizenid)
        end
    end
    return { ok = true }
end)

-- Once a character is loaded it is no longer "just created".
AddEventHandler("asx:playerLoaded", function(src)
    pending[tonumber(src) or 0] = nil
end)

AddEventHandler("playerDropped", function(playerId)
    pending[tonumber(playerId) or tonumber(source) or 0] = nil
end)

-- While this resource runs, the platform creator waits for the identity form: the client opens
-- it only once BeginCreator starts the session above, not straight on join over the selection.
local DEFERRED_BAG = "americasm:creator_deferred"

AddEventHandler("onResourceStart", function(name)
    if name == GetCurrentResourceName() then
        GlobalState[DEFERRED_BAG] = true
    end
end)

AddEventHandler("onResourceStop", function(name)
    if name == GetCurrentResourceName() then
        GlobalState[DEFERRED_BAG] = false
    end
end)
