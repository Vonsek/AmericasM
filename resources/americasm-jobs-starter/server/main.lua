-- Server-authoritative RP jobs add-on with /duty, /setjob, route checkpoints,
-- job vehicle request hook, and paycheck integration into `americasm-economy`.

local playerJobs = {} -- [playerId] = { job = "unemployed", onDuty = false, routeIndex = 1, lastCheckpointUnix = 0, lastPos = nil, completed = 0 }
local lastPaycheckUnix = os.time()
local CHECKPOINT_MAX_DISTANCE = 25.0
local MAX_TRAVEL_SPEED_MPS = 45.0
local MIN_CHECKPOINT_SEPARATION = 10.0 -- consecutive rewards must be at different places
local DUTY_TOGGLE_COOLDOWN_SECS = 10
local lastDutyToggleAt = {} -- [playerId] = unixSeconds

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

local function hasAdminPermission(src, perm)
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

-- The chosen job is kept per player identity across restarts (SQLite via DbExecute/DbQuery).
-- Duty, route progress and cooldowns stay per session: after a restart everyone starts off duty.
local jobsDbReady = false

local function initJobsDb()
    if type(DbExecute) ~= "function" or type(DbQuery) ~= "function" then
        jobsDbReady = false
        return false
    end
    local ok = pcall(
        DbExecute,
        "CREATE TABLE IF NOT EXISTS res_americasm_jobs_starter_jobs (owner_cta_id TEXT PRIMARY KEY, job TEXT NOT NULL)",
        {}
    )
    jobsDbReady = ok == true
    return jobsDbReady
end

local function playerCtaId(pid)
    if type(GetPlayerIdentifier) ~= "function" then
        return nil
    end
    local ok, ctaId = pcall(GetPlayerIdentifier, pid)
    if not ok or type(ctaId) ~= "string" or ctaId == "" then
        return nil
    end
    return ctaId
end

-- The saved job, `nil` when none is saved (or it is no longer a configured job), or `false`
-- when it could not be read (the caller tries again later).
local function loadSavedJob(pid)
    if not jobsDbReady then
        return nil
    end
    local ctaId = playerCtaId(pid)
    if ctaId == nil then
        return false
    end
    local ok, rows = pcall(DbQuery, "SELECT job FROM res_americasm_jobs_starter_jobs WHERE owner_cta_id = ?", { ctaId })
    if not ok or type(rows) ~= "table" then
        return false
    end
    if type(rows[1]) ~= "table" then
        return nil
    end
    return NormalizeJobId(rows[1].job)
end

local function saveJob(pid, jobId)
    if not jobsDbReady then
        return true
    end
    local ctaId = playerCtaId(pid)
    if ctaId == nil then
        return false
    end
    local ok, res = pcall(
        DbExecute,
        "INSERT OR REPLACE INTO res_americasm_jobs_starter_jobs (owner_cta_id, job) VALUES (?, ?)",
        { ctaId, jobId }
    )
    if not ok or res == false then
        print("[americasm-jobs-starter] could not save job for player " .. tostring(pid) .. ": " .. tostring(res))
        return false
    end
    return true
end

local function ensureJobState(playerId)
    local pid = parsePlayerId(playerId)
    if pid == nil then
        return nil
    end
    local st = playerJobs[pid]
    if st == nil then
        st = {
            job = JobsConfig.defaultJob,
            onDuty = false,
            routeIndex = 1,
            lastCheckpointUnix = 0,
            lastPos = nil,
            completed = 0,
            jobLoaded = false,
        }
        playerJobs[pid] = st
    end
    if not st.jobLoaded then
        local saved = loadSavedJob(pid)
        if saved ~= false then
            st.jobLoaded = true
            if saved ~= nil then
                st.job = saved
            end
        end
    end
    return st
end

local function payEconomyBank(pid, amount)
    if not isFiniteNumber(amount) or amount <= 0 then
        return false
    end
    if exports["americasm-economy"] == nil then
        return false
    end
    local ok, res = pcall(function()
        return exports["americasm-economy"]:AddMoney(pid, "bank", math.floor(amount))
    end)
    return ok and type(res) == "table" and res.ok == true
