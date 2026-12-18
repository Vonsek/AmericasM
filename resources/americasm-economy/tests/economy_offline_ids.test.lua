-- Offline / never-connected ids must not become ghost players or inherit a ledger.
Test.connectPlayer(1, "EconOnline")
Test.advanceTicks(2)

local ghost = Test.callServerExport("americasm-economy", "AddMoney", 42, "cash", 100)
Test.assert(type(ghost) == "table" and ghost.ok == false, "AddMoney refuses an offline id")
local set = Test.callServerExport("americasm-economy", "SetMoney", 42, "cash", 100)
Test.assert(type(set) == "table" and set.ok == false, "SetMoney refuses an offline id")
local rem = Test.callServerExport("americasm-economy", "RemoveMoney", 42, "cash", 1)
Test.assert(type(rem) == "table" and rem.ok == false, "RemoveMoney refuses an offline id")
Test.assertEq(Test.callServerExport("americasm-economy", "GetMoney", 42, "cash"), 0, "GetMoney of an offline id is 0")

-- A real player on the same resource still works.
local ok = Test.callServerExport("americasm-economy", "AddMoney", 1, "cash", 50)
Test.assert(type(ok) == "table" and ok.ok == true, "AddMoney still works for an online player")
