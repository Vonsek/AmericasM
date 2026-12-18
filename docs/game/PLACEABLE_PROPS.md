# Placeable props

Game props for Studio, `SpawnWorldProp` and inventory placeables, checked on build 1.0.2.1
(`b99f876b`) on 2026-12-18.

**Where the names come from.** The game ships no archetype names as text, but the fragment names
(`.#ft`) inside `levels.rpf` and `data.rpf` are the archetype names. That gives 12,134 `prop_am_*`
names (LOD and part names left out); the 87 below were picked as useful for building.

**Model key.** The low 64 bits of MurmurHash3 x64_128 (seed 0) of the lowercase name, the same key
`SpawnWorldProp` takes as a name or a number.

**How each was checked.** Spawned with `SpawnWorldProp` in the Harbor roadworks area (-5284, 3466)
on one client, and the client log read: `world_prop_made` means it shows, `world_prop_no_model`
means the game has no such model. A model the game has but whose files never finish loading leaves
no line until `world_prop_model_timeout`.

- **shows** (11): in Studio's catalogue. Several of these may only work because the area already
  has them loaded (cones and barriers are all over the Harbor roadworks); check them elsewhere
  before relying on them.
- **in the game, never loads** (59): the model exists, but the client's model request never
  loads it, so nothing appears. They become usable once the client streams props on demand.
- **not in this game** (17): a fragment name without a model of its own.

Size is a rough look from the screenshots, only for the props that showed.

