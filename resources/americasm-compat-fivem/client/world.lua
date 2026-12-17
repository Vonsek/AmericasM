-- FiveM world controls on the client: the door system (AddDoorToSystem, DoorSystemSetDoorState
-- and friends, used by ox_doorlock and qb-doorlock) and runtime textures from image files
-- (CreateRuntimeTextureFromImage).
--
-- Doors: the registry and states live here, per resource, with FiveM's rules. Compat.ApplyDoor
-- finds the game's door object at the registered model and position, takes its engine door key
-- and sets the state there (see Compat.DOOR_NATIVE): locked = state bit 0x80000 on the script
-- layer, which the engine then keeps while the door is streamed in.
--
-- Images: each texture is a small page of this resource (nui/image.html) showing the image file,
-- bound with CreateRuntimeTextureFromDuiHandle, so DrawSprite(txd, name, ...) draws it. The image
-- must be one of the calling resource's files (FiveM `files { }`).

Compat = Compat or {}

-- ============================================================================
-- Door system
-- ============================================================================

Compat.DOOR_UNLOCKED = 0
Compat.DOOR_LOCKED = 1
Compat.DOOR_FORCE_LOCKED_UNTIL_OUT_OF_AREA = 2
Compat.DOOR_FORCE_UNLOCKED_THIS_FRAME = 3
Compat.DOOR_FORCE_LOCKED_THIS_FRAME = 4
Compat.DOOR_FORCE_OPEN_THIS_FRAME = 5
Compat.DOOR_FORCE_CLOSED_THIS_FRAME = 6
--- Most doors one resource may register (ox_doorlock's biggest configs stay well under this).
Compat.MAX_DOORS = 1024
--- Two registrations closer than this (metres) with the same model are the same door.
Compat.DOOR_MATCH_RADIUS = 1.0

local doors = {}
local doorCount = 0
local doorLimitWarned = false

local function u32(v)
    if type(v) == "string" then
        if type(GetHashKey) == "function" then
            v = GetHashKey(v)
        else
            return nil
        end
    end
    local n = math.tointeger(tonumber(v))
    if n == nil then
        return nil
    end
    return n & 0xFFFFFFFF
end

--- A door model: a name becomes the game's 64-bit model key (GetModelKey); a number is kept
--- whole (this game's model keys are 64-bit, not GTA V's 32-bit name hashes).
local function modelKey(v)
    if type(v) == "string" then
        if type(GetModelKey) == "function" then
            local k = GetModelKey(v)
            return (k ~= nil and k ~= 0) and k or nil
        end
        return u32(v)
    end
    return math.tointeger(tonumber(v))
end

local function vec(x, y, z)
    if type(x) == "table" or type(x) == "userdata" then
        return tonumber(x.x) or 0.0, tonumber(x.y) or 0.0, tonumber(x.z) or 0.0
    end
    return tonumber(x) or 0.0, tonumber(y) or 0.0, tonumber(z) or 0.0
end

-- The game's door system (engine research 2026-12-17, build 1.0.2.1). A door record is keyed by
-- a u64 the engine derives from the door object's map placement, so a FiveM door (model and
-- position) is bound by finding the object there and asking for its key. Nothing like
-- ADD_DOOR_TO_SYSTEM exists: the record is created on first use.
Compat.DOOR_NATIVE = {
    -- AmericasM's own: (model, x, y, z, radius) -> key of the nearest streamed-in door, or 0.
    findDoorKey = 0x414D444F4F524B59,
    closestObjectOfType = 0xB6C9BC961EBC05DD, -- (vector, radius, model, bool, bool, bool) -> handle
    objectDoorKey = 0x00D31BCE46639701,       -- (entity) -> u64 key
    setOpenRatio = 0xD86113579EC79365,        -- (key, ratio, bool, int)
    setStateWords = 0x395269F19E3F424E,       -- (key, layer, mask, value, reset mask)
    isLocked = 0xDD4AA653EA2F8271,            -- (key) -> bool
    isClosed = 0xEEBA5EB63ACE1175,            -- (key) -> bool
}
--- The state bit that locks a door (record word +52; live-checked 2026-12-17).
Compat.DOOR_LOCK_BIT = 0x80000
--- Doors closer than this to the player are bound to the game's door and kept in their state.
Compat.DOOR_BIND_RANGE = 60.0
--- How far from the registered position the door object may be.
Compat.DOOR_FIND_RADIUS = 2.5

