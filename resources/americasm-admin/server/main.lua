-- Restricted server-side admin command suite (/tp, /bring, /freeze, /kick, /ban, /givecash, /time, /weather, /announce).

local actionCount = 0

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

local function replyAdmin(src, msg)
    if src and src > 0 then
        TriggerClientEvent("cta:ui:chatMessage", src, "Admin", tostring(msg))
    end
end

local function requireAdminPermission(src, cmdName)
    if src == 0 then
        return true
    end
    local pid = parsePlayerId(src)
    if pid == nil then
        return false
    end
    local perm = "command." .. cmdName
    if lib.isAllowed(pid, perm) then
        return true
    end
    replyAdmin(pid, "[DENIED] Missing permission: " .. perm)
    return false
end

-- Rank hierarchy (same ladder as americasm-permissions /setgroup): staff may only act on
-- strictly lower-ranked players, or on themselves. The real console (src == 0) is unrestricted,
-- and groups outside this ladder (operator-defined) are not ranked.
local GROUP_RANK = {
    user = 10,
    vip = 20,
    police = 30,
    ems = 30,
    mod = 50,
    admin = 80,
    owner = 100,
}

local function groupRankOf(pid)
    local ok, group = pcall(function()
        return exports["americasm-permissions"]:GetGroup(pid)
    end)
    if not ok then
        return nil
    end
    return GROUP_RANK[group]
end

local function isPlayerOnline(pid)
    if type(GetPlayers) ~= "function" then
        return true
    end
    for _, raw in ipairs(GetPlayers()) do
        if tonumber(raw) == pid then
            return true
        end
    end
    return false
end

local function canActOnTarget(src, tid)
    -- Never act on an id that is not connected: no stale state bags, bans or "kicked" broadcasts.
    if not isPlayerOnline(tid) then
        replyAdmin(src, "[DENIED] Player #" .. tostring(tid) .. " is not online.")
        return false
    end
    if src == 0 or src == tid or exports["americasm-permissions"] == nil then
        return true
    end
    local actor = parsePlayerId(src)
    local actorRank = actor ~= nil and groupRankOf(actor) or nil
    local targetRank = groupRankOf(tid)
    -- Operator-defined groups are outside the ladder: the permission check alone decides.
    if actorRank == nil or targetRank == nil or actorRank > targetRank then
        return true
    end
    replyAdmin(src, "[DENIED] Target #" .. tostring(tid) .. " has an equal or higher rank.")
    return false
end

local function recordAdminAction(adminSrc, action, target, detail)
    actionCount = actionCount + 1
    GlobalState.admin_last_action = tostring(action) .. ":" .. tostring(target) .. ":" .. tostring(detail)
    print("[ADMIN #" .. tostring(adminSrc) .. "] " .. tostring(action) .. " target=" .. tostring(target) .. " detail=" .. tostring(detail))
end

local function sanitizeAdminText(raw, maxLen)
    local s = string.gsub(tostring(raw or ""), "[%c]", " ")
    s = string.gsub(s, "^%s+", "")
    s = string.gsub(s, "%s+$", "")
    local limit = maxLen or 200
    if #s > limit then
        s = string.sub(s, 1, limit)
    end
    return s
end

