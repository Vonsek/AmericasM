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
    -- Placing with the mouse: the spot may be at most this many metres from the player. Props
    -- farther than 150 m from a player are not drawn for them, so keep this below that.
    mouseReach = 120.0,
    -- Free camera (F in the panel): its speed in metres per second (Shift is `fastFactor` times
    -- faster) and how far it may fly from the player.
    freeCamSpeed = 8.0,
    fastFactor = 4.0,
    freeCamRange = 110.0,
}

-- What the catalogue offers. Any model name also works in the "Model name" box.
-- Only props that showed up when spawned in game (2026-12-18, Harbor). More game props exist but
-- the client does not load them yet: docs/game/PLACEABLE_PROPS.md lists all of them.
StudioConfig.props = {
    { model = "prop_am_roadcone_01a", label = "Traffic cone", group = "Road" },
    { model = "prop_am_roadcone_02a", label = "Tall traffic cone", group = "Road" },
    { model = "prop_am_barrier_concrete_01a", label = "Concrete barrier", group = "Road" },
    { model = "prop_am_bollard_01a", label = "Bollard", group = "Road" },
    { model = "prop_am_chair_plastic_01a", label = "Plastic chair", group = "Seating" },
    { model = "prop_am_chair_plastic_03a", label = "Plastic chair, white", group = "Seating" },
    { model = "prop_am_lounger_01a", label = "Sun lounger", group = "Seating" },
    { model = "prop_am_coolbox_01a", label = "Cool box", group = "Camping" },
    { model = "prop_am_streetlight_01a", label = "Street light", group = "Lights" },
    { model = "prop_am_speaker_01a", label = "Speaker", group = "Decoration" },
    { model = "prop_am_vending_soda_01a", label = "Soda machine", group = "Decoration" },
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
