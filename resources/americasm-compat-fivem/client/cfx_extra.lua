-- FiveM client names added for the 4.0 parity push (team/40p-cli).
-- Batch 1: the entity finders (FindFirst/FindNext/EndFind for peds, vehicles, objects and
-- pickups) over the entities this client knows (Compat.GetGamePool), and GetCurrentGameName.

local finders = {}
local nextFinder = 1

local function startFind(pool)
    local list = Compat.GetGamePool(pool)
    if #list == 0 then
        return -1, 0
    end
    local handle = nextFinder
    nextFinder = nextFinder + 1
    finders[handle] = { list = list, index = 1 }
    return handle, list[1]
end

local function stepFind(handle)
    local f = finders[handle]
    if not f then
        return false, 0
    end
    f.index = f.index + 1
    local entity = f.list[f.index]
    if entity == nil then
        return false, 0
    end
    return true, entity
end

local function endFind(handle)
    finders[handle] = nil
end

--- Open finders (for tests).
function Compat.OpenFinderCount()
    local n = 0
    for _ in pairs(finders) do
        n = n + 1
    end
    return n
end

Compat.FindFirstPed = function() return startFind("CPed") end
Compat.FindNextPed = stepFind
Compat.EndFindPed = endFind
Compat.FindFirstVehicle = function() return startFind("CVehicle") end
Compat.FindNextVehicle = stepFind
Compat.EndFindVehicle = endFind
Compat.FindFirstObject = function() return startFind("CObject") end
Compat.FindNextObject = stepFind
Compat.EndFindObject = endFind
Compat.FindFirstPickup = function() return startFind("CPickup") end
Compat.FindNextPickup = stepFind
Compat.EndFindPickup = endFind

--- The game this runs in, as FiveM names it.
Compat.GetCurrentGameName = function() return "gta5" end

