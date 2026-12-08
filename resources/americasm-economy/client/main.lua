-- Client-side economy balance HUD tracker for americasm-economy.

local clientBalances = {
    cash = EconomyConfig.startingAccounts.cash,
    bank = EconomyConfig.startingAccounts.bank,
}

RegisterNetEvent("cta:economy:updated", function(account, balance)
    local acct = NormalizeAccountName(account)
    if acct == nil then
        return
    end
    local prev = clientBalances[acct]
    local nextVal = tonumber(balance) or 0
    clientBalances[acct] = nextVal
    if prev ~= nil and prev ~= nextVal and ShowNotification then
        local delta = nextVal - prev
        local sign = delta >= 0 and "+" or "-"
        ShowNotification(
            string.format(
                "%s: %s%s%d (Total: %s%d)",
                acct,
                sign,
                EconomyConfig.currencySymbol,
                math.abs(delta),
                EconomyConfig.currencySymbol,
                nextVal
            )
        )
    end
end)

exports("GetClientBalance", function(account)
    local acct = NormalizeAccountName(account or "cash")
    if acct == nil then
        return 0
    end
    return clientBalances[acct] or 0
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-economy" then
        print("americasm-economy client HUD sync ready")
    end
end)
