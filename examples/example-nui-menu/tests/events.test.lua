-- Exercise the host bindings and check for VM quarantine and leaked handles on unload.
Test.connectPlayer(7, "A")
Test.connectPlayer(8, "B")
Test.triggerServerEvent(7, "example_nui:runAction", "player")
Test.triggerServerEvent(7, "example_nui:runAction", "position")
Test.triggerServerEvent(7, "example_nui:runAction", "invalid")
Test.advanceTicks(10)
