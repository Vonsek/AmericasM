-- Server-authoritative weight & slot inventory add-on.
-- Automatically persists into isolated SQLite WAL table `res_americasm_inventory_items` via
-- parameterized `DbExecute`/`DbQuery` when configured on the server VM, with clean
-- in-memory fallback for standalone tests.

local playerInventories = {} -- [ownerCtaId] = { [itemId] = count }
local activeCtaByPid = {}    -- [playerId] = ownerCtaId
local dbReady = false
-- [ownerCtaId] = { [itemId] = qty } lying in world drops. These items stay counted in the
-- owner's persisted row until someone picks them up, so a resource restart or crash returns
-- them to the owner instead of destroying them.
local dropEscrow = {}

local function escrowOf(ownerCtaId, itemId)
    local e = dropEscrow[ownerCtaId]
    return (e ~= nil and e[itemId]) or 0
end

local function adjustEscrow(ownerCtaId, itemId, delta)
    local e = dropEscrow[ownerCtaId] or {}
    local nextQty = (e[itemId] or 0) + delta
    if nextQty > 0 then
        e[itemId] = nextQty
    else
        e[itemId] = nil
    end
    dropEscrow[ownerCtaId] = (next(e) ~= nil) and e or nil
end

local function isFiniteNumber(n)
    return type(n) == "number" and n == n and n ~= math.huge and n ~= -math.huge
end

local function parsePlayerId(raw)
    local n = tonumber(raw)
    if not isFiniteNumber(n) then
        return nil
    end
    local pid = math.floor(n)
    if pid < 1 or pid > 65535 then
        return nil
    end
    return pid
end

local function parseQuantity(raw)
    local n = tonumber(raw)
    if not isFiniteNumber(n) then
        return nil
    end
    if math.floor(n) ~= n then
        return nil
    end
    local qty = math.floor(n)
    if qty < InventoryConfig.minQty or qty > InventoryConfig.maxQty then
        return nil
    end
    return qty
end

local function resolvePlayerIdentity(rawPlayerId)
    local pid = parsePlayerId(rawPlayerId)
    if pid == nil then
        return nil, nil
    end
    if type(GetPlayerIdentifier) ~= "function" then
        return nil, nil
    end
    local ctaId = GetPlayerIdentifier(pid)
    if type(ctaId) ~= "string" or ctaId == "" then
        return nil, nil
    end
    activeCtaByPid[pid] = ctaId
    return pid, ctaId
end

local function initInventoryDb()
    if type(DbExecute) ~= "function" or type(DbQuery) ~= "function" then
        dbReady = false
        return false
    end
    local ok = pcall(
        DbExecute,
        "CREATE TABLE IF NOT EXISTS res_americasm_inventory_items (owner_cta_id TEXT NOT NULL, item_id TEXT NOT NULL, qty INTEGER NOT NULL, PRIMARY KEY (owner_cta_id, item_id))",
        {}
    )
    dbReady = ok == true
    return dbReady
end

local function persistItemRow(ownerCtaId, itemId, qty)
    if not dbReady or type(ownerCtaId) ~= "string" or ownerCtaId == "" then
        return true
    end
    qty = qty + escrowOf(ownerCtaId, itemId)
    local ok, res
    if qty <= 0 then
        ok, res = pcall(
            DbExecute,
            "DELETE FROM res_americasm_inventory_items WHERE owner_cta_id = ? AND item_id = ?",
            { ownerCtaId, itemId }
        )
    else
        ok, res = pcall(
            DbExecute,
            "INSERT OR REPLACE INTO res_americasm_inventory_items (owner_cta_id, item_id, qty) VALUES (?, ?, ?)",
            { ownerCtaId, itemId, qty }
        )
    end
    return ok == true and res ~= false
end

