-- Garage and impound points, the garage screen and the police impound command.
local isOpen, place = false, nil

local function nui(action, data)
    SendNUIMessage({ action = action, data = data })
end

local function close()
    if not isOpen then
        return
    end
    isOpen, place = false, nil
    SetNuiFocus(false, false)
    nui("close")
end

local function open(id)
    if isOpen or not ASX.IsPlayerLoaded() then
        return
    end
    CreateThread(function()
        local res = lib.callback.await("asx:garages:open", id)
        if type(res) ~= "table" or not res.ok then
            lib.notify({ title = "Garage", description = type(res) == "table" and res.error or "Try again in a moment", type = "error" })
            return
        end
        isOpen, place = true, id
        nui("open", res)
        SetNuiFocus(true, true)
    end)
end

local function point(id, p, prompt)
    if type(lib.blips) == "table" then
        lib.blips.add({ x = p.x, y = p.y, z = p.z, label = p.label })
    end
    if type(lib.target) == "table" and type(lib.target.addSphereZone) == "function" then
        lib.target.addSphereZone({
            coords = { x = p.x, y = p.y, z = p.z }, radius = 2.0, distance = ASXGarageConfig.reach, label = p.label,
            drawMarker = true, prompt = "[E] " .. prompt,
            options = { { name = "asx_garage_" .. id, label = prompt, onSelect = function() open(id) end } },
        })
    end
end

for id, g in pairs(ASXGarageConfig.garages) do
    point(id, g, "Garage")
end
point("impound", ASXGarageConfig.impound, "Impound lot")

local function request(name, ...)
    local args = table.pack(...)
    CreateThread(function()
        local res = place and lib.callback.await(name, table.unpack(args, 1, args.n))
        nui("result", type(res) == "table" and res or { ok = false, error = "no answer" })
    end)
end

RegisterNUICallback("takeout", function(d, cb) request("asx:garages:takeout", place, d.plate); cb({}) end)
RegisterNUICallback("park", function(_, cb) request("asx:garages:park", place); cb({}) end)
RegisterNUICallback("release", function(d, cb) request("asx:garages:release", d.plate, d.account); cb({}) end)
RegisterNUICallback("close", function(_, cb) close(); cb({}) end)

RegisterCommand("impound", function()
    CreateThread(function()
        local res = lib.callback.await("asx:garages:impound")
        if type(res) == "table" then
            lib.notify({ title = "Impound", description = res.ok and ("%s sent to the impound lot."):format(res.plate) or res.error, type = res.ok and "success" or "error" })
        end
    end)
end, false)

RegisterNetEvent("asx:garages:notice", function(text)
    lib.notify({ title = "Vehicle", description = tostring(text), type = "inform" })
end)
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
    if what == "garage" then
        open(arg)
    elseif what == "close" and isOpen then
        close()
    end
end)
