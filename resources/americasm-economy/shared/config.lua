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
        { id = "alpha_station_atm", label = "Alpha Gas Station ATM", x = -5288.0, y = 3503.0, z = 65.6, radius = 2.0 },
        { id = "harbor_medical_atm", label = "Harbor Medical ATM", x = -5331.0, y = 3439.0, z = 66.8, radius = 2.0 },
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
