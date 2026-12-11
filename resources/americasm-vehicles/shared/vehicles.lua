-- Shared Harbor / Harbor City curated vehicle catalog and seat definitions.

VehicleCatalog = {
    maxPerPlayer = 1,
    models = {
        cheetah = { model = "cheetah", hash = "0xA7F6AF9F0637077C", label = "Grotti Cheetah Classic", seats = 2, class = "sports" },
        infernus = { model = "infernus", hash = "0x541613F9417C82BA", label = "Pegassi Infernus Classic", seats = 2, class = "super" },
        sultan = { model = "sultan", hash = "0x17E47FD641C94862", label = "Karin Sultan", seats = 4, class = "sedan" },
        buffalo = { model = "buffalo", hash = "0x4A107770FE63D53A", label = "Bravado Buffalo", seats = 4, class = "muscle" },
        granger = { model = "granger", hash = "0xEAA63C6E490A96D5", label = "Declasse Granger 3600LX", seats = 4, class = "suv" },
        police = { model = "police", hash = "0xBF0A70C52349C98F", label = "Harbor Cruiser (Stanier G2)", seats = 4, class = "emergency" },
        cruiser = { model = "cruiser", hash = "0x006FB8715D528CAE", label = "Harbor Interceptor (Buffalo 6)", seats = 4, class = "emergency" },
        ambulance = { model = "ambulance", hash = "0x3B0670BEA7102573", label = "Leonida EMS Ambulance", seats = 4, class = "emergency" },
        sanchez = { model = "sanchez", hash = "0x10D323D555AC74DB", label = "Maibatsu Sanchez", seats = 2, class = "motorcycle" },
        comet = { model = "comet", hash = "0xF061C09618DF81F2", label = "Pfister Comet S2", seats = 2, class = "sports" },
        coquette = { model = "coquette", hash = "0x96F79E5E3405B7E9", label = "Invetero Coquette D10", seats = 2, class = "super" },
        tempesta = { model = "tempesta", hash = "0xC5DFEB180225A12A", label = "Pegassi Tempesta", seats = 2, class = "super" },
        dominator = { model = "dominator", hash = "0x72D7BF7ED381CA0C", label = "Vapid Dominator GT", seats = 2, class = "muscle" },
        stockade = { model = "stockade", hash = "0xBD6121AD56729DC4", label = "Brute Stockade", seats = 4, class = "emergency" },
    },
}

function LookupVehicleModel(raw)
    if type(raw) ~= "string" then
        return nil
    end
    local key = string.lower(string.gsub(raw, "%s+", ""))
    local spec = VehicleCatalog.models[key]
    if spec ~= nil then
        return spec
    end
    -- Vehicles a converted FiveM resource declared in its vehicles.meta (server side).
    local ok, found = pcall(function()
        return exports["americasm-compat-fivem"]:FindDataVehicle(key)
    end)
    if ok and type(found) == "table" and type(found.model) == "string" then
        local twoSeats = found.type == "VEHICLE_TYPE_BIKE" or found.type == "VEHICLE_TYPE_BICYCLE"
        return {
            model = found.model,
            label = found.name or found.model,
            seats = twoSeats and 2 or 4,
            class = found.class or "custom",
        }
    end
    return nil
end
