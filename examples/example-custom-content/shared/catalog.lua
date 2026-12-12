-- Shared catalog of custom RAGE9 vehicles and runtime map prop placements.
CustomContentCatalog = {
    -- Add your converted custom vehicle archetype names here once placed in stream/.
    vehicles = {
        { id = "custom_gt",    model = "custom_gt",    label = "Custom GT (template entry)" },
        { id = "custom_truck", model = "custom_truck", label = "Custom Utility Truck (template entry)" },
    },

    -- Example runtime map prop placements (works with stock or custom .zdr/.ztyp models).
    mapProps = {
        { label = "Harbor Meet Cone A", model = "prop_roadcone02a", x = -5330.0, y = 3483.0, z = 66.8, heading = 0.0 },
        { label = "Harbor Meet Cone B", model = "prop_roadcone02a", x = -5336.0, y = 3483.0, z = 66.8, heading = 90.0 },
    },
}