local function loadInventoryFromDb(ownerCtaId)
    local inv = {}
    if not dbReady or type(ownerCtaId) ~= "string" or ownerCtaId == "" then
        return inv
    end
    local ok, rows = pcall(
        DbQuery,
        "SELECT item_id, qty FROM res_americasm_inventory_items WHERE owner_cta_id = ?",
        { ownerCtaId }
    )
    if ok and type(rows) == "table" then
        for _, row in ipairs(rows) do
            if type(row) == "table" then
                local itemId = NormalizeInventoryItemId(row.item_id)
                local qty = parseQuantity(row.qty)
                if itemId ~= nil and qty ~= nil then
                    -- The persisted row still counts this owner's items lying in world drops.
                    qty = qty - escrowOf(ownerCtaId, itemId)
                    if qty > 0 then
                        inv[itemId] = qty
                    end
                end
            end
        end
    end
    return inv
end

local function hasAdminPermission(src, perm)
    if src == 0 then
        return true
    end
    local pid = parsePlayerId(src)
    if pid == nil then
        return false
    end
    if lib.isAllowed(pid, perm) then
        return true
    end
    return false
end

local function ensureInventory(playerId)
    local pid, ctaId = resolvePlayerIdentity(playerId)
    if pid == nil or ctaId == nil then
        return nil, nil, nil
    end
    if playerInventories[ctaId] == nil then
        playerInventories[ctaId] = loadInventoryFromDb(ctaId)
    end
    return playerInventories[ctaId], pid, ctaId
end

local function computeInventoryStats(inv)
    local slots = 0
    local totalWeight = 0
    for itemId, count in pairs(inv) do
        if count > 0 then
            local def = InventoryConfig.items[itemId]
            if def ~= nil then
                slots = slots + 1
                totalWeight = totalWeight + (def.weightGrams * count)
            end
        end
    end
    return slots, totalWeight
end

local function syncInventoryState(pid)
    local inv = ensureInventory(pid)
    if inv == nil then
        return
    end
    local slots, weightGrams = computeInventoryStats(inv)
    local bag = "player:" .. tostring(pid)
    SetStateBag(
        bag,
        "inventory:summary",
        string.format(
            '{"slots":%d,"maxSlots":%d,"weightGrams":%d,"maxWeightGrams":%d}',
            slots,
            InventoryConfig.maxSlots,
            weightGrams,
            InventoryConfig.maxWeightGrams
        ),
        true
    )
    local snapshot = {}
    for itemId, count in pairs(inv) do
        if count > 0 then
            snapshot[itemId] = count
        end
    end
    TriggerClientEvent("cta:inventory:updated", pid, {
        items = snapshot,
        slots = slots,
        maxSlots = InventoryConfig.maxSlots,
        weightGrams = weightGrams,
        maxWeightGrams = InventoryConfig.maxWeightGrams,
    })
end

local function addItem(playerId, rawItemId, rawQty)
    local inv, pid, ctaId = ensureInventory(playerId)
    local itemId = NormalizeInventoryItemId(rawItemId)
    local qty = parseQuantity(rawQty)
    if inv == nil or pid == nil or ctaId == nil then
        return false, "player identity unavailable"
    end
    if itemId == nil or qty == nil then
        return false, "invalid item id or quantity (must be integer 1..100000)"
    end
    local def = InventoryConfig.items[itemId]
    local cur = inv[itemId] or 0
    local nextCount = cur + qty
    if not isFiniteNumber(nextCount) or nextCount > InventoryConfig.maxQty then
        return false, "quantity exceeds maximum inventory cap"
    end
    if def.maxStack and nextCount > def.maxStack then
        return false, "exceeds max stack size (" .. tostring(def.maxStack) .. ") for " .. def.label
    end
    local slots, curWeight = computeInventoryStats(inv)
    if cur == 0 and slots >= InventoryConfig.maxSlots then
        return false, "inventory slot limit reached"
    end
    local addWeight = def.weightGrams * qty
    if not isFiniteNumber(addWeight) or (curWeight + addWeight) > InventoryConfig.maxWeightGrams then
        return false, "inventory weight capacity exceeded"
    end
    if not persistItemRow(ctaId, itemId, nextCount) then
        return false, "inventory database write failed"
    end
    inv[itemId] = nextCount
    syncInventoryState(pid)
    return true, nextCount
end

