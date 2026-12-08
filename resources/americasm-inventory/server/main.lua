-- Server-authoritative weight & slot inventory add-on.
-- Automatically persists into isolated SQLite WAL table `res_americasm_inventory_items` via
-- parameterized `DbExecute`/`DbQuery` when configured on the server VM, with clean
-- in-memory fallback for standalone tests.

local playerInventories = {} -- [ownerCtaId] = { [itemId] = count }
local activeCtaByPid = {}    -- [playerId] = ownerCtaId
local dbReady = false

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
        return
    end
    if qty <= 0 then
        pcall(
            DbExecute,
            "DELETE FROM res_americasm_inventory_items WHERE owner_cta_id = ? AND item_id = ?",
            { ownerCtaId, itemId }
        )
    else
        pcall(
            DbExecute,
            "INSERT OR REPLACE INTO res_americasm_inventory_items (owner_cta_id, item_id, qty) VALUES (?, ?, ?)",
            { ownerCtaId, itemId, qty }
        )
    end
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
                    inv[itemId] = qty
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
    if exports["americasm-permissions"] == nil then
        return false
    end
    local ok, allowed = pcall(function()
        return exports["americasm-permissions"]:IsAllowed(pid, perm)
    end)
    return ok and allowed == true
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
    inv[itemId] = nextCount
    persistItemRow(ctaId, itemId, nextCount)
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
        inv[itemId] = nil
        remaining = 0
    else
        inv[itemId] = remaining
    end
    persistItemRow(ctaId, itemId, remaining)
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

-- /dropitem <item_id> <qty>
RegisterCommand("dropitem", function(src, args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    local itemId = args and args[1]
    local qty = parseQuantity(args and args[2])
    if itemId == nil or qty == nil then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "Usage: /dropitem <item_id> <qty>")
        return
    end
    local ok, res = removeItem(pid, itemId, qty)
    if ok then
        TriggerClientEvent(
            "cta:ui:chatMessage",
            pid,
            "Inventory",
            "Dropped " .. tostring(qty) .. "x " .. tostring(itemId) .. " (remaining: " .. tostring(res) .. ")."
        )
    else
        TriggerClientEvent("cta:ui:chatMessage", pid, "Inventory", "[DENIED] " .. tostring(res))
    end
end, false)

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

exports("HasItem", function(src, itemId, minQty)
    return hasItem(src, itemId, minQty)
end)

exports("TransferItem", function(fromSrc, toSrc, itemId, qty)
    local ok, msg = transferItem(fromSrc, toSrc, itemId, qty)
    return { ok = ok, message = msg }
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-inventory" then
        local persisted = initInventoryDb()
        GlobalState.inventory_addon_enabled = InventoryConfig.enabled
        print("americasm-inventory ready (sqlite=" .. tostring(persisted) .. ", /inv, /giveitem, /dropitem)")
    end
end)
