-- Regression tests for the FiveM compat layer's edge cases (state bags, identifiers, targets).
local R = "americasm-compat-fivem"
local function server(name, ...) return Test.callServerExport(R, "TryCompat", name, ...) end
local function client(name, ...) return Test.callClientExport(R, "CallCompat", name, ...) end

Test.connectPlayer(3, "Alice")
Test.advanceTicks(2)

-- Client state-bag writes of ordinary keys land in the client-writable custom: namespace.
do
    local me = client("LocalServerId")
    Test.assert(me > 0, "the local player's id is known")
    local bag = "player:" .. me
    client("StateBagProbe", bag, "set", "hunger", 50)
    Test.assertEq(client("StateBagProbe", bag, "raw", "player:custom:hunger"), 50, "client write goes to player:custom:")
    Test.assertEq(client("StateBagProbe", bag, "raw", "hunger"), nil, "the plain key is not written by a client")
    Test.assertEq(client("StateBagProbe", bag, "get", "hunger"), 50, "client reads the plain key back")
    client("StateBagProbe", "entity:9", "set", "fuel", 40)
    Test.assertEq(client("StateBagProbe", "entity:9", "raw", "entity:custom:fuel"), 40, "entity write goes to entity:custom:")
    client("StateBagProbe", "entity:9", "set", "entity:radio", 5)
    Test.assertEq(client("StateBagProbe", "entity:9", "raw", "entity:radio"), 5, "allowlisted keys are left alone")
end

-- The server sees the client's value under the plain key, and its own writes stay consistent.
do
    local r = server("StateBagProbe", "player:3", "set", "player:custom:thirst", 70)
    Test.assertEq(r.ok, true, "probe ran")
    Test.assertEq(server("StateBagProbe", "player:3", "get", "thirst").value, 70, "server reads a client value by plain key")
    server("StateBagProbe", "player:3", "set", "thirst", 10)
    Test.assertEq(server("StateBagProbe", "player:3", "get", "thirst").value, 10, "server write wins over the alias")
    Test.assertEq(server("StateBagProbe", "player:3", "raw", "player:custom:thirst").value, 10, "alias is refreshed")
    server("StateBagProbe", "player:3", "set", "job", "cop")
    Test.assertEq(server("StateBagProbe", "player:3", "raw", "job").value, "cop", "a plain server write stays plain")
end

-- Bad handles give a no-op bag, not a shared player:0 bag.
do
    Test.assertEq(server("StateBagProbe", "player:0", "get", "x").ok, true, "probe")
    local ps = server("NoopStateProbe").value
    Test.assertEq(ps, true, "PlayerState(nil/-1) and EntityState(nil/0/NaN) are no-ops")
end

-- Identifiers: license forms exist so ESX-style loops work.
do
    local ids = Test.callServerExport(R, "GetPlayerIdentifiers", 3)
    local cta, lic, lic2
    for _, id in ipairs(ids) do
        if id:sub(1, 4) == "cta:" then cta = id end
        if id:sub(1, 8) == "license:" then lic = id end
        if id:sub(1, 9) == "license2:" then lic2 = id end
    end
    Test.assert(cta ~= nil and lic ~= nil and lic2 ~= nil, "cta, license and license2 are listed")
    Test.assertEq(lic, "license:" .. cta:sub(5), "license maps from cta")
    Test.assertEq(#Test.callServerExport(R, "GetPlayerIdentifiers", 99), 0, "unknown player has none")
end

-- Targets: only a literal -1 broadcasts.
do
    Test.assertEq(server("TriggerClientEvent", "x:y", nil, 1).ok, false, "nil target is an error")
    Test.assertEq(server("TriggerClientEvent", "x:y", "abc", 1).ok, false, "garbage target is an error")
    Test.assertEq(server("TriggerClientEvent", "x:y", 0 / 0, 1).ok, false, "NaN target is an error")
    Test.assertEq(server("TriggerClientEvent", "x:y", -1, 1).ok, true, "-1 broadcasts")
    Test.assertEq(server("TriggerClientEvent", "x:y", 3, 1).ok, true, "a player id works")
end

-- Quoted command arguments stay whole; entity handles of unknown cars do not exist.
do
    Test.assertEq(server("SplitCommand", 'set a "b c" d').value[3], "b c", "quoted words are one argument")
    Test.assertEq(server("DoesEntityExist", 4242).value, false, "an unknown handle does not exist")
    Test.assertEq(server("DeleteEntity", 4242).value, false, "deleting an unknown handle is false")
end

-- Change handlers: a plain-key handler sees a client's custom: write under the plain key, once;
-- a server write after that fires it once too; bag filters and removal work.
do
    local function srv(op, a, b) return server("HandlerProbe", op, a, b).value end
    local function ticks() Test.advanceTicks(3, 50) end
    local cookie = srv("add", "hunger", nil)
    local cookie5 = srv("add", "hunger", "player:5")
    local cookieEnt = srv("add", "fuel", "entity:")
    Test.assert(cookie ~= nil and cookie5 ~= nil and cookieEnt ~= nil, "handlers register")
    srv("reset")
    server("StateBagProbe", "player:3", "rawset", "player:custom:hunger", 40)
    ticks()
    local calls = srv("calls")
    Test.assertEq(#calls, 1, "a client custom: write fires the plain-key handler once")
    Test.assertEq(calls[1].key, "hunger", "the key is reported as the plain key")
    Test.assertEq(calls[1].value, 40, "the value is passed on")
    srv("reset")
    server("StateBagProbe", "player:3", "set", "hunger", 30)
    ticks()
    Test.assertEq(#srv("calls"), 1, "a server write over a client alias fires once, not twice")
    Test.assertEq(server("StateBagProbe", "player:3", "get", "hunger").value, 30, "and reads the new value")
    srv("reset")
    server("StateBagProbe", "player:5", "rawset", "player:custom:hunger", 1)
    server("StateBagProbe", "entity:5", "rawset", "entity:custom:hunger", 1)
    ticks()
    -- the unfiltered handler sees player 5 and entity 5; the player:5 handler sees only player 5
    Test.assertEq(#srv("calls"), 3, "bag filters: all + player:5 for the player bag, all for the entity bag")
    srv("reset")
    server("StateBagProbe", "entity:5", "rawset", "entity:custom:fuel", 9)
    ticks()
    local c = srv("calls")
    Test.assertEq(#c, 1, "an entity: handler sees the entity alias once")
    Test.assertEq(c[1].key, "fuel", "entity key is reported plain")
    srv("reset")
    Test.assertEq(srv("remove", cookie), true, "RemoveStateBagChangeHandler removes the handler")
    Test.assertEq(srv("remove", cookie5), true, "removes the player:5 one")
    server("StateBagProbe", "player:5", "rawset", "player:custom:hunger", 2)
    server("StateBagProbe", "player:5", "set", "hunger", 3)
    ticks()
    Test.assertEq(#srv("calls"), 0, "removed handlers, extras included, no longer fire")
end

-- Before the host reports our id, our own ped handle (0) still means "me" everywhere.
do
    Test.assertEq(client("IsLocalServerId", 0), false, "with a known id, 0 is not me")
    Test.assertEq(client("IsLocalServerId", nil), false, "nil is not me")
end
