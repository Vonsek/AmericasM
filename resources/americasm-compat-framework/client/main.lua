-- americasm-compat-framework (client): keeps the local player's data and raises the usual
-- ESX-style and QBCore-style client events for converted resources.

local loaded = false
local lastJob = nil

local function onPlayerData(data, reason)
    if type(data) ~= "table" then
        return
    end
    local esx = AmFramework.esxPlayerData(data)
    local qb = AmFramework.qbPlayerData(data)
    if not loaded then
        loaded = true
        lastJob = esx.job
        TriggerEvent("esx:playerLoaded", esx, false)
        TriggerEvent("QBCore:Client:OnPlayerLoaded")
    elseif reason == "money" then
        for _, account in ipairs(esx.accounts) do
            TriggerEvent("esx:setAccountMoney", account)
        end
        TriggerEvent("QBCore:Client:OnMoneyChange", "cash", qb.money.cash, "set")
    end
    TriggerEvent("QBCore:Player:SetPlayerData", qb)
end

local function onJobChanged(job, last)
    local esxJob = AmFramework.esxJob(job)
    TriggerEvent("esx:setJob", esxJob, last and AmFramework.esxJob(last) or lastJob)
    TriggerEvent("QBCore:Client:OnJobUpdate", AmFramework.qbJob(job))
    lastJob = esxJob
end

local function onNotify(message, _kind)
    if type(ShowNotification) == "function" then
        ShowNotification(tostring(message or ""))
    end
end

RegisterNetEvent("amfw:client:playerData", onPlayerData)
RegisterNetEvent("amfw:client:jobChanged", onJobChanged)
RegisterNetEvent("amfw:client:notify", onNotify)
-- The framework notification events some resources send directly.
RegisterNetEvent("esx:showNotification", onNotify)
RegisterNetEvent("QBCore:Notify", function(text, kind)
    if type(text) == "table" then
        text = text.text or text.caption or ""
    end
    onNotify(text, kind)
end)

exports("GetPlayerData", function()
    return AmFramework.raw
end)

exports("IsPlayerLoaded", function()
    return loaded
end)

-- A resource restart mid-session asks the server for the current data.
TriggerServerEvent("amfw:server:requestPlayerData")
