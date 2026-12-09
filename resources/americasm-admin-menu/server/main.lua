-- Server-authoritative staff command & menu controller (/noclip, /spectate, /tpwp, /heal, /dv, /car).
-- Strictly gated via `americasm-permissions` (`admin.*`), fail-closed, with zero client self-elevation.

local noclipActive = {}    -- [playerId] = true
local spectateTarget = {}  -- [playerId] = targetPlayerId
local auditLog = {}        -- ring buffer of recent staff actions

local function parsePlayerId(raw)
    local n = tonumber(raw)
    if not AdminIsFiniteNumber(n) then
        return nil
    end
    local pid = math.floor(n)
    if pid < 1 or pid > 65535 then
        return nil
    end
    return pid
end

local function parseCoord(raw)
    local n = tonumber(raw)
    if not AdminIsFiniteNumber(n) then
        return nil
    end
    if math.abs(n) > AdminMenuConfig.maxTeleportCoord then
        return nil
    end
    return n
end

local function requireAdminPermission(src, perm)
    -- Server console (src == 0) is trusted; all network clients MUST pass americasm-permissions or native ACE (fail-closed).
    if src == 0 then
        return true
    end
    local pid = parsePlayerId(src)
    if pid == nil or type(perm) ~= "string" or perm == "" then
        return false
    end
    if exports["americasm-permissions"] ~= nil then
        local ok, allowed = pcall(function()
            return exports["americasm-permissions"]:IsAllowed(pid, perm)
        end)
        if ok and allowed == true then
            return true
        end
    elseif type(IsPlayerAceAllowed) == "function" then
        local ok, allowed = pcall(IsPlayerAceAllowed, pid, perm)
        if ok and allowed == true then
            return true
        end
    end
    return false
end

local function appendAudit(actorSrc, action, detail)
    auditLog[#auditLog + 1] = {
        at = os.time(),
        actor = actorSrc,
        action = tostring(action),
        detail = AdminEscapeJson(detail),
    }
    if #auditLog > AdminMenuConfig.maxAuditEntries then
        table.remove(auditLog, 1)
    end
end

local function notifyStaff(src, msg)
    local pid = parsePlayerId(src)
    if pid ~= nil then
        TriggerClientEvent("cta:ui:chatMessage", pid, "AdminMenu", tostring(msg))
    end
end

local function executeAdminAction(src, action, args)
    if not AdminMenuConfig.enabled then
        return false, "admin menu is disabled"
    end
    local perm = AdminMenuConfig.actionPermissions[action]
    if perm == nil then
        return false, "unknown admin action"
    end
    if not requireAdminPermission(src, perm) then
        appendAudit(src, "denied:" .. action, "missing " .. perm)
        return false, "missing permission: " .. perm
    end

    local actorPid = parsePlayerId(src)
    args = (type(args) == "table") and args or {}

    if action == "noclip" then
        if actorPid == nil then
            return false, "noclip requires an in-game player"
        end
        local nextState = not (noclipActive[actorPid] == true)
        noclipActive[actorPid] = nextState or nil
        SetStateBag("player:" .. tostring(actorPid), "admin:noclip", nextState, true)
        TriggerClientEvent("cta:adminmenu:setNoclip", actorPid, nextState)
        appendAudit(actorPid, "noclip", nextState and "on" or "off")
        return true, "Noclip " .. (nextState and "ENABLED" or "DISABLED") .. "."
    end

    if action == "spectate" then
        if actorPid == nil then
            return false, "spectate requires an in-game player"
        end
        local arg1 = args[1]
        if arg1 == nil or string.lower(tostring(arg1)) == "off" then
            spectateTarget[actorPid] = nil
            SetStateBag("player:" .. tostring(actorPid), "admin:spectate", 0, true)
            TriggerClientEvent("cta:adminmenu:setSpectate", actorPid, 0)
            appendAudit(actorPid, "spectate", "off")
            return true, "Stopped spectating."
        end
        local targetPid = parsePlayerId(arg1)
        if targetPid == nil or targetPid == actorPid then
            return false, "invalid spectate target player id"
        end
        spectateTarget[actorPid] = targetPid
        SetStateBag("player:" .. tostring(actorPid), "admin:spectate", targetPid, true)
        TriggerClientEvent("cta:adminmenu:setSpectate", actorPid, targetPid)
        appendAudit(actorPid, "spectate", "target=#" .. tostring(targetPid))
        return true, "Spectating player #" .. tostring(targetPid) .. "."
    end

    if action == "tpwp" then
        if actorPid == nil then
            return false, "tpwp requires an in-game player"
        end
        local x = parseCoord(args[1])
        local y = parseCoord(args[2])
        local z = parseCoord(args[3])
        if x == nil or y == nil or z == nil then
            return false, "usage: /tpwp <x> <y> <z> (finite coordinates within +/-16000)"
        end
        TriggerClientEvent("cta:adminmenu:teleport", actorPid, { x = x, y = y, z = z })
        appendAudit(actorPid, "tpwp", string.format("%.1f,%.1f,%.1f", x, y, z))
        return true, string.format("Teleported to %.1f, %.1f, %.1f.", x, y, z)
    end

    if action == "heal" then
        local targetPid = parsePlayerId(args[1]) or actorPid
        if targetPid == nil then
            return false, "usage: /heal [player_id]"
        end
        if exports["americasm-death-respawn"] ~= nil then
            pcall(function()
                if exports["americasm-death-respawn"]:IsDowned(targetPid) then
                    exports["americasm-death-respawn"]:RevivePlayer(0, targetPid)
                end
            end)
        end
        if type(SetPlayerHealth) == "function" then
            pcall(SetPlayerHealth, targetPid, 100.0)
        end
        TriggerClientEvent("cta:adminmenu:heal", targetPid, { by = src })
        appendAudit(src, "heal", "target=#" .. tostring(targetPid))
        return true, "Healed player #" .. tostring(targetPid) .. "."
    end

    if action == "dv" then
        if actorPid == nil then
            return false, "dv requires an in-game player"
        end
        TriggerClientEvent("cta:adminmenu:deleteVehicle", actorPid, {})
        appendAudit(actorPid, "dv", "nearby")
        return true, "Requested deletion of current/nearby vehicle."
    end

    if action == "car" then
        if actorPid == nil then
            return false, "car requires an in-game player"
        end
        local model = AdminSanitizeVehicleModel(args[1])
        if model == nil then
            return false, "usage: /car <model> (alphanumeric/underscore/dash, 2-48 chars)"
        end
        local spawnedNetId = nil
        if type(SpawnServerVehicle) == "function" and type(GetPlayerCoords) == "function" then
            local px, py, pz = GetPlayerCoords(actorPid)
            if px ~= nil then
                local okSpawn, netId = pcall(SpawnServerVehicle, model, px + 2.5, py, pz, 0.0, {
                    plate = "STAFF" .. tostring(actorPid % 1000),
                    persist = false,
                })
                if okSpawn and type(netId) == "number" and netId > 0 then
                    spawnedNetId = netId
                end
            end
        end
        TriggerClientEvent("cta:adminmenu:spawnVehicle", actorPid, { model = model, net_id = spawnedNetId })
        appendAudit(actorPid, "car", model)
        return true, "Spawned admin vehicle '" .. model .. "'."
    end

    return false, "unsupported admin action"