end

local function currentCheckpointFor(st)
    local def = JobsConfig.jobs[st.job]
    if def == nil or not st.onDuty or type(def.routes) ~= "table" or #def.routes == 0 then
        return nil
    end
    local idx = st.routeIndex
    if idx < 1 or idx > #def.routes then
        idx = 1
        st.routeIndex = 1
    end
    return def.routes[idx], idx
end

local function syncJobState(pid)
    local st = ensureJobState(pid)
    if st == nil then
        return
    end
    local def = JobsConfig.jobs[st.job] or JobsConfig.jobs[JobsConfig.defaultJob]
    local bag = "player:" .. tostring(pid)
    SetStateBag(
        bag,
        "player:job",
        string.format(
            '{"id":"%s","label":"%s","onDuty":%s,"completed":%d}',
            JobsEscapeJson(st.job),
            JobsEscapeJson(def.label),
            st.onDuty and "true" or "false",
            st.completed
        ),
        true
    )
    local cp, cpIdx = currentCheckpointFor(st)
    TriggerClientEvent("cta:jobs:stateUpdated", pid, {
        job = st.job,
        label = def.label,
        onDuty = st.onDuty,
        vehicleModel = def.vehicleModel,
        checkpointIndex = cpIdx,
        checkpoint = cp,
    })
end

local function setPlayerJob(playerId, rawJobId)
    local pid = parsePlayerId(playerId)
    local jobId = NormalizeJobId(rawJobId)
    if pid == nil or jobId == nil then
        return false, "invalid player id or job id (unemployed, delivery, police, ems)"
    end
    local st = ensureJobState(pid)
    if not saveJob(pid, jobId) then
        return false, "job could not be saved; try again"
    end
    st.job = jobId
    st.jobLoaded = true -- chosen now: a saved job read later must not replace it
    st.onDuty = false
    st.routeIndex = 1
    syncJobState(pid)
    return true, jobId
end

local function setOnDuty(playerId, desired)
    local pid = parsePlayerId(playerId)
    if pid == nil then
        return false, "invalid player id"
    end
    local st = ensureJobState(pid)
    local def = JobsConfig.jobs[st.job]
    if def == nil or not def.canToggleDuty then
        st.onDuty = false
        syncJobState(pid)
        return false, "current job cannot go on duty"
    end
    -- Toggling duty must not reset route progress or the last rewarded position, otherwise
    -- /duty off,on re-arms checkpoint 1 at zero travel distance (reward farming).
    st.onDuty = (desired == true)
    syncJobState(pid)
    return true, st.onDuty
end

local function distance3D(ax, ay, az, bx, by, bz)
    local dx = ax - bx
    local dy = ay - by
    local dz = az - bz
    return math.sqrt(dx * dx + dy * dy + dz * dz)
end