local function gameNatives()
    return type(InvokeNative) == "function" and type(InvokeNativeHandle) == "function"
        and type(InvokeNativeBool) == "function"
end

--- The engine key of the door object of `door.model` at its position, or nil when that door is
--- not streamed in (or there is none).
function Compat.FindGameDoorKey(door)
    if not gameNatives() then
        return nil
    end
    -- The client's own list of streamed-in doors (the game's closest-object search skips doors).
    local okF, found = pcall(InvokeNative, Compat.DOOR_NATIVE.findDoorKey, door.model,
        door.x + 0.0, door.y + 0.0, door.z + 0.0, Compat.DOOR_FIND_RADIUS)
    if okF and found ~= nil and found ~= 0 then
        return found
    end
    local okH, handle = pcall(InvokeNativeHandle, Compat.DOOR_NATIVE.closestObjectOfType,
        { x = door.x, y = door.y, z = door.z }, Compat.DOOR_FIND_RADIUS, door.model, false, false, false)
    if not okH or handle == nil then
        return nil
    end
    local okK, key = pcall(InvokeNative, Compat.DOOR_NATIVE.objectDoorKey, handle)
    if not okK or key == nil or key == 0 then
        return nil
    end
    return key
end

--- Sends a door's state to the game. Returns true when the game door was set.
function Compat.ApplyDoor(door)
    if not gameNatives() then
        return false
    end
    if door.key == nil then
        door.key = Compat.FindGameDoorKey(door)
        if door.key == nil then
            return false -- applied when the door streams in (see the door thread)
        end
    end
    local locked = door.state == Compat.DOOR_LOCKED
        or door.state == Compat.DOOR_FORCE_LOCKED_UNTIL_OUT_OF_AREA
        or door.state == Compat.DOOR_FORCE_LOCKED_THIS_FRAME
    local ratio = door.openRatio
    if door.state == Compat.DOOR_FORCE_CLOSED_THIS_FRAME or locked then
        ratio = 0.0
    elseif door.state == Compat.DOOR_FORCE_OPEN_THIS_FRAME then
        ratio = 1.0
    end
    -- The engine refuses to move a locked door: unlock, move, then lock (seen live: a door
    -- locked while open stayed open).
    local words = Compat.DOOR_NATIVE.setStateWords
    local bit = Compat.DOOR_LOCK_BIT
    if door.wasLocked or locked then
        pcall(InvokeNative, words, door.key, false, bit, 0, 0)
    end
    if locked or ratio ~= 0.0 or door.state >= Compat.DOOR_FORCE_UNLOCKED_THIS_FRAME then
        pcall(InvokeNative, Compat.DOOR_NATIVE.setOpenRatio, door.key, ratio, false, 0)
    end
    -- A lock stops the swing, so an open door is locked once it has closed (the door thread).
    door.lockPending = locked
    Compat.LockIfClosed(door)
    door.wasLocked = locked
    return true
end

--- Locks a door waiting for its lock once the game reports it closed.
function Compat.LockIfClosed(door)
    if not door.lockPending or door.key == nil or not gameNatives() then
        return
    end
    local ok, closed = pcall(InvokeNativeBool, Compat.DOOR_NATIVE.isClosed, door.key)
    if ok and closed then
        local bit = Compat.DOOR_LOCK_BIT
        pcall(InvokeNative, Compat.DOOR_NATIVE.setStateWords, door.key, false, bit, bit, 0)
        door.lockPending = false
    end
end

