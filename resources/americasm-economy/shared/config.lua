-- Shared multi-account economy configuration & Harbor City Bank/ATM locations for americasm-economy.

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
    banks = {
        { id = "harbor_bank_main", label = "Harbor Central Bank", x = -5352.0, y = 3476.0, z = 66.8, radius = 2.5 },
        { id = "east_pier_atm", label = "East Pier ATM", x = -5168.0, y = 3548.0, z = 67.0, radius = 2.0 },
        { id = "north_plaza_atm", label = "North Plaza ATM", x = -5024.0, y = 3738.0, z = 68.5, radius = 2.0 },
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
