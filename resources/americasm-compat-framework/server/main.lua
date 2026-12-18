-- americasm-compat-framework (server): the player store behind the ESX-style and QBCore-style objects.
--
-- Gamemode-agnostic: money goes through americasm-economy and items through americasm-inventory when
-- those resources run; otherwise this resource keeps them itself (per server session). Jobs, metadata
-- and the item fallback live here. Every export takes and returns plain values, so any resource can
-- call it; the rich objects (`ESX`, `QBCore`, xPlayer, Player) are built in each resource's own VM by
-- shared/framework.lua (also loaded here, before this file, for the data shapes).

local RESOURCE = GetCurrentResourceName()
local ECONOMY = "americasm-economy"
local INVENTORY = "americasm-inventory"

local START_CASH = math.max(0, math.floor(tonumber(GetConvar("amfw_start_cash", "500")) or 500))
local START_BANK = math.max(0, math.floor(tonumber(GetConvar("amfw_start_bank", "2500")) or 2500))
local MAX_AMOUNT = 1000000000
local MAX_ITEM_COUNT = 1000000
local DEFAULT_JOB = { name = "unemployed", label = "Unemployed", grade = 0, grade_name = "unemployed", grade_label = "Unemployed", onduty = false, salary = 0 }

local MAX_OFFLINE_RECORDS = 512

local players = {}   -- [src] = record
local lastDataReqAt = {} -- [src] = unixSeconds
local byIdentifier = {} -- identifier -> record (bounded offline cache for reconnects)
local offlineOrder = {} -- FIFO queue of { id = identifier, seq = seq }
local offlineHead = 1
local offlineTail = 0
local offlineCount = 0
local nextOfflineSeq = 0

local function isDefaultRecord(rec)
    if rec == nil then
        return true
    end
    if rec.money == nil
        or rec.money.cash ~= START_CASH
        or rec.money.bank ~= START_BANK
        or (rec.money.black_money or 0) ~= 0
    then
        return false
    end
    local job = rec.job
    if job == nil
        or job.name ~= DEFAULT_JOB.name
        or job.label ~= DEFAULT_JOB.label
        or job.grade ~= DEFAULT_JOB.grade
        or job.grade_name ~= DEFAULT_JOB.grade_name
        or job.grade_label ~= DEFAULT_JOB.grade_label
        or job.onduty ~= DEFAULT_JOB.onduty
        or job.salary ~= DEFAULT_JOB.salary
    then
        return false
    end
    if next(rec.items) ~= nil or next(rec.metadata) ~= nil then
        return false
    end
    return true
end

local function enqueueOfflineRecord(rec)
    nextOfflineSeq = nextOfflineSeq + 1
    rec._offlineSeq = nextOfflineSeq
    offlineTail = offlineTail + 1
    offlineOrder[offlineTail] = { id = rec.identifier, seq = nextOfflineSeq }
    offlineCount = offlineCount + 1
    while offlineCount > MAX_OFFLINE_RECORDS and offlineHead <= offlineTail do
        local entry = offlineOrder[offlineHead]
        offlineOrder[offlineHead] = nil
        offlineHead = offlineHead + 1
        local candidate = entry and byIdentifier[entry.id]
        if candidate ~= nil and candidate.source == nil and candidate._offlineSeq == entry.seq then
            byIdentifier[entry.id] = nil
            offlineCount = offlineCount - 1
        end
    end
    if offlineHead > offlineTail then
        offlineOrder = {}
        offlineHead = 1
        offlineTail = 0
        offlineCount = 0
    end
end

local function started(name)
    return type(GetResourceState) == "function" and GetResourceState(name) == "started"
end

local function callExport(resource, name, ...)
    if not started(resource) then
        return false, "resource not started"
    end
    local proxy = exports[resource]
    local ok, res = pcall(function(...)
        return proxy[name](...)
    end, ...)
    return ok, res
end

local function normalizeAccount(account)
    account = tostring(account or "cash"):lower()
    if account == "money" or account == "cash" then
        return "cash"
    end
    if account == "black_money" or account == "dirty" then
        return "black_money"
    end
    return account
end