local doorThreadStarted = false
--- Binds registered doors near the player to the game's doors as they stream in and sets their
--- state then (the engine keeps a lock while the door record lives).
local function startDoorThread()
    if doorThreadStarted or type(CreateThread) ~= "function" or type(Wait) ~= "function" then
        return
    end
    doorThreadStarted = true
    CreateThread(function()
        while true do
            Wait(500)
            local px, py, pz = Compat.GetEntityCoords(-1)
            if px ~= nil then
                local r2 = Compat.DOOR_BIND_RANGE * Compat.DOOR_BIND_RANGE
                for _, door in pairs(doors) do
                    local dx, dy, dz = door.x - px, door.y - py, door.z - pz
                    local near = dx * dx + dy * dy + dz * dz <= r2
                    if not near then
                        door.key = nil -- streamed out: bind again when back
                    elseif door.key == nil then
                        Compat.ApplyDoor(door)
                    elseif door.lockPending then
                        Compat.LockIfClosed(door)
                    end
                end
            end
        end
    end)
end

function Compat.AddDoorToSystem(doorHash, model, x, y, z)
    local hash, m = u32(doorHash), modelKey(model)
    if hash == nil or m == nil then
        return
    end
    local px, py, pz = vec(x, y, z)
    if doors[hash] == nil then
        if doorCount >= Compat.MAX_DOORS then
            if not doorLimitWarned then
                doorLimitWarned = true
                print(string.format("[compat-fivem] AddDoorToSystem: more than %d doors in one resource; door 0x%08x and later ones are ignored",
                    Compat.MAX_DOORS, hash))
            end
            return
        end
        doorCount = doorCount + 1
    end
    startDoorThread()
    doors[hash] = {
        hash = hash, model = m, x = px, y = py, z = pz,
        state = Compat.DOOR_UNLOCKED, pending = Compat.DOOR_UNLOCKED,
        openRatio = 0.0, holdOpen = false, automaticRate = 1.0, automaticDistance = 0.0,
    }
end

function Compat.RemoveDoorFromSystem(doorHash)
    local hash = u32(doorHash)
    local door = hash and doors[hash]
    if door then
        -- A removed door goes back to the game's own state.
        if door.state ~= Compat.DOOR_UNLOCKED then
            door.state, door.openRatio = Compat.DOOR_UNLOCKED, 0.0
            Compat.ApplyDoor(door)
        end
        if door.key ~= nil and gameNatives() then
            pcall(InvokeNative, Compat.DOOR_NATIVE.setStateWords, door.key, false, 0, 0, Compat.DOOR_LOCK_BIT)
        end
        doors[hash] = nil
        doorCount = doorCount - 1
    end
end

function Compat.IsDoorRegisteredWithSystem(doorHash)
    local hash = u32(doorHash)
    return hash ~= nil and doors[hash] ~= nil
end

function Compat.DoorSystemSetDoorState(doorHash, state)
    local hash = u32(doorHash)
    local door = hash and doors[hash]
    local s = math.tointeger(tonumber(state))
    if door == nil or s == nil or s < 0 or s > 6 then
        return
    end
    door.pending = s
    if door.state ~= s or s >= Compat.DOOR_FORCE_UNLOCKED_THIS_FRAME then
        door.state = s
        Compat.ApplyDoor(door)
    end
end

function Compat.DoorSystemGetDoorState(doorHash)
    local hash = u32(doorHash)
    local door = hash and doors[hash]
    return door and door.state or 0
end

function Compat.DoorSystemGetDoorPendingState(doorHash)
    local hash = u32(doorHash)
    local door = hash and doors[hash]
    return door and door.pending or 0
end

function Compat.DoorSystemSetOpenRatio(doorHash, ratio)
    local hash = u32(doorHash)
    local door = hash and doors[hash]
    local r = tonumber(ratio)
    if door == nil or r == nil or r ~= r then
        return
    end
    door.openRatio = math.max(-1.0, math.min(1.0, r))
    Compat.ApplyDoor(door)
end

function Compat.DoorSystemGetOpenRatio(doorHash)
    local hash = u32(doorHash)
    local door = hash and doors[hash]
    return door and door.openRatio or 0.0
end

function Compat.DoorSystemSetHoldOpen(doorHash, toggle)
    local hash = u32(doorHash)
    local door = hash and doors[hash]
    if door then
        door.holdOpen = toggle == true or toggle == 1
    end
