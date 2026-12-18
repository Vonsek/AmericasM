-- Server-authoritative modular RP-locked Character Creator add-on.
-- Supports admin enable/disable toggle, solo routing bucket isolation, and persistent
-- one-time starter grant keyed by cryptographic `owner_cta_id` (GetPlayerIdentifier).

local lockedCharacters = {}   -- [ownerCtaId] = { fullName, model, createdAt }
local grantedIdentities = {}  -- [ownerCtaId] = true
local persistedIdentities = {} -- [ownerCtaId] = true once persisted to/loaded from SQLite
local activeCtaByPid = {}     -- [playerId] = ownerCtaId (for playerDropped eviction)
local activeSessions = {}     -- [playerId] = true
local dbReady = false

local function hasActivePidForCta(ctaId)
    for _, activeCta in pairs(activeCtaByPid) do
        if activeCta == ctaId then
            return true
        end
    end
    return false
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

local function resolvePlayerIdentity(rawPlayerId)
    local pid = parsePlayerId(rawPlayerId)
    if pid == nil or type(GetPlayerIdentifier) ~= "function" then
        return nil, nil
    end
    local ctaId = GetPlayerIdentifier(pid)
    if type(ctaId) ~= "string" or ctaId == "" then
        return nil, nil
    end
    activeCtaByPid[pid] = ctaId
    return pid, ctaId
end

local function initCreatorDb()
    if dbReady then
        return true
    end
    if type(DbExecute) ~= "function" or type(DbQuery) ~= "function" then
        dbReady = false
        return false
    end
    local ok = pcall(
        DbExecute,
        "CREATE TABLE IF NOT EXISTS res_americasm_character_creator_grants (owner_cta_id TEXT PRIMARY KEY, full_name TEXT NOT NULL, model TEXT NOT NULL, granted_at INTEGER NOT NULL)",
        {}
    )
    dbReady = ok == true
    return dbReady
end
initCreatorDb()

local function loadLockedFromDb(ctaId)
    if not dbReady or type(ctaId) ~= "string" or ctaId == "" then
        return false
    end
    local ok, rows = pcall(
        DbQuery,
        "SELECT owner_cta_id, full_name, model, granted_at FROM res_americasm_character_creator_grants WHERE owner_cta_id = ?",
        { ctaId }
    )
    if ok and type(rows) == "table" and type(rows[1]) == "table" then
        lockedCharacters[ctaId] = {
            fullName = tostring(rows[1].full_name or ""),
            model = tostring(rows[1].model or ""),
            createdAt = tonumber(rows[1].granted_at) or os.time(),
        }
        grantedIdentities[ctaId] = true
        persistedIdentities[ctaId] = true
        return true
    end
    return false
end

local function persistCreatorGrant(ctaId, fullName, model, createdAt)
    if not dbReady or type(ctaId) ~= "string" or ctaId == "" then
        return false
    end
    local ok = pcall(
        DbExecute,
        "INSERT OR IGNORE INTO res_americasm_character_creator_grants (owner_cta_id, full_name, model, granted_at) VALUES (?, ?, ?, ?)",
        { ctaId, fullName, model, createdAt }
    )
    if ok == true then
        persistedIdentities[ctaId] = true
        return true
    end
    return false
end

local function isLocked(playerId)
    local pid = parsePlayerId(playerId)
    if pid == nil then
        return false
    end
    local bag = "player:" .. tostring(pid)
    if GetStateBag(bag, "character:rp_locked") == true then
        return true
    end
    local appearance = GetStateBag(bag, "character:appearance")
    if type(appearance) == "string" and #appearance > 2 then
        return true
    end
    local _, ctaId = resolvePlayerIdentity(pid)
    if ctaId == nil then
        return false
    end
    if lockedCharacters[ctaId] ~= nil then
        return true
    end
    return loadLockedFromDb(ctaId)
end

local function isBridgeUnavailable(err)
    return type(err) == "string" and string.find(err, "economy bridge is not available", 1, true) ~= nil
end

