-- MySQL-style database API for resources converted from FiveM. Written from the public behaviour
-- of the oxmysql, mysql-async and ghmattimysql APIs; no code from those projects.
--
-- Statements use the MySQL dialect and run on the server's SQLite database through the
-- MySqlExecute native, in tables that every resource using this API shares (res_mysql__<table>),
-- the way FiveM resources share one MySQL database. Needs [capabilities] db = true; the FiveM
-- converter sets it and imports this file for resources that use MySQL.
--
-- Differences from a MySQL server: one statement per call, no ALTER TABLE, and callback forms
-- answer on a later tick. Transactions are atomic (all statements apply or none) through the
-- MySqlTransaction native; a server without it refuses them before the first write.

if type(MySqlExecute) ~= "function" then
    return -- client scripts: the database is server-only
end
if type(MySQL) == "table" and MySQL.__americasm then
    return
end

local RESOURCE = type(GetCurrentResourceName) == "function" and GetCurrentResourceName() or "?"
local BUDGET_ERROR = "maximum DB calls per tick"
local MAX_BUDGET_WAITS = 600
local MAX_QUEUED = 4096

local function shorten(sql)
    local text = tostring(sql):gsub("%s+", " ")
    if #text > 160 then
        text = text:sub(1, 157) .. "..."
    end
    return text
end

local function inThread()
    local _, isMain = coroutine.running()
    return not isMain
end

--- Runs one statement: `true, result, columns` or `false, message`. While this tick's database
--- budget is used up it waits a tick and tries again (inside CreateThread and callbacks).
local function tryExecute(sql, params)
    if type(sql) ~= "string" then
        return false, "MySQL: the query must be a string"
    end
    if params ~= nil and type(params) ~= "table" then
        params = { params }
    end
    for _ = 1, MAX_BUDGET_WAITS do
        local ok, res, cols = pcall(MySqlExecute, sql, params)
        if ok then
            return true, res, cols
        end
        local msg = tostring(res)
        if not (msg:find(BUDGET_ERROR, 1, true) and inThread()) then
            return false, msg .. " (query: " .. shorten(sql) .. ")"
        end
        Wait(0) -- outside pcall: a yield cannot cross it
    end
    return false, "MySQL: gave up waiting for the database budget (query: " .. shorten(sql) .. ")"
end

local function execute(sql, params)
    local ok, res, cols = tryExecute(sql, params)
    if not ok then
        error(res, 0)
    end
    return res, cols
end

local function logError(err)
    print(("[americasm-mysql] %s: %s"):format(RESOURCE, tostring(err)))
end

--- Like pcall, but `fn` may Wait: its yields pass up to the thread scheduler and back down.
local function protectedRun(fn, ...)
    local co = coroutine.create(fn)
    local args = table.pack(...)
    while true do
        local res = table.pack(coroutine.resume(co, table.unpack(args, 1, args.n)))
        if not res[1] then
            return false, res[2]
        end
        if coroutine.status(co) == "dead" then
            return table.unpack(res, 1, res.n)
        end
        if not inThread() then
            return false, "MySQL: Wait() needs CreateThread"
        end
        args = table.pack(coroutine.yield(table.unpack(res, 2, res.n)))
    end
end
MySQLProtectedRun = protectedRun

-- Callback forms run in order on one worker thread per resource, so a loop of a hundred
-- MySQL.update calls does not need a hundred threads.
local queue, head, tail, workerRunning = {}, 1, 0, false

local function worker()
    while head <= tail do
        local job = queue[head]
        queue[head] = nil
        head = head + 1
        local ok, err = protectedRun(job)
        if not ok then
            logError(err)
        end
    end
    head, tail = 1, 0
    workerRunning = false
end

local function enqueue(job)
    if tail - head + 1 >= MAX_QUEUED then
        error(("MySQL: more than %d queries are waiting; slow down"):format(MAX_QUEUED), 0)
    end
    tail = tail + 1
    queue[tail] = job
    if not workerRunning then
        workerRunning = true
        local ok, err = pcall(CreateThread, worker)
        if not ok then
            workerRunning = false
            error(err, 0)
        end
    end
end

-- Result shapes ------------------------------------------------------------------------------

local function isRows(res, cols)
    return cols ~= nil and type(res) == "table"
end

local function firstRow(res, cols)
    if isRows(res, cols) then
        return res[1]
    end
    return nil
end

local function firstValue(res, cols)
    local row = firstRow(res, cols)
    if row == nil then
        return nil
    end
    if cols[1] ~= nil then
        return row[cols[1]]
    end
    local _, v = next(row)
    return v
end

