-- Shared multi-account economy configuration for americasm-economy.

EconomyConfig = {
    enabled = true,
    currencySymbol = "$",
    maxBalance = 1000000000,
    paycheckIntervalSecs = 600,
    paycheckAmount = 250,
    paycheckAccount = "bank",
    startingAccounts = {
        cash = 500,
        bank = 5000,
    },
}

function NormalizeAccountName(raw)
    if type(raw) ~= "string" then
        return nil
    end
    local name = string.lower(string.gsub(raw, "%s+", ""))
    if #name == 0 or #name > 32 then
        return nil
    end
    if string.match(name, "^[a-z][a-z0-9_%-]*$") == nil then
        return nil
    end
    return name
end
