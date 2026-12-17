-- The built-in chat's exports: what `exports.chat:<name>(...)` calls while no resource named
-- `chat` runs. Loaded once per resource state; `side` is "server" or "client".
local side, stateGet, stateSet = ...
local api = {}

local function asMessage(message)
    if type(message) ~= "table" then
        return { args = { tostring(message) } }
    end
    return message
end

if side == "server" then
    local function sendTo(target, message)
        if type(target) == "table" then
            for _, player in ipairs(target) do
                TriggerClientEvent("chat:addMessage", player, message)
            end
        else
            TriggerClientEvent("chat:addMessage", target == nil and -1 or target, message)
        end
    end

    local function playerName(source)
        if type(GetPlayerName) == "function" then
            local ok, name = pcall(GetPlayerName, source)
            if ok and type(name) == "string" and name ~= "" then
                return name
            end
        end
        if type(GetStateBag) == "function" then
            local bag = "player:" .. tostring(source)
            local first = GetStateBag(bag, "character:firstName")
            local last = GetStateBag(bag, "character:lastName")
            if type(first) == "string" and first ~= "" then
                return first .. (type(last) == "string" and last ~= "" and (" " .. last) or "")
            end
        end
        return "Player " .. tostring(source)
    end

    local function hookRef(state)
        local ref = {}
        function ref.updateMessage(update)
            if type(update) == "table" then
                for key, value in pairs(update) do
                    state.message[key] = value
                end
            end
        end
        function ref.cancel()
            state.canceled = true
        end
        function ref.setRouting(target)
            state.routing = target
        end
        return ref
    end

    --- Sends `message` (text, or a table with `args`, `color`, `template`...) to `target`:
    --- a player's server id, -1 for everyone, or a list of server ids.
    function api.addMessage(target, message)
        sendTo(target, asMessage(message))
    end

    --- Runs `hook(source, outMessage, hookRef)` on every typed chat message before it is sent.
    --- `hookRef.updateMessage(t)` changes fields, `hookRef.cancel()` drops the message and
    --- `hookRef.setRouting(target)` sends it to one player or a list instead of everyone.
    function api.registerMessageHook(hook)
        if type(hook) ~= "function" then
            error("registerMessageHook needs a function", 2)
        end
        AddEventHandler("__americasm:chat:hook", function(source)
            local message, routing = stateGet()
            if type(message) ~= "table" then
                return
            end
            local state = { message = message, routing = routing }
            local ok, err = pcall(hook, source, state.message, hookRef(state))
            if not ok then
                print("chat message hook failed: " .. tostring(err))
                return
            end
            stateSet(state.message, state.routing, state.canceled == true)
        end)
    end

    --- Adds a chat mode players use with `/<name> text`. `mode` is
    --- `{ name, displayName, color, seObject, cb }`: `seObject` is an ACE a player needs and
    --- `cb(source, message, hookRef)` may change, route or cancel each message.
    function api.registerMode(mode)
        if type(mode) ~= "table" or type(mode.name) ~= "string" or mode.name == "" then
            error("registerMode needs a table with a name", 2)
        end
        local name = mode.name
        local label = tostring(mode.displayName or name)
        RegisterCommand(name, function(source, args, raw)
            local text = ""
            if type(raw) == "string" then
                local rest = raw:gsub("^%s+", "")
                if rest:sub(1, 1) == "/" then
                    rest = rest:sub(2)
                end
                local space = rest:find("%s")
                text = space and (rest:sub(space + 1):gsub("^%s+", "")) or ""
            end
            if text == "" and type(args) == "table" then
                text = table.concat(args, " ")
            end
            if text == "" then
                return
            end
            if mode.seObject ~= nil and source > 0 and not IsPlayerAceAllowed(source, tostring(mode.seObject)) then
                TriggerClientEvent("chat:addMessage", source, { args = { "You may not use /" .. name .. "." } })
                return
            end
            local author = playerName(source)
            local state = {
                message = { color = mode.color, mode = name, args = { "[" .. label .. "] " .. tostring(author), text } },
            }
            if type(mode.cb) == "function" then
                local ok, err = pcall(mode.cb, source, state.message, hookRef(state))
                if not ok then
                    print("chat mode '" .. name .. "' failed: " .. tostring(err))
                    return
                end
            end
            if not state.canceled then
                sendTo(state.routing, state.message)
            end
        end, false)
        TriggerClientEvent("chat:addSuggestion", -1, "/" .. name, label)
    end
else
    --- Shows `message` (text, or a table with `args`, `color`, `template`...) in this player's chat.
    function api.addMessage(message)
        TriggerEvent("chat:addMessage", asMessage(message))
    end

    --- Adds help for `/name` to the chat's suggestions; `params` is a list of `{ name, help }`.
    function api.addSuggestion(name, help, params)
        TriggerEvent("chat:addSuggestion", name, help, params)
    end

    function api.addSuggestions(list)
        TriggerEvent("chat:addSuggestions", list)
    end

    function api.removeSuggestion(name)
        TriggerEvent("chat:removeSuggestion", name)
    end

    function api.addTemplate(id, template)
        TriggerEvent("chat:addTemplate", id, template)
    end

    function api.clear()
        TriggerEvent("chat:clear")
    end
end

return api
