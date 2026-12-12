-- Exercise the host bindings and check for VM quarantine and leaked handles on unload.
Test.connectPlayer(7, "A")
Test.connectPlayer(8, "B")
Test.triggerServerEvent(7, "example_race:start")
Test.setLocalPlayerPos(-5364,3456.1,66.8)
Test.advanceTicks(2)
Test.triggerServerEvent(7, "example_race:cancel")
Test.triggerServerEvent(7, "example_race:getTop")
Test.advanceTicks(10)