local function toAmount(v)
    local n = tonumber(v)
    if n == nil or n ~= n or n == math.huge or n == -math.huge then
        return nil
    end
    n = math.floor(n)
    if n < 0 or n > MAX_AMOUNT then
        return nil
    end
    return n
end

local function copyJob(job)
    return {
        name = job.name,
        label = job.label,
        grade = job.grade,
        grade_name = job.grade_name,
        grade_label = job.grade_label,
        onduty = job.onduty,
        salary = job.salary,
    }
end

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

local function getRecord(src)
    local pid = parsePlayerId(src)
    if pid == nil then
        return nil
    end
    return players[pid]
end

local function ensureRecord(src, name)
    local pid = parsePlayerId(src)
    if pid == nil then
        return nil
    end
    src = pid
    local rec = players[src]
    if rec then
        return rec
    end
    local identifier = GetPlayerIdentifier(src) or ("player:" .. src)
    rec = byIdentifier[identifier]
    if rec == nil then
        rec = {
            identifier = identifier,
            money = { cash = START_CASH, bank = START_BANK, black_money = 0 },
            job = copyJob(DEFAULT_JOB),
            items = {},
            metadata = {},
        }
        byIdentifier[identifier] = rec
    elseif rec._offlineSeq ~= nil then
        rec._offlineSeq = nil
        if offlineCount > 0 then
            offlineCount = offlineCount - 1
        end
    end
    rec.source = src
    rec.name = name or rec.name or ("Player " .. src)
    players[src] = rec
    return rec
end

local function getMoney(rec, account)
    account = normalizeAccount(account)
    if account ~= "black_money" then
        local ok, res = callExport(ECONOMY, "GetMoney", rec.source, account)
        if ok and type(res) == "number" then
            return math.floor(res)
        end
    end
    return rec.money[account] or 0
end

local function changeMoney(rec, account, amount, mode)
    account = normalizeAccount(account)
    amount = toAmount(amount)
    if amount == nil then
        return false
    end
    if account ~= "black_money" and started(ECONOMY) then
        local fn = mode == "add" and "AddMoney" or (mode == "remove" and "RemoveMoney" or "SetMoney")
        local ok, res = callExport(ECONOMY, fn, rec.source, account, amount)
        return ok and type(res) == "table" and res.ok == true
    end
    local current = rec.money[account] or 0
    local nextValue
    if mode == "add" then
        nextValue = current + amount
    elseif mode == "remove" then
        if amount > current then
            return false
        end
        nextValue = current - amount
    else
        nextValue = amount
    end
    if nextValue > MAX_AMOUNT then
        return false
    end
    rec.money[account] = nextValue
    return true
end

local function extractItemCountFromInventory(inv, item)
    if type(inv) ~= "table" then
        return 0
    end
    local direct = inv[item]
    if type(direct) == "number" then
        return direct
    end
    local list = type(inv.items) == "table" and inv.items or inv
    if type(list[item]) == "number" then
        return list[item]
    end
    for _, entry in pairs(list) do
        if type(entry) == "table" then
            local id = entry.id or entry.itemId or entry.name
            if id == item then
                return tonumber(entry.qty or entry.count or entry.amount) or 0
            end
        end
    end
    return 0
end

local function itemCount(rec, item)
    item = tostring(item)
    if started(INVENTORY) then
        local ok, inv = callExport(INVENTORY, "GetInventory", rec.source)
        if ok and type(inv) == "table" then
            return extractItemCountFromInventory(inv, item)
        end
    end
    return rec.items[item] or 0
end

local function changeItem(rec, item, count, add)
    item = tostring(item or "")
    local raw = (count == nil) and 1 or tonumber(count)
    if not isFiniteNumber(raw) or math.floor(raw) ~= raw then
        return false
    end
    count = math.floor(raw)
    if item == "" or #item > 64 or count <= 0 or count > MAX_ITEM_COUNT then
        return false
    end
    if started(INVENTORY) then
        local ok, res = callExport(INVENTORY, add and "AddItem" or "RemoveItem", rec.source, item, count)
        return ok and type(res) == "table" and res.ok == true
    end
    local current = rec.items[item] or 0
    if add then
        if current + count > MAX_ITEM_COUNT then
            return false
        end
        rec.items[item] = current + count
    else
        if count > current then
            return false
        end
        local left = current - count
        rec.items[item] = left > 0 and left or nil
    end
    return true
