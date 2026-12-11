-- Server-authoritative death handling: hospital respawn, plus an optional downed state with a
-- respawn timer and EMS /revive. The downed state is on for every preset by default (shorter
-- timers outside rp-starter); see `rpDownedStateEnabled` in shared/config.lua.

do
    local mode = string.lower(tostring(GetConvar("amdeath_downed_state", tostring(DeathRespawnConfig.rpDownedStateEnabled))))
    if mode == "true" or mode == "on" or mode == "yes" then
        DeathRespawnConfig.rpDownedStateEnabled = true
    elseif mode == "false" or mode == "off" or mode == "no" then
        DeathRespawnConfig.rpDownedStateEnabled = false
    else
        DeathRespawnConfig.rpDownedStateEnabled = IsRoleplayPreset()
    end
    -- Roleplay waits for EMS; on the other presets the downed player is back in play quickly.
    if not IsRoleplayPreset() then
        DeathRespawnConfig.respawnTimerSecs =
            DeathRespawnConfig.freeroamRespawnTimerSecs or DeathRespawnConfig.respawnTimerSecs
        DeathRespawnConfig.bleedoutTimerSecs =
            DeathRespawnConfig.freeroamBleedoutTimerSecs or DeathRespawnConfig.bleedoutTimerSecs
    end
end

local downedPlayers = {} -- [playerId] = { downedAt, canRespawnAt, bleedoutAt, hospital }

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

local function hasMedicalPermission(src)
    if src == 0 then
        return true
    end
    local pid = parsePlayerId(src)
    if pid == nil then
        return false
    end
    if lib.isAllowed(pid, "medical.revive") or lib.isAllowed(pid, "admin.revive") then
        return true
    end
    return false
end

local function clearDownedState(pid)
    downedPlayers[pid] = nil
    SetStateBag("player:" .. tostring(pid), "death:respawnPending", false, false)
    SetStateBag("player:" .. tostring(pid), "player:downed", false, true)
    -- Revived/respawned players are alive again; americasm-spawnmanager gates client respawn
    -- requests on this flag (it is only set to false by playerDied).
    SetStateBag("player:" .. tostring(pid), "spawn:alive", true, true)
end

local function respawnPlayerAtHospital(playerId, forceInstant)
    local pid = parsePlayerId(playerId)
    if pid == nil then
        return false, "invalid player id"
    end
    local entry = downedPlayers[pid]
    local now = os.time()
    if not forceInstant then
        if entry == nil then
            return false, "you are not incapacitated"
        end
        if entry.canRespawnAt == nil then
            return false, "hospital respawn pending"
        end
        if now < entry.canRespawnAt then
            local waitSecs = entry.canRespawnAt - now
            return false, "respawn available in " .. tostring(waitSecs) .. "s"
        end
    end
    local hospital = (entry and entry.hospital) or DeathRespawnConfig.hospitals[1]
    clearDownedState(pid)
    -- Move first: the revive that follows respawns the player where the server last placed them.
    if type(SetPlayerCoords) == "function" then
        SetPlayerCoords(pid, hospital.x, hospital.y, hospital.z, hospital.heading)
    end
    if type(RevivePlayer) == "function" then
        RevivePlayer(pid, 100.0)
    end
    TriggerClientEvent("cta:death:respawnAt", pid, {
        hospitalId = hospital.id,
        label = hospital.label,
        x = hospital.x,
        y = hospital.y,
        z = hospital.z,
        heading = hospital.heading,
    })
    TriggerClientEvent(
        "cta:ui:chatMessage",
        pid,
        "Medical",
        "Respawned at " .. hospital.label .. "."
    )
    return true, hospital
end

