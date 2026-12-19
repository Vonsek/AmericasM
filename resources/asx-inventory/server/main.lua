-- Containers live in memory once read. A change is planned from memory under the container locks,
-- written in one transaction, and applied to memory only after the commit. Players can only move
-- items between their own pockets and containers the server opened for them.

local containers = {} -- [invId] = { id, kind, label, owner, maxSlots, maxWeight, slots = { [n] = { item, count, metadata } } }
local locks = {}
local openFor = {} -- [src] = invId of the container the server opened for that player
local KINDS = { player = true, stash = true, trunk = true, glovebox = true, drop = true, society = true, property = true }

local function log(msg)
    print("[asx-inventory] " .. msg)
end

local function trusted()
    local invoker = type(GetInvokingResource) == "function" and GetInvokingResource() or nil
    if invoker == nil or invoker == GetCurrentResourceName() or invoker:sub(1, 4) == "asx-" then
        return true
    end
    for _, name in ipairs(ASXConfig.trustedResources or {}) do
        if name == invoker then
            return true
        end
    end
    return false
end

local function validInvId(id)
    return type(id) == "string" and #id >= 3 and #id <= 64 and id:find("^[%w_:%-%.]+$") ~= nil
end

local function validCount(n, hi)
    n = math.tointeger(tonumber(n))
    if n == nil or n < 1 or n > (hi or 1000000) then
        return nil
    end
    return n
end

local function encodeMeta(meta)
    if meta == nil then
        return nil
    end
    if type(meta) ~= "table" then
        return false
    end
    local text = ASXJson.encode(meta)
    if text == nil or #text > ASXInventoryConfig.maxMetadataBytes then
        return false
    end
    return text
end

-- Locks ------------------------------------------------------------------------------------------

