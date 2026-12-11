-- Headless checks for the MySQL-style API (`americasm-cli test resources/americasm-mysql`).

Test.assert(Test.callServerExport("americasm-mysql", "SelfTestResult") == nil, "no result before a run")
Test.assert(Test.callServerExport("americasm-mysql", "SelfTest") == true, "self-test starts")
Test.assert(Test.callServerExport("americasm-mysql", "SelfTest") == false, "one run at a time")

-- More statements than one tick's database budget allows: the run spreads over a few ticks.
Test.advanceTicks(20, 50)

local res = Test.callServerExport("americasm-mysql", "SelfTestResult")
Test.assert(type(res) == "table", "self-test finished")
Test.assert(res.ok == true, "self-test passed: " .. table.concat(res.failures or {}, "; "))
Test.assert(res.checks == 12, "all checks ran")
