-- Shop zones and entry: checks the player stands in the shop, then opens the appearance browser
-- with the shop's prices. Money is taken by americasm-appearance when the player buys.

local RESOURCE = GetCurrentResourceName()
local shops = {}
local purchases = 0

local function addShop(z)
    if type(z) ~= "table" then
        return
    end
    local kind = tostring(z.kind or ""):lower()
    local x, y, zz = tonumber(z.x), tonumber(z.y), tonumber(z.z)
    if ClothingConfig.KINDS[kind] == nil or x == nil or y == nil or zz == nil then
        return
    end
    local id = tostring(z.id or (kind .. "_" .. (#shops + 1)))
    for _, s in ipairs(shops) do
        if s.id == id then
            return
        end
    end
    shops[#shops + 1] = {
        id = id,
        kind = kind,
        name = tostring(z.name or ClothingConfig.KINDS[kind]),
        x = x,
        y = y,
        z = zz,
        radius = math.max(2.0, math.min(tonumber(z.radius) or 8.0, 30.0)),
    }
end

local function loadShops()
    shops = {}
    if ClothingConfig.useServerShopZones and type(GetShopZones) == "function" then
        for _, z in ipairs(GetShopZones() or {}) do
            addShop(z)
        end
    end
    for _, z in ipairs(ClothingConfig.shops or {}) do
        addShop(z)
    end
end

local function shopById(id)
    for _, s in ipairs(shops) do
        if s.id == id then
            return s
        end
    end
    return nil
end

local function distanceTo(pid, shop)
    if type(GetPlayerCoords) ~= "function" then
        return nil
    end
    local x, y, z = GetPlayerCoords(pid)
    if x == nil then
        return nil
    end
    local dx, dy, dz = x - shop.x, y - shop.y, z - shop.z
    return math.sqrt(dx * dx + dy * dy + dz * dz)
end

local function notify(pid, text, kind)
    TriggerClientEvent("americasm-appearance:notify", pid, text, kind or "inform")
end

--- Opens a shop for a player standing in it. Returns ok and the reason when not.
local function enter(pid, shopId)
    local shop = shopById(tostring(shopId or ""))
    if shop == nil then
        return false, "No such shop."
    end
    local d = distanceTo(pid, shop)
    if d == nil or d > shop.radius then
        return false, "Walk into " .. shop.name .. " first."
    end
    local ok, err = exports["americasm-appearance"]:OpenCreator(pid, {
        mode = shop.kind,
        title = shop.name,
        prices = ClothingConfig.prices[shop.kind] or {},
        allowed = (ClothingConfig.allowed or {})[shop.kind],
        zone = { x = shop.x, y = shop.y, z = shop.z, radius = shop.radius + 2.0 },
    }, function(result)
        if type(result) == "table" and result.ok and (tonumber(result.price) or 0) > 0 then
            purchases = purchases + 1
            print(("[%s] player %d paid $%d at %s for %s"):format(RESOURCE, pid, result.price, shop.id,
                table.concat(result.changed or {}, ", ")))
        end
    end)
    if not ok then
        return false, tostring(err or "The shop is closed.")
    end
    return true
end

RegisterNetEvent("americasm-clothing:enter", function(shopId)
    local pid = tonumber(source)
    if pid == nil or pid < 1 then
        return
    end
    if type(lib) == "table" and type(lib.throttle) == "function" and not lib.throttle("clothing:enter", pid, 3, 0.5) then
        return
    end
    local ok, why = enter(pid, shopId)
    if not ok then
        notify(pid, why, "error")
    end
end)

if type(lib) == "table" and type(lib.callback) == "table" and type(lib.callback.register) == "function" then
    lib.callback.register("americasm-clothing:shops", function()
        return shops
    end)
end

AddEventHandler("onResourceStart", function(name)
    if name == RESOURCE then
        loadShops()
        print(("[%s] %d shop(s)"):format(RESOURCE, #shops))
    end
end)
loadShops()

exports("GetShops", function()
    return shops
end)
exports("AddShop", function(shop)
    local before = #shops
    addShop(shop)
    return #shops > before
end)
exports("EnterShop", function(src, shopId)
    return enter(tonumber(src), shopId)
end)
exports("GetPurchaseCount", function()
    return purchases
end)
