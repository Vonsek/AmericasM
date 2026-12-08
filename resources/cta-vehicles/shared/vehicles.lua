-- Shared Harbor / Harbor City curated vehicle catalog and seat definitions.

VehicleCatalog = {
    maxPerPlayer = 1,
    models = {
        cheetah = { model = "cheetah", label = "Grotti Cheetah Classic", seats = 2, class = "sports" },
        infernus = { model = "infernus", label = "Pegassi Infernus", seats = 2, class = "super" },
        sultan = { model = "sultan", label = "Karin Sultan", seats = 4, class = "sedan" },
        buffalo = { model = "buffalo", label = "Bravado Buffalo STX", seats = 4, class = "muscle" },
        granger = { model = "granger", label = "Declasse Granger 3600LX", seats = 4, class = "suv" },
        police = { model = "police", label = "Harbor Cruiser", seats = 4, class = "emergency" },
        sanchez = { model = "sanchez", label = "Maibatsu Sanchez", seats = 2, class = "motorcycle" },
        comet = { model = "comet", label = "Pfister Comet S2", seats = 2, class = "sports" },
    },
}

function LookupVehicleModel(raw)
    if type(raw) ~= "string" then
        return nil
    end
    local key = string.lower(string.gsub(raw, "%s+", ""))
    return VehicleCatalog.models[key]
end
