-- Server-authoritative multi-account economy add-on (cash, bank, and custom accounts).
-- Automatically delegates to native SQLite WAL v2 Economy bindings (`GetPlayerMoney`,
-- `SetPlayerMoney`, `AddPlayerMoney`, `RemovePlayerMoney`, `TransferPlayerMoney`) when
-- configured on the server VM, with clean in-memory ledger fallback for standalone tests.

local playerAccounts = {} -- [playerId] = { cash = 500, bank = 5000, ... }
local activePlayers = {}  -- [playerId] = true (tracked for paychecks in native bridge mode)
local lastPaycheckUnix = os.time()
local PAYCHECK_BATCH_SIZE = 16
local paycheckQueue = {}
local paycheckCursor = 1
local paycheckInProgress = false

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

local function parseFiniteAmount(raw)
    local n = tonumber(raw)
    if not isFiniteNumber(n) then
        return nil
    end
    if math.floor(n) ~= n then
        return nil
    end
    local amt = math.floor(n)
    if not isFiniteNumber(amt) then
        return nil
    end
    return amt
end

local function hasCommandPermission(src, perm)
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

-- Connected means "in the player list": a player without coordinates yet (character creator) or
-- after an economy restart is still online.
local function isPlayerOnline(pid)
    if type(GetPlayers) == "function" then
        for _, raw in ipairs(GetPlayers()) do
            if tonumber(raw) == pid then
                return true
            end
        end
        return false
    end
    if type(GetPlayerName) == "function" then
        local name = GetPlayerName(pid)
        return type(name) == "string" and name ~= ""
    end
    return false
end

-- An id counts as online when it joined (activePlayers) or the engine still knows it. Only online
-- ids may be marked active, so a stale id can never become a ghost player or leave a ledger that the
-- next player on that slot inherits.
local function isEconomyOnline(pid)
    if activePlayers[pid] then
        return true
    end
    if isPlayerOnline(pid) then
        activePlayers[pid] = true
        return true
    end
    return false
end

local function isBridgeUnavailable(err)
    return type(err) == "string" and string.find(err, "economy bridge is not available", 1, true) ~= nil
end

local function hasNativeEconomy()
    return type(GetPlayerMoney) == "function"
        and type(SetPlayerMoney) == "function"
        and type(AddPlayerMoney) == "function"
        and type(RemovePlayerMoney) == "function"
        and type(TransferPlayerMoney) == "function"
end

local ledgersByIdentifier = {} -- [identifier] = ledger, kept after the player leaves

local function ensureLedger(playerId)
    local pid = parsePlayerId(playerId)
    if pid == nil then
        return nil
    end
    if playerAccounts[pid] == nil then
        -- The fallback ledger belongs to the player's identifier, not to the session id: leaving
        -- and rejoining must not refill the starting balances.
        local ident
        if type(GetPlayerIdentifier) == "function" then
            local okId, id = pcall(GetPlayerIdentifier, pid)
            ident = okId and type(id) == "string" and id ~= "" and id or nil
        end
        local ledger = ident and ledgersByIdentifier[ident] or nil
        if ledger == nil then
            ledger = {}
            for acct, startVal in pairs(EconomyConfig.startingAccounts) do
                ledger[acct] = startVal
            end
            if ident then
                ledgersByIdentifier[ident] = ledger
            end
        end
        playerAccounts[pid] = ledger
    end
    return playerAccounts[pid]
end