local function markPlayerDowned(playerId, x, y, z)
    local pid = parsePlayerId(playerId)
    if pid == nil then
        return false, "invalid player id"
    end
    local hospital = PickNearestHospital(x, y, z)
    if not DeathRespawnConfig.enabled or not DeathRespawnConfig.rpDownedStateEnabled then
        -- Respawn after the game has finished the death (a ped revived mid-fall dies again on
        -- landing), at the hospital nearest to where the player died.
        local pending = { hospital = hospital }
        downedPlayers[pid] = pending
        -- Claim this death without enabling the RP countdown or replicating a new key.
        SetStateBag("player:" .. tostring(pid), "death:respawnPending", true, false)
        SetTimeout(DeathRespawnConfig.freeroamRespawnDelayMs or 3000, function()
            if downedPlayers[pid] == pending then
                respawnPlayerAtHospital(pid, true)
            end
        end)
        return true, hospital
    end
    local now = os.time()
    local entry = {
        downedAt = now,
        canRespawnAt = now + DeathRespawnConfig.respawnTimerSecs,
        bleedoutAt = now + DeathRespawnConfig.bleedoutTimerSecs,
        hospital = hospital,
    }
    downedPlayers[pid] = entry
    SetStateBag("player:" .. tostring(pid), "player:downed", true, true)
    TriggerClientEvent("cta:death:downed", pid, {
        respawnTimerSecs = DeathRespawnConfig.respawnTimerSecs,
        bleedoutTimerSecs = DeathRespawnConfig.bleedoutTimerSecs,
        hospitalLabel = hospital.label,
    })
    -- Send EMS distress ping with coordinates ONLY to EMS/admin responders and the downed patient (never -1).
    if IsFiniteDeathCoord(x) and IsFiniteDeathCoord(y) and IsFiniteDeathCoord(z) then
        local distress = {
            patientId = pid,
            x = x,
            y = y,
            z = z,
            hospitalLabel = hospital.label,
        }
        local sentToPatient = false
        if type(GetPlayers) == "function" then
            local okP, list = pcall(GetPlayers)
            if okP and type(list) == "table" then
                for _, rawTarget in ipairs(list) do
                    local targetPid = parsePlayerId(rawTarget)
                    if targetPid ~= nil and (targetPid == pid or hasMedicalPermission(targetPid)) then
                        TriggerClientEvent("cta:death:emsDistress", targetPid, distress)
                        if targetPid == pid then
                            sentToPatient = true
                        end
                    end
                end
            end
        end
        if not sentToPatient then
            TriggerClientEvent("cta:death:emsDistress", pid, distress)
        end
    end
    TriggerClientEvent(
        "cta:ui:chatMessage",
        pid,
        "Medical",
        "You are incapacitated. Wait for EMS (/revive) or use /respawn in "
            .. tostring(DeathRespawnConfig.respawnTimerSecs)
            .. "s."
    )
    return true, entry
end

local function revivePlayer(medicSrc, targetPlayerId)
    if not hasMedicalPermission(medicSrc) then
        return false, "missing EMS/admin revive permission (medical.revive)"
    end
    local targetPid = parsePlayerId(targetPlayerId)
    if targetPid == nil then
        return false, "invalid target player id"
    end
    if downedPlayers[targetPid] == nil then
        return false, "target player is not downed"
    end
    clearDownedState(targetPid)
    if type(RevivePlayer) == "function" then
        RevivePlayer(targetPid, 100.0)
    end
    TriggerClientEvent("cta:death:revived", targetPid, { by = medicSrc })
    TriggerClientEvent("cta:ui:chatMessage", targetPid, "Medical", "You have been revived by medical personnel.")
    return true, "revived #" .. tostring(targetPid)
end

-- EMS/Admin /revive <player_id>
RegisterCommand("revive", function(src, args)
    local target = parsePlayerId(args and args[1])
    if target == nil then
        local pid = parsePlayerId(src)
        if pid ~= nil then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Medical", "Usage: /revive <player_id>")
        end
        return
    end
    local ok, msg = revivePlayer(src, target)
    local pid = parsePlayerId(src)
    if pid ~= nil then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Medical", ok and msg or ("[DENIED] " .. tostring(msg)))
    end
end, false)