end

local function snapshot(rec)
    local items = {}
    if started(INVENTORY) then
        local ok, inv = callExport(INVENTORY, "GetInventory", rec.source)
        if ok and type(inv) == "table" then
            items = type(inv.items) == "table" and inv.items or inv
        end
    else
        for k, v in pairs(rec.items) do
            items[k] = v
        end
    end
    local metadata = {}
    for k, v in pairs(rec.metadata) do
        metadata[k] = v
    end
    return {
        source = rec.source,
        identifier = rec.identifier,
        name = rec.name,
        money = {
            cash = getMoney(rec, "cash"),
            bank = getMoney(rec, "bank"),
            black_money = getMoney(rec, "black_money"),
        },
        job = copyJob(rec.job),
        items = items,
        metadata = metadata,
    }
end

local function pushToClient(rec, reason)
    if rec.source and rec.source > 0 then
        TriggerClientEvent("amfw:client:playerData", rec.source, snapshot(rec), reason or "update")
    end
end

local function loadPlayer(src, name)
    local rec = ensureRecord(src, name)
    if rec == nil then
        return
    end
    TriggerEvent("amfw:server:playerLoaded", rec.source)
    pushToClient(rec, "loaded")
end

-- Player lifecycle -------------------------------------------------------------------------

AddEventHandler("playerJoining", function(src, name)
    loadPlayer(tonumber(src) or tonumber(source), name)
end)

AddEventHandler("playerDropped", function(src, reason)
    local id = parsePlayerId(src) or parsePlayerId(source)
    if id then
        lastDataReqAt[id] = nil
    end
    local rec = id and players[id]
    if rec then
        TriggerEvent("amfw:server:playerDropped", id, reason or "")
        TriggerEvent("esx:playerDropped", id, reason or "")
        TriggerEvent("QBCore:Server:OnPlayerUnload", id)
        rec.source = nil
        players[id] = nil
        if isDefaultRecord(rec) then
            byIdentifier[rec.identifier] = nil
        else
            enqueueOfflineRecord(rec)
        end
    end
end)

RegisterNetEvent("amfw:server:requestPlayerData", function()
    local src = parsePlayerId(source)
    if src == nil then
        return
    end
    local now = os.time()
    if now - (lastDataReqAt[src] or 0) < 1 then
        return
    end
    lastDataReqAt[src] = now
    local rec = players[src] or ensureRecord(src)
    if rec then
        pushToClient(rec, "loaded")
    end
end)

-- Exports (plain values only) --------------------------------------------------------------

exports("IsPlayerLoaded", function(src)
    return getRecord(src) ~= nil
end)

exports("GetPlayerData", function(src)
    local rec = getRecord(src)
    return rec and snapshot(rec) or nil
end)

