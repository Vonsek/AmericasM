RegisterNetEvent('fxsample:ping', function(msg)
  local src = source
  MySQL.scalar('SELECT 1', {}, function(v) TriggerClientEvent('fxsample:pong', src, tostring(msg) .. ' db=' .. tostring(v)) end)
end)
