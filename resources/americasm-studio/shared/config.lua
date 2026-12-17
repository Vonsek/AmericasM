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
