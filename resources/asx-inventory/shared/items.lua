-- Item definitions. weight is grams for one; stack is the most one slot holds (1 = each item is
-- its own slot and may carry metadata such as a serial). consume = removed by one when used.
-- icon = SVG filename under ui/icons/ (fallback: package.svg).
-- weapon = the game weapon a player holds while the item is in their pockets (the same hash the
-- platform shop gives); each such item gets a serial number when it is made.
-- shelfLife = seconds food stays good after it is made (metadata.expires). Spoiled food is thrown
-- away instead of eaten. Stacks of the same food keep the soonest expiry.
-- place = world prop model the item becomes when used; picking the prop up gives the item back.
ASXItems = {
    bread = { hunger = 25, label = "Bread", weight = 150, stack = 20, consume = true, icon = "croissant.svg", description = "Fills you up.", shelfLife = 172800 },
    water = { thirst = 35, label = "Water", weight = 500, stack = 10, consume = true, icon = "milk.svg", description = "A bottle of water." },
    sandwich = { hunger = 30, label = "Sandwich", weight = 250, stack = 10, consume = true, icon = "sandwich.svg", shelfLife = 43200 },
    coffee = { thirst = 15, label = "Coffee", weight = 300, stack = 10, consume = true, icon = "coffee.svg", shelfLife = 7200 },
    -- Restaurant food. Bought at the game's own restaurants and stands, it goes into the pockets.
    burger = { hunger = 40, label = "Burger", weight = 300, stack = 10, consume = true, icon = "hamburger.svg", shelfLife = 14400 },
    hotdog = { hunger = 30, label = "Hot Dog", weight = 200, stack = 10, consume = true, icon = "hamburger.svg", shelfLife = 14400 },
    pizza_slice = { hunger = 25, label = "Pizza Slice", weight = 200, stack = 10, consume = true, icon = "pizza.svg", shelfLife = 21600 },
    donut = { hunger = 15, label = "Donut", weight = 100, stack = 12, consume = true, icon = "donut.svg", shelfLife = 86400 },
    ice_cream = { hunger = 10, thirst = 5, label = "Ice Cream", weight = 150, stack = 5, consume = true, icon = "ice-cream-cone.svg", shelfLife = 1800 },
    soda = { thirst = 25, label = "Soda", weight = 350, stack = 10, consume = true, icon = "cup-soda.svg", shelfLife = 21600 },
    -- Props: using one sets it down in front of you; pick it up again with E next to it.
    camp_chair = { label = "Camping Chair", weight = 3000, stack = 1, icon = "armchair.svg", place = "prop_am_chair_camping_01a" },
    floor_lamp = { label = "Floor Lamp", weight = 4000, stack = 1, icon = "lamp-floor.svg", place = "prop_am_worklight_01a" },
    tent = { label = "Tent", weight = 6000, stack = 1, icon = "tent.svg", place = "prop_am_camping_tent_s_01a" },
    plant_pot = { label = "Potted Plant", weight = 2500, stack = 1, icon = "flower-2.svg", place = "prop_am_garden_flower_01a" },
    bandage = { label = "Bandage", weight = 100, stack = 10, consume = true, icon = "bandage.svg" },
    medkit = { label = "First Aid Kit", weight = 1000, stack = 5, consume = true, icon = "briefcase-medical.svg" },
    phone = { label = "Phone", weight = 200, stack = 1, icon = "smartphone.svg" },
    radio = { label = "Radio", weight = 400, stack = 1, icon = "radio.svg" },
    lockpick = { label = "Lockpick", weight = 100, stack = 10, consume = true, icon = "key-round.svg" },
    repairkit = { label = "Repair Kit", weight = 2500, stack = 2, consume = true, icon = "wrench.svg" },
    fuelcan = { label = "Fuel Can", weight = 4000, stack = 1, icon = "fuel.svg", weapon = 2734365870 }, -- the game's own gas can
    id_card = { label = "ID Card", weight = 10, stack = 1, icon = "id-card.svg" },
    driver_license = { label = "Driver License", weight = 10, stack = 1, icon = "car-front.svg" },
    weapon_pistol = { label = "Pistol", weight = 1100, stack = 1, icon = "crosshair.svg", license = "weapon", weapon = 703302368, ammo = "ammo_pistol", wearPerShot = 0.1 },
    weapon_flashlight = { label = "Flashlight", weight = 400, stack = 1, icon = "flashlight.svg", weapon = 2343591895 },
    ammo_pistol = { label = "Pistol Ammo", weight = 10, stack = 250, icon = "target.svg" },
    -- Fishing and mining (asx-gathering). The rod is the game's own handheld fishing rod.
    fishing_rod = { label = "Fishing Rod", weight = 1500, stack = 1, icon = "fishing-hook.svg", weapon = 3435821181 },
    pickaxe = { label = "Pickaxe", weight = 2500, stack = 1, icon = "pickaxe.svg" },
    fish = { label = "Fish", weight = 600, stack = 20, icon = "fish.svg" },
    fish_large = { label = "Large Fish", weight = 2000, stack = 5, icon = "fish.svg" },
    old_boot = { label = "Old Boot", weight = 800, stack = 5, icon = "footprints.svg" },
    stone = { label = "Stone", weight = 1000, stack = 20, icon = "mountain.svg" },
    iron_ore = { label = "Iron Ore", weight = 1500, stack = 20, icon = "anvil.svg" },
    gold_nugget = { label = "Gold Nugget", weight = 50, stack = 50, icon = "gem.svg" },
}

ASXInventoryConfig = {
    hotbarSlots = 5,
    dropSlots = 30,
    dropWeight = 1000000,
    dropLifetimeSeconds = 900, -- a drop disappears with its items this long after its last change
    dropReach = 2.0,           -- metres from a drop to use it
    maxDrops = 200,
    maxDropsPerPlayer = 10,    -- drops one character may have on the ground at once
    newDropBurst = 5,          -- new drops a player may start at once ...
    newDropPerSecond = 0.5,    -- ... then this many more each second
    -- Weapons load rounds from ammo items and wear with every shot once the engine reports shots
    -- (engine task T-016); that switches on by itself at the first report. true = from the start.
    itemAmmo = false,
    maxMetadataBytes = 2048,
    -- Props set down from the pockets: how far in front of the player, the reach to pick one up,
    -- and how many one character and the whole server may have out. They stay after a restart.
    place = { ahead = 1.2, reach = 2.0, perCharacter = 10, max = 500 },
    -- Car trunks: reach in metres from the player to the car, then size and weight in grams.
    trunk = { reach = 3.5, slots = 20, weight = 50000 },
    -- Gloveboxes open from a seat; reach is from the player to the middle of their car.
    glovebox = { reach = 3.0, slots = 5, weight = 10000 },
}
