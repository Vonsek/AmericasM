-- americasm-compat-framework: translation helpers in the ESX style (`Locales`, `_U`, `TranslateCap`)
-- and the QBCore style (`Locale:new({ phrases = ..., warnOnMissing = true })`, `Lang:t('a.b', subs)`).

Locales = Locales or {}

local function currentLocale()
    if type(Config) == "table" and type(Config.Locale) == "string" then
        return Config.Locale
    end
    if type(GetConvar) == "function" then
        return GetConvar("esx:locale", "en")
    end
    return "en"
end

--- ESX-style lookup: `_U('greeting', name)` formats `Locales[<locale>].greeting` with the arguments.
function Translate(key, ...)
    local lang = currentLocale()
    local phrases = Locales[lang] or Locales.en
    if type(phrases) ~= "table" then
        return ("Locale [%s] does not exist"):format(tostring(lang))
    end
    local phrase = phrases[key]
    if phrase == nil then
        return ("Translation [%s][%s] does not exist"):format(tostring(lang), tostring(key))
    end
    if select("#", ...) > 0 then
        local ok, out = pcall(string.format, phrase, ...)
        if ok then
            return out
        end
    end
    return phrase
end

function TranslateCap(key, ...)
    local s = Translate(key, ...)
    return (s:gsub("^%l", string.upper))
end

_U = _U or TranslateCap
_ = _ or Translate

-- QBCore-style Locale class.
Locale = Locale or {}
Locale.__index = Locale

function Locale.new(_, opts)
    opts = opts or {}
    local self = setmetatable({}, Locale)
    self.warnOnMissing = opts.warnOnMissing == true
    self.fallback = opts.fallbackLang and Locale.new(nil, { phrases = opts.fallbackLang.phrases or {} }) or nil
    self.phrases = {}
    self:extend(opts.phrases or {})
    return self
end

function Locale:extend(phrases, prefix)
    for key, value in pairs(phrases) do
        local full = prefix and (prefix .. "." .. key) or key
        if type(value) == "table" then
            self:extend(value, full)
        else
            self.phrases[full] = value
        end
    end
end

function Locale:clear()
    self.phrases = {}
end

function Locale:replace(phrases)
    self:clear()
    self:extend(phrases or {})
end

function Locale:has(key)
    return self.phrases[key] ~= nil
end

function Locale:delete(key)
    self.phrases[key] = nil
end

function Locale:t(key, subs)
    local phrase = self.phrases[key]
    if phrase == nil and self.fallback ~= nil then
        phrase = self.fallback.phrases[key]
    end
    if phrase == nil then
        if self.warnOnMissing then
            print(("[locale] missing phrase '%s'"):format(tostring(key)))
        end
        return key
    end
    if type(subs) == "table" then
        phrase = phrase:gsub("%%{([%w_]+)}", function(name)
            local v = subs[name]
            if v == nil then
                return "%{" .. name .. "}"
            end
            return tostring(v)
        end)
    end
    return phrase
end
