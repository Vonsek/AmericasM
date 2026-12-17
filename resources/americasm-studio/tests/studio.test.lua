-- Headless checks for Studio (`americasm-cli test resources/americasm-studio`).

local RES = "americasm-studio"

Test.connectPlayer(3, "Builder")
Test.setLocalPlayerPos(-5300.0, 3480.0, 66.0)
Test.advanceTicks(2)

-- Without the permission nothing happens.
Test.triggerServerEvent(3, "studio:act", "create", "Sneaky", "scene")
Test.advanceTicks(2)
Test.assertEq(#Test.callServerExport(RES, "ListScenes"), 0, "no studio.edit: no scene")

Test.grantAce("identifier.cta:0000000000000003", "studio.edit", true)
Test.triggerServerEvent(3, "studio:act", "create", "Harbor party", "scene")
Test.advanceTicks(2)
local scenes = Test.callServerExport(RES, "ListScenes")
Test.assertEq(#scenes, 1, "a scene is created")
local id = scenes[1].id
Test.assertEq(scenes[1].name, "Harbor party", "with its name")

Test.triggerServerEvent(3, "studio:act", "place", "prop", "prop_roadcone02a")
Test.triggerServerEvent(3, "studio:act", "place", "vehicle", "sultan")
Test.triggerServerEvent(3, "studio:act", "place", "prop", "bad name!")
Test.advanceTicks(2)
Test.triggerServerEvent(3, "studio:act", "nudge", 1, 0, 0, 1.0, 90)
Test.triggerServerEvent(3, "studio:act", "duplicate", 1)
Test.triggerServerEvent(3, "studio:act", "remove", 2)
Test.triggerServerEvent(3, "studio:act", "save")
Test.advanceTicks(2)

local scene = Test.callServerExport(RES, "GetScene", id)
Test.assertEq(#scene.objects, 2, "cone + copy saved, car removed, bad model refused")
Test.assertEq(scene.objects[1].m, "prop_roadcone02a", "model kept")
Test.assert(math.abs(scene.objects[1].h - 90) < 0.01, "turned 90 degrees")
Test.assert(math.abs(scene.objects[1].z - (66.0 - 0.95 + 1.0)) < 0.01, "moved up 1 m from the ground")

-- A move far away is refused.
Test.triggerServerEvent(3, "studio:act", "set", 1, scene.objects[1].x + 500, scene.objects[1].y, scene.objects[1].z, 0)
Test.advanceTicks(2)
Test.triggerServerEvent(3, "studio:act", "save")
Test.advanceTicks(2)
Test.assert(math.abs(Test.callServerExport(RES, "GetScene", id).objects[1].x - scene.objects[1].x) < 0.01, "500 m jump refused")

Test.triggerServerEvent(3, "studio:act", "publish", id)
Test.advanceTicks(2)
Test.assert(Test.callServerExport(RES, "GetScene", id).published == true, "published")
Test.triggerServerEvent(3, "studio:act", "unpublish", id)
Test.advanceTicks(2)
Test.assert(Test.callServerExport(RES, "GetScene", id).published == false, "taken down")

-- Deleting a scene someone is building in is refused; after Done it works.
Test.triggerServerEvent(3, "studio:act", "delete", id)
Test.advanceTicks(2)
Test.assertEq(#Test.callServerExport(RES, "ListScenes"), 1, "open scene is not deleted")
Test.triggerServerEvent(3, "studio:act", "close")
Test.advanceTicks(2)

------------------------------------------------------------------------------------------------
-- A race: start spots and checkpoints where the builder stands.
------------------------------------------------------------------------------------------------

Test.triggerServerEvent(3, "studio:act", "create", "Harbor loop", "race")
Test.advanceTicks(2)
Test.setLocalPlayerPos(-5340.0, 3495.0, 66.8)
Test.triggerServerEvent(3, "studio:act", "addGrid")
Test.advanceTicks(2)
Test.triggerServerEvent(3, "studio:act", "publish", "s2")
Test.advanceTicks(2)
Test.assert(Test.callServerExport(RES, "GetScene", "s2").published == false, "a race without checkpoints can't be published")
Test.setLocalPlayerPos(-5364.0, 3456.1, 66.8)
Test.triggerServerEvent(3, "studio:act", "addCheckpoint")
Test.setLocalPlayerPos(-5340.0, 3495.0, 66.8)
Test.triggerServerEvent(3, "studio:act", "addCheckpoint")
Test.advanceTicks(2)
Test.triggerServerEvent(3, "studio:act", "publish", "s2")
Test.advanceTicks(2)
local race = Test.callServerExport(RES, "GetScene", "s2")
Test.assertEq(#race.grid, 1, "one start spot")
Test.assertEq(#race.checkpoints, 2, "two checkpoints")
Test.assert(race.published == true, "race published")

Test.triggerServerEvent(3, "studio:act", "close")
Test.advanceTicks(2)
Test.triggerServerEvent(3, "studio:act", "delete", id)
Test.advanceTicks(2)
Test.assertEq(#Test.callServerExport(RES, "ListScenes"), 1, "the first scene is deleted")