-- /respawn : respects RP respawn countdown unless freeroam instant-respawn mode is active.
RegisterCommand("respawn", function(src, _args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    local ok, res = respawnPlayerAtHospital(pid, false)
    if not ok then
        TriggerClientEvent("cta:ui:chatMessage", pid, "Medical", "[WAIT] " .. tostring(res))
    end
end, false)

RegisterNetEvent("cta:death:requestRespawn", function()
    local pid = parsePlayerId(source)
    if pid ~= nil then
        local ok, res = respawnPlayerAtHospital(pid, false)
        if not ok then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Medical", "[WAIT] " .. tostring(res))
        end
    end
end)

AddEventHandler("playerDied", function(playerId, a, b, c, d, e)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid ~= nil then
        -- Support both V2.2 6-arg `(victimId, killerId, weaponHash, x, y, z)` and legacy 4-arg `(playerId, x, y, z)`.
        local x, y, z
        if d ~= nil and e ~= nil then
            x, y, z = tonumber(c), tonumber(d), tonumber(e)
        else
            x, y, z = tonumber(a), tonumber(b), tonumber(c)
        end
        markPlayerDowned(pid, x, y, z)
    end
end)

OnTick(function(_dtMs)
    if not DeathRespawnConfig.enabled or not DeathRespawnConfig.rpDownedStateEnabled then
        return
    end
    local now = os.time()
    local expired = {}
    for pid, entry in pairs(downedPlayers) do
        if entry.bleedoutAt and now >= entry.bleedoutAt then
            expired[#expired + 1] = pid
        end
    end
    for i = 1, #expired do
        respawnPlayerAtHospital(expired[i], true)
    end
end)

-- A restart during the freeroam delay drops its timer: release the server-only claim, or the
-- Rust fallback would never respawn that player again.
AddEventHandler("onResourceStop", function(resName)
    if resName ~= "americasm-death-respawn" then
        return
    end
    for pid in pairs(downedPlayers) do
        SetStateBag("player:" .. tostring(pid), "death:respawnPending", false, false)
    end
    downedPlayers = {}
end)

AddEventHandler("playerDropped", function(playerId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid ~= nil then
        downedPlayers[pid] = nil
    end
end)

exports("IsDowned", function(src)
    local pid = parsePlayerId(src)
    -- A freeroam death only waits for its hospital respawn (no `downedAt`): not downed.
    local entry = pid ~= nil and downedPlayers[pid] or nil
    return entry ~= nil and entry.downedAt ~= nil
end)

exports("MarkDowned", function(src, x, y, z)
    local ok, res = markPlayerDowned(src, x, y, z)
    return { ok = ok, result = res }
end)

-- medicSrc == 0 is the trusted console; over an export only operator-listed callers may use it.
local function isConsoleCallerTrusted()
    local invoker = type(GetInvokingResource) == "function" and GetInvokingResource() or nil
    if invoker == nil or invoker == GetCurrentResourceName() then
        return true
    end
    local trusted = DeathRespawnConfig.trustedExportCallers
    if type(trusted) == "table" then
        for i = 1, #trusted do
            if trusted[i] == invoker then
                return true
            end
        end
    end
    print("[americasm-death-respawn] refused console RevivePlayer from untrusted resource '" .. tostring(invoker) .. "'")
    return false
end

exports("RevivePlayer", function(medicSrc, targetSrc)
    if medicSrc == 0 and not isConsoleCallerTrusted() then
        return { ok = false, message = "console revive cannot be invoked by this resource" }
    end
    local ok, msg = revivePlayer(medicSrc, targetSrc)
    return { ok = ok, message = msg }
end)

exports("RespawnPlayer", function(src, forceInstant)
    local ok, res = respawnPlayerAtHospital(src, forceInstant == true)
    return { ok = ok, result = res }
end)

exports("SetRpDownedEnabled", function(enabled)
    DeathRespawnConfig.rpDownedStateEnabled = (enabled == true)
    GlobalState.rp_downed_state_enabled = DeathRespawnConfig.rpDownedStateEnabled
    return DeathRespawnConfig.rpDownedStateEnabled
end)

exports("IsDownedStateEnabled", function()
    return DeathRespawnConfig.enabled == true and DeathRespawnConfig.rpDownedStateEnabled == true
end)

exports("SetEnabled", function(enabled)
    DeathRespawnConfig.enabled = (enabled == true)
    GlobalState.death_respawn_addon_enabled = DeathRespawnConfig.enabled
    return DeathRespawnConfig.enabled
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-death-respawn" then
        GlobalState.death_respawn_addon_enabled = DeathRespawnConfig.enabled
        GlobalState.rp_downed_state_enabled = DeathRespawnConfig.rpDownedStateEnabled
        print("americasm-death-respawn v2 ready (downed state " .. (DeathRespawnConfig.rpDownedStateEnabled and "on" or "off") .. ", hospital respawn)")
    end
end)