local function grantStarterBalanceOnce(pid, ctaId)
    if grantedIdentities[ctaId] then
        return false
    end
    grantedIdentities[ctaId] = true

    local function creditIfZero(account, starterAmt)
        if not isFiniteNumber(starterAmt) or starterAmt <= 0 then
            return
        end
        -- Prefer native economy bridge; fall back to americasm-economy export.
        -- NEVER overwrite an existing non-zero balance via SetMoney.
        if type(GetPlayerMoney) == "function" and type(AddPlayerMoney) == "function" then
            local cur, err = GetPlayerMoney(pid, account)
            if cur ~= nil then
                if cur == 0 then
                    AddPlayerMoney(pid, account, starterAmt)
                end
                return
            end
            if not isBridgeUnavailable(err) then
                return
            end
        end
        if exports["americasm-economy"] ~= nil then
            pcall(function()
                local cur = exports["americasm-economy"]:GetMoney(pid, account)
                if type(cur) == "number" and cur == 0 then
                    exports["americasm-economy"]:AddMoney(pid, account, starterAmt)
                end
            end)
        end
    end

    creditIfZero("cash", CreatorConfig.starterCash)
    creditIfZero("bank", CreatorConfig.starterBank)
    return true
end

local function beginCreator(playerId)
    local pid, ctaId = resolvePlayerIdentity(playerId)
    if pid == nil or ctaId == nil then
        return false, "player identity unavailable"
    end
    if not CreatorConfig.enabled then
        return false, "character creator add-on is disabled"
    end
    if isLocked(pid) then
        TriggerClientEvent(
            "cta:creator:rejected",
            pid,
            "Character is permanently RP-locked. Visit a Clothing Store or Barber Shop for style edits."
        )
        return false, "character already RP-locked"
    end
    -- Prevent mid-combat / pursuit self-isolation into the solo creator routing bucket (`SEC-MED-07`):
    -- refuse if downed, injured/dead, or already re-invoking creator after exiting.
    if type(GetPlayerHealth) == "function" then
        local okHp, hp = pcall(GetPlayerHealth, pid)
        if okHp and type(hp) == "number" and hp == hp and hp < 95.0 then
            TriggerClientEvent("cta:creator:rejected", pid, "Cannot enter Character Creator while injured or incapacitated.")
            return false, "player injured or incapacitated"
        end
    end
    if exports["americasm-death-respawn"] ~= nil then
        local okDown, downed = pcall(function()
            return exports["americasm-death-respawn"]:IsDowned(pid)
        end)
        if okDown and downed == true then
            TriggerClientEvent("cta:creator:rejected", pid, "Cannot enter Character Creator while incapacitated.")
            return false, "player is incapacitated"
        end
    end
    if activeSessions[pid] == true then
        return false, "character creator session is already open"
    end
    if activeSessions[pid] == "closed" then
        TriggerClientEvent("cta:creator:rejected", pid, "Character Creator can only be entered once per session.")
        return false, "creator session already used"
    end

    activeSessions[pid] = true
    if CreatorConfig.isolateRoutingBucket and SetPlayerRoutingBucket then
        SetPlayerRoutingBucket(pid, CreatorConfig.creatorBucketBase + pid)
    end
    SetStateBag("player:" .. tostring(pid), "creator:active", true, true)
    TriggerClientEvent("cta:creator:open", pid, {
        city = CreatorConfig.defaultCity,
        isolate_bucket = CreatorConfig.isolateRoutingBucket,
        starter_cash = CreatorConfig.starterCash,
        starter_bank = CreatorConfig.starterBank,
    })
    return true, "creator opened"
end

-- The server's CharacterStore (native character create) is the single source of truth: it is
-- what survives a reconnect, and it publishes the replicated `character:appearance` bag
-- (`{"first":..,"last":..,"model":..}`). This resource never writes that bag itself; it only
-- issues its one-time grants and closes the creator session once the record exists there.
local function authoritativeAppearance(pid)
    local appearance = GetStateBag("player:" .. tostring(pid), "character:appearance")
    if type(appearance) == "string" and string.find(appearance, '"first"', 1, true) ~= nil then
        return appearance
    end
    return nil
end

--- first, last and model from the authoritative bag: a real JSON decode where the runtime has
--- one, the field patterns otherwise.
local function appearanceFields(appearance)
    if type(json) == "table" and type(json.decode) == "function" then
        local ok, t = pcall(json.decode, appearance)
        if ok and type(t) == "table" then
            return tostring(t.first or ""), tostring(t.last or ""), tostring(t.model or "")
        end
    end
    return string.match(appearance, '"first":"([^"]*)"') or "",
        string.match(appearance, '"last":"([^"]*)"') or "",
        string.match(appearance, '"model":"([^"]*)"') or ""
end

local function hasCreatorRecord(ctaId)
    return lockedCharacters[ctaId] ~= nil or grantedIdentities[ctaId] == true or loadLockedFromDb(ctaId)
end

