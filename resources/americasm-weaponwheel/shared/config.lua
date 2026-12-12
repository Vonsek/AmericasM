-- Weapon wheel settings. The list itself comes from the game (GetOwnedWeapons): every weapon the
-- player owns, then the handheld gadgets they own (`/gadget` gives one; a new player has none).

WeaponWheelConfig = {
    -- Default key; players can rebind it in the key settings. Hold it, point, let go to draw.
    key = "TAB",
    -- Most entries the wheel shows; gadgets always keep their places.
    maxSlots = 12,
    -- Shown names of the game's weapon groups (its item names are not known).
    groupLabels = {
        melee = "Melee",
        pistol = "Pistol",
        revolver = "Revolver",
        smg = "SMG",
        rifle = "Rifle",
        shotgun = "Shotgun",
        sniper = "Sniper",
        launcher = "Launcher",
        heavy = "Heavy",
        thrown = "Thrown",
        stungun = "Stun gun",
        gadget = "Gadget",
    },
}
