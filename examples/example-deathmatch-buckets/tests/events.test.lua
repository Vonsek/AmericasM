-- Exercise the host bindings and check for VM quarantine and leaked handles on unload.
Test.connectPlayer(7, "A")
Test.connectPlayer(8, "B")
Test.triggerServerEvent(7, "example_dm:join")
Test.triggerServerEvent(8, "example_dm:join")
Test.triggerServerEvent(7, "example_dm:score")
Test.triggerServerEvent(7, "example_dm:leave")
Test.triggerServerEvent(8, "example_dm:leave")
Test.advanceTicks(10)
