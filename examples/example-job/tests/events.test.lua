-- Exercise the host bindings and check for VM quarantine and leaked handles on unload.
Test.connectPlayer(7, "A")
Test.connectPlayer(8, "B")
Test.triggerServerEvent(7, "example_job:start")
Test.triggerServerEvent(7, "example_job:deliver")
Test.triggerServerEvent(7, "example_job:stop")
Test.advanceTicks(10)
