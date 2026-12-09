-- Shared Harbor / Harbor City curated vehicle catalog and seat definitions.

VehicleCatalog = {
    maxPerPlayer = 1,
    models = {
        cheetah = { model = "cheetah", hash = "0xc5d7b9cd1ca9d5de", label = "Grotti Cheetah Classic", seats = 2, class = "sports" },
        infernus = { model = "infernus", hash = "0xa2d98d0bff75babb", label = "Pegassi Infernus", seats = 2, class = "super" },
        sultan = { model = "sultan", hash = "0xdb4399e43a1c19de", label = "Karin Sultan", seats = 4, class = "sedan" },
        buffalo = { model = "buffalo", hash = "0x1a57dbc37e9f7092", label = "Bravado Buffalo STX", seats = 4, class = "muscle" },
        granger = { model = "granger", hash = "0x96ced66c211414ed", label = "Declasse Granger 3600LX", seats = 4, class = "suv" },
        police = { model = "police", hash = "0xefa16c1fc306c197", label = "Harbor Cruiser", seats = 4, class = "emergency" },
        sanchez = { model = "sanchez", hash = "0x4baa0f622bbab2ad", label = "Maibatsu Sanchez", seats = 2, class = "motorcycle" },
        comet = { model = "comet", hash = "0xbf0a70c52349c98f", label = "Pfister Comet S2", seats = 2, class = "sports" },
    },
}

function LookupVehicleModel(raw)
    if type(raw) ~= "string" then
        return nil
    end
    local key = string.lower(string.gsub(raw, "%s+", ""))
    return VehicleCatalog.models[key]
end
