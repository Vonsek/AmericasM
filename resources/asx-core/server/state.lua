-- In-memory state for loaded characters, plus the helpers every server file shares.

ASX = ASX or {}

-- [source] = player; a player exists only while a character is loaded.
ASX.players = {}
-- [citizenid] = source
ASX.bySource = {}
ASX.byCitizen = {}

function ASX.log(msg)
    print("[asx-core] " .. msg)
end

function ASX.now()
    return os.time()
end

--- Validated player id (integer > 0) or nil.
function ASX.pid(v)
    local n = math.tointeger(tonumber(v))
    if n == nil or n < 1 or n > 65535 then
        return nil
    end
    return n
end

function ASX.identifierOf(src)
    if type(GetPlayerIdentifier) ~= "function" then
        return nil
    end
    local ok, id = pcall(GetPlayerIdentifier, src)
    if ok and type(id) == "string" and id ~= "" and #id <= 80 then
        return id
    end
    return nil
end

-- Locks ----------------------------------------------------------------------------------------
-- A lock refuses instead of queueing: a second click while the first is running gets "busy".

-- Every holder runs without waiting, so a lock never lives past the server tick that took it.
-- One that does was left by a call the engine stopped part-way (its CPU watchdog): it is
-- released instead of answering "busy" for that character until the next restart.
local locks, tick = {}, 0
CreateThread(function()
    while true do
        Wait(0)
        tick = tick + 1
    end
end)

local function held(key)
    local at = locks[key]
    if at ~= nil and at ~= tick then
        print(("[asx-core] released lock %s left by a call that was stopped"):format(key))
        locks[key] = nil
        return false
    end
    return at ~= nil
end

--- Takes every key (sorted, so two callers never wait on each other) or none. Returns true or false.
function ASX.tryLock(...)
    local keys = { ... }
    table.sort(keys)
    for i = 1, #keys do
        if held(keys[i]) then
            return false
        end
    end
    for i = 1, #keys do
        locks[keys[i]] = tick
    end
    return true
end

function ASX.unlock(...)
    for _, k in ipairs({ ... }) do
        locks[k] = nil
    end
end

--- Runs fn(...) so that a database error comes back as false, reason instead of escaping to the
--- caller's resource. Reason "busy" means retry next tick.
function ASX.protected(fn, ...)
    local res = table.pack(MySQLProtectedRun(fn, ...))
    if not res[1] then
        local err = tostring(res[2])
        -- The DB budget (8 calls per tick) is shared by every caller of these exports within a
        -- tick and does not reset on export calls. Operations commit in one final transaction, so
        -- a refusal here has written nothing.
        if err:find("CreateThread", 1, true) or err:find("DB calls per tick", 1, true) then
            return false, "busy"
        end
        ASX.log("operation failed: " .. err)
        return false, "internal error"
    end
    return table.unpack(res, 2, res.n)
end

--- Runs fn(...) holding the locks; releases them however fn ends. Returns false, "busy" if taken.
function ASX.withLocks(keys, fn, ...)
    if not ASX.tryLock(table.unpack(keys)) then
        return false, "busy"
    end
    local res = table.pack(ASX.protected(fn, ...))
    ASX.unlock(table.unpack(keys))
    return table.unpack(res, 1, res.n)
end

-- Audit ----------------------------------------------------------------------------------------

--- A transaction step that appends one audit row.
function ASX.auditStep(action, actor, target, amount, data)
    local encoded = nil
    if data ~= nil then
        local ok, s = pcall(ASXJson.encode, data)
        encoded = ok and s:sub(1, 4000) or nil
    end
    return {
        query = "INSERT INTO asx_audit (created_at, action, actor, target, amount, data) VALUES (?, ?, ?, ?, ?, ?)",
        values = { ASX.now(), action, actor, target, amount, encoded },
    }
end

-- Callers --------------------------------------------------------------------------------------

-- Only the asx resources that ship with the platform are trusted by name; a resource that merely
-- calls itself "asx-something" is not. Anything else goes through ASXConfig.trustedResources.
local SHIPPED_ASX = {}
for _, name in ipairs({
    "asx-banking", "asx-billing", "asx-compat-esx", "asx-core", "asx-ems", "asx-garages",
    "asx-gathering", "asx-housing", "asx-identity", "asx-integration", "asx-inventory", "asx-jobs",
    "asx-livecheck", "asx-mechanic", "asx-multichar", "asx-police", "asx-radiostation", "asx-shops",
    "asx-society", "asx-vehicles",
}) do
    SHIPPED_ASX[name] = true
end

local trusted = {}
for _, name in ipairs(ASXConfig.trustedResources or {}) do
    trusted[name] = true
end

--- True when the export was called by asx-core itself, a shipped asx resource or a trusted resource.
function ASX.trustedCaller()
    local invoker = type(GetInvokingResource) == "function" and GetInvokingResource() or nil
    if invoker == nil or invoker == GetCurrentResourceName() then
        return true
    end
    return SHIPPED_ASX[invoker] == true or trusted[invoker] == true
end

-- Players --------------------------------------------------------------------------------------

function ASX.get(src)
    return ASX.players[ASX.pid(src) or 0]
end

--- Plain copy of a player for exports and clients.
function ASX.snapshot(p)
    if p == nil then
        return nil
    end
    return {
        source = p.source,
        identifier = p.identifier,
        citizenid = p.citizenid,
        slot = p.slot,
        firstname = p.firstname,
        lastname = p.lastname,
        name = p.firstname .. " " .. p.lastname,
        dob = p.dob,
        sex = p.sex,
        height = p.height,
        phone = p.phone,
        accounts = { cash = p.accounts.cash, bank = p.accounts.bank, black_money = p.accounts.black_money },
        job = {
            name = p.job.name,
            label = p.job.label,
            grade = p.job.grade,
            grade_name = p.job.grade_name,
            grade_label = p.job.grade_label,
            grade_salary = p.job.grade_salary,
            is_boss = p.job.is_boss,
            onduty = p.job.onduty,
        },
        group = p.group,
        metadata = p.metadata,
        playtime = p.playtime,
    }
end
