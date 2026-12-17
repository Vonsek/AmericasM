-- Appearance model shared by the server API, the client exports and the shop page.
--
-- A look is the table GetPlayerAppearance returns and SetPlayerAppearance takes: model, the
-- wardrobe slots below (slot value n = the n-th piece of that slot for the body, 0 = none or
-- the body's default), outfit, and settings (Creator settings by key).

Appearance = {}

-- Wardrobe slots in shop order. kind: which shop changes it.
Appearance.SLOTS = {
    { key = "top", label = "Tops", kind = "clothing" },
    { key = "undershirt", label = "Undershirts", kind = "clothing" },
    { key = "pants", label = "Pants", kind = "clothing" },
    { key = "shoes", label = "Shoes", kind = "clothing" },
    { key = "hat", label = "Hats", kind = "clothing" },
    { key = "glasses", label = "Glasses", kind = "clothing" },
    { key = "accessories", label = "Accessories", kind = "clothing" },
    { key = "hair", label = "Hair", kind = "barber" },
    { key = "hairColor", label = "Hair colour", kind = "barber" },
    { key = "beard", label = "Facial hair", kind = "barber" },
    { key = "eyebrows", label = "Eyebrows", kind = "barber" },
}

-- The Creator's body controls (settings keys 0-9, thousandths, -500..1500). Same order and
-- names as PARTS in the client's body_parts.rs; a key never changes meaning.
Appearance.BODY = {
    { key = 0, label = "Chest muscle" },
    { key = 1, label = "Core" },
    { key = 2, label = "Biceps" },
    { key = 3, label = "Back" },
    { key = 4, label = "Shoulders" },
    { key = 5, label = "Hip size" },
    { key = 6, label = "Hip width" },
    { key = 7, label = "Seat" },
    { key = 8, label = "Thigh size" },
    { key = 9, label = "Thigh muscle" },
}
Appearance.BODY_MIN = -500
Appearance.BODY_MAX = 1500

-- What each shop mode may change. "full" is everything a shop can sell.
Appearance.MODES = {
    clothing = { clothing = true },
    barber = { barber = true },
    surgeon = { surgeon = true },
    full = { clothing = true, barber = true, surgeon = true },
}

local slotByKey = {}
for i, s in ipairs(Appearance.SLOTS) do
    s.order = i
    slotByKey[s.key] = s
end
Appearance.slotByKey = slotByKey

local bodyByKey = {}
for _, b in ipairs(Appearance.BODY) do
    bodyByKey[b.key] = b
end
Appearance.bodyByKey = bodyByKey

local function toInt(v)
    local n = tonumber(v)
    if n == nil or n ~= n or n == math.huge or n == -math.huge then
        return nil
    end
    return math.tointeger(n) or (n == math.floor(n) and math.floor(n) or nil)
end
Appearance.toInt = toInt

--- Settings with integer keys (tables that crossed an event or export have string keys).
function Appearance.settingsOf(t)
    local out = {}
    if type(t) == "table" then
        for k, v in pairs(t) do
            local n = toInt(k)
            if n ~= nil then
                out[n] = v
            end
        end
    end
    return out
end

--- Lower-case "0x" + 16 hex digits for a model given as such a string or as a number.
function Appearance.modelKey(model)
    if type(model) == "string" then
        -- One quantifier per pattern: the script sandbox refuses patterns such as "(%x+)%s*".
        local trimmed = model:lower():gsub("^%s+", ""):gsub("%s+$", "")
        local hex = trimmed:match("^0x(%x+)$")
        if hex and #hex <= 16 then
            return "0x" .. string.rep("0", 16 - #hex) .. hex
        end
        return nil
    end
    local n = toInt(model)
    if n == nil then
        return nil
    end
    return string.format("0x%016x", n)
end

--- The Creator body ({ model, label, gender }) a model is, or nil for any other model.
function Appearance.bodyOf(model)
    local key = Appearance.modelKey(model)
    local data = AppearanceCatalogData
    if key == nil or type(data) ~= "table" then
        return nil
    end
    for _, b in ipairs(data.bodies or {}) do
        if b.model == key then
            return b
        end
    end
    return nil
end

--- How many choices a slot has on a body ("male" / "female"), and the set of hidden values.
function Appearance.slotInfo(gender, key)
    local data = AppearanceCatalogData
    local g = type(data) == "table" and data[gender]
    local info = type(g) == "table" and g[key]
    if type(info) ~= "table" then
        return 0, {}
    end
    if info.hiddenSet == nil then
        info.hiddenSet = {}
        for _, v in ipairs(info.hidden or {}) do
            info.hiddenSet[v] = true
        end
    end
    return info.count or 0, info.hiddenSet
end

local function kindAllowed(mode, kind)
    local m = Appearance.MODES[mode]
    return m ~= nil and m[kind] == true
end

local function inAllowed(rule, value)
    if rule == nil then
        return true
    end
    if type(rule) ~= "table" then
        return false
    end
    if rule.min ~= nil or rule.max ~= nil then
        return value >= (toInt(rule.min) or -math.huge) and value <= (toInt(rule.max) or math.huge)
    end
    for _, v in ipairs(rule) do
        if toInt(v) == value then
            return true
        end
    end
    return false
end

--- Checks a change a player asks for in a shop session. `opts`: mode, gender, categories
--- (set of slot keys, or nil for every slot of the mode), allowed (slot key -> list of values or
--- { min, max }; body keys use "body<n>"), current (the look before). Returns the clean patch
--- or nil and a reason. Hidden pieces are refused unless already worn.
function Appearance.checkChange(change, opts)
    if type(change) ~= "table" or type(opts) ~= "table" then
        return nil, "bad request"
    end
    local out, any = {}, false
    local current = type(opts.current) == "table" and opts.current or {}
    for key, raw in pairs(change) do
        local slot = slotByKey[key]
        if slot ~= nil then
            if not kindAllowed(opts.mode, slot.kind) then
                return nil, slot.label .. " cannot be changed here"
            end
            if opts.categories ~= nil and not opts.categories[key] then
                return nil, slot.label .. " is not sold here"
            end
            local v = toInt(raw)
            local count, hidden = Appearance.slotInfo(opts.gender, key)
            if v == nil or v < 0 or v > count then
                return nil, slot.label .. ": no such piece"
            end
            if hidden[v] and toInt(current[key]) ~= v then
                return nil, slot.label .. ": that piece does not show on this body"
            end
            if not inAllowed(opts.allowed and opts.allowed[key], v) then
                return nil, slot.label .. ": not allowed for you"
            end
            out[key] = v
            any = true
        elseif key == "settings" then
            if type(raw) ~= "table" then
                return nil, "bad body settings"
            end
            local settings = {}
            for k, val in pairs(raw) do
                local sk = toInt(k)
                local part = sk and bodyByKey[sk]
                if part == nil then
                    return nil, "unknown body setting"
                end
                if not kindAllowed(opts.mode, "surgeon") then
                    return nil, "body shape cannot be changed here"
                end
                if opts.categories ~= nil and not opts.categories.body then
                    return nil, "body shape is not offered here"
                end
                local n = toInt(val)
                if n == nil or n < Appearance.BODY_MIN or n > Appearance.BODY_MAX then
                    return nil, part.label .. ": out of range"
                end
                if not inAllowed(opts.allowed and opts.allowed["body" .. sk], n) then
                    return nil, part.label .. ": not allowed for you"
                end
                settings[sk] = n
                any = true
            end
            out.settings = settings
        else
            return nil, "unknown field " .. tostring(key)
        end
    end
    if not any then
        return nil, "nothing to change"
    end
    return out
end

--- Keys of `after` that differ from `before` ("body<n>" for body settings).
function Appearance.changedKeys(before, after)
    before = type(before) == "table" and before or {}
    after = type(after) == "table" and after or {}
    local out = {}
    for _, slot in ipairs(Appearance.SLOTS) do
        if after[slot.key] ~= nil and toInt(after[slot.key]) ~= (toInt(before[slot.key]) or 0) then
            out[#out + 1] = slot.key
        end
    end
    local bs, as = Appearance.settingsOf(before.settings), Appearance.settingsOf(after.settings)
    for _, part in ipairs(Appearance.BODY) do
        local a = as[part.key]
        if a ~= nil and a ~= false and toInt(a) ~= toInt(bs[part.key]) then
            out[#out + 1] = "body" .. part.key
        end
    end
    return out
end

--- Price of the changes from `before` to `after`. `prices`: a number for every change, or a
--- table of slot key / "body" / kind ("clothing", "barber", "surgeon") -> price, with
--- `default`. Body shape is charged once however many controls move.
function Appearance.priceOf(before, after, prices)
    local keys = Appearance.changedKeys(before, after)
    if type(prices) == "number" then
        return math.max(0, math.floor(prices)) * #keys, keys
    end
    prices = type(prices) == "table" and prices or {}
    local total, body = 0, false
    for _, key in ipairs(keys) do
        local p
        if key:sub(1, 4) == "body" then
            if not body then
                body = true
                p = prices.body or prices.surgeon or prices.default
            end
        else
            local slot = slotByKey[key]
            p = prices[key] or (slot and prices[slot.kind]) or prices.default
        end
        p = toInt(p)
        if p ~= nil and p > 0 then
            total = total + p
        end
    end
    return total, keys
end

-- ===========================================================================================
-- illenium-appearance / fivem-appearance format
-- ===========================================================================================
-- GTA V component and prop ids that have a slot here. A 0-based drawable d is slot value d + 1;
-- -1 (or no slot) is 0.

Appearance.COMPONENTS = { [2] = "hair", [4] = "pants", [6] = "shoes", [7] = "accessories", [8] = "undershirt", [11] = "top" }
Appearance.PROPS = { [0] = "hat", [1] = "glasses" }
Appearance.OVERLAYS = {
    "blemishes", "beard", "eyebrows", "ageing", "makeUp", "blush", "complexion", "sunDamage",
    "lipstick", "moleAndFreckles", "chestHair", "bodyBlemishes",
}
Appearance.FACE_FEATURES = {
    "noseWidth", "nosePeakHigh", "nosePeakSize", "noseBoneHigh", "nosePeakLowering", "noseBoneTwist",
    "eyeBrownHigh", "eyeBrownForward", "cheeksBoneHigh", "cheeksBoneWidth", "cheeksWidth", "eyesOpening",
    "lipsThickness", "jawBoneWidth", "jawBoneBackSize", "chinBoneLowering", "chinBoneLenght",
    "chinBoneSize", "chinHole", "neckThickness",
}

local function drawableOf(slotValue)
    local v = toInt(slotValue) or 0
    return v > 0 and (v - 1) or -1
end

local function slotValueOf(drawable)
    local d = toInt(drawable)
    if d == nil or d < 0 then
        return 0
    end
    return d + 1
end

function Appearance.componentsOf(look)
    look = look or {}
    local out = {}
    for id = 0, 11 do
        local key = Appearance.COMPONENTS[id]
        out[#out + 1] = { component_id = id, drawable = key and drawableOf(look[key]) or 0, texture = 0 }
    end
    return out
end

function Appearance.propsOf(look)
    look = look or {}
    local out = {}
    for _, id in ipairs({ 0, 1, 2, 6, 7 }) do
        local key = Appearance.PROPS[id]
        out[#out + 1] = { prop_id = id, drawable = key and drawableOf(look[key]) or -1, texture = key and 0 or -1 }
    end
    return out
end

function Appearance.hairOf(look)
    look = look or {}
    return { style = drawableOf(look.hair), color = drawableOf(look.hairColor), highlight = 0, texture = 0 }
end

function Appearance.headOverlaysOf(look)
    look = look or {}
    local out = {}
    for _, name in ipairs(Appearance.OVERLAYS) do
        out[name] = { style = 0, opacity = 0, color = 0, secondColor = 0 }
    end
    local color = math.max(0, drawableOf(look.hairColor))
    local beard = toInt(look.beard) or 0
    out.beard = { style = beard > 0 and beard - 1 or 0, opacity = beard > 0 and 1 or 0, color = color, secondColor = 0 }
    local brows = toInt(look.eyebrows) or 0
    out.eyebrows = { style = brows > 0 and brows - 1 or 0, opacity = brows > 0 and 1 or 0, color = color, secondColor = 0 }
    return out
end

function Appearance.faceFeaturesOf()
    local out = {}
    for _, name in ipairs(Appearance.FACE_FEATURES) do
        out[name] = 0
    end
    return out
end

function Appearance.headBlendOf()
    return { shapeFirst = 0, shapeSecond = 0, shapeThird = 0, skinFirst = 0, skinSecond = 0, skinThird = 0,
        shapeMix = 0, skinMix = 0, thirdMix = 0 }
end

--- A look in the illenium-appearance / fivem-appearance format.
function Appearance.toIllenium(look)
    if type(look) ~= "table" then
        return nil
    end
    return {
        model = look.model,
        components = Appearance.componentsOf(look),
        props = Appearance.propsOf(look),
        hair = Appearance.hairOf(look),
        headOverlays = Appearance.headOverlaysOf(look),
        headBlend = Appearance.headBlendOf(),
        faceFeatures = Appearance.faceFeaturesOf(),
        eyeColor = -1,
        tattoos = {},
    }
end

local function overlaySlot(o)
    if type(o) ~= "table" then
        return nil
    end
    local style = toInt(o.style)
    local opacity = tonumber(o.opacity)
    if style == nil then
        return nil
    end
    if style == 255 or style < 0 or (opacity ~= nil and opacity <= 0) then
        return 0
    end
    return style + 1
end

--- A SetPlayerAppearance patch from any part of an illenium-appearance / fivem-appearance
--- appearance (fields left out keep their value). Face, skin, eye colour and tattoos have no
--- place in the game's player bodies and are left out.
function Appearance.fromIllenium(app)
    if type(app) ~= "table" then
        return nil
    end
    local out, any = {}, false
    local function put(k, v)
        if v ~= nil then
            out[k] = v
            any = true
        end
    end
    if app.model ~= nil then
        put("model", app.model)
    end
    for _, c in ipairs(type(app.components) == "table" and app.components or {}) do
        local key = type(c) == "table" and Appearance.COMPONENTS[toInt(c.component_id) or -1]
        if key then
            put(key, slotValueOf(c.drawable))
        end
    end
    for _, p in ipairs(type(app.props) == "table" and app.props or {}) do
        local key = type(p) == "table" and Appearance.PROPS[toInt(p.prop_id) or -1]
        if key then
            put(key, slotValueOf(p.drawable))
        end
    end
    if type(app.hair) == "table" then
        if app.hair.style ~= nil then
            put("hair", slotValueOf(app.hair.style))
        end
        if app.hair.color ~= nil then
            put("hairColor", slotValueOf(app.hair.color))
        end
    end
    if type(app.headOverlays) == "table" then
        put("beard", overlaySlot(app.headOverlays.beard))
        put("eyebrows", overlaySlot(app.headOverlays.eyebrows))
    end
    return any and out or nil
end

--- True when the table looks like an illenium / fivem-appearance appearance.
function Appearance.isIllenium(t)
    return type(t) == "table"
        and (t.components ~= nil or t.props ~= nil or t.headOverlays ~= nil or t.headBlend ~= nil
            or (type(t.hair) == "table"))
end
