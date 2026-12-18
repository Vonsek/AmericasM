-- ox_inventory stand-in over americasm-inventory.
Test.connectPlayer(3, "Ox Tester")
Test.advanceTicks(2)
local result = Test.callServerExport("americasm-oxinventory", "SelfTest", 3)
Test.assert(type(result) == "table", "SelfTest returned a table")
if not result.ok then
    error("oxinventory SelfTest failed: " .. table.concat(result.failures or {}, "; "))
end
Test.assert((result.checks or 0) >= 25, "SelfTest ran its checks")

-- Stash callbacks need a server-side session: no point and no server open means refused.
Test.callServerExport("americasm-oxinventory", "RegisterStash", "sess_locker", "Locker", 5, 2000)
local okCall, closed = Test.awaitCallback(3, "americasm-oxinventory:stash", "sess_locker")
Test.assert(okCall and closed == nil, "a coord-less stash does not open for a bare client request")
local okMove, moved = Test.awaitCallback(3, "americasm-oxinventory:move", "sess_locker", "bread", 1, true)
Test.assert(okMove and moved == false, "moves into a stash without a session are refused")
Test.callServerExport("americasm-oxinventory", "forceOpenInventory", 3, "stash", "sess_locker")
local okOpen, opened = Test.awaitCallback(3, "americasm-oxinventory:stash", "sess_locker")
Test.assert(okOpen and type(opened) == "table" and opened.id == "sess_locker", "a server-opened stash opens for its player")

-- A stash with an owner rule opens from the client; one with a point opens only near it.
Test.callServerExport("americasm-oxinventory", "RegisterStash", "sess_personal", "Personal", 5, 2000, true)
local okOwn, own = Test.awaitCallback(3, "americasm-oxinventory:stash", "sess_personal")
Test.assert(okOwn and type(own) == "table", "an owner stash opens for its client")
local okOwnMove, ownMoved = Test.awaitCallback(3, "americasm-oxinventory:move", own.id, "no_such_item", 1, true)
Test.assert(okOwnMove and ownMoved == false, "a bad item is still refused inside the session")
Test.callServerExport("americasm-oxinventory", "RegisterStash", "sess_far", "Far locker", 5, 2000, nil, nil, { x = 5000.0, y = 5000.0, z = 5000.0 })
local okFar, far = Test.awaitCallback(3, "americasm-oxinventory:stash", "sess_far")
Test.assert(okFar and far == nil, "a stash with a point stays shut from far away")
