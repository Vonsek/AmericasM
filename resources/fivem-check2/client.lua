-- /carname: vehicle name natives fed by data/vehicles.meta.
RegisterCommand('carname', function()
    local display = GetDisplayNameFromVehicleModel(GetHashKey('bison'))
    print(('[fivem-check2] GetDisplayNameFromVehicleModel(bison) = %s, label = %s'):format(display, GetLabelText(display)))
end, false)
