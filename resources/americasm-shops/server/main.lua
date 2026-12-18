-- Server-authoritative Clothing, Barber, Convenience & Weapon Shop controller.
-- Enforces:
--   1. Server-side GetShopZones() 3D proximity verification (<= zone radius, max 15m).
--   2. RP-lock verification for Clothing & Barber edits (never allows ped_model/identity changes).
--   3. Authoritative economy debit (native RemovePlayerMoney or americasm-economy:RemoveMoney) with
--      refund rollback on inventory failure; NEVER trusts raw StateBag balance strings.

local MAX_PURCHASE_HISTORY = 256
local MAX_PURCHASE_QTY = 50
local purchaseHistory = {}
local purchaseHistoryHead = 0
local purchaseHistoryCount = 0

local INVENTORY_ITEM_MAP = {
    item_water = "water_bottle",
    item_burger = "harbor_burger",
    item_medkit = "medkit",
    item_repairkit = "repair_kit",
}

local function isFiniteNumber(n)
    return type(n) == "number" and n == n and n ~= math.huge and n ~= -math.huge
end

local function parsePlayerId(raw)
    local n = tonumber(raw)
    if not isFiniteNumber(n) or math.floor(n) ~= n then
        return nil
    end
    local pid = math.floor(n)
    if pid < 1 or pid > 65535 then
        return nil
    end
    return pid
end

local function parsePurchaseQty(rawQty)
    if rawQty == nil then
        return 1
    end
    local n = tonumber(rawQty)
    if not isFiniteNumber(n) or math.floor(n) ~= n then
        return nil
    end
    local qty = math.floor(n)
    if qty < 1 or qty > MAX_PURCHASE_QTY then
        return nil
    end
    return qty
end

local function isBridgeUnavailable(err)
    return type(err) == "string" and string.find(err, "economy bridge is not available", 1, true) ~= nil
end

