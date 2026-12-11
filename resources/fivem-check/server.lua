-- /fivemcheck: server-side natives, then markers on the caller's screen.
RegisterCommand('fivemcheck', function(source)
    local src = source
    print(('[fivem-check] IsPrincipalAceAllowed(group.admin, command) = %s'):format(
        tostring(IsPrincipalAceAllowed('group.admin', 'command'))))
    local ped = GetPlayerPed(src)
    print(('[fivem-check] NetworkGetEntityOwner(ped of player %d) = %s'):format(src, tostring(NetworkGetEntityOwner(ped))))
    local ok = SetPedComponentVariation(ped, 11, 3, 0, 0)
    print(('[fivem-check] server SetPedComponentVariation(top 3) queued = %s'):format(tostring(ok)))
    TriggerClientEvent('fivem-check:markers', src)
end, false)
