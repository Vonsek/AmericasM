-- Server-authoritative ACE-style group hierarchy & principal permission engine.

local playerGroups = {}     -- [playerId] = "user" | "vip" | "ems" | "police" | "mod" | "admin" | "owner"
local playerPrincipals = {} -- [playerId] = { [principalName] = true }
local dynamicGrants = {}    -- [principalName] = { [perm] = true }
local dynamicDenies = {}    -- [principalName] = { [perm] = true }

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

local function getPrimaryGroup(pid)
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
    return false
end

local function setGroup(playerId, groupName)
    local pid = math.floor(tonumber(playerId) or 0)
    local grp = NormalizeGroupName(groupName)
    if pid <= 0 or grp == nil then
        return false
    end
    playerGroups[pid] = grp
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
    return true
end

local function removePrincipal(playerId, principal)
    local pid = math.floor(tonumber(playerId) or 0)
    if pid <= 0 or type(principal) ~= "string" or not playerPrincipals[pid] then
        return false
    end
    local clean = string.lower(string.gsub(principal, "%s+", ""))
    playerPrincipals[pid][clean] = nil
    return true
end

RegisterCommand("setgroup", function(src, args)
    if src ~= 0 then
        local actorPid = parsePlayerId(src)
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
    if setGroup(target, groupName) then
        if src and src > 0 then
            TriggerClientEvent("cta:ui:chatMessage", src, "Permissions", "Assigned #" .. tostring(target) .. " to group '" .. tostring(groupName) .. "'.")
        end
    elseif src and src > 0 then
        TriggerClientEvent("cta:ui:chatMessage", src, "Permissions", "Invalid group name.")
    end
end, true)

RegisterCommand("mygroup", function(src, args)
    local pid = math.floor(tonumber(src) or 0)
    if pid > 0 then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Permissions", "Your active group is: " .. getPrimaryGroup(pid))
    end
end, false)

AddEventHandler("playerDropped", function(playerId)
    local pid = math.floor(tonumber(playerId) or tonumber(source) or 0)
    if pid > 0 then
        playerGroups[pid] = nil
        playerPrincipals[pid] = nil
    end
end)

exports("IsAllowed", function(src, perm)
    return isAllowed(src, perm)
end)

exports("SetGroup", function(src, groupName)
    return setGroup(src, groupName)
end)

exports("GetGroup", function(src)
    return getPrimaryGroup(math.floor(tonumber(src) or 0))
end)

exports("AddPrincipal", function(src, principal)
    return addPrincipal(src, principal)
end)

exports("RemovePrincipal", function(src, principal)
    return removePrincipal(src, principal)
end)

exports("GrantPermission", function(principal, perm)
    if type(principal) ~= "string" or type(perm) ~= "string" or principal == "" or perm == "" then
        return false
    end
    local key = string.lower(principal)
    dynamicGrants[key] = dynamicGrants[key] or {}
    dynamicGrants[key][perm] = true
    if dynamicDenies[key] then
        dynamicDenies[key][perm] = nil
    end
    return true
end)

exports("DenyPermission", function(principal, perm)
    if type(principal) ~= "string" or type(perm) ~= "string" or principal == "" or perm == "" then
        return false
    end
    local key = string.lower(principal)
    dynamicDenies[key] = dynamicDenies[key] or {}
    dynamicDenies[key][perm] = true
    return true
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-permissions" then
        GlobalState.permissions_ready = true
        print("americasm-permissions ready (owner/admin/mod/police/ems/vip/user ACE hierarchy)")
    end
end)
