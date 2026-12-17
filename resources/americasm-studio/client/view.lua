-- Studio's view of the world: the free camera, and turning a mouse position on screen into a
-- point in the world. Game natives are called by hash (the same ones americasm-compat-fivem
-- names CreateCam, SetCamCoord, ...).

StudioView = {}

local N = {
    createCamera = 0x15B993B9A8320786,
    setCamCoord = 0x611B6219061182BE,
    setCamRot = 0xF52878E69C20597E,
    setCamFov = 0x77262BD6D89991A6,
    setCamActive = 0x9EC7FF3778D6A435,
    renderScriptCams = 0x1B6BD1B0CCD7EE98,
    destroyCam = 0x2802AEBAB1981F49,
    finalCamCoord = 0x13D4BE90ACAD1FDA,
    finalCamRot = 0x7A22D9359FD97A42,
    finalCamFov = 0xE1AF7095FB508868,
    setFocusPosAndVel = 0x99BABF1DDA091077,
    clearFocus = 0x1B6C104179335083,
}
-- The game's scripted camera (DEFAULT_SCRIPTED_CAMERA).
local DEFAULT_SCRIPTED_CAMERA = 0x19286A9
local TWO_PI = math.pi * 2.0

local function call(fn, ...)
    if type(fn) ~= "function" then
        return nil
    end
    local ok, a, b = pcall(fn, ...)
    if ok then
        return a, b
    end
    return nil
end

local function vec(t)
    if type(t) ~= "table" and type(t) ~= "userdata" then
        return nil
    end
    local x, y, z = tonumber(t.x or t[1]), tonumber(t.y or t[2]), tonumber(t.z or t[3])
    if x == nil or y == nil or z == nil then
        return nil
    end
    return { x = x, y = y, z = z }
end

-- ---- Pure maths (tested in tests/studio.test.lua) -------------------------------------------

-- Forward, right and up of a camera turned by pitch (around x) and yaw (around z), radians.
-- Yaw 0 looks along +y; positive yaw turns left, as the game's headings do.
function StudioView.axes(pitch, yaw)
    local cp, sp = math.cos(pitch), math.sin(pitch)
    local cy, sy = math.cos(yaw), math.sin(yaw)
    local f = { x = -sy * cp, y = cy * cp, z = sp }
    local r = { x = cy, y = sy, z = 0.0 }
    local u = { x = r.y * f.z - r.z * f.y, y = r.z * f.x - r.x * f.z, z = r.x * f.y - r.y * f.x }
    return f, r, u
end

-- The direction through a point of the screen. nx, ny run from -1 (left, bottom) to 1 (right,
-- top); fov is the vertical field of view in radians, aspect is width / height.
function StudioView.rayDir(pitch, yaw, fov, aspect, nx, ny)
    local f, r, u = StudioView.axes(pitch, yaw)
    local tv = math.tan(fov / 2.0)
    local th = tv * aspect
    local d = {
        x = f.x + r.x * nx * th + u.x * ny * tv,
        y = f.y + r.y * nx * th + u.y * ny * tv,
        z = f.z + r.z * nx * th + u.z * ny * tv,
    }
    local len = math.sqrt(d.x * d.x + d.y * d.y + d.z * d.z)
    return { x = d.x / len, y = d.y / len, z = d.z / len }
end

-- Walks along a ray until it goes under the ground (`groundAt(x, y)` gives the top surface's
-- height there) and returns that point, or nil within `maxDist` metres.
function StudioView.marchToGround(from, dir, maxDist, groundAt)
    local t = 0.0
    local prevT = 0.0
    while t <= maxDist do
        local p = { x = from.x + dir.x * t, y = from.y + dir.y * t, z = from.z + dir.z * t }
        local g = groundAt(p.x, p.y)
        if g ~= nil and p.z <= g then
            -- Narrow down between the last point above ground and this one.
            local lo, hi = prevT, t
            for _ = 1, 12 do
                local mid = (lo + hi) / 2.0
                local q = { x = from.x + dir.x * mid, y = from.y + dir.y * mid, z = from.z + dir.z * mid }
                local gq = groundAt(q.x, q.y)
                if gq ~= nil and q.z <= gq then
                    hi = mid
                else
                    lo = mid
                end
            end
            local hx, hy = from.x + dir.x * hi, from.y + dir.y * hi
            return { x = hx, y = hy, z = groundAt(hx, hy) or (from.z + dir.z * hi) }
        end
        prevT = t
        -- Big steps high above the ground, small ones close to it.
        local above = g ~= nil and (p.z - g) or 4.0
        t = t + math.max(0.25, math.min(8.0, above * 0.6))
    end
    return nil
end

-- ---- Units ----------------------------------------------------------------------------------

-- The game's camera natives work in radians; a reading above a full turn can only be degrees.
local rotInDegrees = false

local function toRadians(r)
    if math.abs(r.x) > TWO_PI + 0.01 or math.abs(r.z) > TWO_PI + 0.01 then
        rotInDegrees = true
    end
    if rotInDegrees then
        return { x = math.rad(r.x), y = math.rad(r.y), z = math.rad(r.z) }
    end
    return r
end

local function fovRadians(f)
    f = tonumber(f)
    if f == nil or f <= 0.0 then
        return math.rad(50.0)
    end
    -- Above pi it must be degrees.
    if f > math.pi then
        return math.rad(f)
    end
    return f
