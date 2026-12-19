-- FiveM vehicle handling: GetVehicleHandlingFloat/Int/Vector, SetVehicleHandlingFloat/Int/Vector
-- and SetVehicleHandlingField.
--
-- FiveM reads and writes the GTA V handling record a vehicle's model points at, so a change is
-- per model on this client (every car of that model), not per car. AmericasM does the same:
-- fields the engine research has tied to this game's handling data go to the game through the
-- AmericasM handling natives (client), the rest are kept per model so a script reads back what it
-- wrote. Values are checked (finite, within the field's range) before anything reaches the game.
--
-- Field names are GTA V's (CHandlingData, CCarHandlingData, ...). An unknown field of a known
-- class is typed by its prefix (f = float, n/str = int, vec = vector) and kept per model.

local num = function(v)
    if type(v) == "number" then
        return v
    end
    return tonumber(v)
end

-- kind: "f" float, "i" int, "v" vector. Ranges keep the game's physics sane: no zero mass, no
-- negative forces, no values the solver cannot take.
local F, I, V = "f", "i", "v"
local FIELDS = {
    CHandlingData = {
        fMass = { F, 1500.0, 1.0, 100000.0 },
        fInitialDragCoeff = { F, 10.0, 0.0, 1000.0 },
        fDownforceModifier = { F, 0.0, -100.0, 100.0 },
        fPopUpLightRotation = { F, 0.0, -360.0, 360.0 },
        fPercentSubmerged = { F, 85.0, 0.0, 100.0 },
        vecCentreOfMassOffset = { V, { 0.0, 0.0, 0.0 }, -10.0, 10.0 },
        vecInertiaMultiplier = { V, { 1.0, 1.0, 1.0 }, 0.01, 100.0 },
        fDriveBiasFront = { F, 0.0, 0.0, 1.0 },
        nInitialDriveGears = { I, 6, 1, 16 },
        fInitialDriveForce = { F, 0.3, 0.0, 100.0 },
        fDriveInertia = { F, 1.0, 0.01, 100.0 },
        fClutchChangeRateScaleUpShift = { F, 2.0, 0.01, 100.0 },
        fClutchChangeRateScaleDownShift = { F, 2.0, 0.01, 100.0 },
        fInitialDriveMaxFlatVel = { F, 44.0, 0.0, 1000.0 },
        fBrakeForce = { F, 1.0, 0.0, 100.0 },
        fBrakeBiasFront = { F, 0.5, 0.0, 1.0 },
        fHandBrakeForce = { F, 0.7, 0.0, 100.0 },
        fSteeringLock = { F, 0.70, 0.0, 3.1416 },
        fTractionCurveMax = { F, 2.5, 0.0, 100.0 },
        fTractionCurveMin = { F, 2.2, 0.0, 100.0 },
        fTractionCurveLateral = { F, 0.38, 0.0, 10.0 },
        fTractionSpringDeltaMax = { F, 0.15, 0.0, 10.0 },
        fLowSpeedTractionLossMult = { F, 1.0, 0.0, 100.0 },
        fCamberStiffnesss = { F, 0.0, -100.0, 100.0 },
        fTractionBiasFront = { F, 0.48, 0.0, 1.0 },
        fTractionLossMult = { F, 1.0, 0.0, 100.0 },
        fSuspensionForce = { F, 2.2, 0.0, 100.0 },
        fSuspensionCompDamp = { F, 1.4, 0.0, 100.0 },
        fSuspensionReboundDamp = { F, 2.2, 0.0, 100.0 },
        fSuspensionUpperLimit = { F, 0.12, -10.0, 10.0 },
        fSuspensionLowerLimit = { F, -0.14, -10.0, 10.0 },
        fSuspensionRaise = { F, 0.0, -10.0, 10.0 },
        fSuspensionBiasFront = { F, 0.5, 0.0, 1.0 },
        fAntiRollBarForce = { F, 0.8, 0.0, 100.0 },
        fAntiRollBarBiasFront = { F, 0.5, 0.0, 1.0 },
        fRollCentreHeightFront = { F, 0.4, -10.0, 10.0 },
        fRollCentreHeightRear = { F, 0.4, -10.0, 10.0 },
        fCollisionDamageMult = { F, 1.0, 0.0, 100.0 },
        fWeaponDamageMult = { F, 1.0, 0.0, 100.0 },
        fDeformationDamageMult = { F, 0.8, 0.0, 100.0 },
        fEngineDamageMult = { F, 1.5, 0.0, 100.0 },
        fPetrolTankVolume = { F, 65.0, 0.0, 10000.0 },
        fOilVolume = { F, 5.0, 0.0, 1000.0 },
        fSeatOffsetDistX = { F, 0.0, -10.0, 10.0 },
        fSeatOffsetDistY = { F, 0.0, -10.0, 10.0 },
        fSeatOffsetDistZ = { F, 0.0, -10.0, 10.0 },
        nMonetaryValue = { I, 35000, 0, 2147483647 },
        strModelFlags = { I, 0, -2147483648, 2147483647 },
        strHandlingFlags = { I, 0, -2147483648, 2147483647 },
        strDamageFlags = { I, 0, -2147483648, 2147483647 },
    },
    CCarHandlingData = {
        fBackEndPopUpCarImpulseMult = { F, 0.1, 0.0, 100.0 },
        fBackEndPopUpBuildingImpulseMult = { F, 0.03, 0.0, 100.0 },
        fBackEndPopUpMaxDeltaSpeed = { F, 0.6, 0.0, 100.0 },
        fToeFront = { F, 0.0, -10.0, 10.0 },
        fToeRear = { F, 0.0, -10.0, 10.0 },
        fCamberFront = { F, 0.0, -10.0, 10.0 },
        fCamberRear = { F, 0.0, -10.0, 10.0 },
        fCastor = { F, 0.0, -10.0, 10.0 },
        fEngineResistance = { F, 0.0, -100.0, 100.0 },
        fMaxDriveBiasTransfer = { F, -1.0, -1.0, 1.0 },
        fJumpForceScale = { F, 1.0, 0.0, 100.0 },
        fIncreasedRammingForceScale = { F, 1.0, 0.0, 100.0 },
        strAdvancedFlags = { I, 0, -2147483648, 2147483647 },
    },
    CBikeHandlingData = {},
    CFlyingHandlingData = {
        fThrust = { F, 0.5, 0.0, 100.0 },
        fThrustFallOff = { F, 0.01, 0.0, 10.0 },
        fYawMult = { F, -1.0, -100.0, 100.0 },
        fRollMult = { F, 1.0, -100.0, 100.0 },
        fPitchMult = { F, 1.0, -100.0, 100.0 },
    },
    CBoatHandlingData = {},
    CSeaPlaneHandlingData = {},
    CSubmarineHandlingData = {},
    CSpecialFlightHandlingData = {},
    CTrailerHandlingData = {},
    CVehicleWeaponHandlingData = {},
}

-- An unknown field of a known class: typed by its prefix, wide range, default 0.
local function guessField(field)
    if field:sub(1, 3) == "vec" then
        return { V, { 0.0, 0.0, 0.0 }, -1.0e6, 1.0e6 }
    elseif field:sub(1, 1) == "n" or field:sub(1, 3) == "str" then
        return { I, 0, -2147483648, 2147483647 }
    elseif field:sub(1, 1) == "f" then
        return { F, 0.0, -1.0e6, 1.0e6 }
    end
    return nil
end

local KIND_NAME = { f = "Float", i = "Int", v = "Vector" }

--- Builds the handling functions over `n`:
---   n.model(vehicle) -> model key, or nil when `vehicle` is not a vehicle;
---   n.read(vehicle, class, field, kind) -> engine value (number, or {x,y,z}), or nil when the
---       game's field is not reachable;
---   n.write(vehicle, class, field, kind, value) -> true when the game took the value;
---   n.vector(x, y, z) -> the script's vector type;
---   n.warn(msg) -> logs (called once per message).
function Compat.MakeVehicleHandling(n)
    local h = {}
    local perModel = {} -- model -> "class.field" -> value
    local warned = {}

    local function warnOnce(msg)
        if not warned[msg] then
            warned[msg] = true
            if n.warn then
                n.warn(msg)
            end
        end
    end

    -- The field's spec, or nil (and a warning) for an unknown class or field.
    local function spec(class, field)
        if type(class) ~= "string" or type(field) ~= "string" then
            warnOnce("handling: class and field must be strings")
            return nil
        end
        local fields = FIELDS[class]
        if fields == nil then
            warnOnce("handling: unknown class " .. class)
            return nil
        end
        local s = fields[field] or guessField(field)
        if s == nil then
            warnOnce("handling: unknown field " .. class .. "." .. field)
        end
        return s
    end

    local function clampNum(v, lo, hi)
        if v ~= v or v == math.huge or v == -math.huge then
            return nil
        end
        if v < lo then
            return lo
        elseif v > hi then
            return hi
        end
        return v
    end

    -- The checked value for `s`, or nil when it is not usable.
    local function clean(s, value)
        local kind, lo, hi = s[1], s[3], s[4]
        if kind == V then
            if type(value) ~= "table" and type(value) ~= "userdata" then
                return nil
            end
            local x = num(value.x or value[1])
            local y = num(value.y or value[2])
            local z = num(value.z or value[3])
            if x == nil or y == nil or z == nil then
                return nil
            end
            x, y, z = clampNum(x, lo, hi), clampNum(y, lo, hi), clampNum(z, lo, hi)
            if x == nil or y == nil or z == nil then
                return nil
            end
            return { x, y, z }
        end
        local v = num(value)
        if v == nil then
            return nil
        end
        v = clampNum(v, lo, hi)
        if v == nil then
            return nil
        end
        if kind == I then
            v = math.tointeger(v >= 0 and math.floor(v) or math.ceil(v))
        end
        return v
    end

    local function out(kind, v)
        if kind == V then
            return n.vector(v[1], v[2], v[3])
        end
        return v
    end

    local function get(kind, vehicle, class, field)
        local zero = kind == V and n.vector(0.0, 0.0, 0.0) or (kind == I and 0 or 0.0)
        local s = spec(class, field)
        local model = n.model(vehicle)
        if s == nil or model == nil then
            if model == nil then
                warnOnce("handling: Get" .. KIND_NAME[kind] .. " on a handle that is not a vehicle")
            end
            return zero
        end
        if s[1] ~= kind then
            warnOnce("handling: " .. class .. "." .. field .. " is not a " .. KIND_NAME[kind])
            return zero
        end
        local live = n.read(vehicle, class, field, kind)
        if live ~= nil then
            local v = clean({ kind, nil, -math.huge, math.huge }, live)
            if v ~= nil then
                return out(kind, v)
            end
        end
        local stored = perModel[model] and perModel[model][class .. "." .. field]
        if stored ~= nil then
            return out(kind, stored)
        end
        local d = s[2]
        if kind == V then
            return n.vector(d[1], d[2], d[3])
        end
        return d
    end

    local function set(kind, vehicle, class, field, value)
        local s = spec(class, field)
        local model = n.model(vehicle)
        if s == nil or model == nil then
            if model == nil then
                warnOnce("handling: Set" .. KIND_NAME[kind] .. " on a handle that is not a vehicle")
            end
            return
        end
        if s[1] ~= kind then
            warnOnce("handling: " .. class .. "." .. field .. " is not a " .. KIND_NAME[kind])
            return
        end
        local v = clean(s, value)
        if v == nil then
            warnOnce("handling: bad value for " .. class .. "." .. field)
            return
        end
        perModel[model] = perModel[model] or {}
        perModel[model][class .. "." .. field] = v
        if not n.write(vehicle, class, field, kind, v) then
            warnOnce("handling: " .. class .. "." .. field .. " is kept for scripts only (the game has no such value)")
        end
    end

    h.GetVehicleHandlingFloat = function(vehicle, class, field)
        return get(F, vehicle, class, field)
    end
    h.GetVehicleHandlingInt = function(vehicle, class, field)
        return get(I, vehicle, class, field)
    end
    h.GetVehicleHandlingVector = function(vehicle, class, field)
        return get(V, vehicle, class, field)
    end
    h.SetVehicleHandlingFloat = function(vehicle, class, field, value)
        set(F, vehicle, class, field, value)
    end
    h.SetVehicleHandlingInt = function(vehicle, class, field, value)
        set(I, vehicle, class, field, value)
    end
    h.SetVehicleHandlingVector = function(vehicle, class, field, value)
        set(V, vehicle, class, field, value)
    end
    -- FiveM: the value's Lua type picks the setter.
    h.SetVehicleHandlingField = function(vehicle, class, field, value)
        local s = spec(class, field)
        if s == nil then
            return
        end
        if s[1] == I and math.type(value) ~= "integer" and num(value) ~= nil then
            value = math.tointeger(math.floor(num(value)))
        end
        set(s[1], vehicle, class, field, value)
    end
    -- Not FiveM: forget this client's changes for a model (tests, resource restarts).
    h.ResetVehicleHandlingOverrides = function(model)
        if model == nil then
            perModel = {}
        else
            perModel[model] = nil
        end
    end
    return h
end

Compat.HandlingFields = FIELDS

local handlingNames = {
    "GetVehicleHandlingFloat", "GetVehicleHandlingInt", "GetVehicleHandlingVector",
    "SetVehicleHandlingFloat", "SetVehicleHandlingInt", "SetVehicleHandlingVector",
    "SetVehicleHandlingField",
}

-- The engine side: the client's GetVehicleHandlingGameValue / SetVehicleHandlingGameValue
-- (vehicle, class, field[, value]). They answer only fields confirmed in the running game; for
-- the rest (and on builds without them) the value is kept per model only.
local function engineBackend()
    local gameRead = rawget(_G, "GetVehicleHandlingGameValue")
    local gameWrite = rawget(_G, "SetVehicleHandlingGameValue")
    local function nativeTarget(vehicle)
        if Compat.VehicleNetId then
            return Compat.VehicleNetId(vehicle) or vehicle
        end
        return vehicle
    end
    return {
        model = function(vehicle)
            if not Compat.IsEntityAVehicle(vehicle) then
                return nil
            end
            local m = Compat.GetEntityModel(vehicle)
            return m ~= 0 and m or nativeTarget(vehicle)
        end,
        read = function(vehicle, class, field, kind)
            if type(gameRead) ~= "function" then
                return nil
            end
            local ok, v = pcall(gameRead, nativeTarget(vehicle), class, field)
            if not ok or v == nil then
                return nil
            end
            if kind == V then
                if type(v) ~= "table" and type(v) ~= "userdata" then
                    return nil
                end
                return { v.x or v[1], v.y or v[2], v.z or v[3] }
            end
            v = num(v)
            if v ~= nil and kind == I then
                v = math.tointeger(math.floor(v + 0.5))
            end
            return v
        end,
        write = function(vehicle, class, field, kind, v)
            if type(gameWrite) ~= "function" then
                return false
            end
            local value = kind == V and { v[1] + 0.0, v[2] + 0.0, v[3] + 0.0 } or v
            local ok, took = pcall(gameWrite, nativeTarget(vehicle), class, field, value)
            return ok and took == true
        end,
        vector = function(x, y, z)
            if Compat.vector3 then
                return Compat.vector3(x, y, z)
            end
            return { x = x, y = y, z = z }
        end,
        warn = function(msg)
            print("[americasm-compat-fivem] " .. msg)
        end,
    }
end

Compat._registerSideInstaller(function(installIfMissing)
    local h = Compat.MakeVehicleHandling(engineBackend())
    local added = {}
    for _, name in ipairs(handlingNames) do
        Compat[name] = h[name]
        if installIfMissing(name, h[name]) then
            added[#added + 1] = name
        end
    end
    return added
end)

--- Runs the handling functions over a fake game, for tests.
function Compat.VehicleHandlingProbe()
    local game = { ["CHandlingData.fBrakeForce"] = 0.8 }
    local writes = {}
    local logs = {}
    local h = Compat.MakeVehicleHandling({
        model = function(v)
            if v == 7 or v == 8 then return 1001 end
            if v == 9 then return 2002 end
            return nil
        end,
        read = function(_, class, field, _)
            return game[class .. "." .. field]
        end,
        write = function(_, class, field, _, v)
            writes[#writes + 1] = class .. "." .. field
            if class .. "." .. field == "CHandlingData.fBrakeForce" then
                game["CHandlingData.fBrakeForce"] = v
                return true
            end
            return false
        end,
        vector = function(x, y, z) return { x = x, y = y, z = z } end,
        warn = function(msg) logs[#logs + 1] = msg end,
    })
    local r = {}
    r.brake = h.GetVehicleHandlingFloat(7, "CHandlingData", "fBrakeForce")
    h.SetVehicleHandlingFloat(7, "CHandlingData", "fBrakeForce", 2.5)
    r.brakeAfter = h.GetVehicleHandlingFloat(8, "CHandlingData", "fBrakeForce")
    r.massDefault = h.GetVehicleHandlingFloat(7, "CHandlingData", "fMass")
    h.SetVehicleHandlingFloat(7, "CHandlingData", "fMass", 2400.0)
    r.massSameModel = h.GetVehicleHandlingFloat(8, "CHandlingData", "fMass")
    r.massOtherModel = h.GetVehicleHandlingFloat(9, "CHandlingData", "fMass")
    h.SetVehicleHandlingFloat(7, "CHandlingData", "fMass", 0.0)
    r.massZeroClamped = h.GetVehicleHandlingFloat(7, "CHandlingData", "fMass")
    h.SetVehicleHandlingFloat(7, "CHandlingData", "fMass", 0 / 0)
    r.massAfterNaN = h.GetVehicleHandlingFloat(7, "CHandlingData", "fMass")
    h.SetVehicleHandlingFloat(7, "CHandlingData", "fMass", math.huge)
    r.massAfterInf = h.GetVehicleHandlingFloat(7, "CHandlingData", "fMass")
    h.SetVehicleHandlingInt(7, "CHandlingData", "nInitialDriveGears", 99)
    r.gears = h.GetVehicleHandlingInt(7, "CHandlingData", "nInitialDriveGears")
    r.gearsType = math.type(r.gears)
    h.SetVehicleHandlingVector(7, "CHandlingData", "vecCentreOfMassOffset", { x = 0.0, y = 0.1, z = -0.2 })
    local com = h.GetVehicleHandlingVector(7, "CHandlingData", "vecCentreOfMassOffset")
    r.comY, r.comZ = com.y, com.z
    h.SetVehicleHandlingField(7, "CHandlingData", "nInitialDriveGears", 4.7)
    r.fieldGears = h.GetVehicleHandlingInt(7, "CHandlingData", "nInitialDriveGears")
    h.SetVehicleHandlingField(7, "CHandlingData", "fTractionCurveMax", 3.1)
    r.fieldTraction = h.GetVehicleHandlingFloat(7, "CHandlingData", "fTractionCurveMax")
    r.wrongKind = h.GetVehicleHandlingInt(7, "CHandlingData", "fMass")
    r.notVehicle = h.GetVehicleHandlingFloat(42, "CHandlingData", "fMass")
    h.SetVehicleHandlingFloat(42, "CHandlingData", "fMass", 10.0)
    r.badClass = h.GetVehicleHandlingFloat(7, "CNotAClass", "fMass")
    r.badArgs = h.GetVehicleHandlingFloat(7, nil, 5)
    h.SetVehicleHandlingFloat(7, "CCarHandlingData", "fSomethingNew", 1.25)
    r.guessed = h.GetVehicleHandlingFloat(8, "CCarHandlingData", "fSomethingNew")
    r.badString = (pcall(h.SetVehicleHandlingFloat, 7, "CHandlingData", "fBrakeForce", "fast"))
    r.brakeAfterBad = h.GetVehicleHandlingFloat(7, "CHandlingData", "fBrakeForce")
    h.SetVehicleHandlingFloat(9, "CHandlingData", "fMass", 3100.0)
    h.ResetVehicleHandlingOverrides(1001)
    r.massAfterResetOne = h.GetVehicleHandlingFloat(7, "CHandlingData", "fMass")
    r.massOtherAfterResetOne = h.GetVehicleHandlingFloat(9, "CHandlingData", "fMass")
    h.ResetVehicleHandlingOverrides()
    r.massAfterResetAll = h.GetVehicleHandlingFloat(9, "CHandlingData", "fMass")
    r.writes = #writes
    r.logs = #logs
    return r
end
