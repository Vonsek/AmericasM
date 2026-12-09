-- Server-authoritative ACE-style group hierarchy, native AceEngine bridge & SQLite persistence.

local playerGroups = {}     -- [playerId] = "user" | "vip" | "ems" | "police" | "mod" | "admin" | "owner"
local playerPrincipals = {} -- [playerId] = { [principalName] = true }
local dynamicGrants = {}    -- [principalName] = { [perm] = true }
local dynamicDenies = {}    -- [principalName] = { [perm] = true }
local defaultGroupCid = {}  -- [playerId] = cta id whose DB lookup found no group row (perm-02 cache)
local dbReady = false

local function isFiniteInRange(n, lo, hi)
    return type(n) == "number" and n == n and n >= lo and n <= hi
end

local function parsePlayerId(raw)
    local n = tonumber(raw)
    if not isFiniteInRange(n, 1, 65535) or math.floor(n) ~= n then
        return nil
    end
    return math.floor(n)
end

local function resolveIdentifier(pid)
    if type(GetPlayerIdentifier) ~= "function" then
        return nil
    end
    local cid = GetPlayerIdentifier(pid)
    if type(cid) == "string" and cid ~= "" then
        return cid
    end
    return nil
end

local function initPermissionsDb()
    if type(DbExecute) ~= "function" or type(DbQuery) ~= "function" then
        dbReady = false
        return false
    end
    local ok = pcall(
        DbExecute,
        "CREATE TABLE IF NOT EXISTS res_americasm_permissions_groups (owner_cta_id TEXT PRIMARY KEY, group_name TEXT NOT NULL, updated_at INTEGER NOT NULL)",
        {}
    )
    dbReady = ok == true
    return dbReady
end

local function loadPersistedGroup(pid)
    if not dbReady then
        return nil
    end
    local cid = resolveIdentifier(pid)
    if cid == nil then
        return nil
    end
    local ok, rows = pcall(
        DbQuery,
        "SELECT group_name FROM res_americasm_permissions_groups WHERE owner_cta_id = ?",
        { cid }
    )
    if ok and type(rows) == "table" and type(rows[1]) == "table" then
        local grp = NormalizeGroupName(rows[1].group_name)
        if grp ~= nil then
            playerGroups[pid] = grp
            return grp
        end
    end
    if ok and type(rows) == "table" then
        -- No usable row: this identity has the default group until a mutation says otherwise.
        defaultGroupCid[pid] = cid
    end
    return nil
end

local function persistGroup(pid, grp)
    if not dbReady then
        return
    end
    local cid = resolveIdentifier(pid)
    if cid == nil then
        return
    end
    pcall(
        DbExecute,
        "INSERT OR REPLACE INTO res_americasm_permissions_groups (owner_cta_id, group_name, updated_at) VALUES (?, ?, ?)",
        { cid, grp, os.time() }
    )
end

local function seedNativeAceGroups()
    if type(AddAce) ~= "function" or type(AddPrincipal) ~= "function" then
        return
    end
    for grpName, def in pairs(PermissionsConfig.groups) do
        local principal = "group." .. tostring(grpName)
        if type(def.inherits) == "table" then
            for i = 1, #def.inherits do
                pcall(AddPrincipal, principal, "group." .. tostring(def.inherits[i]))
            end
        end
        if type(def.permissions) == "table" then
            for i = 1, #def.permissions do
                pcall(AddAce, principal, tostring(def.permissions[i]), true)
            end
        end
    end
end

local function syncNativePlayerGroup(pid, prevGrp, nextGrp)
    if type(AddPrincipal) ~= "function" then
        return
    end
    local cid = resolveIdentifier(pid)
    if cid == nil then
        return
    end
    local identPrincipal = "identifier." .. cid
    if prevGrp ~= nil and prevGrp ~= nextGrp and type(RemovePrincipal) == "function" then
        pcall(RemovePrincipal, identPrincipal, "group." .. prevGrp)
    end
    pcall(AddPrincipal, identPrincipal, "group." .. nextGrp)
end

local function getPrimaryGroup(pid)
    if playerGroups[pid] == nil and pid > 0 then
        local cached = defaultGroupCid[pid]
        if cached == nil or cached ~= resolveIdentifier(pid) then
            loadPersistedGroup(pid)
        end
    end
    return playerGroups[pid] or PermissionsConfig.defaultGroup
end

