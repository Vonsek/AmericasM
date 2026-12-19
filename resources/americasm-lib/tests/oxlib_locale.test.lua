-- ox_lib compatible lib.locale(), global locale(key, ...), and lib.getLocales() checks.
for _, side in ipairs({ "server", "client" }) do
    local result = side == "server" and Test.callServerExport("americasm-lib", "OxSelfTest")
        or Test.callClientExport("americasm-lib", "OxSelfTest")
    Test.assert(type(result) == "table", side .. " OxSelfTest returned a table")
    if not result.ok then
        error(side .. " OxSelfTest failed: " .. table.concat(result.failures or {}, "; "))
    end
    Test.assert((result.checks or 0) >= 13, side .. " OxSelfTest ran locale checks")
end