local function syncAccountBags(pid, account, overrideVal)
    local ledger = ensureLedger(pid)
    if ledger == nil then
        return
    end
    if overrideVal ~= nil then
        ledger[account] = overrideVal
    end
    local val = ledger[account] or 0
    local cash = ledger.cash or 0
    local bank = ledger.bank or 0
    if hasNativeEconomy() then
        local cVal, cErr = GetPlayerMoney(pid, "cash")
        if cVal ~= nil and not isBridgeUnavailable(cErr) then
            cash = cVal
            ledger.cash = cVal
        end
        local bVal, bErr = GetPlayerMoney(pid, "bank")
        if bVal ~= nil and not isBridgeUnavailable(bErr) then
            bank = bVal
            ledger.bank = bVal
        end
    end
    local bag = "player:" .. tostring(pid)
    SetStateBag(bag, "player:economy:" .. account, val, true)
    SetStateBag(
        bag,
        "economy:balance",
        string.format('{"cash":%d,"bank":%d,"items":0,"weapons":0}', cash, bank),
        true
    )
    TriggerClientEvent("cta:economy:updated", pid, account, val)
end

local function getMoney(playerId, account)
    local pid = parsePlayerId(playerId)
    local acct = NormalizeAccountName(account or "cash")
    if pid == nil or acct == nil or not isEconomyOnline(pid) then
        return 0
    end
    if hasNativeEconomy() then
        local bal, err = GetPlayerMoney(pid, acct)
        if bal ~= nil then
            return bal
        end
        if not isBridgeUnavailable(err) then
            return 0
        end
    end
    local ledger = ensureLedger(pid)
    return ledger[acct] or 0
end

local function setMoney(playerId, account, amount)
    local pid = parsePlayerId(playerId)
    local acct = NormalizeAccountName(account or "cash")
    local amt = parseFiniteAmount(amount)
    if pid == nil or acct == nil or amt == nil then
        return false, "invalid player, account, or amount"
    end
    if amt < 0 or amt > EconomyConfig.maxBalance then
        return false, "amount out of allowed bounds"
    end
    if not isEconomyOnline(pid) then
        return false, "player is not online"
    end
    if hasNativeEconomy() then
        local ok, res = SetPlayerMoney(pid, acct, amt)
        if ok then
            syncAccountBags(pid, acct, res)
            return true, res
        end
        if not isBridgeUnavailable(res) then
            return false, tostring(res)
        end
    end
    local ledger = ensureLedger(pid)
    ledger[acct] = amt
    syncAccountBags(pid, acct, amt)
    return true, amt
end

local function addMoney(playerId, account, amount)
    local pid = parsePlayerId(playerId)
    local acct = NormalizeAccountName(account or "cash")
    local amt = parseFiniteAmount(amount)
    if pid == nil or acct == nil or amt == nil then
        return false, "invalid player, account, or amount"
    end
    if amt <= 0 or amt > EconomyConfig.maxBalance then
        return false, "amount must be positive"
    end
    if not isEconomyOnline(pid) then
        return false, "player is not online"
    end
    if hasNativeEconomy() then
        local ok, res = AddPlayerMoney(pid, acct, amt)
        if ok then
            syncAccountBags(pid, acct, res)
            return true, res
        end
        if not isBridgeUnavailable(res) then
            return false, tostring(res)
        end
    end
    local ledger = ensureLedger(pid)
    local nextBal = (ledger[acct] or 0) + amt
    if not isFiniteNumber(nextBal) or nextBal > EconomyConfig.maxBalance then
        return false, "balance cap exceeded"
    end
    ledger[acct] = nextBal
    syncAccountBags(pid, acct, nextBal)
    return true, nextBal
end

local function removeMoney(playerId, account, amount)
    local pid = parsePlayerId(playerId)
    local acct = NormalizeAccountName(account or "cash")
    local amt = parseFiniteAmount(amount)
    if pid == nil or acct == nil or amt == nil then
        return false, "invalid player, account, or amount"
    end
    if amt <= 0 or amt > EconomyConfig.maxBalance then
        return false, "amount must be positive"
    end
    if not isEconomyOnline(pid) then
        return false, "player is not online"
    end
    if hasNativeEconomy() then
        local ok, res = RemovePlayerMoney(pid, acct, amt)
        if ok then
            syncAccountBags(pid, acct, res)
            return true, res
        end
        if not isBridgeUnavailable(res) then
            return false, tostring(res)
        end
    end
    local ledger = ensureLedger(pid)
    local cur = ledger[acct] or 0
    if cur < amt then
        return false, "insufficient funds"
    end
    local nextBal = cur - amt
    ledger[acct] = nextBal
    syncAccountBags(pid, acct, nextBal)
    return true, nextBal
