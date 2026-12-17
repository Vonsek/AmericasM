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
-- The names are the game's own (its fragment names, prop_am_*), read from the game files; each
-- was spawned once in game. docs/game/PLACEABLE_PROPS.md lists them with their hashes.
StudioConfig.props = {
    { model = "prop_am_roadcone_01a", label = "Traffic cone", group = "Road" },
    { model = "prop_am_roadcone_02a", label = "Tall traffic cone", group = "Road" },
    { model = "prop_am_roadcone_light_01a", label = "Cone with light", group = "Road" },
    { model = "prop_am_barrier_plastic_01a", label = "Plastic barrier", group = "Road" },
    { model = "prop_am_barrier_plastic_03a", label = "Plastic barrier, long", group = "Road" },
    { model = "prop_am_barrier_concrete_01a", label = "Concrete barrier", group = "Road" },
    { model = "prop_am_barrier_concrete_03a", label = "Concrete barrier, short", group = "Road" },
    { model = "prop_am_barrier_metal_01a", label = "Metal barrier", group = "Road" },
    { model = "prop_am_barrier_metal_tape_01a", label = "Barrier with tape", group = "Road" },
    { model = "prop_am_barrier_impact_05a", label = "Crash cushion", group = "Road" },
    { model = "prop_am_bollard_01a", label = "Bollard", group = "Road" },
    { model = "prop_am_sign_stop_01a", label = "Stop sign", group = "Road" },
    { model = "prop_am_tool_sawhorse_01a", label = "Sawhorse", group = "Road" },
    { model = "prop_am_sandbag_01c", label = "Sandbags", group = "Road" },
    { model = "prop_am_racing_barrier_01a", label = "Race barrier", group = "Race" },
    { model = "prop_am_racing_barrier_02a", label = "Race barrier, tall", group = "Race" },
    { model = "prop_am_racing_barrier_07a", label = "Race barrier, curved", group = "Race" },
    { model = "prop_am_racing_bale_01a", label = "Race hay bale", group = "Race" },
    { model = "prop_am_racing_marker_01a", label = "Track marker", group = "Race" },
    { model = "prop_am_racing_marker_post_01a", label = "Marker post", group = "Race" },
    { model = "prop_am_racing_marker_fence_01a", label = "Marker fence", group = "Race" },
    { model = "prop_am_racing_sign_01a", label = "Race sign", group = "Race" },
    { model = "prop_am_racing_gazeebo_01a", label = "Race tent", group = "Race" },
    { model = "prop_am_racing_drag_light_01a", label = "Start lights", group = "Race" },
    { model = "prop_am_racing_speaker_01a", label = "Race speaker", group = "Race" },
    { model = "prop_am_flag_checker_02a", label = "Chequered flag", group = "Race" },
    { model = "prop_am_flagpole_race_tri_3m_01a", label = "Race flag pole", group = "Race" },
    { model = "prop_am_tyre_racing_01a", label = "Race tyre", group = "Race" },
    { model = "prop_am_rub_tyre_pile_01a", label = "Tyre pile", group = "Race" },
    { model = "prop_am_bike_ramp_01a", label = "Bike ramp", group = "Race" },
    { model = "prop_am_ramp_boat_01a", label = "Boat ramp", group = "Race" },
    { model = "prop_am_haybale_01a", label = "Hay bale", group = "Race" },
    { model = "prop_am_haybale_stack_01a", label = "Hay bale stack", group = "Race" },
    { model = "prop_am_chair_camping_01a", label = "Camping chair", group = "Seating" },
    { model = "prop_am_chair_plastic_01a", label = "Plastic chair", group = "Seating" },
    { model = "prop_am_chair_plastic_03a", label = "Plastic chair, white", group = "Seating" },
    { model = "prop_am_bench_01a", label = "Bench", group = "Seating" },
    { model = "prop_am_bench_03a", label = "Park bench", group = "Seating" },
    { model = "prop_am_sofa_01a_3s", label = "Sofa", group = "Seating" },
    { model = "prop_am_sofa_02a_2s", label = "Two-seat sofa", group = "Seating" },
    { model = "prop_am_lounger_01a", label = "Sun lounger", group = "Seating" },
    { model = "prop_am_haybale_seating_01a", label = "Hay bale seat", group = "Seating" },
    { model = "prop_am_table_picnic_01a", label = "Picnic table", group = "Tables" },
    { model = "prop_am_table_plastic_01a", label = "Plastic table", group = "Tables" },
    { model = "prop_am_table_plastic_folding_01a", label = "Folding table", group = "Tables" },
    { model = "prop_am_pool_table_01a", label = "Pool table", group = "Tables" },
    { model = "prop_am_camping_tent_s_01a", label = "Tent", group = "Camping" },
    { model = "prop_am_camping_tent_l_01b", label = "Large tent", group = "Camping" },
    { model = "prop_am_homeless_tent_01a", label = "Old tent", group = "Camping" },
    { model = "prop_am_firepit_01a", label = "Fire pit", group = "Camping" },
    { model = "prop_am_camping_stove_01a", label = "Camping stove", group = "Camping" },
    { model = "prop_am_bbq_01a", label = "Barbecue", group = "Camping" },
    { model = "prop_am_coolbox_01a", label = "Cool box", group = "Camping" },
    { model = "prop_am_parasol_01a", label = "Parasol", group = "Camping" },
    { model = "prop_am_light_floor_01a", label = "Floor lamp", group = "Lights" },
    { model = "prop_am_light_floor_arc_01a", label = "Arc lamp", group = "Lights" },
    { model = "prop_am_floodlight_01a", label = "Floodlight", group = "Lights" },
    { model = "prop_am_worklight_01a", label = "Work light", group = "Lights" },
    { model = "prop_am_streetlight_01a", label = "Street light", group = "Lights" },
    { model = "prop_am_stage_light_01a", label = "Stage light", group = "Lights" },
    { model = "prop_am_box_cardboard_01a", label = "Cardboard box", group = "Boxes" },
    { model = "prop_am_crate_wood_01a", label = "Wooden crate", group = "Boxes" },
    { model = "prop_am_crate_wood_04a", label = "Wooden crate, large", group = "Boxes" },
    { model = "prop_am_pallet_01a", label = "Pallet", group = "Boxes" },
    { model = "prop_am_barrel_brooks_01a", label = "Barrel", group = "Boxes" },
    { model = "prop_am_barrel_exp_01a", label = "Red barrel", group = "Boxes" },
    { model = "prop_am_container_01a", label = "Shipping container", group = "Boxes" },
    { model = "prop_am_ammo_crate_01a", label = "Ammo crate", group = "Boxes" },
    { model = "prop_am_dumpster_01a", label = "Dumpster", group = "Boxes" },
    { model = "prop_am_bin_01a", label = "Trash bin", group = "Boxes" },
    { model = "prop_am_garden_flower_01a", label = "Flowers", group = "Decoration" },
    { model = "prop_am_statue_flower_01a", label = "Flower statue", group = "Decoration" },
    { model = "prop_am_flagpole_01a", label = "Flag pole", group = "Decoration" },
    { model = "prop_am_speaker_01a", label = "Speaker", group = "Decoration" },
    { model = "prop_am_speaker_stage_01a", label = "Stage speaker", group = "Decoration" },
    { model = "prop_am_arcade_game_01a", label = "Arcade machine", group = "Decoration" },
    { model = "prop_am_tv_01a", label = "TV", group = "Decoration" },
    { model = "prop_am_vending_soda_01a", label = "Soda machine", group = "Decoration" },
    { model = "prop_am_atm_generic_01a", label = "ATM", group = "Decoration" },
    { model = "prop_am_portobog_01a", label = "Portable toilet", group = "Decoration" },
    { model = "prop_am_generator_01a", label = "Generator", group = "Decoration" },
    { model = "prop_am_basketball_hoop_01a", label = "Basketball hoop", group = "Decoration" },
    { model = "prop_am_soccer_goal_mini_01a", label = "Small goal", group = "Decoration" },
    { model = "prop_am_fence_wood_01a", label = "Wooden fence", group = "Fences" },
    { model = "prop_am_fence_barrier_metal_01a", label = "Metal fence", group = "Fences" },
    { model = "prop_am_fence_wood_construction_01a", label = "Site fence", group = "Fences" },
    { model = "prop_am_gate_arched_01a", label = "Arched gate", group = "Fences" },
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