local function removeItem(playerId, rawItemId, rawQty)
    local inv, pid, ctaId = ensureInventory(playerId)
    local itemId = NormalizeInventoryItemId(rawItemId)
    local qty = parseQuantity(rawQty)
    if inv == nil or pid == nil or ctaId == nil then
        return false, "player identity unavailable"
    end
    if itemId == nil or qty == nil then
        return false, "invalid item id or quantity"
    end
    local cur = inv[itemId] or 0
    if cur < qty then
        return false, "insufficient item quantity"
    end
    local remaining = cur - qty
    if remaining <= 0 then
        remaining = 0
    end
    if not persistItemRow(ctaId, itemId, remaining) then
        return false, "inventory database write failed"
    end
    if remaining <= 0 then
        inv[itemId] = nil
    else
        inv[itemId] = remaining
    end
    syncInventoryState(pid)
    return true, remaining
end

local function hasItem(playerId, rawItemId, rawMinQty)
    local inv = ensureInventory(playerId)
    local itemId = NormalizeInventoryItemId(rawItemId)
    local minQty = parseQuantity(rawMinQty or 1)
    if inv == nil or itemId == nil or minQty == nil then
        return false
    end
    return (inv[itemId] or 0) >= minQty
end

local function getInventory(playerId)
    local inv = ensureInventory(playerId)
    if inv == nil then
        return nil
    end
    local slots, weightGrams = computeInventoryStats(inv)
    local itemsCopy = {}
    for itemId, count in pairs(inv) do
        if count > 0 then
            itemsCopy[itemId] = count
        end
    end
    return {
        items = itemsCopy,
        slots = slots,
        maxSlots = InventoryConfig.maxSlots,
        weightGrams = weightGrams,
        maxWeightGrams = InventoryConfig.maxWeightGrams,
    }
end

local function transferItem(fromPlayerId, toPlayerId, rawItemId, rawQty)
    local fromPid, fromCtaId = resolvePlayerIdentity(fromPlayerId)
    local toPid, toCtaId = resolvePlayerIdentity(toPlayerId)
    local itemId = NormalizeInventoryItemId(rawItemId)
    local qty = parseQuantity(rawQty)
    if fromPid == nil or toPid == nil or fromCtaId == nil or toCtaId == nil then
        return false, "player identity unavailable"
    end
    if fromPid == toPid or fromCtaId == toCtaId or itemId == nil or qty == nil then
        return false, "invalid transfer parameters"
    end
    if not hasItem(fromPid, itemId, qty) then
        return false, "sender lacks required item quantity"
    end
    local okAdd, errAdd = addItem(toPid, itemId, qty)
    if not okAdd then
        return false, errAdd
    end
    local okRem, errRem = removeItem(fromPid, itemId, qty)
    if not okRem then
        removeItem(toPid, itemId, qty)
        return false, errRem
    end
    return true, "transferred " .. tostring(qty) .. "x " .. itemId
end