end

-- ---- The camera on screen -------------------------------------------------------------------

local free = nil -- { cam, pos, pitch, yaw, fov }

local function groundAt(x, y)
    if type(GetGroundZAt) ~= "function" then
        return nil
    end
    local ok, z = pcall(GetGroundZAt, x, y)
    if ok then
        return tonumber(z)
    end
    return nil
end

-- Where the screen is looking from, in radians: free camera, or the game's own camera.
function StudioView.pose()
    if free then
        return free.pos, free.pitch, free.yaw, free.fov
    end
    if type(InvokeNativeVector) ~= "function" then
        return nil
    end
    local pos = vec(call(InvokeNativeVector, N.finalCamCoord))
    local rot = vec(call(InvokeNativeVector, N.finalCamRot, 2))
    if pos == nil or rot == nil then
        return nil
    end
    rot = toRadians(rot)
    local fov = fovRadians(call(InvokeNativeFloat, N.finalCamFov))
    return pos, rot.x, rot.z, fov
end

function StudioView.isFree()
    return free ~= nil
end

local function applyCam()
    if free == nil or free.cam == nil then
        return
    end
    call(InvokeNative, N.setCamCoord, free.cam, free.pos, false)
    local scale = rotInDegrees and (180.0 / math.pi) or 1.0
    call(InvokeNative, N.setCamRot, free.cam, { x = free.pitch * scale, y = 0.0, z = free.yaw * scale }, 2, false)
    call(InvokeNative, N.setFocusPosAndVel, free.pos, { x = 0.0, y = 0.0, z = 0.0 })
end

-- Turns the free camera on where the game's camera is now. Returns false if the game has no
-- script camera for us.
function StudioView.startFree()
    if free then
        return true
    end
    local pos, pitch, yaw, fov = StudioView.pose()
    if pos == nil then
        local x, y, z = 0.0, 0.0, 0.0
        if type(GetEntityCoords) == "function" and type(PlayerPedId) == "function" then
            local c = vec(call(GetEntityCoords, PlayerPedId()))
            if c then
                x, y, z = c.x, c.y, c.z
            end
        end
        pos, pitch, yaw, fov = { x = x, y = y - 4.0, z = z + 2.0 }, -0.3, 0.0, math.rad(50.0)
    end
    local cam = call(InvokeNative, N.createCamera, DEFAULT_SCRIPTED_CAMERA, false)
    cam = tonumber(cam)
    if cam == nil or cam == 0 or cam == -1 then
        return false
    end
    free = { cam = cam, pos = pos, pitch = pitch, yaw = yaw, fov = fov }
    applyCam()
    call(InvokeNative, N.setCamFov, cam, math.deg(fov))
    call(InvokeNative, N.setCamActive, cam, true)
    call(InvokeNative, N.renderScriptCams, true, false, 0, true, false, 0)
    return true
end

function StudioView.stopFree()
    if free == nil then
        return
    end
    call(InvokeNative, N.renderScriptCams, false, false, 0, true, false, 0)
    call(InvokeNative, N.setCamActive, free.cam, false)
    call(InvokeNative, N.destroyCam, free.cam, false)
    call(InvokeNative, N.clearFocus)
    free = nil
end

-- Moves the free camera: `move` is { forward, right, up } from -1 to 1, `look` is the mouse
-- turn in radians { yaw, pitch }, dt seconds. It stays within `range` metres of `anchor`.
function StudioView.fly(move, look, dt, speed, anchor, range)
    if free == nil then
        return
    end
    free.yaw = (free.yaw + (look.yaw or 0.0)) % TWO_PI
    free.pitch = math.max(-1.5, math.min(1.5, free.pitch + (look.pitch or 0.0)))
    local f, r = StudioView.axes(free.pitch, free.yaw)
    local step = speed * dt
    local p = free.pos
    local nx = p.x + (f.x * move.forward + r.x * move.right) * step
    local ny = p.y + (f.y * move.forward + r.y * move.right) * step
    local nz = p.z + (f.z * move.forward + move.up) * step
    if anchor then
        local dx, dy, dz = nx - anchor.x, ny - anchor.y, nz - anchor.z
        local d = math.sqrt(dx * dx + dy * dy + dz * dz)
        if d > range then
            local k = range / d
            nx, ny, nz = anchor.x + dx * k, anchor.y + dy * k, anchor.z + dz * k
        end
    end
    -- Never below the ground.
    local g = groundAt(nx, ny)
    if g ~= nil and nz < g + 0.5 then
        nz = g + 0.5
    end
    free.pos = { x = nx, y = ny, z = nz }
    applyCam()
end

-- The free camera's yaw in degrees (for facing new objects the way you look).
function StudioView.headingDegrees()
    local _, _, yaw = StudioView.pose()
    if yaw == nil then
        return 0.0
    end
    return math.deg(yaw) % 360
end

-- The world point under a screen position (nx, ny from -1 to 1), or nil.
function StudioView.pick(nx, ny, aspect, maxDist)
    local pos, pitch, yaw, fov = StudioView.pose()
    if pos == nil then
        return nil
    end
    local dir = StudioView.rayDir(pitch, yaw, fov, aspect, nx, ny)
    return StudioView.marchToGround(pos, dir, maxDist, groundAt)
end