exports("GetPlayers", function()
    local list = {}
    for id in pairs(players) do
        list[#list + 1] = id
    end
    table.sort(list)
    return list
end)

exports("GetPlayerByIdentifier", function(identifier)
    local rec = byIdentifier[tostring(identifier or "")]
    return rec and rec.source or nil
end)

exports("GetMoney", function(src, account)
    local rec = getRecord(src)
    return rec and getMoney(rec, account) or 0
end)

local function moneyExport(mode)
    return function(src, account, amount)
        local rec = getRecord(src)
        if rec == nil then
            return false
        end
        local ok = changeMoney(rec, account, amount, mode)
        if ok then
            TriggerEvent("amfw:server:moneyChanged", rec.source, normalizeAccount(account), getMoney(rec, account))
            pushToClient(rec, "money")
        end
        return ok
    end
end
exports("AddMoney", moneyExport("add"))
exports("RemoveMoney", moneyExport("remove"))
exports("SetMoney", moneyExport("set"))

exports("SetJob", function(src, name, grade, label, gradeLabel)
    local rec = getRecord(src)
    name = tostring(name or ""):lower()
    if rec == nil or name == "" or #name > 64 or not name:match("^[%w_%-]+$") then
        return false
    end
    local last = copyJob(rec.job)
    local rawGrade = tonumber(grade)
    if not isFiniteNumber(rawGrade) then
        rawGrade = 0
    end
    grade = math.max(0, math.min(1000, math.floor(rawGrade)))
    rec.job = {
        name = name,
        label = type(label) == "string" and label ~= "" and label or name,
        grade = grade,
        grade_name = tostring(grade),
        grade_label = type(gradeLabel) == "string" and gradeLabel or tostring(grade),
        onduty = rec.job.onduty,
        salary = rec.job.salary or 0,
    }
    TriggerEvent("amfw:server:jobChanged", rec.source, copyJob(rec.job), last)
    TriggerEvent("esx:setJob", rec.source, AmFramework.esxJob(rec.job), AmFramework.esxJob(last))
    TriggerEvent("QBCore:Server:OnJobUpdate", rec.source, AmFramework.qbJob(rec.job))
    TriggerClientEvent("amfw:client:jobChanged", rec.source, copyJob(rec.job), last)
    pushToClient(rec, "job")
    return true
end)

exports("SetDuty", function(src, onduty)
    local rec = getRecord(src)
    if rec == nil then
        return false
    end
    rec.job.onduty = onduty == true
    pushToClient(rec, "job")
    return true
end)

exports("GetItemCount", function(src, item)
    local rec = getRecord(src)
    return rec and itemCount(rec, item) or 0
end)

exports("ExtractItemCount", function(inv, item)
    return extractItemCountFromInventory(inv, tostring(item or ""))
end)

AddEventHandler("onResourceStop", function(resName)
    if resName == RESOURCE then
        players = {}
        lastDataReqAt = {}
    end
end)

exports("AddItem", function(src, item, count)
    local rec = getRecord(src)
    local ok = rec ~= nil and changeItem(rec, item, count, true)
    if ok then
        pushToClient(rec, "items")
    end
    return ok
end)

exports("RemoveItem", function(src, item, count)
    local rec = getRecord(src)
    local ok = rec ~= nil and changeItem(rec, item, count, false)
    if ok then
        pushToClient(rec, "items")
    end
    return ok
end)

exports("SetMetadata", function(src, key, value)
    local rec = getRecord(src)
    key = tostring(key or "")
    if rec == nil or key == "" or #key > 64 then
        return false
    end
    local kind = type(value)
    if kind ~= "nil" and kind ~= "string" and kind ~= "number" and kind ~= "boolean" and kind ~= "table" then
        return false
    end
    rec.metadata[key] = value
    pushToClient(rec, "metadata")
    return true
end)

exports("GetMetadata", function(src, key)
    local rec = getRecord(src)
    if rec == nil then
        return nil
    end
    return rec.metadata[tostring(key or "")] -- false is a value, not a miss
end)

exports("UseItem", function(src, item)
    local rec = getRecord(src)
    item = tostring(item or "")
    if rec == nil or item == "" or itemCount(rec, item) <= 0 then
        return false
    end
    TriggerEvent("amfw:server:useItem", rec.source, item)
    return true
end)

exports("Notify", function(src, message, kind)
    local n = tonumber(src)
    if not isFiniteNumber(n) or math.floor(n) ~= n then
        return false
    end
    local target = math.floor(n)
    if target ~= -1 and (target < 1 or target > 65535) then
        return false
    end
    local cleanMsg = string.sub(string.gsub(tostring(message or ""), "[%c]", " "), 1, 256)
    local cleanKind = string.sub(string.gsub(tostring(kind or "inform"), "[%c]", ""), 1, 32)
    TriggerClientEvent("amfw:client:notify", target, cleanMsg, cleanKind)
    return true
end)

-- Players already connected when the resource (re)starts.
if type(GetPlayers) == "function" then
    for _, id in ipairs(GetPlayers()) do
        loadPlayer(tonumber(id))
    end
end

print(("[%s] ESX/QBCore-style bridge ready (economy=%s, inventory=%s)"):format(
    RESOURCE, tostring(started(ECONOMY)), tostring(started(INVENTORY))))