-- /inv : displays player's current inventory slots, weight, and items.
RegisterCommand("inv", function(src, _args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    local snap = getInventory(pid)
    if snap == nil then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "[DENIED] Player identity unavailable.")
        return
    end
    local parts = {}
    for itemId, count in pairs(snap.items) do
        local def = InventoryConfig.items[itemId]
        local label = (def and def.label) or itemId
        parts[#parts + 1] = label .. " x" .. tostring(count)
    end
    table.sort(parts)
    local body = (#parts > 0) and table.concat(parts, ", ") or "(empty)"
    local msg = string.format(
        "Slots %d/%d | Weight %.1f/%.1f kg | %s",
        snap.slots,
        snap.maxSlots,
        snap.weightGrams / 1000.0,
        snap.maxWeightGrams / 1000.0,
        body
    )
    TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", msg)
end, false)

-- /use <item_id> : consumes one item that heals (water, food, bandage, first aid kit).
local function useItem(playerId, rawItemId)
    local pid = parsePlayerId(playerId)
    local itemId = NormalizeInventoryItemId(rawItemId)
    if pid == nil then
        return false, "invalid player id"
    end
    if itemId == nil then
        return false, "unknown item"
    end
    local def = InventoryConfig.items[itemId]
    local heal = def and tonumber(def.heal) or nil
    if heal == nil or not isFiniteNumber(heal) or heal <= 0 then
        return false, (def and def.label or itemId) .. " cannot be used"
    end
    if not hasItem(pid, itemId, 1) then
        return false, "you have no " .. def.label
    end
    if type(GetPlayerHealth) ~= "function" or type(SetPlayerHealth) ~= "function" then
        return false, "health service unavailable"
    end
    local hp = tonumber(GetPlayerHealth(pid))
    if hp == nil or not isFiniteNumber(hp) then
        return false, "health unavailable"
    end
    if hp <= 0 then
        return false, "you are down; wait for a revive or respawn"
    end
    local maxHp = tonumber(InventoryConfig.maxHealth) or 100
    if hp >= maxHp then
        return false, "you are already at full health"
    end
    -- Take the item first: a failed removal must never heal for free.
    local okRemove, remaining = removeItem(pid, itemId, 1)
    if not okRemove then
        return false, tostring(remaining)
    end
    local target = math.min(maxHp, hp + heal)
    if SetPlayerHealth(pid, target) == false then
        -- Give the item back when the heal did not go through.
        addItem(pid, itemId, 1)
        return false, "could not apply the heal; item returned"
    end
    TriggerEvent("cta:inventory:itemUsed", pid, itemId, target)
    return true, { itemId = itemId, label = def.label, health = target, remaining = remaining }
end

RegisterCommand("use", function(src, args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    if not lib.throttle("inventory:use", pid, 3, 1) then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "[DENIED] Slow down.")
        return
    end
    local itemId = args and args[1]
    if itemId == nil then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "Usage: /use <item_id> (water_bottle, harbor_burger, bandage, medkit)")
        return
    end
    local ok, res = useItem(pid, itemId)
    if ok then
        TriggerClientEvent(
            "cta:ui:chatMessage",
            pid,
            "Inventory",
            string.format("Used %s: health %d (left: %d).", res.label, math.floor(res.health + 0.5), res.remaining)
        )
    else
        TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "[DENIED] " .. tostring(res))
    end
end, false)

-- Admin /giveitem <player_id> <item_id> <qty>
RegisterCommand("giveitem", function(src, args)
    if not hasAdminPermission(src, "admin.inventory") then
        local pid = parsePlayerId(src)
        if pid ~= nil then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "[DENIED] Missing permission: admin.inventory")
        end
        return
    end
    local target = parsePlayerId(args and args[1])
    local itemId = args and args[2]
    local qty = parseQuantity(args and args[3])
    if target == nil or itemId == nil or qty == nil then
        local pid = parsePlayerId(src)
        if pid ~= nil then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "Usage: /giveitem <player_id> <item_id> <qty>")
        end
        return
    end
    local ok, res = addItem(target, itemId, qty)
    local pid = parsePlayerId(src)
    if pid ~= nil then
        TriggerClientEvent(
            "cta:ui:chatMessage",
            pid,
            "Inventory",
            ok and ("Gave " .. tostring(qty) .. "x " .. tostring(itemId) .. " to #" .. tostring(target) .. " (now " .. tostring(res) .. ").")
                or ("[ERROR] " .. tostring(res))
        )
    end
    if ok then
        TriggerClientEvent("cta:ui:chatMessage", target, "Inventory", "Received " .. tostring(qty) .. "x " .. tostring(itemId) .. ".")
    end
end, true)

local worldDrops = {} -- [dropId] = { id, itemId, label, qty, x, y, z, propNetId, createdAt }
local dropOwners = {} -- [dropId] = ownerCtaId (kept out of the drop table, which is broadcast to clients)
local dropBuckets = {} -- [dropId] = routing bucket the drop was created in (server-only)
local nextDropId = 1
local MAX_WORLD_DROPS = 64
local MAX_WORLD_DROPS_PER_PLAYER = 16
local DROP_PICKUP_RADIUS = 5.0

local function countWorldDrops()
    local n = 0
    for _ in pairs(worldDrops) do
        n = n + 1
    end
    return n
end

