-- Garages and impound. Cars are spawned and removed by asx-vehicles; this resource decides
-- where and when.

local C = ASXGarageConfig
local releasing = {} -- plate -> true while an impound release runs

local function db(fn, ...)
    local ok, a = pcall(fn, ...)
    if not ok then
        local msg = tostring(a)
        if msg:find("CreateThread", 1, true) or msg:find("DB calls per tick", 1, true) then
            return nil, "busy"
        end
        print(("[asx-garages] database error: %s"):format(msg))
        return nil, "failed"
    end
    return a
end

local function vehicles(name, ...)
    return exports["asx-vehicles"][name](...)
end

local service = {} -- src -> plate of the job service vehicle that player has out

local function onDuty(src, jobName)
    local xPlayer = ASX.GetPlayerFromId(src)
    local job = xPlayer and xPlayer.getJob()
    return type(job) == "table" and job.name == jobName and job.onduty == true
end

local function dropService(src)
    if service[src] then
        vehicles("Despawn", service[src], "stored", "", 0)
        service[src] = nil
    end
end

AddEventHandler("asx:setJob", function(src, job)
    if service[src] and not (type(job) == "table" and job.onduty) then
        dropService(src)
    end
end)
AddEventHandler("playerDropped", function() dropService(source) end)
AddEventHandler("asx:playerLogout", function(src) dropService(src) end)

local function near(src, point, reach)
    local x, y, z = GetPlayerCoords(src)
    if not tonumber(x) then
        return false
    end
    local dx, dy, dz = x - point.x, y - point.y, z - point.z
    return dx * dx + dy * dy + dz * dz <= reach * reach
end

local function placeOf(src, id)
    if id == "impound" then
        return near(src, C.impound, C.reach + 2) and C.impound or nil
    end
    local g = C.garages[id]
    return g and near(src, g, C.reach + 2) and g or nil
end

local function garageLabel(id)
    return id == "impound" and C.impound.label or (C.garages[id] and C.garages[id].label) or id
end