local function finalizeCreation(pid, ctaId, fullName, modelStr)
    local now = os.time()
    lockedCharacters[ctaId] = {
        fullName = fullName,
        model = modelStr,
        createdAt = now,
    }
    activeSessions[pid] = "closed"

    -- The native create already leaves the private creator bucket; do it here only if the
    -- player is somehow still in it.
    if CreatorConfig.isolateRoutingBucket and SetPlayerRoutingBucket then
        local inCreator = type(GetPlayerRoutingBucket) ~= "function"
            or GetPlayerRoutingBucket(pid) == CreatorConfig.creatorBucketBase + pid
        if inCreator then
            SetPlayerRoutingBucket(pid, 0)
        end
    end

    local bag = "player:" .. tostring(pid)
    SetStateBag(bag, "creator:active", false, true)
    SetStateBag(bag, "character:rp_locked", true, true)

    -- Apply one-time starter balance grant keyed by persistent cta_id (never overwrites non-zero balances).
    grantStarterBalanceOnce(pid, ctaId)
    persistCreatorGrant(ctaId, fullName, modelStr, now)

    TriggerClientEvent("cta:creator:locked", pid, {
        name = fullName,
        model = modelStr,
        starter_cash = CreatorConfig.starterCash,
        starter_bank = CreatorConfig.starterBank,
    })
end

-- The name and model come from the server's own record, never from what the caller sends.
local function completeCreator(playerId)
    local pid, ctaId = resolvePlayerIdentity(playerId)
    if pid == nil or ctaId == nil then
        return false, "player identity unavailable"
    end
    if activeSessions[pid] ~= true then
        -- Tell the client, so its creator window closes instead of waiting for an answer.
        TriggerClientEvent("cta:creator:rejected", pid, "The character creator is not open.")
        return false, "no character creator session is open"
    end
    if not CreatorConfig.enabled then
        return false, "character creator add-on is disabled"
    end
    if hasCreatorRecord(ctaId) then
        TriggerClientEvent(
            "cta:creator:rejected",
            pid,
            "Character is already permanently RP-locked."
        )
        return false, "character already RP-locked"
    end
    -- No lock, bag or grant without the authoritative record: a character that only this
    -- resource knew about would look new again to the server after a reconnect.
    local appearance = authoritativeAppearance(pid)
    if appearance == nil then
        TriggerClientEvent(
            "cta:creator:rejected",
            pid,
            "Your character has not been saved by the server yet."
        )
        return false, "character not saved by the server character store yet"
    end
    local firstName, lastName, pedModel = appearanceFields(appearance)
    local okName, fullOrErr = ValidateCharacterName(firstName, lastName)
    if not okName then
        TriggerClientEvent("cta:creator:rejected", pid, fullOrErr)
        return false, fullOrErr
    end
    local okModel, modelOrErr = ValidatePedModel(pedModel)
    if not okModel then
        TriggerClientEvent("cta:creator:rejected", pid, modelOrErr)
        return false, modelOrErr
    end
    finalizeCreation(pid, ctaId, fullOrErr, modelOrErr)
    return true, fullOrErr
end

-- A character created through the native creator reaches this resource as the authoritative
-- bag; issue the one-time grants and close the creator session from there.
local function onAuthoritativeCharacter(bagName)
    local pid = parsePlayerId(string.match(tostring(bagName), "^player:(%d+)$"))
    if pid == nil or not CreatorConfig.enabled then
        return
    end
    local _, ctaId = resolvePlayerIdentity(pid)
    local appearance = authoritativeAppearance(pid)
    if ctaId == nil or appearance == nil or hasCreatorRecord(ctaId) then
        return
    end
    local first, last, model = appearanceFields(appearance)
    local full = string.gsub(string.gsub(first .. " " .. last, "^%s+", ""), "%s+$", "")
    finalizeCreation(pid, ctaId, full ~= "" and full or "Character", model)
end

local function cancelCreator(playerId)
    local pid = parsePlayerId(playerId)
    if pid == nil or activeSessions[pid] ~= true then
        return false
    end
    activeSessions[pid] = "closed"
    if CreatorConfig.isolateRoutingBucket and SetPlayerRoutingBucket then
        local inCreator = type(GetPlayerRoutingBucket) ~= "function"
            or GetPlayerRoutingBucket(pid) == CreatorConfig.creatorBucketBase + pid
        if inCreator then
            SetPlayerRoutingBucket(pid, 0)
        end
    end
    SetStateBag("player:" .. tostring(pid), "creator:active", false, true)
    return true
