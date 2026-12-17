-- /ac look : prints the saved look (model, components, props, hair) as illenium-appearance sees it
-- /ac top  : next top through setPedComponent (needs appearance_client_changes, see README)
-- /ac menu : startPlayerCustomization, like a qb-clothing menu; prints the result
-- Results go to chat and the F8 console, so a screenshot shows what the exports returned.

local function say(msg)
    print('[appearance-check] ' .. msg)
    TriggerEvent('chat:addMessage', { args = { 'appearance-check', msg } })
end

local function look()
    local app = exports['illenium-appearance']:getPedAppearance(PlayerPedId())
    if not app then
        return say('no appearance yet (create a character first)')
    end
    local c = {}
    for _, comp in ipairs(app.components) do
        c[#c + 1] = comp.component_id .. ':' .. comp.drawable
    end
    local p = {}
    for _, prop in ipairs(app.props) do
        p[#p + 1] = prop.prop_id .. ':' .. prop.drawable
    end
    say(('model %s | components %s'):format(tostring(app.model), table.concat(c, ' ')))
    say(('props %s | hair %d colour %d | beard %d brows %d'):format(table.concat(p, ' '), app.hair.style, app.hair.color,
        app.headOverlays.beard.style, app.headOverlays.eyebrows.style))
end

local function nextTop()
    local comps = exports['illenium-appearance']:getPedComponents(PlayerPedId())
    local top = 0
    for _, comp in ipairs(comps) do
        if comp.component_id == 11 then
            top = comp.drawable
        end
    end
    local sent = exports['illenium-appearance']:setPedComponent(PlayerPedId(), { component_id = 11, drawable = top + 1, texture = 0 })
    say(('setPedComponent top %d -> %d sent: %s'):format(top, top + 1, tostring(sent)))
    SetTimeout(1500, look)
end

local function menu()
    local started = exports['illenium-appearance']:startPlayerCustomization(function(app)
        if app then
            say('customization saved; model ' .. tostring(app.model))
            TriggerServerEvent('appearance-check:saved')
        else
            say('customization cancelled or refused')
        end
    end, { components = true, props = true, headOverlays = true })
    say('startPlayerCustomization -> ' .. tostring(started))
end

RegisterCommand('ac', function(_, args)
    local what = args[1] or 'look'
    if what == 'look' then
        look()
    elseif what == 'top' then
        nextTop()
    elseif what == 'menu' then
        menu()
    elseif what == 'save' then
        TriggerServerEvent('appearance-check:saved')
    else
        say('use /ac look, /ac top, /ac menu or /ac save')
    end
end, false)