local function joinTail(args, startIndex)
    if type(args) ~= "table" then
        return ""
    end
    local parts = {}
    for i = startIndex, #args do
        parts[#parts + 1] = tostring(args[i])
    end
    return sanitizeAdminText(table.concat(parts, " "), 256)
end

-- /tp <player_id> <x> <y> <z>
RegisterCommand("tp", function(src, args)
    if not requireAdminPermission(src, "tp") then
        return
    end
    local tid = parsePlayerId(args and args[1])
    local x = tonumber(args and args[2])
    local y = tonumber(args and args[3])
    local z = tonumber(args and args[4])
    if tid == nil or not isFiniteInRange(x, -16000.0, 16000.0) or not isFiniteInRange(y, -16000.0, 16000.0) or not isFiniteInRange(z, -500.0, 5000.0) then
        replyAdmin(src, "Usage: /tp <player_id> <x> <y> <z> (finite world coordinates within +/-16000 XY, -500..5000 Z)")
        return
    end
    if not canActOnTarget(src, tid) then
        return
    end
    if type(SetPlayerCoords) == "function" then
        SetPlayerCoords(tid, x, y, z)
    end
    TriggerClientEvent("admin:tp", tid, { x = x, y = y, z = z })
    recordAdminAction(src, "tp", "#" .. tostring(tid), string.format("%.1f,%.1f,%.1f", x, y, z))
    replyAdmin(src, string.format("Teleported #%d to (%.1f, %.1f, %.1f).", tid, x, y, z))
end, true)

-- /bring <player_id> [dest_player_id]
RegisterCommand("bring", function(src, args)
    if not requireAdminPermission(src, "bring") then
        return
    end
    local tid = parsePlayerId(args and args[1])
    if tid == nil then
        replyAdmin(src, "Usage: /bring <player_id> [dest_player_id]")
        return
    end
    if not canActOnTarget(src, tid) then
        return
    end
    local destId = (args and args[2] ~= nil) and parsePlayerId(args[2]) or parsePlayerId(src)
    if destId == nil then
        replyAdmin(src, "Invalid destination player id.")
        return
    end
    local x, y, z = GetPlayerCoords(destId)
    if x == nil then
        replyAdmin(src, "Destination player #" .. tostring(destId) .. " coordinates unavailable.")
        return
    end
    if type(SetPlayerCoords) == "function" then
        SetPlayerCoords(tid, x, y, z)
    end
    TriggerClientEvent("admin:tp", tid, { x = x, y = y, z = z })
    recordAdminAction(src, "bring", "#" .. tostring(tid), "to #" .. tostring(destId))
    replyAdmin(src, "Brought #" .. tostring(tid) .. " to #" .. tostring(destId) .. ".")
end, true)

-- /freeze <player_id> [on|off]
RegisterCommand("freeze", function(src, args)
    if not requireAdminPermission(src, "freeze") then
        return
    end
    local tid = parsePlayerId(args and args[1])
    if tid == nil then
        replyAdmin(src, "Usage: /freeze <player_id> [on|off]")
        return
    end
    if not canActOnTarget(src, tid) then
        return
    end
    local bag = "player:" .. tostring(tid)
    local flagArg = args and args[2] and string.lower(tostring(args[2])) or nil
    local frozen
    if flagArg == "on" or flagArg == "true" or flagArg == "1" then
        frozen = true
    elseif flagArg == "off" or flagArg == "false" or flagArg == "0" then
        frozen = false
    else
        frozen = not (GetStateBag(bag, "admin:frozen") == true)
    end
    SetStateBag(bag, "admin:frozen", frozen, true)
    TriggerClientEvent("admin:freeze", tid, frozen)
    recordAdminAction(src, "freeze", "#" .. tostring(tid), frozen and "on" or "off")
    replyAdmin(src, "Player #" .. tostring(tid) .. " freeze=" .. (frozen and "ON" or "OFF"))
end, true)

-- /kick <player_id> [reason...]
RegisterCommand("kick", function(src, args)
    if not requireAdminPermission(src, "kick") then
        return
    end
    local tid = parsePlayerId(args and args[1])
    if tid == nil then
        replyAdmin(src, "Usage: /kick <player_id> [reason]")
        return
    end
    if not canActOnTarget(src, tid) then
        return
    end
    local reason = joinTail(args, 2)
    if reason == "" then
        reason = "Kicked by administrator"
    end
    if type(DropPlayer) == "function" then
        DropPlayer(tid, reason)
    end
    TriggerEvent("cta:admin:kickRequest", tid, reason, src)
    TriggerClientEvent("cta:ui:chatMessage", -1, "Admin", "Player #" .. tostring(tid) .. " kicked: " .. reason)
    recordAdminAction(src, "kick", "#" .. tostring(tid), reason)
end, true)

-- /ban <player_id> [reason...]
RegisterCommand("ban", function(src, args)
    if not requireAdminPermission(src, "ban") then
        return
    end
    local tid = parsePlayerId(args and args[1])
    if tid == nil then
        replyAdmin(src, "Usage: /ban <player_id> [reason]")
        return
    end
    if not canActOnTarget(src, tid) then
        return
    end
    local reason = joinTail(args, 2)
    if reason == "" then
        reason = "Banned by administrator"
    end
    if type(BanPlayer) == "function" then
        BanPlayer(tid, reason)
    end
    TriggerEvent("cta:admin:banRequest", tid, reason, src)
    TriggerClientEvent("cta:ui:chatMessage", -1, "Admin", "Player #" .. tostring(tid) .. " banned: " .. reason)
    recordAdminAction(src, "ban", "#" .. tostring(tid), reason)
end, true)

-- /givecash <player_id> <amount>
RegisterCommand("givecash", function(src, args)
    if not requireAdminPermission(src, "givecash") then
        return
    end
    local tid = parsePlayerId(args and args[1])
    local amount = tonumber(args and args[2])
    if tid == nil or not isFiniteInRange(amount, AdminConfig.minGiveCash, AdminConfig.maxGiveCash) or math.floor(amount) ~= amount then
        replyAdmin(src, "Usage: /givecash <player_id> <integer amount in " .. tostring(AdminConfig.minGiveCash) .. ".." .. tostring(AdminConfig.maxGiveCash) .. ">")
        return
    end
    if not canActOnTarget(src, tid) then
        return
    end
    local amt = math.floor(amount)
    if amt == 0 then
        replyAdmin(src, "Amount must be non-zero.")
        return
    end
    local adjusted = false
    local errMsg = nil
    local econ = nil
    if type(exports) == "table" and type(GetResourceState) == "function"
        and GetResourceState("americasm-economy") == "started" then
        econ = exports["americasm-economy"]
    end
    local viaEconomy = false
    if econ ~= nil then
        -- The economy resource owns balances, state bags and client sync: go through it first.
        local fn = amt > 0 and econ.AddMoney or econ.RemoveMoney
        if type(fn) == "function" then
            local ok, res = pcall(fn, econ, tid, "cash", math.abs(amt))
            if ok then
                viaEconomy = true
                adjusted = res == true or (type(res) == "table" and res.ok == true)
                if not adjusted then
                    errMsg = type(res) == "table" and res.error and tostring(res.error) or nil
                end
            end
        end
    end
    if viaEconomy then
        -- done
    elseif amt > 0 and type(AddPlayerMoney) == "function" then
        local ok, res = pcall(AddPlayerMoney, tid, "cash", amt)
        adjusted = ok and res == true
        if not adjusted then
            errMsg = tostring(res)
        end
    elseif amt < 0 and type(RemovePlayerMoney) == "function" then
        local ok, res = pcall(RemovePlayerMoney, tid, "cash", -amt)
        adjusted = ok and res == true
        if not adjusted then
            errMsg = tostring(res)
        end
    end
    if not adjusted then
        replyAdmin(src, "Failed to adjust cash for #" .. tostring(tid) .. (errMsg and (": " .. errMsg) or "."))
        return
    end
    TriggerEvent("cta:admin:giveCashRequest", tid, amt, src)
    TriggerClientEvent("cta:ui:chatMessage", tid, "Economy", "Admin adjusted your cash by $" .. tostring(amt) .. ".")
    recordAdminAction(src, "givecash", "#" .. tostring(tid), tostring(amt))
    replyAdmin(src, "Adjusted cash for #" .. tostring(tid) .. " by $" .. tostring(amt) .. ".")
end, true)

-- /time <hour> [minute]
RegisterCommand("time", function(src, args)
    if not requireAdminPermission(src, "time") then
        return
    end
    local hour = tonumber(args and args[1])
    local minute = (args and args[2] ~= nil) and tonumber(args[2]) or 0
    if not isFiniteInRange(hour, 0, 23) or math.floor(hour) ~= hour or not isFiniteInRange(minute, 0, 59) or math.floor(minute) ~= minute then
        replyAdmin(src, "Usage: /time <0-23> [0-59]")
        return
    end
    local h = math.floor(hour)
    local m = math.floor(minute)
    GlobalState.world_hour = h
    GlobalState.world_minute = m
    if type(SetWorldTime) == "function" then
        SetWorldTime(h, m)
    end
    TriggerClientEvent("admin:setTime", -1, h, m)
    recordAdminAction(src, "time", "world", string.format("%02d:%02d", h, m))
    replyAdmin(src, string.format("World clock set to %02d:%02d.", h, m))
end, true)

-- /weather <type>
RegisterCommand("weather", function(src, args)
    if not requireAdminPermission(src, "weather") then
        return
    end
    local weather = args and args[1] and string.upper(tostring(args[1])) or ""
    if not IsValidWeather(weather) then
        replyAdmin(src, "Invalid weather. Valid: EXTRASUNNY, CLEAR, CLOUDS, FOGGY, OVERCAST, RAIN, THUNDER.")
        return
    end
    GlobalState.world_weather = weather
    if type(SetWorldWeather) == "function" then
        SetWorldWeather(weather)
    end
    TriggerClientEvent("admin:setWeather", -1, weather)
    recordAdminAction(src, "weather", "world", weather)
    replyAdmin(src, "World weather set to " .. weather .. ".")
end, true)

-- /announce <message...>
RegisterCommand("announce", function(src, args)
    if not requireAdminPermission(src, "announce") then
        return
    end
    local msg = joinTail(args, 1)
    if msg == "" then
        replyAdmin(src, "Usage: /announce <message>")
        return
    end
    if #msg > 256 then
        msg = string.sub(msg, 1, 256)
    end
    GlobalState.last_announcement = msg
    TriggerClientEvent("admin:announce", -1, msg)
    TriggerClientEvent("cta:ui:chatMessage", -1, "ANNOUNCEMENT", msg)
    recordAdminAction(src, "announce", "all", msg)
end, true)

exports("getAdminActionCount", function()
    return actionCount
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-admin" then
        print("americasm-admin ready (9 restricted commands: /tp /bring /freeze /kick /ban /givecash /time /weather /announce)")
    end
end)
