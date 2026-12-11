-- Emote wheel: F5 (rebindable) or /emotes toggles a radial menu; a click plays the emote through
-- PlayEmote, which syncs it to nearby players. Esc or a click outside closes it.

local wheelOpen = false

local function setWheel(open)
    wheelOpen = open == true
    if type(SendNUIMessage) == "function" then
        local entries = {}
        if wheelOpen then
            for i = 1, #EmotesConfig.emotes do
                local e = EmotesConfig.emotes[i]
                entries[i] = { id = e.id, label = e.label }
            end
        end
        pcall(SendNUIMessage, { action = wheelOpen and "open" or "close", emotes = entries })
    end
    if type(SetNuiFocus) == "function" then
        pcall(SetNuiFocus, wheelOpen, wheelOpen)
    end
    return wheelOpen
end

local function playById(id)
    local e = FindEmote(id)
    if e == nil or type(PlayEmote) ~= "function" then
        return false
    end
    local ok = pcall(PlayEmote, e.dict, e.clip, e.flags or 1)
    return ok
end

RegisterCommand("emotes", function()
    setWheel(not wheelOpen)
end)

-- Press opens or closes; release does nothing (a toggle, so the mouse is free to pick).
RegisterCommand("+emotewheel", function()
    setWheel(not wheelOpen)
end)
RegisterCommand("-emotewheel", function() end)
RegisterKeyMapping("+emotewheel", "Open emote wheel", "keyboard", EmotesConfig.key)

if type(RegisterNUICallback) == "function" then
    RegisterNUICallback("emote", function(data, cb)
        local id = type(data) == "table" and data.id or nil
        local ok = playById(id)
        setWheel(false)
        if type(cb) == "function" then
            cb({ ok = ok })
        end
    end)
    RegisterNUICallback("stop", function(_data, cb)
        if type(StopEmote) == "function" then
            pcall(StopEmote)
        end
        setWheel(false)
        if type(cb) == "function" then
            cb({ ok = true })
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

exports("GetEmotes", function()
    return EmotesConfig.emotes
end)

exports("PlayEmoteById", function(id)
    return playById(id)
end)
