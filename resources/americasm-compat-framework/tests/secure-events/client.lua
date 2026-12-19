local received = {}
local lastSpoofSource = nil
ESX.SecureNetEvent("qa:secure", function(message, kind)
    received[#received + 1] = { message, kind }
end)
AddEventHandler("qa:secure", function()
    lastSpoofSource = source
end)
exports("spoof", function()
    TriggerEvent("qa:secure", "spoof", "error")
end)
exports("lastSpoofSource", function() return lastSpoofSource end)
exports("received", function() return received end)
