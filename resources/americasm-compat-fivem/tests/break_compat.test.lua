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
