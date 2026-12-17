-- Reads the saved look back on the server, the way a framework stores skins after a shop.
RegisterNetEvent('appearance-check:saved', function()
    local src = source
    local app = exports['illenium-appearance']:getPlayerAppearance(src)
    local look = exports['americasm-appearance']:GetPlayerAppearance(src)
    print(('[appearance-check] server sees player %d: model %s, top %s, hair %s'):format(src,
        tostring(app and app.model), tostring(look and look.top), tostring(look and look.hair)))
end)
