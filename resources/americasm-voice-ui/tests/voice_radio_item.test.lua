-- The radio item switch (convar amvoice_radio_requires_item): off by default, refuses without the item when on.

Test.triggerServerEvent(0, "onResourceStart", "americasm-voice-ui")
Test.connectPlayer(1, "RadioItem")
Test.advanceTicks(2)

-- Switch off (default): a public channel needs no item.
local _, offRes = Test.awaitCallback(1, "americasm:voice:setRadio", 22)
Test.assert(offRes.ok == true, "switch off: channel allowed without a radio item")

-- Switch on: refused without the item (the inventory is not loaded here, so it fails closed); turning off always works.
Test.setConvar("amvoice_radio_requires_item", "true")
local _, onRes = Test.awaitCallback(1, "americasm:voice:setRadio", 23)
Test.assert(onRes.ok == false, "switch on: channel refused without a radio item (no inventory means no item)")
local _, offAgain = Test.awaitCallback(1, "americasm:voice:setRadio", 0)
Test.assert(offAgain.ok == true, "switch on: turning the radio off is always allowed")

Test.setConvar("amvoice_radio_requires_item", "false")
local _, backOff = Test.awaitCallback(1, "americasm:voice:setRadio", 25)
Test.assert(backOff.ok == true, "switch back off: allowed again")