-- Packed event arguments. `msgpack.pack_args(...)` keeps the values as they are (as on the
-- server); a real MessagePack string (from a script's own packer) is decoded here.
local MAX_PACK_DEPTH = 32

local function mpDecode(s, pos, depth)
    if depth > MAX_PACK_DEPTH then
        error("msgpack: nested too deep")
    end
    local b = s:byte(pos)
    if b == nil then
        error("msgpack: truncated")
    end
    local function arr(n, p)
        local t = {}
        for i = 1, n do
            t[i], p = mpDecode(s, p, depth + 1)
        end
        return t, p
    end
    local function map(n, p)
        local t = {}
        for _ = 1, n do
            local k, v
            k, p = mpDecode(s, p, depth + 1)
            v, p = mpDecode(s, p, depth + 1)
            if k ~= nil then
                t[k] = v
            end
        end
        return t, p
    end
    if b <= 0x7f then return b, pos + 1 end
    if b >= 0xe0 then return b - 0x100, pos + 1 end
    if b >= 0x80 and b <= 0x8f then return map(b - 0x80, pos + 1) end
    if b >= 0x90 and b <= 0x9f then return arr(b - 0x90, pos + 1) end
    if b >= 0xa0 and b <= 0xbf then
        local n = b - 0xa0
        return s:sub(pos + 1, pos + n), pos + 1 + n
    end
    if b == 0xc0 then return nil, pos + 1 end
    if b == 0xc2 then return false, pos + 1 end
    if b == 0xc3 then return true, pos + 1 end
    local fmt = ({
        [0xca] = ">f", [0xcb] = ">d", [0xcc] = ">I1", [0xcd] = ">I2", [0xce] = ">I4", [0xcf] = ">I8",
        [0xd0] = ">i1", [0xd1] = ">i2", [0xd2] = ">i4", [0xd3] = ">i8",
    })[b]
    if fmt then
        return string.unpack(fmt, s, pos + 1)
    end
    local lenFmt = ({ [0xd9] = ">I1", [0xda] = ">I2", [0xdb] = ">I4", [0xc4] = ">I1", [0xc5] = ">I2", [0xc6] = ">I4" })[b]
    if lenFmt then
        local n, p = string.unpack(lenFmt, s, pos + 1)
        if p + n - 1 > #s then
            error("msgpack: truncated")
        end
        return s:sub(p, p + n - 1), p + n
    end
    if b == 0xdc or b == 0xdd then
        local n, p = string.unpack(b == 0xdc and ">I2" or ">I4", s, pos + 1)
        if n > #s then error("msgpack: bad length") end
        return arr(n, p)
    end
    if b == 0xde or b == 0xdf then
        local n, p = string.unpack(b == 0xde and ">I2" or ">I4", s, pos + 1)
        if n > #s then error("msgpack: bad length") end
        return map(n, p)
    end
    if (b >= 0xc7 and b <= 0xc9) or (b >= 0xd4 and b <= 0xd8) then
        error("msgpack: ext type") -- FiveM's packed vectors and quaternions
    end
    error(("msgpack: unsupported type 0x%02x"):format(b))
end

--- The event arguments of a payload: a `msgpack.pack_args` result or a MessagePack string
--- holding an array. Returns a packed table (`n` set), or nil for anything else.
function Compat.UnpackEventPayload(payload, len)
    if type(payload) == "table" and type(payload.args) == "table" then
        return payload.args
    end
    if type(payload) ~= "string" then
        return nil
    end
    local n = math.tointeger(tonumber(len))
    if n ~= nil and n >= 0 and n < #payload then
        payload = payload:sub(1, n)
    end
    if payload == "" then
        return { n = 0 }
    end
    local ok, v, next = pcall(mpDecode, payload, 1, 0)
    if not ok and tostring(v):find("msgpack: ext type", 1, true) and type(Compat.Unsupported) == "function" then
        Compat.Unsupported("packed vector or quaternion event arguments",
            "send x, y, z as numbers (or a table) instead of vector3 values")
    end
    if not ok or type(v) ~= "table" or next ~= #payload + 1 then
        return nil
    end
    local count = 0
    for k in pairs(v) do
        if math.type(k) ~= "integer" or k < 1 then
            return nil
        end
        if k > count then count = k end
    end
    -- Every argument takes at least one byte: a bigger index is a hostile map, not arguments.
    if count > #payload then
        return nil
    end
    v.n = count
    return v
end

--- Bytes from hex text (for tests: binary strings do not cross exports).
function Compat.FromHex(hex)
    return (tostring(hex):gsub("%x%x", function(h) return string.char(tonumber(h, 16)) end))
end

--- Test helpers: decode or send a payload given as hex.
function Compat.UnpackHexPayload(hex)
    local b = Compat.FromHex(hex)
    local args = Compat.UnpackEventPayload(b, #b)
    if args == nil then
        return nil
    end
    local out = { n = args.n }
    for i = 1, args.n do
        out["a" .. i] = args[i]
    end
    return out
end

function Compat.SendHexPayload(name, hex)
    local b = Compat.FromHex(hex)
    return Compat.TriggerServerEventInternal(name, b, #b)
end

if Compat.msgpack == nil then
    Compat.msgpack = {
        pack_args = function(...)
            local packed = table.pack(...)
            return setmetatable({ args = packed }, {
                __index = { len = function() return 0 end },
            })
        end,
        unpack_args = function(payload)
            local args = Compat.UnpackEventPayload(payload)
            if args then
                return table.unpack(args, 1, args.n)
            end
        end,
    }
end

--- `TriggerServerEventInternal(name, payload, length)`: the server event with packed arguments.
function Compat.TriggerServerEventInternal(eventName, payload, len)
    local args = Compat.UnpackEventPayload(payload, len)
    if type(eventName) ~= "string" or args == nil then
        return false
    end
    return Compat.TriggerServerEvent(eventName, table.unpack(args, 1, args.n))
end

--- `TriggerLatentServerEventInternal(name, payload, length, bps)`: as above; events here are
--- not rate-limited per call, so `bps` is not used.
function Compat.TriggerLatentServerEventInternal(eventName, payload, len, _bps)
    return Compat.TriggerServerEventInternal(eventName, payload, len)
end

--- How compat registers a NUI callback (tests swap it).
function Compat._registerNui(name, fn)
    if type(RegisterNUICallback) == "function" then
        RegisterNUICallback(name, fn)
    end
end

--- `RegisterNuiCallbackType(name)`: NUI posts to `name` raise the local event
--- `__cfx_nui:<name>` with `(data, cb)`, as FiveM's own `RegisterNUICallback` does.
function Compat.RegisterNuiCallbackType(name)
    if type(name) ~= "string" or name == "" then
        return
    end
    Compat._registerNui(name, function(data, cb)
        if type(TriggerEvent) == "function" then
            TriggerEvent("__cfx_nui:" .. name, data, cb)
        end
    end)
end

-- Raw NUI callbacks: name -> handler(request, respond). Registered with the host once per
-- name; unregistering leaves the host's callback answering 404.
local rawNui = {}
local rawNuiHosted = {}

local function encodeBody(data)
    if type(data) == "string" then
        return data
    end
    if data == nil then
        return ""
    end
    if type(json) == "table" and type(json.encode) == "function" then
        local ok, s = pcall(json.encode, data)
        if ok and type(s) == "string" then
            return s
        end
    end
    return ""
end

local function decodeBody(body)
    if type(body) ~= "string" or body == "" then
        return {}
    end
    if type(json) == "table" and type(json.decode) == "function" then
        local ok, v = pcall(json.decode, body)
        if ok and v ~= nil then
            return v
        end
    end
    return body
end

--- `RegisterRawNuiCallback(name, handler)`: `handler(request, respond)` gets the request as
--- `{ method, path, headers, body }` (body is the posted text) and answers with
--- `respond({ status, headers, body })`; the page receives `body` (JSON is decoded). Status and
--- headers are not passed on: the page always gets HTTP 200.
function Compat.RegisterRawNuiCallback(name, handler)
    if type(name) ~= "string" or name == "" or type(handler) ~= "function" then
        return
    end
    rawNui[name] = handler
    if rawNuiHosted[name] then
        return
    end
    rawNuiHosted[name] = true
    Compat._registerNui(name, function(data, cb)
        local h = rawNui[name]
        if h == nil then
            cb({ ok = false, status = 404 })
            return
        end
        local request = {
            method = "POST",
            path = "/" .. name,
            headers = { ["Content-Type"] = "application/json; charset=UTF-8" },
            body = encodeBody(data),
        }
        h(request, function(response)
            local r = type(response) == "table" and response or {}
            cb(decodeBody(r.body))
        end)
    end)
end

--- `UnregisterRawNuiCallback(name)`: the page's posts to `name` get a 404 answer again.
function Compat.UnregisterRawNuiCallback(name)
    rawNui[name] = nil
end

--- Runs a NUI callback that compat registered, as the page would post it (for tests):
--- returns what the callback answered.
function Compat.NuiCallbackProbe(kind, name, data)
    local registered = {}
    local real = Compat._registerNui
    Compat._registerNui = function(n, fn) registered[n] = fn end
    local events = {}
    if kind == "type" then
        Compat.RegisterNuiCallbackType(name)
    elseif kind == "raw" then
        Compat.RegisterRawNuiCallback(name, function(req, respond)
            events[#events + 1] = req
            respond({ status = 200, body = encodeBody({ echo = req.body, method = req.method, path = req.path }) })
        end)
    end
    Compat._registerNui = real
    local fn = registered[name]
    if fn == nil then
        return { registered = false }
    end
    local answer
    fn(data, function(v) answer = v end)
    if kind == "raw" then
        Compat.UnregisterRawNuiCallback(name)
        local after
        fn(data, function(v) after = v end)
        rawNuiHosted[name] = nil
        return { registered = true, answer = answer, after = after, requests = #events }
    end
    return { registered = true, answer = answer }
end

Compat._registerSideInstaller(function(installIfMissing)
    local added = {}
    for _, name in ipairs({
        "FindFirstPed", "FindNextPed", "EndFindPed",
        "FindFirstVehicle", "FindNextVehicle", "EndFindVehicle",
        "FindFirstObject", "FindNextObject", "EndFindObject",
        "FindFirstPickup", "FindNextPickup", "EndFindPickup",
        "GetCurrentGameName",
        "RegisterNuiCallbackType", "RegisterRawNuiCallback", "UnregisterRawNuiCallback",
        "TriggerServerEventInternal", "TriggerLatentServerEventInternal", "msgpack",
    }) do
        if installIfMissing(name, Compat[name]) then
            added[#added + 1] = name
        end
    end
    return added
end)

-- ============================================================================
-- FiveM getters built on the game's own natives
-- ============================================================================
-- `n` holds the natives (so tests can pass their own): pedStamina, pedMaxStamina, changeStamina,
-- petrol (capacity and level of the tank) and entitySpeed.

local function num(v)
    v = tonumber(v)
    if v == nil or v ~= v then
        return nil
    end
    return v
end

function Compat.MakeNativeGetters(n)
    local g = {}
    -- Stamina of a player's character, through the ped natives (player IDs as FiveM passes them).
    g.GetPlayerStamina = function(player)
        return num(n.pedStamina(Compat.GetPlayerPed(player))) or 0.0
    end
    g.GetPlayerMaxStamina = function(player)
        return num(n.pedMaxStamina(Compat.GetPlayerPed(player))) or 0.0
    end
    -- The game only adds to stamina, so set it by adding the difference.
    g.SetPlayerStamina = function(player, stamina)
        local ped = Compat.GetPlayerPed(player)
        local want, now = num(stamina), num(n.pedStamina(ped))
        if want == nil or now == nil then
            return false
        end
        local max = num(n.pedMaxStamina(ped))
        if max ~= nil and max > 0.0 then
            want = math.min(want, max)
        end
        want = math.max(want, 0.0)
        if want ~= now then
            n.changeStamina(ped, want - now)
        end
        return true
    end
    -- A vehicle uses fuel when the game gives it a tank.
    g.DoesVehicleUseFuel = function(vehicle)
        return (num(n.petrol(vehicle)) or 0.0) > 0.0
    end
    -- The fuel gauge: the tank's level as a fraction, 0..1.
    g.GetVehicleDashboardFuel = function(vehicle)
        local cap, level = n.petrol(vehicle)
        cap, level = num(cap) or 0.0, num(level) or 0.0
        if cap <= 0.0 then
            return 0.0
        end
        return math.max(0.0, math.min(1.0, level / cap))
    end
    -- The speedometer shows the vehicle's speed, in meters per second.
    g.GetVehicleDashboardSpeed = function(vehicle)
        return num(n.entitySpeed(vehicle)) or 0.0
    end
    g.GetTrainSpeed = function(train)
        return num(n.entitySpeed(train)) or 0.0
    end
    -- This game has no GTA V Enhanced edition.
    g.IsGameEnhancedVersion = function()
        return false
    end
    return g
end

local nativeGetterNames = {
    "GetPlayerStamina", "GetPlayerMaxStamina", "SetPlayerStamina", "DoesVehicleUseFuel",
    "GetVehicleDashboardFuel", "GetVehicleDashboardSpeed", "GetTrainSpeed", "IsGameEnhancedVersion",
}

Compat._registerSideInstaller(function(installIfMissing)
    if type(InvokeNative) ~= "function" or type(Compat.MakeNamedNative) ~= "function" then
        return {}
    end
    local g = Compat.MakeNativeGetters({
        pedStamina = Compat.MakeNamedNative(0x76C5574A88A5E358, "f", "e"),
        pedMaxStamina = Compat.MakeNamedNative(0x49EC11AA34BD501D, "f", "e"),
        changeStamina = Compat.MakeNamedNative(0x3F1794613C2B48AB, "b", "ef"),
        petrol = Compat.MakeNamedNative(0x9D3825FF88C2ACF0, "0", "eFF"),
        entitySpeed = Compat.MakeNamedNative(0x5ACC207E04945AEF, "f", "e"),
    })
    local added = {}
    for _, name in ipairs(nativeGetterNames) do
        if installIfMissing(name, g[name]) then
            added[#added + 1] = name
        end
    end
    return added
end)

-- Picking an entity under a screen point: a line from the camera through the point
-- (`GetWorldCoordFromScreenCoord`), cast with the game's synchronous probe. `n` holds
-- screenRay(x, y) -> from, dir; probe(from, to, flags, ignore, options) -> handle;
-- result(handle) -> status, hit, endCoords, normal, entity; cursor() -> x, y in pixels;
-- resolution() -> width, height; localPed().
local SELECT_DISTANCE = 1000.0

function Compat.MakeEntitySelect(n)
    local s = {}
    s.SelectEntityAtPos = function(fracX, fracY, hitFlags, _precise)
        local x, y = num(fracX), num(fracY)
        if x == nil or y == nil or x < 0.0 or x > 1.0 or y < 0.0 or y > 1.0 then
            return 0
        end
        local from, dir = n.screenRay(x, y)
        if type(from) ~= "table" and type(from) ~= "userdata" or dir == nil
            or (dir.x == 0 and dir.y == 0 and dir.z == 0) then
            return 0 -- no camera yet
        end
        local to = {
            x = from.x + dir.x * SELECT_DISTANCE,
            y = from.y + dir.y * SELECT_DISTANCE,
            z = from.z + dir.z * SELECT_DISTANCE,
        }
        local flags = math.tointeger(num(hitFlags) or -1) or -1
        local handle = n.probe(from, Compat.vector3 and Compat.vector3(to.x, to.y, to.z) or to, flags,
            n.localPed(), 7)
        local _, hit, _, _, entity = n.result(handle)
        if (hit == true or hit == 1) and entity ~= nil and entity ~= 0 then
            return entity
        end
        return 0
    end
    s.SelectEntityAtCursor = function(hitFlags, precise)
        local cx, cy = n.cursor()
        local w, h = n.resolution()
        cx, cy, w, h = num(cx), num(cy), num(w), num(h)
        if cx == nil or cy == nil or w == nil or h == nil or w <= 0 or h <= 0 then
            return 0
        end
        return s.SelectEntityAtPos(cx / w, cy / h, hitFlags, precise)
    end
    return s
end

Compat._registerSideInstaller(function(installIfMissing)
    if type(InvokeNative) ~= "function" or type(Compat.MakeNamedNative) ~= "function" then
        return {}
    end
    local result = Compat.MakeNamedNative(0xAEF704E212175383, "i", "iBVVE")
    local resolution = Compat.MakeNamedNative(0xB7AE79EB148BBA50, "0", "II")
    local s = Compat.MakeEntitySelect({
        screenRay = function(x, y)
            if type(GetWorldCoordFromScreenCoord) ~= "function" then
                return nil
            end
            return GetWorldCoordFromScreenCoord(x, y)
        end,
        probe = Compat.MakeNamedNative(0x5CE1AA79C886F927, "i", "vviei"),
        result = result,
        cursor = function()
            if type(GetNuiCursorPosition) ~= "function" then
                return nil
            end
            return GetNuiCursorPosition()
        end,
        resolution = resolution,
        localPed = function() return Compat.PlayerPedId() end,
    })
    local added = {}
    for name, fn in pairs({
        SelectEntityAtPos = s.SelectEntityAtPos,
        SelectEntityAtCursor = s.SelectEntityAtCursor,
        GetShapeTestResult = result,
    }) do
        if installIfMissing(name, fn) then
            added[#added + 1] = name
        end
    end
    return added
end)

--- Runs the entity picker on fakes: the camera at the origin looking down +Y, a car (net 88) on
--- the screen centre, nothing elsewhere; the cursor is at the centre of a 1920x1080 screen.
function Compat.EntitySelectProbe()
    local probes = {}
    local s = Compat.MakeEntitySelect({
        screenRay = function(x, y)
            return { x = 0.0, y = 0.0, z = 0.0 }, { x = (x - 0.5), y = 1.0, z = (0.5 - y) }
        end,
        probe = function(from, to, flags, ignore, options)
            probes[#probes + 1] = { to = to, flags = flags, ignore = ignore, options = options }
            return #probes
        end,
        result = function(handle)
            local p = probes[handle]
            if math.abs(p.to.x) < 1.0 and math.abs(p.to.z) < 1.0 then
                return 2, 1, p.to, { x = 0, y = -1, z = 0 }, 88
            end
            return 2, 0, p.to, { x = 0, y = 0, z = 0 }, 0
        end,
        cursor = function() return 960, 540 end,
        resolution = function() return 1920, 1080 end,
        localPed = function() return 5 end,
    })
    local out = {
        centre = s.SelectEntityAtPos(0.5, 0.5, 2, false),
        corner = s.SelectEntityAtPos(0.0, 0.0),
        outside = s.SelectEntityAtPos(1.5, 0.5),
        cursor = s.SelectEntityAtCursor(-1),
    }
    out.toY = probes[1].to.y
    out.flags = probes[1].flags
    out.defaultFlags = probes[2].flags
    out.ignore = probes[1].ignore
    out.probes = #probes
    return out
end

--- Runs the getters above on fake natives, for tests: a ped with 40 of 100 stamina, a car with a
--- 60 l tank holding 15 l going 12.5 m/s, and a bike with no tank.
function Compat.NativeGettersProbe()
    local stamina, calls = 40.0, {}
    local g = Compat.MakeNativeGetters({
        pedStamina = function(_) return stamina end,
        pedMaxStamina = function(_) return 100.0 end,
        changeStamina = function(ped, d)
            calls[#calls + 1] = d
            stamina = stamina + d
            return true
        end,
        petrol = function(v)
            if v == 7 then return 60.0, 15.0 end
            return 0.0, 0.0
        end,
        entitySpeed = function(_) return 12.5 end,
    })
    local out = {
        stamina = g.GetPlayerStamina(-1), max = g.GetPlayerMaxStamina(-1),
        set = g.SetPlayerStamina(-1, 70.0), after = stamina, over = (g.SetPlayerStamina(-1, 500.0) and stamina),
        bad = g.SetPlayerStamina(-1, "x"), usesFuel = g.DoesVehicleUseFuel(7), bikeFuel = g.DoesVehicleUseFuel(8),
        gauge = g.GetVehicleDashboardFuel(7), noTank = g.GetVehicleDashboardFuel(8),
        speed = g.GetVehicleDashboardSpeed(7), train = g.GetTrainSpeed(9), enhanced = g.IsGameEnhancedVersion(),
    }
    out.calls = #calls
    out.firstDelta = calls[1]
    return out
end

--- Runs a whole finder walk and returns the entities (and the finder state afterwards), for tests.
function Compat.FindWalk(kind)
    local first = Compat["FindFirst" .. kind]
    local nxt = Compat["FindNext" .. kind]
    local done = Compat["EndFind" .. kind]
    local handle, entity = first()
    local out = {}
    if handle ~= -1 then
        out[1] = entity
        while true do
            local ok, e = nxt(handle)
            if not ok then break end
            out[#out + 1] = e
        end
        done(handle)
    end
    return { handle = handle, entities = out, open = Compat.OpenFinderCount() }
end

-- Vehicle classes and kinds. This game has no vehicle classes, so FiveM's class comes from the
-- class a resource's vehicles.meta gives the model (`data_file`), else from the game's own model
-- kind checks (car, bike, bicycle, quad bike, heli, plane, boat, train); a car reads as 1
-- (sedans).
local VEHICLE_CLASSES = {
    compact = 0, sedan = 1, suv = 2, coupe = 3, muscle = 4, sport_classic = 5, sports_classic = 5,
    sport = 6, sports = 6, super = 7, motorcycle = 8, off_road = 9, offroad = 9, industrial = 10,
    utility = 11, van = 12, cycle = 13, boat = 14, helicopter = 15, plane = 16, service = 17,
    emergency = 18, military = 19, commercial = 20, rail = 21, train = 21, open_wheel = 22,
}
Compat.VEHICLE_CLASS_SEDAN = 1

-- The game's model kind checks (IS_THIS_MODEL_A_*), most specific first: bicycles are bikes
-- too, jet skis are boats. FiveM class and GetVehicleType string per kind.
Compat.VEHICLE_KINDS = {
    { kind = "bicycle", hash = 0xD7CA5AE9D45F5198, class = 13, type = "bike", name = "IsThisModelABicycle" },
    { kind = "bike", hash = 0xDEDA33888CCE42E0, class = 8, type = "bike", name = "IsThisModelABike" },
    { kind = "quadbike", hash = 0xEAFCEB0E8164EABF, class = 9, type = "automobile", name = "IsThisModelAQuadbike" },
    { kind = "heli", hash = 0x6241EB3F464A92E9, class = 15, type = "heli", name = "IsThisModelAHeli" },
    { kind = "plane", hash = 0x535078529427C5E3, class = 16, type = "plane", name = "IsThisModelAPlane" },
    { kind = "jetski", hash = 0xB9874E62FB539C94, class = 14, type = "boat", name = "IsThisModelAJetski" },
    { kind = "boat", hash = 0xA48BC4EA86630383, class = 14, type = "boat" },
    { kind = "train", hash = 0x3E120E8B03F73707, class = 21, type = "train" },
    { kind = "car", hash = 0x53852E42645E00E9, class = 1, type = "automobile", name = "IsThisModelACar" },
}

--- The FiveM class id for a vehicles.meta class text (`VC_SEDAN`, `sedan`), or nil.
function Compat.VehicleClassFromText(text)
    if type(text) ~= "string" then
        return nil
    end
    local t = text:lower():gsub("^vc_", "")
    return VEHICLE_CLASSES[t]
end

--- Scripts pass a model name or its GetHashKey hash (signed or unsigned); the game's checks take
--- its model key, which `getKey(name)` gives. A number with no known name is taken as a key.
function Compat.ModelKeyOf(model, getKey)
    local name = type(model) == "string" and model:lower() or Compat.NameForHash(model)
    if name ~= nil and getKey ~= nil then
        return math.tointeger(getKey(name))
    end
    return math.tointeger(tonumber(model))
end

-- `n` holds modelKey(name) -> the game's model key, and check[kind](key) for each kind.
function Compat.MakeVehicleClass(n)
    local function kindOf(key)
        for _, k in ipairs(Compat.VEHICLE_KINDS) do
            local check = n.check[k.kind]
            if check ~= nil and check(key) == true then
                return k
            end
        end
        return nil
    end
    local function dataClass(name)
        local v = (Compat.DataVehicles or {})[name]
        return v and Compat.VehicleClassFromText(v.class)
    end
    local function classOfKey(key)
        if key == nil or key == 0 then
            return nil
        end
        for name in pairs(Compat.DataVehicles or {}) do
            local c = dataClass(name)
            if c ~= nil and n.modelKey(name) == key then
                return c
            end
        end
        local k = kindOf(key)
        return k and k.class or Compat.VEHICLE_CLASS_SEDAN
    end
    local function keyOfVehicle(vehicle)
        local st = Compat.VehicleState(vehicle)
        return st and math.tointeger(st.model) or nil
    end
    local s = { kindOf = kindOf }
    s.GetVehicleClass = function(vehicle)
        return classOfKey(keyOfVehicle(vehicle)) or 0
    end
    s.GetVehicleClassFromName = function(model)
        local name = type(model) == "string" and model:lower() or Compat.NameForHash(model)
        if name == nil then
            return 0
        end
        return dataClass(name) or classOfKey(n.modelKey(name)) or 0
    end
    -- FiveM's entity type strings; a vehicle of no known kind reads "automobile".
    s.GetVehicleType = function(vehicle)
        local key = keyOfVehicle(vehicle)
        if key == nil or key == 0 then
            return nil
        end
        local k = kindOf(key)
        return k and k.type or "automobile"
    end
    local function inKind(kinds)
        return function(ped)
            local veh = n.vehicleOf(ped)
            local key = veh and veh ~= 0 and keyOfVehicle(veh) or nil
            local k = key and kindOf(key)
            return k ~= nil and kinds[k.kind] == true
        end
    end
    s.IsPedInAnyHeli = inKind({ heli = true })
    s.IsPedInAnyPlane = inKind({ plane = true })
    s.IsPedInAnyBoat = inKind({ boat = true, jetski = true })
    s.IsPedInAnyTrain = inKind({ train = true })
    s.IsPedOnAnyBike = inKind({ bike = true, bicycle = true })
    return s
end

Compat._registerSideInstaller(function(installIfMissing)
    if type(Compat.MakeNamedNative) ~= "function" or type(InvokeNative) ~= "function" then
        return {}
    end
    local check = {}
    for _, k in ipairs(Compat.VEHICLE_KINDS) do
        check[k.kind] = Compat.MakeNamedNative(k.hash, "b", "h")
    end
    local s = Compat.MakeVehicleClass({
        modelKey = function(name)
            return type(GetModelKey) == "function" and math.tointeger(GetModelKey(name)) or nil
        end,
        check = check,
        vehicleOf = function(ped)
            return type(GetVehiclePedIsIn) == "function" and GetVehiclePedIsIn(ped, false) or 0
        end,
    })
    local added = {}
    local function add(name, fn)
        if installIfMissing(name, fn) then
            added[#added + 1] = name
        end
    end
    for _, name in ipairs({ "GetVehicleClass", "GetVehicleClassFromName", "GetVehicleType", "IsPedInAnyHeli",
        "IsPedInAnyPlane", "IsPedInAnyBoat", "IsPedInAnyTrain", "IsPedOnAnyBike" }) do
        add(name, s[name])
    end
    local function keyOf(model)
        return Compat.ModelKeyOf(model, type(GetModelKey) == "function" and GetModelKey or nil)
    end
    for _, k in ipairs(Compat.VEHICLE_KINDS) do
        if k.name then
            local kindCheck = check[k.kind]
            add(k.name, function(model)
                local key = keyOf(model)
                return key ~= nil and key ~= 0 and kindCheck(key) == true
            end)
        end
    end
    return added
end)

-- Player stamina from the game's ped stamina. The game adds stamina (ChangePedStamina adds,
-- clamped to the ped's maximum), so FiveM's fractions are fractions of that maximum.
-- `n` holds pedOf(player), stamina(ped), max(ped), add(ped, amount).
function Compat.MakePlayerStamina(n)
    local s = {}
    s.RestorePlayerStamina = function(player, fraction)
        local ped = n.pedOf(player)
        local max = tonumber(n.max(ped)) or 0.0
        local f = math.max(0.0, math.min(tonumber(fraction) or 0.0, 1.0))
        if max > 0.0 and f > 0.0 then
            n.add(ped, max * f)
        end
    end
    s.GetPlayerSprintStaminaRemaining = function(player)
        local ped = n.pedOf(player)
        local max = tonumber(n.max(ped)) or 0.0
        if max <= 0.0 then
            return 0.0
        end
        return math.max(0.0, math.min(100.0, 100.0 * (tonumber(n.stamina(ped)) or 0.0) / max))
    end
    return s
end

Compat._registerSideInstaller(function(installIfMissing)
    if type(Compat.MakeNamedNative) ~= "function" or type(InvokeNative) ~= "function" then
        return {}
    end
    local s = Compat.MakePlayerStamina({
        pedOf = function(player)
            return type(GetPlayerPed) == "function" and GetPlayerPed(player) or player
        end,
        stamina = Compat.MakeNamedNative(0x76C5574A88A5E358, "f", "e"),
        max = Compat.MakeNamedNative(0x49EC11AA34BD501D, "f", "e"),
        add = Compat.MakeNamedNative(0x3F1794613C2B48AB, "b", "ef"),
    })
    local added = {}
    for _, name in ipairs({ "RestorePlayerStamina", "GetPlayerSprintStaminaRemaining" }) do
        if installIfMissing(name, s[name]) then
            added[#added + 1] = name
        end
    end
    return added
end)

--- Test hook: stamina 30 of 120, then restore half of the maximum.
function Compat.PlayerStaminaProbe()
    local st = { [5] = 30.0 }
    local s = Compat.MakePlayerStamina({
        pedOf = function(p) return p + 4 end,
        stamina = function(ped) return st[ped] or 0.0 end,
        max = function(ped) return st[ped] and 120.0 or 0.0 end,
        add = function(ped, a) st[ped] = math.min(120.0, st[ped] + a) end,
    })
    local before = s.GetPlayerSprintStaminaRemaining(1)
    s.RestorePlayerStamina(1, 0.5)
    local after = s.GetPlayerSprintStaminaRemaining(1)
    s.RestorePlayerStamina(1, 5.0)
    return { before = before, after = after, full = s.GetPlayerSprintStaminaRemaining(1),
        none = s.GetPlayerSprintStaminaRemaining(9) }
end

--- `SetPedCoordsKeepVehicle(ped, x, y, z)`: a character in a vehicle moves with the vehicle;
--- one on foot moves alone. `n` holds vehicleOf(ped) and setCoords(entity, x, y, z).
function Compat.MakeSetPedCoordsKeepVehicle(n)
    return function(ped, x, y, z)
        local veh = n.vehicleOf(ped)
        local target = (veh ~= nil and veh ~= 0 and veh ~= -1 and veh ~= false) and veh or ped
        return n.setCoords(target, x, y, z)
    end
end

Compat._registerSideInstaller(function(installIfMissing)
    local fn = Compat.MakeSetPedCoordsKeepVehicle({
        vehicleOf = function(ped)
            return type(GetVehiclePedIsIn) == "function" and GetVehiclePedIsIn(ped, false) or 0
        end,
        setCoords = function(e, x, y, z)
            if type(SetEntityCoords) == "function" then
                return SetEntityCoords(e, x, y, z, false, false, false, false)
            end
        end,
    })
    return installIfMissing("SetPedCoordsKeepVehicle", fn) and { "SetPedCoordsKeepVehicle" } or {}
end)

--- Test hook: who SetPedCoordsKeepVehicle moves, on foot and in a vehicle.
function Compat.KeepVehicleProbe()
    local moved = {}
    local seats = { [7] = 0x100005 }
    local set = Compat.MakeSetPedCoordsKeepVehicle({
        vehicleOf = function(ped) return seats[ped] or 0 end,
        setCoords = function(e, x, y, z) moved[#moved + 1] = { e, x, y, z } end,
    })
    set(7, 1.0, 2.0, 3.0)
    set(8, 4.0, 5.0, 6.0)
    seats[9] = -1
    set(9, 7.0, 8.0, 9.0)
    return moved
end

--- Test hook: a name, its signed and unsigned hash and an unnamed number to model keys.
function Compat.ModelKeyProbe()
    local getKey = function(name) return ({ sultan = 0x17E47FD641C94862 })[name] or 0 end
    local h = Compat.GetHashKey("Sultan")
    local unsigned = h < 0 and h + 0x100000000 or h
    return {
        name = Compat.ModelKeyOf("SULTAN", getKey),
        signed = Compat.ModelKeyOf(h, getKey),
        unsigned = Compat.ModelKeyOf(unsigned, getKey),
        raw = Compat.ModelKeyOf(12345, getKey),
    }
end

--- Test hook: classes and kinds with fake game checks.
function Compat.VehicleClassProbe()
    local saved, savedState = Compat.DataVehicles, Compat.VehicleState
    Compat.DataVehicles = { polmav = { class = "VC_HELICOPTER" }, myvan = { class = "van" } }
    local keys = { polmav = 1515, myvan = 1212, dinghy = 14, freight = 21, sultan = 33, buzzard = 55,
        bmx = 88, sanchez = 77, seashark = 99 }
    local kinds = { [14] = "boat", [21] = "train", [33] = "car", [55] = "heli", [88] = "bicycle", [77] = "bike",
        [99] = "jetski", [1515] = "heli" }
    local check = {}
    for _, k in ipairs(Compat.VEHICLE_KINDS) do
        local kind = k.kind
        check[kind] = function(key)
            local real = kinds[key]
            -- The game's own overlaps: a bicycle is a bike too, a jet ski a boat.
            return real == kind or (kind == "bike" and real == "bicycle") or (kind == "boat" and real == "jetski")
        end
    end
    Compat.VehicleState = function(v)
        return ({ [0x100001] = { model = 55 }, [0x100002] = { model = 99 }, [0x100003] = { model = 88 } })[v]
    end
    local seats = { [7] = 0x100001, [8] = 0x100002 }
    local s = Compat.MakeVehicleClass({
        modelKey = function(name) return keys[name] end,
        check = check,
        vehicleOf = function(ped) return seats[ped] or 0 end,
    })
    local r = {
        heli = s.GetVehicleClassFromName("polmav"),
        van = s.GetVehicleClassFromName("MYVAN"),
        boat = s.GetVehicleClassFromName("dinghy"),
        train = s.GetVehicleClassFromName("freight"),
        car = s.GetVehicleClassFromName("sultan"),
        heliModel = s.GetVehicleClassFromName("buzzard"),
        bicycle = s.GetVehicleClassFromName("bmx"),
        bike = s.GetVehicleClassFromName("sanchez"),
        unknown = s.GetVehicleClassFromName("nope"),
        noVehicle = s.GetVehicleClass(0),
        classOfHeli = s.GetVehicleClass(0x100001),
        text = Compat.VehicleClassFromText("VC_SPORT_CLASSIC"),
        typeHeli = s.GetVehicleType(0x100001),
        typeJetski = s.GetVehicleType(0x100002),
        typeBicycle = s.GetVehicleType(0x100003),
        typeNone = s.GetVehicleType(0x100009),
        inHeli = s.IsPedInAnyHeli(7),
        inPlane = s.IsPedInAnyPlane(7),
        inBoat = s.IsPedInAnyBoat(8),
        onFoot = s.IsPedInAnyHeli(9),
    }
    Compat.DataVehicles, Compat.VehicleState = saved, savedState
    return r
end

-- Runtime natives that take a vehicle (a network id or a native handle) as their first
-- argument. A FiveM script passes the compat vehicle handle instead, so these get the network id
-- behind it.
local hostVehicleNames = {
    "GetVehicleTypeRaw", "GetVehicleNumberOfWheels", "GetVehicleWheelHealth",
    "GetVehicleWheelSteeringAngle", "GetVehicleWheelTireColliderSize", "GetVehicleWheelFlags",
    "GetVehicleTopSpeedModifier", "GetVehicleCheatPowerIncrease",
    "IsVehicleAlarmSet", "GetVehicleNextGear", "GetVehicleDashboardCurrentGear",
    "SetVehicleCurrentGear", "SetVehicleNextGear",
}

--- `fn` with its first argument turned from a compat vehicle handle into its network id; network
--- ids and native handles pass through.
function Compat.WithVehicleNetId(fn)
    return function(vehicle, ...)
        return fn(Compat.VehicleNetId(vehicle) or vehicle, ...)
    end
end

local wrappedHostVehicle = {}
Compat._registerSideInstaller(function()
    for _, name in ipairs(hostVehicleNames) do
        local fn = _G[name]
        if type(fn) == "function" and wrappedHostVehicle[name] ~= fn then
            local wrapped = Compat.WithVehicleNetId(fn)
            _G[name] = wrapped
            wrappedHostVehicle[name] = wrapped
        end
    end
    return {}
end)

--- Test hook: what a wrapped native receives for a compat handle, a network id and a native handle.
function Compat.VehicleArgProbe()
    local seen = {}
    local f = Compat.WithVehicleNetId(function(v, w) seen[#seen + 1] = { v, w } return v end)
    local native = { 1, 2 }
    f(Compat.VEHICLE_HANDLE_BASE + 7, 3)
    f(7)
    f(native)
    return { compat = seen[1][1], wheel = seen[1][2], net = seen[2][1], native = seen[3][1] == native,
        wrapped = type(GetVehicleTypeRaw) ~= "function" or wrappedHostVehicle.GetVehicleTypeRaw == GetVehicleTypeRaw }
end

if type(exports) == "function" or type(exports) == "table" then
    exports("FindFirstPed", Compat.FindFirstPed)
    exports("FindNextPed", Compat.FindNextPed)
    exports("EndFindPed", Compat.EndFindPed)
    exports("FindFirstVehicle", Compat.FindFirstVehicle)
    exports("FindNextVehicle", Compat.FindNextVehicle)
    exports("EndFindVehicle", Compat.EndFindVehicle)
    exports("FindFirstObject", Compat.FindFirstObject)
    exports("EndFindObject", Compat.EndFindObject)
    exports("FindWalk", Compat.FindWalk)
    exports("OpenFinderCount", Compat.OpenFinderCount)
    exports("GetCurrentGameName", Compat.GetCurrentGameName)
    -- Any client compat function by name, for the resource's own tests.
    exports("CallCompat", function(name, ...)
        local f = Compat[name]
        if type(f) ~= "function" then
            error("no compat function " .. tostring(name))
        end
        return f(...)
    end)
end