local function playerBucket(pid)
    if type(GetPlayerRoutingBucket) ~= "function" then
        return 0
    end
    local ok, bucket = pcall(GetPlayerRoutingBucket, pid)
    if ok and isFiniteNumber(bucket) then
        return math.floor(bucket)
    end
    return 0
end

-- Only players in the drop's routing bucket are told about it.
local function sendToBucket(bucket, eventName, payload)
    if type(GetPlayers) ~= "function" or type(GetPlayerRoutingBucket) ~= "function" then
        TriggerClientEvent(eventName, -1, payload)
        return
    end
    local okP, list = pcall(GetPlayers)
    if not okP or type(list) ~= "table" then
        return
    end
    for _, rawPid in ipairs(list) do
        local target = parsePlayerId(rawPid)
        if target ~= nil and playerBucket(target) == bucket then
            TriggerClientEvent(eventName, target, payload)
        end
    end
end

-- Deletes the prop and tells clients; the drop must already be out of the tables.
local function finalizeWorldDrop(drop)
    if drop.propNetId and drop.propNetId > 0 and type(DeleteWorldProp) == "function" then
        pcall(DeleteWorldProp, drop.propNetId)
    end
    TriggerClientEvent("cta:inventory:dropRemoved", -1, drop.id)
end

local function removeWorldDrop(dropId)
    local drop = worldDrops[dropId]
    if drop == nil then
        return false
    end
    worldDrops[dropId] = nil
    dropOwners[dropId] = nil
    dropBuckets[dropId] = nil
    finalizeWorldDrop(drop)
    return true
end

local function countDropsOwnedBy(ownerCtaId)
    local n = 0
    for _, owner in pairs(dropOwners) do
        if owner == ownerCtaId then
            n = n + 1
        end
    end
    return n
end

local function dropItemToWorld(playerId, rawItemId, rawQty)
    local pid = parsePlayerId(playerId)
    local itemId = NormalizeInventoryItemId(rawItemId)
    local qty = parseQuantity(rawQty)
    if pid == nil or itemId == nil or qty == nil then
        return false, "invalid player, item id, or quantity"
    end
    local px, py, pz
    if type(GetPlayerCoords) == "function" then
        px, py, pz = GetPlayerCoords(pid)
    end
    if not (isFiniteNumber(px) and isFiniteNumber(py) and isFiniteNumber(pz)) then
        return false, "player coordinates unavailable"
    end
    -- Load the cached inventory before the escrow changes (loadInventoryFromDb subtracts escrow).
    local inv, _, ownerCtaId = ensureInventory(pid)
    if inv == nil or ownerCtaId == nil then
        return false, "player identity unavailable"
    end
    -- Refuse instead of evicting: eviction destroyed another player's items.
    if countWorldDrops() >= MAX_WORLD_DROPS then
        return false, "too many dropped items in the world; pick some up first"
    end
    if countDropsOwnedBy(ownerCtaId) >= MAX_WORLD_DROPS_PER_PLAYER then
        return false, "you have too many dropped items in the world"
    end
    adjustEscrow(ownerCtaId, itemId, qty)
    local okRem, remOrErr = removeItem(pid, itemId, qty)
    if not okRem then
        adjustEscrow(ownerCtaId, itemId, -qty)
        return false, remOrErr
    end
    local dropId = nextDropId
    nextDropId = nextDropId + 1
    local def = InventoryConfig.items[itemId]
    local label = (def and def.label) or itemId
    local propNetId = nil
    local bucket = playerBucket(pid)
    if type(SpawnWorldProp) == "function" then
        local metaJson = string.format(
            '{"dropId":%d,"itemId":"%s","qty":%d}',
            dropId,
            InventoryEscapeJson(itemId),
            qty
        )
        local okProp, netId = pcall(SpawnWorldProp, "prop_cs_box_clothes", px, py, pz - 0.5, 0.0, {
            frozen = true,
            persist = false,
            routing_bucket = bucket,
            meta_json = metaJson,
        })
        if okProp and type(netId) == "number" and netId > 0 then
            propNetId = netId
        end
    end
    local drop = {
        id = dropId,
        itemId = itemId,
        label = label,
        qty = qty,
        x = px,
        y = py,
        z = pz,
        propNetId = propNetId,
        createdAt = os.time(),
    }
    worldDrops[dropId] = drop
    dropOwners[dropId] = ownerCtaId
    dropBuckets[dropId] = bucket
    sendToBucket(bucket, "cta:inventory:dropSpawned", drop)
    return true, { remaining = remOrErr, dropId = dropId, propNetId = propNetId }
