-- Headless checks for the welcome card (`americasm-cli test resources/americasm-welcome`).

Test.connectPlayer(5, "Ann Example")
Test.assert(Test.callClientExport("americasm-welcome", "IsOpen") == false, "closed before the delay")

-- No character creator in this run, so the card shows after the short delay.
Test.advanceTicks(8, 500)
Test.assert(Test.callClientExport("americasm-welcome", "IsOpen") == true, "card shows after joining")

local content = Test.callServerExport("americasm-welcome", "GetContent")
Test.assert(type(content) == "table" and content.title == "Welcome", "default title")
Test.assert(type(content.keys) == "table" and #content.keys >= 4, "keys listed")
Test.assert(type(content.rules) == "table" and #content.rules == 0, "no rules unless configured")

-- Marking it seen and asking again (/welcome) both work without errors.
Test.triggerServerEvent(5, "americasm:welcome:seen")
Test.triggerServerEvent(5, "americasm:welcome:request")
Test.advanceTicks(2)
Test.assert(Test.callServerExport("americasm-welcome", "ResetSeen", 5) == true, "seen mark can be reset")
Test.assert(Test.callServerExport("americasm-welcome", "ShowWelcome", 5) == true, "export shows the card")