local function getAllZones()
    local combined = {}
    local serverZones = GetShopZones()
    if type(serverZones) == "table" then
        for i = 1, #serverZones do
            combined[#combined + 1] = serverZones[i]
        end
    end
    for i = 1, #ShopsCatalog.extraZones do
        combined[#combined + 1] = ShopsCatalog.extraZones[i]
    end
    return combined
end

local function findNearbyShopForPlayer(playerId, requiredKind)
    local px, py, pz = GetPlayerCoords(playerId)
    if px == nil then
        return nil, "player coordinates unavailable"
    end
    local zones = getAllZones()
    local best = nil
    local bestDist = 1e9
    for i = 1, #zones do
        local z = zones[i]
        local zKind = string.lower(tostring(z.kind or ""))
        if requiredKind == nil or zKind == string.lower(requiredKind) then
            local d = Distance3D(px, py, pz, tonumber(z.x) or 0, tonumber(z.y) or 0, tonumber(z.z) or 0)
            local r = tonumber(z.radius) or 10.0
            if not isFiniteNumber(r) or r <= 0 or r > 15.0 then
                r = 10.0
            end
            if isFiniteNumber(d) and d <= r and d < bestDist then
                best = z
                bestDist = d
            end
        end
    end
    if best == nil then
        return nil, "outside verified shop zone"
    end
    return best, nil
end

local function isCharacterRpLocked(playerId)
    local bag = "player:" .. tostring(playerId)
    local appearance = GetStateBag(bag, "character:appearance")
    if type(appearance) == "string" and #appearance > 2 then
        return true
    end
    return GetStateBag(bag, "character:rp_locked") == true
end

local function debitAuthoritative(playerId, account, totalCost)
    if type(RemovePlayerMoney) == "function" then
        local ok, res = RemovePlayerMoney(playerId, account, totalCost)
        if ok then
            return true, res
        end
        if not isBridgeUnavailable(res) then
            return false, tostring(res)
        end
    end
    if exports["americasm-economy"] ~= nil then
        local okCall, res = pcall(function()
            return exports["americasm-economy"]:RemoveMoney(playerId, account, totalCost)
        end)
        if okCall and type(res) == "table" then
            if res.ok then
                return true, res.balance
            end
            return false, tostring(res.error or "insufficient funds")
        end
    end
    return false, "authoritative economy service unavailable"
end

-- Pays with cash first, then by card (bank) when the cash is short, like a real till.
-- Returns ok, remaining balance or error, and the account that paid.
local function debitAuthoritativeCash(playerId, totalCost)
    local ok, res = debitAuthoritative(playerId, "cash", totalCost)
    if ok then
        return true, res, "cash"
    end
    if res == "authoritative economy service unavailable" then
        return false, res, nil
    end
    local okBank, resBank = debitAuthoritative(playerId, "bank", totalCost)
    if okBank then
        return true, resBank, "bank"
    end
    return false, tostring(res), nil
end

local function playerCanAfford(playerId, totalCost)
    for _, account in ipairs({ "cash", "bank" }) do
        local cur = nil
        if type(GetPlayerMoney) == "function" then
            local value, err = GetPlayerMoney(playerId, account)
            if value ~= nil then
                cur = value
            elseif not isBridgeUnavailable(err) then
                cur = 0
            end
        end
        if cur == nil and exports["americasm-economy"] ~= nil then
            local okCall, value = pcall(function()
                return exports["americasm-economy"]:GetMoney(playerId, account)
            end)
            if okCall and type(value) == "number" then
                cur = value
            end
        end
        if type(cur) == "number" and cur >= totalCost then
            return true
        end
    end
    return false
end

local function refundAuthoritativeCash(playerId, totalCost, account)
    account = account or "cash"
    if type(AddPlayerMoney) == "function" then
        local ok, res = AddPlayerMoney(playerId, account, totalCost)
        if ok then
            return true, res
        end
        if not isBridgeUnavailable(res) then
            return false, tostring(res)
        end
    end
    if exports["americasm-economy"] ~= nil then
        local okCall, res = pcall(function()
            return exports["americasm-economy"]:AddMoney(playerId, account, totalCost)
        end)
        if okCall and type(res) == "table" and res.ok then
            return true, res.balance
        end
    end
    return false, "refund failed"
end

local function resolvePlayerCta(pid)
    if type(GetPlayerIdentifier) == "function" then
        local ok, id = pcall(GetPlayerIdentifier, pid)
        if ok and type(id) == "string" and id ~= "" then
            return id
        end
    end
    return "pid:" .. tostring(pid)
end

local pendingRefundsByKey = {} -- [ownerKey] = { txId, account, amount, itemId, reason }
local nextShopTxSeq = 0

local function pendingRefundKvpKey(ownerKey)
    return "shops_pending_refund:" .. tostring(ownerKey)
end

local function encodePendingRefund(entry)
    return table.concat({
        tostring(entry.txId),
        tostring(entry.account),
        tostring(math.floor(tonumber(entry.amount) or 0)),
        tostring(entry.itemId),
    }, "|")
end

local function decodePendingRefund(raw)
    if type(raw) ~= "string" or raw == "" then
        return nil
    end
    local txId, account, amtStr, itemId = string.match(raw, "^([^|]+)|([^|]+)|(%d+)|([^|]+)$")
    local amount = tonumber(amtStr)
    if not txId or not account or not amount or amount <= 0 or not itemId then
        return nil
    end
    return {
        txId = txId,
        account = account,
        amount = math.floor(amount),
        itemId = itemId,
    }
end

local function savePendingRefund(ownerKey, entry)
    pendingRefundsByKey[ownerKey] = entry
    if type(SetResourceKvp) == "function" then
        pcall(SetResourceKvp, pendingRefundKvpKey(ownerKey), encodePendingRefund(entry))
    end
end

local function loadPendingRefund(ownerKey)
    if pendingRefundsByKey[ownerKey] ~= nil then
        return pendingRefundsByKey[ownerKey]
    end
    if type(GetResourceKvpString) == "function" then
        local ok, raw = pcall(GetResourceKvpString, pendingRefundKvpKey(ownerKey))
        if ok and type(raw) == "string" and raw ~= "" then
            local decoded = decodePendingRefund(raw)
            if decoded ~= nil then
                pendingRefundsByKey[ownerKey] = decoded
                return decoded
            end
        end
    end
    return nil
end

local function clearPendingRefund(ownerKey)
    pendingRefundsByKey[ownerKey] = nil
    if type(DeleteResourceKvp) == "function" then
        pcall(DeleteResourceKvp, pendingRefundKvpKey(ownerKey))
    elseif type(SetResourceKvp) == "function" then
        pcall(SetResourceKvp, pendingRefundKvpKey(ownerKey), "")
    end
end

local function reconcilePendingRefund(pid)
    local ownerKey = resolvePlayerCta(pid)
    local entry = loadPendingRefund(ownerKey)
    if entry == nil then
        return true, "none"
    end
    local ok = refundAuthoritativeCash(pid, entry.amount, entry.account)
    if ok then
        clearPendingRefund(ownerKey)
        return true, "refunded"
    end
    return false, "refund_pending"
end

-- Styling (clothing/barber) purchases are correlated by orderId, owner identity, shop zone,
-- and exact appearance baseline/acknowledgement. Nothing is debited until the intended change
-- is acknowledged once; disconnect, timeout, or unrelated changes cancel without charging.
local STYLING_CONFIRM_TIMEOUT_MS = 15000
local STYLING_POLL_MS = 500
local pendingStyling = {} -- [playerId] = order
local nextStylingOrderSeq = 0

local function isStylingKind(kind)
    return kind == "clothing" or kind == "barber"
end

local function appearanceOf(pid)
    return GetStateBag("player:" .. tostring(pid), "character:appearance")
end

local function appearanceMatchesSlot(baseline, current, slot)
    if current == baseline then
        return false
    end
    if type(slot) ~= "string" or slot == "" then
        return true
    end
    if type(current) == "string" and string.find(current, "slot=", 1, true) ~= nil then
        return string.find(current, "slot=" .. slot, 1, true) ~= nil
    end
    return true
end

-- Appearance fields each paid slot may change. The paid token only carries shop, kind and price,
-- so the server compares the saved look before and after and refuses a change outside the slot.
local SLOT_FIELDS = {
    hair = { hair_style = true, hair_color = true },
    beard = { beard_style = true },
    top = { top_drawable = true, top_texture = true, undershirt = true, outfit = true },
    pants = { pants_drawable = true, pants_texture = true },
    shoes = { shoes_drawable = true, shoes_texture = true },
    accessories = { accessories_drawable = true, accessories_texture = true, hat = true, glasses = true },
}

local function appearanceNumbers(text)
    local out = {}
    if type(text) == "string" then
        -- The engine's patterns allow few quantifiers: read the spaced and the compact form apart.
        for key, value in text:gmatch('"([%w_]+)": (%d+)') do
            out[key] = tonumber(value)
        end
        for key, value in text:gmatch('"([%w_]+)":(%d+)') do
            out[key] = tonumber(value)
        end
    end
    return out
end

--- True when everything that changed between the two looks belongs to the paid slot. Unknown slots
--- and looks without readable fields are not judged here.
local function changeStaysInSlot(baseline, current, slot)
    local allowed = SLOT_FIELDS[slot]
    if allowed == nil then
        return true
    end
    local before, after = appearanceNumbers(baseline), appearanceNumbers(current)
    if next(before) == nil or next(after) == nil then
        return true
    end
    for key, value in pairs(after) do
        if before[key] ~= value and not allowed[key] then
            return false
        end
    end
    return true
end

local function recordPurchase(entry)
    purchaseHistoryHead = (purchaseHistoryHead % MAX_PURCHASE_HISTORY) + 1
    purchaseHistory[purchaseHistoryHead] = entry
    if purchaseHistoryCount < MAX_PURCHASE_HISTORY then
        purchaseHistoryCount = purchaseHistoryCount + 1
    end
end

local function finishStylingOrder(pid, order, applied, reason, notifyPlayer)
    if pendingStyling[pid] ~= order or order.committed then
        return false
    end
    order.committed = true
    pendingStyling[pid] = nil
    local bagKey = "player:" .. tostring(pid)
    local paidToken = GetStateBag(bagKey, "shop:styling_paid")
    -- Always revoke the single-use server-only styling authorization/settlement token.
    SetStateBag(bagKey, "shop:styling_paid", nil, false)
    local failure = reason
    if applied then
        if resolvePlayerCta(pid) ~= order.ownerCtaId then
            return false
        end
        if not changeStaysInSlot(order.baseline, appearanceOf(pid), order.item.slot) then
            -- Something besides the paid slot changed: put the old look back and return any
            -- money the engine already took.
            if order.baseline ~= nil then
                SetStateBag("player:" .. tostring(pid), "character:appearance", order.baseline, true)
            end
            if type(paidToken) == "string" and string.sub(paidToken, 1, 8) == "settled:" then
                local sAcct, _, sPrice = string.match(paidToken, "^settled:([^:]+):([^:]+):([^:]+)")
                refundAuthoritativeCash(pid, tonumber(sPrice) or order.price, sAcct or "cash")
            end
            applied, failure = false, "The change did not match what you paid for"
        end
    end
    if applied then
        local debited, remainingOrErr, paidFrom
        -- If Rust `ShopAppearance` already debited funds atomically when persisting the new look,
        -- record the receipt without double-charging (`SEC-HIGH-02`).
        if type(paidToken) == "string" and string.sub(paidToken, 1, 8) == "settled:" then
            local sAcct, sRem = string.match(paidToken, "^settled:([^:]+):([^:]+):")
            debited = true
            paidFrom = sAcct or "cash"
            remainingOrErr = tonumber(sRem) or 0
        else
            debited, remainingOrErr, paidFrom = debitAuthoritativeCash(pid, order.price)
        end
        if debited then
            recordPurchase({
                playerId = pid,
                zoneId = order.zoneId,
                itemId = order.item.id,
                qty = 1,
                price = order.price,
                ts = os.time(),
            })
            SetStateBag(
                "player:" .. tostring(pid),
                "shop:last_purchase",
                order.item.id .. "x1@" .. tostring(order.zoneId),
                true
            )
            TriggerClientEvent("cta:shops:purchaseResult", pid, {
                ok = true,
                order_id = order.orderId,
                item_id = order.item.id,
                label = order.item.label,
                kind = order.item.kind,
                slot = order.item.slot,
                zone_id = order.zoneId,
                qty = 1,
                price = order.price,
                cash_remaining = remainingOrErr,
                paid_from = paidFrom,
            })
            return true
        end
        failure = string.format("Payment declined ($%d): %s", order.price, tostring(remainingOrErr))
        print("[americasm-shops] styling change applied but payment declined player=" .. tostring(pid) .. " item=" .. order.item.id .. ": " .. tostring(remainingOrErr))
        -- P0 free-styling race guard: revert appearance back to pre-order baseline if debit failed.
        if order.baseline ~= nil then
            SetStateBag("player:" .. tostring(pid), "character:appearance", order.baseline, true)
        end
    end
    if notifyPlayer then
        TriggerClientEvent("cta:shops:purchaseResult", pid, {
            ok = false,
            order_id = order.orderId,
            item_id = order.item.id,
            error = tostring(failure) .. "; you were not charged.",
        })
    end
    return false
end

local function confirmStylingOrder(pid, orderId, appliedSlot)
    local order = pendingStyling[pid]
    if order == nil or order.committed then
        return false, "no matching pending styling order"
    end
    if tostring(orderId or "") ~= order.orderId then
        return false, "styling order id mismatch"
    end
    if resolvePlayerCta(pid) ~= order.ownerCtaId then
        finishStylingOrder(pid, order, false, "player session changed", false)
        return false, "player session changed"
    end
    if appliedSlot ~= nil and order.item.slot ~= nil and tostring(appliedSlot) ~= tostring(order.item.slot) then
        return false, "styling slot mismatch"
    end
    local zone = findNearbyShopForPlayer(pid, order.item.kind)
    if zone == nil or zone.id ~= order.zoneId then
        finishStylingOrder(pid, order, false, "left shop zone before styling confirmation", true)
        return false, "left shop zone before styling confirmation"
    end
    local ok = finishStylingOrder(pid, order, true, nil, true)
    return ok, ok and "confirmed" or "payment declined"
end

local function pollStylingOrder(pid, order)
    if pendingStyling[pid] ~= order or order.committed then
        return
    end
    if resolvePlayerCta(pid) ~= order.ownerCtaId then
        finishStylingOrder(pid, order, false, "player session changed", false)
        return
    end
    local zone = findNearbyShopForPlayer(pid, order.item.kind)
    if zone == nil or zone.id ~= order.zoneId then
        finishStylingOrder(pid, order, false, "left shop zone before styling completed", true)
        return
    end
    local curAppearance = appearanceOf(pid)
    if appearanceMatchesSlot(order.baseline, curAppearance, order.item.slot) then
        finishStylingOrder(pid, order, true, nil, true)
        return
    end
    order.waitedMs = order.waitedMs + STYLING_POLL_MS
    if order.waitedMs >= STYLING_CONFIRM_TIMEOUT_MS then
        finishStylingOrder(pid, order, false, "The appearance change was not applied", true)
        return
    end
    SetTimeout(STYLING_POLL_MS, function()
        pollStylingOrder(pid, order)
    end)
end

local function processPurchase(playerId, itemId, rawQty)
    local pid = parsePlayerId(playerId)
    if pid == nil then
        return false, "invalid player"
    end

    local qty = parsePurchaseQty(rawQty)
    if qty == nil then
        return false, "invalid quantity (must be integer 1.." .. tostring(MAX_PURCHASE_QTY) .. ")"
    end

    local item = ShopsCatalog.items[tostring(itemId or "")]
    if item == nil then
        return false, "unknown shop item"
    end

    local totalCost = item.price * qty
    if not isFiniteNumber(totalCost) or totalCost <= 0 or math.floor(totalCost) ~= totalCost then
        return false, "invalid total price"
    end

    -- 1. Enforce authoritative GetShopZones() / extraZones proximity.
    local zone, zoneErr = findNearbyShopForPlayer(pid, item.kind)
    if zone == nil then
        return false, "Must be inside a verified " .. item.kind .. " shop zone (" .. tostring(zoneErr) .. ")."
    end

    -- 2. Enforce RP lock on Clothing & Barber shops.
    if item.kind == "clothing" or item.kind == "barber" then
        if not isCharacterRpLocked(pid) then
            return false, "Complete and lock your RP character before using Clothing or Barber shops."
        end
    end

    local styling = isStylingKind(item.kind)
    if styling then
        if qty ~= 1 then
            return false, "Styling items are bought one at a time."
        end
        if pendingStyling[pid] ~= nil then
            return false, "Your previous styling purchase is still being applied."
        end
    end

    -- 3. Verify inventory service is available for inventory-backed items BEFORE debiting cash.
    local invItemId = INVENTORY_ITEM_MAP[item.id]
    if invItemId ~= nil then
        -- exports[...] is never nil; probe with a cheap read-only call instead.
        local invUp = pcall(function()
            return exports["americasm-inventory"]:HasItem(pid, invItemId, 1)
        end)
        if not invUp then
            return false, "Inventory service is currently unavailable; purchase cancelled."
        end
    end

    -- Reconcile any prior pending refund before starting a new purchase.
    local reconOk, reconStatus = reconcilePendingRefund(pid)
    if not reconOk then
        return false, "Previous shop refund is still pending (" .. tostring(reconStatus) .. "); try again shortly."
    end

    if styling then
        -- Charged once when the intended orderId/change is confirmed (D04), while issuing a
        -- single-use server-only State Bag token checked & consumed by Rust `ShopAppearance`
        -- (closing raw-packet and mid-window free-styling bypasses — `SEC-HIGH-02`).
        if not playerCanAfford(pid, totalCost) then
            return false, string.format("Payment declined ($%d): insufficient funds", totalCost)
        end
        nextStylingOrderSeq = nextStylingOrderSeq + 1
        local order = {
            orderId = string.format("style:%d:%d", pid, nextStylingOrderSeq),
            ownerCtaId = resolvePlayerCta(pid),
            item = item,
            zoneId = zone.id,
            price = totalCost,
            baseline = appearanceOf(pid),
            waitedMs = 0,
            committed = false,
        }
        pendingStyling[pid] = order
        SetStateBag(
            "player:" .. tostring(pid),
            "shop:styling_paid",
            tostring(zone.id) .. ":" .. tostring(item.kind) .. ":" .. tostring(totalCost),
            false
        )
        TriggerClientEvent("cta:shops:purchaseResult", pid, {
            ok = true,
            pending = true,
            order_id = order.orderId,
            item_id = item.id,
            label = item.label,
            kind = item.kind,
            slot = item.slot,
            zone_id = zone.id,
            qty = 1,
            price = totalCost,
        })
        SetTimeout(STYLING_POLL_MS, function()
            pollStylingOrder(pid, order)
        end)
        return true, string.format("Order %s for %s placed ($%d); you are charged when the change is applied.", order.orderId, item.label, totalCost)
    end

    -- 4. Authoritatively debit player cash via native economy bridge or americasm-economy.
    local debited, remainingOrErr, paidFrom = debitAuthoritativeCash(pid, totalCost)
    if not debited then
        return false, string.format("Payment declined ($%d): %s", totalCost, tostring(remainingOrErr))
    end

    local function compensateFailedGrant(prefix)
        local ownerKey = resolvePlayerCta(pid)
        nextShopTxSeq = nextShopTxSeq + 1
        local entry = {
            txId = string.format("stx_%d_%d", pid, nextShopTxSeq),
            account = paidFrom or "cash",
            amount = totalCost,
            itemId = item.id,
        }
        savePendingRefund(ownerKey, entry)
        if refundAuthoritativeCash(pid, totalCost, paidFrom) then
            clearPendingRefund(ownerKey)
            return false, prefix .. "; payment refunded."
        end
        return false, prefix .. "; refund pending (tx " .. entry.txId .. "), will retry automatically."
    end

    -- 5. Grant inventory item when applicable; persist & verify compensation on failure (D05).
    if invItemId ~= nil then
        local okInv, invRes = pcall(function()
            return exports["americasm-inventory"]:AddItem(pid, invItemId, qty)
        end)
        if not okInv or type(invRes) ~= "table" or not invRes.ok then
            local invErr = (type(invRes) == "table" and invRes.error)
                or (not okInv and tostring(invRes))
                or "inventory grant failed"
            return compensateFailedGrant("Inventory rejected item (" .. tostring(invErr) .. ")")
        end
    end

    -- 5b. Grant authoritative weapon loadout if weaponHash is configured; fail closed & refund if
    --     the weapon grant native is unavailable or fails (`SEC-MED-08`).
    if item.kind == "weapon" and item.weaponHash ~= nil then
        if type(GivePlayerWeapon) ~= "function" then
            return compensateFailedGrant("Weapon grant service unavailable")
        end
        local okWep, wepRes = pcall(GivePlayerWeapon, pid, item.weaponHash, 60 * qty)
        if not okWep or wepRes == false then
            return compensateFailedGrant("Weapon grant failed")
        end
    end

    recordPurchase({
        playerId = pid,
        zoneId = zone.id,
        itemId = item.id,
        qty = qty,
        price = totalCost,
        ts = os.time(),
    })

    local bag = "player:" .. tostring(pid)
    SetStateBag(bag, "shop:last_purchase", item.id .. "x" .. tostring(qty) .. "@" .. tostring(zone.id), true)

    TriggerClientEvent("cta:shops:purchaseResult", pid, {
        ok = true,
        item_id = item.id,
        label = item.label,
        kind = item.kind,
        slot = item.slot,
        zone_id = zone.id,
        qty = qty,
        price = totalCost,
        cash_remaining = remainingOrErr,
        paid_from = paidFrom,
    })
    local via = (paidFrom == "bank") and " (card)" or ""
    return true, string.format("Purchased %dx %s for $%d%s", qty, item.label, totalCost, via)
end

RegisterNetEvent("cta:shops:open", function()
    local src = source
    if not src or src <= 0 or not lib.throttle("shops:open", src, 5, 2) then
        return
    end
    local zone, err = findNearbyShopForPlayer(src, nil)
    if zone == nil then
        TriggerClientEvent("cta:shops:openResult", src, { ok = false, error = err })
        return
    end
    local kind = string.lower(tostring(zone.kind or ""))
    if (kind == "clothing" or kind == "barber") and not isCharacterRpLocked(src) then
        TriggerClientEvent("cta:shops:openResult", src, {
            ok = false,
            error = "RP character must be created and locked first.",
        })
        return
    end
    TriggerClientEvent("cta:ui:shopZoneChanged", src, zone.id, kind)
    TriggerClientEvent("cta:shops:openResult", src, {
        ok = true,
        zone_id = zone.id,
        zone_name = zone.name,
        kind = kind,
    })
end)

RegisterNetEvent("cta:shops:buy", function(itemId, qty)
    local src = source
    if not src or src <= 0 or not lib.throttle("shops:buy", src, 5, 2) then
        return
    end
    local ok, msg = processPurchase(src, itemId, qty)
    if not ok then
        print("[americasm-shops] purchase rejected player=" .. tostring(src) .. " item=" .. tostring(itemId) .. ": " .. tostring(msg))
        TriggerClientEvent("cta:shops:purchaseResult", src, {
            ok = false,
            item_id = tostring(itemId or ""),
            error = msg,
        })
    end
end)

RegisterCommand("shop", function(src, args)
    if not src or src <= 0 then
        return
    end
    local zone = findNearbyShopForPlayer(src, nil)
    if zone == nil then
        TriggerClientEvent("cta:ui:chatMessage", src, "Shops", "You are not inside any shop zone.")
        return
    end
    TriggerClientEvent(
        "cta:ui:chatMessage",
        src,
        "Shops",
        "Inside " .. tostring(zone.name) .. " (" .. tostring(zone.kind) .. "). Use /buy <item_id>."
    )
end, false)

RegisterCommand("buy", function(src, args)
    if not src or src <= 0 then
        return
    end
    if not lib.throttle("shops:buy", src, 5, 2) then
        TriggerClientEvent("cta:ui:chatMessage", src, "Shops", "[DENIED] Slow down.")
        return
    end
    local itemId = args and args[1] or ""
    local qty = args and args[2] or nil
    local ok, msg = processPurchase(src, itemId, qty)
    if not ok then
        print("[americasm-shops] purchase rejected player=" .. tostring(src) .. " item=" .. tostring(itemId) .. ": " .. tostring(msg))
    end
    TriggerClientEvent("cta:ui:chatMessage", src, "Shops", (ok and "[OK] " or "[DENIED] ") .. tostring(msg))
end, false)

RegisterNetEvent("cta:shops:confirmStyling", function(orderId, appliedSlot)
    local pid = parsePlayerId(source)
    if pid ~= nil and (type(lib) ~= "table" or type(lib.throttle) ~= "function" or lib.throttle("shops:confirmStyling", pid, 4, 1)) then
        confirmStylingOrder(pid, orderId, appliedSlot)
    end
end)

AddEventHandler("onResourceStop", function(resName)
    if resName == "americasm-shops" then
        for pid, order in pairs(pendingStyling) do
            finishStylingOrder(pid, order, false, "shops resource restarting", false)
        end
        pendingStyling = {}
    end
end)

AddEventHandler("playerJoining", function(playerId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid ~= nil then
        reconcilePendingRefund(pid)
    end
end)

AddEventHandler("playerDropped", function(playerId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid ~= nil then
        local order = pendingStyling[pid]
        if order ~= nil then
            finishStylingOrder(pid, order, false, "player disconnected before styling completed", false)
        else
            SetStateBag("player:" .. tostring(pid), "shop:styling_paid", nil, false)
        end
    end
end)

exports("ConfirmStylingOrder", function(playerId, orderId, appliedSlot)
    local pid = parsePlayerId(playerId)
    if pid == nil then
        return { ok = false, error = "invalid player" }
    end
    local ok, msg = confirmStylingOrder(pid, orderId, appliedSlot)
    return { ok = ok, message = msg }
end)

exports("ReconcilePendingRefunds", function(playerId)
    local pid = parsePlayerId(playerId)
    if pid == nil then
        return { ok = false, status = "invalid player" }
    end
    local ok, status = reconcilePendingRefund(pid)
    return { ok = ok, status = status }
end)

exports("GetPendingRefunds", function(playerId)
    local pid = parsePlayerId(playerId)
    if pid == nil then
        return nil
    end
    return loadPendingRefund(resolvePlayerCta(pid))
end)

exports("findNearbyShop", function(playerId, requiredKind)
    local pid = parsePlayerId(playerId)
    if pid == nil then
        return nil
    end
    local zone = findNearbyShopForPlayer(pid, requiredKind)
    return zone
end)

exports("purchaseItem", function(playerId, itemId, qty)
    local ok, msg = processPurchase(playerId, itemId, qty)
    return { ok = ok, message = msg }
end)

exports("getPurchaseHistoryCount", function()
    return purchaseHistoryCount
end)

exports("getShopCatalog", function()
    return ShopsCatalog.items
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-shops" then
        GlobalState.shops_enabled = true
        if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
            lib.callback.register("americasm:shops:listZones", function(src)
                if src and src > 0 and type(lib.throttle) == "function" and not lib.throttle("shops:list", src, 6, 2) then
                    return {}
                end
                return getAllZones()
            end)
            lib.callback.register("americasm:shops:buy", function(src, itemId, qty)
                if src and src > 0 and not lib.throttle("shops:buy", src, 5, 2) then
                    return { ok = false, message = "Slow down." }
                end
                local ok, msg = processPurchase(src, itemId, qty)
                return { ok = ok, message = msg }
            end)
        end
        print("americasm-shops v2 ready (Clothing, Barber, Convenience & Weapon shops with GetShopZones + RPC + EconomyBridge)")
    end
end)