end

local function pickupWorldDrop(playerId, rawDropId)
    local pid = parsePlayerId(playerId)
    local dropId = tonumber(rawDropId)
    if pid == nil or not isFiniteNumber(dropId) or math.floor(dropId) ~= dropId then
        return false, "invalid player or drop id"
    end
    local drop = worldDrops[math.floor(dropId)]
    if drop == nil then
        return false, "pickup no longer exists"
    end
    if type(GetPlayerCoords) ~= "function" then
        return false, "player coordinates unavailable"
    end
    local px, py, pz = GetPlayerCoords(pid)
    if not (isFiniteNumber(px) and isFiniteNumber(py) and isFiniteNumber(pz)) then
        return false, "player coordinates unavailable"
    end
    if (dropBuckets[drop.id] or 0) ~= playerBucket(pid) then
        return false, "pickup no longer exists"
    end
    local dx, dy, dz = px - drop.x, py - drop.y, pz - drop.z
    local dist = math.sqrt(dx * dx + dy * dy + dz * dz)
    if not isFiniteNumber(dist) or dist > DROP_PICKUP_RADIUS then
        return false, "too far from dropped item"
    end
    -- Load the picker's cache, then read the owner's live count, before the escrow changes
    -- (loadInventoryFromDb subtracts escrow).
    ensureInventory(pid)
    local pickerCtaId = activeCtaByPid[pid]
    local ownerCtaId = dropOwners[drop.id]
    local bucket = dropBuckets[drop.id]
    local ownerInv = nil
    if ownerCtaId ~= nil then
        ownerInv = playerInventories[ownerCtaId] or loadInventoryFromDb(ownerCtaId)
    end
    -- Write order: (1) take the drop out of the world and release the owner's escrow, checking
    -- the owner's row write; (2) only then credit the picker; (3) put everything back if the
    -- credit fails. A failure or crash can therefore never leave the item in two inventories.
    worldDrops[drop.id] = nil
    dropOwners[drop.id] = nil
    dropBuckets[drop.id] = nil
    local function restoreDrop()
        worldDrops[drop.id] = drop
        dropOwners[drop.id] = ownerCtaId
        dropBuckets[drop.id] = bucket
    end
    -- Someone else picks it up: the owner's row loses the released escrow. (The owner picking
    -- up their own drop is covered by the picker's single credit write below.)
    local rewriteOwnerRow = ownerCtaId ~= nil and ownerCtaId ~= pickerCtaId
    if ownerCtaId ~= nil then
        adjustEscrow(ownerCtaId, drop.itemId, -drop.qty)
        if rewriteOwnerRow and not persistItemRow(ownerCtaId, drop.itemId, ownerInv[drop.itemId] or 0) then
            adjustEscrow(ownerCtaId, drop.itemId, drop.qty)
            restoreDrop()
            return false, "inventory database write failed"
        end
    end
    local okAdd, addOrErr = addItem(pid, drop.itemId, drop.qty)
    if not okAdd then
        if ownerCtaId ~= nil then
            adjustEscrow(ownerCtaId, drop.itemId, drop.qty)
            if rewriteOwnerRow then
                persistItemRow(ownerCtaId, drop.itemId, ownerInv[drop.itemId] or 0)
            end
        end
        restoreDrop()
        return false, addOrErr
    end
    finalizeWorldDrop(drop)
    return true, { itemId = drop.itemId, qty = drop.qty, count = addOrErr }
end