local function withLocks(ids, fn)
    local keys, seen = {}, {}
    for _, id in ipairs(ids) do
        if not seen[id] then
            seen[id] = true
            keys[#keys + 1] = id
        end
    end
    for _, k in ipairs(keys) do
        if locks[k] then
            return false, "busy"
        end
    end
    for _, k in ipairs(keys) do
        locks[k] = true
    end
    local res = table.pack(pcall(fn))
    for _, k in ipairs(keys) do
        locks[k] = nil
    end
    if not res[1] then
        local err = tostring(res[2])
        if err:find("CreateThread", 1, true) or err:find("DB calls per tick", 1, true) then
            return false, "busy"
        end
        log("operation failed: " .. err)
        return false, "internal error"
    end
    return table.unpack(res, 2, res.n)
end

-- Loading ----------------------------------------------------------------------------------------

local function load(id)
    local c = containers[id]
    if c then
        return c
    end
    local row = MySQL.single.await("SELECT inv_id, kind, label, owner, max_slots, max_weight FROM asx_stashes WHERE inv_id = ?", { id })
    if row == nil then
        return nil
    end
    c = {
        id = id, kind = row.kind, label = row.label, owner = row.owner,
        maxSlots = math.tointeger(row.max_slots), maxWeight = math.tointeger(row.max_weight), slots = {},
    }
    for _, r in ipairs(MySQL.query.await("SELECT slot, item, count, metadata FROM asx_inventory WHERE inv_id = ?", { id }) or {}) do
        local meta = r.metadata and ASXJson.decode(r.metadata) or nil
        c.slots[math.tointeger(r.slot)] = { item = r.item, count = math.tointeger(r.count), metadata = type(meta) == "table" and meta or nil }
    end
    containers[id] = c
    return c
end

local function weightOf(c)
    local w = 0
    for _, s in pairs(c.slots) do
        local def = ASXItems[s.item]
        w = w + (def and def.weight or 0) * s.count
    end
    return w
end

-- Planning: a plan maps slot -> new contents (false = empty) for one container ---------------------

local function current(c, plan, slot)
    local p = plan[slot]
    if p == nil then
        return c.slots[slot]
    end
    return p or nil
end

local function planWeight(c, plan)
    local w = weightOf(c)
    for slot, p in pairs(plan) do
        local old = c.slots[slot]
        if old then
            w = w - (ASXItems[old.item] and ASXItems[old.item].weight or 0) * old.count
        end
        if p then
            w = w + (ASXItems[p.item] and ASXItems[p.item].weight or 0) * p.count
        end
    end
    return w
end

local function newSerial()
    local letters = ""
    for _ = 1, 3 do
        letters = letters .. string.char(math.random(65, 90))
    end
    return ("%s%06d"):format(letters, math.random(0, 999999))
end

-- Food goes off: an item with shelfLife gets metadata.expires (unix seconds) when it is made.

local function shelfLife(item)
    local def = ASXItems[item]
    local life = def and math.tointeger(tonumber(def.shelfLife))
    return life and life > 0 and life or nil
end

local function spoiled(s, now)
    local e = shelfLife(s.item) and type(s.metadata) == "table" and tonumber(s.metadata.expires) or nil
    return e ~= nil and (now or os.time()) >= e
end

local function onlyExpires(meta)
    for k in pairs(meta or {}) do
        if k ~= "expires" then
            return false
        end
    end
    return true
end

--- Whether two stacks of item may join, and the metadata of the joined stack: the same food
--- joins whatever its age and keeps the soonest expiry.
local function joinMeta(item, a, b)
    if a == nil and b == nil then
        return true, nil
    end
    if not shelfLife(item) or not onlyExpires(a) or not onlyExpires(b) then
        return false
    end
    local ea, eb = a and tonumber(a.expires), b and tonumber(b.expires)
    local e = ea and eb and math.min(ea, eb) or ea or eb
    return true, e and { expires = e } or nil
end

--- Adds count of item to the plan: tops up matching stacks first, then fills empty slots.
--- A new weapon gets a serial number; new food gets its expiry.
local function planAdd(c, plan, item, count, meta)
    local def = ASXItems[item]
    if def == nil then
        return false, "unknown item"
    end
    if shelfLife(item) and (meta == nil or meta.expires == nil) then
        local own = {}
        for k, v in pairs(meta or {}) do
            own[k] = v
        end
        own.expires = os.time() + shelfLife(item)
        meta = own
    end
    if def.weapon and (meta == nil or meta.serial == nil) then
        if count > 1 then
            local ok, err = planAdd(c, plan, item, 1, meta)
            if not ok then
                return false, err
            end
            return planAdd(c, plan, item, count - 1, meta)
        end
        local own = {}
        for k, v in pairs(meta or {}) do
            own[k] = v
        end
        own.serial = newSerial()
        own.durability = own.durability or 100
        meta = own
    end
    local left = count
    if def.stack > 1 then
        for slot = 1, c.maxSlots do
            local s = current(c, plan, slot)
            if left > 0 and s and s.item == item and s.count < def.stack then
                local joins, joined = joinMeta(item, s.metadata, meta)
                if joins then
                    local take = math.min(left, def.stack - s.count)
                    plan[slot] = { item = item, count = s.count + take, metadata = joined }
                    left = left - take
                end
            end
        end
    end
    for slot = 1, c.maxSlots do
        if left > 0 and current(c, plan, slot) == nil then
            local take = math.min(left, def.stack)
            plan[slot] = { item = item, count = take, metadata = meta }
            left = left - take
        end
    end
    if left > 0 then
        return false, "not enough space"
    end
    if planWeight(c, plan) > c.maxWeight then
        return false, "too heavy"
    end
    return true
end

--- Removes count of item, last slots first so the hotbar keeps its items longest.
local function planRemove(c, plan, item, count)
    local left = count
    for slot = c.maxSlots, 1, -1 do
        local s = current(c, plan, slot)
        if left > 0 and s and s.item == item then
            local take = math.min(left, s.count)
            plan[slot] = s.count > take and { item = item, count = s.count - take, metadata = s.metadata } or false
            left = left - take
        end
    end
    if left > 0 then
        return false, "not enough items"
    end
    return true
end

--- SQL steps that store a plan.
local function planSteps(c, plan, steps)
    steps = steps or {}
    for slot, p in pairs(plan) do
        if p then
            -- NULL is written in the SQL, not passed as nil: parameter tables with holes lose
            -- entries, at the end of a table and when they cross to another resource.
            local meta = encodeMeta(p.metadata)
            steps[#steps + 1] = {
                query = ("INSERT INTO asx_inventory (inv_id, slot, item, count, metadata) VALUES (?, ?, ?, ?, %s) ON DUPLICATE KEY UPDATE item = VALUES(item), count = VALUES(count), metadata = VALUES(metadata)"):format(meta and "?" or "NULL"),
                values = { c.id, slot, p.item, p.count, meta },
            }
        else
            steps[#steps + 1] = { query = "DELETE FROM asx_inventory WHERE inv_id = ? AND slot = ?", values = { c.id, slot } }
        end
    end
    return steps
end

local function playerOf(id)
    local cid = id:match("^player:(.+)$")
    return cid and ASX.GetPlayerFromCitizenId(cid) or nil
end

local function snapshot(c)
    local slots = {}
    for slot, s in pairs(c.slots) do
        local def = ASXItems[s.item] or {}
        slots[#slots + 1] = {
            slot = slot, item = s.item, count = s.count, metadata = s.metadata,
            label = def.label or s.item, weight = def.weight or 0, stack = def.stack or 1,
            icon = def.icon or "package.svg",
            usable = ASX.core("IsItemUsable", s.item) == true or def.consume == true or def.place ~= nil,
            spoiled = spoiled(s) or nil,
        }
    end
    -- now: the server clock, so the screen can show how long food keeps whatever the PC clock says.
    return { id = c.id, kind = c.kind, label = c.label, maxSlots = c.maxSlots, maxWeight = c.maxWeight, weight = weightOf(c), slots = slots, now = os.time() }
end

-- Weapons in pockets ------------------------------------------------------------------------------
-- A player holds a weapon exactly while its item is in their pockets: putting it in a trunk,
-- on the ground or in someone else's hands takes it away. armed[src][hash] = true once given.
local armed = {}

--- Item ammo and wear need the engine's shot reports (T-016): on once a shot has been reported,
--- or from the start when the server owner sets ASXInventoryConfig.itemAmmo.
local function itemAmmo()
    return ASXInventoryConfig.itemAmmo == true or ASX.shotsSeen == true
end

local function durabilityOf(s)
    local d = type(s.metadata) == "table" and tonumber(s.metadata.durability) or nil
    return d or 100
end

--- What the pockets arm: [hash] = rounds (item ammo) or true. A worn-out weapon arms nothing;
--- with item ammo, neither does a gun with no rounds in the pockets.
local function armable(c)
    local live, have, rounds = itemAmmo(), {}, {}
    for _, s in pairs(c.slots) do
        rounds[s.item] = (rounds[s.item] or 0) + s.count
    end
    for _, s in pairs(c.slots) do
        local def = ASXItems[s.item]
        if def and def.weapon and (not live or durabilityOf(s) > 0) then
            if not live or def.ammo == nil then
                have[def.weapon] = true
            elseif (rounds[def.ammo] or 0) > 0 then
                have[def.weapon] = rounds[def.ammo]
            end
        end
    end
    return have
end

local function syncWeapons(src, c, force)
    local have = armable(c)
    local was = armed[src] or {}
    for _, def in pairs(ASXItems) do
        local h = def.weapon
        if h then
            local now, before = have[h], was[h]
            if now and (force or not before or (type(now) == "number" and type(before) == "number" and now > before)
                or type(now) ~= type(before)) then
                -- Given again only when it is new or got more rounds; shots lower the game's
                -- own count, so a drop in rounds needs no call.
                pcall(GivePlayerWeapon, src, h, type(now) == "number" and now or nil)
            elseif not now and (before or force) then
                pcall(RemovePlayerWeapon, src, h)
            end
        end
    end
    armed[src] = have
end

local function push(c)
    local xPlayer = playerOf(c.id)
    if xPlayer then
        TriggerClientEvent("asx:inventory:update", xPlayer.source, snapshot(c))
        syncWeapons(xPlayer.source, c)
    end
    for src, openId in pairs(openFor) do
        if openId == c.id then
            TriggerClientEvent("asx:inventory:update", src, snapshot(c))
        end
    end
end

local function apply(c, plan)
    for slot, p in pairs(plan) do
        c.slots[slot] = p or nil
    end
end

--- Writes the plans of one or two containers in one transaction, then applies them.
local function commit(list, extra)
    local steps = {}
    for _, e in ipairs(extra or {}) do
        steps[#steps + 1] = e
    end
    for _, e in ipairs(list) do
        planSteps(e.c, e.plan, steps)
    end
    if #steps > 0 and not MySQL.transaction.await(steps) then
        return false, "could not save the change"
    end
    for _, e in ipairs(list) do
        apply(e.c, e.plan)
    end
    for _, e in ipairs(list) do
        push(e.c)
    end
    return true
end

-- Server API -------------------------------------------------------------------------------------

local function result(ok, v)
    if ok then
        return { ok = true, value = v }
    end
    return { ok = false, error = tostring(v or "failed") }
end

local function pocketsOf(src)
    local xPlayer = ASX.GetPlayerFromId(tonumber(src) or 0)
    return xPlayer and ("player:" .. xPlayer.citizenid) or nil
end

-- Shots use up rounds and wear the weapon. Reports are summed and written every two seconds.
local fired = {} -- [src] = { [hash] = shots }

ASX.onShot(function(shot)
    if shot.weapon == nil then
        return
    end
    local f = fired[shot.src] or {}
    f[shot.weapon] = (f[shot.weapon] or 0) + shot.count
    fired[shot.src] = f
end)

local function spendShots(src, shots)
    local id = pocketsOf(src)
    if id == nil then
        return
    end
    withLocks({ id }, function()
        local c = load(id)
        if c == nil then
            return
        end
        local plan = {}
        for hash, n in pairs(shots) do
            for slot = 1, c.maxSlots do
                local s = current(c, plan, slot)
                local def = s and ASXItems[s.item]
                if def and def.weapon == hash and durabilityOf(s) > 0 then
                    local meta = {}
                    for k, v in pairs(s.metadata or {}) do
                        meta[k] = v
                    end
                    meta.durability = math.max(0, math.floor((durabilityOf(s) - (def.wearPerShot or 0) * n) * 100 + 0.5) / 100)
                    plan[slot] = { item = s.item, count = s.count, metadata = meta }
                    if def.ammo then
                        local have = 0
                        for k = 1, c.maxSlots do
                            local a = current(c, plan, k)
                            have = have + (a and a.item == def.ammo and a.count or 0)
                        end
                        planRemove(c, plan, def.ammo, math.min(n, have))
                    end
                    break
                end
            end
        end
        if next(plan) then
            return commit({ { c = c, plan = plan } })
        end
    end)
end

CreateThread(function()
    while true do
        Wait(2000)
        if next(fired) then
            local batch = fired
            fired = {}
            for src, shots in pairs(batch) do
                spendShots(src, shots)
            end
        end
    end
end)


local function addItem(id, item, count, meta)
    local n = validCount(count)
    if not validInvId(id) or type(item) ~= "string" or n == nil then
        return false, "invalid request"
    end
    if encodeMeta(meta) == false then
        return false, "invalid metadata"
    end
    return withLocks({ id }, function()
        local c = load(id)
        if c == nil then
            return false, "no such container"
        end
        local plan = {}
        local ok, err = planAdd(c, plan, item, n, meta)
        if not ok then
            return false, err
        end
        return commit({ { c = c, plan = plan } })
    end)
end

local function removeItem(id, item, count)
    local n = validCount(count)
    if not validInvId(id) or type(item) ~= "string" or n == nil then
        return false, "invalid request"
    end
    return withLocks({ id }, function()
        local c = load(id)
        if c == nil then
            return false, "no such container"
        end
        local plan = {}
        local ok, err = planRemove(c, plan, item, n)
        if not ok then
            return false, err
        end
        return commit({ { c = c, plan = plan } })
    end)
end

local function count(id, item)
    local c = validInvId(id) and load(id) or nil
    local n = 0
    for _, s in pairs(c and c.slots or {}) do
        if s.item == item then
            n = n + s.count
        end
    end
    return n
end

--- Shop sale: money and items in one asx-core transaction. delta < 0 buys, delta > 0 sells.
local function trade(src, item, n, price, account, reason, selling)
    local id = pocketsOf(src)
    local total = validCount(price, 1000000000)
    n = validCount(n, 1000)
    if id == nil or n == nil or total == nil or ASXItems[item] == nil then
        return false, "invalid request"
    end
    return withLocks({ id }, function()
        local c = load(id)
        if c == nil then
            return false, "no pockets"
        end
        local plan = {}
        local ok, err
        if selling then
            ok, err = planRemove(c, plan, item, n)
        else
            ok, err = planAdd(c, plan, item, n)
        end
        if not ok then
            return false, err
        end
        local paid, perr = ASX.core("ChangeMoneyWith", src, account, selling and total or -total, reason or "shop", planSteps(c, plan))
        if not paid then
            return false, perr
        end
        apply(c, plan)
        push(c)
        return true
    end)
end

local function registerContainer(id, kind, label, slots, weight, owner)
    local s, w = validCount(slots, 200), math.tointeger(tonumber(weight))
    if not validInvId(id) or not KINDS[kind] or kind == "player" or type(label) ~= "string" or s == nil or w == nil or w < 0 or w > 10000000 then
        return false, "invalid container"
    end
    if containers[id] then
        return true
    end
    return withLocks({ id }, function()
        MySQL.query.await(
            "INSERT INTO asx_stashes (inv_id, kind, label, owner, max_slots, max_weight, created_at) VALUES (?, ?, ?, ?, ?, ?, ?) ON DUPLICATE KEY UPDATE label = VALUES(label), max_slots = VALUES(max_slots), max_weight = VALUES(max_weight)",
            { id, kind, label:sub(1, 64), type(owner) == "string" and owner or nil, s, w, os.time() }
        )
        return load(id) ~= nil
    end)
end

local function guard(fn)
    return function(...)
        if not trusted() then
            return { ok = false, error = "caller not allowed" }
        end
        return result(fn(...))
    end
end

exports("GetItems", function()
    return ASXItems
end)
exports("GetInventory", function(id)
    local c = validInvId(id) and load(id) or nil
    return c and snapshot(c) or nil
end)
exports("GetItemCount", count)
exports("CanCarry", function(id, item, n)
    local c = validInvId(id) and load(id) or nil
    n = validCount(n)
    return c ~= nil and n ~= nil and (planAdd(c, {}, item, n)) == true
end)
exports("PlayerInventoryId", pocketsOf)
exports("AddItem", guard(addItem))
exports("RemoveItem", guard(removeItem))
exports("BuyItem", guard(function(src, item, n, price, account, reason)
    return trade(src, item, n, price, account, reason, false)
end))
exports("SellItem", guard(function(src, item, n, price, account, reason)
    return trade(src, item, n, price, account, reason, true)
end))
-- Containers opened at a place stay usable only there: [src] = { id, x, y, z, reach }.
local placeOf = {}

--- Opens a container to the player. With at = { x, y, z, reach } it closes once they walk away.
local function openContainer(src, id, at)
    src = tonumber(src)
    if src == nil or pocketsOf(src) == nil then
        return false, "no character loaded"
    end
    local c = validInvId(id) and load(id) or nil
    if c == nil or c.kind == "player" then
        return false, "no such container"
    end
    placeOf[src] = nil
    if type(at) == "table" and tonumber(at.x) and tonumber(at.y) and tonumber(at.z) then
        placeOf[src] = { id = id, x = tonumber(at.x), y = tonumber(at.y), z = tonumber(at.z), reach = tonumber(at.reach) or 3.0 }
    end
    openFor[src] = id
    local own = load(pocketsOf(src))
    TriggerClientEvent("asx:inventory:open", src, { player = own and snapshot(own), other = snapshot(c) })
    return true
end

-- Pockets of another player opened by a search: [src] = { id, target, reach }.
local searchOf = {}

--- Lets src see and move the items in a nearby player's pockets (a police search). The caller
--- decides whether a search is allowed; this only checks that both are here and close.
local function openPockets(src, target, reach)
    src, target = tonumber(src), tonumber(target)
    if src == nil or pocketsOf(src) == nil then
        return false, "no character loaded"
    end
    local id = target and target ~= src and pocketsOf(target) or nil
    local c = id and load(id) or nil
    if c == nil then
        return false, "that person is not here"
    end
    reach = tonumber(reach) or 3.0
    local ax, ay, az = GetPlayerCoords(src)
    local bx, by, bz = GetPlayerCoords(target)
    if not (tonumber(ax) and tonumber(bx)) or (ax - bx) ^ 2 + (ay - by) ^ 2 + (az - bz) ^ 2 > reach * reach then
        return false, "you need to be next to them"
    end
    openFor[src] = id
    searchOf[src] = { id = id, target = target, reach = reach }
    local own = load(pocketsOf(src))
    TriggerClientEvent("asx:inventory:open", src, { player = own and snapshot(own), other = snapshot(c) })
    return true
end

exports("RegisterContainer", guard(registerContainer))
exports("ArmedWeapons", function(src)
    local out = {}
    for h in pairs(armed[tonumber(src)] or {}) do
        out[#out + 1] = h
    end
    table.sort(out)
    return out
end)
exports("OpenContainer", guard(openContainer))
exports("OpenPockets", guard(openPockets))

-- Player requests ---------------------------------------------------------------------------------

--- A trunk stays usable only while its car is unlocked and close, a glovebox only while the
--- player sits in that car; anything else closes it.
local function trunkStillOpen(src, id)
    local kind, plate = nil, nil
    if type(id) == "string" then
        kind, plate = id:match("^(%a+):(.+)$")
    end
    if kind ~= "trunk" and kind ~= "glovebox" then
        return true
    end
    local inside = kind == "glovebox"
    if inside and IsPlayerInVehicle(src) ~= true then
        openFor[src] = nil
        return false
    end
    local found, car = pcall(function()
        return exports["asx-vehicles"]:NearestSpawned(src, ASXInventoryConfig[kind].reach + 1.5)
    end)
    if found and type(car) == "table" and car.plate == plate and (inside or not car.locked) then
        return true
    end
    openFor[src] = nil
    return false
end

--- A searched player's pockets stay open only while they are here and close.
local function searchStillOpen(src, id)
    local s = searchOf[src]
    if s == nil or s.id ~= id then
        return true
    end
    local ax, ay, az = GetPlayerCoords(src)
    local bx, by, bz = GetPlayerCoords(s.target)
    local reach = s.reach + 1.5
    if pocketsOf(s.target) == id and tonumber(ax) and tonumber(bx)
        and (ax - bx) ^ 2 + (ay - by) ^ 2 + (az - bz) ^ 2 <= reach * reach then
        return true
    end
    openFor[src], searchOf[src] = nil, nil
    return false
end

-- Ground drops ------------------------------------------------------------------------------------
-- A drop is a container on the ground with a box prop. It is made when someone puts an item on
-- the ground, is shared by everyone standing at it, and is removed once it is empty or after
-- dropLifetimeSeconds. Drops do not survive a server restart.

local drops = {} -- [invId] = { x, y, z, bucket, expires, prop }
local dropSeq = 0
local dropRun = os.time() -- in drop ids, so a new drop never reuses one from the last run
local GROUND = "ground" -- the empty ground shown before anything is dropped

local function dropCount()
    local n = 0
    for _ in pairs(drops) do
        n = n + 1
    end
    return n
end

--- The closest drop within reach of the player, in the player's world.
local function nearestDrop(src)
    local x, y, z = GetPlayerCoords(src)
    if not tonumber(x) then
        return nil
    end
    local bucket = GetPlayerRoutingBucket(src)
    local best, bestD = nil, ASXInventoryConfig.dropReach ^ 2
    for id, d in pairs(drops) do
        local dist = (d.x - x) ^ 2 + (d.y - y) ^ 2 + (d.z - z) ^ 2
        if d.bucket == bucket and dist <= bestD then
            best, bestD = id, dist
        end
    end
    return best
end

local function emptyGround()
    local C = ASXInventoryConfig
    return { id = GROUND, kind = "drop", label = "Ground", maxSlots = C.dropSlots, maxWeight = C.dropWeight, weight = 0, slots = {} }
end

--- Makes a new drop at the player's feet and returns its id.
local function createDrop(src)
    local C = ASXInventoryConfig
    if dropCount() >= C.maxDrops then
        return nil, "too many things on the ground here; pick some up first"
    end
    local owner = pocketsOf(src)
    local mine = 0
    for _, d in pairs(drops) do
        if owner ~= nil and d.owner == owner then
            mine = mine + 1
        end
    end
    if mine >= (C.maxDropsPerPlayer or 10) then
        return nil, "you have dropped too much already; pick some up first"
    end
    -- A burst of new drops is fine; a steady stream of them is not.
    if not lib.throttle("asx:inventory:newdrop", src, C.newDropBurst or 5, C.newDropPerSecond or 0.5) then
        return nil, "slow down"
    end
    local x, y, z = GetPlayerCoords(src)
    if not tonumber(x) then
        return nil, "try again"
    end
    dropSeq = dropSeq + 1
    local id = ("drop:%d-%d"):format(dropRun, dropSeq)
    local ok, err = registerContainer(id, "drop", "Ground", C.dropSlots, C.dropWeight)
    if not ok then
        return nil, err
    end
    local bucket = GetPlayerRoutingBucket(src)
    local okProp, prop = pcall(SpawnWorldProp, "prop_am_box_cardboard_01a", x, y, z - 0.9, 0.0, { frozen = true, persist = false, routing_bucket = bucket })
    drops[id] = { owner = owner, x = x, y = y, z = z, bucket = bucket, expires = os.time() + C.dropLifetimeSeconds, prop = okProp and tonumber(prop) or nil }
    return id
end

--- Deletes a drop and what is in it. Runs under the drop's lock.
local function removeDrop(id)
    local d = drops[id]
    local ok = MySQL.transaction.await({
        { query = "DELETE FROM asx_inventory WHERE inv_id = ?", values = { id } },
        { query = "DELETE FROM asx_stashes WHERE inv_id = ?", values = { id } },
    })
    if not ok then
        return false
    end
    drops[id], containers[id] = nil, nil
    if d and d.prop then
        pcall(DeleteWorldProp, d.prop)
    end
    for src, openId in pairs(openFor) do
        if openId == id then
            openFor[src] = nil
            TriggerClientEvent("asx:inventory:update", src, emptyGround())
        end
    end
    return true
end

--- A container opened at a place stays open only while the player is there.
local function placeStillOpen(src, id)
    local p = placeOf[src]
    if p == nil or p.id ~= id then
        return true
    end
    local x, y, z = GetPlayerCoords(src)
    local reach = p.reach + 1.5
    if tonumber(x) and (p.x - x) ^ 2 + (p.y - y) ^ 2 + (p.z - z) ^ 2 <= reach * reach then
        return true
    end
    openFor[src], placeOf[src] = nil, nil
    return false
end

--- A drop stays open only while the player stands at it.
local function dropStillOpen(src, id)
    local d = drops[id]
    if d == nil then
        return not (type(id) == "string" and id:find("^drop:"))
    end
    local x, y, z = GetPlayerCoords(src)
    local reach = ASXInventoryConfig.dropReach + 1.5
    if tonumber(x) and GetPlayerRoutingBucket(src) == d.bucket and (d.x - x) ^ 2 + (d.y - y) ^ 2 + (d.z - z) ^ 2 <= reach * reach then
        return true
    end
    openFor[src] = nil
    return false
end

-- Removes empty and expired drops. Leftovers from the last run are cleared first.
CreateThread(function()
    MySQL.transaction.await({
        { query = "DELETE FROM asx_inventory WHERE inv_id IN (SELECT inv_id FROM asx_stashes WHERE kind = 'drop')", values = {} },
        { query = "DELETE FROM asx_stashes WHERE kind = 'drop'", values = {} },
    })
    while true do
        Wait(5000)
        local now = os.time()
        for id, d in pairs(drops) do
            local c = containers[id]
            if c == nil or next(c.slots) == nil or now >= d.expires then
                withLocks({ id }, function()
                    return removeDrop(id)
                end)
            end
        end
    end
end)

--- Containers this player may touch right now.
local function allowed(src, id)
    if id == nil then
        return false
    end
    return id == pocketsOf(src) or (openFor[src] == id and trunkStillOpen(src, id)
        and searchStillOpen(src, id) and dropStillOpen(src, id) and placeStillOpen(src, id))
end

--- The player's pockets, plus whatever is open: a container the server opened, otherwise the
--- ground at their feet (a drop there, or empty ground to drop things on).
lib.callback.register("asx:inventory:get", function(src)
    local id = pocketsOf(src)
    local c = id and load(id) or nil
    if c == nil then
        return nil
    end
    local open = openFor[src]
    if open ~= nil and open ~= GROUND and containers[open] and allowed(src, open) then
        return { player = snapshot(c), other = snapshot(containers[open]) }
    end
    local drop = nearestDrop(src)
    if drop and containers[drop] then
        openFor[src] = drop
        return { player = snapshot(c), other = snapshot(containers[drop]) }
    end
    openFor[src] = GROUND
    return { player = snapshot(c), other = emptyGround() }
end)

--- Moves count items from one slot to another, within or between allowed containers. Swaps when
--- the target holds a different item, merges into the same item up to its stack size.
lib.callback.register("asx:inventory:move", function(src, fromId, fromSlot, toId, toSlot, n)
    if not lib.throttle("asx:inventory:move", src, 10, 8) then
        return { ok = false, error = "slow down" }
    end
    fromSlot, toSlot = validCount(fromSlot, 200), validCount(toSlot, 200)
    -- The first item put on empty ground makes the drop (or joins one made meanwhile).
    if toId == GROUND and openFor[src] == GROUND and fromId ~= GROUND then
        local drop, err = nearestDrop(src), nil
        if drop == nil then
            drop, err = createDrop(src)
            if drop == nil then
                return { ok = false, error = err }
            end
        end
        openFor[src], toId = drop, drop
    end
    if not allowed(src, fromId) or not allowed(src, toId) or fromSlot == nil or toSlot == nil then
        return { ok = false, error = "not allowed" }
    end
    for _, id in ipairs({ fromId, toId }) do
        if drops[id] then
            drops[id].expires = os.time() + ASXInventoryConfig.dropLifetimeSeconds
        end
    end
    if fromId == toId and fromSlot == toSlot then
        return { ok = true }
    end
    return result(withLocks({ fromId, toId }, function()
        local a, b = load(fromId), load(toId)
        if a == nil or b == nil or fromSlot > a.maxSlots or toSlot > b.maxSlots then
            return false, "no such slot"
        end
        local same = a == b
        local planA = {}
        local planB = same and planA or {}
        local src_ = current(a, planA, fromSlot)
        if src_ == nil then
            return false, "that slot is empty"
        end
        local amount = src_.count
        if n ~= nil then
            amount = validCount(n, src_.count)
            if amount == nil then
                return false, "invalid amount"
            end
        end
        local dst = current(b, planB, toSlot)
        local def = ASXItems[src_.item] or { stack = 1 }
        if dst == nil then
            planB[toSlot] = { item = src_.item, count = amount, metadata = src_.metadata }
            planA[fromSlot] = src_.count > amount and { item = src_.item, count = src_.count - amount, metadata = src_.metadata } or false
        elseif dst.item == src_.item and def.stack > 1 and (joinMeta(src_.item, dst.metadata, src_.metadata)) then
            local take = math.min(amount, def.stack - dst.count)
            if take < 1 then
                return false, "that stack is full"
            end
            local _, joined = joinMeta(src_.item, dst.metadata, src_.metadata)
            planB[toSlot] = { item = dst.item, count = dst.count + take, metadata = joined }
            planA[fromSlot] = src_.count > take and { item = src_.item, count = src_.count - take, metadata = src_.metadata } or false
        else
            if amount < src_.count then
                return false, "pick an empty slot to split"
            end
            planB[toSlot] = src_
            planA[fromSlot] = dst
        end
        if planWeight(b, planB) > b.maxWeight or (not same and planWeight(a, planA) > a.maxWeight) then
            return false, "too heavy"
        end
        local list = { { c = a, plan = planA } }
        if not same then
            list[2] = { c = b, plan = planB }
        end
        return commit(list)
    end))
end)

-- Props set down from the pockets ------------------------------------------------------------------
-- Using an item with `place` takes it from the pockets and stands its prop in front of the player.
-- Its owner picks it up again from next to it. Placed props are kept in asx_placed and come back
-- after a restart.

local placed = {} -- [id] = { owner, item, metadata, x, y, z, heading, bucket, prop }
local placedSeq = 0

local function placedCount(owner)
    local all, mine = 0, 0
    for _, p in pairs(placed) do
        all = all + 1
        if p.owner == owner then
            mine = mine + 1
        end
    end
    return all, mine
end

local function standProp(p)
    local def = ASXItems[p.item]
    local ok, prop = pcall(SpawnWorldProp, def and def.place or "prop_am_box_cardboard_01a", p.x, p.y, p.z, p.heading, { frozen = true, persist = false, routing_bucket = p.bucket })
    p.prop = ok and tonumber(prop) or nil
    if not ok then
        log("could not place " .. tostring(p.item) .. ": " .. tostring(prop))
    end
end

--- Takes one placeable item from slot and stands it in front of the player. Runs under the lock.
local function placeFrom(src, c, slot, s, def)
    local C = ASXInventoryConfig.place
    local owner = c.id:match("^player:(.+)$")
    local all, mine = placedCount(owner)
    if mine >= C.perCharacter then
        return false, ("you already have %d things set down; pick one up first"):format(mine)
    end
    if all >= C.max then
        return false, "too many things are set down on this server"
    end
    if IsPlayerInVehicle(src) == true then
        return false, "get out of the vehicle first"
    end
    local x, y, z = GetPlayerCoords(src)
    if not tonumber(x) then
        return false, "try again"
    end
    local h = tonumber(GetPlayerHeading(src)) or 0.0
    placedSeq = placedSeq + 1
    local p = {
        id = ("%d-%d"):format(os.time(), placedSeq), owner = owner, item = s.item, metadata = s.metadata,
        x = x - math.sin(h) * C.ahead, y = y + math.cos(h) * C.ahead, z = z - 0.9, heading = h,
        bucket = tonumber(GetPlayerRoutingBucket(src)) or 0,
    }
    local meta = encodeMeta(p.metadata)
    local plan = { [slot] = s.count > 1 and { item = s.item, count = s.count - 1, metadata = s.metadata } or false }
    local ok, err = commit({ { c = c, plan = plan } }, { {
        query = ("INSERT INTO asx_placed (id, citizenid, item, metadata, x, y, z, heading, bucket, created_at) VALUES (?, ?, ?, %s, ?, ?, ?, ?, ?, ?)"):format(meta and "?" or "NULL"),
        values = meta and { p.id, owner, p.item, meta, p.x, p.y, p.z, p.heading, p.bucket, os.time() }
            or { p.id, owner, p.item, p.x, p.y, p.z, p.heading, p.bucket, os.time() },
    } })
    if not ok then
        return false, err
    end
    placed[p.id] = p
    standProp(p)
    lib.notify(("%s set down. Press G next to it to pick it up."):format(def.label), src)
    return true
end

--- The closest prop this player set down, within reach and in their world.
local function nearestPlaced(src, owner)
    local x, y, z = GetPlayerCoords(src)
    if not tonumber(x) then
        return nil
    end
    local bucket = tonumber(GetPlayerRoutingBucket(src)) or 0
    local best, bestD = nil, (ASXInventoryConfig.place.reach + 0.9) ^ 2
    for id, p in pairs(placed) do
        local d = (p.x - x) ^ 2 + (p.y - y) ^ 2 + (p.z - z) ^ 2
        if p.owner == owner and p.bucket == bucket and d <= bestD then
            best, bestD = id, d
        end
    end
    return best
end

lib.callback.register("asx:inventory:pickup", function(src)
    if not lib.throttle("asx:inventory:pickup", src, 3, 2) then
        return { ok = false, error = "slow down" }
    end
    local id = pocketsOf(src)
    if id == nil then
        return { ok = false, error = "no character loaded" }
    end
    local pid = nearestPlaced(src, id:match("^player:(.+)$"))
    if pid == nil then
        return { ok = false, error = "nothing of yours to pick up here" }
    end
    return result(withLocks({ id, "placed:" .. pid }, function()
        local p, c = placed[pid], load(id)
        if p == nil or c == nil then
            return false, "nothing of yours to pick up here"
        end
        local plan = {}
        local ok, err = planAdd(c, plan, p.item, 1, p.metadata)
        if not ok then
            return false, err
        end
        ok, err = commit({ { c = c, plan = plan } }, { { query = "DELETE FROM asx_placed WHERE id = ?", values = { pid } } })
        if not ok then
            return false, err
        end
        placed[pid] = nil
        if p.prop then
            pcall(DeleteWorldProp, p.prop)
        end
        return true, ASXItems[p.item] and ASXItems[p.item].label or p.item
    end))
end)

-- Props set down before a restart stand again.
CreateThread(function()
    for _, r in ipairs(MySQL.query.await("SELECT id, citizenid, item, metadata, x, y, z, heading, bucket FROM asx_placed", {}) or {}) do
        if ASXItems[r.item] and ASXItems[r.item].place then
            local meta = r.metadata and ASXJson.decode(r.metadata) or nil
            local p = {
                id = r.id, owner = r.citizenid, item = r.item, metadata = type(meta) == "table" and meta or nil,
                x = tonumber(r.x), y = tonumber(r.y), z = tonumber(r.z), heading = tonumber(r.heading) or 0.0,
                bucket = math.tointeger(tonumber(r.bucket)) or 0,
            }
            placed[p.id] = p
            standProp(p)
        end
    end
end)

exports("GetPlaced", function(citizenid)
    local out = {}
    for _, p in pairs(placed) do
        if citizenid == nil or p.owner == citizenid then
            out[#out + 1] = { id = p.id, owner = p.owner, item = p.item, x = p.x, y = p.y, z = p.z, heading = p.heading, bucket = p.bucket, prop = p.prop }
        end
    end
    table.sort(out, function(a, b)
        return a.id < b.id
    end)
    return out
end)

lib.callback.register("asx:inventory:use", function(src, slot)
    if not lib.throttle("asx:inventory:use", src, 4, 2) then
        return { ok = false, error = "slow down" }
    end
    local id = pocketsOf(src)
    slot = validCount(slot, 200)
    if id == nil or slot == nil then
        return { ok = false, error = "not allowed" }
    end
    return result(withLocks({ id }, function()
        local c = load(id)
        local s = c and c.slots[slot]
        if s == nil then
            return false, "that slot is empty"
        end
        local def = ASXItems[s.item] or {}
        if def.place then
            return placeFrom(src, c, slot, s, def)
        end
        if ASX.core("IsItemUsable", s.item) ~= true then
            return false, "you cannot use that"
        end
        -- Food that has gone off is thrown away, not eaten.
        local off = spoiled(s)
        if def.consume or off then
            local plan = { [slot] = s.count > 1 and { item = s.item, count = s.count - 1, metadata = s.metadata } or false }
            local ok, err = commit({ { c = c, plan = plan } })
            if not ok then
                return false, err
            end
        end
        if off then
            lib.notify(("The %s has gone off. You throw it away."):format((def.label or s.item):lower()), src)
            return true, "spoiled"
        end
        ASX.core("UseItem", src, s.item, { slot = slot, metadata = s.metadata })
        return true
    end))
end)

lib.callback.register("asx:inventory:close", function(src)
    openFor[src] = nil
    return { ok = true }
end)

local knownTrunks = {}

--- Opens the trunk of the closest spawned owned vehicle within reach, when it is unlocked, or
--- the glovebox of the car the player sits in.
--- asx-vehicles is optional: without it there are no owned cars and no trunks.
lib.callback.register("asx:inventory:trunk", function(src)
    if not lib.throttle("asx:inventory:trunk", src, 3, 2) then
        return { ok = false, error = "slow down" }
    end
    if pocketsOf(src) == nil then
        return { ok = false, error = "no character loaded" }
    end
    local inCar = IsPlayerInVehicle(src) == true
    local T = inCar and ASXInventoryConfig.glovebox or ASXInventoryConfig.trunk
    -- The glovebox belongs to the car the player really sits in, not to whatever is closest.
    local seatNetId
    if inCar and type(GetPlayerVehicle) == "function" then
        local vehNet = GetPlayerVehicle(src) -- (net id, seat): only the first value
        seatNetId = tonumber(vehNet)
    end
    if inCar and (seatNetId == nil or seatNetId <= 0) then
        return { ok = false, error = "no vehicle close enough" }
    end
    local found, car = pcall(function()
        if inCar then
            return exports["asx-vehicles"]:SpawnedByNetId(seatNetId)
        end
        return exports["asx-vehicles"]:NearestSpawned(src, T.reach)
    end)
    if not found or type(car) ~= "table" or type(car.plate) ~= "string" then
        return { ok = false, error = "no vehicle close enough" }
    end
    -- From inside, the glovebox opens whatever the doors say; the trunk needs the car unlocked.
    if car.locked and not inCar then
        return { ok = false, error = "that vehicle is locked" }
    end
    local kind = inCar and "glovebox" or "trunk"
    local id = kind .. ":" .. car.plate
    -- One database insert per trunk per server run keeps this request short.
    if not knownTrunks[id] then
        local ok, err = registerContainer(id, kind, (inCar and "Glovebox " or "Trunk ") .. car.plate, T.slots, T.weight)
        if not ok then
            return { ok = false, error = err or "the trunk could not be opened" }
        end
        knownTrunks[id] = true
    end
    return result(openContainer(src, id))
end)

-- Food and drink: using one eats or drinks it (the slot already lost one).
local FOOD = {
    bread = "You eat the bread.", sandwich = "You eat the sandwich.", water = "You drink the water.", coffee = "You drink the coffee.",
    burger = "You eat the burger.", hotdog = "You eat the hot dog.", pizza_slice = "You eat the pizza.", donut = "You eat the donut.",
    ice_cream = "You eat the ice cream.", soda = "You drink the soda.",
}
for item, text in pairs(FOOD) do
    ASX.RegisterUsableItem(item, function(src)
        lib.notify(text, src)
        -- hunger/thirst on the item definition refill the character, capped at 100.
        local def = ASXItems[item]
        for _, need in ipairs({ "hunger", "thirst" }) do
            local cur = ASX.core("GetMetadata", src, need)
            if def[need] and type(cur) == "number" then
                ASX.core("SetMetadata", src, need, math.min(100, cur + def[need]))
            end
        end
    end)
end

-- Lifecycle --------------------------------------------------------------------------------------

AddEventHandler("asx:playerLoaded", function(src)
    local id = pocketsOf(src)
    local c = id and load(id) or nil
    if c then
        TriggerClientEvent("asx:inventory:update", src, snapshot(c))
        -- The platform keeps given weapons between sessions; this character gets only theirs.
        syncWeapons(src, c, true)
    end
end)

local function forget(src)
    src = tonumber(src) or 0
    openFor[src] = nil
    placeOf[src] = nil
    armed[src] = nil
end

AddEventHandler("asx:playerLogout", function(src)
    forget(src)
end)
AddEventHandler("playerDropped", function(playerId)
    forget(playerId or source)
end)

-- Pockets of characters nobody plays are dropped from memory every few minutes.
CreateThread(function()
    while true do
        Wait(300000)
        for id in pairs(containers) do
            local cid = id:match("^player:(.+)$")
            if cid and not locks[id] and ASX.GetPlayerFromCitizenId(cid) == nil then
                containers[id] = nil
            end
        end
    end
end)
