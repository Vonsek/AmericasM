-- Bank and ATM points and the banking screen. Requests only; the server decides.

local isOpen = false
local place = nil

local function nui(action, data)
    SendNUIMessage({ action = action, data = data })
end

local function close()
    if not isOpen then
        return
    end
    isOpen = false
    place = nil
    SetNuiFocus(false, false)
    nui("close")
end

local function open(id)
    if isOpen or not ASX.IsPlayerLoaded() then
        return
    end
    CreateThread(function()
        local res = lib.callback.await("asx:banking:open", id)
        if type(res) ~= "table" or not res.ok then
            lib.notify({ title = "Bank", description = type(res) == "table" and res.error or "This machine is out of order", type = "error" })
            return
        end
        place = id
        isOpen = true
        nui("open", res)
        SetNuiFocus(true, true)
    end)
end

for _, loc in ipairs(ASXBankingConfig.locations) do
    if loc.kind == "bank" and type(lib.blips) == "table" then
        lib.blips.add({ x = loc.x, y = loc.y, z = loc.z, label = loc.label })
    end
    if type(lib.target) == "table" and type(lib.target.addSphereZone) == "function" then
        lib.target.addSphereZone({
            coords = { x = loc.x, y = loc.y, z = loc.z },
            radius = 1.5,
            distance = ASXBankingConfig.interactDistance,
            label = loc.label,
            drawMarker = loc.kind == "bank",
            prompt = "[E] " .. (loc.kind == "bank" and "Bank" or "ATM"),
            options = {
                { name = "asx_bank_" .. loc.id, label = loc.kind == "bank" and "Use the bank" or "Use the ATM", onSelect = function() open(loc.id) end },
            },
        })
    end
end

local function request(name, ...)
    local args = table.pack(...)
    CreateThread(function()
        local res = place and lib.callback.await(name, place, table.unpack(args, 1, args.n))
        if type(res) ~= "table" then
            res = { ok = false, error = "no answer from the bank" }
        end
        nui("result", res)
    end)
end

RegisterNUICallback("deposit", function(d, cb) request("asx:banking:deposit", d.amount); cb({}) end)
RegisterNUICallback("withdraw", function(d, cb) request("asx:banking:withdraw", d.amount); cb({}) end)
RegisterNUICallback("transfer", function(d, cb) request("asx:banking:transfer", d.target, d.amount, d.note); cb({}) end)
RegisterNUICallback("company", function(d, cb) request("asx:banking:company", d.direction, d.amount); cb({}) end)
RegisterNUICallback("history", function(d, cb)
    CreateThread(function()
        local res = place and lib.callback.await("asx:banking:history", place, d.account, d.before)
        nui("history", { account = d.account, append = d.before ~= nil, res = res })
    end)
    cb({})
end)
RegisterNUICallback("close", function(_, cb) close(); cb({}) end)

RegisterNetEvent("asx:playerLogout", close)
-- Going down closes the window and hands the mouse back, as the weapon wheel does.
RegisterNetEvent("cta:death:downed", close)
AddEventHandler("onResourceStop", function(name)
    if name == GetCurrentResourceName() and isOpen then
        SetNuiFocus(false, false)
    end
end)

-- Local event used by the in-game check (asx-livecheck) to open or close this screen without key
-- presses. The server cannot send it, and every action on the screen is still checked server-side.
AddEventHandler("asx:dev:screen", function(what, arg)
    if what == "bank" then
        open(arg)
    elseif what == "close" and isOpen then
        close()
    end
end)