local function insertId(res, cols)
    if isRows(res, cols) then
        return nil
    end
    return res and res.insertId
end

local function affectedRows(res, cols)
    if isRows(res, cols) then
        return #res
    end
    return res and res.affectedRows or 0
end

--- oxmysql-style `prepare` shape: one value, one row, or all rows; insert id / affected rows for writes.
local function prepared(res, cols)
    if isRows(res, cols) then
        if #res == 0 then
            return nil
        end
        if #res == 1 then
            if #cols == 1 then
                return res[1][cols[1]]
            end
            return res[1]
        end
        return res
    end
    if res and res.insertId and res.insertId ~= 0 then
        return res.insertId
    end
    return res and res.affectedRows or 0
end

local function raw(res)
    return res
end

local function runShaped(shape, sql, params)
    return shape(execute(sql, params))
end

local function runPrepared(sql, params)
    -- A list of parameter lists runs the statement once per entry.
    if type(params) == "table" and type(params[1]) == "table" then
        local out = {}
        for i = 1, #params do
            out[i] = runShaped(prepared, sql, params[i])
        end
        return out
    end
    return runShaped(prepared, sql, params)
end

local function transactionSteps(queries, params)
    local steps = {}
    for i = 1, #queries do
        local q = queries[i]
        if type(q) == "string" then
            steps[i] = { q, params }
        elseif type(q) == "table" then
            steps[i] = { q.query or q[1], q.values or q.parameters or q[2] or params }
        else
            error("MySQL.transaction: entry " .. i .. " is not a query", 0)
        end
    end
    return steps
end

--- Runs the statements as one database transaction: every statement applies, or (at the first
--- failure) none does. Returns true, or false after logging the error.
local function runTransaction(queries, params)
    if type(queries) ~= "table" then
        error("MySQL.transaction: pass a list of queries", 0)
    end
    local steps = transactionSteps(queries, params)
    if type(MySqlTransaction) ~= "function" then
        -- Running the statements one by one could keep a debit without its credit: refuse
        -- before the first write instead.
        logError("transaction refused: this server cannot run it atomically (nothing was applied)")
        return false
    end
    local list = {}
    for i, step in ipairs(steps) do
        if type(step[1]) ~= "string" then
            logError("transaction refused: statement " .. i .. " is not a string (nothing was applied)")
            return false
        end
        local p = step[2]
        if p ~= nil and type(p) ~= "table" then
            p = { p }
        end
        list[i] = { step[1], p }
    end
    for _ = 1, MAX_BUDGET_WAITS do
        local ok, err = pcall(MySqlTransaction, list)
        if ok then
            return true
        end
        local msg = tostring(err)
        if not (msg:find(BUDGET_ERROR, 1, true) and inThread()) then
            logError("transaction rolled back (nothing was applied): " .. msg)
            return false
        end
        Wait(0) -- outside pcall: a yield cannot cross it
    end
    logError("transaction: gave up waiting for the database budget (nothing was applied)")
    return false
end

-- Calling forms --------------------------------------------------------------------------------

--- `fn(sql, params, cb)` with optional params (`fn(sql, cb)` works too); answers via cb on a later tick.
local function asyncForm(run)
    return function(sql, params, cb)
        if type(params) == "function" then
            params, cb = nil, params
        end
        enqueue(function()
            local res = run(sql, params)
            if type(cb) == "function" then
                cb(res)
            end
        end)
    end
end

local function syncForm(run)
    return function(sql, params)
        return run(sql, params)
    end
end

--- `MySQL.x(sql, params, cb)` plus `MySQL.x.await(sql, params)`.
local function apiEntry(run)
    local entry = { await = syncForm(run) }
    local call = asyncForm(run)
    return setmetatable(entry, {
        __call = function(_, ...)
            return call(...)
        end,
    })
end

local function shaped(shape)
    return function(sql, params)
        return runShaped(shape, sql, params)
    end
end

local runQuery = shaped(raw)
local runSingle = shaped(firstRow)
local runScalar = shaped(firstValue)
local runInsert = shaped(insertId)
local runUpdate = shaped(affectedRows)

MySQL = {
    __americasm = true,
    query = apiEntry(runQuery),
    single = apiEntry(runSingle),
    scalar = apiEntry(runScalar),
    insert = apiEntry(runInsert),
    update = apiEntry(runUpdate),
    prepare = apiEntry(runPrepared),
    rawExecute = apiEntry(runQuery),
    transaction = apiEntry(runTransaction),
}
MySQL.execute = MySQL.query

--- Runs `cb` once the database is ready (it always is).
function MySQL.ready(cb)
    if type(cb) == "function" then
        enqueue(cb)
    end
end