| Name | Model key | Label | Group | Size | In game |
| --- | --- | --- | --- | --- | --- |
| `prop_am_roadcone_01a` | `0x3505FBFE0F42198F` | Traffic cone | Road | about 0.7 m tall | shows |
| `prop_am_roadcone_02a` | `0x084267254367D7AE` | Tall traffic cone | Road | about 1 m tall | shows |
| `prop_am_roadcone_light_01a` | `0x6F3F4E2D25651FF1` | Cone with light | Road |  | in the game, never loads |
| `prop_am_barrier_plastic_01a` | `0xA5D1099A028D7F95` | Plastic barrier | Road |  | in the game, never loads |
| `prop_am_barrier_plastic_03a` | `0x6165ED87ED14214C` | Plastic barrier, long | Road |  | in the game, never loads |
| `prop_am_barrier_concrete_01a` | `0x998B1D3CEC399C07` | Concrete barrier | Road | about 3 m long, 0.8 m tall | shows |
| `prop_am_barrier_concrete_03a` | `0x9728DD5467C9D38B` | Concrete barrier, short | Road |  | in the game, never loads |
| `prop_am_barrier_metal_01a` | `0x8BCE207D58920AB0` | Metal barrier | Road |  | in the game, never loads |
| `prop_am_barrier_metal_tape_01a` | `0x110A90871A563FD2` | Barrier with tape | Road |  | not in this game |
| `prop_am_barrier_impact_05a` | `0x3055B67644B9C6D0` | Crash cushion | Road |  | in the game, never loads |
| `prop_am_bollard_01a` | `0x14436A59F2733459` | Bollard | Road | about 1 m tall | shows |
| `prop_am_sign_stop_01a` | `0x56315D4581855F43` | Stop sign | Road |  | in the game, never loads |
| `prop_am_tool_sawhorse_01a` | `0x40843B2F541DAE28` | Sawhorse | Road |  | in the game, never loads |
| `prop_am_sandbag_01c` | `0x4EA5F582D7F14C0D` | Sandbags | Road |  | in the game, never loads |
| `prop_am_racing_barrier_01a` | `0x1D71E0F5D51E087C` | Race barrier | Race |  | in the game, never loads |
| `prop_am_racing_barrier_02a` | `0x6FAA568C651D2E05` | Race barrier, tall | Race |  | in the game, never loads |
| `prop_am_racing_barrier_07a` | `0xB79348134BEE1ED5` | Race barrier, curved | Race |  | in the game, never loads |
| `prop_am_racing_bale_01a` | `0x0DEE6CF8FDF6C806` | Race hay bale | Race |  | in the game, never loads |
| `prop_am_racing_marker_01a` | `0x6BA3A9A99E35D93E` | Track marker | Race |  | in the game, never loads |
| `prop_am_racing_marker_post_01a` | `0x062EB27D35564B50` | Marker post | Race |  | in the game, never loads |
| `prop_am_racing_marker_fence_01a` | `0xE817E609CBAD93E4` | Marker fence | Race |  | in the game, never loads |
| `prop_am_racing_sign_01a` | `0x50715B5B2BD6F319` | Race sign | Race |  | in the game, never loads |
| `prop_am_racing_gazeebo_01a` | `0x61B0F6FC6073E8CE` | Race tent | Race |  | in the game, never loads |
| `prop_am_racing_drag_light_01a` | `0xE87FFFBBB4363500` | Start lights | Race |  | in the game, never loads |
| `prop_am_racing_speaker_01a` | `0xFB7E98B6DE23101C` | Race speaker | Race |  | in the game, never loads |
| `prop_am_flag_checker_02a` | `0x18A2EBA86098F686` | Chequered flag | Race |  | not in this game |
| `prop_am_flagpole_race_tri_3m_01a` | `0xC0220F6C6CD257AC` | Race flag pole | Race |  | not in this game |
| `prop_am_tyre_racing_01a` | `0x259A48A75B62B4FB` | Race tyre | Race |  | in the game, never loads |
| `prop_am_rub_tyre_pile_01a` | `0xDC3BB4DB9D6F35B7` | Tyre pile | Race |  | in the game, never loads |
| `prop_am_bike_ramp_01a` | `0x54FB846B4B7D7821` | Bike ramp | Race |  | in the game, never loads |
| `prop_am_ramp_boat_01a` | `0x210073A9D613BA1C` | Boat ramp | Race |  | in the game, never loads |
| `prop_am_haybale_01a` | `0x94A3F84147AE8483` | Hay bale | Race |  | in the game, never loads |
| `prop_am_haybale_stack_01a` | `0xE3B815022EB1E254` | Hay bale stack | Race |  | in the game, never loads |
| `prop_am_chair_camping_01a` | `0x784B7401DA65EE89` | Camping chair | Seating |  | in the game, never loads |
| `prop_am_chair_plastic_01a` | `0xD4683FF270FE3574` | Plastic chair | Seating | chair | shows |
| `prop_am_chair_plastic_03a` | `0x80ED13DEDB97E2A2` | Plastic chair, white | Seating | chair | shows |
| `prop_am_bench_01a` | `0x4492D5E6432E8193` | Bench | Seating |  | not in this game |
| `prop_am_bench_03a` | `0xF4DD7B03D4E2DEE2` | Park bench | Seating |  | not in this game |
| `prop_am_sofa_01a_3s` | `0x2C89E0D0DC2BE180` | Sofa | Seating |  | in the game, never loads |
| `prop_am_sofa_02a_2s` | `0x0D581CAE8578F192` | Two-seat sofa | Seating |  | in the game, never loads |
| `prop_am_lounger_01a` | `0xC2BE06C6D584A9DA` | Sun lounger | Seating | about 2 m long | shows |
| `prop_am_haybale_seating_01a` | `0x3A1DC83B7D0FD5FA` | Hay bale seat | Seating |  | in the game, never loads |
| `prop_am_table_picnic_01a` | `0x6665072DFD7B3D65` | Picnic table | Tables |  | in the game, never loads |
| `prop_am_table_plastic_01a` | `0xC3BB1C2BBB14B2AA` | Plastic table | Tables |  | in the game, never loads |
| `prop_am_table_plastic_folding_01a` | `0x80FA0EF8543F37B4` | Folding table | Tables |  | in the game, never loads |
| `prop_am_pool_table_01a` | `0x85D0327384C390FC` | Pool table | Tables |  | in the game, never loads |
| `prop_am_camping_tent_s_01a` | `0x8EF83E9EE18038F0` | Tent | Camping |  | in the game, never loads |
| `prop_am_camping_tent_l_01b` | `0x2EEE3F908334ECAB` | Large tent | Camping |  | in the game, never loads |
| `prop_am_homeless_tent_01a` | `0xA81AD15E2C3228FB` | Old tent | Camping |  | in the game, never loads |
| `prop_am_firepit_01a` | `0x646A358B3DDA9471` | Fire pit | Camping |  | in the game, never loads |
| `prop_am_camping_stove_01a` | `0x96FA964E5EB477BE` | Camping stove | Camping |  | in the game, never loads |
| `prop_am_bbq_01a` | `0x58FD5140111D2E7C` | Barbecue | Camping |  | in the game, never loads |
| `prop_am_coolbox_01a` | `0x9CF160FC793C0153` | Cool box | Camping | about 0.6 m | shows |
| `prop_am_parasol_01a` | `0x34D5CBBD0AFFB61F` | Parasol | Camping |  | not in this game |
| `prop_am_light_floor_01a` | `0x1A082651503D37CA` | Floor lamp | Lights |  | not in this game |
| `prop_am_light_floor_arc_01a` | `0x12513359A5683FCC` | Arc lamp | Lights |  | not in this game |
| `prop_am_floodlight_01a` | `0x1C387ED778FCD497` | Floodlight | Lights |  | in the game, never loads |
| `prop_am_worklight_01a` | `0x890E6F9BBC3E42EC` | Work light | Lights |  | in the game, never loads |
| `prop_am_streetlight_01a` | `0x6EF495CAE5017FD8` | Street light | Lights | about 8 m tall | shows |
| `prop_am_stage_light_01a` | `0x8D6E0A807EBDF468` | Stage light | Lights |  | not in this game |
| `prop_am_box_cardboard_01a` | `0xA96A198DA252988F` | Cardboard box | Boxes |  | in the game, never loads |
| `prop_am_crate_wood_01a` | `0xE6C230A9527076A7` | Wooden crate | Boxes |  | in the game, never loads |
| `prop_am_crate_wood_04a` | `0xC0D35A1EBF105B30` | Wooden crate, large | Boxes |  | in the game, never loads |
| `prop_am_pallet_01a` | `0xCBC9802859BF888A` | Pallet | Boxes |  | in the game, never loads |
| `prop_am_barrel_brooks_01a` | `0x9FDF626597391499` | Barrel | Boxes |  | in the game, never loads |
| `prop_am_barrel_exp_01a` | `0xFB6B3117C230E686` | Red barrel | Boxes |  | in the game, never loads |
| `prop_am_container_01a` | `0x37DC370EE2EDE8FC` | Shipping container | Boxes |  | in the game, never loads |
| `prop_am_ammo_crate_01a` | `0x799ADE009E36AF27` | Ammo crate | Boxes |  | not in this game |
| `prop_am_dumpster_01a` | `0x562D22A2B2A59D6A` | Dumpster | Boxes |  | in the game, never loads |
| `prop_am_bin_01a` | `0xBEED577281BB1788` | Trash bin | Boxes |  | not in this game |
| `prop_am_garden_flower_01a` | `0xE18B00D2FFAC1B71` | Flowers | Decoration |  | in the game, never loads |
| `prop_am_statue_flower_01a` | `0x6C33BD99C7A36CEB` | Flower statue | Decoration |  | not in this game |
| `prop_am_flagpole_01a` | `0x75E6D2E2004E968B` | Flag pole | Decoration |  | not in this game |
| `prop_am_speaker_01a` | `0xF77AADBD2C6B1792` | Speaker | Decoration | about 1 m tall | shows |
| `prop_am_speaker_stage_01a` | `0x5FBFAF5625BAE5BD` | Stage speaker | Decoration |  | in the game, never loads |
| `prop_am_arcade_game_01a` | `0x9FC555182AE211F8` | Arcade machine | Decoration |  | in the game, never loads |
| `prop_am_tv_01a` | `0x7B6178E02AEE5083` | TV | Decoration |  | in the game, never loads |
| `prop_am_vending_soda_01a` | `0x8FE45C3C4DE4D871` | Soda machine | Decoration | about 2 m tall | shows |
| `prop_am_atm_generic_01a` | `0xBE6C72B30FB3C7AD` | ATM | Decoration |  | not in this game |
| `prop_am_portobog_01a` | `0x356ECF3F4D9C0B81` | Portable toilet | Decoration |  | in the game, never loads |
| `prop_am_generator_01a` | `0xBD3C418C20AA936D` | Generator | Decoration |  | in the game, never loads |
| `prop_am_basketball_hoop_01a` | `0x3F1710AA9D9DE23A` | Basketball hoop | Decoration |  | in the game, never loads |
| `prop_am_soccer_goal_mini_01a` | `0xDE9A6E9B8EB480DF` | Small goal | Decoration |  | in the game, never loads |
| `prop_am_fence_wood_01a` | `0xC59B417262AA40A8` | Wooden fence | Fences |  | not in this game |
| `prop_am_fence_barrier_metal_01a` | `0xD9128775A6400A87` | Metal fence | Fences |  | not in this game |
| `prop_am_fence_wood_construction_01a` | `0x3B4A9590FA9C6F1A` | Site fence | Fences |  | in the game, never loads |
| `prop_am_gate_arched_01a` | `0x78800D91E99B6183` | Arched gate | Fences |  | not in this game |