end

function Compat.DoorSystemGetIsHoldOpen(doorHash)
    local hash = u32(doorHash)
    local door = hash and doors[hash]
    return door ~= nil and door.holdOpen
end

function Compat.DoorSystemSetAutomaticRate(doorHash, rate)
    local hash = u32(doorHash)
    local door = hash and doors[hash]
    if door then
        door.automaticRate = tonumber(rate) or door.automaticRate
    end
end

function Compat.DoorSystemGetAutomaticRate(doorHash)
    local hash = u32(doorHash)
    local door = hash and doors[hash]
    return door and door.automaticRate or 0.0
end

function Compat.DoorSystemSetAutomaticDistance(doorHash, distance)
    local hash = u32(doorHash)
    local door = hash and doors[hash]
    if door then
        door.automaticDistance = tonumber(distance) or door.automaticDistance
    end
end

function Compat.DoorSystemGetAutomaticDistance(doorHash)
    local hash = u32(doorHash)
    local door = hash and doors[hash]
    return door and door.automaticDistance or 0.0
end

--- `DoorSystemFindExistingDoor(x, y, z, model)` -> found, doorHash.
function Compat.DoorSystemFindExistingDoor(x, y, z, model)
    local px, py, pz = vec(x, y, z)
    local m = model ~= nil and modelKey(model) or nil
    local r2 = Compat.DOOR_MATCH_RADIUS * Compat.DOOR_MATCH_RADIUS
    for hash, door in pairs(doors) do
        local dx, dy, dz = door.x - px, door.y - py, door.z - pz
        if (m == nil or door.model == m) and dx * dx + dy * dy + dz * dz <= r2 then
            return true, hash
        end
    end
    return false, 0
end

function Compat.DoorSystemGetSize()
    return doorCount
end