end

-- Cash changes hands on foot: both players must share a routing bucket and stand close.
-- Bank transfers have no distance limit.
local CASH_HANDOVER_RANGE = 3.0

local function cashHandoverBlocked(fromPid, toPid)
    local okB1, b1 = pcall(GetPlayerRoutingBucket, fromPid)
    local okB2, b2 = pcall(GetPlayerRoutingBucket, toPid)
    if okB1 and okB2 and b1 ~= b2 then
        return "that player is too far away to hand cash over (use a bank transfer)"
    end
    local okA, ax, ay, az = pcall(GetPlayerCoords, fromPid)
    local okC, cx, cy, cz = pcall(GetPlayerCoords, toPid)
    if not (okA and okC and ax and cx) then
        return "could not locate both players to hand cash over (use a bank transfer)"
    end
    local dx, dy, dz = ax - cx, ay - cy, (az or 0) - (cz or 0)
    if dx * dx + dy * dy + dz * dz > CASH_HANDOVER_RANGE * CASH_HANDOVER_RANGE then
        return "that player is too far away to hand cash over (within "
            .. tostring(math.floor(CASH_HANDOVER_RANGE)) .. " m, or use a bank transfer)"
    end
    return nil
end

-- enforceRange is true for player-initiated paths (/pay, the transfer callback); the
-- TransferMoney export, used by other resources, is not range limited.
local function transferMoney(fromId, toId, account, amount, enforceRange)
    local fromPid = parsePlayerId(fromId)
    local toPid = parsePlayerId(toId)
    local acct = NormalizeAccountName(account or "cash")
    local amt = parseFiniteAmount(amount)
    if fromPid == nil or toPid == nil or fromPid == toPid or acct == nil or amt == nil then
        return false, "invalid transfer parameters"
    end
    if amt <= 0 or amt > EconomyConfig.maxBalance then
        return false, "transfer amount must be positive"
    end
    if not isPlayerOnline(toPid) then
        return false, "recipient player is not online"
    end
    if not isEconomyOnline(fromPid) then
        return false, "sender player is not online"
    end
    if enforceRange == true and acct == "cash" then
        local blocked = cashHandoverBlocked(fromPid, toPid)
        if blocked ~= nil then
            return false, blocked
        end
    end
    activePlayers[toPid] = true
    if hasNativeEconomy() then
        local ok, resFrom, resTo = TransferPlayerMoney(fromPid, toPid, acct, amt)
        if ok then
            syncAccountBags(fromPid, acct, resFrom)
            syncAccountBags(toPid, acct, resTo)
            return true, "transferred " .. EconomyConfig.currencySymbol .. tostring(amt) .. " (" .. acct .. ")"
        end
        if not isBridgeUnavailable(resFrom) then
            return false, tostring(resFrom)
        end
    end
    local fromLedger = ensureLedger(fromPid)
    local toLedger = ensureLedger(toPid)
    if (fromLedger[acct] or 0) < amt then
        return false, "insufficient funds"
    end
    local nextTo = (toLedger[acct] or 0) + amt
    if not isFiniteNumber(nextTo) or nextTo > EconomyConfig.maxBalance then
        return false, "recipient balance cap exceeded"
    end
    local nextFrom = (fromLedger[acct] or 0) - amt
    fromLedger[acct] = nextFrom
    toLedger[acct] = nextTo
    syncAccountBags(fromPid, acct, nextFrom)
    syncAccountBags(toPid, acct, nextTo)
    return true, "transferred " .. EconomyConfig.currencySymbol .. tostring(amt) .. " (" .. acct .. ")"
