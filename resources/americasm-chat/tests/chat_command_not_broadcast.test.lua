-- A typed slash line must never be public chat.
Test.connectPlayer(1, "SlashTester")
Test.advanceTicks(2)
Test.assertEq(Test.callServerExport("americasm-chat", "isChatCommandLine", "/pay 5 1000"), true, "slash line is a command")
Test.assertEq(Test.callServerExport("americasm-chat", "isChatCommandLine", "   /pay 5 1000"), true, "leading spaces do not hide the slash")
Test.assertEq(Test.callServerExport("americasm-chat", "isChatCommandLine", "hello /pay"), false, "plain text is chat")
Test.triggerServerEvent(1, "cta:chat:say", "/pay 5 1000")
Test.advanceTicks(2)
