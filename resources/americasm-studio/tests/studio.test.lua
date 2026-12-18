-- Headless checks for Studio (`americasm-cli test resources/americasm-studio`).

local RES = "americasm-studio"

-- Builder actions are limited to about 10 a second with a burst of 20: let the limit refill.
local function rest(secs)
    local untilAt = os.clock() + (secs or 2.1)
    while os.clock() < untilAt do
    end
end

local function sceneOf(id)
    return Test.callServerExport(RES, "GetScene", id)
end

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

-- One scene at a time: a second New while building is refused.
Test.triggerServerEvent(3, "studio:act", "create", "Second", "scene")
Test.advanceTicks(2)
Test.assertEq(#Test.callServerExport(RES, "ListScenes"), 1, "no second scene while one is open")

Test.triggerServerEvent(3, "studio:act", "place", "prop", "prop_am_roadcone_01a")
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
Test.assertEq(scene.objects[1].m, "prop_am_roadcone_01a", "model kept")
Test.assert(math.abs(scene.objects[1].h - 90) < 0.01, "turned 90 degrees")
Test.assert(math.abs(scene.objects[1].z - (66.0 - 0.95 + 1.0)) < 0.01, "moved up 1 m from the ground")

rest()
-- A move far away is refused.
Test.triggerServerEvent(3, "studio:act", "set", 1, scene.objects[1].x + 500, scene.objects[1].y, scene.objects[1].z, 0)
Test.advanceTicks(2)
Test.triggerServerEvent(3, "studio:act", "save")
Test.advanceTicks(2)
Test.assert(math.abs(Test.callServerExport(RES, "GetScene", id).objects[1].x - scene.objects[1].x) < 0.01, "500 m jump refused")

-- Mouse placement: a new object where the mouse points, and dragging one to a new spot.
Test.triggerServerEvent(3, "studio:act", "placeAt", "prop", "prop_am_lounger_01a", -5290.0, 3500.0, 64.5, 45)
Test.triggerServerEvent(3, "studio:act", "placeAt", "prop", "prop_am_lounger_01a", -5300.0, 3800.0, 66.0, 0)
Test.advanceTicks(2)
Test.triggerServerEvent(3, "studio:act", "put", 1, -5310.0, 3470.0, 65.25, 180)
Test.triggerServerEvent(3, "studio:act", "put", 2, -4900.0, 3480.0, 66.0, 0)
Test.triggerServerEvent(3, "studio:act", "save")
Test.advanceTicks(2)
scene = Test.callServerExport(RES, "GetScene", id)
Test.assertEq(#scene.objects, 3, "a bench placed with the mouse, the one 320 m away refused")
Test.assertEq(scene.objects[3].m, "prop_am_lounger_01a", "lounger model")
Test.assert(math.abs(scene.objects[3].z - 64.5) < 0.01 and math.abs(scene.objects[3].h - 45) < 0.01, "stands on the picked point, turned 45")
Test.assert(math.abs(scene.objects[1].x + 5310.0) < 0.01 and math.abs(scene.objects[1].z - 65.25) < 0.01, "dragged to the new spot")
Test.assert(math.abs(scene.objects[1].h - 180) < 0.01, "and turned as asked")
Test.assert(math.abs(scene.objects[2].x + 4900.0) > 1.0, "a drop 400 m away is refused")

rest()
Test.triggerServerEvent(3, "studio:act", "publish", id)
Test.advanceTicks(2)
Test.assert(Test.callServerExport(RES, "GetScene", id).published == true, "published")

-- A published scene shows in another world (a race round) on request, and goes again.
Test.assertEq(Test.callServerExport(RES, "SpawnSceneInWorld", id, 0), nil, "the open world is not a round world")
local copy = Test.callServerExport(RES, "SpawnSceneInWorld", id, 7100)
Test.assert(type(copy) == "number", "a published scene goes up in a round world")
Test.assert(Test.callServerExport(RES, "DespawnSceneInWorld", copy) == true, "and comes down")
Test.assert(Test.callServerExport(RES, "DespawnSceneInWorld", copy) == false, "only once")

-- A second builder can't open a scene that is being built in.
Test.connectPlayer(4, "Helper")
Test.grantAce("identifier.cta:0000000000000004", "studio.edit", true)
Test.advanceTicks(2)
Test.triggerServerEvent(4, "studio:act", "edit", id)
Test.triggerServerEvent(4, "studio:act", "place", "prop", "prop_am_roadcone_01a")
Test.triggerServerEvent(4, "studio:act", "save")
Test.advanceTicks(2)
Test.assertEq(#sceneOf(id).objects, 3, "the second builder did not get in")
Test.triggerServerEvent(4, "studio:act", "unpublish", id)
Test.advanceTicks(2)
Test.assert(sceneOf(id).published == true, "nobody takes down a scene someone else is building in")

-- Leaving a published scene without Save keeps what everyone sees.
local before = sceneOf(id).objects[1].x
Test.triggerServerEvent(3, "studio:act", "put", 1, before + 5.0, 3470.0, 65.25, 0)
Test.triggerServerEvent(3, "studio:act", "close")
Test.advanceTicks(2)
Test.assert(math.abs(sceneOf(id).objects[1].x - before) < 0.01, "an unsaved change to a published scene is not saved on close")
Test.triggerServerEvent(3, "studio:act", "edit", id)
Test.advanceTicks(2)

Test.triggerServerEvent(3, "studio:act", "unpublish", id)
Test.advanceTicks(2)
Test.assert(Test.callServerExport(RES, "GetScene", id).published == false, "taken down")

-- Deleting a scene someone is building in is refused; after Done it works.
Test.triggerServerEvent(3, "studio:act", "delete", id)
Test.advanceTicks(2)
Test.assertEq(#Test.callServerExport(RES, "ListScenes"), 1, "open scene is not deleted")
Test.triggerServerEvent(3, "studio:act", "close")
Test.advanceTicks(2)
rest()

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
-- Publishing another scene from here does not mark this race published.
Test.triggerServerEvent(3, "studio:act", "publish", id)
Test.triggerServerEvent(3, "studio:act", "save")
Test.advanceTicks(2)
Test.assert(sceneOf("s2").published == false, "the open race stays unpublished")
Test.triggerServerEvent(3, "studio:act", "unpublish", id)
Test.advanceTicks(2)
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

-- A published race can't be saved without enough checkpoints: the last good one stays.
rest()
Test.triggerServerEvent(3, "studio:act", "removePoint", "checkpoints", 2)
Test.triggerServerEvent(3, "studio:act", "save")
Test.advanceTicks(2)
Test.assertEq(#sceneOf("s2").checkpoints, 2, "an incomplete published race is not saved")

Test.triggerServerEvent(3, "studio:act", "close")
Test.advanceTicks(2)
Test.triggerServerEvent(3, "studio:act", "delete", id)
Test.advanceTicks(2)
Test.assertEq(#Test.callServerExport(RES, "ListScenes"), 1, "the first scene is deleted")

-- A builder whose permission is taken away can still close the scene they are in.
Test.triggerServerEvent(4, "studio:act", "edit", "s2")
Test.advanceTicks(2)
Test.grantAce("identifier.cta:0000000000000004", "studio.edit", false)
Test.triggerServerEvent(4, "studio:act", "close")
Test.advanceTicks(2)
Test.triggerServerEvent(3, "studio:act", "edit", "s2")
Test.triggerServerEvent(3, "studio:act", "rename", "Harbor loop 2")
Test.triggerServerEvent(3, "studio:act", "close")
Test.advanceTicks(2)
Test.assertEq(sceneOf("s2").name, "Harbor loop", "a published race keeps its saved name when left unsaved")
Test.triggerServerEvent(3, "studio:act", "edit", "s2")
Test.triggerServerEvent(3, "studio:act", "rename", "Harbor loop 2")
Test.triggerServerEvent(3, "studio:act", "save")
Test.advanceTicks(2)
Test.assertEq(sceneOf("s2").name, "Harbor loop 2", "the first builder got back in after the other one closed")