end

local function paySinglePlayer(pid)
    if not activePlayers[pid] then
        return false
    end
    local ok = addMoney(pid, EconomyConfig.paycheckAccount, EconomyConfig.paycheckAmount)
    if ok then
        TriggerClientEvent(
            "cta:ui:chatMessage",
            pid,
            "Economy",
            "Paycheck received: +"
                .. EconomyConfig.currencySymbol
                .. tostring(EconomyConfig.paycheckAmount)
                .. " ("
                .. EconomyConfig.paycheckAccount
                .. ")"
        )
        return true
    end
    return false
end

local function startPaycheckCycle(now)
    if not EconomyConfig.enabled or EconomyConfig.paycheckAmount <= 0 then
        paycheckQueue = {}
        paycheckCursor = 1
        paycheckInProgress = false
        lastPaycheckUnix = now
        return false
    end
    local queue = {}
    for pid, _ in pairs(activePlayers) do
        queue[#queue + 1] = pid
    end
    lastPaycheckUnix = now
    if #queue == 0 then
        paycheckQueue = {}
        paycheckCursor = 1
        paycheckInProgress = false
        return false
    end
    paycheckQueue = queue
    paycheckCursor = 1
    paycheckInProgress = true
    return true
end

local function stepPaycheckCycle()
    if not paycheckInProgress then
        return 0
    end
    if not EconomyConfig.enabled or EconomyConfig.paycheckAmount <= 0 then
        paycheckQueue = {}
        paycheckCursor = 1
        paycheckInProgress = false
        return 0
    end
    local paid = 0
    local processed = 0
    local total = #paycheckQueue
    while paycheckCursor <= total and processed < PAYCHECK_BATCH_SIZE do
        local pid = paycheckQueue[paycheckCursor]
        paycheckCursor = paycheckCursor + 1
        processed = processed + 1
        if paySinglePlayer(pid) then
            paid = paid + 1
        end
    end
    if paycheckCursor > total then
        paycheckQueue = {}
        paycheckCursor = 1
        paycheckInProgress = false
    end
    return paid
end

local function runPaychecks()
    if not EconomyConfig.enabled or EconomyConfig.paycheckAmount <= 0 then
        return 0
    end
    if not paycheckInProgress then
        if not startPaycheckCycle(os.time()) then
            return 0
        end
    end
    return stepPaycheckCycle()
end

-- /balance [account]
RegisterCommand("balance", function(src, args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    if type(lib) == "table" and type(lib.throttle) == "function" and not lib.throttle("economy:balance", pid, 5, 1) then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Economy", "[DENIED] Slow down.")
        return
    end
    activePlayers[pid] = true
    if args and args[1] then
        local acct = NormalizeAccountName(args[1])
        if acct == nil then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Economy", "Invalid account name.")
            return
        end
        local bal = getMoney(pid, acct)
        TriggerClientEvent(
            "cta:ui:chatMessage",
            pid,
            "Economy",
            acct .. ": " .. EconomyConfig.currencySymbol .. tostring(bal)
        )
        return
    end
    local msg = string.format(
        "Cash: %s%d | Bank: %s%d",
        EconomyConfig.currencySymbol,
        getMoney(pid, "cash"),
        EconomyConfig.currencySymbol,
        getMoney(pid, "bank")
    )
    TriggerClientEvent("cta:ui:chatMessage", pid, "Economy", msg)
end, false)

-- /pay <player_id> <amount> [account]
RegisterCommand("pay", function(src, args)
    local pid = parsePlayerId(src)
    local target = parsePlayerId(args and args[1])
    local amount = parseFiniteAmount(args and args[2])
    local account = (args and args[3]) or "cash"
    if pid == nil or target == nil or amount == nil then
        if pid ~= nil then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Economy", "Usage: /pay <player_id> <amount> [account]")
        end
        return
    end
    if not lib.throttle("economy:pay", pid, 3, 0.5) then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Economy", "[DENIED] Slow down.")
        return
    end
    local ok, detail = transferMoney(pid, target, account, amount, true)
    if ok then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Economy", "Paid #" .. tostring(target) .. ": " .. detail)
        TriggerClientEvent("cta:ui:chatMessage", target, "Economy", "Received from #" .. tostring(pid) .. ": " .. detail)
    else
        TriggerClientEvent("cta:ui:chatMessage", pid, "Economy", "[DENIED] " .. tostring(detail))
    end
end, false)

-- Admin /givemoney <player_id> <account> <amount>
RegisterCommand("givemoney", function(src, args)
    if not hasCommandPermission(src, "command.givemoney") then
        local pid = parsePlayerId(src)
        if pid ~= nil then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Economy", "[DENIED] Missing permission: command.givemoney")
        end
        return
    end
    local target = parsePlayerId(args and args[1])
    local account = args and args[2]
    local amount = parseFiniteAmount(args and args[3])
    if target == nil or not account or amount == nil then
        if src and src > 0 then
            TriggerClientEvent("cta:ui:chatMessage", src, "Economy", "Usage: /givemoney <player_id> <account> <amount>")
        end
        return
    end
    local ok, res = addMoney(target, account, amount)
    if src and src > 0 then
        TriggerClientEvent(
            "cta:ui:chatMessage",
            src,
            "Economy",
            ok and ("New balance (" .. tostring(account) .. "): " .. EconomyConfig.currencySymbol .. tostring(res))
                or ("[ERROR] " .. tostring(res))
        )
    end
end, true)

-- Admin /setmoney <player_id> <account> <amount>
RegisterCommand("setmoney", function(src, args)
    if not hasCommandPermission(src, "command.setmoney") then
        local pid = parsePlayerId(src)
        if pid ~= nil then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Economy", "[DENIED] Missing permission: command.setmoney")
        end
        return
    end
    local target = parsePlayerId(args and args[1])
    local account = args and args[2]
    local amount = parseFiniteAmount(args and args[3])
    if target == nil or not account or amount == nil then
        if src and src > 0 then
            TriggerClientEvent("cta:ui:chatMessage", src, "Economy", "Usage: /setmoney <player_id> <account> <amount>")
        end
        return
    end
    local ok, res = setMoney(target, account, amount)
    if src and src > 0 then
        TriggerClientEvent(
            "cta:ui:chatMessage",
            src,
            "Economy",
            ok and ("Set " .. tostring(account) .. " to " .. EconomyConfig.currencySymbol .. tostring(res))
                or ("[ERROR] " .. tostring(res))
        )
    end
end, true)

local economyStopped = false

if type(CreateThread) == "function" and type(Wait) == "function" then
    CreateThread(function()
        while not economyStopped do
            -- One batch per tick while a payday runs (a few ticks), one check per second idle.
            Wait(paycheckInProgress and 0 or 1000)
            if economyStopped or not EconomyConfig.enabled then
                -- idle while disabled or stopping
            elseif paycheckInProgress then
                stepPaycheckCycle()
            else
                local now = os.time()
                if now - lastPaycheckUnix >= EconomyConfig.paycheckIntervalSecs then
                    if startPaycheckCycle(now) then
                        stepPaycheckCycle()
                    end
                end
            end
        end
    end)
end

AddEventHandler("onResourceStop", function(resName)
    if resName == "americasm-economy" then
        economyStopped = true
        paycheckQueue = {}
        paycheckCursor = 1
        paycheckInProgress = false
    end
end)

AddEventHandler("playerDropped", function(playerId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid ~= nil then
        -- Other resources' playerDropped handlers may still pay or read this player: keep the
        -- ledger usable until this tick's drop event has finished, then clear it.
        local function clear()
            if not isPlayerOnline(pid) then
                playerAccounts[pid] = nil
                activePlayers[pid] = nil
            end
        end
        if type(SetTimeout) == "function" then
            SetTimeout(0, clear)
        else
            clear()
        end
    end
end)

exports("GetMoney", function(src, account)
    return getMoney(src, account)
end)

exports("SetMoney", function(src, account, amount)
    local ok, res = setMoney(src, account, amount)
    return { ok = ok, balance = ok and res or nil, error = (not ok) and res or nil }
end)

exports("AddMoney", function(src, account, amount)
    local ok, res = addMoney(src, account, amount)
    return { ok = ok, balance = ok and res or nil, error = (not ok) and res or nil }
end)

exports("RemoveMoney", function(src, account, amount)
    local ok, res = removeMoney(src, account, amount)
    return { ok = ok, balance = ok and res or nil, error = (not ok) and res or nil }
end)

exports("TransferMoney", function(fromSrc, toSrc, account, amount)
    local ok, msg = transferMoney(fromSrc, toSrc, account, amount)
    return { ok = ok, message = msg }
end)

exports("GetActivePlayerCount", function()
    local n = 0
    for _ in pairs(activePlayers) do
        n = n + 1
    end
    return n
end)

exports("GetAllAccounts", function(src)
    local pid = parsePlayerId(src)
    if pid == nil or not isEconomyOnline(pid) then
        return nil
    end
    local ledger = ensureLedger(pid)
    if hasNativeEconomy() then
        local out = {}
        for acct, val in pairs(ledger) do
            local bal, err = GetPlayerMoney(pid, acct)
            if bal ~= nil then
                out[acct] = bal
            elseif isBridgeUnavailable(err) then
                out[acct] = val
            else
                out[acct] = val
            end
        end
        return out
    end
    return ledger
end)

exports("RunPaychecks", function()
    return runPaychecks()
end)

AddEventHandler("playerJoining", function(playerId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid ~= nil then
        activePlayers[pid] = true
        ensureLedger(pid)
        syncAccountBags(pid, "cash")
        syncAccountBags(pid, "bank")
    end
end)

AddEventHandler("playerSpawned", function(playerId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid ~= nil then
        activePlayers[pid] = true
        ensureLedger(pid)
    end
end)

local economyCallbacksRegistered = false
local function registerEconomyCallbacks()
    if economyCallbacksRegistered then
        return
    end
    if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
        lib.callback.register("americasm:economy:accounts", function(src)
            local pid = parsePlayerId(src)
            if pid == nil then
                return { ok = false, error = "invalid player" }
            end
            if type(lib) == "table" and type(lib.throttle) == "function" and not lib.throttle("economy:balance", pid, 5, 1) then
                return { ok = false, error = "slow down" }
            end
            return {
                ok = true,
                cash = getMoney(pid, "cash"),
                bank = getMoney(pid, "bank"),
            }
        end)
        lib.callback.register("americasm:economy:transfer", function(src, targetId, account, amount)
            if not lib.throttle("economy:pay", src, 3, 0.5) then
                return { ok = false, message = "slow down" }
            end
            local ok, msg = transferMoney(src, targetId, account or "bank", amount, true)
            return { ok = ok, message = msg }
        end)
        economyCallbacksRegistered = true
    end
end
registerEconomyCallbacks()

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-economy" then
        GlobalState.economy_addon_enabled = EconomyConfig.enabled
        -- A restart misses the joins of players already on the server: track them for paychecks.
        if type(GetPlayers) == "function" then
            for _, raw in ipairs(GetPlayers() or {}) do
                local pid = parsePlayerId(raw)
                if pid ~= nil then
                    activePlayers[pid] = true
                    ensureLedger(pid)
                end
            end
        end
        registerEconomyCallbacks()
        print("americasm-economy v2 ready (SQLite WAL native economy + Bank/ATM RPC + multi-account ledger fallback)")
    end
end)