local function advanceCheckpoint(playerId)
    local pid = parsePlayerId(playerId)
    if pid == nil then
        return false, "invalid player id"
    end
    local st = ensureJobState(pid)
    local cp, cpIdx = currentCheckpointFor(st)
    if cp == nil then
        return false, "no active on-duty route checkpoint"
    end

    -- Authoritative 3D proximity verification (<= 25.0 m from target checkpoint).
    if type(GetPlayerCoords) ~= "function" then
        return false, "player coordinates unavailable"
    end
    local px, py, pz = GetPlayerCoords(pid)
    if not isFiniteNumber(px) or not isFiniteNumber(py) or not isFiniteNumber(pz) then
        return false, "player coordinates unavailable"
    end
    local distToCp = distance3D(px, py, pz, tonumber(cp.x) or 0, tonumber(cp.y) or 0, tonumber(cp.z) or 0)
    if not isFiniteNumber(distToCp) or distToCp > CHECKPOINT_MAX_DISTANCE then
        return false, "too far from route checkpoint (must be within 25m)"
    end

    -- Minimum travel-time and cooldown enforcement against teleport/replay farming.
    local now = os.time()
    local minCooldown = math.max(tonumber(JobsConfig.checkpointCooldownSecs) or 3, 3)
    if st.lastCheckpointUnix > 0 then
        local requiredSecs = minCooldown
        if st.lastPos ~= nil then
            local travelDist = distance3D(st.lastPos.x, st.lastPos.y, st.lastPos.z, px, py, pz)
            if isFiniteNumber(travelDist) and travelDist < MIN_CHECKPOINT_SEPARATION then
                return false, "checkpoint travel time too short"
            end
            if isFiniteNumber(travelDist) then
                local travelSecs = math.floor(travelDist / MAX_TRAVEL_SPEED_MPS)
                if travelSecs > requiredSecs then
                    requiredSecs = travelSecs
                end
            end
        end
        if now - st.lastCheckpointUnix < requiredSecs then
            return false, "checkpoint travel time too short"
        end
    end

    -- Pay first: a stop only counts (route, cooldown, completed) once its payment succeeded.
    -- Zero-reward stops are valid and need no payment.
    local def = JobsConfig.jobs[st.job]
    local reward = cp.reward or 0
    local paid = false
    if isFiniteNumber(reward) and reward > 0 then
        paid = payEconomyBank(pid, reward)
        if not paid then
            return false, "payroll unavailable; checkpoint not completed, try again"
        end
    end
    st.lastCheckpointUnix = now
    st.lastPos = { x = px, y = py, z = pz }
    st.completed = st.completed + 1
    st.routeIndex = (cpIdx % #def.routes) + 1
    syncJobState(pid)
    TriggerClientEvent(
        "cta:ui:chatMessage",
        pid,
        "Jobs",
        "Completed '" .. cp.label .. "'" .. (paid and (" (+$" .. tostring(reward) .. " bank)") or "") .. "."
    )
    return true, reward
end

local JOB_VEH_COOLDOWN_SECS = 10
local lastJobVehSpawnAt = {} -- [playerId] = unixSeconds
local activeJobVehNetIds = {} -- [playerId] = netId

local function requestJobVehicle(playerId)
    local pid = parsePlayerId(playerId)
    if pid == nil then
        return false, "invalid player id"
    end
    local st = ensureJobState(pid)
    local def = JobsConfig.jobs[st.job]
    if def == nil or not st.onDuty or def.vehicleModel == nil then
        return false, "you must be on duty in a job with an assigned vehicle"
    end
    local now = os.time()
    local prevAt = lastJobVehSpawnAt[pid] or 0
    if now - prevAt < JOB_VEH_COOLDOWN_SECS then
        return false, "please wait " .. tostring(JOB_VEH_COOLDOWN_SECS - (now - prevAt)) .. "s before spawning another job vehicle"
    end
    -- Despawn any prior job vehicle owned by this player before spawning a new one.
    local prevNetId = activeJobVehNetIds[pid]
    if prevNetId ~= nil and type(DeleteServerVehicle) == "function" then
        pcall(DeleteServerVehicle, prevNetId)
        activeJobVehNetIds[pid] = nil
    end
    -- Server selects the authorized job vehicle model strictly from JobsConfig (never from client args).
    local spawnedNetId = nil
    if type(SpawnServerVehicle) == "function" and type(GetPlayerCoords) == "function" then
        local px, py, pz = GetPlayerCoords(pid)
        if isFiniteNumber(px) and isFiniteNumber(py) and isFiniteNumber(pz) then
            local okSpawn, netId = pcall(SpawnServerVehicle, def.vehicleModel, px + 3.0, py, pz, 0.0, {
                plate = string.upper(string.sub(st.job, 1, 3)) .. tostring(pid % 1000),
                persist = false,
            })
            if okSpawn and type(netId) == "number" and netId > 0 then
                spawnedNetId = netId
                activeJobVehNetIds[pid] = netId
            end
        end
    end
    lastJobVehSpawnAt[pid] = now
    TriggerEvent("cta:jobs:vehicleRequested", pid, st.job, def.vehicleModel)
    TriggerClientEvent("cta:jobs:vehicleApproved", pid, {
        job = st.job,
        model = def.vehicleModel,
        net_id = spawnedNetId,
    })
    return true, def.vehicleModel
end

local function payJobPaychecks()
    if not JobsConfig.enabled then
        return 0
    end
    local count = 0
    for pid, st in pairs(playerJobs) do
        local def = JobsConfig.jobs[st.job]
        if def ~= nil and def.paycheck > 0 and (st.job == JobsConfig.defaultJob or st.onDuty) then
            if payEconomyBank(pid, def.paycheck) then
                count = count + 1
                TriggerClientEvent(
                    "cta:ui:chatMessage",
                    pid,
                    "Jobs",
                    def.label .. " paycheck deposited: +$" .. tostring(def.paycheck) .. " (bank)."
                )
            end
        end
    end
    lastPaycheckUnix = os.time()
    return count
end

-- /duty : toggles on/off duty for the caller's current job.
RegisterCommand("duty", function(src, _args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    local nowToggle = os.time()
    local sinceToggle = nowToggle - (lastDutyToggleAt[pid] or 0)
    if sinceToggle < DUTY_TOGGLE_COOLDOWN_SECS then
        TriggerClientEvent(
            "cta:ui:chatMessage",
            pid,
            "Jobs",
            "[DENIED] Wait " .. tostring(DUTY_TOGGLE_COOLDOWN_SECS - sinceToggle) .. "s before toggling duty again."
        )
        return
    end
    lastDutyToggleAt[pid] = nowToggle
    local st = ensureJobState(pid)
    local ok, res = setOnDuty(pid, not st.onDuty)
    if ok then
        TriggerClientEvent(
            "cta:ui:chatMessage",
            pid,
            "Jobs",
            res and ("You are now ON DUTY as " .. JobsConfig.jobs[st.job].label .. ".")
                or "You are now OFF DUTY."
        )
    else
        TriggerClientEvent("cta:ui:chatMessage", pid, "Jobs", "[DENIED] " .. tostring(res))
    end
end, false)

-- Admin /setjob <player_id> <job_id>
RegisterCommand("setjob", function(src, args)
    if not hasAdminPermission(src, "admin.jobs") then
        local pid = parsePlayerId(src)
        if pid ~= nil then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Jobs", "[DENIED] Missing permission: admin.jobs")
        end
        return
    end
    local target = parsePlayerId(args and args[1])
    local jobId = args and args[2]
    if target == nil or jobId == nil then
        local pid = parsePlayerId(src)
        if pid ~= nil then
            TriggerClientEvent("cta:ui:chatMessage", pid, "Jobs", "Usage: /setjob <player_id> <unemployed|delivery|police|ems>")
        end
        return
    end
    local ok, res = setPlayerJob(target, jobId)
    local pid = parsePlayerId(src)
    if pid ~= nil then
        TriggerClientEvent(
            "cta:ui:chatMessage",
            pid,
            "Jobs",
            ok and ("Assigned #" .. tostring(target) .. " to job '" .. tostring(res) .. "'.")
                or ("[ERROR] " .. tostring(res))
        )
    end
    if ok then
        TriggerClientEvent("cta:ui:chatMessage", target, "Jobs", "Your job is now: " .. JobsConfig.jobs[res].label .. ".")
    end
end, true)

-- /jobveh : requests the authorized on-duty service vehicle.
RegisterCommand("jobveh", function(src, _args)
    local pid = parsePlayerId(src)
    if pid == nil then
        return
    end
    local ok, res = requestJobVehicle(pid)
    TriggerClientEvent(
        "cta:ui:chatMessage",
        pid,
        "Jobs",
        ok and ("Dispatched job vehicle: " .. tostring(res)) or ("[DENIED] " .. tostring(res))
    )
end, false)

RegisterNetEvent("cta:jobs:checkpointReached", function()
    local pid = parsePlayerId(source)
    if pid ~= nil then
        advanceCheckpoint(pid)
    end
end)

RegisterNetEvent("cta:jobs:requestVehicle", function()
    local pid = parsePlayerId(source)
    if pid ~= nil then
        requestJobVehicle(pid)
    end
end)

OnTick(function(_dtMs)
    if not JobsConfig.enabled then
        return
    end
    -- Avoid double paychecks when americasm-economy's paycheck loop is active.
    if GlobalState.economy_addon_enabled == true then
        return
    end
    local now = os.time()
    if now - lastPaycheckUnix >= JobsConfig.paycheckIntervalSecs then
        payJobPaychecks()
    end
end)

AddEventHandler("playerDropped", function(playerId)
    local pid = parsePlayerId(playerId) or parsePlayerId(source)
    if pid ~= nil then
        playerJobs[pid] = nil
        lastJobVehSpawnAt[pid] = nil
        lastDutyToggleAt[pid] = nil
        local prevNetId = activeJobVehNetIds[pid]
        if prevNetId ~= nil and type(DeleteServerVehicle) == "function" then
            pcall(DeleteServerVehicle, prevNetId)
        end
        activeJobVehNetIds[pid] = nil
    end
end)

exports("GetPlayerJob", function(src)
    local st = ensureJobState(src)
    if st == nil then
        return nil
    end
    return {
        job = st.job,
        label = JobsConfig.jobs[st.job].label,
        onDuty = st.onDuty,
        routeIndex = st.routeIndex,
        completed = st.completed,
    }
end)

exports("SetPlayerJob", function(src, jobId)
    local ok, res = setPlayerJob(src, jobId)
    return { ok = ok, job = ok and res or nil, error = (not ok) and res or nil }
end)

exports("SetOnDuty", function(src, onDuty)
    local ok, res = setOnDuty(src, onDuty)
    return { ok = ok, onDuty = ok and res or false, error = (not ok) and res or nil }
end)

exports("AdvanceCheckpoint", function(src)
    local ok, res = advanceCheckpoint(src)
    return { ok = ok, reward = ok and res or 0, error = (not ok) and res or nil }
end)

exports("RequestJobVehicle", function(src)
    local ok, res = requestJobVehicle(src)
    return { ok = ok, model = ok and res or nil, error = (not ok) and res or nil }
end)

exports("PayJobPaychecks", function()
    return payJobPaychecks()
end)

local PUBLIC_SELF_SELECT_JOBS = {
    unemployed = true,
    delivery = true,
}

local function canSelfSelectJob(src, jobId)
    local clean = type(jobId) == "string" and string.lower(jobId) or ""
    if PUBLIC_SELF_SELECT_JOBS[clean] then
        return true
    end
    if src == 0 then
        return true
    end
    local pid = math.floor(tonumber(src) or 0)
    if pid <= 0 then
        return false
    end
    if type(IsPlayerAceAllowed) == "function" then
        if IsPlayerAceAllowed(pid, "admin.jobs") or IsPlayerAceAllowed(pid, "job." .. clean) then
            return true
        end
    end
    if type(exports) == "table" and exports["americasm-permissions"] ~= nil then
        local perms = exports["americasm-permissions"]
        if type(perms.IsAllowed) == "function" then
            local ok1, allow1 = pcall(perms.IsAllowed, perms, pid, "admin.jobs")
            if ok1 and allow1 == true then
                return true
            end
            local ok2, allow2 = pcall(perms.IsAllowed, perms, pid, "job." .. clean)
            if ok2 and allow2 == true then
                return true
            end
        end
    end
    return false
end

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-jobs-starter" then
        GlobalState.jobs_addon_enabled = JobsConfig.enabled
        initJobsDb()
        if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
            lib.callback.register("americasm:jobs:select", function(src, jobId)
                if not canSelfSelectJob(src, jobId) then
                    return { ok = false, job = nil, error = "restricted job requires admin.jobs or job permission" }
                end
                local ok, res = setPlayerJob(src, jobId)
                return { ok = ok, job = ok and res or nil, error = (not ok) and res or nil }
            end)
        end
        print("americasm-jobs-starter v2 ready (unemployed, delivery, police, ems, /duty, /setjob, /jobveh, Job Center RPC)")
    end
end)
