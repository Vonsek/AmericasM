-- Server-side bridge for americasm-loadingscreen.
-- Reads server-authoritative branding seeded from server.toml [loading_screen]
-- into GlobalState["americasm:loading_screen"] and exposes a helper export.

local BAG_KEY = "americasm:loading_screen"

local function readLoadingScreenRaw()
    if type(GlobalState) ~= "table" then
        return nil
    end
    return GlobalState[BAG_KEY]
end

exports("GetLoadingScreenConfig", function()
    return readLoadingScreenRaw()
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-loadingscreen" then
        print("americasm-loadingscreen server ready (GlobalState['" .. BAG_KEY .. "'] active)")
    end
end)
