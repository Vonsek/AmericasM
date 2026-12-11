RegisterCommand('fxsample', function() TriggerServerEvent('fxsample:ping', Config.greeting) end, false)
RegisterNetEvent('fxsample:pong', function(msg) print('fxsample pong ' .. tostring(msg)) end)
