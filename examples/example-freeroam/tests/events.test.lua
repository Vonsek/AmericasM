-- Exercise the host bindings and check for VM quarantine and leaked handles on unload.
Test.connectPlayer(7, "A")
Test.connectPlayer(8, "B")
Test.triggerServerEvent(7, "example_freeroam:requestTeleport", "station")
Test.triggerServerEvent(7, "example_freeroam:requestTeleport", "lot")
Test.triggerServerEvent(8, "example_freeroam:requestTeleport", "motel")
Test.advanceTicks(10)
