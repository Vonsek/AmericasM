-- asx-radiostation server: the station for other resources.

-- The car radio state bag holds the playing station's name hash; this is the server's own.
local RADIO_KEY = "entity:radio"
local STATION_HASH = 0xAFFC8696 -- joaat("americasm_radio_custom")

exports("GetStation", function()
    return { name = RadioConfig.Name, url = RadioConfig.Url }
end)

exports("IsVehiclePlayingStation", function(netId)
    netId = math.tointeger(netId)
    if netId == nil or netId <= 0 then
        return false
    end
    return GetStateBag("entity:" .. netId, RADIO_KEY) == STATION_HASH
end)
