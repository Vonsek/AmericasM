-- americasm-compat-framework: headless self-check of the ESX-style and QBCore-style objects
-- (`americasm-cli test resources/americasm-compat-framework`). Runs against a connected player.

exports("SelfTest", function(src)
    src = tonumber(src)
    local checks, failures = 0, {}
    local function check(cond, label)
        checks = checks + 1
        if not cond then
            failures[#failures + 1] = label
        end
    end

    check(exports["es_extended"]:getSharedObject() == ESX, "exports['es_extended']:getSharedObject() is ESX")
    check(exports.es_extended.getSharedObject() == ESX, "exports.es_extended.getSharedObject() is ESX")
    check(exports["qb-core"]:GetCoreObject() == QBCore, "exports['qb-core']:GetCoreObject() is QBCore")
    local legacy
    TriggerEvent("esx:getSharedObject", function(obj)
        legacy = obj
    end)
    check(legacy == ESX, "legacy esx:getSharedObject event")

    local x = ESX.GetPlayerFromId(src)
    check(x ~= nil, "ESX.GetPlayerFromId returns an xPlayer")
    if x ~= nil then
        check(type(x.identifier) == "string" and x.identifier ~= "", "xPlayer.identifier")
        local cash = x.getMoney()
        check(x.addMoney(250) and x.getMoney() == cash + 250, "xPlayer.addMoney")
        check(x.removeMoney(50) and x.getMoney() == cash + 200, "xPlayer.removeMoney")
        check(not x.removeMoney(10 ^ 12), "xPlayer.removeMoney rejects overdraft")
        local bank = x.getAccount("bank").money
        check(x.addAccountMoney("bank", 1000) and x.getAccount("bank").money == bank + 1000, "xPlayer.addAccountMoney")
        check(x.setJob("police", 2) and x.getJob().name == "police" and x.job.grade == 2, "xPlayer.setJob")
        check(x.addInventoryItem("bread", 3) and x.getInventoryItem("bread").count == 3, "xPlayer.addInventoryItem")
        check(x.removeInventoryItem("bread", 1) and x.getInventoryItem("bread").count == 2, "xPlayer.removeInventoryItem")
        check(not x.removeInventoryItem("bread", 99), "xPlayer.removeInventoryItem rejects missing items")
        check(x.set("level", 4) and x.get("level") == 4, "xPlayer.set/get metadata")
    end

    local found = false
    for _, id in ipairs(ESX.GetPlayers()) do
        if id == src then
            found = true
        end
    end
    check(found, "ESX.GetPlayers lists the player")
    check(#ESX.GetExtendedPlayers("job", "police") >= 1, "ESX.GetExtendedPlayers filters by job")

    local p = QBCore.Functions.GetPlayer(src)
    check(p ~= nil, "QBCore.Functions.GetPlayer returns a Player")
    if p ~= nil then
        check(p.PlayerData.job.name == "police" and p.PlayerData.job.grade.level == 2, "PlayerData.job")
        local qcash = p.Functions.GetMoney("cash")
        check(p.Functions.AddMoney("cash", 100) and p.PlayerData.money.cash == qcash + 100, "Player.Functions.AddMoney")
        check(p.Functions.RemoveMoney("bank", 10) , "Player.Functions.RemoveMoney")
        check(p.Functions.AddItem("water", 2) and p.Functions.GetItemByName("water").amount == 2, "Player.Functions.AddItem")
        check(p.Functions.SetJob("mechanic", 1) and p.PlayerData.job.name == "mechanic", "Player.Functions.SetJob")
        check(p.Functions.SetMetaData("hunger", 80) and p.Functions.GetMetaData("hunger") == 80, "Player.Functions.SetMetaData")
    end

    check(type(ESX.RegisterServerCallback) == "function", "ESX.RegisterServerCallback exists")
    check(type(QBCore.Functions.CreateCallback) == "function", "QBCore.Functions.CreateCallback exists")

    Locales["en"] = { hello = "hello %s", money = "you have $%d" }
    check(_U("hello", "bob") == "Hello bob", "_U formats and capitalises")
    check(Translate("money", 5) == "you have $5", "Translate formats")
    local lang = Locale:new({ phrases = { shop = { buy = "Bought %{item} for %{price}" } }, warnOnMissing = false })
    check(lang:t("shop.buy", { item = "bread", price = 5 }) == "Bought bread for 5", "Locale:t substitutes")
    check(lang:t("missing.key") == "missing.key", "Locale:t returns the key when missing")

    return { ok = #failures == 0, checks = checks, failures = failures }
end)