local function collectAllPrincipals(pid)
    local result = {}
    local queue = {}
    local function enqueue(name)
        if type(name) == "string" and name ~= "" and not result[name] then
            result[name] = true
            queue[#queue + 1] = name
        end
    end

    enqueue("player:" .. tostring(pid))
    enqueue(getPrimaryGroup(pid))
    if playerPrincipals[pid] then
        for principal, enabled in pairs(playerPrincipals[pid]) do
            if enabled then
                enqueue(principal)
            end
        end
    end

    local head = 1
    while head <= #queue do
        local cur = queue[head]
        head = head + 1
        local def = PermissionsConfig.groups[cur]
        if def and type(def.inherits) == "table" then
            for i = 1, #def.inherits do
                enqueue(def.inherits[i])
            end
        end
    end
    return result
end

local function isAllowed(playerId, permission)
    local pid = math.floor(tonumber(playerId) or 0)
    if pid <= 0 or type(permission) ~= "string" or permission == "" then
        return false
    end
    local principals = collectAllPrincipals(pid)

    -- Explicit deny overrides allow across any inherited principal.
    for principal in pairs(principals) do
        local denies = dynamicDenies[principal]
        if denies then
            for rule, active in pairs(denies) do
                if active and MatchesAcePermission(rule, permission) then
                    return false
                end
            end
        end
    end

    for principal in pairs(principals) do
        local grants = dynamicGrants[principal]
        if grants then
            for rule, active in pairs(grants) do
                if active and MatchesAcePermission(rule, permission) then
                    return true
                end
            end
        end
        local def = PermissionsConfig.groups[principal]
        if def and type(def.permissions) == "table" then
            for i = 1, #def.permissions do
                if MatchesAcePermission(def.permissions[i], permission) then
                    return true
                end
            end
        end
    end

    if type(IsPlayerAceAllowed) == "function" then
        local ok, allowed = pcall(IsPlayerAceAllowed, pid, permission)
        if ok and allowed == true then
            return true
        end
    end

    return false
end

local function setGroup(playerId, groupName)
    local pid = math.floor(tonumber(playerId) or 0)
    local grp = NormalizeGroupName(groupName)
    if pid <= 0 or grp == nil then
        return false
    end
    local prevGrp = playerGroups[pid]
    playerGroups[pid] = grp
    defaultGroupCid[pid] = nil
    syncNativePlayerGroup(pid, prevGrp, grp)
    persistGroup(pid, grp)
    SetStateBag("player:" .. tostring(pid), "perms:group", grp, true)
    TriggerClientEvent("cta:perms:groupUpdated", pid, grp)
    return true
end

local function addPrincipal(playerId, principal)
    local pid = math.floor(tonumber(playerId) or 0)
    if pid <= 0 or type(principal) ~= "string" or principal == "" then
        return false
    end
    local clean = string.lower(string.gsub(principal, "%s+", ""))
    playerPrincipals[pid] = playerPrincipals[pid] or {}
    playerPrincipals[pid][clean] = true
    local cid = resolveIdentifier(pid)
    if cid ~= nil and type(AddPrincipal) == "function" then
        local target = string.find(clean, ".", 1, true) and clean or ("group." .. clean)
        pcall(AddPrincipal, "identifier." .. cid, target)
    end
    return true
end

local function removePrincipal(playerId, principal)
    local pid = math.floor(tonumber(playerId) or 0)
    if pid <= 0 or type(principal) ~= "string" or not playerPrincipals[pid] then
        return false
    end
    local clean = string.lower(string.gsub(principal, "%s+", ""))
    playerPrincipals[pid][clean] = nil
    local cid = resolveIdentifier(pid)
    if cid ~= nil and type(RemovePrincipal) == "function" then
        local target = string.find(clean, ".", 1, true) and clean or ("group." .. clean)
        pcall(RemovePrincipal, "identifier." .. cid, target)
    end
    return true
end

local GROUP_RANK = {
    user = 10,
    vip = 20,
    police = 30,
    ems = 30,
    mod = 50,
    admin = 80,
    owner = 100,
}

RegisterCommand("setgroup", function(src, args)
    local actorPid = nil
    if src ~= 0 then
        actorPid = parsePlayerId(src)
        if actorPid == nil or not isAllowed(actorPid, "command.setgroup") then
            if actorPid ~= nil then
                TriggerClientEvent("cta:ui:chatMessage", actorPid, "Permissions", "[DENIED] Missing permission: command.setgroup")
            end
            return
        end
    end
    local target = parsePlayerId(args and args[1])
    local groupName = args and args[2]
    if target == nil or type(groupName) ~= "string" then
        if src and src > 0 then
            TriggerClientEvent("cta:ui:chatMessage", src, "Permissions", "Usage: /setgroup <player_id> <owner|admin|mod|police|ems|vip|user>")
        end
        return
    end
    local desiredGroup = NormalizeGroupName(groupName)
    if desiredGroup == nil then
        if src and src > 0 then
            TriggerClientEvent("cta:ui:chatMessage", src, "Permissions", "Invalid group name.")
        end
        return
    end
    -- Enforce strict rank hierarchy for non-console callers to prevent privilege escalation
    -- (e.g., an admin promoting themselves to owner or demoting an owner).
    if src ~= 0 then
        local actorGroup = getPrimaryGroup(actorPid)
        local targetGroup = getPrimaryGroup(target)
        local actorRank = GROUP_RANK[actorGroup] or 0
        local targetRank = GROUP_RANK[targetGroup] or 0
        local desiredRank = GROUP_RANK[desiredGroup] or 0
        local allowed = false
        if actorGroup == "owner" then
            allowed = (targetGroup ~= "owner") or (target == actorPid and desiredGroup == "owner")
        else
            allowed = (actorRank > targetRank) and (actorRank > desiredRank)
        end
        if not allowed then
            TriggerClientEvent("cta:ui:chatMessage", actorPid, "Permissions", "[DENIED] Insufficient rank to assign '" .. desiredGroup .. "' to #" .. tostring(target) .. ".")
            return
        end
    end
    if setGroup(target, desiredGroup) then
        if src and src > 0 then
            TriggerClientEvent("cta:ui:chatMessage", src, "Permissions", "Assigned #" .. tostring(target) .. " to group '" .. tostring(desiredGroup) .. "'.")
        end
    elseif src and src > 0 then
        TriggerClientEvent("cta:ui:chatMessage", src, "Permissions", "Invalid group name.")
    end
end, true)

RegisterCommand("mygroup", function(src, _args)
    local pid = math.floor(tonumber(src) or 0)
    if pid > 0 then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Permissions", "Your active group is: " .. getPrimaryGroup(pid))
    end
end, false)

AddEventHandler("playerJoining", function(playerId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid ~= nil then
        local grp = loadPersistedGroup(pid) or PermissionsConfig.defaultGroup
        syncNativePlayerGroup(pid, nil, grp)
        SetStateBag("player:" .. tostring(pid), "perms:group", grp, true)
    end
end)

AddEventHandler("playerDropped", function(playerId)
    local pid = math.floor(tonumber(playerId) or tonumber(source) or 0)
    if pid > 0 then
        local prevGrp = playerGroups[pid]
        if prevGrp ~= nil and type(RemovePrincipal) == "function" then
            local cid = resolveIdentifier(pid)
            if cid ~= nil then
                pcall(RemovePrincipal, "identifier." .. cid, "group." .. prevGrp)
            end
        end
        playerGroups[pid] = nil
        playerPrincipals[pid] = nil
        defaultGroupCid[pid] = nil
    end
end)

-- Mutating exports refuse calls from other resources unless the operator listed the caller
-- in PermissionsConfig.trustedExportCallers (stops any resource granting itself 'owner').
local function isTrustedExportCaller(exportName)
    local invoker = type(GetInvokingResource) == "function" and GetInvokingResource() or nil
    if invoker == nil or invoker == GetCurrentResourceName() then
        return true
    end
    local trusted = PermissionsConfig.trustedExportCallers
    if type(trusted) == "table" then
        for i = 1, #trusted do
            if trusted[i] == invoker then
                return true
            end
        end
    end
    print("[americasm-permissions] refused " .. exportName .. " from untrusted resource '" .. tostring(invoker) .. "'")
    return false
end

exports("IsAllowed", function(src, perm)
    return isAllowed(src, perm)
end)

exports("SetGroup", function(src, groupName)
    if not isTrustedExportCaller("SetGroup") then
        return false
    end
    return setGroup(src, groupName)
end)

exports("GetGroup", function(src)
    return getPrimaryGroup(math.floor(tonumber(src) or 0))
end)

exports("AddPrincipal", function(src, principal)
    if not isTrustedExportCaller("AddPrincipal") then
        return false
    end
    return addPrincipal(src, principal)
end)

exports("RemovePrincipal", function(src, principal)
    if not isTrustedExportCaller("RemovePrincipal") then
        return false
    end
    return removePrincipal(src, principal)
end)

exports("GrantPermission", function(principal, perm)
    if not isTrustedExportCaller("GrantPermission") then
        return false
    end
    if type(principal) ~= "string" or type(perm) ~= "string" or principal == "" or perm == "" then
        return false
    end
    local key = string.lower(principal)
    dynamicGrants[key] = dynamicGrants[key] or {}
    dynamicGrants[key][perm] = true
    if dynamicDenies[key] then
        dynamicDenies[key][perm] = nil
    end
    if type(AddAce) == "function" then
        local acePrincipal = string.find(key, ".", 1, true) and key or ("group." .. key)
        pcall(AddAce, acePrincipal, perm, true)
    end
    return true
end)

exports("DenyPermission", function(principal, perm)
    if not isTrustedExportCaller("DenyPermission") then
        return false
    end
    if type(principal) ~= "string" or type(perm) ~= "string" or principal == "" or perm == "" then
        return false
    end
    local key = string.lower(principal)
    dynamicDenies[key] = dynamicDenies[key] or {}
    dynamicDenies[key][perm] = true
    if type(AddAce) == "function" then
        local acePrincipal = string.find(key, ".", 1, true) and key or ("group." .. key)
        pcall(AddAce, acePrincipal, perm, false)
    end
    return true
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-permissions" then
        local persisted = initPermissionsDb()
        seedNativeAceGroups()
        GlobalState.permissions_ready = true
        print("americasm-permissions v2 ready (sqlite=" .. tostring(persisted) .. ", native ACE bridge active)")
    end
end)