local function state(src, id)
    local xPlayer = ASX.GetPlayerFromId(src)
    local g = C.garages[id]
    if g and g.job then
        if service[src] and vehicles("GetSpawned", service[src]) == nil then
            service[src] = nil
        end
        local list = {}
        for _, m in ipairs(g.vehicles) do
            list[#list + 1] = { model = m, label = vehicles("GetCatalog")[m].label }
        end
        return { ok = true, id = id, label = g.label, service = list, out = service[src], vehicles = {}, parkable = service[src] }
    end
    local list = {}
    for _, v in ipairs(vehicles("GetOwned", xPlayer.citizenid) or {}) do
        list[#list + 1] = {
            plate = v.plate, label = v.label, class = v.class, state = v.state,
            garage = v.garage, garageLabel = garageLabel(v.garage), fee = v.impound_fee,
            here = id ~= "impound" and v.state == "stored" and v.garage == id,
        }
    end
    local parkable = nil
    if id ~= "impound" then
        local car = vehicles("NearestSpawned", src, C.parkReach)
        if car and (car.owner == xPlayer.citizenid or vehicles("HasKey", xPlayer.citizenid, car.plate)) then
            parkable = car.plate
        end
    end
    return {
        ok = true, id = id, label = garageLabel(id), impound = id == "impound", vehicles = list, parkable = parkable,
        cash = ASX.core("GetMoney", src, "cash") or 0, bank = ASX.core("GetMoney", src, "bank") or 0,
    }
end

local function guarded(src, id)
    if not lib.throttle("asx:garages", src, 8, 3) then
        return nil, "slow down"
    end
    if ASX.GetPlayerFromId(src) == nil then
        return nil, "no character loaded"
    end
    if placeOf(src, id) == nil then
        return nil, "you are too far away"
    end
    local g = C.garages[id]
    if g and g.job and not onDuty(src, g.job) then
        return nil, "only " .. g.job .. " on duty can use this garage"
    end
    return true
end

local function reply(src, id, ok, err)
    local res = state(src, id)
    if not ok then
        res.ok, res.error = false, err == "insufficient funds" and "not enough money" or (err or "failed")
    end
    return res
end

lib.callback.register("asx:garages:open", function(src, id)
    local ok, err = guarded(src, id)
    if not ok then
        return { ok = false, error = err }
    end
    return state(src, id)
end)

lib.callback.register("asx:garages:takeout", function(src, id, plate)
    local ok, err = guarded(src, id)
    if not ok or id == "impound" then
        return { ok = false, error = err or "invalid request" }
    end
    local g = C.garages[id]
    if g.job then
        if service[src] and vehicles("GetSpawned", service[src]) == nil then
            service[src] = nil -- destroyed or deleted: free the slot
        end
        if service[src] then
            return reply(src, id, false, "return your service vehicle first")
        end
        local allowed = false
        for _, m in ipairs(g.vehicles) do allowed = allowed or m == plate end
        if not allowed then
            return reply(src, id, false, "vehicle not found")
        end
        local res = vehicles("SpawnTemp", src, plate, g.x, g.y, g.z, g.heading)
        if res.ok then
            service[src] = res.value
        end
        return reply(src, id, res.ok, res.error)
    end
    local xPlayer = ASX.GetPlayerFromId(src)
    local row = db(MySQL.single.await, "SELECT citizenid, garage, state FROM asx_vehicles WHERE plate = ?", { tostring(plate) })
    if row == nil or row.citizenid ~= xPlayer.citizenid then
        return reply(src, id, false, "vehicle not found")
    end
    if row.state ~= "stored" or row.garage ~= id then
        return reply(src, id, false, "that vehicle is not parked here")
    end
    local res = vehicles("Spawn", src, plate, g.x, g.y, g.z, g.heading)
    return reply(src, id, res.ok, res.error)
end)

lib.callback.register("asx:garages:park", function(src, id)
    local ok, err = guarded(src, id)
    if not ok or id == "impound" then
        return { ok = false, error = err or "invalid request" }
    end
    if C.garages[id].job then
        if not service[src] then
            return reply(src, id, false, "you have no service vehicle out")
        end
        local car = vehicles("NearestSpawned", src, C.parkReach)
        if car == nil or car.plate ~= service[src] then
            return reply(src, id, false, "bring your vehicle closer")
        end
        dropService(src)
        return reply(src, id, true)
    end
    local xPlayer = ASX.GetPlayerFromId(src)
    local car = vehicles("NearestSpawned", src, C.parkReach)
    if car == nil or (car.owner ~= xPlayer.citizenid and not vehicles("HasKey", xPlayer.citizenid, car.plate)) then
        return reply(src, id, false, "bring your vehicle closer")
    end
    -- Driving in and parking is normal; only someone else inside stops it.
    for seat, pid in pairs(car.seats or {}) do
        if tonumber(pid) ~= src or (tonumber(seat) or 0) ~= -1 then
            return reply(src, id, false, "everyone else must get out of the vehicle first")
        end
    end
    local res = vehicles("Despawn", car.plate, "stored", id, 0)
    return reply(src, id, res.ok, res.error)
end)

lib.callback.register("asx:garages:release", function(src, plate, account)
    local ok, err = guarded(src, "impound")
    if not ok then
        return { ok = false, error = err }
    end
    plate = tostring(plate)
    if releasing[plate] then
        return reply(src, "impound", false, "busy")
    end
    releasing[plate] = true
    local xPlayer = ASX.GetPlayerFromId(src)
    local done, a, b = pcall(function()
        local row = db(MySQL.single.await, "SELECT citizenid, state, impound_fee FROM asx_vehicles WHERE plate = ?", { plate })
        if row == nil or row.citizenid ~= xPlayer.citizenid or row.state ~= "impound" then
            return false, "that vehicle is not here"
        end
        local step = {
            query = "UPDATE asx_vehicles SET state = 'stored', garage = ?, impound_fee = 0, state_changed_at = ? WHERE plate = ? AND state = 'impound'",
            values = { C.impound.releaseTo, os.time(), plate },
        }
        if row.impound_fee > 0 then
            local payAccount = account == "cash" and "cash" or "bank"
            local paid, payErr = ASX.core("ChangeMoneyWith", src, payAccount, -row.impound_fee, "Impound release " .. plate, { step })
            if not paid then
                return false, payErr
            end
            -- The step is part of the payment's transaction but cannot report rows changed: confirm
            -- the car really left the impound, and give the fee back when it did not.
            local after = db(MySQL.single.await, "SELECT state FROM asx_vehicles WHERE plate = ?", { plate })
            if after == nil or after.state ~= "stored" then
                local refunded, refundErr = ASX.core("AddMoney", src, payAccount, row.impound_fee, "Impound release refund " .. plate)
                if not refunded then
                    print(("[asx-garages] impound release refund FAILED: %s plate=%s fee=%s account=%s: %s"):format(
                        tostring(xPlayer.citizenid), plate, tostring(row.impound_fee), payAccount, tostring(refundErr)))
                end
                return false, "that vehicle is not here"
            end
            return true
        end
        local n = db(MySQL.update.await, step.query, step.values)
        if (n or 0) < 1 then
            return false, "that vehicle is not here"
        end
        return true
    end)
    releasing[plate] = nil
    if not done then
        print(("[asx-garages] release error: %s"):format(tostring(a)))
        return reply(src, "impound", false, "failed")
    end
    return reply(src, "impound", a, b)
end)

--- Police on duty impound the closest vehicle.
lib.callback.register("asx:garages:impound", function(src)
    if not lib.throttle("asx:garages", src, 8, 3) then
        return { ok = false, error = "slow down" }
    end
    local xPlayer = ASX.GetPlayerFromId(src)
    local job = xPlayer and xPlayer.getJob()
    if type(job) ~= "table" or not C.impoundJobs[job.name] or not job.onduty then
        return { ok = false, error = "only police on duty can impound" }
    end
    local car = vehicles("NearestSpawned", src, 6.0)
    if car == nil then
        return { ok = false, error = "no vehicle close enough" }
    end
    if car.occupied then
        return { ok = false, error = "someone is still inside that vehicle" }
    end
    local res = vehicles("Despawn", car.plate, "impound", "", C.impoundFee)
    if res.ok then
        print(("[asx-garages] impound: %s (%s) impounded %s owned by %s"):format(tostring(xPlayer.citizenid), tostring(job.name), car.plate, tostring(car.owner)))
        db(MySQL.update.await, "INSERT INTO asx_audit (created_at, action, actor, target, amount, data) VALUES (?, ?, ?, ?, ?, ?)",
            { os.time(), "garage.impound", xPlayer.citizenid, car.owner, C.impoundFee, ('{"plate":"%s"}'):format(car.plate) })
        local owner = ASX.GetPlayerFromCitizenId(car.owner)
        if owner then
            TriggerClientEvent("asx:garages:notice", owner.source, ("Your vehicle %s was impounded. Collect it at %s."):format(car.plate, C.impound.label))
        end
    end
    return { ok = res.ok, error = res.error, plate = car.plate }
end)
