-- Shared catalog for Clothing Stores, Barber Shops, Convenience Stores & Weapon Shops.

ShopsCatalog = {
    -- Static Harbor City Convenience & Weapon store zones
    -- (Clothing & Barber zones are fetched authoritatively from GetShopZones()!).
    extraZones = {
        {
            id = "downtown_convenience_1",
            name = "Downtown 24/7 Market",
            kind = "convenience",
            x = -5348.0,
            y = 3505.0,
            z = 66.8,
            radius = 12.0,
            -- The point above is at the shop wall; the ground ring goes on the pavement in
            -- front of the bench, where players stand (a ring through the wall looks afloat).
            marker = { x = -5347.3, y = 3502.7, radius = 0.9 },
        },
        {
            id = "westside_armory_1",
            name = "Westside Sporting Goods",
            kind = "weapon",
            x = -5294.6,
            y = 3496.5,
            z = 65.8,
            radius = 12.0,
        },
    },

    items = {
        -- Clothing store items (RP-locked character required; top/pants/shoes/accessories only)
        outfit_street = { id = "outfit_street", label = "Harbor Street Jacket", kind = "clothing", slot = "top", price = 150 },
        outfit_denim = { id = "outfit_denim", label = "Work Denim", kind = "clothing", slot = "pants", price = 120 },
        outfit_sneakers = { id = "outfit_sneakers", label = "Ocean Low-Tops", kind = "clothing", slot = "shoes", price = 95 },
        outfit_shades = { id = "outfit_shades", label = "Aviator Shades", kind = "clothing", slot = "accessories", price = 75 },

        -- Barber shop items (RP-locked character required; hair/beard only)
        barber_fade = { id = "barber_fade", label = "High Fade", kind = "barber", slot = "hair", price = 60 },
        barber_waves = { id = "barber_waves", label = "Coastal Waves", kind = "barber", slot = "hair", price = 70 },
        barber_beard = { id = "barber_beard", label = "Trimmed Beard", kind = "barber", slot = "beard", price = 45 },

        -- Convenience store items
        item_water = { id = "item_water", label = "Bottled Water", kind = "convenience", slot = "consumable", price = 10 },
        item_burger = { id = "item_burger", label = "Harbor Burger", kind = "convenience", slot = "consumable", price = 25 },
        item_medkit = { id = "item_medkit", label = "First Aid Kit", kind = "convenience", slot = "medical", price = 180 },
        item_repairkit = { id = "item_repairkit", label = "Vehicle Repair Kit", kind = "convenience", slot = "tool", price = 320 },

        -- Weapon shop items
        weapon_pistol = { id = "weapon_pistol", label = "9mm Service Pistol", kind = "weapon", slot = "sidearm", price = 1200, weaponHash = 703302368 }, -- the game's pistol item 0x29EB8AE0 (WEAPON_PISTOL is not an item here)
        weapon_flashlight = { id = "weapon_flashlight", label = "Tactical Flashlight", kind = "weapon", slot = "melee", price = 150, weaponHash = 2343591895 },
        ammo_9mm = { id = "ammo_9mm", label = "9mm Ammo Box (50)", kind = "weapon", slot = "ammo", price = 90 },
    },
}

function Distance3D(ax, ay, az, bx, by, bz)
    local dx = ax - bx
    local dy = ay - by
    local dz = az - bz
    return math.sqrt(dx * dx + dy * dy + dz * dz)
end
