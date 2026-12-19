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

-- ESX's and QBCore's notification types, as AmericasM's notice types.
local noticeTypes = {
    success = "success",
    error = "error",
    warning = "warning",
    primary = "info",
    info = "info",
    inform = "info",
}

local function onNotify(message, kind, length, title)
    local text = tostring(message or "")
    if type(Notify) == "function" then
        Notify({
            title = title,
            description = text,
            type = noticeTypes[tostring(kind or ""):lower()] or "info",
            duration = tonumber(length),
        })
    elseif type(ShowNotification) == "function" then
        ShowNotification(text)
    end
end

RegisterNetEvent("amfw:client:playerData", onPlayerData)
RegisterNetEvent("amfw:client:jobChanged", onJobChanged)
RegisterNetEvent("amfw:client:notify", onNotify)
-- The framework notification events some resources send directly.
RegisterNetEvent("esx:showNotification", onNotify)
RegisterNetEvent("QBCore:Notify", function(text, kind, length)
    local title = nil
    if type(text) == "table" then
        title = text.caption
        text = text.text or ""
    end
    onNotify(text, kind, length, title)
end)

RegisterNetEvent("qb-core:client:DrawText", function(text, position)
    exports["qb-core"]:DrawText(text, position)
end)

RegisterNetEvent("qb-core:client:ChangeText", function(text, position)
    exports["qb-core"].ChangeText(text, position)
end)

RegisterNetEvent("qb-core:client:HideText", function()
    exports["qb-core"]:HideText()
end)

RegisterNetEvent("qb-core:client:KeyPressed", function(key)
    exports["qb-core"]:KeyPressed(key)
end)

exports("GetPlayerData", function()
    return AmFramework.raw
end)

exports("IsPlayerLoaded", function()
    return loaded
end)

exports("DrawText", function(text, position)
    exports["qb-core"]:DrawText(text, position)
end)

exports("ChangeText", function(text, position)
    exports["qb-core"].ChangeText(text, position)
end)

exports("HideText", function()
    exports["qb-core"]:HideText()
end)

exports("KeyPressed", function(key)
    exports["qb-core"]:KeyPressed(key)
end)

exports("GetDrawTextState", function()
    local st = AmFramework.drawText
    if type(st) ~= "table" then
        return { visible = false, text = "", position = "left", keyPressed = false }
    end
    return {
        visible = st.visible == true,
        text = st.text or "",
        position = st.position or "left",
        keyPressed = st.keyPressed == true,
    }
end)

-- A resource restart mid-session asks the server for the current data.
TriggerServerEvent("amfw:server:requestPlayerData")