-- /dropitem <item_id> <qty>
RegisterCommand("dropitem", function(src, args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    if not lib.throttle("inventory:drop", pid, 5, 1) then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "[DENIED] Slow down.")
        return
    end
    local itemId = args and args[1]
    local qty = parseQuantity(args and args[2])
    if itemId == nil or qty == nil then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "Usage: /dropitem <item_id> <qty>")
        return
    end
    local ok, res = dropItemToWorld(pid, itemId, qty)
    if ok then
        TriggerClientEvent(
            "cta:ui:chatMessage",
            pid,
            "Inventory",
            "Dropped " .. tostring(qty) .. "x " .. tostring(itemId) .. " (remaining: " .. tostring(res.remaining) .. ")."
        )
    else
        TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "[DENIED] " .. tostring(res))
    end
end, false)

RegisterNetEvent("cta:inventory:drop", function(itemId, qty)
    local pid = parsePlayerId(source)
    if pid ~= nil and lib.throttle("inventory:drop", pid, 5, 1) then
        dropItemToWorld(pid, itemId, qty)
    end
end)

RegisterNetEvent("cta:inventory:pickup", function(dropId)
    local pid = parsePlayerId(source)
    if pid ~= nil and lib.throttle("inventory:pickup", pid, 5, 2) then
        local ok, res = pickupWorldDrop(pid, dropId)
        if ok then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "Picked up " .. tostring(res.qty) .. "x " .. tostring(res.itemId) .. ".")
        else
            TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "[DENIED] " .. tostring(res))
        end
    end
end)

AddEventHandler("onResourceStop", function(resName)
    if resName == "americasm-inventory" then
        local ids = {}
        for id in pairs(worldDrops) do
            ids[#ids + 1] = id
        end
        for i = 1, #ids do
            removeWorldDrop(ids[i])
        end
    end
end)

AddEventHandler("playerDropped", function(playerId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid ~= nil then
        -- Evict memory cache only; SQLite WAL rows keyed by owner_cta_id persist across reconnects/restarts.
        local ctaId = activeCtaByPid[pid]
        if ctaId == nil and type(GetPlayerIdentifier) == "function" then
            ctaId = GetPlayerIdentifier(pid)
        end
        if type(ctaId) == "string" and ctaId ~= "" then
            playerInventories[ctaId] = nil
        end
        activeCtaByPid[pid] = nil
    end
end)

exports("AddItem", function(src, itemId, qty)
    local ok, res = addItem(src, itemId, qty)
    return { ok = ok, count = ok and res or nil, error = (not ok) and res or nil }
end)

exports("RemoveItem", function(src, itemId, qty)
    local ok, res = removeItem(src, itemId, qty)
    return { ok = ok, count = ok and res or nil, error = (not ok) and res or nil }
end)

exports("GetInventory", function(src)
    return getInventory(src)
end)

exports("UseItem", function(src, itemId)
    local ok, res = useItem(src, itemId)
    return { ok = ok, health = ok and res.health or nil, remaining = ok and res.remaining or nil, error = (not ok) and res or nil }
end)

exports("HasItem", function(src, itemId, minQty)
    return hasItem(src, itemId, minQty)
end)

exports("TransferItem", function(fromSrc, toSrc, itemId, qty)
    local ok, msg = transferItem(fromSrc, toSrc, itemId, qty)
    return { ok = ok, message = msg }
end)

exports("DropItem", function(src, itemId, qty)
    local ok, res = dropItemToWorld(src, itemId, qty)
    return { ok = ok, dropId = ok and res.dropId or nil, remaining = ok and res.remaining or nil, error = (not ok) and res or nil }
end)

exports("PickupDrop", function(src, dropId)
    local ok, res = pickupWorldDrop(src, dropId)
    return { ok = ok, result = ok and res or nil, error = (not ok) and res or nil }
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-inventory" then
        local persisted = initInventoryDb()
        GlobalState.inventory_addon_enabled = InventoryConfig.enabled
        if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
            lib.callback.register("americasm:inventory:get", function(src)
                return getInventory(src)
            end)
        end
        print("americasm-inventory v2 ready (sqlite=" .. tostring(persisted) .. ", WorldProp drops, /inv, /giveitem, /dropitem)")
    end
end)