end

local function registerStaffCommand(name)
    RegisterCommand(name, function(src, args)
        local ok, msg = executeAdminAction(src, name, args)
        notifyStaff(src, ok and msg or ("[DENIED] " .. tostring(msg)))
    end, true)
end

registerStaffCommand("noclip")
registerStaffCommand("spectate")
registerStaffCommand("tpwp")
registerStaffCommand("heal")
-- Use /admindv so americasm-vehicles remains the sole owner of player /dv (zero command collision).
RegisterCommand("admindv", function(src, args)
    local ok, msg = executeAdminAction(src, "dv", args)
    notifyStaff(src, ok and msg or ("[DENIED] " .. tostring(msg)))
end, true)
registerStaffCommand("car")

-- Client UI menu actions MUST re-verify server permissions (zero client self-elevation).
RegisterNetEvent("cta:adminmenu:action", function(action, args)
    local pid = parsePlayerId(source)
    if pid == nil or type(action) ~= "string" then
        return
    end
    local ok, msg = executeAdminAction(pid, action, args)
    notifyStaff(pid, ok and msg or ("[DENIED] " .. tostring(msg)))
end)

AddEventHandler("playerDropped", function(playerId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid ~= nil then
        noclipActive[pid] = nil
        spectateTarget[pid] = nil
    end
end)

exports("ExecuteAction", function(src, action, args)
    -- src == 0 means the trusted server console, but only on the real console/engine path:
    -- another resource calling this export must not borrow console rights.
    local invoker = type(GetInvokingResource) == "function" and GetInvokingResource() or nil
    if src == 0 and invoker ~= nil and invoker ~= GetCurrentResourceName() then
        return { ok = false, message = "console actions cannot be invoked by another resource" }
    end
    local ok, msg = executeAdminAction(src, action, args)
    return { ok = ok, message = msg }
end)

exports("IsNoclipActive", function(src)
    local pid = parsePlayerId(src)
    return pid ~= nil and noclipActive[pid] == true
end)

exports("GetSpectateTarget", function(src)
    local pid = parsePlayerId(src)
    return (pid ~= nil and spectateTarget[pid]) or 0
end)

exports("GetAuditLog", function()
    return auditLog
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-admin-menu" then
        GlobalState.admin_menu_addon_enabled = AdminMenuConfig.enabled
        if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
            lib.callback.register("americasm:adminmenu:status", function(src)
                local allowed = requireAdminPermission(src, "admin.noclip")
                    or requireAdminPermission(src, "admin.heal")
                if not allowed then
                    return { ok = false, error = "missing admin permission" }
                end
                return {
                    ok = true,
                    players = (type(GetPlayersCount) == "function" and GetPlayersCount()) or 0,
                    noclip = noclipActive[src] == true,
                    spectateTarget = spectateTarget[src] or 0,
                    auditCount = #auditLog,
                }
            end)
        end
        print("americasm-admin-menu v2 ready (/noclip, /spectate, /tpwp, /heal, /admindv, /car, F9/F10 NUI menu)")
    end
end)
