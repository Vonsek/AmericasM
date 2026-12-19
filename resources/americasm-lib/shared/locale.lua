-- AmericasM V2 Resource Translation Toolkit — Lua 5.4 Runtime API (F17).
-- Provides resource-namespaced catalogs, BCP-47 fallback chains, per-player language
-- preferences, and UTF-8 safe formatting ({name}, %{name}, {0}, %s, %1$s).
-- For resource authors only — core AmericasM product UI remains strictly English.

lib = lib or {}

local Locale = {}
local STATE_BAG_KEY = "americasm:locale"
local DEFAULT_LOCALE = "en"

local namespaces = {}
local playerLanguages = {}
local globalDefaultLocale = DEFAULT_LOCALE

local function currentResourceName()
    if type(GetCurrentResourceName) == "function" then
        local ok, name = pcall(GetCurrentResourceName)
        if ok and type(name) == "string" and #name > 0 then
            return name
        end
    end
    return "default"
end

local function trimStr(s)
    local a = s:gsub("^%s+", "")
    local b = a:gsub("%s+$", "")
    return b
end

--- Normalizes a BCP-47 locale tag (e.g. "pt_br" -> "pt-BR", "zh-hans-cn" -> "zh-Hans-CN").
function Locale.normalizeTag(raw)
    if type(raw) ~= "string" then
        return nil
    end
    local trimmed = trimStr(raw)
    if #trimmed == 0 or #trimmed > 35 then
        return nil
    end
    if trimmed:find("%.%.") or trimmed:find("[/\\]") then
        return nil
    end
    local normalized = trimmed:gsub("_", "-")
    if normalized:sub(1, 1) == "-"
        or normalized:sub(-1) == "-"
        or normalized:find("--", 1, true) ~= nil
    then
        return nil
    end
    local parts = {}
    for part in normalized:gmatch("[^%-]+") do
        parts[#parts + 1] = part
    end
    if #parts == 0 or #parts > 4 then
        return nil
    end
    local lang = parts[1]
    if (#lang < 2 or #lang > 3) or not lang:match("^%a+$") then
        return nil
    end
    local out = { lang:lower() }
    for i = 2, #parts do
        local p = parts[i]
        if #p == 0 or #p > 8 or not p:match("^%w+$") then
            return nil
        end
        if #p == 4 and p:match("^%a+$") then
            out[#out + 1] = p:sub(1, 1):upper() .. p:sub(2):lower()
        elseif (#p == 2 and p:match("^%a+$")) or (#p == 3 and p:match("^%d+$")) then
            out[#out + 1] = p:upper()
        else
            out[#out + 1] = p:lower()
        end
    end
    return table.concat(out, "-")
end

--- Builds an ordered, deduplicated fallback chain (e.g. pt-BR -> pt -> es -> en).
function Locale.fallbackChain(preferred, explicitFallbacks, defaultLocale)
    local chain = {}
    local seen = {}

    local function pushWithParents(tag)
        local norm = Locale.normalizeTag(tag)
        if not norm then
            return
        end
        local parts = {}
        for part in norm:gmatch("[^%-]+") do
            parts[#parts + 1] = part
        end
        for len = #parts, 1, -1 do
            local candidate = table.concat(parts, "-", 1, len)
            if not seen[candidate] then
                seen[candidate] = true
                chain[#chain + 1] = candidate
            end
        end
    end

    pushWithParents(preferred)
    if type(explicitFallbacks) == "table" then
        for i = 1, #explicitFallbacks do
            pushWithParents(explicitFallbacks[i])
        end
    end
    pushWithParents(defaultLocale or globalDefaultLocale)
    if #chain == 0 then
        chain[1] = DEFAULT_LOCALE
    end
    return chain
end

local function ensureNamespace(ns)
    local name = (type(ns) == "string" and #ns > 0) and ns or currentResourceName()
    local entry = namespaces[name]
    if not entry then
        entry = {
            name = name,
            defaultLocale = DEFAULT_LOCALE,
            fallbacks = {},
            catalogs = {},
            onMissing = nil,
        }
        namespaces[name] = entry
    end
    return entry
end

local function flattenPhrases(tbl, prefix, out, seen)
    for k, v in pairs(tbl) do
        local key = prefix and (prefix .. "." .. tostring(k)) or tostring(k)
        if type(v) == "table" then
            local ok, err = flattenPhrases(v, key, out, seen)
            if not ok then
                return false, err
            end
        elseif type(v) == "string" then
            if seen then
                if seen[key] then
                    return false, "duplicate translation key '" .. key .. "'"
                end
                seen[key] = true
            end
            out[key] = v
        end
    end
    return true
end

local function splitNamespacedKey(defaultNs, rawKey)
    if type(rawKey) ~= "string" then
        return defaultNs, tostring(rawKey or "")
    end
    local colon = rawKey:find(":", 1, true)
    if colon and colon > 1 and colon < #rawKey then
        local ns = rawKey:sub(1, colon - 1)
        local localKey = rawKey:sub(colon + 1)
        if ns:match("^[%w_%-]+$") and #localKey > 0 then
            return ns, localKey
        end
    end
    return defaultNs, rawKey
end

--- Minimal pure-Lua JSON object decoder (strict, zero loadstring/eval, full UTF-8 + \uXXXX).
local function decodeJsonObject(src)
    if type(src) ~= "string" then
        return nil, "json input must be a string"
    end
    local pos = 1
    local len = #src

    local function skipWs()
        while pos <= len do
            local b = src:byte(pos)
            if b == 32 or b == 9 or b == 10 or b == 13 then
                pos = pos + 1
            else
                break
            end
        end
    end

    local function utf8Encode(cp)
        if utf8 and type(utf8.char) == "function" then
            return utf8.char(cp)
        end
        if cp <= 0x7F then
            return string.char(cp)
        elseif cp <= 0x7FF then
            return string.char(0xC0 + math.floor(cp / 64), 0x80 + (cp % 64))
        elseif cp <= 0xFFFF then
            return string.char(
                0xE0 + math.floor(cp / 4096),
                0x80 + (math.floor(cp / 64) % 64),
                0x80 + (cp % 64)
            )
        else
            return string.char(
                0xF0 + math.floor(cp / 262144),
                0x80 + (math.floor(cp / 4096) % 64),
                0x80 + (math.floor(cp / 64) % 64),
                0x80 + (cp % 64)
            )
        end
    end

    local function parseString()
        if src:byte(pos) ~= 34 then
            return nil, "expected '\"' at byte " .. tostring(pos)
        end
        pos = pos + 1
        local chunks = {}
        while pos <= len do
            local ch = src:sub(pos, pos)
            if ch == '"' then
                pos = pos + 1
                return table.concat(chunks)
            elseif ch == "\\" then
                pos = pos + 1
                local esc = src:sub(pos, pos)
                pos = pos + 1
                if esc == '"' or esc == "\\" or esc == "/" then
                    chunks[#chunks + 1] = esc
                elseif esc == "n" then
                    chunks[#chunks + 1] = "\n"
                elseif esc == "r" then
                    chunks[#chunks + 1] = "\r"
                elseif esc == "t" then
                    chunks[#chunks + 1] = "\t"
                elseif esc == "b" then
                    chunks[#chunks + 1] = "\b"
                elseif esc == "f" then
                    chunks[#chunks + 1] = "\f"
                elseif esc == "u" then
                    local hex = src:sub(pos, pos + 3)
                    if #hex ~= 4 or not hex:match("^%x%x%x%x$") then
                        return nil, "invalid \\uXXXX escape"
                    end
                    local code = tonumber(hex, 16)
                    pos = pos + 4
                    if code >= 0xD800 and code <= 0xDBFF then
                        if src:sub(pos, pos + 1) ~= "\\u" then
                            return nil, "unpaired UTF-16 high surrogate"
                        end
                        local lowHex = src:sub(pos + 2, pos + 5)
                        if #lowHex ~= 4 or not lowHex:match("^%x%x%x%x$") then
                            return nil, "invalid UTF-16 low surrogate"
                        end
                        local low = tonumber(lowHex, 16)
                        if low >= 0xDC00 and low <= 0xDFFF then
                            pos = pos + 6
                            local cp = 0x10000 + ((code - 0xD800) * 1024) + (low - 0xDC00)
                            chunks[#chunks + 1] = utf8Encode(cp)
                        else
                            return nil, "invalid UTF-16 surrogate pair"
                        end
                    elseif code >= 0xDC00 and code <= 0xDFFF then
                        return nil, "unpaired UTF-16 low surrogate"
                    else
                        chunks[#chunks + 1] = utf8Encode(code)
                    end
                else
                    return nil, "invalid escape \\" .. esc
                end
            elseif ch:byte(1) < 32 then
                return nil, "unescaped control character in JSON string"
            else
                chunks[#chunks + 1] = ch
                pos = pos + 1
            end
        end
        return nil, "unterminated JSON string"
    end

    local parseObject
    parseObject = function(depth)
        if depth > 16 then
            return nil, "JSON nesting depth exceeded"
        end
        skipWs()
        if src:byte(pos) ~= 123 then -- '{'
            return nil, "expected '{'"
        end
        pos = pos + 1
        local obj = {}
        skipWs()
        if src:byte(pos) == 125 then -- '}'
            pos = pos + 1
            return obj
        end
        while true do
            skipWs()
            local k, kErr = parseString()
            if not k then
                return nil, kErr
            end
            if obj[k] ~= nil then
                return nil, "duplicate JSON key '" .. k .. "'"
            end
            skipWs()
            if src:byte(pos) ~= 58 then -- ':'
                return nil, "expected ':' after key " .. k
            end
            pos = pos + 1
            skipWs()
            local b = src:byte(pos)
            if b == 34 then
                local v, vErr = parseString()
                if not v then
                    return nil, vErr
                end
                obj[k] = v
            elseif b == 123 then
                local sub, sErr = parseObject(depth + 1)
                if not sub then
                    return nil, sErr
                end
                obj[k] = sub
            else
                return nil, "expected string or nested object for key " .. k
            end
            skipWs()
            local sep = src:byte(pos)
            if sep == 44 then -- ','
                pos = pos + 1
            elseif sep == 125 then -- '}'
                pos = pos + 1
                return obj
            else
                return nil, "expected ',' or '}'"
            end
        end
    end

    -- Strip UTF-8 BOM if present
    if src:sub(1, 3) == "\239\187\191" then
        pos = 4
    end
    local parsed, err = parseObject(0)
    if not parsed then
        return nil, err
    end
    skipWs()
    if pos <= len then
        return nil, "unexpected trailing characters after JSON object"
    end
    return parsed
end

--- Registers a flat or nested phrase table into a resource namespace and locale tag.
function Locale.register(namespace, lang, phrases)
    local normLang = Locale.normalizeTag(lang)
    if not normLang then
        return false, "invalid locale tag"
    end
    if type(phrases) ~= "table" then
        return false, "phrases must be a table"
    end
    local flattened = {}
    local ok, err = flattenPhrases(phrases, nil, flattened, {})
    if not ok then
        return false, err
    end
    local ns = ensureNamespace(namespace)
    local cat = ns.catalogs[normLang]
    if not cat then
        cat = {}
        ns.catalogs[normLang] = cat
    end
    for k, v in pairs(flattened) do
        cat[k] = v
    end
    return true
end

--- Decodes a JSON catalog string strictly (rejecting duplicate keys and non-string leaves)
--- and registers it under (namespace, lang).
function Locale.loadJson(namespace, lang, jsonText)
    local decoded, err = decodeJsonObject(jsonText)
    if not decoded then
        return false, err or "failed to decode locale JSON"
    end
    return Locale.register(namespace, lang, decoded)
end

function Locale.setDefault(namespace, lang)
    local norm = Locale.normalizeTag(lang)
    if not norm then
        return false
    end
    local ns = ensureNamespace(namespace)
    ns.defaultLocale = norm
    return true
end

function Locale.setFallbacks(namespace, fallbacks)
    if type(fallbacks) ~= "table" then
        return false
    end
    local clean = {}
    for i = 1, #fallbacks do
        local norm = Locale.normalizeTag(fallbacks[i])
        if norm then
            clean[#clean + 1] = norm
        end
    end
    local ns = ensureNamespace(namespace)
    ns.fallbacks = clean
    return true
end

function Locale.setMissingHandler(namespace, fn)
    local ns = ensureNamespace(namespace)
    ns.onMissing = type(fn) == "function" and fn or nil
end

--- Sets a player's preferred language (syncs Player state bag when available).
function Locale.setPlayerLanguage(playerId, lang)
    local norm = Locale.normalizeTag(lang)
    if not norm then
        return false, "invalid locale tag"
    end
    local key = tostring(playerId)
    playerLanguages[key] = norm
    if type(Player) == "function" then
        local ok, bag = pcall(function()
            local p = Player(playerId)
            return p and p.state
        end)
        if ok and bag ~= nil then
            pcall(function()
                bag:set(STATE_BAG_KEY, norm, true)
            end)
        end
    end
    return true, norm
end

function Locale.getPlayerLanguage(playerId, fallbackLang)
    local key = tostring(playerId)
    local cached = playerLanguages[key]
    if cached then
        return cached
    end
    if type(Player) == "function" then
        local ok, val = pcall(function()
            local p = Player(playerId)
            return p and p.state and p.state[STATE_BAG_KEY]
        end)
        if ok and type(val) == "string" then
            local norm = Locale.normalizeTag(val)
            if norm then
                playerLanguages[key] = norm
                return norm
            end
        end
    end
    return Locale.normalizeTag(fallbackLang) or globalDefaultLocale
end

function Locale.clearPlayerLanguage(playerId)
    if playerId == nil then
        return
    end
    playerLanguages[tostring(playerId)] = nil
    if type(Player) == "function" then
        local ok, bag = pcall(function()
            local p = Player(playerId)
            return p and p.state
        end)
        if ok and bag ~= nil then
            pcall(function()
                bag:set(STATE_BAG_KEY, nil, true)
            end)
        end
    end
end

--- Cleans up cached and state-bag language state when a player disconnects or a slot is reused.
function Locale.onPlayerDisconnect(playerId)
    Locale.clearPlayerLanguage(playerId)
end

function Locale.onPlayerReuse(playerId, previousId)
    if previousId ~= nil then
        Locale.clearPlayerLanguage(previousId)
    end
    Locale.clearPlayerLanguage(playerId)
end

--- Formats a template with {name}, %{name}, {0}, %1$s, and %s/%d/%f placeholders (UTF-8 safe).
function Locale.format(template, args)
    if type(template) ~= "string" then
        return tostring(template or "")
    end
    local named = {}
    local positional = {}
    if type(args) == "table" then
        for k, v in pairs(args) do
            if type(k) == "number" then
                positional[k] = tostring(v)
            else
                named[tostring(k)] = tostring(v)
            end
        end
    end

    local out = {}
    local i = 1
    local len = #template
    local seqIdx = 1

    while i <= len do
        local ch = template:sub(i, i)
        if ch == "{" then
            if template:sub(i + 1, i + 1) == "{" then
                out[#out + 1] = "{"
                i = i + 2
            else
                local closeIdx = template:find("}", i + 1, true)
                if closeIdx then
                    local token = trimStr(template:sub(i + 1, closeIdx - 1))
                    local num = tonumber(token)
                    if num and token:match("^%d+$") then
                        local val = positional[num + 1] -- {0} -> args[1]
                        out[#out + 1] = val ~= nil and val or ("{" .. token .. "}")
                    elseif named[token] ~= nil then
                        out[#out + 1] = named[token]
                    else
                        out[#out + 1] = "{" .. token .. "}"
                    end
                    i = closeIdx + 1
                else
                    out[#out + 1] = "{"
                    i = i + 1
                end
            end
        elseif ch == "}" then
            if template:sub(i + 1, i + 1) == "}" then
                out[#out + 1] = "}"
                i = i + 2
            else
                out[#out + 1] = "}"
                i = i + 1
            end
        elseif ch == "%" then
            local nxt = template:sub(i + 1, i + 1)
            if nxt == "%" then
                out[#out + 1] = "%"
                i = i + 2
            elseif nxt == "{" then
                local closeIdx = template:find("}", i + 2, true)
                if closeIdx then
                    local token = trimStr(template:sub(i + 2, closeIdx - 1))
                    out[#out + 1] = named[token] ~= nil and named[token] or ("%{" .. token .. "}")
                    i = closeIdx + 1
                else
                    out[#out + 1] = "%{"
                    i = i + 2
                end
            else
                -- Scan printf positional (%1$s) or sequential (%s, %.2f) without regex backtracking.
                local j = i + 1
                local numStart = j
                while j <= len do
                    local b = template:byte(j)
                    if b >= 48 and b <= 57 then
                        j = j + 1
                    else
                        break
                    end
                end
                local posNum = nil
                if j > numStart and j <= len and template:sub(j, j) == "$" then
                    posNum = tonumber(template:sub(numStart, j - 1))
                    j = j + 1
                else
                    j = i + 1
                end
                while j <= len do
                    local b = template:byte(j)
                    if b == 45 or b == 43 or b == 32 or b == 35 or b == 46 or (b >= 48 and b <= 57) then
                        j = j + 1
                    else
                        break
                    end
                end
                local spec = j <= len and template:sub(j, j) or ""
                if #spec == 1 and ("sdiufeEgGxXocq"):find(spec, 1, true) then
                    local idx
                    if posNum and posNum > 0 then
                        idx = posNum
                    else
                        idx = seqIdx
                        seqIdx = seqIdx + 1
                    end
                    local val = positional[idx]
                    out[#out + 1] = val ~= nil and val or template:sub(i, j)
                    i = j + 1
                else
                    out[#out + 1] = "%"
                    i = i + 1
                end
            end
        else
            out[#out + 1] = ch
            i = i + 1
        end
    end

    return table.concat(out)
end

local function lookupPhrase(nsName, rawKey, preferredLang)
    local targetNs, localKey = splitNamespacedKey(nsName, rawKey)
    local ns = namespaces[targetNs]
    if not ns then
        return nil, nil, targetNs, localKey
    end
    local chain = Locale.fallbackChain(preferredLang or ns.defaultLocale, ns.fallbacks, ns.defaultLocale)
    for i = 1, #chain do
        local lang = chain[i]
        local cat = ns.catalogs[lang]
        if cat and type(cat[localKey]) == "string" and #cat[localKey] > 0 then
            return cat[localKey], lang, targetNs, localKey
        end
    end
    if type(ns.onMissing) == "function" then
        pcall(ns.onMissing, targetNs, localKey, preferredLang or ns.defaultLocale)
    end
    return nil, nil, targetNs, localKey
end

--- Translates `key` in the current (or explicit `ns:key`) namespace.
function Locale.t(key, args, opts)
    local nsName = (type(opts) == "table" and opts.namespace) or currentResourceName()
    local lang = (type(opts) == "table" and opts.lang) or nil
    local phrase = lookupPhrase(nsName, key, lang)
    if phrase == nil then
        return tostring(key)
    end
    return Locale.format(phrase, args)
end

--- Translates `key` using a specific player's preferred language + fallback chain.
function Locale.tFor(playerId, key, args, opts)
    local nsName = (type(opts) == "table" and opts.namespace) or currentResourceName()
    local lang = Locale.getPlayerLanguage(playerId, (type(opts) == "table" and opts.fallback) or nil)
    local phrase = lookupPhrase(nsName, key, lang)
    if phrase == nil then
        return tostring(key)
    end
    return Locale.format(phrase, args)
end

function Locale.tNs(namespace, key, args, opts)
    local merged = { namespace = namespace, lang = type(opts) == "table" and opts.lang or nil }
    return Locale.t(key, args, merged)
end

function Locale.has(key, lang, namespace)
    local nsName = namespace or currentResourceName()
    local phrase = lookupPhrase(nsName, key, lang)
    return phrase ~= nil
end

function Locale.listLocales(namespace)
    local ns = namespaces[namespace or currentResourceName()]
    local out = {}
    if ns then
        for lang in pairs(ns.catalogs) do
            out[#out + 1] = lang
        end
        table.sort(out)
    end
    return out
end

function Locale.missingKeys(namespace, targetLang, baseLang)
    local ns = namespaces[namespace or currentResourceName()]
    local missing = {}
    if not ns then
        return missing
    end
    local normBase = Locale.normalizeTag(baseLang or ns.defaultLocale) or DEFAULT_LOCALE
    local normTarget = Locale.normalizeTag(targetLang)
    local baseCat = ns.catalogs[normBase]
    if not baseCat or not normTarget then
        return missing
    end
    local targetCat = ns.catalogs[normTarget] or {}
    for k in pairs(baseCat) do
        if type(targetCat[k]) ~= "string" or #targetCat[k] == 0 then
            missing[#missing + 1] = k
        end
    end
    table.sort(missing)
    return missing
end

--- Creates a scoped namespace handle for clean per-resource authoring.
function Locale.createNamespace(namespace, opts)
    local ns = ensureNamespace(namespace)
    if type(opts) == "table" then
        if opts.defaultLocale then
            Locale.setDefault(ns.name, opts.defaultLocale)
        end
        if opts.fallbacks then
            Locale.setFallbacks(ns.name, opts.fallbacks)
        end
    end
    return {
        namespace = ns.name,
        register = function(lang, phrases)
            return Locale.register(ns.name, lang, phrases)
        end,
        loadJson = function(lang, jsonText)
            return Locale.loadJson(ns.name, lang, jsonText)
        end,
        setDefault = function(lang)
            return Locale.setDefault(ns.name, lang)
        end,
        setFallbacks = function(fallbacks)
            return Locale.setFallbacks(ns.name, fallbacks)
        end,
        t = function(key, args, lang)
            return Locale.t(key, args, { namespace = ns.name, lang = lang })
        end,
        tFor = function(playerId, key, args)
            return Locale.tFor(playerId, key, args, { namespace = ns.name })
        end,
        has = function(key, lang)
            return Locale.has(key, lang, ns.name)
        end,
        missingKeys = function(targetLang, baseLang)
            return Locale.missingKeys(ns.name, targetLang, baseLang)
        end,
    }
end

-- Automatic cleanup on player disconnect / numeric slot reuse on server runtimes.
if type(AddEventHandler) == "function" then
    local isServer = true
    if type(IsDuplicityVersion) == "function" then
        local ok, res = pcall(IsDuplicityVersion)
        if ok and res == false then
            isServer = false
        end
    end
    if isServer then
        pcall(AddEventHandler, "playerDropped", function(_reason)
            if source ~= nil then
                Locale.onPlayerDisconnect(source)
            end
        end)
        pcall(AddEventHandler, "playerJoining", function(oldId)
            Locale.onPlayerReuse(source, oldId)
        end)
    end
end

local prevLocale = lib.locale
setmetatable(Locale, {
    __call = function(_, lang)
        if type(prevLocale) == "function"
            or (type(prevLocale) == "table" and getmetatable(prevLocale) and getmetatable(prevLocale).__call)
        then
            return prevLocale(lang)
        end
        return _G.locale
    end,
})
lib.locale = Locale
return Locale