end

if type(AddStateBagChangeHandler) == "function" then
    AddStateBagChangeHandler("character:appearance", nil, function(bagName)
        pcall(onAuthoritativeCharacter, bagName)
    end)
end

RegisterNetEvent("cta:creator:begin", function()
    local src = source
    if src and src > 0 and lib.throttle("creator", src, 3, 0.5) then
        beginCreator(src)
    end
end)

RegisterNetEvent("cta:creator:submit", function(firstName, lastName, pedModel)
    local src = source
    if src and src > 0 and lib.throttle("creator", src, 3, 0.5) then
        completeCreator(src)
    end
end)

RegisterNetEvent("cta:creator:cancel", function()
    local src = source
    if src and src > 0 and lib.throttle("creator", src, 3, 0.5) then
        cancelCreator(src)
    end
end)

AddEventHandler("playerJoining", function(playerId)
    local pid, ctaId = resolvePlayerIdentity(playerId or source)
    if pid == nil or ctaId == nil then
        return
    end
    if not dbReady then
        initCreatorDb()
    end
    if isLocked(pid) then
        local rec = lockedCharacters[ctaId]
        SetStateBag("player:" .. tostring(pid), "character:rp_locked", true, true)
        TriggerClientEvent("cta:creator:locked", pid, {
            name = (rec and rec.fullName) or "Character",
            model = (rec and rec.model) or "",
            restored = true,
        })
    end
end)

AddEventHandler("onResourceStop", function(resName)
    if resName == "americasm-character-creator" then
        for pid, state in pairs(activeSessions) do
            if state == true then
                cancelCreator(pid)
            end
        end
        activeSessions = {}
    end
end)

AddEventHandler("playerDropped", function(playerId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid ~= nil then
        local ctaId = activeCtaByPid[pid]
        if ctaId == nil and type(GetPlayerIdentifier) == "function" then
            local resolved = GetPlayerIdentifier(pid)
            if type(resolved) == "string" and resolved ~= "" then
                ctaId = resolved
            end
        end
        activeSessions[pid] = nil
        activeCtaByPid[pid] = nil
        if dbReady and ctaId ~= nil and persistedIdentities[ctaId] and not hasActivePidForCta(ctaId) then
            lockedCharacters[ctaId] = nil
            grantedIdentities[ctaId] = nil
            persistedIdentities[ctaId] = nil
        end
    end
end)

exports("IsEnabled", function()
    return CreatorConfig.enabled == true
end)

exports("SetEnabled", function(enabled)
    local invoker = type(GetInvokingResource) == "function" and GetInvokingResource() or nil
    if invoker ~= nil and invoker ~= GetCurrentResourceName() then
        return CreatorConfig.enabled == true
    end
    CreatorConfig.enabled = (enabled == true)
    GlobalState.creator_addon_enabled = CreatorConfig.enabled
    return CreatorConfig.enabled
end)

exports("IsSessionActive", function(src)
    local pid = parsePlayerId(src)
    return pid ~= nil and activeSessions[pid] == true
end)

exports("IsCharacterLocked", function(src)
    return isLocked(src)
end)

exports("BeginCreator", function(src)
    local ok, msg = beginCreator(src)
    return { ok = ok, message = msg }
end)

exports("CompleteCreator", function(src, firstName, lastName, pedModel)
    local ok, msg = completeCreator(src)
    return { ok = ok, message = msg }
end)

exports("GetCreatorConfig", function()
    return CreatorConfig
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-character-creator" then
        local persisted = initCreatorDb()
        GlobalState.creator_addon_enabled = CreatorConfig.enabled
        if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
            lib.callback.register("americasm:creator:status", function(src)
                return {
                    enabled = CreatorConfig.enabled == true,
                    locked = isLocked(src),
                    city = CreatorConfig.defaultCity,
                }
            end)
            lib.callback.register("americasm:creator:submit", function(src, firstName, lastName, pedModel)
                local pid = parsePlayerId(src)
                if pid == nil or (type(lib) == "table" and type(lib.throttle) == "function" and not lib.throttle("creator", pid, 3, 0.5)) then
                    return { ok = false, message = "Slow down." }
                end
                local ok, msg = completeCreator(pid)
                return { ok = ok, message = msg }
            end)
        end
        print("americasm-character-creator v2 ready (sqlite=" .. tostring(persisted) .. ", RP-lock + solo routing bucket + one-time starter grant)")
    end
end)
