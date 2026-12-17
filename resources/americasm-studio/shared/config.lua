-- Studio settings. Every number is explained.

StudioConfig = {
    -- Who may build: players with this ACE (give it with `add_ace group.admin studio.edit allow`).
    ace = "studio.edit",
    -- The key that switches the mouse between the Studio panel and walking around.
    focusKey = "INSERT",
    -- Most objects in one scene, and in all published scenes together.
    maxObjectsPerScene = 500,
    maxPublishedObjects = 2000,
    -- While building you are in your own world from this number up (nobody sees your draft).
    buildBucketBase = 7300,
    -- New objects appear this many metres in front of you.
    placeDistance = 3.0,
    -- Most metres one move can shift an object (stops typos sending it across the map).
    maxMove = 50.0,
}

-- What the catalogue offers. Any model name also works in the "Model name" box.
-- Prop names are from the game's files; some may not exist in every game build: a prop that
-- doesn't appear in game can be removed here.
StudioConfig.props = {
    { model = "prop_skid_chair_01", label = "Camping chair", group = "Furniture" },
    { model = "prop_floor_lamp_01", label = "Floor lamp", group = "Furniture" },
    { model = "prop_skid_tent_01", label = "Tent", group = "Camping" },
    { model = "prop_plant_int_01a", label = "Potted plant", group = "Decoration" },
    { model = "prop_cs_box_clothes", label = "Cardboard box", group = "Boxes" },
    { model = "prop_roadcone02a", label = "Traffic cone", group = "Road" },
    { model = "prop_barrier_work05", label = "Road barrier", group = "Road" },
    { model = "prop_mp_barrier_02b", label = "Race barrier", group = "Road" },
}

-- The Add list: the props above plus the shared car list. Built on each side, because a server
-- event to a client can carry at most 900 bytes and the whole list is about twice that.
function StudioCatalogue()
    local props, vehicles = {}, {}
    for _, p in ipairs(StudioConfig.props) do
        props[#props + 1] = { model = p.model, label = p.label, group = p.group }
    end
    if type(VehicleCatalog) == "table" and type(VehicleCatalog.models) == "table" then
        for key, v in pairs(VehicleCatalog.models) do
            vehicles[#vehicles + 1] = { model = key, label = v.label, group = v.class }
        end
        table.sort(vehicles, function(a, b)
            return a.label < b.label
        end)
    end
    return { props = props, vehicles = vehicles }
end
