-- Weapon wheel: hold Tab (rebindable), point at an entry, let go to draw it; or tap Tab and click.
-- Lists what GetOwnedWeapons returns (owned weapons, then owned gadgets: a new player has none);
-- SelectWeapon draws the pick, which everyone nearby sees. The centre puts the hands away.

local wheelOpen = false
local entries = {}
-- When the wheel last closed. The Tab release that picked an entry can reach the game as a fresh
-- press once the wheel lets go of the keyboard, which opened the wheel again straight away.
local closedAt = -1000000
local REOPEN_GUARD_MS = 350

local GADGET_ICONS = {
    ["Binoculars"] = "binoculars",
    ["Fishing rod"] = "rod",
    ["Flashlight"] = "flashlight",
}

local function nowMs()
    if type(GetGameTimer) == "function" then
        local ok, t = pcall(GetGameTimer)
        if ok and type(t) == "number" then
            return t
        end
    end
    return math.floor(os.clock() * 1000)
end

-- Wheel entries from the game's list: weapons named by group ("Pistol 2" when there are more),
-- gadgets by their own name, capped so the gadgets always fit.
local function buildEntries()
    local owned = {}
    if type(GetOwnedWeapons) == "function" then
        local ok, list = pcall(GetOwnedWeapons)
        if ok and type(list) == "table" then
            owned = list
        end
    end
    local weapons, gadgets, perGroup = {}, {}, {}
    for _, w in ipairs(owned) do
        if type(w) == "table" and type(w.hash) == "number" then
            if w.group == "gadget" then
                gadgets[#gadgets + 1] = w
            else
                weapons[#weapons + 1] = w
                perGroup[w.group] = (perGroup[w.group] or 0) + 1
            end
        end
    end
    local maxWeapons = math.max(0, WeaponWheelConfig.maxSlots - #gadgets)
    local out, seen = {}, {}
    local function add(w, label)
        local icon = w.group
        if w.group == "gadget" then
            icon = GADGET_ICONS[w.label] or "unknown"
        end
        out[#out + 1] = {
            id = tostring(#out + 1),
            hash = w.hash,
            label = label,
            group = WeaponWheelConfig.groupLabels[w.group] or tostring(w.group),
            icon = icon,
            held = w.held == true,
        }
    end
    for i = 1, math.min(#weapons, maxWeapons) do
        local w = weapons[i]
        local label = WeaponWheelConfig.groupLabels[w.group] or tostring(w.group)
        if (perGroup[w.group] or 0) > 1 then
            seen[w.group] = (seen[w.group] or 0) + 1
            label = label .. " " .. seen[w.group]
        end
        add(w, label)
    end
    for _, g in ipairs(gadgets) do
        if #out >= WeaponWheelConfig.maxSlots then
            break
        end
        add(g, (type(g.label) == "string" and g.label ~= "") and g.label or "Gadget")
    end
    return out
end

local function setWheel(open)
    if wheelOpen and open ~= true then
        closedAt = nowMs()
    end
    wheelOpen = open == true
    if wheelOpen then
        entries = buildEntries()
    end
    if type(SendNUIMessage) == "function" then
        local held = 0
        if type(GetSelectedWeapon) == "function" then
            local ok, h = pcall(GetSelectedWeapon)
            held = ok and h or 0
        end
        pcall(SendNUIMessage, {
            action = wheelOpen and "open" or "close",
            entries = wheelOpen and entries or {},
            emptyHands = held == 0,
        })
    end
    if type(SetNuiFocus) == "function" then
        pcall(SetNuiFocus, wheelOpen, wheelOpen)
    end
    return wheelOpen
end

local function selectById(id)
    if id == "holster" then
        return type(SelectWeapon) == "function" and pcall(SelectWeapon, 0) and true or false
    end
    for _, e in ipairs(entries) do
        if e.id == id then
            if type(SelectWeapon) ~= "function" then
                return false
            end
            local ok, drawn = pcall(SelectWeapon, e.hash)
            return ok and drawn == true
        end
    end
    return false
end

RegisterCommand("weaponwheel", function()
    setWheel(not wheelOpen)
end)

-- Press opens (or closes an open wheel). A release that reaches the game before the wheel has
-- the keyboard is passed on, so hold-point-release works either way.
RegisterCommand("+weaponwheel", function()
    if not wheelOpen and nowMs() - closedAt >= REOPEN_GUARD_MS then
        setWheel(true)
    end
end)
RegisterCommand("-weaponwheel", function()
    if wheelOpen and type(SendNUIMessage) == "function" then
        pcall(SendNUIMessage, { action = "release" })
    end
end)
RegisterKeyMapping("+weaponwheel", "Weapon wheel", "keyboard", WeaponWheelConfig.key)

if type(RegisterNUICallback) == "function" then
    RegisterNUICallback("pick", function(data, cb)
        local id = type(data) == "table" and data.id or nil
        local ok = selectById(id)
        setWheel(false)
        if type(cb) == "function" then
            cb({ ok = ok })
        end
    end)
    RegisterNUICallback("close", function(_data, cb)
        setWheel(false)
        if type(cb) == "function" then
            cb({ ok = true })
        end
    end)
end

exports("OpenWheel", function()
    return setWheel(true)
end)

exports("CloseWheel", function()
    setWheel(false)
    return true
end)

exports("GetEntries", function()
    return buildEntries()
end)

exports("SelectById", function(id)
    if #entries == 0 then
        entries = buildEntries()
    end
    return selectById(id)
end)
