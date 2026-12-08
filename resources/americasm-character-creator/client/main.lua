-- Client-side RP-locked Character Creator event handler.

local creatorOpen = false
local characterLocked = false

local function notify(msg)
    if ShowNotification then
        ShowNotification(tostring(msg))
    end
end

RegisterNetEvent("cta:creator:open", function(info)
    creatorOpen = true
    local city = (type(info) == "table" and info.city) or CreatorConfig.defaultCity
    print("[Creator] Opened first-login character studio for " .. tostring(city))
    notify("Welcome to " .. tostring(city) .. " — create and lock your character.")
end)

RegisterNetEvent("cta:creator:locked", function(info)
    creatorOpen = false
    characterLocked = true
    local name = (type(info) == "table" and info.name) or "Character"
    print("[Creator] Character locked: " .. tostring(name))
    notify("Character locked: " .. tostring(name) .. ". Visit Clothing Stores or Barber Shops for style updates.")
end)

RegisterNetEvent("cta:creator:rejected", function(reason)
    creatorOpen = false
    print("[Creator] Rejected: " .. tostring(reason))
    notify(tostring(reason))
end)

exports("IsCreatorOpen", function()
    return creatorOpen
end)

exports("IsCharacterLocked", function()
    return characterLocked
end)

AddEventHandler("onResourceStart", function(resName)
    if resName == "americasm-character-creator" then
        print("americasm-character-creator client ready")
    end
end)