--- `DoorSystemGetActive()`: { { doorHash, entity }, ... } (no entity handles here: 0).
function Compat.DoorSystemGetActive()
    local out = {}
    for hash in pairs(doors) do
        out[#out + 1] = { hash, 0 }
    end
    table.sort(out, function(a, b) return a[1] < b[1] end)
    return out
end

-- Older scripts (esx_doorlock 1.x): one call locks the closest door of a model.
local function closestDoorHash(model, x, y, z)
    local found, hash = Compat.DoorSystemFindExistingDoor(x, y, z, model)
    if found then
        return hash
    end
    local m = modelKey(model) or 0
    local px, py, pz = vec(x, y, z)
    hash = u32(string.format("amdoor_%x_%d_%d_%d", m, math.floor(px * 10), math.floor(py * 10), math.floor(pz * 10)))
    Compat.AddDoorToSystem(hash, m, px, py, pz)
    return hash
end

function Compat.SetStateOfClosestDoorOfType(model, x, y, z, locked, heading)
    local hash = closestDoorHash(model, x, y, z)
    if hash == nil or doors[hash] == nil then
        return
    end
    local door = doors[hash]
    door.openRatio = math.max(-1.0, math.min(1.0, tonumber(heading) or 0.0))
    Compat.DoorSystemSetDoorState(hash, (locked == true or locked == 1) and Compat.DOOR_LOCKED or Compat.DOOR_UNLOCKED)
end

--- `GetStateOfClosestDoorOfType(model, x, y, z)` -> locked, heading.
function Compat.GetStateOfClosestDoorOfType(model, x, y, z)
    local found, hash = Compat.DoorSystemFindExistingDoor(x, y, z, model)
    if not found then
        return false, 0.0
    end
    local door = doors[hash]
    return door.state == Compat.DOOR_LOCKED or door.state == Compat.DOOR_FORCE_LOCKED_UNTIL_OUT_OF_AREA, door.openRatio
end

-- ============================================================================
-- Runtime textures from image files
-- ============================================================================

Compat.RUNTIME_IMAGE_PAGE = "nui://americasm-compat-fivem/nui/image.html"
--- Pixel size of an image texture's page; DrawSprite scales it to whatever size it is drawn at.
Compat.RUNTIME_IMAGE_SIDE = 512

local imageTextures = {}
local nextTextureId = 1

--- The `<resource>/<path>` of an image file of `resource`, or nil for a path that leaves it.
function Compat.RuntimeImageSource(resource, path)
    if type(resource) ~= "string" or type(path) ~= "string" then
        return nil
    end
    if not resource:match("^[%w_%-]+$") or #resource > 64 then
        return nil
    end
    local p = path:gsub("\\", "/"):gsub("^%./", ""):gsub("^/+", "")
    if p == "" or #p > 400 or not p:match("^[%w_%-%./ ]+$") then
        return nil
    end
    for seg in (p .. "/"):gmatch("([^/]*)/") do
        if seg == "" or seg == "." or seg == ".." then
            return nil
        end
    end
    return resource .. "/" .. p
end

--- `CreateRuntimeTextureFromImage(txd, name, path)`: returns a texture id, or nil.
function Compat.CreateRuntimeTextureFromImage(txd, txn, path)
    if type(txd) ~= "string" or type(txn) ~= "string" or txd == "" or txn == "" then
        return nil
    end
    if type(CreateDui) ~= "function" or type(GetDuiHandle) ~= "function"
        or type(CreateRuntimeTextureFromDuiHandle) ~= "function" then
        return Compat.Unsupported("CreateRuntimeTextureFromImage", "this client has no DUI support")
    end
    local resource = type(GetCurrentResourceName) == "function" and GetCurrentResourceName() or nil
    local src = Compat.RuntimeImageSource(resource, path)
    if src == nil then
        print(string.format("[compat-fivem] CreateRuntimeTextureFromImage: '%s' is not a file of this resource", tostring(path)))
        return nil
    end
    local key = txd .. "\0" .. txn
    local old = imageTextures[key]
    if old and type(DestroyDui) == "function" then
        DestroyDui(old.dui)
    end
    local side = Compat.RUNTIME_IMAGE_SIDE
    local dui = CreateDui(Compat.RUNTIME_IMAGE_PAGE .. "?src=" .. src, side, side)
    if dui == nil then
        imageTextures[key] = nil
        print("[compat-fivem] CreateRuntimeTextureFromImage: no DUI left for '" .. src .. "' (16 per resource)")
        return nil
    end
    CreateRuntimeTextureFromDuiHandle(txd, txn, GetDuiHandle(dui))
    local id = nextTextureId
    nextTextureId = nextTextureId + 1
    imageTextures[key] = { dui = dui, id = id }
    return id
end

function Compat.RuntimeImageTextureCount()
    local n = 0
    for _ in pairs(imageTextures) do
        n = n + 1
    end
    return n
end

-- ============================================================================
-- Install (only where nothing else defined the name)
-- ============================================================================

Compat._registerSideInstaller(function(installIfMissing)
    local added = {}
    local list = {
        { "AddDoorToSystem", Compat.AddDoorToSystem },
        { "RemoveDoorFromSystem", Compat.RemoveDoorFromSystem },
        { "IsDoorRegisteredWithSystem", Compat.IsDoorRegisteredWithSystem },
        { "DoorSystemSetDoorState", Compat.DoorSystemSetDoorState },
        { "DoorSystemGetDoorState", Compat.DoorSystemGetDoorState },
        { "DoorSystemGetDoorPendingState", Compat.DoorSystemGetDoorPendingState },
        { "DoorSystemSetOpenRatio", Compat.DoorSystemSetOpenRatio },
        { "DoorSystemGetOpenRatio", Compat.DoorSystemGetOpenRatio },
        { "DoorSystemSetHoldOpen", Compat.DoorSystemSetHoldOpen },
        { "DoorSystemGetIsHoldOpen", Compat.DoorSystemGetIsHoldOpen },
        { "DoorSystemSetAutomaticRate", Compat.DoorSystemSetAutomaticRate },
        { "DoorSystemGetAutomaticRate", Compat.DoorSystemGetAutomaticRate },
        { "DoorSystemSetAutomaticDistance", Compat.DoorSystemSetAutomaticDistance },
        { "DoorSystemGetAutomaticDistance", Compat.DoorSystemGetAutomaticDistance },
        { "DoorSystemFindExistingDoor", Compat.DoorSystemFindExistingDoor },
        { "DoorSystemGetSize", Compat.DoorSystemGetSize },
        { "DoorSystemGetActive", Compat.DoorSystemGetActive },
        { "SetStateOfClosestDoorOfType", Compat.SetStateOfClosestDoorOfType },
        { "GetStateOfClosestDoorOfType", Compat.GetStateOfClosestDoorOfType },
        { "CreateRuntimeTextureFromImage", Compat.CreateRuntimeTextureFromImage },
        -- FiveM custom fonts are Scaleform .gfx files the overlay cannot read: the text still
        -- shows, in the overlay's own sans font (SetTextFont 4).
        { "RegisterFontFile", function(name)
            Compat.Unsupported("RegisterFontFile", "custom .gfx fonts are not supported; text uses the default font")
        end },
        { "RegisterFontId", function() return 4 end },
        { "AddReplaceTexture", Compat.UnsupportedStub("AddReplaceTexture", nil, "replacing the game's own textures is not possible yet; draw your image with CreateRuntimeTextureFromImage and DrawSprite") },
        { "RemoveReplaceTexture", function() end },
    }
    for i = 1, #list do
        if installIfMissing(list[i][1], list[i][2]) then
            added[#added + 1] = list[i][1]
        end
    end
    return added
end)

-- Self-checks for the door registry (run by the client SelfTest export).
function Compat.WorldSelfTest(check)
    local saved, savedCount = doors, doorCount
    doors, doorCount = {}, 0
    local applied = {}
    local realApply = Compat.ApplyDoor
    Compat.ApplyDoor = function(door) applied[#applied + 1] = door.state return true end

    Compat.AddDoorToSystem(0x1234, 0xABCD, 10.0, 20.0, 30.0)
    check(Compat.IsDoorRegisteredWithSystem(0x1234), "door registered")
    check(Compat.DoorSystemGetDoorState(0x1234) == 0, "new door is unlocked")
    Compat.DoorSystemSetDoorState(0x1234, 1)
    check(Compat.DoorSystemGetDoorState(0x1234) == 1 and applied[#applied] == 1, "door locks and is applied")
    local n = #applied
    Compat.DoorSystemSetDoorState(0x1234, 1)
    check(#applied == n, "the same state is not applied twice")
    Compat.DoorSystemSetDoorState(0x1234, 9)
    check(Compat.DoorSystemGetDoorState(0x1234) == 1, "an unknown state is ignored")
    local found, hash = Compat.DoorSystemFindExistingDoor(10.2, 20.0, 30.0, 0xABCD)
    check(found and hash == 0x1234, "door found by model and position")
    check(not (Compat.DoorSystemFindExistingDoor(15.0, 20.0, 30.0, 0xABCD)), "a door 5 m away is another door")
    Compat.DoorSystemSetOpenRatio(0x1234, 3.0)
    check(Compat.DoorSystemGetOpenRatio(0x1234) == 1.0, "open ratio is clamped")
    Compat.SetStateOfClosestDoorOfType(0x7777, 1.0, 2.0, 3.0, true, 0.0)
    local locked = Compat.GetStateOfClosestDoorOfType(0x7777, 1.0, 2.0, 3.0)
    check(locked == true and Compat.DoorSystemGetSize() == 2, "closest-door-of-type locks a door")
    Compat.RemoveDoorFromSystem(0x1234)
    check(not Compat.IsDoorRegisteredWithSystem(0x1234) and applied[#applied] == 0, "removed door is unlocked and gone")
    check(Compat.RuntimeImageSource("my-res", "html/img/logo.png") == "my-res/html/img/logo.png", "image path of the resource")
    check(Compat.RuntimeImageSource("my-res", "../other/x.png") == nil, "image path cannot leave the resource")
    check(Compat.RuntimeImageSource("my-res", "a/./b.png") == nil, "image path has no dot segments")

    Compat.ApplyDoor = realApply
    doors, doorCount = saved, savedCount
end
