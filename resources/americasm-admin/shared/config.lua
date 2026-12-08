-- Shared configuration & weather whitelist for americasm-admin.

AdminConfig = {
    maxGiveCash = 1000000,
    minGiveCash = -1000000,
    validWeather = {
        EXTRASUNNY = true,
        CLEAR = true,
        CLOUDS = true,
        SMOG = true,
        FOGGY = true,
        OVERCAST = true,
        RAIN = true,
        THUNDER = true,
        CLEARING = true,
        NEUTRAL = true,
        HALLOWEEN = true,
    },
}

function IsValidWeather(weather)
    if type(weather) ~= "string" then
        return false
    end
    return AdminConfig.validWeather[string.upper(weather)] == true
end