function MySQL.isReady()
    return true
end

function MySQL.awaitConnection()
    return true
end

-- mysql-async style.
MySQL.Async = {
    fetchAll = asyncForm(runQuery),
    fetchScalar = asyncForm(runScalar),
    fetchSingle = asyncForm(runSingle),
    insert = asyncForm(runInsert),
    execute = asyncForm(runUpdate),
    transaction = asyncForm(runTransaction),
    store = function(query, cb)
        if type(cb) == "function" then
            cb(query)
        end
    end,
}
MySQL.Sync = {
    fetchAll = syncForm(runQuery),
    fetchScalar = syncForm(runScalar),
    fetchSingle = syncForm(runSingle),
    insert = syncForm(runInsert),
    execute = syncForm(runUpdate),
    transaction = syncForm(runTransaction),
    store = function(query)
        return query
    end,
}

-- .sql files ---------------------------------------------------------------------------------
-- The FiveM converter embeds a resource's .sql files in americasm_mysql_schema.lua. They are
-- imported on the first start (again when a file changes), before MySQL.ready callbacks run.
-- Imports never drop tables and insert seed rows with INSERT IGNORE, so a re-run is harmless.

local function importSchemaFile(file)
    local key = "americasm_mysql_schema:" .. tostring(file.file)
    if type(GetResourceKvpString) == "function" and GetResourceKvpString(key) == file.hash then
        return
    end
    local statements, notes = MySqlPrepareDump(file.sql or "")
    local ran, failed = 0, 0
    for i = 1, #statements do
        local ok, err = tryExecute(statements[i])
        local msg = tostring(err)
        if ok or msg:find("already exists", 1, true) or msg:find("duplicate column", 1, true) then
            ran = ran + 1
        else
            failed = failed + 1
            logError(("%s statement %d: %s"):format(file.file, i, msg))
        end
    end
    for i = 1, #notes do
        print(("[americasm-mysql] %s: %s: %s"):format(RESOURCE, file.file, notes[i]))
    end
    if failed == 0 and type(SetResourceKvp) == "function" then
        SetResourceKvp(key, file.hash)
    end
    print(("[americasm-mysql] %s: imported %s (%d statement(s), %d failed)"):format(RESOURCE, file.file, ran, failed))
end

enqueue(function()
    local files = AmericasmMySqlSchema
    if type(files) ~= "table" or type(MySqlPrepareDump) ~= "function" then
        return
    end
    for i = 1, #files do
        importSchemaFile(files[i])
    end
end)
-- `exports.oxmysql:query(...)`, `exports['mysql-async']:mysql_fetch_all(...)`,
-- `exports.ghmattimysql:execute(...)` resolve to the functions above in this resource.
local function exportTable(fns)
    local proxy = {}
    for name, fn in pairs(fns) do
        proxy[name] = function(first, ...)
            if first == proxy then
                return fn(...)
            end
            return fn(first, ...)
        end
    end
    return proxy
end

local oxExports = {
    isReady = MySQL.isReady,
    awaitConnection = MySQL.awaitConnection,
    ready = MySQL.ready,
}
for _, name in ipairs({ "query", "single", "scalar", "insert", "update", "prepare", "rawExecute", "transaction" }) do
    oxExports[name] = MySQL[name]
    oxExports[name .. "_async"] = MySQL[name].await
    oxExports[name .. "Sync"] = MySQL[name].await
end
oxExports.execute = MySQL.query
oxExports.executeSync = MySQL.query.await
oxExports.fetch = MySQL.query
oxExports.fetchSync = MySQL.query.await

local aliasExports = {
    oxmysql = exportTable(oxExports),
    ["mysql-async"] = exportTable({
        mysql_execute = MySQL.Async.execute,
        mysql_fetch_all = MySQL.Async.fetchAll,
        mysql_fetch_scalar = MySQL.Async.fetchScalar,
        mysql_insert = MySQL.Async.insert,
        mysql_transaction = MySQL.Async.transaction,
        mysql_store = MySQL.Async.store,
        is_ready = MySQL.isReady,
    }),
    ghmattimysql = exportTable({
        execute = MySQL.query,
        executeSync = MySQL.query.await,
        scalar = MySQL.scalar,
        scalarSync = MySQL.scalar.await,
        transaction = MySQL.transaction,
        transactionSync = MySQL.transaction.await,
        store = MySQL.Async.store,
    }),
}

local previousExports = exports
exports = setmetatable({}, {
    __index = function(_, key)
        local alias = aliasExports[key]
        if alias ~= nil then
            return alias
        end
        return previousExports[key]
    end,
    __call = function(_, ...)
        return previousExports(...)
    end,
})
