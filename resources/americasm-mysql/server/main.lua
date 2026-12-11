-- Self-test for the MySQL-style API: `mysqltest` in the server console (or SelfTest export) runs a
-- round trip through a scratch table with the oxmysql, mysql-async and ghmattimysql call shapes.

local TABLE = "americasm_selftest"
local lastResult = nil
local running = false

local function runChecks()
    local checks, failures = 0, {}
    local function check(cond, label)
        checks = checks + 1
        if not cond then
            failures[#failures + 1] = label
        end
    end

    MySQL.query.await("DROP TABLE IF EXISTS " .. TABLE)
    MySQL.query.await([[
        CREATE TABLE IF NOT EXISTS `americasm_selftest` (
            `id` int(11) unsigned NOT NULL AUTO_INCREMENT,
            `identifier` varchar(60) NOT NULL,
            `money` int(11) NOT NULL DEFAULT 0,
            `group` varchar(20) DEFAULT 'user',
            `updated` timestamp NOT NULL DEFAULT current_timestamp() ON UPDATE current_timestamp(),
            PRIMARY KEY (`id`),
            UNIQUE KEY `identifier` (`identifier`)
        ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4
    ]])

    local idA = MySQL.insert.await("INSERT INTO americasm_selftest (identifier, money) VALUES (?, ?)", { "a", 100 })
    check(idA == 1, "insert returns the new id")
    local idB = MySQL.insert.await(
        "INSERT INTO `americasm_selftest` SET identifier = @identifier, money = @money",
        { ["@identifier"] = "b", ["@money"] = 50 }
    )
    check(idB == 2, "INSERT ... SET with @named values")

    check(MySQL.scalar.await("SELECT money FROM americasm_selftest WHERE identifier = ?", { "a" }) == 100, "scalar")
    check(
        MySQL.update.await(
            "UPDATE americasm_selftest SET money = money + :amount WHERE identifier = :id",
            { amount = 5, id = "a" }
        ) == 1,
        "update returns affected rows"
    )
    local row = MySQL.single.await("SELECT `group`, money FROM americasm_selftest WHERE identifier = ?", { "a" })
    check(type(row) == "table" and row.group == "user" and row.money == 105, "single row with a `group` column")

    MySQL.query.await(
        "INSERT INTO americasm_selftest (identifier, money) VALUES (?, ?) ON DUPLICATE KEY UPDATE money = VALUES(money)",
        { "b", 75 }
    )
    check(MySQL.prepare.await("SELECT money FROM americasm_selftest WHERE identifier = ?", { "b" }) == 75, "upsert + prepare")

    local all = MySQL.Sync.fetchAll("SELECT * FROM americasm_selftest ORDER BY id")
    check(type(all) == "table" and #all == 2 and all[2].identifier == "b", "mysql-async Sync.fetchAll")

    check(
        MySQL.transaction.await({
            { query = "UPDATE americasm_selftest SET money = 0 WHERE identifier = ?", values = { "b" } },
            { query = "DELETE FROM americasm_selftest WHERE identifier = ?", values = { "b" } },
        }) == true,
        "transaction"
    )
    -- A failing statement rolls back the ones before it.
    check(
        MySQL.transaction.await({
            { query = "UPDATE americasm_selftest SET money = 999 WHERE identifier = ?", values = { "a" } },
            { query = "INSERT INTO americasm_selftest (identifier, money) VALUES (?, ?)", values = { "a", 1 } },
        }) == false
            and MySQL.scalar.await("SELECT money FROM americasm_selftest WHERE identifier = ?", { "a" }) == 105,
        "transaction rolls back on failure"
    )

    local asyncCount = nil
    MySQL.Async.fetchScalar("SELECT COUNT(*) FROM americasm_selftest", {}, function(n)
        asyncCount = n
    end)
    for _ = 1, 50 do
        if asyncCount ~= nil then
            break
        end
        Wait(0)
    end
    check(asyncCount == 1, "callback form answers on a later tick")

    check(exports.oxmysql:scalar_async("SELECT COUNT(*) AS n FROM americasm_selftest") == 1, "exports.oxmysql")
    check(exports.ghmattimysql:scalarSync("SELECT identifier FROM americasm_selftest") == "a", "exports.ghmattimysql")

    MySQL.query.await("DROP TABLE " .. TABLE)
    return { ok = #failures == 0, checks = checks, failures = failures }
end

local function start()
    if running then
        return false
    end
    running = true
    CreateThread(function()
        local ok, res = MySQLProtectedRun(runChecks)
        if not ok then
            res = { ok = false, checks = 0, failures = { tostring(res) } }
        end
        lastResult = res
        running = false
        if res.ok then
            print(("[americasm-mysql] self-test passed (%d checks)"):format(res.checks))
        else
            print(("[americasm-mysql] self-test FAILED: %s"):format(table.concat(res.failures, "; ")))
        end
    end)
    return true
end

exports("SelfTest", start)
exports("SelfTestResult", function()
    return lastResult
end)

RegisterCommand("mysqltest", function(source)
    if source ~= 0 then
        return
    end
    start()
end, true)

print("americasm-mysql ready: MySQL-style queries use the shared res_mysql__* tables")
