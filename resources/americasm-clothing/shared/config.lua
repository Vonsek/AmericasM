-- Clothing stores, barbers and cosmetic surgeons built on americasm-appearance.
--
-- Clothing and barber shops come from the server's [shop_zones] (server.toml), so the spots
-- that already work keep working. Add more shops, or a surgeon, under `shops` below.

ClothingConfig = {
    -- Use the clothing and barber zones of server.toml [shop_zones].
    useServerShopZones = true,

    -- Extra shops: kind is "clothing", "barber" or "surgeon" (body shape). Stand on the spot in
    -- game and copy the coordinates (/coords with americasm-devtools).
    shops = {
        -- { id = "harbor_surgeon_1", kind = "surgeon", name = "Harbor Cosmetic Clinic", x = 0.0, y = 0.0, z = 0.0, radius = 8.0 },
    },

    -- Price per changed piece. Body shape is one price however many sliders move.
    -- Set a price to 0 to make it free.
    prices = {
        clothing = { top = 120, undershirt = 40, pants = 90, shoes = 80, hat = 45, glasses = 35, accessories = 30 },
        barber = { hair = 60, hairColor = 35, beard = 30, eyebrows = 20 },
        surgeon = { body = 2500 },
    },

    -- Optional limits per shop kind: slot -> list of values or { min = , max = }.
    -- Example: only the first 50 hats in clothing stores: clothing = { hat = { min = 0, max = 50 } }.
    allowed = {},

    -- Map blips for the shops.
    blips = true,
}

ClothingConfig.KINDS = { clothing = "Clothing store", barber = "Barber", surgeon = "Cosmetic surgeon" }
