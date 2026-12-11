-- Client-side NUI controller for americasm-loadingscreen.
-- Forwards GlobalState["americasm:loading_screen"] branding and connection progress
-- into ui/loading.html via SendNUIMessage so server owners can drop in custom HTML/CSS/JS.

local BAG_KEY = "americasm:loading_screen"
local isShutdown = false

local function collectCompanionList(prefix)
    local items = {}
    if type(GlobalState) ~= "table" then
        return items
    end
    for i = 0, 7 do
        local v = GlobalState[prefix .. tostring(i)]
        if type(v) == "string" and #v > 0 then
            items[#items + 1] = v
        end
    end
    return items
end

local function pushBrandingToNui()
    if isShutdown or type(SendNUIMessage) ~= "function" then
        return
    end
    if type(GlobalState) ~= "table" then
        return
    end
    local raw = GlobalState[BAG_KEY]
    if type(raw) ~= "string" or #raw == 0 then
        return
    end
    SendNUIMessage({
        type = "loading:config",
        raw_json = raw,
        links_json = GlobalState[BAG_KEY .. ":links"] or "",
        tips = collectCompanionList(BAG_KEY .. ":tip:"),
        rules = collectCompanionList(BAG_KEY .. ":rule:"),
    })
end

local function shutdownLoadingScreen()
    if isShutdown then
        return
    end
    isShutdown = true
    if type(SendNUIMessage) == "function" then
        SendNUIMessage({ type = "loading:shutdown" })
    end
end

exports("ShutdownLoadingScreen", shutdownLoadingScreen)

AddEventHandler("americasm:loading:progress", function(stage, pct, synced, total)
    if isShutdown or type(SendNUIMessage) ~= "function" then
        return
    end
    SendNUIMessage({
        type = "loading:progress",
        stage = tostring(stage or "Connecting"),
        pct = tonumber(pct) or 0,
        synced = tonumber(synced) or 0,
        total = tonumber(total) or 0,
    })
end)

AddEventHandler("americasm:loading:shutdown", function()
    shutdownLoadingScreen()
end)

if type(AddStateBagChangeHandler) == "function" then
    AddStateBagChangeHandler(BAG_KEY, "global", function()
        pushBrandingToNui()
    end)
    AddStateBagChangeHandler(BAG_KEY .. ":links", "global", function()
        pushBrandingToNui()
    end)
end

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-loadingscreen" then
        pushBrandingToNui()
        -- Client resources start only once the player is in the world (the native overlay draws
        -- the connect/loading screen itself), so release the full-screen frame right away.
        shutdownLoadingScreen()
    end
end)
