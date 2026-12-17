-- Scenes on disk (the resource's own key-value store, kept in the server database).
--
--   scenes              "id1,id2,..."
--   scene:<id>          "v1\n<kind>\n<name>\n<author>\n<published 0|1>\n<chunks>"
--   scene:<id>:o:<n>    up to 150 lines "t|model|x|y|z|h"  (t = p prop, v vehicle)
--   scene:<id>:g        race start spots "x|y|z|h"
--   scene:<id>:c        race checkpoints "x|y|z"

Storage = {}

local CHUNK = 150

local function get(key)
    if type(GetResourceKvpString) ~= "function" then
        return nil
    end
    local ok, v = pcall(GetResourceKvpString, key)
    if ok and type(v) == "string" and v ~= "" then
        return v
    end
    return nil
end

local function set(key, value)
    if value == nil or value == "" then
        pcall(DeleteResourceKvp, key)
    else
        pcall(SetResourceKvp, key, value)
    end
end

local function lines(s)
    local out = {}
    for line in string.gmatch(s or "", "[^\n]+") do
        out[#out + 1] = line
    end
    return out
end

local function fields(line)
    local out = {}
    for f in string.gmatch(line, "[^|]+") do
        out[#out + 1] = f
    end
    return out
end

local function num(v)
    local n = tonumber(v)
    if n == nil or n ~= n or n == math.huge or n == -math.huge then
        return nil
    end
    return n
end

local function fmt(n)
    return string.format("%.3f", n)
end

-- Names keep to one line and no separators.
function Storage.cleanName(s)
    s = tostring(s or ""):gsub("[%c|]", " "):gsub("^%s+", ""):gsub("%s+$", "")
    if #s > 40 then
        s = s:sub(1, 40)
    end
    return s
end

function Storage.validModel(m)
    return type(m) == "string" and #m >= 2 and #m <= 64 and m:match("^[%w_%-%.]+$") ~= nil
end

function Storage.ids()
    local raw = get("scenes")
    local out = {}
    for id in string.gmatch(raw or "", "[^,]+") do
        out[#out + 1] = id
    end
    return out
end

local function setIds(ids)
    set("scenes", table.concat(ids, ","))
end

function Storage.newId()
    local n = (tonumber(get("scene:next")) or 0) + 1
    set("scene:next", tostring(n))
    return "s" .. tostring(n)
end

function Storage.load(id)
    local meta = get("scene:" .. id)
    if meta == nil then
        return nil
    end
    local m = lines(meta)
    if m[1] ~= "v1" then
        return nil
    end
    local scene = {
        id = id,
        kind = m[2] == "race" and "race" or "scene",
        name = m[3] or id,
        author = m[4] or "",
        published = m[5] == "1",
        objects = {},
        grid = {},
        checkpoints = {},
    }
    local chunks = math.floor(tonumber(m[6]) or 0)
    for c = 1, chunks do
        for _, line in ipairs(lines(get("scene:" .. id .. ":o:" .. c))) do
            local f = fields(line)
            local x, y, z, h = num(f[3]), num(f[4]), num(f[5]), num(f[6])
            if (f[1] == "p" or f[1] == "v") and Storage.validModel(f[2]) and x and y and z and h then
                scene.objects[#scene.objects + 1] = { t = f[1], m = f[2], x = x, y = y, z = z, h = h }
            end
        end
    end
    for _, line in ipairs(lines(get("scene:" .. id .. ":g"))) do
        local f = fields(line)
        local x, y, z, h = num(f[1]), num(f[2]), num(f[3]), num(f[4])
        if x and y and z and h then
            scene.grid[#scene.grid + 1] = { x = x, y = y, z = z, h = h }
        end
    end
    for _, line in ipairs(lines(get("scene:" .. id .. ":c"))) do
        local f = fields(line)
        local x, y, z = num(f[1]), num(f[2]), num(f[3])
        if x and y and z then
            scene.checkpoints[#scene.checkpoints + 1] = { x = x, y = y, z = z }
        end
    end
    return scene
end

function Storage.save(scene)
    local old = Storage.load(scene.id)
    local oldChunks = 0
    if old then
        oldChunks = math.ceil(#old.objects / CHUNK)
    end
    local chunks = math.ceil(#scene.objects / CHUNK)
    for c = 1, chunks do
        local out = {}
        for i = (c - 1) * CHUNK + 1, math.min(c * CHUNK, #scene.objects) do
            local o = scene.objects[i]
            out[#out + 1] = table.concat({ o.t, o.m, fmt(o.x), fmt(o.y), fmt(o.z), fmt(o.h) }, "|")
        end
        set("scene:" .. scene.id .. ":o:" .. c, table.concat(out, "\n"))
    end
    for c = chunks + 1, oldChunks do
        set("scene:" .. scene.id .. ":o:" .. c, nil)
    end
    local g = {}
    for _, p in ipairs(scene.grid) do
        g[#g + 1] = table.concat({ fmt(p.x), fmt(p.y), fmt(p.z), fmt(p.h) }, "|")
    end
    set("scene:" .. scene.id .. ":g", table.concat(g, "\n"))
    local cps = {}
    for _, p in ipairs(scene.checkpoints) do
        cps[#cps + 1] = table.concat({ fmt(p.x), fmt(p.y), fmt(p.z) }, "|")
    end
    set("scene:" .. scene.id .. ":c", table.concat(cps, "\n"))
    set("scene:" .. scene.id, table.concat({
        "v1",
        scene.kind,
        Storage.cleanName(scene.name),
        Storage.cleanName(scene.author),
        scene.published and "1" or "0",
        tostring(chunks),
    }, "\n"))
    local ids = Storage.ids()
    for _, v in ipairs(ids) do
        if v == scene.id then
            return true
        end
    end
    ids[#ids + 1] = scene.id
    setIds(ids)
    return true
end

function Storage.delete(id)
    local old = Storage.load(id)
    if old then
        for c = 1, math.ceil(#old.objects / CHUNK) do
            set("scene:" .. id .. ":o:" .. c, nil)
        end
    end
    set("scene:" .. id .. ":g", nil)
    set("scene:" .. id .. ":c", nil)
    set("scene:" .. id, nil)
    local ids = {}
    for _, v in ipairs(Storage.ids()) do
        if v ~= id then
            ids[#ids + 1] = v
        end
    end
    setIds(ids)
end
