-- Callback arguments keep their holes, and Notify only broadcasts to a literal -1.
local id = Test.callClientExport("americasm-lib", "TriggerCallback", "cta:lib:argCount", 1, nil, 3)
Test.advanceTicks(3, 50)
local res = Test.callClientExport("americasm-lib", "GetCallbackResult", id)
Test.assert(type(res) == "table" and res.ok == true, "argCount callback answered: " .. tostring(res and res.result))
Test.assertEq(res.result, 3, "a nil in the middle does not cut the arguments")

Test.assertEq(Test.callServerExport("americasm-lib", "Notify", nil, "hello"), false, "nil target is not a broadcast")
Test.assertEq(Test.callServerExport("americasm-lib", "Notify", "abc", "hello"), false, "garbage target is not a broadcast")
Test.assertEq(Test.callServerExport("americasm-lib", "Notify", -1, "hello"), true, "-1 broadcasts")
Test.assertEq(Test.callServerExport("americasm-lib", "Notify", 3, "hello"), true, "a player id works")
